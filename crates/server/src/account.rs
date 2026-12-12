//! Accounts: same-account devices without pairing (docs/design/accounts.md,
//! "App ↔ Mac without pairing").
//!
//! `iphone-use login --account` writes `<state dir>/account.json` (0600) with the
//! refresh token of a device-code sign-in. From then on the running daemon is
//! the only process that refreshes it (the IdP revokes the whole session when a
//! rotated refresh token is used twice). The daemon:
//!
//! * notices the file (startup, then its mtime every [`TICK`]);
//! * keeps an access token and saves each rotated refresh token at once;
//! * lists this machine in the relay's device directory
//!   (`PUT /v1/devices/<id>`) every [`PUT_EVERY`] and whenever its addresses change;
//! * keeps the relay tunnel up with the account's relay (see `main.rs`);
//! * accepts the iPhone app's access token on `POST /pair` (`{"account_token"}`) when it
//!   verifies against the issuer's keys and names the same person.
//!
//! A refresh that answers `invalid_grant` (the session was revoked) leaves the file
//! alone and stops trying until the file changes.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// Where `iphone-use login --account` signs in when nothing else is named.
pub const DEFAULT_RELAY: &str = "https://iphone-use-relay.leeguoo.com";
pub const FILE: &str = "account.json";
/// How often the daemon looks at the file and its addresses.
pub const TICK: Duration = Duration::from_secs(10);
/// How often the directory entry is written even when nothing changed.
pub const PUT_EVERY: Duration = Duration::from_secs(600);
/// Refresh this long before the access token runs out.
const REFRESH_MARGIN: Duration = Duration::from_secs(120);
/// Keys from the issuer are kept this long.
const JWKS_TTL: Duration = Duration::from_secs(3600);
/// An unknown `kid` refetches the keys at most this often.
const JWKS_FORCED_EVERY: Duration = Duration::from_secs(60);
const HTTP_TIMEOUT: Duration = Duration::from_secs(15);

/// `account.json`. The spec's fields, plus the IdP endpoints found at sign-in
/// (so refresh and sign-out need no discovery round trip).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct AccountFile {
    pub relay: String,
    pub issuer: String,
    pub client_id: String,
    pub app_client_id: String,
    pub sub: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    pub refresh_token: String,
    pub device_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_endpoint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revocation_endpoint: Option<String>,
}

pub fn path(state_dir: &Path) -> PathBuf {
    state_dir.join(FILE)
}

/// The file, if there is one that parses.
pub fn read(state_dir: &Path) -> Option<AccountFile> {
    let text = std::fs::read_to_string(path(state_dir)).ok()?;
    let file: AccountFile = serde_json::from_str(&text).ok()?;
    (!file.sub.is_empty() && !file.refresh_token.is_empty()).then_some(file)
}

/// Replace the file in one step (temp file 0600 in the same directory, then
/// rename), so a reader never sees half a file and the token never sits in a
/// world-readable one.
pub fn write(state_dir: &Path, file: &AccountFile) -> std::io::Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    std::fs::create_dir_all(state_dir)?;
    let mut suffix = [0u8; 6];
    getrandom::fill(&mut suffix).map_err(|e| std::io::Error::other(e.to_string()))?;
    let tmp = state_dir.join(format!(".{FILE}.{}.tmp", hex(&suffix)));
    let text = serde_json::to_string_pretty(file).map_err(std::io::Error::other)?;
    let result = (|| {
        let mut out = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&tmp)?;
        out.write_all(text.as_bytes())?;
        out.sync_all()?;
        std::fs::rename(&tmp, path(state_dir))
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

pub fn remove(state_dir: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path(state_dir)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// A new directory id: 32 lowercase hex characters.
pub fn new_device_id() -> String {
    let mut id = [0u8; 16];
    getrandom::fill(&mut id).expect("os randomness");
    hex(&id)
}

/// A device id the relay accepts: 22–64 of `[A-Za-z0-9_-]`.
pub fn device_id_ok(id: &str) -> bool {
    (22..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// https, or plain http to this machine (tests, a relay on loopback).
pub fn url_ok(url: &str) -> bool {
    if let Some(rest) = url.strip_prefix("https://") {
        return !rest.is_empty();
    }
    ["http://127.0.0.1", "http://localhost", "http://[::1]"]
        .iter()
        .any(|prefix| {
            url.strip_prefix(prefix).is_some_and(|rest| {
                rest.is_empty() || rest.starts_with(':') || rest.starts_with('/')
            })
        })
}

/// What `IPHONE_USE_RELAY_URL` says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RelayEnv {
    Unset,
    /// `off`: no relay at all, signed in or not.
    Off,
    Url(String),
}

pub fn relay_env() -> RelayEnv {
    match std::env::var("IPHONE_USE_RELAY_URL")
        .ok()
        .map(|v| v.trim().to_string())
    {
        None => RelayEnv::Unset,
        Some(v) if v.is_empty() => RelayEnv::Unset,
        Some(v) if v.eq_ignore_ascii_case("off") => RelayEnv::Off,
        Some(v) => RelayEnv::Url(v),
    }
}

pub fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(HTTP_TIMEOUT)
        .connect_timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(concat!("iphone-use/", env!("CARGO_PKG_VERSION")))
        .build()
        .expect("http client")
}

// ---------------------------------------------------------------------------
// The relay's /.well-known/iphone-use and the IdP endpoints
// ---------------------------------------------------------------------------

/// The `accounts` block of `GET <relay>/.well-known/iphone-use`.
#[derive(Debug, Clone, Deserialize, Default)]
pub struct AccountsConfig {
    pub issuer: String,
    pub app_client_id: String,
    pub cli_client_id: String,
    #[serde(default)]
    pub scopes: Option<String>,
    pub token_endpoint: String,
    #[serde(default)]
    pub device_authorization_endpoint: Option<String>,
    #[serde(default)]
    pub revocation_endpoint: Option<String>,
    #[serde(default)]
    pub account_url: Option<String>,
}

pub async fn discover(client: &reqwest::Client, relay: &str) -> Result<AccountsConfig, String> {
    let url = format!("{}/.well-known/iphone-use", relay.trim_end_matches('/'));
    let response = client
        .get(&url)
        .send()
        .await
        .map_err(|e| format!("{url}: {e}"))?;
    if !response.status().is_success() {
        return Err(format!("{url}: HTTP {}", response.status().as_u16()));
    }
    let body: Value = response.json().await.map_err(|e| format!("{url}: {e}"))?;
    if body["accounts"].is_null() {
        return Err(format!("the relay at {relay} has accounts turned off"));
    }
    let config: AccountsConfig = serde_json::from_value(body["accounts"].clone())
        .map_err(|e| format!("{url}: accounts: {e}"))?;
    let endpoints = [
        Some(&config.issuer),
        Some(&config.token_endpoint),
        config.device_authorization_endpoint.as_ref(),
        config.revocation_endpoint.as_ref(),
    ];
    for endpoint in endpoints.into_iter().flatten() {
        if !url_ok(endpoint) {
            return Err(format!(
                "the relay names an endpoint that is not https: {endpoint}"
            ));
        }
    }
    Ok(config)
}

/// A token endpoint answer.
#[derive(Debug, Clone, Deserialize, Default)]
pub struct Tokens {
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: Option<String>,
    #[serde(default)]
    pub id_token: Option<String>,
    #[serde(default)]
    pub expires_in: Option<u64>,
}

/// The first answer of the device authorization grant (RFC 8628 §3.2).
#[derive(Debug, Clone, Deserialize)]
pub struct DeviceCode {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    #[serde(default)]
    pub verification_uri_complete: Option<String>,
    #[serde(default = "default_expires")]
    pub expires_in: u64,
    #[serde(default = "default_interval")]
    pub interval: u64,
}

fn default_expires() -> u64 {
    600
}
fn default_interval() -> u64 {
    5
}

pub async fn device_code_start(
    client: &reqwest::Client,
    endpoint: &str,
    client_id: &str,
    scopes: &str,
) -> Result<DeviceCode, String> {
    let response = client
        .post(endpoint)
        .form(&[("client_id", client_id), ("scope", scopes)])
        .send()
        .await
        .map_err(|e| format!("device authorization: {e}"))?;
    let status = response.status();
    let body: Value = response.json().await.unwrap_or(Value::Null);
    if !status.is_success() {
        return Err(format!(
            "device authorization: HTTP {} {}",
            status.as_u16(),
            oauth_error(&body)
        ));
    }
    serde_json::from_value(body).map_err(|e| format!("device authorization: {e}"))
}

fn oauth_error(body: &Value) -> String {
    match (body["error"].as_str(), body["error_description"].as_str()) {
        (Some(e), Some(d)) => format!("{e}: {d}"),
        (Some(e), None) => e.to_string(),
        _ => String::new(),
    }
}

/// How a device-code sign-in ended without tokens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PollError {
    /// The person said no on the sign-in page.
    Denied,
    /// The code ran out before anyone approved it.
    Expired,
    Other(String),
}

impl std::fmt::Display for PollError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PollError::Denied => write!(f, "sign-in was declined"),
            PollError::Expired => write!(
                f,
                "the sign-in code expired before it was approved; run the command again"
            ),
            PollError::Other(e) => write!(f, "{e}"),
        }
    }
}

/// Poll the token endpoint until the person approves (RFC 8628 §3.4–3.5):
/// wait `interval` before each try, add 5 s on `slow_down`, keep going on
/// `authorization_pending`, stop on `access_denied` / `expired_token` or when
/// `expires_in` has passed. `sleep` is injected so tests need not wait.
pub async fn poll_device_token<S, F>(
    client: &reqwest::Client,
    token_endpoint: &str,
    client_id: &str,
    code: &DeviceCode,
    sleep: S,
) -> Result<Tokens, PollError>
where
    S: Fn(Duration) -> F,
    F: std::future::Future<Output = ()>,
{
    let mut interval = Duration::from_secs(code.interval);
    let mut waited = Duration::ZERO;
    let limit = Duration::from_secs(code.expires_in);
    let mut network_errors = 0;
    loop {
        if waited >= limit {
            return Err(PollError::Expired);
        }
        sleep(interval).await;
        waited += interval;
        let response = client
            .post(token_endpoint)
            .form(&[
                ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                ("device_code", code.device_code.as_str()),
                ("client_id", client_id),
            ])
            .send()
            .await;
        let response = match response {
            Ok(response) => response,
            // A blip on the network is not an answer: try again a few times.
            Err(e) => {
                network_errors += 1;
                if network_errors > 5 {
                    return Err(PollError::Other(format!("token endpoint: {e}")));
                }
                continue;
            }
        };
        let status = response.status();
        let body: Value = response.json().await.unwrap_or(Value::Null);
        if status.is_success() {
            let tokens: Tokens = serde_json::from_value(body)
                .map_err(|e| PollError::Other(format!("token endpoint: {e}")))?;
            if tokens.access_token.is_empty() {
                return Err(PollError::Other("token endpoint: no access_token".into()));
            }
            return Ok(tokens);
        }
        match body["error"].as_str() {
            Some("authorization_pending") => {}
            // RFC 8628 §3.5: 5 seconds more for this and every later request.
            Some("slow_down") => interval += Duration::from_secs(5),
            Some("access_denied") => return Err(PollError::Denied),
            Some("expired_token") => return Err(PollError::Expired),
            _ => {
                return Err(PollError::Other(format!(
                    "token endpoint: HTTP {} {}",
                    status.as_u16(),
                    oauth_error(&body)
                )))
            }
        }
    }
}

/// Why a refresh did not give a token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefreshError {
    /// `invalid_grant`: the session is gone; signing in again is the only way.
    InvalidGrant(String),
    /// Anything else (network, 5xx): worth trying again later.
    Transient(String),
}

impl std::fmt::Display for RefreshError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RefreshError::InvalidGrant(e) | RefreshError::Transient(e) => write!(f, "{e}"),
        }
    }
}

pub async fn refresh(
    client: &reqwest::Client,
    token_endpoint: &str,
    client_id: &str,
    refresh_token: &str,
) -> Result<Tokens, RefreshError> {
    let response = client
        .post(token_endpoint)
        .form(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
            ("client_id", client_id),
        ])
        .send()
        .await
        .map_err(|e| RefreshError::Transient(format!("token endpoint: {e}")))?;
    let status = response.status();
    let body: Value = response.json().await.unwrap_or(Value::Null);
    if status.is_success() {
        let tokens: Tokens = serde_json::from_value(body)
            .map_err(|e| RefreshError::Transient(format!("token endpoint: {e}")))?;
        if tokens.access_token.is_empty() {
            return Err(RefreshError::Transient(
                "token endpoint: no access_token".into(),
            ));
        }
        return Ok(tokens);
    }
    let what = format!(
        "token endpoint: HTTP {} {}",
        status.as_u16(),
        oauth_error(&body)
    );
    if body["error"] == "invalid_grant" {
        Err(RefreshError::InvalidGrant(what))
    } else {
        Err(RefreshError::Transient(what))
    }
}

/// RFC 7009 revocation of a refresh token. Best effort: true when the IdP said 2xx.
pub async fn revoke(
    client: &reqwest::Client,
    endpoint: &str,
    client_id: &str,
    refresh_token: &str,
) -> bool {
    client
        .post(endpoint)
        .form(&[
            ("token", refresh_token),
            ("token_type_hint", "refresh_token"),
            ("client_id", client_id),
        ])
        .send()
        .await
        .is_ok_and(|r| r.status().is_success())
}

/// `DELETE <relay>/v1/devices/<id>`; a record that is already gone counts as removed.
pub async fn delete_device(
    client: &reqwest::Client,
    relay: &str,
    device_id: &str,
    access_token: &str,
) -> Result<(), String> {
    let url = format!("{}/v1/devices/{device_id}", relay.trim_end_matches('/'));
    let response = client
        .delete(&url)
        .bearer_auth(access_token)
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let status = response.status();
    if status.is_success() || status == reqwest::StatusCode::NOT_FOUND {
        Ok(())
    } else {
        Err(format!("HTTP {}", status.as_u16()))
    }
}

/// Who signed in, read from the id token (or the access token) the token
/// endpoint just handed over TLS; nothing is verified here.
pub fn identity_claims(tokens: &Tokens) -> Option<Value> {
    let from_id = tokens
        .id_token
        .as_deref()
        .and_then(crate::jwt::unverified_claims);
    let from_access = crate::jwt::unverified_claims(&tokens.access_token);
    let mut claims = from_id.or_else(|| from_access.clone())?;
    // Fill what the id token lacks (`tid` is often only in the access token).
    if let (Some(object), Some(access)) = (claims.as_object_mut(), from_access) {
        for key in ["sub", "tid", "name", "email"] {
            if object.get(key).is_none_or(Value::is_null) {
                if let Some(v) = access.get(key) {
                    object.insert(key.into(), v.clone());
                }
            }
        }
    }
    claims["sub"].as_str().filter(|s| !s.is_empty())?;
    Some(claims)
}

// ---------------------------------------------------------------------------
// The daemon's side
// ---------------------------------------------------------------------------

/// Why `/pair` refused an account token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VerifyError {
    NotSignedIn,
    Invalid(String),
}

#[derive(Default)]
struct Inner {
    file: Option<AccountFile>,
    /// The file's (mtime, len) when last read or written by us.
    seen: Option<(SystemTime, u64)>,
    /// Set when the IdP refused the refresh token; cleared when the file changes.
    signed_out: Option<String>,
    access: Option<(String, Instant)>,
    next_refresh: Option<Instant>,
    refresh_backoff: Duration,
    last_put: Option<(Instant, Value)>,
    last_put_at: Option<SystemTime>,
    last_error: Option<String>,
}

impl Inner {
    fn fresh(file: Option<AccountFile>, seen: Option<(SystemTime, u64)>) -> Inner {
        Inner {
            file,
            seen,
            refresh_backoff: TICK,
            ..Default::default()
        }
    }
}

#[derive(Default)]
struct JwksCache {
    issuer: String,
    keys: Vec<Value>,
    fetched: Option<Instant>,
    forced: Option<Instant>,
}

/// The daemon's account state (one per daemon, in `AppState`).
pub struct Account {
    state_dir: Option<PathBuf>,
    inner: Mutex<Inner>,
    jwks: Mutex<JwksCache>,
    /// Keys handed in by a test: never fetched, never replaced.
    fixed_keys: Option<Vec<Value>>,
    /// One refresh at a time (the task, sign-out).
    refreshing: tokio::sync::Mutex<()>,
    client: reqwest::Client,
}

fn stamp(state_dir: &Path) -> Option<(SystemTime, u64)> {
    std::fs::metadata(path(state_dir))
        .ok()
        .map(|m| (m.modified().unwrap_or(SystemTime::UNIX_EPOCH), m.len()))
}

impl Account {
    /// The account of the daemon whose state lives in `state_dir`.
    pub fn new(state_dir: PathBuf) -> Self {
        let account = Self::build(Some(state_dir), None, None);
        account.reload_if_changed();
        account
    }

    /// Never signed in (tests, or a daemon without a state dir).
    pub fn disabled() -> Self {
        Self::build(None, None, None)
    }

    /// Signed in as `file`, with the issuer's keys given instead of fetched.
    /// For tests: nothing is read from or written to disk.
    pub fn with_keys(file: AccountFile, jwks: Value) -> Self {
        let keys = jwks["keys"].as_array().cloned().unwrap_or_default();
        Self::build(None, Some(file), Some(keys))
    }

    fn build(
        state_dir: Option<PathBuf>,
        file: Option<AccountFile>,
        fixed_keys: Option<Vec<Value>>,
    ) -> Self {
        Account {
            state_dir,
            inner: Mutex::new(Inner::fresh(file, None)),
            jwks: Mutex::new(JwksCache::default()),
            fixed_keys,
            refreshing: tokio::sync::Mutex::new(()),
            client: http_client(),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The signed-in account, if any (also while the IdP refuses its token).
    pub fn file(&self) -> Option<AccountFile> {
        self.lock().file.clone()
    }

    /// The account's relay, while a file is there.
    pub fn relay(&self) -> Option<String> {
        self.lock()
            .file
            .as_ref()
            .map(|f| f.relay.clone())
            .filter(|r| url_ok(r))
    }

    /// Read the file again when it changed on disk. True when it did.
    pub fn reload_if_changed(&self) -> bool {
        let Some(dir) = &self.state_dir else {
            return false;
        };
        let now = stamp(dir);
        let mut inner = self.lock();
        if now == inner.seen {
            return false;
        }
        let file = now.and_then(|_| read(dir));
        let before = inner.file.as_ref().map(|f| f.sub.clone());
        let after = file.as_ref().map(|f| f.sub.clone());
        *inner = Inner::fresh(file, now);
        match (&before, &after) {
            (_, Some(_)) if before != after => tracing::info!("account: signed in (account.json)"),
            (Some(_), None) => tracing::info!("account: signed out (account.json removed)"),
            (None, None) => {}
            _ => tracing::info!("account: account.json changed"),
        }
        true
    }

    /// For `GET /agent/account` and `iphone-use account`: never a token.
    pub fn status_json(&self) -> Value {
        let inner = self.lock();
        let Some(file) = &inner.file else {
            return json!({ "signed_in": false, "state": "not_signed_in" });
        };
        let ago = |at: Option<SystemTime>| at.and_then(|t| t.elapsed().ok()).map(|d| d.as_secs());
        json!({
            "signed_in": inner.signed_out.is_none(),
            "state": if inner.signed_out.is_some() { "signed_out" } else { "signed_in" },
            "reason": inner.signed_out,
            "sub": file.sub,
            "name": file.name,
            "email": file.email,
            "issuer": file.issuer,
            "relay": file.relay,
            "device_id": file.device_id,
            "directory_updated_secs_ago": ago(inner.last_put_at),
            "last_error": inner.last_error,
        })
    }

    /// A usable access token, refreshing (and saving the rotated refresh
    /// token) when needed. `None` while signed out or the IdP is unreachable.
    async fn access_token(&self, force: bool) -> Option<String> {
        let _one = self.refreshing.lock().await;
        let file = {
            let mut inner = self.lock();
            let file = inner.file.clone()?;
            if inner.signed_out.is_some() {
                return None;
            }
            if force {
                inner.access = None;
            }
            if let Some((token, expires)) = &inner.access {
                if Instant::now() + REFRESH_MARGIN < *expires {
                    return Some(token.clone());
                }
            }
            if inner.next_refresh.is_some_and(|at| Instant::now() < at) {
                return None;
            }
            file
        };
        let used = file.refresh_token.clone();
        let endpoint = match &file.token_endpoint {
            Some(endpoint) => endpoint.clone(),
            None => match discover(&self.client, &file.relay).await {
                Ok(config) => config.token_endpoint,
                Err(e) => {
                    self.transient(format!("discovery: {e}"));
                    return None;
                }
            },
        };
        match refresh(&self.client, &endpoint, &file.client_id, &used).await {
            Ok(tokens) => {
                let lifetime = Duration::from_secs(tokens.expires_in.unwrap_or(300).max(30));
                if let Some(rotated) = tokens
                    .refresh_token
                    .clone()
                    .filter(|t| !t.is_empty() && *t != used)
                {
                    self.save_rotated(&file, &used, rotated);
                }
                let mut inner = self.lock();
                // A sign-in that replaced the file meanwhile owns the state now.
                if inner.file.as_ref().map(|f| &f.sub) != Some(&file.sub) {
                    return None;
                }
                inner.access = Some((tokens.access_token.clone(), Instant::now() + lifetime));
                inner.next_refresh = None;
                inner.refresh_backoff = TICK;
                inner.last_error = None;
                Some(tokens.access_token)
            }
            Err(RefreshError::InvalidGrant(why)) => {
                tracing::warn!(
                    "account: the identity provider refused the refresh token ({why}); signed out until iphone-use login --account runs again"
                );
                let mut inner = self.lock();
                if inner.file.as_ref().map(|f| &f.refresh_token) == Some(&used) {
                    inner.signed_out = Some(
                        "the sign-in expired or was revoked; run iphone-use login --account".into(),
                    );
                    inner.access = None;
                }
                None
            }
            Err(RefreshError::Transient(why)) => {
                self.transient(why);
                None
            }
        }
    }

    fn transient(&self, why: String) {
        let mut inner = self.lock();
        if inner.last_error.as_deref() != Some(why.as_str()) {
            tracing::warn!("account: {why}");
        }
        let backoff = inner.refresh_backoff;
        inner.next_refresh = Some(Instant::now() + backoff);
        inner.refresh_backoff = (backoff * 2).min(Duration::from_secs(300));
        inner.last_error = Some(why);
    }

    /// Save a rotated refresh token at once. The file is read again first: a
    /// sign-in that replaced it since must not be overwritten with the old
    /// session.
    fn save_rotated(&self, file: &AccountFile, used: &str, rotated: String) {
        let mut updated = file.clone();
        updated.refresh_token = rotated;
        let Some(dir) = &self.state_dir else {
            if let Some(f) = self.lock().file.as_mut() {
                f.refresh_token = updated.refresh_token;
            }
            return;
        };
        match read(dir) {
            Some(on_disk) if on_disk.sub == file.sub && on_disk.refresh_token == used => {}
            Some(_) => {
                tracing::info!(
                    "account: account.json changed during a refresh; keeping the new file"
                );
                return;
            }
            // Signed out meanwhile.
            None => return,
        }
        match write(dir, &updated) {
            Ok(()) => {
                let mut inner = self.lock();
                inner.file = Some(updated);
                inner.seen = stamp(dir);
            }
            Err(e) => {
                tracing::error!("account: could not save the rotated refresh token: {e}");
                // Keep using the new token at least: the used one is spent,
                // and sending it again would end the whole session.
                if let Some(f) = self.lock().file.as_mut().filter(|f| f.sub == updated.sub) {
                    f.refresh_token = updated.refresh_token;
                }
            }
        }
    }

    /// Check the iPhone app's access token for `POST /pair`.
    pub async fn verify_app_token(&self, token: &str) -> Result<Value, VerifyError> {
        let file = {
            let inner = self.lock();
            match &inner.file {
                // Signed out by the IdP (revoked, or signed out everywhere):
                // the account no longer opens this daemon.
                Some(file) if inner.signed_out.is_none() => file.clone(),
                _ => return Err(VerifyError::NotSignedIn),
            }
        };
        if token.len() > crate::jwt::MAX_TOKEN_LEN {
            return Err(VerifyError::Invalid("token too long".into()));
        }
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let expect = crate::jwt::Expect {
            issuer: &file.issuer,
            audience: &file.app_client_id,
            sub: Some(&file.sub),
            tid: file.tid.as_deref(),
            now,
        };
        let keys = self
            .keys(&file.issuer, false)
            .await
            .map_err(VerifyError::Invalid)?;
        match crate::jwt::verify(token, &keys, &expect) {
            Err(crate::jwt::JwtError::UnknownKid) if self.fixed_keys.is_none() => {
                // The issuer may have rotated its keys: look once more, at most once a minute.
                let keys = self
                    .keys(&file.issuer, true)
                    .await
                    .map_err(VerifyError::Invalid)?;
                crate::jwt::verify(token, &keys, &expect)
                    .map_err(|e| VerifyError::Invalid(e.to_string()))
            }
            other => other.map_err(|e| VerifyError::Invalid(e.to_string())),
        }
    }

    /// The issuer's signing keys, from cache when fresh. `force`: refetch unless
    /// that was done within the last minute.
    async fn keys(&self, issuer: &str, force: bool) -> Result<Vec<Value>, String> {
        if let Some(keys) = &self.fixed_keys {
            return Ok(keys.clone());
        }
        {
            let mut cache = self.jwks.lock().unwrap_or_else(|e| e.into_inner());
            let fresh =
                cache.issuer == issuer && cache.fetched.is_some_and(|at| at.elapsed() < JWKS_TTL);
            let may_force = cache
                .forced
                .is_none_or(|at| at.elapsed() >= JWKS_FORCED_EVERY);
            if fresh && (!force || !may_force) {
                return Ok(cache.keys.clone());
            }
            if force {
                cache.forced = Some(Instant::now());
            }
        }
        let keys = fetch_jwks(&self.client, issuer).await?;
        let mut cache = self.jwks.lock().unwrap_or_else(|e| e.into_inner());
        cache.issuer = issuer.to_string();
        cache.keys = keys.clone();
        cache.fetched = Some(Instant::now());
        Ok(keys)
    }

    /// Sign out from the daemon's side: remove this device from the
    /// directory, revoke the refresh token, delete the file.
    pub async fn logout(&self) -> Value {
        let Some(file) = self.file() else {
            return json!({ "ok": true, "signed_in": false });
        };
        self.lock().next_refresh = None;
        let access = self.access_token(true).await;
        let removed = match &access {
            Some(token) => delete_device(&self.client, &file.relay, &file.device_id, token).await,
            None => Err("no access token (signed out or offline)".to_string()),
        };
        // The token in memory is the newest (the refresh above may have rotated it).
        let refresh_token = self
            .file()
            .map(|f| f.refresh_token)
            .unwrap_or_else(|| file.refresh_token.clone());
        let revocation = match &file.revocation_endpoint {
            Some(endpoint) => Some(endpoint.clone()),
            None => discover(&self.client, &file.relay)
                .await
                .ok()
                .and_then(|c| c.revocation_endpoint),
        };
        let revoked = match revocation.filter(|e| url_ok(e)) {
            Some(endpoint) => {
                revoke(&self.client, &endpoint, &file.client_id, &refresh_token).await
            }
            None => false,
        };
        let removed_file = match &self.state_dir {
            Some(dir) => remove(dir).map_err(|e| e.to_string()),
            None => Ok(()),
        };
        *self.lock() = Inner::fresh(None, self.state_dir.as_deref().and_then(stamp));
        tracing::info!("account: signed out");
        json!({
            "ok": removed_file.is_ok(),
            "device_removed": removed.is_ok(),
            "device_error": removed.err(),
            "revoked": revoked,
            "file_error": removed_file.err(),
        })
    }

    /// One pass of the directory task: write the record when it changed or
    /// [`PUT_EVERY`] passed.
    async fn sync_directory(&self, record: Value) {
        let Some(file) = self.file() else { return };
        {
            let inner = self.lock();
            if inner.signed_out.is_some() {
                return;
            }
            if let Some((at, last)) = &inner.last_put {
                if *last == record && at.elapsed() < PUT_EVERY {
                    return;
                }
            }
        }
        let Some(token) = self.access_token(false).await else {
            return;
        };
        let url = format!(
            "{}/v1/devices/{}",
            file.relay.trim_end_matches('/'),
            file.device_id
        );
        let mut result = self
            .client
            .put(&url)
            .bearer_auth(&token)
            .json(&record)
            .send()
            .await;
        if result
            .as_ref()
            .is_ok_and(|r| r.status() == reqwest::StatusCode::UNAUTHORIZED)
        {
            // The relay did not take the token: a fresh one, once.
            if let Some(token) = self.access_token(true).await {
                result = self
                    .client
                    .put(&url)
                    .bearer_auth(&token)
                    .json(&record)
                    .send()
                    .await;
            }
        }
        let mut inner = self.lock();
        let why = match result {
            Ok(response) if response.status().is_success() => {
                if inner.last_put_at.is_none() {
                    tracing::info!("account: listed in the device directory");
                }
                inner.last_put = Some((Instant::now(), record));
                inner.last_put_at = Some(SystemTime::now());
                inner.last_error = None;
                return;
            }
            Ok(response) => {
                // Not again on every tick: wait for the next PUT_EVERY unless
                // the addresses change.
                inner.last_put = Some((Instant::now(), record));
                format!("device directory: HTTP {}", response.status().as_u16())
            }
            Err(e) => format!("device directory: {e}"),
        };
        if inner.last_error.as_deref() != Some(why.as_str()) {
            tracing::warn!("account: {why}");
        }
        inner.last_error = Some(why);
    }
}

async fn fetch_jwks(client: &reqwest::Client, issuer: &str) -> Result<Vec<Value>, String> {
    let discovery = format!(
        "{}/.well-known/openid-configuration",
        issuer.trim_end_matches('/')
    );
    let doc: Value = client
        .get(&discovery)
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(|e| format!("issuer discovery: {e}"))?
        .json()
        .await
        .map_err(|e| format!("issuer discovery: {e}"))?;
    let jwks_uri = doc["jwks_uri"]
        .as_str()
        .filter(|u| url_ok(u))
        .ok_or("issuer discovery: no https jwks_uri")?;
    let jwks: Value = client
        .get(jwks_uri)
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(|e| format!("issuer keys: {e}"))?
        .json()
        .await
        .map_err(|e| format!("issuer keys: {e}"))?;
    jwks["keys"]
        .as_array()
        .cloned()
        .ok_or_else(|| "issuer keys: no keys".to_string())
}

/// What this daemon writes into the directory about itself.
pub struct Describe {
    /// `mac` or `phone-daemon`.
    pub kind: &'static str,
    pub name: String,
    pub os: Option<String>,
}

impl Describe {
    /// This Mac: its ComputerName (else the host name) and macOS version.
    pub fn mac() -> Describe {
        Describe {
            kind: "mac",
            name: computer_name(),
            os: macos_version().map(|v| format!("macOS {v}")),
        }
    }

    /// The daemon running on a phone, named after the phone.
    pub fn phone() -> Describe {
        let device = crate::device_identity::current_json();
        Describe {
            kind: "phone-daemon",
            name: device["name"]
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(computer_name),
            os: device["ios"].as_str().map(|v| format!("iOS {v}")),
        }
    }

    fn again(&self) -> Describe {
        if self.kind == "mac" {
            Describe::mac()
        } else {
            Describe::phone()
        }
    }
}

fn computer_name() -> String {
    #[cfg(target_os = "macos")]
    if let Some(name) = std::process::Command::new("/usr/sbin/scutil")
        .args(["--get", "ComputerName"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|n| !n.is_empty())
    {
        return name;
    }
    let mut buf = [0u8; 256];
    // SAFETY: gethostname writes at most buf.len() bytes into buf.
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
    if rc == 0 {
        let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        let name = String::from_utf8_lossy(&buf[..end]).trim().to_string();
        if !name.is_empty() {
            return name.trim_end_matches(".local").to_string();
        }
    }
    "iphone-use".to_string()
}

fn macos_version() -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("/usr/bin/sw_vers")
            .arg("-productVersion")
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .filter(|v| !v.is_empty())
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

fn clip(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

/// The directory record (docs/design/accounts.md, "Device records").
pub fn record(
    device_id: &str,
    describe: &Describe,
    relay: Option<String>,
    public: Option<String>,
    lan: Vec<String>,
) -> Value {
    let keep = |url: &String| {
        (url.starts_with("http://") || url.starts_with("https://")) && url.len() <= 512
    };
    let mut urls = serde_json::Map::new();
    if let Some(relay) = relay.filter(keep) {
        urls.insert("relay".into(), json!(relay));
    }
    if let Some(public) = public.filter(keep) {
        urls.insert("public".into(), json!(public));
    }
    let lan: Vec<String> = lan.into_iter().filter(keep).take(8).collect();
    if !lan.is_empty() {
        urls.insert("lan".into(), json!(lan));
    }
    let mut record = json!({
        "id": device_id,
        "kind": describe.kind,
        "name": clip(&describe.name, 64),
        "app_version": clip(env!("CARGO_PKG_VERSION"), 32),
        "urls": urls,
    });
    if let Some(os) = &describe.os {
        record["os"] = json!(clip(os, 64));
    }
    record
}

/// The daemon's account task: reload `account.json` when it changes, keep the
/// token fresh, keep the directory entry current. `relay_url` is the relay the
/// tunnel uses right now (`None` when it is off).
pub fn spawn(
    state: Arc<crate::http::AppState>,
    describe: Describe,
    relay_url: impl Fn() -> Option<String> + Send + 'static,
) {
    let state_dir = crate::instance::current().state_dir.clone();
    tokio::spawn(async move {
        let mut describe = describe;
        let mut described_at = Instant::now();
        loop {
            let account = state.account.clone();
            account.reload_if_changed();
            if let Some(file) = account.file() {
                if described_at.elapsed() >= PUT_EVERY {
                    // The name may have changed (System Settings › General › About).
                    describe = describe.again();
                    described_at = Instant::now();
                }
                let relay = relay_url()
                    .and_then(|relay| crate::relay_client::public_url(&relay, &state_dir));
                let public = std::env::var("IPHONE_USE_PUBLIC_URL")
                    .ok()
                    .map(|v| v.trim().trim_end_matches('/').to_string())
                    .filter(|v| !v.is_empty());
                let lan = state
                    .pairing
                    .lan_urls(None)
                    .into_iter()
                    .map(|url| format!("{url}{}", state.base_path))
                    .collect();
                let record = record(&file.device_id, &describe, relay, public, lan);
                account.sync_directory(record).await;
            }
            tokio::time::sleep(TICK).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One scripted (status, body) answer per connection, in order; records
    /// each request's first line and body.
    async fn mock(script: Vec<(u16, Value)>) -> (String, Arc<Mutex<Vec<String>>>) {
        mock_at(|_| script).await
    }

    /// [`mock`] whose script may name the mock's own address.
    async fn mock_at(
        make: impl FnOnce(&str) -> Vec<(u16, Value)>,
    ) -> (String, Arc<Mutex<Vec<String>>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let script = make(&url);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        tokio::spawn(async move {
            for (status, body) in script {
                let (mut tcp, _) = listener.accept().await.unwrap();
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let request = loop {
                    let n = tcp.read(&mut chunk).await.unwrap();
                    if n == 0 {
                        break String::from_utf8_lossy(&buf).to_string();
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&buf).to_string();
                    if let Some(end) = text.find("\r\n\r\n") {
                        let length = text[..end]
                            .lines()
                            .find_map(|l| {
                                l.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .map(|v| v.trim().parse::<usize>().unwrap())
                            })
                            .unwrap_or(0);
                        if buf.len() >= end + 4 + length {
                            break text;
                        }
                    }
                };
                let first = request.lines().next().unwrap_or("").to_string();
                let body_in = request.split("\r\n\r\n").nth(1).unwrap_or("").to_string();
                log.lock().unwrap().push(format!("{first} {body_in}"));
                let text = body.to_string();
                let reply = format!(
                    "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{text}",
                    text.len()
                );
                tcp.write_all(reply.as_bytes()).await.unwrap();
                let _ = tcp.shutdown().await;
            }
        });
        (url, seen)
    }

    fn run<F: std::future::Future>(f: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(f)
    }

    fn code(interval: u64, expires_in: u64) -> DeviceCode {
        DeviceCode {
            device_code: "dev-code".into(),
            user_code: "ABCD-EFGH".into(),
            verification_uri: "https://id.example/device".into(),
            verification_uri_complete: None,
            expires_in,
            interval,
        }
    }

    #[test]
    fn the_poll_waits_backs_off_on_slow_down_and_returns_the_tokens() {
        run(async {
            let (url, seen) = mock(vec![
                (400, json!({"error": "authorization_pending"})),
                (400, json!({"error": "slow_down"})),
                (400, json!({"error": "authorization_pending"})),
                (
                    200,
                    json!({"access_token": "at", "refresh_token": "rt", "expires_in": 600}),
                ),
            ])
            .await;
            let waits = Arc::new(Mutex::new(Vec::new()));
            let record = waits.clone();
            let tokens = poll_device_token(&http_client(), &url, "cli", &code(2, 600), move |d| {
                record.lock().unwrap().push(d.as_secs());
                async {}
            })
            .await
            .unwrap();
            assert_eq!(tokens.access_token, "at");
            assert_eq!(tokens.refresh_token.as_deref(), Some("rt"));
            // A wait before every poll; slow_down adds 5 s for good.
            assert_eq!(*waits.lock().unwrap(), vec![2, 2, 7, 7]);
            let seen = seen.lock().unwrap();
            assert_eq!(seen.len(), 4);
            assert!(seen[0].starts_with("POST / "), "{}", seen[0]);
            assert!(
                seen[0]
                    .contains("grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Adevice_code"),
                "{}",
                seen[0]
            );
            assert!(
                seen[0].contains("device_code=dev-code") && seen[0].contains("client_id=cli"),
                "{}",
                seen[0]
            );
        });
    }

    #[test]
    fn the_poll_stops_on_denial_expiry_and_its_own_deadline() {
        run(async {
            let (url, _) = mock(vec![(400, json!({"error": "access_denied"}))]).await;
            let result =
                poll_device_token(&http_client(), &url, "cli", &code(0, 600), |_| async {}).await;
            assert_eq!(result.unwrap_err(), PollError::Denied);

            let (url, _) = mock(vec![
                (400, json!({"error": "authorization_pending"})),
                (400, json!({"error": "expired_token"})),
            ])
            .await;
            let result =
                poll_device_token(&http_client(), &url, "cli", &code(0, 600), |_| async {}).await;
            assert_eq!(result.unwrap_err(), PollError::Expired);

            // The code's own lifetime: 3 polls of 5 s fit in 12 s, then stop.
            let (url, seen) = mock(vec![(400, json!({"error": "authorization_pending"})); 3]).await;
            let result =
                poll_device_token(&http_client(), &url, "cli", &code(5, 12), |_| async {}).await;
            assert_eq!(result.unwrap_err(), PollError::Expired);
            assert_eq!(seen.lock().unwrap().len(), 3);

            let (url, _) = mock(vec![(
                400,
                json!({"error": "invalid_client", "error_description": "nope"}),
            )])
            .await;
            let result =
                poll_device_token(&http_client(), &url, "cli", &code(0, 600), |_| async {}).await;
            assert!(
                matches!(result, Err(PollError::Other(ref e)) if e.contains("invalid_client")),
                "{result:?}"
            );
        });
    }

    #[test]
    fn refresh_tells_a_revoked_session_from_a_blip() {
        run(async {
            let (url, _) = mock(vec![
                (400, json!({"error": "invalid_grant"})),
                (503, json!({"error": "temporarily_unavailable"})),
                (
                    200,
                    json!({"access_token": "a2", "refresh_token": "r2", "expires_in": 60}),
                ),
            ])
            .await;
            let client = http_client();
            assert!(matches!(
                refresh(&client, &url, "cli", "r1").await,
                Err(RefreshError::InvalidGrant(_))
            ));
            assert!(matches!(
                refresh(&client, &url, "cli", "r1").await,
                Err(RefreshError::Transient(_))
            ));
            assert_eq!(
                refresh(&client, &url, "cli", "r1")
                    .await
                    .unwrap()
                    .refresh_token
                    .as_deref(),
                Some("r2")
            );
        });
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ipu-account-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sample(token_endpoint: &str) -> AccountFile {
        AccountFile {
            relay: "https://relay.example".into(),
            issuer: "https://id.example".into(),
            client_id: "cli".into(),
            app_client_id: "app".into(),
            sub: "user-1".into(),
            tid: Some("t".into()),
            name: Some("Leo".into()),
            email: None,
            refresh_token: "r1".into(),
            device_id: new_device_id(),
            token_endpoint: Some(token_endpoint.into()),
            revocation_endpoint: None,
        }
    }

    #[test]
    fn the_file_is_private_and_replaced_whole() {
        let dir = temp_dir("file");
        let file = sample("https://id.example/token");
        write(&dir, &file).unwrap();
        assert_eq!(read(&dir).unwrap(), file);
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(path(&dir)).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "{mode:o}");
        let mut next = file.clone();
        next.refresh_token = "r2".into();
        write(&dir, &next).unwrap();
        assert_eq!(read(&dir).unwrap().refresh_token, "r2");
        // No temp files left behind.
        let names: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names.len(), 1, "{names:?}");
        assert!(device_id_ok(&file.device_id));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_rotated_refresh_token_is_saved_at_once_and_invalid_grant_signs_out_until_the_file_changes()
    {
        run(async {
            let dir = temp_dir("rotate");
            let (url, seen) = mock(vec![
                (
                    200,
                    json!({"access_token": "a1", "refresh_token": "r2", "expires_in": 60}),
                ),
                (400, json!({"error": "invalid_grant"})),
            ])
            .await;
            write(&dir, &sample(&url)).unwrap();
            let account = Account::new(dir.clone());
            assert_eq!(account.access_token(false).await.as_deref(), Some("a1"));
            assert_eq!(
                read(&dir).unwrap().refresh_token,
                "r2",
                "the rotated token is on disk"
            );
            // Our own write is not taken for a new sign-in.
            assert!(!account.reload_if_changed());
            // A 60 s lifetime is inside the refresh margin: the next call refreshes, with r2.
            assert_eq!(account.access_token(false).await, None);
            assert!(seen.lock().unwrap()[1].contains("refresh_token=r2"));
            assert_eq!(account.status_json()["state"], "signed_out");
            // No more tries while signed out.
            assert_eq!(account.access_token(true).await, None);
            assert_eq!(seen.lock().unwrap().len(), 2);
            assert!(read(&dir).is_some(), "the file is kept");
            // A revoked session no longer opens the daemon to the app.
            assert_eq!(
                account.verify_app_token("x.y.z").await,
                Err(VerifyError::NotSignedIn)
            );
            // A new sign-in (the file changes) clears it.
            std::thread::sleep(Duration::from_millis(20));
            let mut again = sample(&url);
            again.refresh_token = "r9".into();
            write(&dir, &again).unwrap();
            assert!(account.reload_if_changed());
            assert_eq!(account.status_json()["state"], "signed_in");
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    fn now() -> u64 {
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs()
    }

    #[test]
    fn issuer_keys_are_fetched_once_and_again_for_an_unknown_kid_at_most_once_a_minute() {
        run(async {
            let signer = crate::jwt::test_keys::Signer::es256("k1");
            let jwks = json!({ "keys": [signer.jwk.clone()] });
            let (url, seen) = mock_at(|url| {
                let discovery = json!({ "issuer": url, "jwks_uri": format!("{url}/jwks") });
                vec![
                    (200, discovery.clone()),
                    (200, jwks.clone()),
                    (200, discovery),
                    (200, jwks),
                ]
            })
            .await;
            let mut file = sample(&url);
            file.issuer = url.clone();
            file.app_client_id = "app".into();
            let account = Account::build(None, Some(file), None);
            let claims = |sub: &str| json!({ "iss": url, "aud": "app", "sub": sub, "tid": "t", "exp": now() + 600 });
            let count = || seen.lock().unwrap().len();
            assert!(account
                .verify_app_token(&signer.token(&claims("user-1")))
                .await
                .is_ok());
            assert_eq!(count(), 2, "discovery, then the key set");
            assert!(seen.lock().unwrap()[0].starts_with("GET /.well-known/openid-configuration "));
            assert!(seen.lock().unwrap()[1].starts_with("GET /jwks "));
            assert!(account
                .verify_app_token(&signer.token(&claims("user-1")))
                .await
                .is_ok());
            assert_eq!(count(), 2, "cached");
            // Someone else's token is refused without a fetch.
            assert!(matches!(
                account
                    .verify_app_token(&signer.token(&claims("user-2")))
                    .await,
                Err(VerifyError::Invalid(_))
            ));
            assert_eq!(count(), 2);
            // An unknown kid refetches once…
            let rotated = signer.token_with_kid("k2", &claims("user-1"));
            assert!(matches!(
                account.verify_app_token(&rotated).await,
                Err(VerifyError::Invalid(_))
            ));
            assert_eq!(count(), 4);
            // …and not again within the minute.
            assert!(matches!(
                account.verify_app_token(&rotated).await,
                Err(VerifyError::Invalid(_))
            ));
            assert_eq!(count(), 4);
        });
    }

    #[test]
    fn the_directory_entry_is_written_once_per_change_and_logout_removes_it() {
        run(async {
            let dir = temp_dir("directory");
            let (url, seen) = mock(vec![
                (
                    200,
                    json!({"access_token": "a1", "refresh_token": "r2", "expires_in": 600}),
                ),
                (200, json!({"id": "x"})),
                (
                    200,
                    json!({"access_token": "a2", "refresh_token": "r3", "expires_in": 600}),
                ),
                (200, json!({})),
                (200, json!({})),
            ])
            .await;
            let mut file = sample(&url);
            file.relay = url.clone();
            file.revocation_endpoint = Some(format!("{url}/revoke"));
            write(&dir, &file).unwrap();
            let account = Account::new(dir.clone());
            let describe = Describe {
                kind: "mac",
                name: "Leo's Mac".into(),
                os: None,
            };
            let entry = record(
                &file.device_id,
                &describe,
                None,
                None,
                vec!["http://192.168.0.5:44321".into()],
            );
            account.sync_directory(entry.clone()).await;
            account.sync_directory(entry).await;
            {
                let seen = seen.lock().unwrap();
                assert_eq!(seen.len(), 2, "{seen:?}");
                assert!(
                    seen[0].starts_with("POST / ") && seen[0].contains("grant_type=refresh_token")
                );
                assert!(
                    seen[1].starts_with(&format!("PUT /v1/devices/{} ", file.device_id)),
                    "{}",
                    seen[1]
                );
                assert!(seen[1].contains("\"kind\":\"mac\""), "{}", seen[1]);
            }
            assert!(account.status_json()["directory_updated_secs_ago"].is_u64());
            let answer = account.logout().await;
            assert_eq!(answer["device_removed"], true, "{answer}");
            assert_eq!(answer["revoked"], true, "{answer}");
            let seen = seen.lock().unwrap();
            assert_eq!(seen.len(), 5, "{seen:?}");
            assert!(seen[2].starts_with("POST / ") && seen[2].contains("refresh_token=r2"));
            assert!(seen[3].starts_with(&format!("DELETE /v1/devices/{} ", file.device_id)));
            // The newest token is the one revoked.
            assert!(
                seen[4].starts_with("POST /revoke ") && seen[4].contains("token=r3"),
                "{}",
                seen[4]
            );
            assert!(read(&dir).is_none(), "account.json is gone");
            assert_eq!(account.status_json()["state"], "not_signed_in");
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    #[test]
    fn a_sign_in_during_a_refresh_is_not_overwritten() {
        let dir = temp_dir("race");
        let file = sample("https://id.example/token");
        write(&dir, &file).unwrap();
        let account = Account::new(dir.clone());
        let mut fresh = file.clone();
        fresh.sub = "user-2".into();
        fresh.refresh_token = "new-login".into();
        write(&dir, &fresh).unwrap();
        account.save_rotated(&file, "r1", "rotated".into());
        assert_eq!(read(&dir).unwrap(), fresh);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_record_follows_the_relay_limits() {
        let describe = Describe {
            kind: "mac",
            name: "n".repeat(100),
            os: Some("macOS 27.0".into()),
        };
        let lan: Vec<String> = (0..12)
            .map(|i| format!("http://192.168.0.{i}:44321"))
            .collect();
        let r = record(
            &"d".repeat(32),
            &describe,
            Some("https://relay/p/abc".into()),
            None,
            lan,
        );
        assert_eq!(r["kind"], "mac");
        assert_eq!(r["name"].as_str().unwrap().chars().count(), 64);
        assert_eq!(r["urls"]["lan"].as_array().unwrap().len(), 8);
        assert_eq!(r["urls"]["relay"], "https://relay/p/abc");
        assert!(r["urls"].get("public").is_none());
        assert_eq!(r["os"], "macOS 27.0");
    }

    #[test]
    fn only_https_or_loopback_urls_are_trusted() {
        assert!(url_ok("https://relay.example"));
        assert!(url_ok("http://127.0.0.1:8787"));
        assert!(url_ok("http://localhost/x"));
        assert!(!url_ok("http://relay.example"));
        assert!(!url_ok("http://127.0.0.1.evil.example"));
        assert!(!url_ok("off"));
        assert!(!url_ok("https://"));
    }

    #[test]
    fn identity_comes_from_the_id_token_with_the_access_token_filling_gaps() {
        use base64::Engine as _;
        let jwt = |claims: Value| {
            let e = |v: String| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(v);
            format!(
                "{}.{}.sig",
                e(json!({"alg": "none"}).to_string()),
                e(claims.to_string())
            )
        };
        let tokens = Tokens {
            access_token: jwt(json!({"sub": "u1", "tid": "t1"})),
            id_token: Some(jwt(
                json!({"sub": "u1", "name": "Leo", "email": "l@example.com"}),
            )),
            ..Default::default()
        };
        let claims = identity_claims(&tokens).unwrap();
        assert_eq!(claims["tid"], "t1");
        assert_eq!(claims["name"], "Leo");
        let opaque = Tokens {
            access_token: "opaque".into(),
            ..Default::default()
        };
        assert!(identity_claims(&opaque).is_none());
    }
}
