//! Policy for a manually started, paired Runner. The ordinary public relay
//! has its own credential, URL, forwarding rules and identity lifecycle.
use super::Identity;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use ring::hmac;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

// The TLS terminator is trusted for live traffic, but a recorded HTTP
// upgrade must not be enough to replace the real phone after it leaves.
// Authenticate a fresh receiver challenge before activating any new socket.
fn mac_key(key: &str) -> hmac::Key {
    hmac::Key::new(hmac::HMAC_SHA256, key.as_bytes())
}

pub fn upgrade_token(key: &str, id: &str) -> String {
    let msg = format!("iphone-use/upgrade/1/{id}");
    URL_SAFE_NO_PAD.encode(hmac::sign(&mac_key(key), msg.as_bytes()).as_ref())
}

fn challenge_input(id: &str, nonce: &str) -> String {
    format!("iphone-use/phone/1/{id}/{nonce}")
}

pub fn proof(key: &str, id: &str, challenge: &str) -> Option<String> {
    let nonce = challenge.strip_prefix("challenge:")?;
    if nonce.len() != 64 || !nonce.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let tag = hmac::sign(&mac_key(key), challenge_input(id, nonce).as_bytes());
    Some(URL_SAFE_NO_PAD.encode(tag.as_ref()))
}

pub fn verified(key: &str, id: &str, nonce: &str, response: &str) -> bool {
    response.len() == 43
        && URL_SAFE_NO_PAD.decode(response).is_ok_and(|tag| {
            hmac::verify(&mac_key(key), challenge_input(id, nonce).as_bytes(), &tag).is_ok()
        })
}

/// No Host, cookies, forwarding headers or Authorization across this hop.
pub const HEADERS: &[&str] = &[
    "content-type",
    "accept",
    "x-phone-owner",
    "x-phone-owner-process",
    "x-phone-control",
    "x-agent-call",
    "x-agent-run",
    "x-phone-flow-run",
];

/// Shared by the Mac and the phone. New daemon routes stay local until
/// explicitly reviewed. Paired use is for foreground work, never account
/// management, persistent configuration or scheduling later actions.
pub fn allowed(method: &str, target: &str) -> bool {
    if target.contains('#') || target.bytes().any(|b| b.is_ascii_control() || b == b' ') {
        return false;
    }
    let path = target.split('?').next().unwrap_or_default();
    let Some(route) = path.strip_prefix("/agent/") else {
        return false;
    };
    match method {
        "GET" => {
            matches!(
                route,
                "status"
                    | "apps"
                    | "capabilities"
                    | "screenshot"
                    | "ocr"
                    | "elements"
                    | "home-layout"
                    | "flow/draft"
                    | "app-notes"
                    | "metrics"
                    | "trace"
                    | "logs"
                    | "crashes"
                    | "record"
            ) || route.strip_prefix("crashes/").is_some_and(|name| {
                !matches!(name, "" | "." | "..") && !name.contains(['/', '%', '\\'])
            })
        }
        "POST" => matches!(
            route,
            "input"
                | "actions"
                | "mode"
                | "prewarm"
                | "owner"
                | "hold"
                | "run"
                | "subtree"
                | "value"
                | "collect"
                | "scroll_find"
                | "logs"
                | "record"
                | "location"
        ),
        _ => false,
    }
}

pub(super) struct Pairing {
    pub(super) file: PathBuf,
    pub(super) id: String,
    pub(super) local_token: Arc<str>,
}

/// Unlike a cloud relay identity, this file belongs to local pairing. A
/// protected file can be unreadable until unlock. Never replace or repair it.
pub(crate) fn read_pairing(path: &Path) -> std::io::Result<Vec<u8>> {
    let invalid = || std::io::Error::from(std::io::ErrorKind::InvalidData);
    let parent = path.parent().ok_or_else(invalid)?;
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(invalid)?;
    if path.symlink_metadata()?.len() > 4 * 1024 * 1024 {
        return Err(invalid());
    }
    crate::runtime_dir::read_secret(parent, name)
}

impl Pairing {
    pub(super) fn identity(&self, origin: &str) -> Result<Identity, String> {
        #[derive(serde::Deserialize)]
        struct Enrollment {
            origin: String,
            #[serde(flatten)]
            identity: Identity,
        }
        let profile = read_pairing(&self.file)
            .ok()
            .and_then(|data| serde_json::from_slice::<Enrollment>(&data).ok())
            .filter(|p| {
                p.origin == origin
                    && p.identity.id == self.id
                    && p.identity.id.len() == 32
                    && p.identity.key.len() == 64
                    && p.identity
                        .id
                        .bytes()
                        .chain(p.identity.key.bytes())
                        .all(|b| b.is_ascii_hexdigit())
            });
        profile
            .map(|p| p.identity)
            .ok_or_else(|| "paired Runner identity unavailable".into())
    }
}

// Only work arriving through the paired relay extends the idle window.
// Local daemon activity and tunnel keepalives do not call begin().
#[derive(Default)]
struct Activity {
    last: Option<Instant>,
    pending: usize,
    hold: Option<Arc<Mutex<Option<Instant>>>>,
}

impl Activity {
    fn expired(&self, now: Instant) -> bool {
        let held = self.hold.as_ref().is_some_and(|hold| {
            hold.lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_some_and(|until| until > now)
        });
        !held
            && self.pending == 0
            && self
                .last
                .is_some_and(|t| now.saturating_duration_since(t) >= Duration::from_secs(300))
    }
}

static ACTIVITY: LazyLock<Mutex<Activity>> = LazyLock::new(|| Mutex::new(Activity::default()));

/// Share the actual daemon lease, including release, expiry and private holds.
pub(crate) fn use_daemon_hold(hold: Arc<Mutex<Option<Instant>>>) {
    if let Ok(mut activity) = ACTIVITY.lock() {
        activity.hold = Some(hold);
    }
}

pub fn idle() -> bool {
    let Ok(mut clock) = ACTIVITY.lock() else {
        return true;
    };
    let now = Instant::now();
    clock.last.get_or_insert(now);
    clock.expired(now)
}

pub(super) struct InFlight;

pub(super) fn begin() -> InFlight {
    if let Ok(mut clock) = ACTIVITY.lock() {
        clock.pending += 1;
    }
    InFlight
}

impl Drop for InFlight {
    fn drop(&mut self) {
        if let Ok(mut clock) = ACTIVITY.lock() {
            clock.pending = clock.pending.saturating_sub(1);
            clock.last = Some(Instant::now());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_prior_upgrade_and_challenge_cannot_approve_a_new_session() {
        let key = "test fixture";
        let id = "a".repeat(32);
        let nonce = "b".repeat(64);
        let tag = proof(key, &id, &format!("challenge:{nonce}")).unwrap();
        assert!(verified(key, &id, &nonce, &tag));
        assert!(!verified(key, &id, &"c".repeat(64), &tag));
        assert!(!verified(key, &id, &nonce, &upgrade_token(key, &id)));
        assert!(proof(key, &id, "ping").is_none());
    }

    #[test]
    fn idle_window_excludes_local_polls_and_waits_for_active_requests() {
        let start = Instant::now();
        let mut clock = Activity {
            last: Some(start),
            pending: 0,
            hold: None,
        };
        assert!(!clock.expired(start + Duration::from_secs(299)));
        assert!(clock.expired(start + Duration::from_secs(300)));
        clock.pending = 1;
        assert!(!clock.expired(start + Duration::from_secs(360)));
        clock.pending = 0;
        let lease = Arc::new(Mutex::new(Some(start + Duration::from_secs(600))));
        clock.hold = Some(lease.clone());
        assert!(!clock.expired(start + Duration::from_secs(599)));
        assert!(clock.expired(start + Duration::from_secs(600)));
        *lease.lock().unwrap() = None;
        assert!(clock.expired(start + Duration::from_secs(301)));
    }

    #[test]
    fn paired_runner_checks_the_target_and_injects_just_its_local_credential() {
        use super::super::{Message, WINDOW, serve};
        use axum::{Router, http::HeaderMap, routing::get};
        use tokio::sync::{Semaphore, mpsc};

        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
                    .await
                    .unwrap();
                let port = listener.local_addr().unwrap().port();
                let routes = Router::new().route(
                    "/agent/status",
                    get(|h: HeaderMap| async move {
                        assert_eq!(h.get_all("authorization").iter().count(), 1);
                        assert_eq!(h["authorization"], "Bearer local-fixture");
                        assert_eq!(h["x-phone-owner-process"], "fixture-process");
                        assert!(!h.contains_key("cookie"));
                        "ok"
                    }),
                );
                let daemon =
                    tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
                let client = reqwest::Client::builder().no_proxy().build().unwrap();
                for (target, expected) in [
                    ("/login", 400),
                    ("/agent/account", 400),
                    ("/agent/schedules", 400),
                    ("/agent/status", 200),
                ] {
                    let frame = serde_json::json!({
                        "m":"GET","p":target,"h":[
                            ["authorization","Bearer remote-fixture"],
                            ["cookie","fixture"],
                            ["x-phone-owner-process","fixture-process"]
                        ]
                    });
                    let (tx, mut rx) = mpsc::channel(4);
                    serve(
                        client.clone(),
                        port,
                        1,
                        frame,
                        tx,
                        Arc::new(Semaphore::new(WINDOW)),
                        Some("local-fixture".into()),
                    )
                    .await;
                    let Some(Message::Text(head)) = rx.recv().await else {
                        panic!("missing response")
                    };
                    let meta: serde_json::Value = serde_json::from_str(&head).unwrap();
                    assert_eq!(meta["s"], expected);
                    assert!(!head.contains("local-fixture"));
                }
                daemon.abort();
            });
    }

    #[test]
    fn truncated_loopback_body_never_signals_success() {
        use super::super::{Message, WINDOW, serve};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::sync::{Semaphore, mpsc};
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
            let listener = tokio::net::TcpListener::bind(("127.0.0.1",0)).await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let sender=tokio::spawn(async move {
                let (mut socket,_) = listener.accept().await.unwrap();
                let mut request=Vec::new();
                while !request.ends_with(b"\r\n\r\n") && request.len()<8192 {
                    request.push(socket.read_u8().await.unwrap());
                }
                socket.write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n3\r\nabc\r\n").await.unwrap();
                // Deliberately omit the terminating chunk.
                socket.shutdown().await.unwrap();
            });
            let client=reqwest::Client::builder().no_proxy().build().unwrap();
            let (tx,mut rx)=mpsc::channel(8);
            let frame=serde_json::json!({"m":"GET","p":"/agent/status"});
            serve(client,port,7,frame,tx,Arc::new(Semaphore::new(WINDOW)),Some("fixture".into())).await;
            sender.await.unwrap();
            let mut frames=Vec::new();
            while let Some(msg)=rx.recv().await {
                if let Message::Text(text)=msg {
                    let value:serde_json::Value=serde_json::from_str(&text).unwrap();
                    assert_eq!(value["id"],7);
                    frames.push(value["t"].as_str().unwrap().to_owned());
                }
            }
            assert_eq!(frames,["res","fail"]);
        });
    }

    #[test]
    fn protected_pairing_survives_redial_and_unlock() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("pair.json");
        let origin = "https://receiver.example";
        let id = "a".repeat(32);
        let profile = serde_json::to_vec(&serde_json::json!({
            "origin":origin,"id":id,"key":"b".repeat(64)
        }))
        .unwrap();
        let pairing = Pairing {
            file: file.clone(),
            id: id.clone(),
            local_token: "test".into(),
        };
        assert!(pairing.identity(origin).is_err());
        assert!(!file.exists());
        crate::runtime_dir::write_secret(dir.path(), "pair.json", &profile).unwrap();
        assert!(pairing.identity("https://other.example").is_err());
        // A permission refusal models a locked container, even when run as root.
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000)).unwrap();
        assert!(pairing.identity(origin).is_err());
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), profile);
        assert_eq!(pairing.identity(origin).unwrap().id, id);
        assert!(!dir.path().join("relay-identity.json").exists());
        std::fs::write(&file, b"{}").unwrap();
        assert!(pairing.identity(origin).is_err());
        assert_eq!(std::fs::read(&file).unwrap(), b"{}");
    }

    #[test]
    fn paired_mode_rejects_persistence_and_unknown_routes() {
        for (method, path) in [
            ("GET", "account"),
            ("POST", "account/logout"),
            ("POST", "phone-daemon/pair"),
            ("POST", "login"),
            ("POST", "login/code"),
            ("POST", "login-link"),
            ("POST", "schedules"),
            ("GET", "schedules"),
            ("DELETE", "schedules/item"),
            ("POST", "schedules/item/run"),
            ("PATCH", "schedules/item"),
            ("PUT", "app-notes"),
            ("POST", "home-layout"),
            ("POST", "flow/save"),
            ("POST", "task"),
            ("GET", "future"),
            ("POST", "status"),
            ("GET", "crashes/.."),
            ("GET", "crashes/%2e%2e"),
            ("GET", "crashes/nested/path"),
        ] {
            for suffix in ["", "?q=status"] {
                assert!(
                    !allowed(method, &format!("/agent/{path}{suffix}")),
                    "{method} {path}"
                );
            }
        }
        for (method, path) in [
            ("POST", "actions"),
            ("POST", "owner"),
            ("POST", "hold"),
            ("POST", "subtree"),
            ("GET", "app-notes"),
            ("GET", "home-layout"),
            ("GET", "flow/draft"),
            ("GET", "apps"),
            ("GET", "elements"),
            ("GET", "screenshot"),
        ] {
            assert!(
                allowed(method, &format!("/agent/{path}")),
                "{method} {path}"
            );
        }
    }

    #[test]
    fn only_agent_paths_and_safe_headers_cross_the_link() {
        assert!(allowed("GET", "/agent/status?q=one%20two"));
        for path in [
            "/login",
            "/agent",
            "/agent/../login",
            "/agent/%2e%2e/login",
            "/agent/\\../login",
            "/agent/\t../login",
            "http://example.org/agent/status",
        ] {
            assert!(!allowed("GET", path));
        }
        assert!(!allowed("CONNECT", "/agent/status"));
        assert!(allowed("POST", "/agent/input?return=delta"));
        assert!(allowed("GET", "/agent/crashes/test.ips"));
        assert!(!allowed("PATCH", "/agent/schedules/example"));
        for target in [
            "/agent/status",
            "/agent/schedules/",
            "/agent/schedules/runs",
            "/agent/schedules/example/run",
            "/agent/schedules/%2e%2e",
        ] {
            assert!(!allowed("PATCH", target));
        }
        assert!(!HEADERS.contains(&"authorization"));
        assert!(HEADERS.contains(&"x-phone-owner-process"));
    }
}
