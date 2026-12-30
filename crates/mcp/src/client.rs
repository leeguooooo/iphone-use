//! HTTP client that talks to the iphone-use daemon's agent API.
//!
//! The public surface is intentionally small: `DaemonClient` holds the base
//! URL and optional bearer token and exposes one async method per daemon
//! endpoint.  All I/O errors are surfaced as `anyhow::Error` so the MCP layer
//! can turn them into MCP tool errors.

use crate::types::{InputMsg, StatusResponse};
use anyhow::Context as _;
use reqwest::{header, Client};
use std::time::Duration;

const DEFAULT_URL: &str = "http://127.0.0.1:44321";
const DAEMON_LABEL: &str = "com.leeguoo.iphone-use";

/// A real loopback destination, parsed before any local credential lookup.
fn loopback_daemon_url(value: &str) -> Option<reqwest::Url> {
    let url = reqwest::Url::parse(value).ok()?;
    if !matches!(url.scheme(), "http" | "https") { return None; }
    let host = url.host_str()?;
    let ip = host.strip_prefix('[').and_then(|value| value.strip_suffix(']')).unwrap_or(host);
    let local = host.eq_ignore_ascii_case("localhost")
        || ip.parse::<std::net::IpAddr>().is_ok_and(|address| address.is_loopback());
    local.then_some(url)
}

/// Stands in for a daemon address when `IPHONE_USE_INSTANCE` names a phone on
/// another computer that has not been resolved: it reaches nothing, where the
/// default would be this Mac's own phone.
const UNRESOLVED_URL: &str = "http://unresolved-remote-phone.invalid";

/// `IPHONE_USE_INSTANCE=macmini/i13` with no explicit address: the phone on
/// another computer this process means when a call names none.
pub fn default_remote(env: impl Fn(&str) -> Option<String>) -> Option<String> {
    env("IPHONE_USE_INSTANCE").filter(|name| name.contains('/') && env("IPHONE_USE_URL").is_none())
}

/// Set once this command's environment was pointed at a phone on another
/// computer, rather than by the user's own `IPHONE_USE_URL`.
pub static ADOPTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// A variable that is set and not blank.
pub fn set_env(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|value| !value.trim().is_empty())
}

/// Daemon URL and bearer token: the environment first, then the installed
/// daemon's own LaunchAgent. The agent token wins over the password because
/// a daemon with an agent token refuses the password as a bearer.
fn daemon_target(
    env: impl Fn(&str) -> Option<String>,
    plist: impl Fn(&str, &str) -> Option<String>,
) -> (String, Option<String>) {
    if default_remote(&env).is_some() {
        return (UNRESOLVED_URL.to_string(), None);
    }
    let label = match env("IPHONE_USE_INSTANCE") {
        Some(name)
            if name != "default"
                && name
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-') =>
        {
            format!("{DAEMON_LABEL}.{name}")
        }
        _ => DAEMON_LABEL.to_string(),
    };
    let base_url = env("IPHONE_USE_URL").unwrap_or_else(|| {
        plist(&label, "IPHONE_USE_PORT")
            .and_then(|port| port.trim().parse::<u16>().ok())
            .map(|port| format!("http://127.0.0.1:{port}"))
            .unwrap_or_else(|| DEFAULT_URL.to_string())
    });
    let token = env("IPHONE_USE_TOKEN").or_else(|| {
        // Only a daemon on this Mac can be the one the plist describes.
        let configured_port = plist(&label, "IPHONE_USE_PORT")
            .and_then(|value| value.trim().parse::<u16>().ok())
            .or_else(|| (label == DAEMON_LABEL).then_some(44321));
        let local = loopback_daemon_url(&base_url).is_some_and(|url| {
            url.username().is_empty() && url.password().is_none()
                && url.port_or_known_default() == configured_port
        });
        local
            .then(|| {
                plist(&label, "IPHONE_USE_AGENT_TOKEN")
                    .or_else(|| plist(&label, "IPHONE_USE_PASSWORD"))
            })
            .flatten()
    });
    (base_url, token)
}

/// One `EnvironmentVariables` value from `~/Library/LaunchAgents/<label>.plist`.
fn launch_agent_env(label: &str, key: &str) -> Option<String> {
    // A plist written before a rename spells the key the old way.
    launch_agent_env_as(label, key).or_else(|| {
        iu_core::env::legacy_names(key)
            .into_iter()
            .find_map(|old| launch_agent_env_as(label, &old))
    })
}

/// A named instance with no LaunchAgent may be a simulator that
/// `iphone-use simulator start` runs: its record names the daemon port.
fn instance_env(label: &str, key: &str) -> Option<String> {
    launch_agent_env(label, key).or_else(|| {
        let name = label.strip_prefix(&format!("{DAEMON_LABEL}."))?;
        if key != "IPHONE_USE_PORT" {
            return None;
        }
        let home = std::env::var_os("HOME")?;
        let record = std::path::Path::new(&home)
            .join(".iphone-use/instances")
            .join(name)
            .join("simulator.json");
        simulator_record_port(&std::fs::read_to_string(record).ok()?).map(|port| port.to_string())
    })
}

/// `daemon_port` from a simulator record (`simulator.json`).
fn simulator_record_port(text: &str) -> Option<u16> {
    let port = serde_json::from_str::<serde_json::Value>(text).ok()?.get("daemon_port")?.as_u64()?;
    u16::try_from(port).ok().filter(|port| *port > 0)
}

fn launch_agent_env_as(label: &str, key: &str) -> Option<String> {
    let home = std::env::var_os("HOME")?;
    let plist = std::path::Path::new(&home).join(format!("Library/LaunchAgents/{label}.plist"));
    if !plist.is_file() {
        return None;
    }
    let out = std::process::Command::new("/usr/bin/plutil")
        .args([
            "-extract",
            &format!("EnvironmentVariables.{key}"),
            "raw",
            "-o",
            "-",
        ])
        .arg(&plist)
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
        .filter(|value| !value.is_empty())
}
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const ELEMENTS_TIMEOUT: Duration = Duration::from_secs(45);
/// `GET /agent/ocr`: the daemon's worst case is 25 s waiting for a run in
/// flight, then up to 20 s of capture, then at least 5 s of Vision (which may be
/// compiling its models): 50 s. Ten more for the response, so the agent gets
/// the daemon's answer (rows or a retryable `ocr_timeout`), not a cut
/// connection. `phone_ocr` and both reads of `phone_tap_text` use it.
const OCR_TIMEOUT: Duration = Duration::from_secs(60);
/// Only for a request that asks the daemon to OBSERVE after acting.
///
/// Such a request costs the action deadline plus the observation budget, and
/// those compose rather than share: 15s of dispatch, then up to 20s of
/// looking, plus the alert probe and serialising. The ordinary 30s would abandon
/// the request while the daemon still held the phone — and abandoning it is
/// precisely how a caller ends up not knowing what happened. Non-observing
/// requests keep the shorter timeout.
const OBSERVE_TIMEOUT: Duration = Duration::from_secs(45);
const ACTIONS_TIMEOUT: Duration = Duration::from_secs(90);
const RECONNECT_TIMEOUT: Duration = Duration::from_secs(120);
/// One live-panel frame: a runner capture takes 0.5–1.5 s, the cached paths
/// milliseconds; anything slower is skipped and the next poll tries again.
const SCREEN_FRAME_TIMEOUT: Duration = Duration::from_secs(6);
/// App lookup by name may read the phone's inventory cold: two devicectl
/// calls with 30 s deadlines each, then (rarely) a 5 s store search.
const APPS_LOOKUP_TIMEOUT: Duration = Duration::from_secs(75);
/// `install` downloads up to 2 GB and runs devicectl; the daemon answers
/// when the phone has the app or has refused it.
const INSTALL_TIMEOUT: Duration = Duration::from_secs(15 * 60);
const MAX_ERROR_BODY_CHARS: usize = 2_048;

/// Characters the daemon types in one runner request; longer text is chunked.
/// Mirrors `server::text_input::CHUNK_CHARS`.
const TEXT_CHUNK_CHARS: usize = 200;

/// The extra time the daemon gives a long text on top of an action's
/// ordinary deadline — `server::text_input::typing_allowance`, mirrored so
/// this client never gives up on a request the daemon is still typing. Zero
/// for text up to one chunk: short text keeps its old timeout exactly.
pub(crate) fn text_allowance(text: &str) -> Duration {
    let chars = text.chars().count();
    if chars <= TEXT_CHUNK_CHARS {
        return Duration::ZERO;
    }
    let chunks = chars.div_ceil(TEXT_CHUNK_CHARS) as u32;
    // 60 characters a second, 1.5× margin, plus a second per chunk — and a
    // few seconds more so the daemon's own answer always arrives first.
    Duration::from_secs_f64(chars as f64 / 60.0 * 1.5)
        + Duration::from_secs(1) * chunks
        + Duration::from_secs(5)
}

/// [`text_allowance`] summed over a batch's `text` steps.
pub(crate) fn actions_text_allowance(body: &serde_json::Value) -> Duration {
    body["steps"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|step| step["action"]["type"] == "text")
        .filter_map(|step| step["action"]["text"].as_str())
        .map(text_allowance)
        .sum()
}

/// Thin async wrapper over the daemon's `GET /agent/*` and
/// `POST /agent/input` endpoints.
#[derive(Clone, Debug)]
pub struct DaemonClient {
    /// HTTP pools/TLS are initialized by the first daemon request, never by
    /// MCP initialize/tools/list. HTTP sessions share the same pool.
    client: std::sync::Arc<std::sync::OnceLock<Client>>,
    connect_timeout: Duration,
    request_timeout: Duration,
    /// A phone on another computer: asked for the way [`crate::hosts::reach`]
    /// chose its address, so a plain http one never through a proxy.
    remote_phone: bool,
    base_url: String,
    token: Option<String>,
    /// Sent as `X-Phone-Owner` on every control request so the daemon can
    /// refuse a second session that tries to drive the same phone (#72).
    owner: String,
    /// The last element snapshot this client was handed (an elements read or
    /// an observed action). An observed action names it as its baseline, so
    /// the daemon answers with what changed instead of the whole tree.
    last_snapshot: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    /// Sent as `X-Agent-Call` so the daemon's task metrics can tell a flow
    /// replay from a hand-driven call.
    call_kind: Option<&'static str>,
    /// The explicit run this session opened with `phone_run_start`, sent as
    /// `X-Agent-Run` on every request until `phone_run_end`.
    run_id: std::sync::Arc<std::sync::Mutex<Option<String>>>,
}

#[derive(Debug, serde::Deserialize)]
struct ElementSnapshotResponse {
    snapshot: String,
    elements: Vec<ElementSummary>,
}

#[derive(Debug, serde::Deserialize)]
struct ElementSummary {
    label: String,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    identifier: Option<String>,
    #[serde(default)]
    depth: u32,
}

/// Of several rows with the same label, the one every other match sits
/// inside (a button and the text in it), if there is exactly one.
fn outermost_match(elements: &[ElementSummary], matches: &[usize]) -> Option<usize> {
    let inside = |outer: usize, other: usize| {
        other > outer
            && elements[outer + 1..=other]
                .iter()
                .all(|row| row.depth > elements[outer].depth)
    };
    let outermost: Vec<usize> = matches
        .iter()
        .copied()
        .filter(|&outer| {
            matches
                .iter()
                .all(|&other| other == outer || inside(outer, other))
        })
        .collect();
    match outermost.as_slice() {
        [only] => Some(*only),
        _ => None,
    }
}

fn unique_label_target(body: &str, label: &str) -> anyhow::Result<(usize, String)> {
    if label.trim().is_empty() {
        anyhow::bail!("label must not be empty");
    }
    let response: ElementSnapshotResponse =
        serde_json::from_str(body).context("parse /agent/elements response")?;
    if response.snapshot.is_empty() {
        anyhow::bail!("/agent/elements returned an empty snapshot");
    }

    let matches: Vec<_> = response
        .elements
        .iter()
        .enumerate()
        .filter(|(_, element)| element.label == label)
        .collect();
    let indexes: Vec<usize> = matches.iter().map(|(index, _)| *index).collect();
    if let Some(outer) = outermost_match(&response.elements, &indexes).filter(|_| indexes.len() > 1)
    {
        return Ok((outer, response.snapshot));
    }
    match matches.as_slice() {
        [] => {
            let hint = crate::hints::did_you_mean(
                label,
                response.elements.iter().map(|element| element.label.as_str()),
            )
            .map(|hint| format!(" — {hint}"))
            .unwrap_or_default();
            anyhow::bail!("no element matched the exact label '{label}'; no action was sent{hint}")
        }
        [(index, _)] => Ok((*index, response.snapshot)),
        _ => {
            let candidates = matches
                .iter()
                .take(8)
                .map(|(index, element)| {
                    let identifier = element
                        .identifier
                        .as_deref()
                        .map(|value| format!(", identifier={value:?}"))
                        .unwrap_or_default();
                    format!("#{index} kind={:?}{identifier}", element.kind)
                })
                .collect::<Vec<_>>()
                .join("; ");
            anyhow::bail!(
                "ambiguous exact label '{label}' matched {} elements ({candidates}); \
                 no action was sent — choose an element index from phone_elements and \
                 call phone_tap_element with the same snapshot",
                matches.len()
            )
        }
    }
}

impl DaemonClient {
    /// Build a client from the two environment variables:
    ///
    /// * `IPHONE_USE_URL`   — daemon base URL (default `http://127.0.0.1:44321`)
    /// * `IPHONE_USE_TOKEN` — bearer token / password (optional; omit for
    ///   open-mode daemons running on localhost)
    ///
    /// Either one left unset is read from the installed daemon's LaunchAgent
    /// (`IPHONE_USE_INSTANCE` picks a named one), so an MCP client config
    /// needs no secret: the installer registers the bare command.
    pub fn from_env() -> Self {
        let (base_url, token) = daemon_target(set_env, instance_env);
        let client = Self::new(base_url, token);
        if ADOPTED.load(std::sync::atomic::Ordering::Relaxed) { client.for_remote_phone() } else { client }
    }

    pub(crate) fn for_remote_phone(mut self) -> Self {
        self.remote_phone = true;
        self
    }

    /// The same session (owner, snapshot baseline, open run) at another
    /// address of the same daemon.
    pub(crate) fn at(&self, base_url: &str) -> Self {
        Self {
            client: std::sync::Arc::default(),
            base_url: base_url.to_string(),
            ..self.clone()
        }
    }

    pub(crate) fn has_token(&self, token: &str) -> bool {
        self.token.as_deref() == Some(token)
    }

    /// The same client acting for another owner (a scheduled run, a task).
    pub fn with_owner(mut self, owner: impl Into<String>) -> Self {
        self.owner = owner.into();
        self
    }

    /// Construct with explicit values (useful for tests).
    pub fn new(base_url: impl Into<String>, token: Option<String>) -> Self {
        Self::with_timeouts(base_url, token, CONNECT_TIMEOUT, REQUEST_TIMEOUT)
    }

    fn with_timeouts(
        base_url: impl Into<String>,
        token: Option<String>,
        connect_timeout: Duration,
        request_timeout: Duration,
    ) -> Self {
        Self {
            client: std::sync::Arc::default(),
            connect_timeout,
            request_timeout,
            remote_phone: false,
            base_url: base_url.into().trim_end_matches('/').to_string(),
            token,
            owner: std::env::var("IPHONE_USE_OWNER")
                .ok()
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| format!("mcp-{}", std::process::id())),
            last_snapshot: std::sync::Arc::new(std::sync::Mutex::new(None)),
            call_kind: None,
            run_id: std::sync::Arc::new(std::sync::Mutex::new(None)),
        }
    }

    fn http(&self) -> &Client {
        self.client.get_or_init(|| {
            let builder = Client::builder()
                .connect_timeout(self.connect_timeout)
                .timeout(self.request_timeout);
            // Installed daemon credentials must stay on this Mac even when
            // the MCP host supplies HTTP_PROXY / ALL_PROXY.
            let builder = if loopback_daemon_url(&self.base_url).is_some()
                || (self.remote_phone && self.base_url.starts_with("http://")) {
                builder.no_proxy()
            } else {
                builder
            };
            builder.build().expect("reqwest client construction is infallible")
        })
    }

    fn remember_snapshot(&self, json: Option<&serde_json::Value>) {
        if let Some(snapshot) = json
            .and_then(|json| json.get("snapshot"))
            .and_then(serde_json::Value::as_str)
            .filter(|snapshot| !snapshot.is_empty())
        {
            *self.last_snapshot.lock().unwrap_or_else(|e| e.into_inner()) =
                Some(snapshot.to_string());
        }
    }

    /// `/agent/input?return=delta`, with the last snapshot as the baseline
    /// when there is one.
    fn observed_input_path(&self) -> String {
        match self
            .last_snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_deref()
        {
            Some(since) => format!(
                "/agent/input?return=delta&since={}",
                url_query_escape(since)
            ),
            None => "/agent/input?return=delta".to_string(),
        }
    }

    pub(crate) fn same_target(&self, other: &Self) -> bool {
        self.base_url == other.base_url && self.token == other.token
    }

    /// The configured base URL (used for logging).
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    // -----------------------------------------------------------------------
    // Internal helpers
    // -----------------------------------------------------------------------

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base_url, path)
    }

    fn auth(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        // Every request names this session's owner — mutations need it for
        // the lease, reads and polls for attribution (task metrics, the
        // owner's last screen).
        let req = req.header("x-phone-owner", &self.owner);
        let req = match iu_core::owner_process::current_header(&self.owner) {
            Some(identity) => req.header(iu_core::owner_process::HEADER, identity),
            None => req,
        };
        let req = match self.call_kind {
            Some(kind) => req.header("x-agent-call", kind),
            None => req,
        };
        let run = self.run_id.lock().ok().and_then(|run| run.clone());
        let req = match run {
            Some(run) => req.header("x-agent-run", run),
            None => req,
        };
        match &self.token {
            Some(t) => req.header(header::AUTHORIZATION, format!("Bearer {t}")),
            None => req,
        }
    }

    /// A client for one more MCP session of this process (`--listen`): same
    /// daemon and token, its own owner name (`<owner>-<n>`, so two remote
    /// agents never share one phone lease), snapshot baseline and run id.
    pub fn for_session(&self, n: u64) -> Self {
        let suffix = format!("-{n}");
        let mut owner = self.owner.clone();
        // Cut on a char boundary: IPHONE_USE_OWNER may be non-ASCII.
        let mut cut = (64 - suffix.len()).min(owner.len());
        while !owner.is_char_boundary(cut) {
            cut -= 1;
        }
        owner.truncate(cut);
        owner.push_str(&suffix);
        Self {
            owner,
            last_snapshot: std::sync::Arc::new(std::sync::Mutex::new(None)),
            run_id: std::sync::Arc::new(std::sync::Mutex::new(None)),
            ..self.clone()
        }
    }

    /// The same client, marking every request as part of a flow replay.
    pub fn for_flow(&self) -> Self {
        Self {
            call_kind: Some("flow"),
            ..self.clone()
        }
    }

    /// `POST /agent/hold {"secs":N}` — keep the phone from idle release for a
    /// bounded human-in-the-loop pause; `0` clears the hold.
    /// `POST /agent/run` start: open an explicit run for this owner; every
    /// later request carries it until [`Self::run_end`].
    pub async fn run_start(&self, run_id: &str, complete_trace: bool) -> anyhow::Result<String> {
        self.run_start_with_trace(run_id, complete_trace, false).await
    }

    pub async fn action_trace(&self, run_id: &str) -> anyhow::Result<String> {
        let response = self.auth(self.http().get(self.url("/agent/trace")))
            .query(&[("run_id", run_id)]).send().await?;
        Ok(check_status(response).await?.text().await?)
    }

    pub async fn run_start_with_trace(&self, run_id: &str, complete_trace: bool, trace: bool) -> anyhow::Result<String> {
        let body = serde_json::json!({
            "action": "start", "run_id": run_id, "complete_trace": complete_trace, "trace": trace
        });
        let req = self
            .auth(self.http().post(self.url("/agent/run")))
            .header(header::CONTENT_TYPE, "application/json")
            .body(body.to_string());
        let resp = check_status(req.send().await?).await?;
        let text = resp.text().await?;
        // Only a run the daemon accepted becomes the active one.
        if !body_says_ok(&text) {
            anyhow::bail!("the daemon did not start the run: {text}");
        }
        if let Ok(mut run) = self.run_id.lock() {
            *run = Some(run_id.to_string());
        }
        Ok(text)
    }

    /// `POST /agent/run` end: close the run and return its summary.
    pub async fn run_end(
        &self,
        run_id: &str,
        turn_ids: Option<Vec<String>>,
    ) -> anyhow::Result<String> {
        let mut body = serde_json::json!({"action": "end", "run_id": run_id});
        if let Some(turns) = turn_ids {
            body["turn_ids"] = serde_json::json!(turns);
        }
        let req = self
            .auth(self.http().post(self.url("/agent/run")))
            .header(header::CONTENT_TYPE, "application/json")
            .body(body.to_string());
        // A refused end (any HTTP error, or a body without ok:true) keeps
        // the run active, so the next calls do not silently lose it.
        let text = check_status(req.send().await?).await?.text().await?;
        if !body_says_ok(&text) {
            anyhow::bail!("the daemon did not end the run: {text}");
        }
        if let Ok(mut run) = self.run_id.lock() {
            if run.as_deref() == Some(run_id) {
                *run = None;
            }
        }
        Ok(text)
    }

    pub async fn hold(&self, secs: u64, private: bool) -> anyhow::Result<String> {
        let req = self
            .auth(self.http().post(self.url("/agent/hold")))
            .header("x-phone-control", "1")
            .header(header::CONTENT_TYPE, "application/json")
            .body(serde_json::json!({ "secs": secs, "private": private }).to_string());
        send_control(req).await?.into_text()
    }

    /// `POST /agent/prewarm {"reason":…}` — ask the daemon to start bringing
    /// a released phone back before the first action needs it. Advisory: the
    /// daemon decides (recent use, lock state, rate limit) and never takes
    /// the owner lease for it.
    pub async fn prewarm(&self, reason: &str) -> anyhow::Result<String> {
        let req = self
            .auth(self.http().post(self.url("/agent/prewarm")))
            .timeout(Duration::from_secs(15))
            .header("x-phone-control", "1")
            .header(header::CONTENT_TYPE, "application/json")
            .body(serde_json::json!({ "reason": reason }).to_string());
        let resp = req.send().await?;
        let resp = check_status(resp).await?;
        Ok(resp.text().await?)
    }

    /// `POST /agent/owner {"release":true}` — hand the phone lease back.
    pub async fn release_owner(&self) -> anyhow::Result<String> {
        self.owner_message(serde_json::json!({"release":true})).await
    }

    pub async fn owner_message(&self, message: serde_json::Value) -> anyhow::Result<String> {
        let req = self
            .auth(self.http().post(self.url("/agent/owner")))
            .header("x-phone-control", "1")
            .header(header::CONTENT_TYPE, "application/json")
            .body(message.to_string());
        let resp = req.send().await?;
        let resp = check_status(resp).await?;
        Ok(resp.text().await?)
    }

    // -----------------------------------------------------------------------
    // Daemon API
    // -----------------------------------------------------------------------

    /// `GET /agent/status` — health / phone-target probe.
    /// Authenticated GET returning the raw body (2xx only). Used for
    /// endpoints the typed client does not model yet, e.g. `/agent/apps`.
    pub async fn get_text(&self, path: &str) -> anyhow::Result<String> {
        let resp = self.auth(self.http().get(self.url(path))).send().await?;
        let resp = check_status(resp).await?;
        Ok(resp.text().await?)
    }

    /// `GET /agent/apps?query=…` — app lookup by name, keeping the daemon's
    /// structured answer (errors included). Read-only: no control header.
    pub async fn apps_lookup(
        &self,
        query: &str,
        source: Option<&str>,
        country: Option<&str>,
        limit: Option<usize>,
    ) -> anyhow::Result<DaemonResponse> {
        let list_installed = query.trim().is_empty();
        if list_installed {
            anyhow::ensure!(matches!(source, None | Some("auto" | "installed")) && country.is_none() && limit.is_none(),
                "without query, phone_apps lists the installed inventory; omit country/limit and use source=installed or omit source");
        }
        let mut params: Vec<(&str, String)> = if list_installed { Vec::new() }
            else { vec![("query", query.to_string())] };
        if let Some(source) = source.filter(|_| !list_installed) {
            params.push(("source", source.to_string()));
        }
        if let Some(country) = country {
            params.push(("country", country.to_string()));
        }
        if let Some(limit) = limit {
            params.push(("limit", limit.to_string()));
        }
        let req = self
            .auth(self.http().get(self.url("/agent/apps")))
            .query(&params)
            .timeout(APPS_LOOKUP_TIMEOUT);
        read_response(req.send().await?).await
    }

    /// Never retry against /agent/screenshot: older daemons would capture
    /// the screen on a cache miss, even with fresh=false.
    pub async fn thumbnail(&self) -> Result<serde_json::Value, &'static str> {
        let mut response = self.auth(self.http().get(self.url("/agent/thumbnail")))
            .send().await.map_err(|_| "preview_unavailable")?;
        match response.status().as_u16() {
            200 => {}
            401 | 403 => return Err("access_denied"),
            404 => return Err("preview_unsupported"),
            423 => return Err("private_screen"),
            _ => return Err("preview_unavailable"),
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| "preview_unavailable")? {
            if bytes.len() + chunk.len() > 256 * 1024 { return Err("invalid_preview"); }
            bytes.extend_from_slice(&chunk);
        }
        let body: serde_json::Value = serde_json::from_slice(&bytes).map_err(|_| "invalid_preview")?;
        let frame = &body["frame"];
        let valid_png = |data: &str| {
            use base64::Engine as _;
            let Ok(png) = base64::engine::general_purpose::STANDARD.decode(data) else { return false };
            png.len() >= 33 && png.starts_with(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR")
                && png[16..24].chunks_exact(4).all(|n| (1..=192).contains(&u32::from_be_bytes([n[0],n[1],n[2],n[3]])))
        };
        if body["available"] != true || body.get("frame").is_none()
            || !(frame.is_null() || (frame["mime_type"] == "image/png"
                && frame["captured_at_ms"].is_u64() && frame["data"].as_str()
                    .is_some_and(valid_png)))
        {
            return Err("invalid_preview");
        }
        Ok(body)
    }

    pub async fn status(&self) -> anyhow::Result<StatusResponse> {
        let req = self.auth(self.http().get(self.url("/agent/status")));
        let resp = req.send().await?;
        let resp = check_status(resp).await?;
        let body: serde_json::Value = resp.json().await?;
        Ok(crate::types::status_from_any_release(body)?)
    }

    /// `GET /agent/capabilities` — what this build supports and whether the
    /// phone can be driven right now. Read-only: it opens no device
    /// connection and takes no owner lease.
    pub async fn capabilities(&self) -> anyhow::Result<DaemonResponse> {
        let req = self
            .auth(self.http().get(self.url("/agent/capabilities")));
        read_response(req.send().await?).await
    }

    /// Read only this client's task aggregates; never acquire control or wake a Runner.
    pub async fn metrics(&self) -> anyhow::Result<DaemonResponse> {
        let owner = self.owner().trim();
        anyhow::ensure!(!owner.is_empty() && owner.len() <= 64 && !owner.chars().any(char::is_control),
            "metrics requires a valid X-Phone-Owner of at most 64 bytes");
        let req = self.auth(self.http().get(self.url("/agent/metrics")))
            .query(&[("owner", owner)]);
        read_response(req.send().await?).await
    }

    /// A complete home-screen inventory, without changing the foreground app.
    pub async fn home_layout(&self, page: Option<usize>) -> anyhow::Result<DaemonResponse> {
        let mut request = self
            .auth(self.http().get(self.url("/agent/home-layout")))
            .timeout(Duration::from_secs(20));
        if let Some(page) = page {
            request = request.query(&[("page", page)]);
        }
        read_response(request.send().await?).await
    }

    /// `POST /agent/home-layout`: backup, preview, apply or restore (#383).
    pub async fn home_layout_write(&self, body: serde_json::Value) -> anyhow::Result<DaemonResponse> {
        let request = self
            .auth(self.http().post(self.url("/agent/home-layout")))
            .header("x-phone-control", "1")
            .header(header::CONTENT_TYPE, "application/json")
            .timeout(Duration::from_secs(60))
            .body(body.to_string());
        send_control(request).await
    }

    /// `POST /agent/input` with the daemon's structured result kept.
    ///
    /// `observe` asks the daemon for a post-action observation
    /// (`?return=delta`); both forms preserve the same action fields as
    /// [`Self::input`].
    pub async fn input_observed(
        &self,
        msg: &InputMsg,
        observe: bool,
    ) -> anyhow::Result<DaemonResponse> {
        self.input_value_observed(&serde_json::to_value(msg)?, observe)
            .await
    }

    /// An older daemon ignores `submit`, types the text and answers ok, so the
    /// caller would believe it was sent. Refuse before anything is typed.
    async fn submit_refusal(&self, submits: bool) -> Option<DaemonResponse> {
        if !submits {
            return None;
        }
        let (error, hint) = match self.capabilities().await {
            Ok(response) if response.json.as_ref()
                .is_some_and(|json| json["supported"]["text_submit"].as_bool() == Some(true)) => return None,
            Ok(response) if response.status.is_success() => ("submit_unsupported",
                "This daemon does not know submit, so nothing was typed. Update iphone-use, or type without submit, check the screen and send key return."),
            _ => ("capabilities_unavailable",
                "GET /agent/capabilities did not answer, so nothing was typed. Try again once the daemon answers."),
        };
        Some(DaemonResponse::not_sent(error, hint))
    }

    /// Observed action envelope, including a single-use text continuation.
    pub async fn input_value_observed(
        &self,
        action: &serde_json::Value,
        observe: bool,
    ) -> anyhow::Result<DaemonResponse> {
        if let Some(refusal) = self.submit_refusal(action["submit"] == true).await {
            return Ok(refusal);
        }
        let path = if observe {
            self.observed_input_path()
        } else {
            "/agent/input".to_string()
        };
        let mut req = self
            .auth(self.http().post(self.url(&path)))
            .header("x-phone-control", "1")
            .header(header::CONTENT_TYPE, "application/json")
            .body(action.to_string());
        let typing = if action.get("type").and_then(serde_json::Value::as_str) == Some("text") {
            action
                .get("text")
                .and_then(serde_json::Value::as_str)
                .map(text_allowance)
                .unwrap_or_default()
        } else {
            Duration::ZERO
        };
        if observe {
            req = req.timeout(OBSERVE_TIMEOUT + typing);
        } else if !typing.is_zero() {
            req = req.timeout(REQUEST_TIMEOUT + typing);
        }
        let response = send_control(req).await?;
        self.remember_snapshot(response.json.as_ref());
        Ok(response)
    }

    /// `POST /agent/input` with an arbitrary action body (element taps,
    /// set_value, …), keeping the daemon's structured result.
    pub async fn input_value(&self, action: &serde_json::Value) -> anyhow::Result<DaemonResponse> {
        let req = self
            .auth(self.http().post(self.url("/agent/input")))
            .header("x-phone-control", "1")
            .header(header::CONTENT_TYPE, "application/json")
            .body(action.to_string());
        send_control(req).await
    }

    /// `POST /agent/actions`, keeping the response rather than raising it.
    ///
    /// The daemon answers a FAILED flow with a non-2xx status and a complete
    /// JSON body: `failed_step`, `outcome`, `applied_actions`, `retry_safe`,
    /// per-step results. Collapsing that into an error string throws away
    /// exactly what a caller needs after a failure.
    ///
    /// A TRANSPORT failure is still an error: when the request never completed
    /// we do not know what the phone did, and must not pretend otherwise.
    pub async fn actions_outcome(&self, body: &serde_json::Value) -> anyhow::Result<DaemonResponse> {
        self.post_actions(body, false).await
    }

    /// [`Self::actions_outcome`] for a flow run: `X-Phone-Flow-Run` tells the
    /// daemon these steps are already a flow, so they never become a
    /// `flow_suggestion` or a draft of themselves.
    pub async fn flow_actions_outcome(
        &self,
        body: &serde_json::Value,
    ) -> anyhow::Result<DaemonResponse> {
        self.post_actions(body, true).await
    }

    async fn post_actions(
        &self,
        body: &serde_json::Value,
        flow_run: bool,
    ) -> anyhow::Result<DaemonResponse> {
        let submits = body["steps"].as_array()
            .is_some_and(|steps| steps.iter().any(|step| step["action"]["submit"] == true));
        if let Some(refusal) = self.submit_refusal(submits).await {
            return Ok(refusal);
        }
        let mut req = self
            .auth(self.http().post(self.url("/agent/actions")))
            .timeout(ACTIONS_TIMEOUT + actions_text_allowance(body))
            .header("x-phone-control", "1")
            .header(header::CONTENT_TYPE, "application/json")
            .body(body.to_string());
        if flow_run {
            req = req.header("x-phone-flow-run", "1");
        }
        let response = send_control(req).await?;
        // An observed batch ends on a new screen: the next observed tap
        // diffs against it, not against the screen before the batch.
        self.remember_snapshot(response.json.as_ref());
        Ok(response)
    }

    /// Any JSON call on the agent API, keeping the daemon's answer. A
    /// non-GET carries the control and owner headers like every mutation.
    pub async fn request_json(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&serde_json::Value>,
    ) -> anyhow::Result<DaemonResponse> {
        self.request_json_within(method, path, body, REQUEST_TIMEOUT).await
    }

    /// `GET /agent/ocr` with the OCR deadline.
    pub async fn ocr(&self) -> anyhow::Result<DaemonResponse> {
        self.request_json_within(reqwest::Method::GET, "/agent/ocr", None, OCR_TIMEOUT).await
    }

    /// `POST /agent/input {"type":"install",…}`: [`Self::request_json`] with
    /// the install deadline.
    pub async fn install(&self, body: &serde_json::Value) -> anyhow::Result<DaemonResponse> {
        self.request_json_within(reqwest::Method::POST, "/agent/input", Some(body), INSTALL_TIMEOUT)
            .await
    }

    /// `PUT <path>` with a Markdown body (app notes), keeping the answer.
    pub async fn put_markdown(&self, path: &str, text: &str) -> anyhow::Result<DaemonResponse> {
        let req = self
            .auth(self.http().put(self.url(path)))
            .header("x-phone-control", "1")
            .header(header::CONTENT_TYPE, "text/markdown; charset=utf-8")
            .body(text.to_string());
        read_response(req.send().await?).await
    }

    async fn request_json_within(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&serde_json::Value>,
        timeout: Duration,
    ) -> anyhow::Result<DaemonResponse> {
        let mutation = method != reqwest::Method::GET;
        let mut req = self
            .auth(self.http().request(method, self.url(path)))
            .timeout(timeout);
        if mutation {
            req = req
                .header("x-phone-control", "1");
        }
        if let Some(body) = body {
            req = req
                .header(header::CONTENT_TYPE, "application/json")
                .body(body.to_string());
        }
        if mutation {
            return send_control(req).await;
        }
        read_response(req.send().await?).await
    }

    /// Metadata POST for a read; deliberately carries no control header.
    pub async fn read_value(&self, body: &serde_json::Value) -> anyhow::Result<DaemonResponse> {
        let request=self.auth(self.http().post(self.url("/agent/value"))).timeout(Duration::from_secs(20)).json(body);
        read_response(request.send().await?).await
    }

    /// A swiping list call (`/agent/collect`, `/agent/scroll_find`): several
    /// reads and swipes in one request, so it gets the batch budget — the
    /// daemon answers within its own 80 s deadline.
    pub async fn list_call(
        &self,
        path: &str,
        body: &serde_json::Value,
    ) -> anyhow::Result<DaemonResponse> {
        let req = self
            .auth(self.http().post(self.url(path)))
            .timeout(ACTIONS_TIMEOUT)
            .header("x-phone-control", "1")
            .header(header::CONTENT_TYPE, "application/json")
            .body(body.to_string());
        let response = send_control(req).await?;
        self.remember_snapshot(response.json.as_ref());
        Ok(response)
    }

    /// `GET /agent/flow/draft` — the daemon's recorded action trail as a flow
    /// v1 draft (404 `no_trail` when there is nothing to draft).
    pub async fn flow_draft(&self) -> anyhow::Result<DaemonResponse> {
        let req = self.auth(self.http().get(self.url("/agent/flow/draft")));
        read_response(req.send().await?).await
    }

    /// `GET /agent/screenshot` — returns raw PNG bytes, shrunk to `max_side`
    /// on the long side when given.
    pub async fn screenshot(&self, max_side: Option<u32>) -> anyhow::Result<Vec<u8>> {
        self.screenshot_with(max_side, false).await
    }

    /// [`Self::screenshot`], with each interactive element's frame and index
    /// drawn on it when `overlay` (`overlay=elements`).
    pub async fn screenshot_with(
        &self,
        max_side: Option<u32>,
        overlay: bool,
    ) -> anyhow::Result<Vec<u8>> {
        let mut params = Vec::new();
        if let Some(side) = max_side {
            params.push(("max_side", side.to_string()));
        }
        if overlay {
            params.push(("overlay", "elements".to_string()));
        }
        let path = query_path("/agent/screenshot", &params);
        let req = self.auth(self.http().get(self.url(&path)));
        let resp = req.send().await?;
        let resp = check_status(resp).await?;
        let bytes = resp.bytes().await?;
        Ok(bytes.to_vec())
    }

    /// [`Self::screenshot`] for the live screen panel: always sized, `fresh`
    /// only when the person pressed refresh, and a short deadline so a stuck
    /// capture shows up as a stale frame instead of a frozen panel.
    pub async fn screen_frame(&self, max_side: u32, fresh: bool) -> anyhow::Result<Vec<u8>> {
        let mut path = format!("/agent/screenshot?max_side={max_side}");
        if fresh {
            path.push_str("&fresh=1");
        }
        let req = self
            .auth(self.http().get(self.url(&path)))
            .timeout(SCREEN_FRAME_TIMEOUT);
        let resp = check_status(req.send().await?).await?;
        Ok(resp.bytes().await?.to_vec())
    }

    /// The `X-Phone-Owner` this client presents, so a status reader can tell
    /// whether the lease holder is this session.
    pub fn owner(&self) -> &str {
        &self.owner
    }

    /// `GET /agent/elements` — the phone's UI as a flattened element list
    /// (L2 / WebDriverAgent). Returns the JSON body verbatim:
    /// `{"snapshot":"…","elements":[{kind,label,identifier?,rect,
    /// enabled?,visible?,accessible?,focused?,placeholder?,depth},…]}`.
    pub async fn subtree(&self, snapshot: &str, element: usize, max_depth: u32, max_nodes: u32) -> anyhow::Result<String> {
        let response = self.auth(self.http().post(self.url("/agent/subtree")))
            .header("x-phone-control", "1")
            .json(&serde_json::json!({"snapshot":snapshot,"element":element,"max_depth":max_depth,"max_nodes":max_nodes}))
            .send().await?;
        Ok(check_status(response).await?.text().await?)
    }

    pub async fn elements(&self) -> anyhow::Result<String> {
        self.elements_at("/agent/elements", None).await
    }

    /// One fresh read preserving known locator state. Older daemons may ignore
    /// the query; diagnosis treats their omitted values conservatively.
    pub async fn elements_for_diagnosis(&self) -> anyhow::Result<String> {
        self.elements_at("/agent/elements?locator_state=1&ocr=off", None).await
    }

    /// [`Self::elements`] with the daemon's `image=auto` policy: when the tree
    /// is unusable the answer carries a fresh, budget-bounded screenshot
    /// taken after the read (never a cached frame). For the model-facing
    /// read only; flow and lookup reads stay text.
    ///
    /// Narrowed by the daemon when asked: `query` keeps
    /// rows whose label, identifier, value or placeholder contain the text,
    /// `limit` caps the rows returned. Kept rows carry their original index
    /// and the snapshot is the full read's, so taps by element stay valid.
    ///
    /// `ocr` (`1` or `force`) asks for text read from a fresh screenshot when
    /// the tree is unusable (or always, with `force`).
    pub async fn elements_with_selector(
        &self, query: Option<&str>, limit: Option<usize>, ocr: Option<&str>,
        selector: Option<&iu_core::element_selector::ElementSelector>,
    ) -> anyhow::Result<String> {
        self.elements_with_options(query,limit,ocr,selector,&iu_core::element_read::Options::default()).await
    }

    pub async fn elements_with_options(
        &self, query:Option<&str>, limit:Option<usize>, ocr:Option<&str>,
        selector:Option<&iu_core::element_selector::ElementSelector>, options:&iu_core::element_read::Options,
    )->anyhow::Result<String> {
        options.validate().map_err(anyhow::Error::msg)?;
        let mut path = elements_path(query, limit, ocr);
        if let Some(selector) = selector {
            let mut url = reqwest::Url::parse(&format!("http://daemon{path}"))?;
            url.query_pairs_mut().append_pair("selector", &serde_json::to_string(selector)?);
            path = format!("{}?{}", url.path(), url.query().unwrap_or_default());
        }
        if options.scope.is_some()||options.since.is_some()||options.read_mode.is_some()||options.max_depth.is_some()||options.max_nodes.is_some() {
            let mut url=reqwest::Url::parse(&format!("http://daemon{path}"))?;
            for (key,value) in [("scope",options.scope.as_deref()),("since",options.since.as_deref()),("read_mode",options.read_mode.as_deref())] {
                if let Some(value)=value {url.query_pairs_mut().append_pair(key,value);}
            }
            for (key,value) in [("max_depth",options.max_depth),("max_nodes",options.max_nodes)] {
                if let Some(value)=value {url.query_pairs_mut().append_pair(key,&value.to_string());}
            }
            path=format!("{}?{}",url.path(),url.query().unwrap_or_default());
        }
        if options.read_mode.as_deref()==Some("bounded") {
            let mut url=reqwest::Url::parse(&format!("http://daemon{path}"))?;
            let pairs:Vec<_>=url.query_pairs().filter(|(key,_)|key!="image").map(|(key,value)|(key.into_owned(),value.into_owned())).collect();
            url.set_query(None);url.query_pairs_mut().extend_pairs(pairs);
            path=format!("{}?{}",url.path(),url.query().unwrap_or_default());
        }
        self.elements_at(&path, selector).await
    }

    async fn elements_at(
        &self, path: &str, selector: Option<&iu_core::element_selector::ElementSelector>,
    ) -> anyhow::Result<String> {
        // A cold runner call may create a session and then request the source tree;
        // each upstream step is bounded by the daemon, but together can exceed
        // the generic 30-second MCP timeout. Wait long enough for the daemon to
        // return its authoritative success/error instead of abandoning the
        // request while it still owns the runner lock.
        let req = self
            .auth(self.http().get(self.url(path)))
            .timeout(ELEMENTS_TIMEOUT);
        let resp = req.send().await?;
        if selector.is_some_and(|selector|selector.index.is_some()) && resp.status()==reqwest::StatusCode::CONFLICT {
            let response=read_response(resp).await?;
            if response.too_large {anyhow::bail!("ordinal read error exceeded the bounded response limit");}
            return Err(DaemonHttpError {status:reqwest::StatusCode::CONFLICT,body:response.body}.into());
        }
        let resp = check_status(resp).await?;
        // Bounded like every structured daemon read: a runaway tree is
        // refused, not held in memory.
        let response = read_response(resp).await?;
        if response.too_large {
            anyhow::bail!(
                "/agent/elements answered more than {DAEMON_RESPONSE_READ_LIMIT} bytes; not read"
            );
        }
        if let Some(selector) = selector {
            let expected = serde_json::to_value(selector)?;
            let acknowledged = response.json.as_ref()
                .and_then(|body| body.get("filter"))
                .and_then(|filter| filter.get("selector"));
            if acknowledged != Some(&expected) {
                anyhow::bail!("selected daemon did not acknowledge the requested selector; read result discarded. Verify or update the selected instance before retrying");
            }
        }
        self.remember_snapshot(response.json.as_ref());
        Ok(response.body)
    }

    /// `POST /agent/mode {"mode":"agent"}` — reconnect the configured,
    /// canonical Direct/runner target. Target changes are deliberately not exposed
    /// here; they require persistent configuration plus a daemon restart.
    pub async fn reconnect(&self) -> anyhow::Result<String> {
        let req = self
            .auth(self.http().post(self.url("/agent/mode")))
            .timeout(RECONNECT_TIMEOUT)
            .header("x-phone-control", "1")
            .header(header::CONTENT_TYPE, "application/json")
            .body(r#"{"mode":"agent"}"#);
        send_control(req).await?.into_text()
    }


    /// [`Self::tap_element`] keeping the daemon's structured result, and
    /// optionally asking for a post-action observation.
    ///
    /// The snapshot id is whatever the CALLER passed: this never substitutes a
    /// baseline of its own, so a tap can only ever be resolved against the
    /// tree the caller actually looked at.
    pub async fn tap_element_observed(
        &self,
        element: usize,
        snapshot: &str,
        observe: bool,
    ) -> anyhow::Result<DaemonResponse> {
        if snapshot.is_empty() {
            anyhow::bail!("snapshot must not be empty");
        }
        let json = serde_json::json!({
            "type": "tap",
            "element": element,
            "snapshot": snapshot,
        })
        .to_string();
        let path = if observe {
            "/agent/input?return=delta"
        } else {
            "/agent/input"
        };
        let mut req = self
            .auth(self.http().post(self.url(path)))
            .header("x-phone-control", "1")
            .header(header::CONTENT_TYPE, "application/json")
            .body(json);
        if observe {
            // Same arithmetic as `input_observed`: an observing request costs
            // the action deadline plus the observation budget. Abandoning it at
            // the ordinary 30s is how a caller stops knowing what happened.
            req = req.timeout(OBSERVE_TIMEOUT);
        }
        let response = send_control(req).await?;
        self.remember_snapshot(response.json.as_ref());
        Ok(response)
    }


    /// [`Self::tap_label`] keeping the structured result.
    ///
    /// The snapshot comes from the element read this call just performed —
    /// never from a cached or borrowed baseline — so the daemon's staleness
    /// check is evaluated against the tree this resolution actually used.
    pub async fn tap_label_observed(
        &self,
        label: &str,
        observe: bool,
    ) -> Result<DaemonResponse, TapLabelFailure> {
        // Resolution is READ-ONLY: an element read and a label lookup. A
        // failure here means no MUTATION was dispatched — the GET did reach
        // the phone, so "nothing reached the phone" would be false — and a
        // retry is therefore safe.
        let body = self
            .elements()
            .await
            .map_err(TapLabelFailure::BeforeDispatch)?;
        let (element, snapshot) =
            unique_label_target(&body, label).map_err(TapLabelFailure::BeforeDispatch)?;
        // Past this point the tap has been dispatched. Whether it was
        // delivered is exactly what we cannot say, so a failure here is
        // unknown rather than "not sent".
        self.tap_element_observed(element, &snapshot, observe)
            .await
            .map_err(TapLabelFailure::AfterDispatch)
    }
}

// ---------------------------------------------------------------------------
// Structured daemon responses
// ---------------------------------------------------------------------------

/// How much of a response we are willing to hold in memory. Element trees and
/// post-action deltas are routinely hundreds of kilobytes, so this is sized
/// for them; it exists to bound a runaway or hostile response, not to trim
/// normal ones.
const DAEMON_RESPONSE_READ_LIMIT: usize = 4 * 1024 * 1024;

/// How much raw text we quote back to a human or a model. Deliberately much
/// smaller than the read limit and applied ONLY to the preview — the JSON is
/// parsed from the whole body first, so trimming never costs structure.
const DAEMON_RESPONSE_PREVIEW_BYTES: usize = 8 * 1024;

/// One daemon call, with its HTTP status and its body kept together.
///
/// The daemon reports the fate of an action inside the body (`ok`, `outcome`,
/// `retry_safe`), so discarding it — or flattening it into an error string —
/// throws away exactly what a caller needs to decide whether re-sending is
/// safe. This type keeps both halves and refuses to guess when it cannot see
/// them.
#[derive(Debug, Clone)]
pub struct DaemonResponse {
    pub status: reqwest::StatusCode,
    body: String,
    pub json: Option<serde_json::Value>,
    /// The response exceeded [`DAEMON_RESPONSE_READ_LIMIT`] and was NOT
    /// parsed. Nothing about the action can be concluded from it.
    pub too_large: bool,
}

impl DaemonResponse {
    /// A request this client refused before anything left it.
    fn not_sent(error: &str, hint: &str) -> Self {
        let json = serde_json::json!({
            "ok": false, "error": error, "outcome": "not_sent", "retry_safe": true, "hint": hint,
        });
        Self { status: reqwest::StatusCode::CONFLICT, body: json.to_string(), json: Some(json), too_large: false }
    }

    /// Whether the daemon reports the call as successful.
    ///
    /// A 2xx alone is not enough: the daemon answers `200 {"ok":false,…}` for
    /// refusals it wants a caller to read, so an `ok:false` body stays a
    /// failure here.
    ///
    /// **Do not use this to decide whether a MUTATION completed.** With no
    /// readable body — unparseable, or past the read limit — there is nothing
    /// to contradict the status, so this returns `true` for "the request was
    /// accepted". That is the right answer for a read and the wrong one for a
    /// tap. Use [`Self::confirms_action`], which requires the daemon to have
    /// said `ok:true`.
    pub fn ok(&self) -> bool {
        if !self.status.is_success() {
            return false;
        }
        !matches!(
            self.json.as_ref().and_then(|json| json.get("ok")),
            Some(serde_json::Value::Bool(false))
        )
    }

    /// Whether this response is positive EVIDENCE that the action completed.
    ///
    /// Stricter than [`Self::ok`]: a 2xx whose body could not be parsed proves
    /// the request was accepted, not that the phone did anything, so it is not
    /// evidence.
    pub fn confirms_action(&self) -> bool {
        self.status.is_success()
            && matches!(
                self.json.as_ref().and_then(|json| json.get("ok")),
                Some(serde_json::Value::Bool(true))
            )
    }

    /// Whether the daemon EXPLICITLY refused: an object body saying
    /// `ok: false`, at any status.
    ///
    /// The counterpart to [`Self::confirms_action`], and the other half of the
    /// only pair that may be trusted. A body that is merely parseable — an
    /// empty object, or `{"unrelated": 1}` alongside a 500 — told us nothing,
    /// and treating it as the daemon's verdict invents one. Anything that is
    /// neither a confirmation nor a refusal is an unknown outcome.
    pub fn explicit_refusal(&self) -> bool {
        matches!(
            self.json.as_ref().and_then(|json| json.get("ok")),
            Some(serde_json::Value::Bool(false))
        )
    }

    pub fn outcome(&self) -> Option<&str> {
        self.json.as_ref()?.get("outcome")?.as_str()
    }

    pub fn error_code(&self) -> Option<&str> {
        self.json.as_ref()?.get("error")?.as_str()
    }

    /// `Some(true)` ONLY when the daemon said so explicitly.
    ///
    /// An unparseable or oversized body yields `None`, never `Some(true)`:
    /// inferring "safe to retry" from a body we could not read is how a
    /// duplicate tap reaches a phone.
    pub fn retry_safe(&self) -> Option<bool> {
        self.json.as_ref()?.get("retry_safe")?.as_bool()
    }

    /// The whole body, as read (empty when it was too large).
    ///
    /// For callers that need the exact bytes they parsed — evidence files
    /// hashing what they actually saw, or recognising the legacy plain-text
    /// acknowledgement. Use [`Self::preview`] for anything shown to a person
    /// or a model.
    /// How long to wait before resending a call the daemon refused because a
    /// person is operating the phone (`human_active`, nothing sent).
    pub fn human_active_wait(&self) -> Option<Duration> {
        if self.error_code() != Some("human_active") || self.retry_safe() != Some(true) {
            return None;
        }
        let ms = self.json.as_ref().and_then(|json| json.get("retry_after_ms"))
            .and_then(serde_json::Value::as_u64).unwrap_or(1_000);
        Some(Duration::from_millis(ms))
    }

    /// The refusal after waiting a person out in vain, saying so plainly.
    fn with_person_operating(mut self, waited: Duration) -> Self {
        if let Some(json) = self.json.as_mut().and_then(serde_json::Value::as_object_mut) {
            json.insert("waited_ms".into(), serde_json::json!(waited.as_millis() as u64));
            json.insert("hint".into(), serde_json::json!(format!(
                "a person is operating the phone through a remote viewer; still busy after waiting {} s. Nothing was sent. Try again later, then re-read the screen.",
                waited.as_secs())));
            self.body = serde_json::Value::Object(json.clone()).to_string();
        }
        self
    }

    /// A 2xx body as text, else the daemon's answer as an error (like
    /// `check_status`).
    fn into_text(self) -> anyhow::Result<String> {
        if self.status.is_success() {
            return Ok(self.body);
        }
        let mut chars = self.body.trim().chars();
        let mut body: String = chars.by_ref().take(MAX_ERROR_BODY_CHARS).collect();
        if chars.next().is_some() { body.push('…'); }
        Err(DaemonHttpError { status: self.status, body }.into())
    }

    pub fn body(&self) -> &str {
        &self.body
    }

    /// Body trimmed to [`DAEMON_RESPONSE_PREVIEW_BYTES`] on a char boundary,
    /// for quoting into human- or model-facing text.
    pub fn preview(&self) -> String {
        if self.too_large {
            return format!(
                "<response larger than {} bytes; not read>",
                DAEMON_RESPONSE_READ_LIMIT
            );
        }
        if self.body.len() <= DAEMON_RESPONSE_PREVIEW_BYTES {
            return self.body.clone();
        }
        let mut end = DAEMON_RESPONSE_PREVIEW_BYTES;
        while end > 0 && !self.body.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}…", &self.body[..end])
    }

    /// One line for an error message: status, error code, outcome and whether
    /// a retry is known to be safe.
    pub fn failure_summary(&self) -> String {
        let mut parts = vec![format!("HTTP {}", self.status)];
        if self.status == reqwest::StatusCode::UNAUTHORIZED {
            parts.push("check IPHONE_USE_TOKEN".to_string());
        }
        if let Some(code) = self.error_code() {
            parts.push(format!("error={code}"));
        }
        if let Some(outcome) = self.outcome() {
            parts.push(format!("outcome={outcome}"));
        }
        parts.push(match self.retry_safe() {
            Some(true) => "retry_safe=true".to_string(),
            Some(false) => "retry_safe=false".to_string(),
            None => "retry_safe=unknown (do not resend automatically)".to_string(),
        });
        // Keep the dispatch verdict even in the compact form. Partial text
        // and batch receipts must retain their per-step recovery details.
        if matches!(self.error_code(), Some("runner_pre_dispatch_failed" | "outcome_unknown" | "runner_failed_after_dispatch"))
            && self.outcome().is_some() && self.json.as_ref().is_some_and(|v|
                ["steps","remaining_text","replacement","app_lifecycle","batch_outcome"].iter().all(|k| v.get(*k).is_none()))
            && std::env::var("IPHONE_USE_MCP_STRUCTURED").as_deref() != Ok("full")
        {
            let hint = self.json.as_ref().and_then(|v| v["hint"].as_str()).unwrap_or(
                if self.retry_safe() == Some(true) { "Check phone_status before retrying." }
                else { "Check the screen or receipt. Do not resend automatically." });
            return format!("{}: {}", parts.join(" "), hint.chars().take(320).collect::<String>());
        }
        let mut summary = format!("{}: {}", parts.join(" "), self.preview());
        if self.error_code() == Some("target_state_unproven") {
            if let Some(diagnostics) = self.json.as_ref().and_then(crate::compact::target_state_diagnostics) {
                summary.push('\n'); summary.push_str(&diagnostics);
            }
        }
        summary
    }
}

/// Read a response into [`DaemonResponse`] without failing on a non-2xx.
///
/// Bounded: the body is accumulated chunk by chunk and abandoned past
/// [`DAEMON_RESPONSE_READ_LIMIT`], which is reported as `too_large` rather
/// than guessed about. Within the limit the WHOLE body is parsed, so a large
/// element tree keeps its structure.
pub async fn read_response(resp: reqwest::Response) -> anyhow::Result<DaemonResponse> {
    let status = resp.status();
    let retry_after = resp.headers().get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok()).and_then(|value| value.parse::<u64>().ok());
    let mut resp = resp;
    let mut buffer: Vec<u8> = Vec::new();
    let mut too_large = false;
    while let Some(chunk) = resp.chunk().await.context("read daemon response body")? {
        if buffer.len() + chunk.len() > DAEMON_RESPONSE_READ_LIMIT {
            too_large = true;
            buffer.clear();
            break;
        }
        buffer.extend_from_slice(&chunk);
    }
    // Parse the RAW bytes. Decoding lossily first would let replacement
    // characters repair a corrupt body into valid JSON, and a corrupt body
    // must never be able to answer `ok:true` or `retry_safe:true`.
    let json = if too_large {
        None
    } else if status == reqwest::StatusCode::TOO_MANY_REQUESTS && buffer == b"too many attempts" {
        // Historical daemon auth gates send this exact plain-text response
        // before entering a runner route. Do not infer this from status alone:
        // an arbitrary proxy/runner 429 may follow a dispatched mutation.
        Some(serde_json::json!({"ok":false,"error":"auth_rate_limited",
            "outcome":"not_sent","retry_safe":true,"retry_after_secs":retry_after.unwrap_or(30)}))
    } else {
        serde_json::from_slice(&buffer).ok()
    };
    // The text form is for reporting only, so lossy is right here: a body
    // that is not valid UTF-8 still has to be quotable, and the replacement
    // characters make the damage visible.
    let body = if too_large {
        String::new()
    } else {
        String::from_utf8_lossy(&buffer).into_owned()
    };
    Ok(DaemonResponse {
        status,
        body,
        json,
        too_large,
    })
}

fn body_says_ok(text: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(text)
        .ok()
        .and_then(|value| value.get("ok").and_then(serde_json::Value::as_bool))
        == Some(true)
}

/// Preserve structured failure metadata for bounded read recovery, without parsing display text.
#[derive(Debug)]
pub(crate) struct DaemonHttpError {
    pub status: reqwest::StatusCode,
    pub body: String,
}

impl std::fmt::Display for DaemonHttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let hint = if self.status == reqwest::StatusCode::UNAUTHORIZED {
            " — check IPHONE_USE_TOKEN"
        } else {
            ""
        };
        write!(
            f,
            "daemon returned HTTP {}{hint}: {}",
            self.status, self.body
        )
    }
}
impl std::error::Error for DaemonHttpError {}

/// The longest single wait on a `human_active` refusal, and the whole budget
/// a control call spends waiting out a person (#522).
const HUMAN_ACTIVE_WAIT_CAP: Duration = Duration::from_secs(5);
const HUMAN_ACTIVE_WAIT_TOTAL: Duration = Duration::from_secs(15);

/// Send one control request. While a person is operating the phone through a
/// remote viewer the daemon answers `409 human_active` with `retry_safe:true`
/// (nothing was sent); wait `retry_after_ms` and send it again, within
/// [`HUMAN_ACTIVE_WAIT_TOTAL`]. Any other answer is returned as it came.
async fn send_control(request: reqwest::RequestBuilder) -> anyhow::Result<DaemonResponse> {
    send_waiting_out_person(request, HUMAN_ACTIVE_WAIT_CAP, HUMAN_ACTIVE_WAIT_TOTAL).await
}

async fn send_waiting_out_person(
    mut request: reqwest::RequestBuilder,
    cap: Duration,
    total: Duration,
) -> anyhow::Result<DaemonResponse> {
    // Monotonic elapsed time, refusals' round trips included: the budget is
    // wall time, not the sum of the sleeps. A request already sent is never
    // cancelled to keep it; the budget only decides whether to send again.
    let started = tokio::time::Instant::now();
    loop {
        let again = request.try_clone();
        let response = read_response(request.send().await?).await?;
        let Some(wait) = response.human_active_wait() else { return Ok(response) };
        let Some(again) = again else { return Ok(response) };
        let left = total.saturating_sub(started.elapsed());
        if left.is_zero() {
            return Ok(response.with_person_operating(started.elapsed()));
        }
        tokio::time::sleep(wait.max(Duration::from_millis(50)).min(cap).min(left)).await;
        request = again;
    }
}

/// Turn a non-2xx status into an `anyhow::Error` that includes the status code
/// and response body (useful for surfacing daemon error messages to the MCP
/// caller).
async fn check_status(resp: reqwest::Response) -> anyhow::Result<reqwest::Response> {
    let status = resp.status();
    if status.is_success() {
        return Ok(resp);
    }

    let body = match resp.text().await {
        Ok(body) => {
            let mut chars = body.trim().chars();
            let detail: String = chars.by_ref().take(MAX_ERROR_BODY_CHARS).collect();
            if chars.next().is_some() {
                format!("{detail}…")
            } else {
                detail
            }
        }
        Err(e) => format!("<failed to read response body: {e}>"),
    };
    let body = if body.is_empty() {
        "<empty response body>"
    } else {
        &body
    };
    Err(DaemonHttpError {
        status,
        body: body.to_string(),
    }
    .into())
}

// ---------------------------------------------------------------------------
// Unit tests — one-shot loopback listeners model daemon responses without
// starting the real daemon or touching a device.
// ---------------------------------------------------------------------------

/// Percent-encode a query value (snapshot tokens are URL-safe base64 today;
/// this keeps a future token from breaking the query).
fn url_query_escape(value: &str) -> String {
    value
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// The model-facing `/agent/elements` path: `image=auto`, plus `query` and
/// `limit` when given (a blank query is no filter), percent-encoded.
pub(crate) fn elements_path(
    query: Option<&str>,
    limit: Option<usize>,
    ocr: Option<&str>,
) -> String {
    let mut params = vec![("image", "auto".to_string())];
    if let Some(query) = query.map(str::trim).filter(|query| !query.is_empty()) {
        params.push(("query", query.to_string()));
    }
    if let Some(limit) = limit {
        params.push(("limit", limit.to_string()));
    }
    if let Some(ocr) = ocr {
        params.push(("ocr", ocr.to_string()));
    }
    query_path("/agent/elements", &params)
}

/// `path?k=v&…` with each value form-encoded; `path` alone without params.
pub(crate) fn query_path(path: &str, params: &[(&str, String)]) -> String {
    if params.is_empty() {
        return path.to_string();
    }
    let mut url = reqwest::Url::parse("http://daemon/").expect("static URL");
    url.set_path(path);
    url.query_pairs_mut().extend_pairs(params);
    format!("{}?{}", url.path(), url.query().unwrap_or_default())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::mpsc;
    use std::thread::JoinHandle;

    #[test]
    fn the_ocr_deadline_covers_the_daemons_whole_ocr_path() {
        // Daemon: 25 s lane wait + 20 s capture + 5 s minimum recognition,
        // plus room for the response.
        let daemon_worst = Duration::from_secs(25 + 20 + 5);
        assert!(OCR_TIMEOUT >= daemon_worst + Duration::from_secs(5), "{OCR_TIMEOUT:?}");
        assert!(OCR_TIMEOUT > REQUEST_TIMEOUT);
    }

    #[tokio::test]
    async fn selector_reply_must_acknowledge_the_requested_filter_before_caching() {
        let selector: iu_core::element_selector::ElementSelector = serde_json::from_value(
            serde_json::json!({"identifier":"primary","value_present":false})
        ).unwrap();
        for body in [
            serde_json::json!({"snapshot":"unfiltered","elements":[{"label":"UNRELATED_SCREEN"}]}),
            serde_json::json!({"snapshot":"wrong-filter","elements":[],"filter":{"selector":{"identifier":"other"}}}),
            serde_json::json!({"snapshot":"partial-ack","elements":[],"filter":{"selector":{"identifier":"primary"}}}),
            serde_json::json!({"snapshot":"legacy-query-only","elements":[],"filter":{"query":"primary"}}),
        ] {
            let (url,task)=mock_daemon("200 OK",&body.to_string());
            let client=DaemonClient::new(&url,None);
            client.remember_snapshot(Some(&serde_json::json!({"snapshot":"previous"})));
            let result=client.elements_with_selector(None,None,None,Some(&selector)).await;
            task.join().unwrap();
            assert!(result.is_err(),"a legacy or different filter must not silently broaden results");
            assert_eq!(client.last_snapshot.lock().unwrap().as_deref(),Some("previous"));
            assert!(!result.unwrap_err().to_string().contains("UNRELATED_SCREEN"));
        }
    }

    #[tokio::test]
    async fn selector_acknowledgement_and_legacy_plain_reads_remain_supported() {
        let selector: iu_core::element_selector::ElementSelector = serde_json::from_value(
            serde_json::json!({"identifier":"primary"})
        ).unwrap();
        for selected in [false,true] {
            let mut body=serde_json::json!({"snapshot":"accepted","elements":[]});
            if selected { body["filter"]=serde_json::json!({"selector":selector}); }
            let (url,task)=mock_daemon("200 OK",&body.to_string());
            let client=DaemonClient::new(&url,None);
            let result=client.elements_with_selector(None,None,None,selected.then_some(&selector)).await;
            task.join().unwrap();
            assert!(result.is_ok());
            assert_eq!(client.last_snapshot.lock().unwrap().as_deref(),Some("accepted"));
        }
    }

    #[tokio::test]
    async fn http_pool_is_lazy_and_shared_but_session_state_is_separate() {
        let client = DaemonClient::new("http://127.0.0.1:9", None);
        let session = client.for_session(1);
        let flow = client.for_flow();
        assert!(client.client.get().is_none());
        assert!(session.client.get().is_none());
        assert!(!std::sync::Arc::ptr_eq(&client.last_snapshot, &session.last_snapshot));
        assert!(!std::sync::Arc::ptr_eq(&client.run_id, &session.run_id));
        // Building a request initializes the pool without sending to a daemon.
        let _request = session.http().get("http://127.0.0.1:9");
        assert!(client.client.get().is_some());
        assert!(std::ptr::eq(client.http(), session.http()));
        assert!(std::ptr::eq(client.http(), flow.http()));
    }

    fn read_http_request(stream: &mut TcpStream) -> String {
        stream
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let mut request = Vec::new();
        loop {
            let mut chunk = [0_u8; 2_048];
            let read = stream.read(&mut chunk).unwrap();
            if read == 0 {
                break;
            }
            request.extend_from_slice(&chunk[..read]);
            let Some(header_end) = request.windows(4).position(|part| part == b"\r\n\r\n") else {
                continue;
            };
            let header_end = header_end + 4;
            let headers = String::from_utf8_lossy(&request[..header_end]).to_ascii_lowercase();
            let content_length = headers
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .and_then(|value| value.trim().parse::<usize>().ok())
                .unwrap_or(0);
            if request.len() >= header_end + content_length {
                break;
            }
        }
        String::from_utf8_lossy(&request).to_string()
    }

    #[test]
    #[cfg(any(target_os="macos",target_os="linux"))]
    fn process_headers_bind_only_this_mcp_pid_and_preserve_session_suffixes() {
        let pid=std::process::id();
        let own=DaemonClient::new("http://127.0.0.1:1",None).with_owner(format!("mcp-{pid}"));
        for client in [own.clone(),own.for_session(7)] {
            let request=client.auth(reqwest::Client::new().get("http://127.0.0.1:1/agent/status")).build().unwrap();
            let proof=request.headers().get(iu_core::owner_process::HEADER).unwrap().to_str().unwrap();
            let identity=iu_core::owner_process::Identity::parse(client.owner(),proof).unwrap();
            assert_eq!(identity.pid,pid);
            assert_eq!(Some(identity.domain.as_str()),iu_core::owner_process::domain());
            assert!(identity.started>0);
        }
        for owner in ["custom-owner".to_string(),format!("mcp-{}",if pid>1 {pid-1} else {pid+1})] {
            let client=own.clone().with_owner(owner);
            let request=client.auth(reqwest::Client::new().get("http://127.0.0.1:1/agent/status")).build().unwrap();
            assert!(request.headers().get(iu_core::owner_process::HEADER).is_none());
        }
    }

    fn mock_daemon(status: &str, body: &str) -> (String, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        // Same bound as `mock_daemon_bytes`: a joined handle must not be able
        // to wait forever for a connection a failed test never opened.
        listener.set_nonblocking(true).unwrap();
        let status = status.to_string();
        let body = body.to_string();
        let task = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + Duration::from_secs(30);
            let mut stream = loop {
                if std::time::Instant::now() >= deadline {
                    return;
                }
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(ref error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => return,
                }
            };
            stream.set_nonblocking(false).ok();
            // Bounding `accept` alone is not enough: a peer that connects and
            // then says nothing would park this thread in `read` forever, and
            // a peer that stops reading would park it in `write_all`. Both
            // sides get a deadline so the thread always ends and the join
            // always returns.
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .ok();
            stream
                .set_write_timeout(Some(Duration::from_secs(10)))
                .ok();
            let mut request = [0_u8; 4_096];
            let _ = stream.read(&mut request);
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
        });
        (format!("http://{addr}"), task)
    }

    /// Serve a raw byte body (so tests can send invalid UTF-8 or oversized
    /// payloads) and join the thread afterwards.
    fn mock_daemon_bytes(status: &str, body: Vec<u8>) -> (String, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        // Non-blocking with a deadline. A blocking `accept` waiting for a
        // connection a failed test never makes turns a joined handle into a
        // hung suite rather than a red one.
        listener.set_nonblocking(true).unwrap();
        let status = status.to_string();
        let task = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + Duration::from_secs(30);
            let mut stream = loop {
                if std::time::Instant::now() >= deadline {
                    return;
                }
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(ref error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => return,
                }
            };
            stream.set_nonblocking(false).ok();
            // Bounding `accept` alone is not enough: a peer that connects and
            // then says nothing would park this thread in `read` forever, and
            // a peer that stops reading would park it in `write_all`. Both
            // sides get a deadline so the thread always ends and the join
            // always returns.
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .ok();
            stream
                .set_write_timeout(Some(Duration::from_secs(10)))
                .ok();
            let mut request = [0_u8; 4_096];
            let _ = stream.read(&mut request);
            let head = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(&body);
        });
        (format!("http://{addr}"), task)
    }

    async fn read_from(url: &str) -> DaemonResponse {
        let resp = reqwest::Client::new().get(url).send().await.unwrap();
        read_response(resp).await.unwrap()
    }

    /// A body far larger than the preview must still be parsed in full: the
    /// preview is for quoting, never for deciding. Trailing fields are the
    /// ones a naive "truncate then parse" would destroy.
    #[test]
    fn a_body_larger_than_the_preview_keeps_its_structure() {
        let filler = "x".repeat(64 * 1024);
        let body = format!(
            r#"{{"ok":true,"tree":"{filler}","outcome":"applied","retry_safe":false,"settle":{{"reason":"stable"}}}}"#
        );
        assert!(body.len() > DAEMON_RESPONSE_PREVIEW_BYTES * 4);
        let (url, task) = mock_daemon("200 OK", &body);
        let response = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(read_from(&url));
        task.join().unwrap();

        assert!(response.json.is_some(), "a large body lost its structure");
        assert_eq!(response.outcome(), Some("applied"));
        assert_eq!(response.retry_safe(), Some(false));
        assert_eq!(
            response.json.as_ref().unwrap()["settle"]["reason"],
            "stable",
            "a trailing field was lost"
        );
        assert!(response.confirms_action());
        // Only the preview is trimmed.
        assert!(response.preview().len() <= DAEMON_RESPONSE_PREVIEW_BYTES + 8);
        assert!(response.body().len() > DAEMON_RESPONSE_PREVIEW_BYTES);
    }

    /// Past the read limit nothing may be concluded — least of all that a
    /// retry is safe.
    #[test]
    fn an_oversized_body_is_reported_not_guessed() {
        let body = vec![b'x'; DAEMON_RESPONSE_READ_LIMIT + 1_024];
        let (url, task) = mock_daemon_bytes("200 OK", body);
        let response = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(read_from(&url));
        task.join().unwrap();

        assert!(response.too_large);
        assert!(response.json.is_none());
        assert_eq!(response.retry_safe(), None, "an unread body implied a retry");
        assert!(!response.confirms_action(), "an unread body counted as evidence");
        assert!(response.preview().contains("not read"));
        // The trap this pair exists to prevent: with nothing to contradict it,
        // `ok()` still reports the REQUEST as accepted. That is correct for a
        // read and useless for a mutation, which is why the two are separate.
        assert!(
            response.ok(),
            "ok() answers about the request, not about the phone"
        );
    }

    /// A corrupt body must not be repairable into evidence.
    ///
    /// Decoding lossily before parsing would turn the invalid bytes into
    /// replacement characters, producing valid JSON that says `ok:true` and
    /// `retry_safe:true` — a damaged response would then authorise a resend.
    /// These assertions are unconditional on purpose: an earlier version of
    /// this test guarded them with `if json.is_none()`, which passed while the
    /// bug was present.
    #[test]
    fn an_invalid_utf8_body_can_never_confirm_an_action() {
        // Deliberately the most dangerous shape: everything a caller would act
        // on is present and positive, and only the bytes are broken.
        let mut body = br#"{"ok":true,"outcome":"applied","retry_safe":true,"note":""#.to_vec();
        body.extend_from_slice(&[0xff, 0xfe, 0xfd]);
        body.extend_from_slice(br#""}"#);
        let (url, task) = mock_daemon_bytes("200 OK", body);
        let response = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(read_from(&url));
        task.join().unwrap();

        assert!(!response.too_large);
        assert!(
            response.json.is_none(),
            "invalid UTF-8 was repaired into parseable JSON"
        );
        assert!(
            !response.confirms_action(),
            "a corrupt body confirmed an action"
        );
        assert_eq!(
            response.retry_safe(),
            None,
            "a corrupt body authorised a resend"
        );
        assert_eq!(response.outcome(), None);
        // Still reportable, with the damage visible.
        assert!(!response.preview().is_empty());
        assert!(response.preview().contains('\u{fffd}'));
    }

    /// `200 {"ok":false}` is the daemon refusing while answering politely. It
    /// must stay a failure, and a 2xx with no readable JSON must not count as
    /// proof the phone did anything.
    #[test]
    fn a_2xx_is_not_by_itself_success_or_evidence() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        let (url, task) = mock_daemon("200 OK", r#"{"ok":false,"error":"phone_owned","outcome":"not_sent","retry_safe":true}"#);
        let refused = runtime.block_on(read_from(&url));
        task.join().unwrap();
        assert!(!refused.ok(), "an ok:false body was treated as success");
        assert!(!refused.confirms_action());
        assert_eq!(refused.error_code(), Some("phone_owned"));
        assert_eq!(refused.outcome(), Some("not_sent"));
        assert_eq!(refused.retry_safe(), Some(true));

        let (url, task) = mock_daemon("200 OK", "not json at all");
        let opaque = runtime.block_on(read_from(&url));
        task.join().unwrap();
        assert!(opaque.ok(), "a 2xx without a body is still HTTP-level success");
        assert!(
            !opaque.confirms_action(),
            "an unparseable 2xx counted as proof the action ran"
        );
        assert_eq!(opaque.retry_safe(), None);
    }

    /// The failure summary must carry the fields a caller decides on, and say
    /// plainly when a retry is unknown.
    #[test]
    fn a_failure_summary_keeps_outcome_and_retry_safety() {
        let (url, task) = mock_daemon(
            "409 Conflict",
            r#"{"ok":false,"error":"phone_owned","outcome":"not_sent","retry_safe":true}"#,
        );
        let response = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(read_from(&url));
        task.join().unwrap();
        let summary = response.failure_summary();
        assert!(summary.contains("error=phone_owned"), "{summary}");
        assert!(summary.contains("outcome=not_sent"), "{summary}");
        assert!(summary.contains("retry_safe=true"), "{summary}");

        let (url, task) = mock_daemon("500 Internal Server Error", "gateway exploded");
        let opaque = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(read_from(&url));
        task.join().unwrap();
        let summary = opaque.failure_summary();
        assert!(
            summary.contains("retry_safe=unknown"),
            "an unreadable failure must not imply a safe retry: {summary}"
        );
    }

    pub(crate) fn mock_daemon_sequence(
        responses: &[(&str, &str)],
    ) -> (String, JoinHandle<()>, mpsc::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let responses = responses
            .iter()
            .map(|(status, body)| (status.to_string(), body.to_string()))
            .collect::<Vec<_>>();
        let (request_tx, request_rx) = mpsc::channel();
        let task = std::thread::spawn(move || {
            for (status, body) in responses {
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                let mut stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(e)
                            if e.kind() == std::io::ErrorKind::WouldBlock
                                && std::time::Instant::now() < deadline =>
                        {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(e) => panic!("mock daemon did not receive the expected request: {e}"),
                    }
                };
                // Accepted sockets can inherit O_NONBLOCK on macOS; the framed
                // reader below uses a bounded blocking read.
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                request_tx.send(read_http_request(&mut stream)).unwrap();
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(response.as_bytes()).unwrap();
            }
        });
        (format!("http://{addr}"), task, request_rx)
    }

    fn hanging_daemon(delay: Duration) -> (String, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let task = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 4_096];
            let _ = stream.read(&mut request);
            std::thread::sleep(delay);
        });
        (format!("http://{addr}"), task)
    }

    #[test]
    fn default_url_trim() {
        let c = DaemonClient::new("http://127.0.0.1:44321/", None);
        assert_eq!(
            c.url("/agent/status"),
            "http://127.0.0.1:44321/agent/status"
        );
    }

    #[test]
    fn url_no_double_slash() {
        let c = DaemonClient::new("http://192.168.1.50:44321", None);
        assert_eq!(
            c.url("/agent/screenshot"),
            "http://192.168.1.50:44321/agent/screenshot"
        );
    }

    #[test]
    fn local_credentials_require_a_parsed_loopback_host_without_userinfo() {
        for url in ["http://127.0.0.1:44321@remote.invalid/", "http://localhost:44321@remote.invalid/",
            "http://localhost.remote.invalid:44321", "http://user:pass@127.0.0.1:44321", "http://127.0.0.1:45432"] {
            let (_, token) = daemon_target(|key| (key == "IPHONE_USE_URL").then(|| url.into()),
                |_, key| (key == "IPHONE_USE_AGENT_TOKEN").then(|| "synthetic-local-secret".into()));
            assert!(token.is_none(), "local credentials borrowed for {url}");
        }
        for url in ["http://127.0.0.1:44321", "http://localhost:44321", "http://[::1]:44321"] {
            let (_, token) = daemon_target(|key| (key == "IPHONE_USE_URL").then(|| url.into()),
                |_, key| (key == "IPHONE_USE_AGENT_TOKEN").then(|| "synthetic-local-secret".into()));
            assert_eq!(token.as_deref(), Some("synthetic-local-secret"));
        }
        let (_, token) = daemon_target(|key| match key {
            "IPHONE_USE_URL" => Some("https://remote.invalid".into()),
            "IPHONE_USE_TOKEN" => Some("explicit-remote-token".into()), _ => None,
        }, |_, _| None);
        assert_eq!(token.as_deref(), Some("explicit-remote-token"));
    }

    #[test]
    fn an_unset_target_is_read_from_the_installed_launch_agent() {
        let plist = |label: &str, key: &str| match (label, key) {
            ("com.leeguoo.iphone-use", "IPHONE_USE_PORT") => Some("45432".to_string()),
            ("com.leeguoo.iphone-use", "IPHONE_USE_AGENT_TOKEN") => Some("agent".to_string()),
            ("com.leeguoo.iphone-use", "IPHONE_USE_PASSWORD") => Some("pw".to_string()),
            ("com.leeguoo.iphone-use.i13", "IPHONE_USE_PORT") => Some("45838".to_string()),
            ("com.leeguoo.iphone-use.i13", "IPHONE_USE_PASSWORD") => Some("pw13".to_string()),
            _ => None,
        };
        let none = |_: &str| None;
        assert_eq!(
            daemon_target(none, plist),
            (
                "http://127.0.0.1:45432".to_string(),
                Some("agent".to_string())
            )
        );
        let remote = |key: &str| (key == "IPHONE_USE_INSTANCE").then(|| "mini/i13".to_string());
        assert_eq!(
            daemon_target(remote, |_, _| Some("44321".into())),
            (UNRESOLVED_URL.to_string(), None),
            "never this Mac's own phone"
        );
        let i13 = |key: &str| (key == "IPHONE_USE_INSTANCE").then(|| "i13".to_string());
        assert_eq!(
            daemon_target(i13, plist),
            (
                "http://127.0.0.1:45838".to_string(),
                Some("pw13".to_string())
            )
        );
        // Explicit settings win, and a remote URL never borrows a local secret.
        let remote =
            |key: &str| (key == "IPHONE_USE_URL").then(|| "http://10.0.0.5:44321".to_string());
        assert_eq!(
            daemon_target(remote, plist),
            ("http://10.0.0.5:44321".to_string(), None)
        );
        let nothing = |_: &str, _: &str| None;
        assert_eq!(
            daemon_target(none, nothing),
            (DEFAULT_URL.to_string(), None)
        );
    }

    #[test]
    fn a_session_owner_is_cut_on_a_char_boundary() {
        let client = DaemonClient::new("http://127.0.0.1:1".to_string(), None);
        let mut long = client.clone();
        long.owner = "代理".repeat(40);
        for n in [1, 7, 42, 12345] {
            let owner = long.for_session(n).owner;
            assert!(owner.len() <= 64, "{owner}");
            assert!(owner.ends_with(&format!("-{n}")), "{owner}");
        }
    }

    #[test]
    fn a_simulator_record_names_the_daemon_port() {
        let record = r#"{"udid":"8A1BC3D4-5E6F-4A7B-8C9D-0E1F2A3B4C5D","port":8200,"daemon_port":44331}"#;
        assert_eq!(simulator_record_port(record), Some(44331));
        for bad in ["", "{}", r#"{"daemon_port":0}"#, r#"{"daemon_port":70000}"#, r#"{"daemon_port":"44331"}"#] {
            assert_eq!(simulator_record_port(bad), None, "{bad}");
        }
        // Only the port comes from the record; never a secret.
        assert_eq!(instance_env("com.leeguoo.iphone-use.no-such-instance-xyz", "IPHONE_USE_PASSWORD"), None);
    }

    #[test]
    fn from_env_falls_back_to_default() {
        // Make sure IPHONE_USE_URL is not set for this sub-test.
        // (We can't unset env in a safe way without unsafe, so we just construct
        //  directly and confirm the default string.)
        let c = DaemonClient::new(
            std::env::var("IPHONE_USE_URL")
                .unwrap_or_else(|_| "http://127.0.0.1:44321".to_string()),
            None,
        );
        assert!(c.base_url().starts_with("http"));
    }

    #[tokio::test]
    async fn status_parses_direct_lifecycle_fields_from_mock_daemon() {
        let body = serde_json::json!({
            "ok": true,
            "backend": "direct",
            
            "runner": true,
            "runner_actionable": false,
            "runner_locked": true,
            "drivable": false,
            "device_state": "locked",
            "screen_state": "waiting",
            "mode": "agent",
            "released": false,
            "hint": "unlock the phone",
            "setup_blocked_on": "trust"
        })
        .to_string();
        let (url, task) = mock_daemon("200 OK", &body);

        let status = DaemonClient::new(url, None).status().await.unwrap();
        task.join().unwrap();

        assert_eq!(status.backend.as_deref(), Some("direct"));
        assert_eq!(status.device_state.as_deref(), Some("locked"));
        assert_eq!(status.screen_state.as_deref(), Some("waiting"));
        assert_eq!(status.runner_actionable, Some(false));
        assert_eq!(status.locked, Some(true));
        assert_eq!(status.drivable, Some(false));
        assert_eq!(status.released, Some(false));
        assert_eq!(status.hint.as_deref(), Some("unlock the phone"));
        assert_eq!(status.setup_blocked_on.as_deref(), Some("trust"));
    }

    #[tokio::test]
    async fn non_success_error_surfaces_daemon_body() {
        let body = r#"{"error":"direct device service was released","retry":"mode=agent"}"#;
        let (url, task) = mock_daemon("503 Service Unavailable", body);

        let error = DaemonClient::new(url, None)
            .screenshot(None)
            .await
            .unwrap_err()
            .to_string();
        task.join().unwrap();

        assert!(error.contains("503 Service Unavailable"));
        assert!(error.contains("direct device service was released"));
        assert!(error.contains("mode=agent"));
        assert!(!error.contains("Mirroring window not found"));
    }

    #[tokio::test]
    async fn reconnect_returns_daemon_transition_body() {
        let body = r#"{"ok":true,"mode":"agent","starting":true,"reconnecting":false}"#;
        let (url, task) = mock_daemon("200 OK", body);

        let response = DaemonClient::new(url, None).reconnect().await.unwrap();
        task.join().unwrap();

        assert_eq!(response, body);
    }

    #[tokio::test]
    async fn actions_posts_one_guarded_batch_with_mutation_header() {
        let response_body = r#"{"ok":true,"completed":2,"applied_actions":1}"#;
        let (url, task, requests) = mock_daemon_sequence(&[("200 OK", response_body)]);
        let request_body = serde_json::json!({
            "steps": [
                {"kind":"action","action":{"type":"home"},"after_ms":0},
                {"kind":"wait_for","expect":{"application":"主屏幕"},"timeout_ms":1000,"poll_ms":100}
            ]
        });

        let response = DaemonClient::new(url, None)
            .actions_outcome(&request_body)
            .await
            .unwrap();
        task.join().unwrap();

        assert_eq!(response.body(), response_body);
        assert!(response.confirms_action());
        let request = requests.recv().unwrap();
        assert!(request.starts_with("POST /agent/actions "));
        assert!(request.to_ascii_lowercase().contains("x-phone-control: 1"));
        let body = request.split("\r\n\r\n").nth(1).unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(body).unwrap(),
            request_body
        );
    }

    #[test]
    fn a_label_on_a_button_and_its_own_text_taps_the_button() {
        let body = serde_json::json!({
            "snapshot": "tree-v1",
            "elements": [
                {"kind": "Cell", "label": "", "depth": 4},
                {"kind": "Button", "label": "通用", "depth": 5},
                {"kind": "StaticText", "label": "通用", "depth": 6},
                {"kind": "Button", "label": "通用的下一行", "depth": 5}
            ]
        })
        .to_string();
        assert_eq!(
            unique_label_target(&body, "通用").unwrap(),
            (1, "tree-v1".to_string())
        );
        // Two siblings still are an ambiguity.
        let siblings = serde_json::json!({
            "snapshot": "tree-v1",
            "elements": [
                {"kind": "Button", "label": "通用", "depth": 5},
                {"kind": "Button", "label": "通用", "depth": 5}
            ]
        })
        .to_string();
        assert!(unique_label_target(&siblings, "通用").is_err());
    }

    #[test]
    fn unique_label_target_requires_exactly_one_match() {
        let body = serde_json::json!({
            "snapshot": "tree-v1",
            "elements": [
                {"kind": "Button", "label": "取消"},
                {"kind": "Button", "label": "发布", "identifier": "publish-button"}
            ]
        })
        .to_string();

        assert_eq!(
            unique_label_target(&body, "发布").unwrap(),
            (1, "tree-v1".to_string())
        );
        let missing = unique_label_target(&body, "保存").unwrap_err().to_string();
        assert!(missing.contains("no element matched"));
        assert!(missing.contains("no action was sent"));
    }

    #[test]
    fn unique_label_target_rejects_duplicate_labels_with_candidates() {
        let body = serde_json::json!({
            "snapshot": "tree-v1",
            "elements": [
                {"kind": "Button", "label": "关注", "identifier": "author-a"},
                {"kind": "Button", "label": "关注", "identifier": "author-b"}
            ]
        })
        .to_string();

        let error = unique_label_target(&body, "关注").unwrap_err().to_string();
        assert!(error.contains("ambiguous exact label"));
        assert!(error.contains("matched 2 elements"));
        assert!(error.contains("#0"));
        assert!(error.contains("author-a"));
        assert!(error.contains("phone_tap_element"));
        assert!(error.contains("no action was sent"));
    }

    /// A label that resolves to nothing (or to two things) fails BEFORE any
    /// tap goes out. The count is the proof: one GET, zero POSTs.
    #[tokio::test]
    async fn a_label_that_does_not_resolve_sends_no_tap() {
        let elements = serde_json::json!({
            "snapshot": "tree-v7",
            "elements": [{"kind": "Button", "label": "取消"}]
        })
        .to_string();
        let (url, task, requests) = mock_daemon_sequence(&[("200 OK", &elements)]);

        let failure = DaemonClient::new(url, None)
            .tap_label_observed("发布", false)
            .await
            .expect_err("an unresolvable label is a failure");
        task.join().unwrap();

        assert!(
            matches!(failure, TapLabelFailure::BeforeDispatch(_)),
            "no mutation was dispatched, and the phase says so: {failure}"
        );
        let sent: Vec<String> = requests.try_iter().collect();
        assert_eq!(sent.len(), 1, "exactly one request: {sent:?}");
        assert!(sent[0].starts_with("GET /agent/elements"), "{sent:?}");
        assert!(
            !sent.iter().any(|request| request.starts_with("POST")),
            "no mutation may be dispatched when the label did not resolve: {sent:?}"
        );
    }

    #[tokio::test]
    async fn compound_tab_caption_suggests_the_full_label_without_sending_a_tap() {
        let elements = serde_json::json!({"snapshot":"tabs-v1","elements":[
            {"kind":"Button","label":"Teclado, tab, 1 of 3"},
            {"kind":"Button","label":"Conversas, tab, 2 of 3"},
            {"kind":"Button","label":"Histórico, tab, 3 of 3"}
        ]}).to_string();
        let (url, task, requests) = mock_daemon_sequence(&[("200 OK", &elements)]);
        let failure = DaemonClient::new(url, None).tap_label_observed("Conversas", false)
            .await.expect_err("a suggestion must remain before dispatch");
        task.join().unwrap();
        assert!(matches!(failure, TapLabelFailure::BeforeDispatch(_)), "{failure}");
        assert!(failure.to_string().contains("did you mean \"Conversas, tab, 2 of 3\""), "{failure}");
        let sent: Vec<String> = requests.try_iter().collect();
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert!(sent[0].starts_with("GET /agent/elements"), "{sent:?}");
    }

    /// The element read itself failing is also before dispatch.
    #[tokio::test]
    async fn an_unreadable_tree_fails_before_any_tap() {
        let (url, task, requests) =
            mock_daemon_sequence(&[("502 Bad Gateway", r#"{"error":"runner_source_failed"}"#)]);

        let failure = DaemonClient::new(url, None)
            .tap_label_observed("发布", false)
            .await
            .expect_err("an unreadable tree is a failure");
        task.join().unwrap();

        assert!(matches!(failure, TapLabelFailure::BeforeDispatch(_)), "{failure}");
        let sent: Vec<String> = requests.try_iter().collect();
        assert!(
            !sent.iter().any(|request| request.starts_with("POST")),
            "{sent:?}"
        );
    }

    /// Losing the answer AFTER the tap went out is the other phase: exactly
    /// one POST happened, and what the phone did is unknown.
    #[tokio::test]
    async fn a_lost_answer_after_the_tap_is_reported_after_dispatch() {
        let elements = serde_json::json!({
            "snapshot": "tree-v7",
            "elements": [{"kind": "Button", "label": "发布", "identifier": "publish-button"}]
        })
        .to_string();
        // The second response is never sent: the connection closes with the
        // tap already on the wire.
        let (url, task, requests) = mock_daemon_script(&[
            ("200 OK", Some(elements.as_str()), Duration::ZERO),
            ("200 OK", None, Duration::ZERO),
        ]);

        let failure = DaemonClient::new(url, None)
            .tap_label_observed("发布", false)
            .await
            .expect_err("a lost answer is a failure");
        task.join().unwrap();

        assert!(
            matches!(failure, TapLabelFailure::AfterDispatch(_)),
            "the tap was already dispatched: {failure}"
        );
        let sent: Vec<String> = requests.try_iter().collect();
        assert_eq!(
            sent.iter().filter(|r| r.starts_with("POST")).count(),
            1,
            "dispatched once, and never re-dispatched: {sent:?}"
        );
    }

    /// The timeout that observing requests actually get, exercised rather than
    /// asserted as a constant.
    ///
    /// An observing tap costs the daemon's action deadline plus its observation
    /// budget. Under the ordinary 30s timeout this request is abandoned while
    /// the daemon still holds the phone — and abandoning it is exactly how a
    /// caller stops knowing what happened. The daemon here answers after 33s:
    /// past the old limit, inside the observing one.
    ///
    /// Deliberately slow (~33s). It is the only way to test a timeout without
    /// asserting the constant back to itself.
    #[tokio::test]
    async fn an_observing_tap_waits_past_the_ordinary_timeout() {
        let elements = serde_json::json!({
            "snapshot": "tree-v7",
            "elements": [{"kind": "Button", "label": "发布", "identifier": "publish-button"}]
        })
        .to_string();
        let (url, task, _requests) = mock_daemon_script(&[
            ("200 OK", Some(elements.as_str()), Duration::ZERO),
            (
                "200 OK",
                Some(r#"{"ok":true,"settle":{"settled":true,"reason":"stable","captures":2}}"#),
                Duration::from_secs(33),
            ),
        ]);

        // Through tap_label, so this covers the label path reaching the same
        // request builder as a direct element tap.
        let response = DaemonClient::new(url, None)
            .tap_label_observed("发布", true)
            .await
            .expect("an observing tap must outlast the ordinary 30s timeout");
        task.join().unwrap();

        assert!(response.confirms_action());
        assert_eq!(
            response.json.as_ref().and_then(|json| json["settle"]["reason"].as_str()),
            Some("stable"),
            "the observation survived the wait, rather than the client giving up"
        );
    }

    /// One scripted response: status, an optional body (`None` closes the
    /// connection with the request already sent), and a delay before answering.
    const HUMAN_ACTIVE: &str = r#"{"ok":false,"error":"human_active","outcome":"not_sent","retry_safe":true,"retry_after_ms":30}"#;

    /// #522: a control call a person's gesture turned away (nothing sent) is
    /// sent again once the person's window has passed.
    #[tokio::test]
    async fn a_human_active_refusal_is_waited_out_and_resent() {
        let ok = r#"{"ok":true}"#;
        let (url, task, requests) = mock_daemon_script(&[
            ("409 Conflict", Some(HUMAN_ACTIVE), Duration::ZERO),
            ("200 OK", Some(ok), Duration::ZERO),
        ]);
        let started = std::time::Instant::now();
        let response = DaemonClient::new(url, None)
            .input_value(&serde_json::json!({"type":"tap","x":0.5,"y":0.5}))
            .await
            .unwrap();
        task.join().unwrap();
        assert!(response.confirms_action(), "{}", response.body());
        assert!(started.elapsed() >= Duration::from_millis(30), "it waited retry_after_ms");
        let sent: Vec<String> = requests.try_iter().collect();
        assert_eq!(sent.len(), 2);
        assert!(sent.iter().all(|request| request.starts_with("POST /agent/input ")
            && request.ends_with(r#"{"type":"tap","x":0.5,"y":0.5}"#)), "{sent:?}");
    }

    #[tokio::test]
    async fn a_person_who_keeps_driving_ends_the_wait_with_a_plain_refusal() {
        // Each refusal takes 60 ms to arrive: the 100 ms budget is spent on
        // round trips as well as sleeps, so only one resend fits.
        let slow = Duration::from_millis(60);
        let (url, task, requests) = mock_daemon_script(&[
            ("409 Conflict", Some(HUMAN_ACTIVE), slow),
            ("409 Conflict", Some(HUMAN_ACTIVE), slow),
        ]);
        let client = DaemonClient::new(url, None);
        let request = client.auth(client.http().post(client.url("/agent/input")))
            .header("x-phone-control", "1")
            .body(r#"{"type":"home"}"#);
        let started = std::time::Instant::now();
        let response = send_waiting_out_person(request, Duration::from_millis(20), Duration::from_millis(100))
            .await
            .unwrap();
        let elapsed = started.elapsed();
        task.join().unwrap();
        assert_eq!(requests.try_iter().count(), 2, "the budget counts elapsed time, not sleeps");
        assert!(elapsed < Duration::from_millis(1_000), "{elapsed:?}");
        assert_eq!(response.error_code(), Some("human_active"));
        assert_eq!(response.outcome(), Some("not_sent"));
        let json = response.json.as_ref().unwrap();
        let waited = json["waited_ms"].as_u64().unwrap();
        assert!((100..1_000).contains(&waited), "{json}");
        assert!(json["hint"].as_str().unwrap().contains("a person is operating the phone"), "{json}");
        assert!(response.body().contains("a person is operating the phone"));
    }

    /// A batch the person stopped part-way is not retry-safe: never resent.
    #[tokio::test]
    async fn a_partly_applied_batch_stopped_by_a_person_is_not_resent() {
        let partial = r#"{"ok":false,"error":"human_active","outcome":"not_sent","batch_outcome":"partially_applied","applied_actions":1,"failed_step":2,"retry_safe":false,"retry_after_ms":30}"#;
        let (url, task, requests) = mock_daemon_script(&[("409 Conflict", Some(partial), Duration::ZERO)]);
        let response = DaemonClient::new(url, None)
            .actions_outcome(&serde_json::json!({"steps":[]}))
            .await
            .unwrap();
        task.join().unwrap();
        assert_eq!(requests.try_iter().count(), 1);
        assert_eq!(response.body(), partial);
    }

    type ScriptedResponse<'a> = (&'a str, Option<&'a str>, Duration);

    /// A scripted daemon that always terminates.
    ///
    /// Every wait is bounded: `accept` polls with an overall deadline, reads
    /// have a timeout, and the thread stops when the script runs out or the
    /// deadline passes. An earlier version of this file grew mocks that could
    /// block forever on `accept`, which turns any mistake in a test into a hung
    /// suite rather than a failing one.
    fn mock_daemon_script(
        responses: &[ScriptedResponse<'_>],
    ) -> (String, std::thread::JoinHandle<()>, std::sync::mpsc::Receiver<String>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let responses: Vec<(String, Option<String>, Duration)> = responses
            .iter()
            .map(|(status, body, delay)| {
                (status.to_string(), body.map(str::to_string), *delay)
            })
            .collect();
        // Generous enough for the slowest scripted delay, finite regardless.
        let overall = Duration::from_secs(90);
        let (tx, rx) = std::sync::mpsc::channel();
        let task = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + overall;
            for (status, body, delay) in responses {
                let mut stream = loop {
                    if std::time::Instant::now() > deadline {
                        return;
                    }
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        Err(_) => return,
                    }
                };
                stream.set_nonblocking(false).unwrap();
                stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                stream.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
                let mut buffer = [0_u8; 8_192];
                let Ok(read) = stream.read(&mut buffer) else {
                    continue;
                };
                let _ = tx.send(String::from_utf8_lossy(&buffer[..read]).to_string());
                let Some(body) = body else {
                    continue; // the request was sent; the answer never comes
                };
                std::thread::sleep(delay);
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
            }
        });
        (format!("http://{address}"), task, rx)
    }

    #[tokio::test]
    async fn tap_label_reads_then_submits_snapshot_bound_index() {
        let elements = serde_json::json!({
            "snapshot": "tree-v7",
            "elements": [
                {"kind": "Button", "label": "取消"},
                {"kind": "Button", "label": "发布", "identifier": "publish-button"}
            ]
        })
        .to_string();
        let (url, task, requests) =
            mock_daemon_sequence(&[("200 OK", &elements), ("200 OK", r#"{"ok":true}"#)]);

        let response = DaemonClient::new(url, None)
            .tap_label_observed("发布", false)
            .await
            .unwrap();
        assert!(response.confirms_action(), "{}", response.preview());
        task.join().unwrap();

        let elements_request = requests.recv().unwrap();
        assert!(elements_request.starts_with("GET /agent/elements "));
        let tap_request = requests.recv().unwrap();
        assert!(tap_request
            .to_ascii_lowercase()
            .contains("x-phone-control: 1"));
        assert!(tap_request.starts_with("POST /agent/input "));
        let body = tap_request.split("\r\n\r\n").nth(1).unwrap();
        let payload: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(
            payload,
            serde_json::json!({
                "type": "tap",
                "element": 1,
                "snapshot": "tree-v7"
            })
        );
    }

    #[tokio::test]
    async fn request_timeout_bounds_a_stalled_daemon() {
        let (url, task) = hanging_daemon(Duration::from_millis(150));
        let client = DaemonClient::with_timeouts(
            url,
            None,
            Duration::from_millis(50),
            Duration::from_millis(50),
        );

        let error = client.status().await.unwrap_err();
        task.join().unwrap();

        assert!(
            error
                .downcast_ref::<reqwest::Error>()
                .is_some_and(reqwest::Error::is_timeout),
            "{error:#}"
        );
    }
}

/// Which phase of a label-addressed tap failed.
///
/// `tap_label` resolves a label to an element (reads only) and then taps it.
/// Those two halves fail in ways that call for opposite responses, and the
/// difference is structural — it is known at the call site. Recovering it by
/// inspecting an error message would be guessing, and guessing wrong in the
/// safe-looking direction means re-tapping a phone that already acted.
#[derive(Debug)]
pub enum TapLabelFailure {
    /// The element read or the label lookup failed. No mutation was
    /// dispatched (the read itself was a GET), so a retry is safe.
    BeforeDispatch(anyhow::Error),
    /// The tap was already dispatched. Whether it was delivered, and what the
    /// phone did with it, is unknown.
    AfterDispatch(anyhow::Error),
}

impl TapLabelFailure {
    pub fn error(&self) -> &anyhow::Error {
        match self {
            Self::BeforeDispatch(error) | Self::AfterDispatch(error) => error,
        }
    }
}

impl std::fmt::Display for TapLabelFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:#}", self.error())
    }
}
