//! First-run commands: `iphone-use setup | doctor | status | try | login`.
//!
//! They find the installed daemon of one instance (`--instance`, else
//! `IPHONE_USE_INSTANCE`, else the default) through its LaunchAgent, so a
//! person never has to know where `setup-runner.sh` lives, which port the daemon
//! took, or what the agent token is.

use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};

use server::instance::Instance;
use server::locale::prefers_chinese;

const DEFAULT_PORT: u16 = 44321;
const TRY_OWNER: &str = "iphone-use-try";
/// A parked runner rebuilds from its cached product in ~15–25 s; a first
/// start after an upgrade can take a minute.
const START_WAIT: Duration = Duration::from_secs(150);

pub struct Target {
    pub instance: Instance,
    base: String,
    token: Option<String>,
}

impl Target {
    pub fn resolve(name: Option<&str>) -> Result<Target> {
        let name = name
            .map(str::to_string)
            .or_else(|| std::env::var("IPHONE_USE_INSTANCE").ok())
            .unwrap_or_default();
        let home = std::env::var("HOME").context("HOME is not set")?;
        let instance = Instance::derive(&name, home, None).map_err(|e| anyhow!(e))?;
        // The same order as the MCP server: explicit environment first, then
        // the daemon's own LaunchAgent.
        let env = |key: &str| std::env::var(key).ok().filter(|v| !v.trim().is_empty());
        let base = env("IPHONE_USE_URL")
            .map(|url| url.trim_end_matches('/').to_string())
            .unwrap_or_else(|| {
                let port = plist_env(&instance.daemon_label, "IPHONE_USE_PORT")
                    .and_then(|p| p.trim().parse::<u16>().ok())
                    .unwrap_or(DEFAULT_PORT);
                format!("http://127.0.0.1:{port}")
            });
        let token = env("IPHONE_USE_TOKEN").or_else(|| {
            plist_env(&instance.daemon_label, "IPHONE_USE_AGENT_TOKEN")
                .or_else(|| plist_env(&instance.daemon_label, "IPHONE_USE_PASSWORD"))
        });
        Ok(Target {
            instance,
            base,
            token,
        })
    }

    /// An installed instance by its LaunchAgent alone. Unlike [`resolve`],
    /// `IPHONE_USE_URL` and `IPHONE_USE_TOKEN` cannot point it elsewhere.
    ///
    /// [`resolve`]: Target::resolve
    pub fn installed(name: &str) -> Result<Target> {
        let home = std::env::var("HOME").context("HOME is not set")?;
        let instance = Instance::derive(name, home, None).map_err(|e| anyhow!(e))?;
        let port = plist_env(&instance.daemon_label, "IPHONE_USE_PORT")
            .and_then(|p| p.trim().parse::<u16>().ok())
            .with_context(|| format!("{name} is not installed on this computer"))?;
        let token = plist_env(&instance.daemon_label, "IPHONE_USE_AGENT_TOKEN")
            .or_else(|| plist_env(&instance.daemon_label, "IPHONE_USE_PASSWORD"));
        Ok(Target { instance, base: format!("http://127.0.0.1:{port}"), token })
    }

    /// One request to this instance's daemon: the HTTP status and JSON body.
    pub fn request(&self, method: reqwest::Method, path: &str, body: Option<Value>) -> Result<(u16, Value)> {
        Daemon::new(self)?.call(method, path, body)
    }

    fn base(&self) -> String {
        self.base.clone()
    }

    /// The daemon's address, for `account_cli`'s own calls.
    pub fn daemon_base(&self) -> &str {
        &self.base
    }

    /// The bearer token from the environment or the daemon's LaunchAgent.
    pub fn daemon_token(&self) -> Option<&str> {
        self.token.as_deref()
    }

    /// The state directory the daemon of this instance uses: an
    /// IPHONE_USE_STATE_DIR override from the environment, else the one in
    /// its LaunchAgent (install.sh carries it there), else the derived one.
    pub fn daemon_state_dir(&self) -> std::path::PathBuf {
        std::env::var("IPHONE_USE_STATE_DIR")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .or_else(|| plist_env(&self.instance.daemon_label, "IPHONE_USE_STATE_DIR"))
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| self.instance.state_dir.clone())
    }

    /// The daemon's password is set (remote access refuses an open daemon).
    pub fn has_password(&self) -> bool {
        std::env::var("IPHONE_USE_PASSWORD")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .or_else(|| plist_env(&self.instance.daemon_label, "IPHONE_USE_PASSWORD"))
            .is_some_and(|v| !v.trim().is_empty())
    }

    /// The port the daemon listens on.
    pub fn port(&self) -> u16 {
        self.base
            .rsplit(':')
            .next()
            .and_then(|p| p.trim_end_matches('/').parse().ok())
            .unwrap_or(DEFAULT_PORT)
    }

    /// `POST /agent/login-link`: one-time sign-in links (see the daemon).
    pub fn login_link(&self) -> Result<Value> {
        let daemon = Daemon::new(self)?;
        let (code, link) = daemon.call(reqwest::Method::POST, "/agent/login-link", None)?;
        if code != 200 {
            bail!("the daemon could not make a sign-in link (HTTP {code})");
        }
        Ok(link)
    }

    /// `GET /agent/status`, or None when the daemon does not answer.
    pub fn daemon_status(&self) -> Option<Value> {
        let daemon = Daemon::new(self).ok()?;
        match daemon.call(reqwest::Method::GET, "/agent/status", None) {
            Ok((200, status)) => Some(status),
            _ => None,
        }
    }

    fn setup_script(&self) -> std::path::PathBuf {
        self.instance.state_dir.join("setup-runner.sh")
    }

    fn named(&self) -> Option<&str> {
        (self.instance.name != server::instance::DEFAULT_NAME)
            .then_some(self.instance.name.as_str())
    }

    /// The command that reaches this same instance again, for messages.
    fn command(&self, sub: &str) -> String {
        match self.named() {
            Some(name) => format!("iphone-use {sub} --instance {name}"),
            None => format!("iphone-use {sub}"),
        }
    }
}

fn plist_env(label: &str, key: &str) -> Option<String> {
    // A plist written before a rename spells the key the old way.
    plist_env_as(label, key).or_else(|| {
        core::env::legacy_names(key)
            .into_iter()
            .find_map(|old| plist_env_as(label, &old))
    })
}

fn plist_env_as(label: &str, key: &str) -> Option<String> {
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
        .filter(|v| !v.is_empty())
}

// ---------------------------------------------------------------------------
// test / schedule: iphone-use-mcp, pointed at this instance
// ---------------------------------------------------------------------------

/// Run `iphone-use-mcp <args…>` against this instance's daemon and return
/// its exit code. The token goes through the environment, never argv.
pub fn run_mcp(target: &Target, args: &[String]) -> i32 {
    let Some(mcp) = server::flows::mcp_binary() else {
        eprintln!("iphone-use-mcp is not installed next to iphone-use; re-run the installer");
        return 2;
    };
    let mut command = std::process::Command::new(mcp);
    command.args(args).env("IPHONE_USE_URL", target.base());
    match &target.token {
        Some(token) => command.env("IPHONE_USE_TOKEN", token),
        None => command.env_remove("IPHONE_USE_TOKEN"),
    };
    match command.status() {
        Ok(status) => status.code().unwrap_or(1),
        Err(error) => {
            eprintln!("could not run iphone-use-mcp: {error}");
            2
        }
    }
}

// ---------------------------------------------------------------------------
// setup / doctor: the instance's own setup-runner.sh
// ---------------------------------------------------------------------------

pub fn run_setup(target: &Target, args: &[String]) -> i32 {
    let script = target.setup_script();
    if !script.is_file() {
        eprintln!(
            "iphone-use is not installed for this {} ({} is missing). Install it with:\n  curl -fsSL https://raw.githubusercontent.com/leeguooooo/iphone-use/main/install.sh | sh",
            match target.named() {
                Some(name) => format!("instance ({name})"),
                None => "Mac".to_string(),
            },
            script.display()
        );
        return 2;
    }
    // `--force`: take the phone over even while another session holds it.
    // `--xcode <Xcode.app|system>`: this phone's own Xcode, persisted.
    let force = args.iter().any(|a| a == "--force");
    let mut xcode = None;
    let mut rest: Vec<&String> = Vec::new();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--force" {
            continue;
        }
        if arg == "--xcode" {
            xcode = iter.next().cloned();
            continue;
        }
        if let Some(value) = arg.strip_prefix("--xcode=") {
            xcode = Some(value.to_string());
            continue;
        }
        rest.push(arg);
    }
    let args = rest;
    let mut command = std::process::Command::new("/bin/bash");
    command.arg(&script).args(args);
    if force {
        command.env("IPHONE_USE_SETUP_FORCE", "1");
    }
    if let Some(xcode) = xcode {
        command.env("IPHONE_USE_XCODE", xcode);
    }
    if let Some(name) = target.named() {
        command.env("IPHONE_USE_INSTANCE", name);
    }
    match command.status() {
        Ok(status) => status.code().unwrap_or(1),
        Err(error) => {
            eprintln!("could not run {}: {error}", script.display());
            1
        }
    }
}

/// `iphone-use doctor`: the native preflight, for this instance.
pub fn run_doctor(target: &Target) -> i32 {
    // Before any thread exists: the setup engine resolves the instance (and
    // everything else) from the environment, exactly as the script does.
    std::env::set_var("IPHONE_USE_INSTANCE", &target.instance.name);
    server::setup::main(&["doctor".to_string()])
}

// ---------------------------------------------------------------------------
// a tiny blocking client for the daemon's agent API
// ---------------------------------------------------------------------------

struct Daemon<'a> {
    target: &'a Target,
    owner: String,
    runtime: tokio::runtime::Runtime,
    client: reqwest::Client,
}

impl<'a> Daemon<'a> {
    fn new(target: &'a Target) -> Result<Self> {
        Ok(Daemon {
            target,
            owner: TRY_OWNER.to_string(),
            runtime: tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?,
            client: reqwest::Client::builder()
                .no_proxy()
                .connect_timeout(Duration::from_secs(3))
                .timeout(Duration::from_secs(60))
                .build()?,
        })
    }

    fn call(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<(u16, Value)> {
        let mut request = self
            .client
            .request(method.clone(), format!("{}{path}", self.target.base()))
            .header("X-Phone-Owner", &self.owner);
        if let Some(token) = &self.target.token {
            request = request.bearer_auth(token);
        }
        if method != reqwest::Method::GET {
            request = request.header("X-Phone-Control", "1");
        }
        if let Some(body) = body {
            request = request.json(&body);
        }
        self.runtime.block_on(async {
            let response = request.send().await.map_err(|error| {
                anyhow!(
                    "the iphone-use daemon is not answering on {} ({error}); is it installed? run {}",
                    self.target.base(),
                    self.target.command("doctor")
                )
            })?;
            let status = response.status().as_u16();
            let text = response.text().await.unwrap_or_default();
            let value = serde_json::from_str(&text).unwrap_or_else(|_| json!({ "raw": text }));
            Ok((status, value))
        })
    }

    fn status(&self) -> Result<Value> {
        let (code, value) = self.call(reqwest::Method::GET, "/agent/status", None)?;
        if code == 401 {
            bail!("the daemon refused the token in its LaunchAgent (HTTP 401)");
        }
        Ok(value)
    }

    fn metrics(&self, owner: Option<&str>) -> Result<Value> {
        let path = match owner {
            Some(owner) => format!("/agent/metrics?owner={}", urlencode(owner)),
            None => "/agent/metrics".to_string(),
        };
        let (code, value) = self.call(reqwest::Method::GET, &path, None)?;
        if code == 401 {
            bail!("the daemon refused the token in its LaunchAgent (HTTP 401)");
        }
        if code == 404 {
            bail!("this daemon has no /agent/metrics yet; upgrade it (iphone-use upgrade)");
        }
        // Only a 2xx that says ok:true is a report; anything else is an
        // error, never rendered as "0 runs".
        if !(200..300).contains(&code) || value["ok"] != Value::Bool(true) {
            let reason = value["error"].as_str().unwrap_or("no report in the answer");
            bail!("the daemon could not report metrics (HTTP {code}: {reason})");
        }
        Ok(value)
    }

    fn input(&self, action: Value) -> Result<Value> {
        let (code, value) = self.call(reqwest::Method::POST, "/agent/input", Some(action))?;
        if code == 409 {
            bail!("{}", owned_message(&value));
        }
        if value.get("ok") != Some(&Value::Bool(true)) {
            bail!(
                "the phone did not accept the step: {}",
                value
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown error")
            );
        }
        Ok(value)
    }

    fn release(&self) {
        let _ = self.call(
            reqwest::Method::POST,
            "/agent/owner",
            Some(json!({ "release": true })),
        );
    }
}

impl Drop for Daemon<'_> {
    fn drop(&mut self) {
        // Same reason as `update::fetch_latest_tag_blocking`: never wait on a
        // DNS/connect task that outlived its timeout.
        let runtime = std::mem::replace(
            &mut self.runtime,
            tokio::runtime::Builder::new_current_thread()
                .build()
                .expect("an empty runtime"),
        );
        runtime.shutdown_background();
    }
}

fn owned_message(value: &Value) -> String {
    let owner = value
        .get("owner")
        .and_then(Value::as_str)
        .unwrap_or("another session");
    format!("the phone is being driven by {owner}; try again when it is done")
}

/// One `{zh, en}` pair in the person's language, or whichever half exists.
fn localized(pair: &Value, chinese: bool) -> Option<String> {
    let zh = pair.get("zh").and_then(Value::as_str).filter(|s| !s.is_empty());
    let en = pair.get("en").and_then(Value::as_str).filter(|s| !s.is_empty());
    match (zh, en) {
        (Some(zh), _) if chinese => Some(zh.to_string()),
        (_, Some(en)) => Some(en.to_string()),
        (Some(zh), None) => Some(zh.to_string()),
        _ => None,
    }
}

/// What the person should do next, in their language when we have both.
fn next_step(status: &Value) -> Option<String> {
    localized(status.get("next_step")?, prefers_chinese())
}

fn hint(status: &Value) -> Option<String> {
    next_step(status).or_else(|| {
        status
            .get("hint")
            .and_then(Value::as_str)
            .filter(|h| !h.is_empty())
            .map(str::to_string)
    })
}

// ---------------------------------------------------------------------------
// auth: log the app on the phone in from the password vault
// ---------------------------------------------------------------------------

/// `iphone-use auth login --bwu` / `auth code`: one call to the daemon, which
/// reads the vault itself. Prints the daemon's answer; the exit code is 0 only
/// when it says ok.
pub fn run_auth(target: &Target, path: &str, body: Value) -> Result<i32> {
    let mut daemon = Daemon::new(target)?;
    daemon.owner = std::env::var("IPHONE_USE_OWNER")
        .ok()
        .filter(|owner| !owner.trim().is_empty())
        .unwrap_or_else(|| "iphone-use-auth".to_string());
    run_auth_with_daemon(&daemon, path, body)
}

fn run_auth_with_daemon(daemon: &Daemon<'_>, path: &str, body: Value) -> Result<i32> {
    let response = daemon.call(reqwest::Method::POST, path, Some(body));
    // A completed response ends this one-shot CLI's phone work. A transport
    // error does not prove that the server stopped filling credentials, so
    // leave that lease to expire; never act on another owner's refusal.
    let owned_by_other = matches!(&response, Ok((409, value))
        if value.get("error").and_then(Value::as_str) == Some("phone_owned"));
    if response.is_ok() && !owned_by_other {
        daemon.release();
    }
    let (code, value) = response?;
    if code == 409 && value.get("error").and_then(Value::as_str) == Some("phone_owned") {
        bail!("{}", owned_message(&value));
    }
    println!("{}", serde_json::to_string_pretty(&value)?);
    // Sent is not done: a form still on screen after the tap is a failure.
    let still = |key: &str| value.get(key) == Some(&Value::Bool(true));
    Ok(
        if value.get("ok") == Some(&Value::Bool(true))
            && !still("login_form_still_visible")
            && !still("code_field_still_visible")
        {
            0
        } else {
            1
        },
    )
}

// ---------------------------------------------------------------------------
// status
// ---------------------------------------------------------------------------

fn urlencode(text: &str) -> String {
    text.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// `iphone-use metrics`: per-run task metrics from the daemon.
pub fn run_metrics(target: &Target, owner: Option<&str>, as_json: bool) -> Result<i32> {
    let daemon = Daemon::new(target)?;
    let report = daemon.metrics(owner)?;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(0);
    }
    print!("{}", format_metrics(&report));
    Ok(0)
}

/// A short human view of `/agent/metrics`: one line per run.
fn format_metrics(report: &Value) -> String {
    let mut out = String::new();
    let line = |run: &Value| {
        let owner = run["key"]["owner"].as_str().unwrap_or("?");
        let id = run["key"]["run_id"].as_str().unwrap_or("(inferred)");
        let state = run["closed"].as_str().unwrap_or("unknown");
        let ms = |key: &str| {
            run[key]
                .as_u64()
                .map_or("-".to_string(), |v| format!("{v}ms"))
        };
        format!(
            "  {owner} {id} [state: {state}]: {} calls ({} batch, {} observed, {} flow), p50 {} p95 {}, \
             stale {}, unknown {}, model turns {}{}\n",
            run["tool_calls"],
            run["batch_calls"],
            run["observed_calls"],
            run["flow_calls"],
            ms("call_p50_ms"),
            ms("call_p95_ms"),
            run["stale"],
            run["outcome_unknown"],
            run["model_round_trips"]
                .as_u64()
                .map_or("n/a".to_string(), |v| v.to_string()),
            if run["incomplete"] == Value::Bool(true) {
                " — incomplete"
            } else {
                ""
            },
        )
    };
    for (title, key) in [("open runs", "open"), ("recent runs", "recent")] {
        let runs = report[key].as_array().cloned().unwrap_or_default();
        out.push_str(&format!("{title}: {}\n", runs.len()));
        for run in &runs {
            out.push_str(&line(run));
        }
    }
    out.push_str("calls are HTTP calls to this daemon, not model turns\n");
    out
}

pub fn run_status(target: &Target, as_json: bool) -> Result<i32> {
    let daemon = Daemon::new(target)?;
    let status = daemon.status()?;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&status)?);
    } else {
        print_status(target, &status);
    }
    Ok(if status["drivable"] == Value::Bool(true) {
        0
    } else {
        1
    })
}

fn print_status(target: &Target, status: &Value) {
    let version = status["version"].as_str().unwrap_or("?");
    let instance = target
        .named()
        .map(|n| format!(" ({n})"))
        .unwrap_or_default();
    if status["drivable"] == Value::Bool(true) {
        println!("✓ iphone-use {version}{instance}: the iPhone is ready for agents");
    } else {
        let mode = status["mode"].as_str().unwrap_or("?");
        let blocker = status["setup_blocked_on"].as_str().unwrap_or("");
        let state = match (mode, blocker) {
            (_, b) if !b.is_empty() => format!("blocked ({b})"),
            ("offline", _) if status["released"] == Value::Bool(true) => {
                "parked while idle; the next agent request starts it".to_string()
            }
            (m, _) => m.to_string(),
        };
        println!("✗ iphone-use {version}{instance}: not ready — {state}");
        if let Some(hint) = hint(status) {
            println!("  {hint}");
        }
    }
    if let Some(owner) = status["owner"].as_str() {
        println!("  in use by: {owner}");
    }
    if let Some(line) = lock_line(status, prefers_chinese()) {
        println!("  {line}");
    }
    if let Some(line) = signing_line(&target.instance.state_dir, core::clock::unix_now(), prefers_chinese()) {
        println!("  {line}");
    }
}

/// Days left on the Phone Use app's signing, shown in its last 30: after it
/// runs out the app no longer opens and the phone can't be reached remotely.
fn signing_line(state_dir: &std::path::Path, now: u64, chinese: bool) -> Option<String> {
    let note: Value = serde_json::from_slice(&std::fs::read(state_dir.join(server::setup::app::SIGNING_FILE)).ok()?).ok()?;
    let expires_at = note["expires_at"].as_u64()?;
    let days = expires_at.saturating_sub(now) / 86_400;
    if days > 30 {
        return None;
    }
    Some(match (expires_at <= now, chinese) {
        (true, true) => "Phone Use 签名已过期：在 Mac 上运行 iphone-use setup-app 重签".into(),
        (true, false) => "Phone Use signing has expired: run iphone-use setup-app on the Mac".into(),
        (false, true) => format!("Phone Use 签名 {days} 天后到期：每晚任务会自动重签，也可以现在运行 iphone-use setup-app"),
        (false, false) => format!("Phone Use signing expires in {days} days: the nightly job re-signs it, or run iphone-use setup-app now"),
    })
}

#[cfg(test)]
mod signing_line_tests {
    use super::signing_line;

    #[test]
    fn warns_only_in_the_last_month() {
        let dir = std::env::temp_dir().join(format!("ipu-signing-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let now = 1_800_000_000;
        assert!(signing_line(&dir, now, false).is_none(), "no note, no line");
        let write = |at: u64| std::fs::write(dir.join(server::setup::app::SIGNING_FILE), format!(r#"{{"expires_at":{at}}}"#)).unwrap();
        write(now + 90 * 86_400);
        assert!(signing_line(&dir, now, false).is_none());
        write(now + 10 * 86_400 + 5);
        assert!(signing_line(&dir, now, false).unwrap().contains("10 days"));
        write(now - 1);
        assert!(signing_line(&dir, now, true).unwrap().contains("已过期"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// The lock-screen line of `iphone-use status`: shown when the phone will
/// lock on its own (`lock_readiness`), so the owner can change Auto-Lock.
/// Label and hint follow the same language as `next_step` above it.
fn lock_line(status: &Value, chinese: bool) -> Option<String> {
    let readiness = &status["lock_readiness"];
    let label = match (readiness["verdict"].as_str()?, chinese) {
        ("will_lock_needs_person", false) => "lock screen: needs a person",
        ("will_lock_needs_person", true) => "锁屏：需要有人解锁",
        ("will_lock_auto_unlocks", false) => "lock screen: unlocks by itself",
        ("will_lock_auto_unlocks", true) => "锁屏：会自动解锁",
        _ => return None,
    };
    Some(match localized(&readiness["hint"], chinese) {
        Some(hint) => format!("{label} — {hint}"),
        None => label.to_string(),
    })
}

// ---------------------------------------------------------------------------
// try: a harmless first run
// ---------------------------------------------------------------------------

pub fn run_try(target: &Target) -> Result<i32> {
    let daemon = Daemon::new(target)?;
    let result = try_steps(&daemon);
    daemon.release();
    match result {
        Ok(()) => Ok(0),
        Err(error) => {
            eprintln!("✗ {error:#}");
            Ok(1)
        }
    }
}

fn try_steps(daemon: &Daemon) -> Result<()> {
    let mut status = daemon.status()?;
    if let Some(owner) = status["owner"].as_str() {
        if owner != TRY_OWNER {
            bail!("{}", owned_message(&status));
        }
    }
    if status["drivable"] != Value::Bool(true) {
        let blocker = status["setup_blocked_on"].as_str().unwrap_or("");
        if !blocker.is_empty() {
            bail!(
                "the iPhone is not ready: {}\n  then run {}",
                hint(&status).unwrap_or_else(|| blocker.to_string()),
                daemon.target.command("try")
            );
        }
        println!("Starting the device runner on the iPhone (keep it unlocked)…");
        let (code, value) = daemon.call(
            reqwest::Method::POST,
            "/agent/mode",
            Some(json!({ "mode": "agent" })),
        )?;
        if code == 409 {
            bail!("{}", owned_message(&value));
        }
        let deadline = Instant::now() + START_WAIT;
        loop {
            std::thread::sleep(Duration::from_secs(3));
            status = daemon.status()?;
            if status["drivable"] == Value::Bool(true) {
                break;
            }
            let blocker = status["setup_blocked_on"].as_str().unwrap_or("");
            if !blocker.is_empty() || Instant::now() > deadline {
                bail!(
                    "the iPhone did not become ready: {}\n  check with {}",
                    hint(&status).unwrap_or_else(|| "no reason reported".to_string()),
                    daemon.target.command("doctor")
                );
            }
        }
    }

    println!("Opening Settings on the iPhone…");
    daemon.input(json!({ "type": "launch_app", "bundle": "com.apple.Preferences" }))?;
    std::thread::sleep(Duration::from_millis(800));
    let started = Instant::now();
    let (code, screen) = daemon.call(reqwest::Method::GET, "/agent/elements", None)?;
    if code != 200 {
        bail!("could not read the screen (HTTP {code})");
    }
    let seconds = started.elapsed().as_secs_f32();
    let labels = visible_labels(&screen, 8);
    if labels.is_empty() {
        println!("Read the screen in {seconds:.1} s, but it had no labelled controls.");
    } else {
        println!(
            "✓ Read the screen in {seconds:.1} s. I can see: {}",
            labels.join(", ")
        );
    }
    daemon.input(json!({ "type": "shortcut", "name": "home" }))?;
    println!("✓ Back on the Home Screen. An agent can now drive this iPhone the same way.");
    println!(
        "  Connect one: the iphone-use MCP server, or the HTTP API on {}",
        daemon.target.base()
    );
    Ok(())
}

/// The first `limit` distinct labels of on-screen controls, in tree order.
fn visible_labels(screen: &Value, limit: usize) -> Vec<String> {
    let mut labels: Vec<String> = Vec::new();
    let rows = screen["elements"].as_array().cloned().unwrap_or_default();
    for row in rows {
        if row["visible"] == Value::Bool(false) {
            continue;
        }
        if !matches!(
            row["kind"].as_str(),
            Some("Button" | "Cell" | "Switch" | "Link")
        ) {
            continue;
        }
        let Some(label) = row["label"].as_str().map(str::trim) else {
            continue;
        };
        // Skip empty labels and reverse-DNS identifiers that leaked into labels.
        if label.is_empty() || (label.contains('.') && !label.contains(' ')) {
            continue;
        }
        if !labels.iter().any(|l| l == label) {
            labels.push(label.to_string());
        }
        if labels.len() == limit {
            break;
        }
    }
    labels
}

// ---------------------------------------------------------------------------
// login: sign this Mac's browser in once, show a QR for the phone
// ---------------------------------------------------------------------------

pub fn run_login(target: &Target, open: bool) -> Result<i32> {
    let daemon = Daemon::new(target)?;
    let (code, link) = daemon.call(reqwest::Method::POST, "/agent/login-link", None)?;
    if code != 200 {
        bail!("the daemon could not make a sign-in link (HTTP {code})");
    }
    let url = link["url"]
        .as_str()
        .context("no sign-in link in the answer")?;
    let minutes = link["expires_in_secs"].as_u64().unwrap_or(300) / 60;
    if open && can_open_browser() {
        let opened = std::process::Command::new("/usr/bin/open")
            .arg(url)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if opened {
            println!("✓ Opened the control page in your browser (signed in with a one-time link).");
        } else {
            println!("Open this one-time sign-in link in a browser on this Mac ({minutes} min):\n  {url}");
        }
    } else {
        println!(
            "Open this one-time sign-in link in a browser on this Mac ({minutes} min):\n  {url}"
        );
    }
    if let Some(lan_url) = link["lan_url"].as_str() {
        if let Some(qr) = terminal_qr(lan_url) {
            println!("\nOn the iPhone, scan this with the Camera to control it from Safari or the Phone Use Remote app ({minutes} min, one use):\n");
            println!("{qr}");
        }
    }
    if let Some(remote_url) = link["remote_url"].as_str() {
        println!("\nFrom another network (Tailscale / Cloudflare Tunnel), open this one-time link ({minutes} min, one use):\n  {remote_url}");
        if link["lan_url"].is_null() {
            if let Some(qr) = terminal_qr(remote_url) {
                println!("\n{qr}");
            }
        }
    }
    Ok(0)
}

/// `open` only makes sense in the logged-in desktop session, not over SSH.
fn can_open_browser() -> bool {
    std::env::var_os("SSH_CONNECTION").is_none()
        && std::env::var_os("SSH_TTY").is_none()
        && std::path::Path::new("/usr/bin/open").exists()
}

pub fn terminal_qr(text: &str) -> Option<String> {
    let code = qrcode::QrCode::with_error_correction_level(text, qrcode::EcLevel::L).ok()?;
    Some(
        code.render::<qrcode::render::unicode::Dense1x2>()
            .dark_color(qrcode::render::unicode::Dense1x2::Light)
            .light_color(qrcode::render::unicode::Dense1x2::Dark)
            .quiet_zone(true)
            .build(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auth_releases_its_lease_after_success_and_failure_but_not_another_owner() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        for (status, reply, expected_requests, expected_exit) in [
            (200, json!({"ok": true}), 2, Some(0)),
            (
                400,
                json!({"ok": false, "error": "phone_number_required"}),
                2,
                Some(1),
            ),
            (
                409,
                json!({"ok": false, "error": "phone_owned", "owner": "other"}),
                1,
                None,
            ),
            (0, Value::Null, 1, None), // Drop the connection after accepting the request.
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let address = listener.local_addr().unwrap();
            let (finished, caller_finished) = std::sync::mpsc::channel();
            let server = std::thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(5);
                let mut requests = Vec::new();
                for index in 0..expected_requests {
                    let (mut stream, _) = loop {
                        match listener.accept() {
                            Ok(connection) => break connection,
                            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                                assert!(Instant::now() < deadline, "missing auth cleanup request");
                                std::thread::sleep(Duration::from_millis(5));
                            }
                            Err(error) => panic!("fixture accept: {error}"),
                        }
                    };
                    // On macOS an accepted socket inherits the listener's
                    // non-blocking mode: read before the request arrives
                    // returns WouldBlock. Block, bounded by the read timeout.
                    stream.set_nonblocking(false).unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(2)))
                        .unwrap();
                    let mut raw = Vec::new();
                    loop {
                        let mut buffer = [0; 1024];
                        let size = stream.read(&mut buffer).unwrap();
                        assert!(size > 0);
                        raw.extend_from_slice(&buffer[..size]);
                        if let Some(header_end) =
                            raw.windows(4).position(|bytes| bytes == b"\r\n\r\n")
                        {
                            let headers =
                                String::from_utf8_lossy(&raw[..header_end]).to_ascii_lowercase();
                            let length = headers
                                .lines()
                                .find_map(|line| {
                                    line.strip_prefix("content-length:")
                                        .and_then(|value| value.trim().parse::<usize>().ok())
                                })
                                .unwrap_or(0);
                            if raw.len() >= header_end + 4 + length {
                                break;
                            }
                        }
                    }
                    requests.push(String::from_utf8(raw).unwrap());
                    if status == 0 {
                        drop(stream);
                        loop {
                            assert!(matches!(listener.accept(), Err(error)
                                if error.kind() == std::io::ErrorKind::WouldBlock),
                                "an unknown credential write must not release its lease");
                            if caller_finished.try_recv().is_ok() {
                                return requests;
                            }
                            assert!(Instant::now() < deadline, "auth caller did not finish");
                            std::thread::sleep(Duration::from_millis(5));
                        }
                    }
                    let (code, value) = if index == 0 {
                        (status, reply.clone())
                    } else {
                        (200, json!({"ok": true}))
                    };
                    let body = value.to_string();
                    write!(stream, "HTTP/1.1 {code} Fixture\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
                }
                requests
            });
            let target = Target {
                instance: Instance::derive("", "/tmp/auth-fixture", None).unwrap(),
                base: format!("http://{address}"),
                token: Some("synthetic-auth-token".to_string()),
            };
            let mut daemon = Daemon::new(&target).unwrap();
            daemon.owner = "auth-fixture-owner".to_string();
            let result =
                run_auth_with_daemon(&daemon, "/agent/login", json!({"item": "synthetic-item"}));
            let _ = finished.send(());
            assert_eq!(result.ok(), expected_exit);
            let requests = server.join().unwrap();
            assert!(requests[0].starts_with("POST /agent/login "));
            if expected_requests == 2 {
                assert!(requests[1].starts_with("POST /agent/owner "));
                assert!(requests[1]
                    .to_ascii_lowercase()
                    .contains("x-phone-owner: auth-fixture-owner"));
                assert!(requests[1].contains("\"release\":true"));
            }
        }
    }
    #[test]
    fn status_names_a_phone_that_will_lock() {
        let hint = json!({"en": "Set Auto-Lock to Never.", "zh": "把自动锁定设为永不。"});
        let status = |verdict: &str| json!({"lock_readiness": {"verdict": verdict, "hint": hint}});
        assert_eq!(
            lock_line(&status("will_lock_needs_person"), false).as_deref(),
            Some("lock screen: needs a person — Set Auto-Lock to Never.")
        );
        // The whole line is in one language.
        assert_eq!(
            lock_line(&status("will_lock_needs_person"), true).as_deref(),
            Some("锁屏：需要有人解锁 — 把自动锁定设为永不。")
        );
        assert!(lock_line(&status("will_lock_auto_unlocks"), false)
            .unwrap()
            .starts_with("lock screen: unlocks by itself"));
        assert!(lock_line(&status("will_lock_auto_unlocks"), true)
            .unwrap()
            .starts_with("锁屏：会自动解锁"));
        assert_eq!(lock_line(&status("ready"), true), None);
        assert_eq!(lock_line(&status("unknown"), false), None);
        assert_eq!(lock_line(&json!({}), false), None);
    }

    #[test]
    fn try_lists_the_visible_controls_once_in_order() {
        let screen = json!({"elements": [
            {"kind": "NavigationBar", "label": "设置"},
            {"kind": "Button", "label": "通用"},
            {"kind": "StaticText", "label": "通用"},
            {"kind": "Button", "label": "通用"},
            {"kind": "Button", "label": "com.apple.settings.general"},
            {"kind": "Button", "label": ""},
            {"kind": "Button", "label": "蓝牙", "visible": false},
            {"kind": "Cell", "label": "无障碍"},
            {"kind": "Switch", "label": "飞行模式"},
        ]});
        assert_eq!(
            visible_labels(&screen, 8),
            vec!["通用", "无障碍", "飞行模式"]
        );
        assert_eq!(visible_labels(&screen, 1), vec!["通用"]);
    }

    #[test]
    fn next_step_prefers_the_language_it_has() {
        let status = json!({"next_step": {"en": "Unlock the iPhone"}, "hint": "raw"});
        assert_eq!(next_step(&status).as_deref(), Some("Unlock the iPhone"));
        assert_eq!(hint(&json!({"hint": "raw"})).as_deref(), Some("raw"));
        assert_eq!(hint(&json!({"hint": ""})), None);
    }

    #[test]
    fn a_pair_falls_back_to_the_half_it_has() {
        let both = json!({"zh": "解锁手机", "en": "Unlock the iPhone"});
        assert_eq!(localized(&both, true).as_deref(), Some("解锁手机"));
        assert_eq!(localized(&both, false).as_deref(), Some("Unlock the iPhone"));
        assert_eq!(localized(&json!({"en": "Unlock"}), true).as_deref(), Some("Unlock"));
        assert_eq!(localized(&json!({"zh": "解锁"}), false).as_deref(), Some("解锁"));
        assert_eq!(localized(&json!({"zh": ""}), false), None);
    }

    #[test]
    fn the_phone_qr_renders_as_text() {
        let qr = terminal_qr("http://192.168.0.10:44321/pair?c=abc").unwrap();
        assert!(qr.lines().count() > 10);
    }
}
