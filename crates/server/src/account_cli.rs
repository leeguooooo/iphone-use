//! `iphone-use login --account`, `iphone-use logout`, `iphone-use account`: sign
//! this computer in to an iphone-use account so the Phone Use Remote app
//! signed in to the same account lists it and connects without a QR code
//! (docs/design/accounts.md, "App ↔ Mac without pairing").
//!
//! The CLI signs in and writes `account.json`; it never refreshes the token
//! afterwards. The running daemon is the only process that does (the IdP ends
//! the whole session when a rotated refresh token is used twice), so sign-out
//! goes through the daemon when it is running.

use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use server::account::{self, AccountFile, RelayEnv};

use crate::onboarding::{terminal_qr, Target};

const DEFAULT_SCOPES: &str = "openid profile email offline_access";

fn runtime() -> Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?)
}

/// One call to this instance's daemon: `None` when nothing listens there.
fn daemon_call(
    target: &Target,
    method: reqwest::Method,
    path: &str,
) -> Result<Option<(u16, Value)>> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .connect_timeout(Duration::from_secs(3))
        .timeout(Duration::from_secs(90))
        .build()?;
    let (base, token) = daemon_address(
        |key| std::env::var(key).ok(),
        target.daemon_base(),
        target.daemon_token(),
    );
    let mut request = client.request(method.clone(), format!("{base}{path}"));
    if let Some(token) = &token {
        request = request.bearer_auth(token);
    }
    if method != reqwest::Method::GET {
        request = request.header("X-Phone-Control", "1");
    }
    runtime()?.block_on(async {
        match request.send().await {
            Err(e) if e.is_connect() => Ok(None),
            Err(e) => Err(anyhow!(
                "the iphone-use daemon at {base} did not answer: {e}"
            )),
            Ok(response) => {
                let status = response.status().as_u16();
                let value = response.json().await.unwrap_or(Value::Null);
                Ok(Some((status, value)))
            }
        }
    })
}

/// Where this instance's daemon listens and the token it takes. The
/// environment the daemon would be started with wins over its LaunchAgent:
/// `IPHONE_USE_URL`, else `IPHONE_USE_PORT` (+ `IPHONE_USE_HOST`), else the
/// LaunchAgent's port; `IPHONE_USE_TOKEN`, else `IPHONE_USE_AGENT_TOKEN`, else
/// `IPHONE_USE_PASSWORD`, else the LaunchAgent's. Without this a daemon run
/// by hand on another port was missed and the installed one asked instead.
fn daemon_address(
    env: impl Fn(&str) -> Option<String>,
    agent_base: &str,
    agent_token: Option<&str>,
) -> (String, Option<String>) {
    let env = |key: &str| {
        env(key)
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    };
    let base = if env("IPHONE_USE_URL").is_some() {
        agent_base.to_string()
    } else if let Some(port) = env("IPHONE_USE_PORT").and_then(|p| p.parse::<u16>().ok()) {
        let host = match env("IPHONE_USE_HOST").as_deref() {
            None | Some("0.0.0.0") | Some("::") | Some("[::]") | Some("localhost") => {
                "127.0.0.1".to_string()
            }
            Some(host) if host.contains(':') && !host.starts_with('[') => format!("[{host}]"),
            Some(host) => host.to_string(),
        };
        format!("http://{host}:{port}")
    } else {
        agent_base.to_string()
    };
    let token = env("IPHONE_USE_TOKEN")
        .or_else(|| env("IPHONE_USE_AGENT_TOKEN"))
        .or_else(|| env("IPHONE_USE_PASSWORD"))
        .or_else(|| agent_token.map(str::to_string));
    (base, token)
}

/// What a daemon probe found, in words.
fn daemon_state(answer: &Result<Option<(u16, Value)>>) -> &'static str {
    match answer {
        Ok(None) => "not running; it picks the sign-in up when it starts",
        Ok(Some((200, _))) => "running",
        Ok(Some((401, _))) => "running, but it refused this computer's daemon token (IPHONE_USE_TOKEN / the LaunchAgent's)",
        Ok(Some((404, _))) => "running an older iphone-use without accounts; run iphone-use upgrade",
        Ok(Some(_)) => "running, but it gave an unexpected answer",
        Err(_) => "not answering",
    }
}

/// The daemon's state directory, refused the same way `serve` refuses it (a
/// symlink anywhere on the way, someone else's directory), so the CLI never
/// writes an account the daemon would not read.
fn checked_state_dir(target: &Target) -> Result<std::path::PathBuf> {
    check_state_dir(
        &target.instance.name,
        &target.instance.home,
        target.daemon_state_dir(),
        &target.instance.state_dir,
    )
}

fn check_state_dir(
    name: &str,
    home: &std::path::Path,
    dir: std::path::PathBuf,
    derived: &std::path::Path,
) -> Result<std::path::PathBuf> {
    let over = (dir != derived).then_some(dir);
    let instance = server::instance::Instance::derive(name, home, over).map_err(|e| anyhow!(e))?;
    instance.verify_on_disk().map_err(|e| anyhow!(e))?;
    Ok(instance.state_dir)
}

fn can_open_browser() -> bool {
    std::env::var_os("SSH_CONNECTION").is_none()
        && std::env::var_os("SSH_TTY").is_none()
        && std::path::Path::new("/usr/bin/open").exists()
}

fn who(file: &AccountFile) -> String {
    match (&file.name, &file.email) {
        (Some(name), Some(email)) => format!("{name} <{email}>"),
        (Some(name), None) => name.clone(),
        (None, Some(email)) => email.clone(),
        (None, None) => file.sub.clone(),
    }
}

/// `iphone-use login --account [--relay <url>]`: the device code grant.
pub fn login(target: &Target, relay: Option<String>, open: bool) -> Result<i32> {
    let relay = relay
        .or_else(|| match account::relay_env() {
            RelayEnv::Url(url) => Some(url),
            _ => None,
        })
        .unwrap_or_else(|| account::DEFAULT_RELAY.to_string());
    let relay = relay.trim().trim_end_matches('/').to_string();
    if !account::url_ok(&relay) {
        bail!("the relay address must start with https:// (got {relay})");
    }
    // Made first, so the check below sees where it really is (a missing
    // directory under a symlink would pass and then be refused by `serve`).
    let _ = std::fs::create_dir_all(target.daemon_state_dir());
    let state_dir = checked_state_dir(target)?;
    let previous = account::read(&state_dir);
    if let Some(previous) = &previous {
        println!(
            "This computer is signed in as {}; signing in again replaces that.",
            who(previous)
        );
    }
    let file = runtime()?.block_on(async {
        let client = account::http_client();
        let config = account::discover(&client, &relay).await.map_err(anyhow::Error::msg)?;
        let endpoint = config
            .device_authorization_endpoint
            .clone()
            .context("the account server offers no sign-in for computers (no device_authorization_endpoint)")?;
        let scopes = config.scopes.clone().filter(|s| !s.trim().is_empty()).unwrap_or_else(|| DEFAULT_SCOPES.into());
        let code = account::device_code_start(&client, &endpoint, &config.cli_client_id, &scopes)
            .await
            .map_err(anyhow::Error::msg)?;
        let link = code.verification_uri_complete.clone().unwrap_or_else(|| code.verification_uri.clone());
        println!("\nTo sign this computer in, open\n  {link}\nand check that it shows the code  {}", code.user_code);
        if let Some(qr) = terminal_qr(&link) {
            println!("\nOr scan this with your phone:\n\n{qr}");
        }
        if open && can_open_browser() {
            let _ = std::process::Command::new("/usr/bin/open").arg(&link).status();
        }
        println!("Waiting for the sign-in (Ctrl-C to give up)…");
        let tokens = account::poll_device_token(&client, &config.token_endpoint, &config.cli_client_id, &code, tokio::time::sleep)
            .await
            .map_err(|e| anyhow!("{e}"))?;
        let refresh_token = tokens.refresh_token.clone().filter(|t| !t.is_empty()).context(
            "the account server gave no refresh token; its client for computers needs the refresh_token grant and the offline_access scope",
        )?;
        let claims = account::identity_claims(&tokens).context("could not tell who signed in: the token names no subject")?;
        let text = |key: &str| claims[key].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
        let device_id = previous
            .as_ref()
            .map(|p| p.device_id.clone())
            .filter(|id| account::device_id_ok(id))
            .unwrap_or_else(account::new_device_id);
        Ok::<_, anyhow::Error>(AccountFile {
            relay: relay.clone(),
            issuer: config.issuer.clone(),
            client_id: config.cli_client_id.clone(),
            app_client_id: config.app_client_id.clone(),
            sub: text("sub").unwrap_or_default(),
            tid: text("tid"),
            name: text("name").or_else(|| text("preferred_username")),
            email: text("email"),
            refresh_token,
            device_id,
            token_endpoint: Some(config.token_endpoint.clone()),
            revocation_endpoint: config.revocation_endpoint.clone(),
        })
    })?;
    account::write(&state_dir, &file)
        .with_context(|| format!("write {}", account::path(&state_dir).display()))?;
    println!(
        "\n✓ Signed in as {}. This computer's device id: {}",
        who(&file),
        file.device_id
    );
    match daemon_call(target, reqwest::Method::GET, "/agent/account") {
        Ok(Some((200, _))) => {
            println!("The daemon lists this computer for your other devices within a few seconds.")
        }
        other => println!("The daemon is {}.", daemon_state(&other)),
    }
    if !target.has_password() {
        println!(
            "Note: the daemon has no password, so the relay stays off and the app reaches this computer only on the same network."
        );
    }
    if account::relay_env() == RelayEnv::Off {
        println!("Note: IPHONE_USE_RELAY_URL=off here; the daemon's own setting decides whether its relay runs.");
    }
    Ok(0)
}

/// `iphone-use logout`: through the daemon when it runs, else here.
pub fn logout(target: &Target) -> Result<i32> {
    let state_dir = checked_state_dir(target)?;
    let Some(file) = account::read(&state_dir) else {
        let _ = account::remove(&state_dir);
        println!("Not signed in.");
        return Ok(0);
    };
    let answer = match daemon_call(target, reqwest::Method::POST, "/agent/account/logout")? {
        // The daemon sees no account (another state dir, or it could not
        // read the file): sign out here, so the record and token still go.
        Some((200, answer)) if answer["signed_in"] == Value::Bool(false) => {
            logout_here(&file, &state_dir)?
        }
        Some((200, answer)) => answer,
        Some((401, _)) => bail!("the daemon refused the token in its LaunchAgent (HTTP 401)"),
        Some((404, _)) | None => logout_here(&file, &state_dir)?,
        Some((code, answer)) => bail!("the daemon could not sign out (HTTP {code}): {answer}"),
    };
    // A daemon that was signed out already leaves the file to us.
    if account::read(&state_dir).is_some() {
        account::remove(&state_dir)
            .with_context(|| format!("remove {}", account::path(&state_dir).display()))?;
    }
    println!("Signed out ({}).", who(&file));
    if answer["device_removed"] != Value::Bool(true) {
        println!("This computer could not be removed from your device list right now; remove it from the app.");
    }
    if answer["revoked"] != Value::Bool(true) {
        println!("The sign-in could not be revoked at the account server; it ends on its own.");
    }
    Ok(0)
}

/// Sign out without the daemon (it is not running, so nothing else refreshes).
/// The rotated refresh token is never saved: it is revoked at once.
fn logout_here(file: &AccountFile, state_dir: &std::path::Path) -> Result<Value> {
    let answer = runtime()?.block_on(async {
        let client = account::http_client();
        let discovered = account::discover(&client, &file.relay).await.ok();
        let token_endpoint = file
            .token_endpoint
            .clone()
            .or_else(|| discovered.as_ref().map(|c| c.token_endpoint.clone()));
        let (access, newest) = match token_endpoint {
            Some(endpoint) => {
                match account::refresh(&client, &endpoint, &file.client_id, &file.refresh_token)
                    .await
                {
                    Ok(tokens) => {
                        let newest = tokens.refresh_token.clone().filter(|t| !t.is_empty());
                        (
                            Some(tokens.access_token),
                            newest.unwrap_or_else(|| file.refresh_token.clone()),
                        )
                    }
                    Err(_) => (None, file.refresh_token.clone()),
                }
            }
            None => (None, file.refresh_token.clone()),
        };
        let removed = match &access {
            Some(token) => account::delete_device(&client, &file.relay, &file.device_id, token)
                .await
                .is_ok(),
            None => false,
        };
        let revocation = file
            .revocation_endpoint
            .clone()
            .or_else(|| {
                discovered
                    .as_ref()
                    .and_then(|c| c.revocation_endpoint.clone())
            })
            .filter(|e| account::url_ok(e));
        let revoked = match revocation {
            Some(endpoint) => account::revoke(&client, &endpoint, &file.client_id, &newest).await,
            None => false,
        };
        json!({ "device_removed": removed, "revoked": revoked })
    });
    account::remove(state_dir)
        .with_context(|| format!("remove {}", account::path(state_dir).display()))?;
    Ok(answer)
}

/// `iphone-use account`: who this computer is signed in as. Exit 0 when signed in.
pub fn status(target: &Target, as_json: bool) -> Result<i32> {
    let file = account::read(&checked_state_dir(target)?);
    let probe = daemon_call(target, reqwest::Method::GET, "/agent/account");
    let daemon = match &probe {
        Ok(Some((200, value))) => Some(value.clone()),
        _ => None,
    };
    if as_json {
        let local = file.as_ref().map(|f| {
            json!({
                "sub": f.sub, "name": f.name, "email": f.email, "issuer": f.issuer,
                "relay": f.relay, "device_id": f.device_id,
            })
        });
        println!(
            "{}",
            serde_json::to_string_pretty(
                &json!({ "signed_in": file.is_some(), "account": local, "daemon": daemon })
            )?
        );
        return Ok(if file.is_some() { 0 } else { 1 });
    }
    let Some(file) = file else {
        println!("Not signed in. Sign in with: iphone-use login --account");
        return Ok(1);
    };
    println!("Signed in as {}", who(&file));
    println!("  account server: {}", file.issuer);
    println!("  relay:          {}", file.relay);
    println!("  device id:      {}", file.device_id);
    match &daemon {
        Some(d) if d["state"] == "signed_out" => println!(
            "  daemon:         signed out ({}); run iphone-use login --account",
            d["reason"].as_str().unwrap_or("the sign-in expired")
        ),
        Some(d) => match d["directory_updated_secs_ago"].as_u64() {
            Some(secs) => println!("  daemon:         listed in your devices ({secs} s ago)"),
            None => println!(
                "  daemon:         not listed yet{}",
                d["last_error"]
                    .as_str()
                    .map(|e| format!(" ({e})"))
                    .unwrap_or_default()
            ),
        },
        None => println!("  daemon:         {}", daemon_state(&probe)),
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let pairs: Vec<(String, String)> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |key| pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone())
    }

    #[test]
    fn the_daemon_is_found_where_its_environment_says() {
        let agent = "http://127.0.0.1:44321";
        // Nothing set: the LaunchAgent's address and token.
        assert_eq!(
            daemon_address(env(&[]), agent, Some("plist")),
            (agent.to_string(), Some("plist".into()))
        );
        // A daemon run by hand on another port, with its password.
        assert_eq!(
            daemon_address(
                env(&[
                    ("IPHONE_USE_PORT", "45999"),
                    ("IPHONE_USE_HOST", "127.0.0.1"),
                    ("IPHONE_USE_PASSWORD", "pw")
                ]),
                agent,
                Some("plist"),
            ),
            ("http://127.0.0.1:45999".to_string(), Some("pw".into()))
        );
        // Listening everywhere is reached on loopback; IPv6 gets brackets.
        assert_eq!(
            daemon_address(
                env(&[("IPHONE_USE_PORT", "1"), ("IPHONE_USE_HOST", "0.0.0.0")]),
                agent,
                None
            )
            .0,
            "http://127.0.0.1:1"
        );
        assert_eq!(
            daemon_address(
                env(&[("IPHONE_USE_PORT", "1"), ("IPHONE_USE_HOST", "::1")]),
                agent,
                None
            )
            .0,
            "http://[::1]:1"
        );
        // IPHONE_USE_URL (already in the target's base) wins over the port.
        assert_eq!(
            daemon_address(
                env(&[("IPHONE_USE_URL", "http://x:2"), ("IPHONE_USE_PORT", "1")]),
                "http://x:2",
                None
            )
            .0,
            "http://x:2"
        );
        // An agent token wins over the password.
        assert_eq!(
            daemon_address(
                env(&[
                    ("IPHONE_USE_AGENT_TOKEN", "tok"),
                    ("IPHONE_USE_PASSWORD", "pw")
                ]),
                agent,
                None
            )
            .1,
            Some("tok".into())
        );
    }

    #[test]
    fn nothing_listening_is_not_running_and_only_a_404_is_older() {
        assert!(daemon_state(&Ok(None)).starts_with("not running"));
        assert!(daemon_state(&Ok(Some((404, Value::Null)))).contains("older"));
        assert!(!daemon_state(&Ok(Some((401, Value::Null)))).contains("older"));
    }

    #[test]
    fn a_state_dir_reached_through_a_symlink_is_refused_like_serve_refuses_it() {
        let base = std::env::temp_dir().join(format!("ipu-acct-cli-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let real = base.join("real/state");
        std::fs::create_dir_all(&real).unwrap();
        let link = base.join("link");
        std::os::unix::fs::symlink(base.join("real"), &link).unwrap();
        let home = base.join("home");
        let derived = home.join(".iphone-use");
        let real = real.canonicalize().unwrap();
        assert_eq!(
            check_state_dir("", &home, real.clone(), &derived).unwrap(),
            real
        );
        let error = check_state_dir("", &home, link.join("state"), &derived)
            .unwrap_err()
            .to_string();
        assert!(error.contains("symlink"), "{error}");
        let _ = std::fs::remove_dir_all(&base);
    }
}
