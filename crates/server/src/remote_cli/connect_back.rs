//! A foreground, single-phone receiver for the embedded daemon's relay protocol.
//! The tunnel and the local agent API deliberately have different listeners.
use super::Target;
use anyhow::{Context, Result, bail, ensure};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, Method, StatusCode, Uri, header},
    response::{IntoResponse, Response},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use clap::Subcommand;
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use server::runtime_dir;
use std::{
    collections::HashMap,
    net::Ipv4Addr,
    os::unix::{fs::DirBuilderExt, process::CommandExt},
    path::Path,
    process::Command,
    sync::Arc,
    time::Duration,
};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{Semaphore, mpsc, oneshot, watch},
    time::timeout,
};
use tokio_tungstenite::{
    WebSocketStream, accept_hdr_async_with_config,
    tungstenite::{
        Message,
        handshake::server::{Request, Response as Upgrade},
        protocol::WebSocketConfig,
    },
};

const FILE: &str = "connect-back.json";
const IMPORT: &str = "Library/Application Support/iphone-use-connect-back.json";
const LIMIT: usize = 8;
const MAX_RESPONSE: usize = 32 * 1024 * 1024;

#[derive(Debug, Subcommand)]
pub enum Action {
    /// Pair this Mac with one installed Runner via Apple's paired device services.
    Pair {
        /// Trusted HTTPS origin pointing to the tunnel port only.
        #[arg(long)]
        url: String,
        #[arg(long)]
        device: String,
        /// Installed UI test runner, including the .xctrunner suffix.
        #[arg(long)]
        bundle_id: String,
    },
    /// Stop the receiver first. Disable manual launches on the paired phone.
    Forget,
    /// Listen on loopback. Publish only the tunnel port through a trusted HTTPS tunnel.
    Serve {
        #[arg(long, default_value_t = 44430)]
        tunnel_port: u16,
        #[arg(long, default_value_t = 44431)]
        agent_port: u16,
    },
    /// Run the installed stdio MCP against this receiver instead of the local daemon.
    Mcp {
        /// Forward the client session label to the stdio bridge.
        #[arg(long)]
        label: Option<String>,
        #[arg(long, default_value_t = 44431)]
        agent_port: u16,
    },
}

#[derive(Serialize, Deserialize)]
struct Pairing {
    device: String,
    bundle_id: String,
    #[serde(flatten)]
    phone: Phone,
}
#[derive(Serialize, Deserialize)]
struct Phone {
    origin: String,
    id: String,
    key: String,
    agent: String,
}

fn origin(url: &str) -> Result<String> {
    let u = reqwest::Url::parse(url)?;
    ensure!(
        u.scheme() == "https"
            && u.host().is_some()
            && u.username().is_empty()
            && u.password().is_none()
            && u.path() == "/"
            && u.query().is_none()
            && u.fragment().is_none(),
        "use a trusted HTTPS origin without credentials, path, query or fragment"
    );
    Ok(u.origin().ascii_serialization())
}
fn random(n: usize) -> Result<String> {
    let mut bytes = vec![0; n];
    getrandom::fill(&mut bytes).map_err(|_| anyhow::anyhow!("secure randomness unavailable"))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}
fn load(dir: &Path) -> Result<Pairing> {
    let bytes = runtime_dir::read_secret(dir, FILE).context("pair this instance first")?;
    let pair: Pairing = serde_json::from_slice(&bytes)?;
    pair.validate()?;
    Ok(pair)
}

impl Pairing {
    fn validate(&self) -> Result<()> {
        let valid = |s: &str| {
            !s.is_empty()
                && !s.starts_with('-')
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b".-".contains(&b))
        };
        ensure!(
            valid(&self.device) && valid(&self.bundle_id) && self.bundle_id.ends_with(".xctrunner"),
            "supply a device identifier and the installed Runner bundle ID"
        );
        let lower_hex = |s: &str, n: usize| {
            s.len() == n
                && s.bytes()
                    .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
        };
        ensure!(
            origin(&self.phone.origin)? == self.phone.origin
                && lower_hex(&self.phone.id, 32)
                && lower_hex(&self.phone.key, 64)
                && lower_hex(&self.phone.agent, 64)
                && self.phone.agent != self.phone.key,
            "invalid connect-back pairing"
        );
        Ok(())
    }

    fn transfer(&self, forget: bool) -> Result<()> {
        let temp = tempfile::tempdir()?;
        let bytes = if forget {
            b"{}".to_vec()
        } else {
            // Keep the inventory on the phone. The receiver needs no app list.
            let output = Command::new("xcrun")
                .args([
                    "devicectl",
                    "--quiet",
                    "--timeout",
                    "25",
                    "device",
                    "info",
                    "apps",
                    "--include-all-apps",
                    "--device",
                    &self.device,
                    "--json-output",
                    "-",
                ])
                .output()?;
            ensure!(
                output.status.success(),
                "could not read apps from the selected phone"
            );
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?;
            let mut inventory = server::apps::from_devicectl(
                &self.phone.id,
                std::str::from_utf8(&output.stdout)?,
                None,
                &server::apps::rfc3339(now.as_secs() as i64),
            )
            .map_err(|_| anyhow::anyhow!("invalid device inventory"))?;
            inventory["source"] = json!("paired_snapshot");
            let mut enrollment = serde_json::to_value(&self.phone)?;
            enrollment["inventory"] = inventory;
            let bytes = serde_json::to_vec(&enrollment)?;
            ensure!(
                bytes.len() <= 4 * 1024 * 1024,
                "pairing with inventory too large"
            );
            bytes
        };
        runtime_dir::write_secret(temp.path(), FILE, &bytes)?;
        let status = Command::new("xcrun")
            .args([
                "devicectl",
                "device",
                "copy",
                "to",
                "--quiet",
                "--timeout",
                "45",
                "--device",
                &self.device,
                "--domain-type",
                "appDataContainer",
                "--domain-identifier",
                &self.bundle_id,
                "--source",
            ])
            .arg(temp.path().join(FILE))
            .args(["--destination", IMPORT])
            .status()?;
        ensure!(
            status.success(),
            "device transfer failed; check pairing, unlock the phone and verify its Runner bundle ID"
        );
        Ok(())
    }
}

pub fn run(target: &Target, action: Action) -> Result<i32> {
    let instance = &target.instance;
    instance.verify_on_disk().map_err(anyhow::Error::msg)?;
    let dir = &instance.state_dir;
    match action {
        Action::Pair {
            url,
            device,
            bundle_id,
        } => {
            let origin = origin(&url)?;
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)?;
            let pair = if dir.join(FILE).try_exists()? {
                let p = load(dir)?;
                ensure!(
                    p.device == device && p.bundle_id == bundle_id && p.phone.origin == origin,
                    "forget the old pairing before changing the phone or origin"
                );
                p
            } else {
                let p = Pairing {
                    device,
                    bundle_id,
                    phone: Phone {
                        origin,
                        id: random(16)?,
                        key: random(32)?,
                        agent: random(32)?,
                    },
                };
                p.validate()?;
                runtime_dir::write_secret(dir, FILE, &serde_json::to_vec(&p)?)?;
                p
            };
            pair.transfer(false)?;
            println!("Paired. Stop any local Runner before opening the Runner icon on the phone.");
        }
        Action::Forget => {
            let p = load(dir)?;
            p.transfer(true)?;
            std::fs::remove_file(dir.join(FILE))?;
            println!(
                "Pairing cleared. Quit an active Runner on the phone to end the current session."
            );
        }
        Action::Serve {
            tunnel_port,
            agent_port,
        } => {
            ensure!(
                tunnel_port != agent_port && tunnel_port != 0 && agent_port != 0,
                "use two distinct nonzero ports"
            );
            let pair = load(dir)?;
            tokio::runtime::Builder::new_multi_thread().enable_all().build()?.block_on(async {
                let tunnel = TcpListener::bind((Ipv4Addr::LOCALHOST, tunnel_port)).await?;
                let agent = TcpListener::bind((Ipv4Addr::LOCALHOST, agent_port)).await?;
                eprintln!("Connect-back ready. Forward only port {tunnel_port} from {}. Local agent port: {agent_port}.",pair.phone.origin);
                serve(tunnel,agent,pair.phone).await
            })?;
        }
        Action::Mcp { agent_port, label } => {
            let pair = load(dir)?;
            let exe = std::env::current_exe()?.with_file_name("iphone-use-mcp");
            let mut command = Command::new(exe);
            if let Some(tag) = label {
                command.arg(format!("--label={tag}"));
            }
            let err = command
                .env("IPHONE_USE_URL", format!("http://127.0.0.1:{agent_port}"))
                .env("IPHONE_USE_TOKEN", pair.phone.agent)
                .exec();
            bail!("start the sibling iphone-use-mcp: {err}");
        }
    }
    Ok(0)
}

fn authorized(h: &HeaderMap, key: &str) -> bool {
    h.get_all(header::AUTHORIZATION).iter().count() == 1
        && h.get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| core::auth::verify_password(v, &format!("Bearer {key}")))
}

struct Call {
    request: Value,
    reply: oneshot::Sender<Response>,
}
type Calls = mpsc::Sender<Call>;
struct Receiver {
    phone: Phone,
    link: watch::Sender<Option<Calls>>,
    slots: Semaphore,
}

async fn serve(tunnel: TcpListener, agent: TcpListener, phone: Phone) -> Result<()> {
    let state = Arc::new(Receiver {
        phone,
        link: watch::channel(None).0,
        slots: Semaphore::new(LIMIT),
    });
    let api = Router::new()
        .fallback(forward)
        .layer(DefaultBodyLimit::max(16 * 1024 * 1024))
        .with_state(state.clone());
    tokio::select! {
        result = axum::serve(agent, api) => result?,
        result = accept_phones(tunnel, state) => result?,
    }
    Ok(())
}

async fn accept_phones(tunnel: TcpListener, state: Arc<Receiver>) -> Result<()> {
    let handshakes = Arc::new(Semaphore::new(16));
    loop {
        let (stream, _) = tunnel.accept().await?;
        let Ok(permit) = handshakes.clone().try_acquire_owned() else {
            continue;
        };
        let state = state.clone();
        tokio::spawn(async move {
            if let Ok(Ok(socket)) =
                timeout(Duration::from_secs(8), handshake(stream, &state.phone)).await
            {
                drop(permit);
                state.attach(socket).await;
            }
        });
    }
}

async fn handshake(stream: TcpStream, phone: &Phone) -> Result<WebSocketStream<TcpStream>> {
    let path = format!("/t/{}", phone.id);
    // tungstenite fixes the error type of the handshake callback.
    #[allow(clippy::result_large_err)]
    let callback = |q: &Request, response: Upgrade| {
        if q.uri().path_and_query().map(|p| p.as_str()) != Some(path.as_str())
            || q.headers().contains_key(header::ORIGIN)
            || !authorized(q.headers(), &phone.key)
        {
            return Err(axum::http::Response::builder()
                .status(401)
                .header(header::CONTENT_LENGTH, "0")
                .body(None)
                .unwrap());
        }
        Ok(response)
    };
    let config = WebSocketConfig::default()
        .max_message_size(Some(512 * 1024))
        .max_frame_size(Some(512 * 1024));
    Ok(accept_hdr_async_with_config(stream, callback, Some(config)).await?)
}

impl Receiver {
    async fn attach(&self, socket: WebSocketStream<TcpStream>) {
        let (tx, rx) = mpsc::channel(LIMIT);
        let mut watcher = self.link.subscribe();
        self.link.send_replace(Some(tx.clone()));
        let ours = |active: &Option<Calls>| active.as_ref().is_some_and(|v| v.same_channel(&tx));
        if !ours(&watcher.borrow_and_update()) {
            return;
        }
        // A redial replaces the previous socket. Dropping its pending replies
        // tells callers the outcome is unknown, and never replays the input.
        tokio::select! {
            _ = relay(socket, rx) => {},
            _ = watcher.changed() => {},
        }
        self.link.send_if_modified(|active| {
            if !ours(active) {
                return false;
            }
            *active = None;
            true
        });
    }
}

async fn forward(
    State(state): State<Arc<Receiver>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !authorized(&headers, &state.phone.agent)
        || ["origin", "x-forwarded-for", "cf-ray"]
            .iter()
            .any(|key| headers.contains_key(*key))
    {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if !uri.path().starts_with("/agent/")
        || uri.path().contains("..")
        || uri.path().contains('%')
        || !matches!(
            method,
            Method::GET | Method::POST | Method::PUT | Method::DELETE
        )
    {
        return StatusCode::NOT_FOUND.into_response();
    }
    let Some(link) = state.link.borrow().clone() else {
        if method == Method::GET && uri.path() == "/agent/status" {
            return Json(json!({"ok":true,"drivable":false,"runner":false,"transport":"offline","human_handoff":true,
                  "hint":"Unlock the phone and open the paired Runner."})).into_response();
        }
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error":"phone_offline","outcome":"not_sent"})),
        )
            .into_response();
    };
    let Ok(_slot) = state.slots.try_acquire() else {
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    };
    let h: Vec<_> = [
        "authorization",
        "content-type",
        "accept",
        "x-phone-owner",
        "x-phone-control",
        "x-agent-call",
        "x-agent-run",
        "x-phone-flow-run",
    ]
    .iter()
    .filter_map(|k| Some([*k, headers.get(*k)?.to_str().ok()?]))
    .collect();
    let request = json!({
        "t": "req", "p": uri.path_and_query().unwrap().as_str(),
        "m": method.as_str(), "h": h, "b": STANDARD.encode(body)
    });
    let (reply, wait) = oneshot::channel();
    if link.try_send(Call { request, reply }).is_err() {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    match timeout(Duration::from_secs(150), wait).await {
        Ok(Ok(response)) => response,
        _ => (
            StatusCode::BAD_GATEWAY,
            Json(
                json!({"error":"connection_interrupted","outcome":"unknown","retry_allowed":false}),
            ),
        )
            .into_response(),
    }
}

struct Pending {
    reply: oneshot::Sender<Response>,
    head: Option<axum::http::response::Builder>,
    body: Vec<u8>,
}

async fn relay(
    mut socket: WebSocketStream<TcpStream>,
    mut calls: mpsc::Receiver<Call>,
) -> Result<()> {
    let mut next = 0u32;
    let mut pending = HashMap::new();
    let mut cleanup = tokio::time::interval(Duration::from_secs(1));
    let mut seen = tokio::time::Instant::now();
    loop {
        let out = tokio::select! {
            _ = cleanup.tick() => {
                ensure!(seen.elapsed() < Duration::from_secs(50), "relay timed out");
                let Some(id) = cancelled(&pending) else {continue};
                pending.remove(&id);
                json!({"t":"cancel","id":id}).to_string()
            }
            Some(Call { mut request, reply }) = calls.recv(), if pending.len() < LIMIT => {
                if reply.is_closed() { continue }
                next = next.checked_add(1).context("end of request space")?;
                request["id"] = next.into();
                pending.insert(next, Pending { reply, head: None, body: Vec::new() });
                request.to_string()
            }
            msg = socket.next() => {
                seen = tokio::time::Instant::now();
                let Some(out) = receive(&mut pending, msg.context("link closed")??)? else {continue};
                out
            }
        };
        timeout(
            Duration::from_secs(10),
            socket.send(Message::Text(out.into())),
        )
        .await??;
    }
}

fn cancelled(pending: &HashMap<u32, Pending>) -> Option<u32> {
    pending
        .iter()
        .find_map(|(id, p)| p.reply.is_closed().then_some(*id))
}

// Same framing as relay/src/index.ts. Only acknowledge bytes we accepted.
// Late replies for a cancelled request never belong to a newer call.
fn receive(pending: &mut HashMap<u32, Pending>, msg: Message) -> Result<Option<String>> {
    match msg {
        Message::Text(line) if line == "ping" => return Ok(Some("pong".into())),
        Message::Text(line) => {
            let f: Value = serde_json::from_str(&line)?;
            let id: u32 = serde_json::from_value(f["id"].clone())?;
            let Some(p) = pending.get_mut(&id) else {
                return Ok(None);
            };
            match f["t"].as_str() {
                Some("res") if p.head.is_none() => {
                    let status = StatusCode::from_u16(serde_json::from_value(f["s"].clone())?)?;
                    ensure!(
                        !status.is_informational() && !status.is_redirection(),
                        "invalid status"
                    );
                    let mut head = Response::builder().status(status);
                    for pair in f["h"].as_array().into_iter().flatten() {
                        if let (Some(name @ ("content-type" | "retry-after")), Some(value)) =
                            (pair[0].as_str(), pair[1].as_str())
                        {
                            head = head.header(name, value);
                        }
                    }
                    p.head = Some(head);
                }
                Some("end") => {
                    let p = pending.remove(&id).unwrap();
                    let response = p
                        .head
                        .context("missing headers")?
                        .body(axum::body::Body::from(p.body))?;
                    let _ = p.reply.send(response);
                }
                _ => bail!("invalid response frame"),
            }
        }
        Message::Binary(frame) => {
            ensure!(frame.len() > 4, "invalid frame");
            let id = u32::from_be_bytes(frame[..4].try_into()?);
            let Some(p) = pending.get_mut(&id) else {
                return Ok(None);
            };
            let size = frame.len() - 4;
            ensure!(
                p.head.is_some() && p.body.len() + size <= MAX_RESPONSE,
                "invalid or oversized body"
            );
            p.body.extend_from_slice(&frame[4..]);
            return Ok(Some(json!({"t":"ack","id":id,"n":size}).to_string()));
        }
        Message::Close(_) => bail!("link closed"),
        _ => {}
    }
    Ok(None)
}

#[cfg(test)]
mod tests;
