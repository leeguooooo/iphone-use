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
use server::{
    relay_client::connect_back::{HEADERS, allowed},
    runtime_dir,
};
use std::{
    collections::{HashMap, VecDeque},
    net::{IpAddr, Ipv4Addr},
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
    /// Revoke this pairing and clear the enrollment on a locally reachable phone.
    Forget {
        /// Revoke on this Mac only, even if the phone is lost or offline.
        #[arg(long)]
        local: bool,
    },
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
#[derive(Clone, PartialEq, Serialize, Deserialize)]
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
// All instances for this Mac user can address the same app container.
// Hold a single advisory lock through device I/O and the local commit.
fn pairing_guard(home: &Path) -> Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let root = home.join(".iphone-use");
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&root)?;
    ensure!(
        root.symlink_metadata()?.is_dir(),
        "invalid pairing directory"
    );
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(root.join(".connect-back.lock"))?;
    ensure!(file.metadata()?.is_file(), "invalid pairing lock");
    file.try_lock()
        .context("another pairing operation is in progress")?;
    Ok(file)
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

    // The local MCP bearer belongs to the Mac. Do not include it in the
    // enrollment or in any request frame. The Runner makes its own at launch.
    fn enrollment(&self, inventory: Value) -> Value {
        json!({"origin":self.phone.origin, "id":self.phone.id, "key":self.phone.key, "inventory":inventory})
    }

    fn owns_enrollment(&self, bytes: &[u8]) -> bool {
        #[derive(Deserialize)]
        struct Owner {
            id: String,
            origin: String,
        }
        serde_json::from_slice::<Owner>(bytes)
            .is_ok_and(|p| p.id == self.phone.id && p.origin == self.phone.origin)
    }

    fn transfer(&self, forget: bool) -> Result<()> {
        let temp = tempfile::tempdir()?;
        let bytes = if forget {
            // A later pair from another instance can own this Runner now.
            // Refuse to erase it if ownership cannot be confirmed.
            let current = temp.path().join("current.json");
            let status = Command::new("xcrun")
                .args([
                    "devicectl",
                    "device",
                    "copy",
                    "from",
                    "--quiet",
                    "--timeout",
                    "25",
                    "--device",
                    &self.device,
                    "--domain-type",
                    "appDataContainer",
                    "--domain-identifier",
                    &self.bundle_id,
                    "--source",
                    IMPORT,
                    "--destination",
                ])
                .arg(&current)
                .output()?
                .status;
            ensure!(
                status.success()
                    && current.symlink_metadata()?.is_file()
                    && current.metadata()?.len() <= 4 * 1024 * 1024
                    && self.owns_enrollment(&std::fs::read(current)?),
                "cannot confirm this Runner still belongs to this pairing, use forget --local to revoke only the Mac copy"
            );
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
            // The inventory schema calls its cache key "udid". Scope this
            // snapshot to the enrollment without disclosing a hardware UDID.
            let mut inventory = server::apps::from_devicectl(
                &self.phone.id,
                std::str::from_utf8(&output.stdout)?,
                None,
                &server::apps::rfc3339(now.as_secs() as i64),
            )
            .map_err(|_| anyhow::anyhow!("invalid device inventory"))?;
            inventory["source"] = json!("paired_snapshot");
            let bytes = serde_json::to_vec(&self.enrollment(inventory))?;
            ensure!(
                bytes.len() <= 4 * 1024 * 1024,
                "pairing with inventory too large"
            );
            bytes
        };
        runtime_dir::write_secret(temp.path(), FILE, &bytes)?;
        let copy = |destination: &str| {
            Command::new("xcrun")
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
                .args(["--destination", destination])
                .output()
        };
        ensure!(
            copy(IMPORT)?.status.success(),
            "device transfer failed; check pairing, unlock the phone and verify its Runner bundle ID"
        );
        // Older draft Runners made a second copy. Invalidate its contents,
        // even if that build is still installed. New builds remove the file
        // on the next manual start. A never-opened app may lack this folder.
        if forget
            && !copy("Library/Application Support/iphone-use/connect-back/relay-identity.json")
                .is_ok_and(|out| out.status.success())
        {
            eprintln!(
                "Could not overwrite the legacy identity if present. Open the updated Runner once to clean it up."
            );
        }
        Ok(())
    }
}

fn pair(
    dir: &Path,
    origin: String,
    device: String,
    bundle_id: String,
    deliver: impl FnOnce(&Pairing) -> Result<()>,
) -> Result<()> {
    if dir.join(FILE).try_exists()? {
        let old = load(dir)?;
        ensure!(
            old.device == device && old.bundle_id == bundle_id && old.phone.origin == origin,
            "forget the old pairing before changing the phone or origin"
        );
    }
    let next = Pairing {
        device,
        bundle_id,
        phone: Phone {
            origin,
            id: random(16)?,
            key: random(32)?,
            agent: random(32)?,
        },
    };
    next.validate()?;
    // Prepare the replacement first. A failed inventory read or device
    // transfer must not destroy the working Mac pairing.
    let mut staged = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer(staged.as_file_mut(), &next)?;
    staged.as_file().sync_all()?;
    deliver(&next)?;
    staged
        .persist(dir.join(FILE))
        .context("phone updated but Mac commit failed, pair again")?;
    Ok(())
}

fn forget(dir: &Path, local: bool, clear: impl FnOnce(&Pairing) -> Result<()>) -> Result<()> {
    if local {
        eprintln!("Revoking on this Mac only. The phone's enrollment remains on the device.");
    } else {
        clear(&load(dir)?)?;
    }
    std::fs::remove_file(dir.join(FILE)).context("remove Mac pairing")?;
    Ok(())
}

// An already running receiver must not continue using a revoked in-memory
// credential. A new pair also requires a fresh receiver and MCP session.
async fn revoked(dir: &Path, expected: &Phone) {
    while load(dir).is_ok_and(|p| p.phone == *expected) {
        tokio::time::sleep(Duration::from_secs(1)).await;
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
            let _guard = pairing_guard(&instance.home)?;
            let origin = origin(&url)?;
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)?;
            pair(dir, origin, device, bundle_id, |p| p.transfer(false))?;
            println!(
                "Paired with fresh credentials. Restart the receiver and MCP, then open the Runner."
            );
        }
        Action::Forget { local } => {
            let _guard = pairing_guard(&instance.home)?;
            forget(dir, local, |p| p.transfer(true))?;
            println!("Mac pairing revoked. Quit any running Runner to end its current session.");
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
                tokio::select! {
                    result = serve(tunnel, agent, pair.phone.clone()) => result,
                    () = revoked(dir, &pair.phone) => {
                        eprintln!("Pairing changed or unavailable. Stopping the receiver.");
                        Ok(())
                    }
                }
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
    // A reverse proxy can map every user to the same loopback IP. Bound
    // pending upgrades per TCP peer, evicting its oldest incomplete handshake
    // so a fresh dial never has to wait for a whole batch of idle sockets.
    // Only the trusted front end can enforce limits per actual network client.
    const PER_PEER: usize = 8;
    const TOTAL: usize = 32;
    let mut pending: VecDeque<(IpAddr, tokio::task::AbortHandle)> = VecDeque::new();
    loop {
        let (stream, peer) = match tunnel.accept().await {
            Ok(pair) => pair,
            Err(err) => {
                eprintln!("Tunnel accept failed ({:?}), retrying", err.kind());
                tokio::time::sleep(Duration::from_millis(250)).await;
                continue;
            }
        };
        pending.retain(|(_, task)| !task.is_finished());
        let ip = peer.ip();
        let same = |(other, _): &(IpAddr, tokio::task::AbortHandle)| *other == ip;
        if pending.iter().filter(|p| same(p)).count() >= PER_PEER {
            if let Some((_, old)) = pending
                .iter()
                .position(same)
                .and_then(|i| pending.remove(i))
            {
                old.abort();
            }
        } else if pending.len() >= TOTAL {
            if let Some((_, old)) = pending.pop_front() {
                old.abort();
            }
        }
        let state = state.clone();
        let task = tokio::spawn(async move {
            // The callback checks target, Origin and bearer before the 101.
            if let Ok(Ok(socket)) =
                timeout(Duration::from_secs(3), handshake(stream, &state.phone)).await
            {
                // Never evict an authenticated session as a pending handshake.
                tokio::spawn(async move {
                    state.attach(socket).await;
                });
            }
        });
        pending.push_back((ip, task.abort_handle()));
    }
}

async fn handshake(stream: TcpStream, phone: &Phone) -> Result<WebSocketStream<TcpStream>> {
    let path = format!("/t/{}", phone.id);
    let token = server::relay_client::connect_back::upgrade_token(&phone.key, &phone.id);
    // tungstenite fixes the error type of the handshake callback.
    #[allow(clippy::result_large_err)]
    let callback = |q: &Request, response: Upgrade| {
        if q.uri().authority().is_some()
            || q.uri().path_and_query().map(|p| p.as_str()) != Some(path.as_str())
            || q.headers().contains_key(header::ORIGIN)
            || !authorized(q.headers(), &token)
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
    let mut ws = accept_hdr_async_with_config(stream, callback, Some(config)).await?;
    let nonce = random(32)?;
    ws.send(Message::Text(format!("challenge:{nonce}").into()))
        .await?;
    let Some(Ok(Message::Text(response))) = ws.next().await else {
        bail!("missing phone proof")
    };
    ensure!(
        server::relay_client::connect_back::verified(&phone.key, &phone.id, &nonce, &response),
        "invalid phone proof"
    );
    Ok(ws)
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
    let Some(target) = uri.path_and_query() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if uri.authority().is_some() || !allowed(method.as_str(), target.as_str()) {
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
    let h: Vec<_> = HEADERS
        .iter()
        .filter_map(|k| Some([*k, headers.get(*k)?.to_str().ok()?]))
        .collect();
    let request = json!({
        "t": "req", "p": target.as_str(),
        "m": method.as_str(), "h": h, "b": STANDARD.encode(body)
    });
    let (reply, wait) = oneshot::channel();
    if link.try_send(Call { request, reply }).is_err() {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    // The MCP caller sets operation-specific deadlines. Dropping the HTTP
    // request closes the one-shot, which the relay turns into a cancel.
    wait.await
        .unwrap_or_else(|_| interrupted("connection_interrupted"))
}

fn interrupted(reason: &str) -> Response {
    (
        StatusCode::BAD_GATEWAY,
        Json(json!({"error":reason,"outcome":"unknown","retry_allowed":false})),
    )
        .into_response()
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

// Framing follows relay/src/index.ts. Only transport failure or silence
// ends the socket. A bad response with a known ID cancels just that call.
fn cancel(pending: &mut HashMap<u32, Pending>, id: u32, reason: &str) -> Option<String> {
    let call = pending.remove(&id)?;
    let _ = call.reply.send(interrupted(reason));
    Some(json!({"t":"cancel", "id":id}).to_string())
}

fn response_head(f: &Value) -> Option<axum::http::response::Builder> {
    let status = StatusCode::from_u16(f["s"].as_u64()?.try_into().ok()?).ok()?;
    if status.is_informational() || status.is_redirection() {
        return None;
    }
    let mut head = Response::builder().status(status);
    for pair in f["h"].as_array().into_iter().flatten() {
        if let (Some(name @ ("content-type" | "retry-after")), Some(value)) =
            (pair[0].as_str(), pair[1].as_str())
        {
            // The MCP bridge returns finite bodies. Do not collect an
            // indefinite video stream into its bounded response buffer.
            if name == "content-type" && value.to_ascii_lowercase().starts_with("multipart/") {
                return None;
            }
            head = head.header(name, value);
            head.headers_ref()?;
        }
    }
    Some(head)
}

fn receive(pending: &mut HashMap<u32, Pending>, msg: Message) -> Result<Option<String>> {
    Ok(match msg {
        Message::Text(line) if line == "ping" => Some("pong".into()),
        Message::Text(line) => {
            let Ok(f) = serde_json::from_str::<Value>(&line) else {
                return Ok(None);
            };
            let Some(id) = f["id"].as_u64().and_then(|id| u32::try_from(id).ok()) else {
                return Ok(None);
            };
            let Some(p) = pending.get_mut(&id) else {
                return Ok(None);
            };
            match f["t"].as_str() {
                Some("res") if p.head.is_none() => {
                    p.head = response_head(&f);
                    if p.head.is_none() {
                        cancel(pending, id, "unsupported_relay_response")
                    } else {
                        None
                    }
                }
                Some("end") if p.head.is_some() => {
                    let response = p.head.take().and_then(|head| {
                        head.body(axum::body::Body::from(std::mem::take(&mut p.body)))
                            .ok()
                    });
                    if let Some(response) = response {
                        if let Some(done) = pending.remove(&id) {
                            let _ = done.reply.send(response);
                        }
                        None
                    } else {
                        cancel(pending, id, "invalid_relay_response")
                    }
                }
                Some("fail") => cancel(pending, id, "incomplete_relay_body"),
                _ => cancel(pending, id, "unexpected_relay_frame"),
            }
        }
        Message::Binary(frame) => {
            if frame.len() < 4 {
                return Ok(None);
            }
            let id = u32::from_be_bytes(frame[..4].try_into()?);
            let Some(p) = pending.get_mut(&id) else {
                return Ok(None);
            };
            let size = frame.len() - 4;
            if p.head.is_none() || size == 0 || size > MAX_RESPONSE.saturating_sub(p.body.len()) {
                cancel(pending, id, "invalid_or_oversized_body")
            } else {
                p.body.extend_from_slice(&frame[4..]);
                Some(json!({"t":"ack","id":id,"n":size}).to_string())
            }
        }
        Message::Close(_) => bail!("link closed"),
        _ => None,
    })
}

#[cfg(test)]
mod tests;
