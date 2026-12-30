//! Integration tests for the HTTP auth-cookie gate (axum, no OS calls).
//!
//! Drives the real router via `tower::ServiceExt::oneshot` against an `AppState`
//! built with a no-op video pipeline and a no-op injector, so the auth/cookie
//! contract is exercised end-to-end without ScreenCaptureKit / VideoToolbox /
//! CGEvent.
//!
//! NOTE: these use a hand-built current-thread tokio runtime via [`block`]
//! rather than `#[tokio::test]`. The local crate that holds the core types is
//! literally named `core`, which sits in this integration-test crate's extern
//! prelude; `#[tokio::test]` expands to `core::prelude::…` and would resolve to
//! that dependency instead of the std `core` crate. Going through
//! `server::core_crate` and a manual runtime sidesteps the shadowing.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use http_body_util::BodyExt;
use tower::ServiceExt;

use server::http::{self, AppState};

/// Run a future to completion on a fresh current-thread runtime.
fn block<F: std::future::Future>(f: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(f)
}

use server as srv;
include!("fixtures/app_state.rs");

fn build_state(password: Option<&str>) -> Arc<AppState> {
    fixture_app_state(password)
}

fn build_state_with_runner(base_url: &str) -> Arc<AppState> {
    let state = build_state(None);
    let mut state = match Arc::try_unwrap(state) {
        Ok(state) => state,
        Err(_) => panic!("test state unexpectedly shared"),
    };
    state.runner = Some(Arc::new(tokio::sync::Mutex::new(
        server::runner::RunnerClient::new(base_url).unwrap(),
    )));
    Arc::new(state)
}

fn assert_no_runner_connection(listener: &TcpListener) {
    match listener.accept() {
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
        Ok(_) => panic!("Mirror backend unexpectedly connected to runner"),
        Err(error) => panic!("could not inspect mock runner listener: {error}"),
    }
}

enum RequestBudget { Exact(usize), AtMost(usize) }

fn mock_runner(
    requests: usize,
    responder: impl Fn(&str, usize) -> Option<(std::time::Duration, String)> + Send + 'static,
) -> (String, std::thread::JoinHandle<()>) {
    mock_runner_with_budget(RequestBudget::Exact(requests), responder)
}

fn mock_runner_at_most(
    requests: usize,
    responder: impl Fn(&str, usize) -> Option<(std::time::Duration, String)> + Send + 'static,
) -> (String, std::thread::JoinHandle<()>) {
    mock_runner_with_budget(RequestBudget::AtMost(requests), responder)
}

include!("fixtures/http_request.rs");

#[test]
fn mock_request_reader_waits_for_fragmented_headers_and_utf8_body() {
    struct Fragments {
        bytes: std::io::Cursor<Vec<u8>>,
        calls: usize,
    }
    impl Read for Fragments {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            self.calls += 1;
            if self.calls == 3 {
                return Err(std::io::ErrorKind::TimedOut.into());
            }
            self.bytes.read(&mut buffer[..1])
        }
    }
    let body = r#"{"value":"こんにちは"}"#;
    let request = format!(
        "POST /session/S/element/FIELD/value HTTP/1.1\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    let mut reader = Fragments {
        bytes: std::io::Cursor::new(request.as_bytes().to_vec()),
        calls: 0,
    };
    assert_eq!(read_mock_request(&mut reader).unwrap(), Some(request));
    assert_eq!(
        read_mock_request(&mut std::io::Cursor::new(Vec::<u8>::new())).unwrap(),
        None
    );
    assert!(read_mock_request(&mut std::io::Cursor::new(b"GET / HTTP/1.1\r\n".to_vec())).is_err());
}

#[test]
fn a_stopped_mock_aborts_an_open_partial_request() {
    struct Partial { stopped: std::sync::Arc<std::sync::atomic::AtomicBool>, sent_header: bool }
    impl Read for Partial {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            if !self.sent_header {
                let partial=b"POST / HTTP/1.1\r\nContent-Length: 9\r\n\r\n{";
                buffer[..partial.len()].copy_from_slice(partial);
                self.sent_header=true;
                return Ok(partial.len());
            }
            self.stopped.store(true, Ordering::Release);
            Err(std::io::ErrorKind::TimedOut.into())
        }
    }
    let stopped=Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut reader=Partial{stopped:stopped.clone(),sent_header:false};
    let result=read_mock_request_until(&mut reader,||stopped.load(Ordering::Acquire));
    assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::Interrupted);
}

fn mock_runner_with_budget(
    budget: RequestBudget,
    responder: impl Fn(&str, usize) -> Option<(std::time::Duration, String)> + Send + 'static,
) -> (String, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let task = std::thread::spawn(move || {
        let (requests, exact) = match budget { RequestBudget::Exact(n) => (n, true), RequestBudget::AtMost(n) => (n, false) };
        let mut index = 0;
        let mut last_request = std::time::Instant::now();
        while index < requests {
            let (mut stream, _) = match listener.accept() {
                Ok(connection) => connection,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    if last_request.elapsed() >= std::time::Duration::from_secs(60) {
                        assert!(!exact, "mock runner expected {requests} requests, received {index}; a refused operation must not hang server.join()");
                        return;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(1));
                    continue;
                }
                Err(error) => panic!("mock runner accept failed: {error}"),
            };
            last_request = std::time::Instant::now();
            stream.set_nonblocking(false).unwrap();
            stream.set_read_timeout(Some(std::time::Duration::from_secs(60))).unwrap();
            let request = match read_mock_request(&mut stream) {
                Ok(Some(request)) => request,
                Ok(None) => continue,
                Err(error) => panic!("mock runner request failed: {error}"),
            };
            // Session setup writes runner's idle-wait settings; answer them here,
            // outside the scripted count and index.
            if request.starts_with("POST ") && request.contains("/appium/settings") {
                let body = r#"{"value":null}"#;
                let _ = stream.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                );
                continue;
            }
            let this = index;
            index += 1;
            let Some((delay, body)) = responder(&request, this) else {
                continue; // close without a response: ambiguous transport loss
            };
            std::thread::sleep(delay);
            // Ordinary fixtures describe an exhaustive source/query result;
            // explicit raw HTTP responses can model unknown or partial coverage.
            let response = if body.starts_with("HTTP/1.1 ") { body } else {
                let coverage = if request.contains("/source") || (request.starts_with("POST ") && request.contains("/elements ")) {
                    "X-IPU-Truncated: 0\r\nX-IPU-Tree-Complete: 1\r\n"
                } else { "" };
                format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n{coverage}Content-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
            };
            let _ = stream.write_all(response.as_bytes());
        }
    });
    (format!("http://{address}"), task)
}

/// Like [`build_state`] but also sets a dedicated agent bearer token.
///
/// When `agent_token` is `Some`, the agent paths only accept that token as a
/// bearer credential; the human login password is rejected as a bearer.
fn build_state_with_agent_token(
    password: Option<&str>,
    agent_token: Option<&str>,
) -> Arc<AppState> {
    let state = fixture_app_state(password);
    let mut state = Arc::try_unwrap(state).ok().expect("fresh fixture state");
    state.agent_token = agent_token.map(|s| s.to_string());
    Arc::new(state)
}

#[test]
fn phone_requires_auth_redirects_to_login() {
    block(async {
        let state = build_state(Some("hunter2"));
        let app = http::router(state);
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/phone")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        // Unauthed → redirect to /login.
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert_eq!(resp.headers().get(header::LOCATION).unwrap(), "/login");
        // Security headers present.
        assert_eq!(
            resp.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-store"
        );
        assert_eq!(resp.headers().get("x-frame-options").unwrap(), "DENY");
        assert_eq!(
            resp.headers().get("referrer-policy").unwrap(),
            "no-referrer"
        );
    });
}

#[test]
fn setup_guide_uses_the_same_session_gate_as_phone() {
    block(async {
        let state = build_state(Some("hunter2"));
        let app = http::router(state);

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/setup")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            resp.headers().get(header::LOCATION).unwrap(),
            "/login?next=%2Fsetup"
        );

        let login = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/login")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from("password=hunter2&next=%2Fsetup"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(login.status(), StatusCode::SEE_OTHER);
        assert_eq!(login.headers().get(header::LOCATION).unwrap(), "/setup");
        let cookie_pair = login
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_string();

        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/setup")
                    .header(header::COOKIE, cookie_pair)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-store"
        );
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let html = String::from_utf8_lossy(&body);
        assert!(html.contains("连接真实 iPhone"));
        assert!(html.contains("/agent/status"));
        assert!(!html.contains("/agent/mode"));
    });
}

#[test]
fn login_form_names_the_password_and_error_relationship() {
    block(async {
        let state = build_state(Some("hunter2"));
        let app = http::router(state);
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/login")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let html = String::from_utf8_lossy(&body);
        assert!(html.contains(r#"<label for="password">控制密码</label>"#));
        assert!(html.contains(r#"id="passwordHint""#));
        assert!(html.contains(r#"aria-describedby="passwordHint loginError""#));
        assert!(html.contains(r#"aria-invalid="false""#));
        assert!(html.contains(r#"role="alert""#));
        assert!(html.contains(r#"<form method="POST" action="/login" novalidate>"#));
        assert!(html.contains(".err:empty{display:none}"));
        assert!(html.contains("忘记后，请回到 Mac 重新运行安装程序查看或重设"));
        assert!(html.contains("button:focus-visible"));
        assert!(!html.contains(r#"name="next""#));
        assert!(!html.contains("__ERR__"));
        assert!(!html.contains("__INVALID__"));
        assert!(!html.contains("__NEXT_INPUT__"));
    });
}

#[test]
fn login_preserves_only_the_allowlisted_setup_destination() {
    block(async {
        let state = build_state(Some("hunter2"));
        let app = http::router(state);

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/login?next=%2Fsetup")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let html = String::from_utf8_lossy(&body);
        assert!(html.contains(r#"<input type="hidden" name="next" value="/setup">"#));

        for (password, expected_status, expected_error) in [
            ("", StatusCode::BAD_REQUEST, "请输入控制密码"),
            (
                "wrong",
                StatusCode::UNAUTHORIZED,
                "密码错误，请检查安装时保存的控制密码",
            ),
        ] {
            let body = format!("password={password}&next=%2Fsetup");
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/login")
                        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), expected_status);
            let body = resp.into_body().collect().await.unwrap().to_bytes();
            let html = String::from_utf8_lossy(&body);
            assert!(html.contains(expected_error));
            assert!(html.contains(r#"<input type="hidden" name="next" value="/setup">"#));
        }

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/login?next=https%3A%2F%2Fevil.example")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let html = String::from_utf8_lossy(&body);
        assert!(!html.contains(r#"name="next""#));

        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/login")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(
                        "password=hunter2&next=https%3A%2F%2Fevil.example",
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert_eq!(resp.headers().get(header::LOCATION).unwrap(), "/phone");
    });
}

#[test]
fn login_sets_session_cookie_and_phone_then_serves_client() {
    block(async {
        let state = build_state(Some("hunter2"));
        let app = http::router(state);

        // POST /login with the right password → 303 + Set-Cookie.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/login")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from("password=hunter2"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        let set_cookie = resp
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert!(set_cookie.starts_with("phone_session="), "{set_cookie}");
        assert!(set_cookie.contains("HttpOnly"), "{set_cookie}");
        assert!(set_cookie.contains("SameSite=Lax"), "{set_cookie}");

        // Extract just the cookie pair for the follow-up request.
        let cookie_pair = set_cookie.split(';').next().unwrap().to_string();

        // GET /phone WITH the cookie → 200 + the embedded client.
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/phone")
                    .header(header::COOKIE, cookie_pair)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let html = String::from_utf8_lossy(&body);
        assert!(html.contains("iphone-use"));
        assert!(html.contains("/agent/mjpeg"));
    });
}

#[test]
fn login_empty_password_returns_inline_error_without_consuming_attempts() {
    block(async {
        let state = build_state(Some("hunter2"));
        let app = http::router(state);

        for _ in 0..6 {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/login")
                        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                        .body(Body::from("password="))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
            assert!(resp.headers().get(header::SET_COOKIE).is_none());
            let body = resp.into_body().collect().await.unwrap().to_bytes();
            let html = String::from_utf8_lossy(&body);
            assert!(html.contains("请输入控制密码"));
            assert!(html.contains(r#"aria-invalid="true""#));
        }

        // Empty submissions are form-validation mistakes, not credential
        // attempts, so the first actual wrong password must still be a 401.
        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/login")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from("password=wrong"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    });
}

#[test]
fn login_wrong_password_is_unauthorized() {
    block(async {
        let state = build_state(Some("hunter2"));
        let app = http::router(state);
        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/login")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from("password=wrong"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        // No session cookie set on failure.
        assert!(resp.headers().get(header::SET_COOKIE).is_none());
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let html = String::from_utf8_lossy(&body);
        assert!(html.contains("密码错误，请检查安装时保存的控制密码"));
        assert!(html.contains(r#"aria-invalid="true""#));
        assert!(html.contains(r#"role="alert""#));
    });
}

#[test]
fn open_mode_serves_phone_without_cookie() {
    block(async {
        // No password configured → open LAN mode; /phone serves directly.
        let state = build_state(None);
        let app = http::router(state);
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/phone")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    });
}

#[test]
fn open_mode_serves_setup_guide_without_cookie() {
    block(async {
        let app = http::router(build_state(None));
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/setup")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        assert!(String::from_utf8_lossy(&body).contains("连接真实 iPhone"));
    });
}

#[test]
fn logout_clears_cookie() {
    block(async {
        let state = build_state(Some("hunter2"));
        let app = http::router(state);
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/logout")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        let set_cookie = resp
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap();
        assert!(set_cookie.contains("Max-Age=0"), "{set_cookie}");
    });
}

#[test]
fn a_relayed_login_scopes_the_cookie_to_the_phone_prefix() {
    block(async {
        let app = http::router(build_state(Some("hunter2")));
        let set_cookie_for = |prefix: Option<&'static str>, uri: &'static str| {
            let app = app.clone();
            async move {
                let mut request = Request::builder()
                    .method(if uri == "/login" { "POST" } else { "GET" })
                    .uri(uri)
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
                if let Some(prefix) = prefix {
                    request = request.header("x-forwarded-prefix", prefix);
                }
                let body = if uri == "/login" { Body::from("password=hunter2") } else { Body::empty() };
                let resp = app.oneshot(request.body(body).unwrap()).await.unwrap();
                assert_eq!(resp.status(), StatusCode::SEE_OTHER);
                resp.headers().get(header::SET_COOKIE).unwrap().to_str().unwrap().to_string()
            }
        };
        // Through the relay: the browser sees this daemon under /p/<id>.
        let cookie = set_cookie_for(Some("/p/0123abcd_XYZ-9"), "/login").await;
        assert!(cookie.contains("; Path=/p/0123abcd_XYZ-9;"), "{cookie}");
        // Logout clears the same path, else the browser keeps the old cookie.
        let cleared = set_cookie_for(Some("/p/0123abcd_XYZ-9"), "/logout").await;
        assert!(cleared.contains("; Path=/p/0123abcd_XYZ-9;"), "{cleared}");
        assert!(cleared.contains("Max-Age=0"), "{cleared}");
        // On the LAN there is no prefix: the cookie stays at the root.
        let plain = set_cookie_for(None, "/login").await;
        assert!(plain.contains("; Path=/;"), "{plain}");
        // A prefix that is not a clean path is ignored, never written into
        // the header (`;` would end the attribute and start another).
        for bad in ["p/noslash", "/p/x;Secure", "/p/a b", "/p/é"] {
            let cookie = set_cookie_for(Some(bad), "/login").await;
            assert!(cookie.contains("; Path=/;"), "{bad}: {cookie}");
        }
        let long = Box::leak(format!("/p/{}", "a".repeat(130)).into_boxed_str());
        let cookie = set_cookie_for(Some(long), "/login").await;
        assert!(cookie.contains("; Path=/;"), "{cookie}");
    });
}

// ── Agent operation entry (/agent/*) ─────────────────────────────────────────

#[test]
fn agent_status_requires_bearer_when_password_set() {
    block(async {
        let app = http::router(build_state(Some("hunter2")));
        // No bearer → 401.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/agent/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        // Correct bearer → 200 + JSON.
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/agent/status")
                    .header(header::AUTHORIZATION, "Bearer hunter2")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let json = String::from_utf8_lossy(&body);
        assert!(json.contains("\"ok\":true"), "{json}");
        assert!(json.contains(r#""backend":"direct""#), "{json}");
        assert!(json.contains(r#""managed_runner":false"#), "{json}");
        assert!(json.contains(r#""recovery_owner":"external""#), "{json}");
        assert!(json.contains(r#""reconnecting":false"#), "{json}");
        // The iPhone Mirroring fields went with the backend (v0.9).
        // `human_active` came back in #522 with a new meaning (a person
        // driving through a remote viewer), as a bool.
        assert!(json.contains(r#""human_active":false"#), "{json}");
        for gone in ["phone_target", "mirror_state", "human_view"] {
            assert!(!json.contains(&format!("\"{gone}\"")), "{json}");
        }
    });
}

#[test]
fn agent_status_serializes_release_tags_as_json_data() {
    block(async {
        let state = build_state(None);
        *state.latest_release.lock().unwrap() = Some("v1\"</script>".to_string());
        let app = http::router(state);
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/agent/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["latest"], "v1\"</script>");
        assert_eq!(json["update_available"], true);
    });
}

#[test]
fn agent_status_reports_freshness_only_for_the_requested_mjpeg_stream() {
    block(async {
        let stream_id = "browser_01234567";
        let state = build_state_with_runner("http://127.0.0.1:9");
        state.runner_actionable.store(true, Ordering::Release);
        *state.runner_health.lock().unwrap() = server::runner::RunnerHealth {
            up: true,
            actionable: true,
            locked: Some(false),
        };
        state
            .mjpeg_stream_activity
            .lock()
            .unwrap()
            .insert(stream_id.to_string(), (1, std::time::Instant::now()));
        let app = http::router(state);

        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/agent/status?stream_id={stream_id}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let status: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(status["mjpeg_stream_fresh"], true);
        assert!(status["mjpeg_stream_age_ms"].as_u64().is_some(), "{status}");
        assert_eq!(status["screen_state"], "live");

        let invalid = app
            .oneshot(
                Request::builder()
                    .uri("/agent/status?stream_id=contains%2Fslash")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);
    });
}

#[test]
fn token_only_config_keeps_the_open_browser_ui_usable() {
    block(async {
        let app = http::router(build_state_with_agent_token(None, Some("agent-secret")));

        let status = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/agent/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(status.status(), StatusCode::OK);

        let screenshot = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/agent/screenshot")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(screenshot.status(), StatusCode::SERVICE_UNAVAILABLE);

        let mjpeg = app
            .oneshot(
                Request::builder()
                    .uri("/agent/mjpeg")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(mjpeg.status(), StatusCode::SERVICE_UNAVAILABLE);
    });
}

#[test]
fn stale_browser_polls_do_not_lock_out_a_valid_bearer() {
    block(async {
        let app = http::router(build_state_with_agent_token(
            Some("browser-password"),
            Some("agent-secret"),
        ));

        for _ in 0..8 {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/agent/status")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        }

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/agent/status")
                    .header(header::AUTHORIZATION, "Bearer agent-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    });
}

#[test]
fn direct_browser_control_requires_cookie_and_custom_header() {
    block(async {
        let state = build_state(Some("hunter2"));
        let app = http::router(state);

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/control")
                    .header("x-phone-control", "1")
                    .body(Body::from(r#"{"type":"tap","x":0.5,"y":0.5}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        let login = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/login")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from("password=hunter2"))
                    .unwrap(),
            )
            .await
            .unwrap();
        let cookie = login
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_string();

        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/control")
                    .header(header::COOKIE, cookie)
                    .body(Body::from(r#"{"type":"tap","x":0.5,"y":0.5}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    });
}

#[test]
fn direct_browser_control_fails_closed_when_runner_is_unavailable() {
    block(async {
        let app = http::router(build_state(None));
        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/control")
                    .header("x-phone-control", "1")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"type":"tap","x":0.5,"y":0.5,"ttl_ms":2000}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        assert!(String::from_utf8_lossy(&body).contains("runner_not_configured"));
    });
}

#[test]
fn mirror_mode_is_gone() {
    block(async {
        let app = http::router(build_state(None));
        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/agent/mode")
                    .header("x-phone-control", "1")
                    .body(Body::from(r#"{"mode":"mirror"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::GONE);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        assert!(String::from_utf8_lossy(&body).contains("mirror_removed"));
    });
}

#[test]
fn pending_managed_direct_backend_requires_a_persisted_target() {
    block(async {
        let state = build_state(None);
        let mut state = match Arc::try_unwrap(state) {
            Ok(state) => state,
            Err(_) => panic!("test state unexpectedly shared"),
        };
        state.managed_runner_pending = true;
        let app = http::router(Arc::new(state));
        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/agent/mode")
                    .header("x-phone-control", "1")
                    .body(Body::from(
                        r#"{"mode":"agent","udid":"00008110-001234567890001E"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        assert!(String::from_utf8_lossy(&body).contains("target_not_configured"));
    });
}

#[test]
fn external_direct_backend_without_local_target_stays_externally_owned() {
    block(async {
        let app = http::router(build_state(None));
        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/agent/mode")
                    .header("x-phone-control", "1")
                    .body(Body::from(r#"{"mode":"agent"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        assert!(String::from_utf8_lossy(&body).contains("runner_is_externally_managed"));
    });
}

#[test]
fn pending_managed_target_is_reported_as_unconfigured() {
    block(async {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let state = build_state_with_runner(&base_url);
        let mut state = match Arc::try_unwrap(state) {
            Ok(state) => state,
            Err(_) => panic!("test state unexpectedly shared"),
        };
        state.managed_runner_pending = true;
        state.mjpeg_url = Some(base_url);
        state.runner_actionable.store(true, Ordering::Release);
        *state.runner_health.lock().unwrap() = server::runner::RunnerHealth {
            up: true,
            actionable: true,
            locked: Some(false),
        };
        let app = http::router(Arc::new(state));
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/agent/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let status: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(status["managed_runner"], false);
        assert_eq!(status["managed_runner_pending"], true);
        assert_eq!(status["target_configured"], false);
        assert_eq!(status["recovery_owner"], "unconfigured");
        assert_eq!(status["runner"], false);
        assert_eq!(status["runner_actionable"], false);
        assert!(status["hint"]
            .as_str()
            .is_some_and(|hint| hint.contains("iphone-use setup")));

        for uri in ["/agent/elements", "/agent/screenshot", "/agent/mjpeg"] {
            let resp = app
                .clone()
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::CONFLICT, "uri={uri}");
            let body = resp.into_body().collect().await.unwrap().to_bytes();
            assert!(
                String::from_utf8_lossy(&body).contains("target_not_configured"),
                "uri={uri}, body={}",
                String::from_utf8_lossy(&body)
            );
        }

        for (uri, body) in [
            (
                "/control",
                r#"{"type":"tap","x":0.5,"y":0.5,"ttl_ms":1000}"#,
            ),
            ("/agent/input", r#"{"type":"tap","x":0.5,"y":0.5}"#),
        ] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(uri)
                        .header("x-phone-control", "1")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::CONFLICT, "uri={uri}");
            let body = resp.into_body().collect().await.unwrap().to_bytes();
            assert!(
                String::from_utf8_lossy(&body).contains("target_not_configured"),
                "uri={uri}, body={}",
                String::from_utf8_lossy(&body)
            );
        }

        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_no_runner_connection(&listener);
    });
}

#[test]
fn direct_browser_control_requires_a_short_server_deadline() {
    block(async {
        let app = http::router(build_state(None));
        let missing = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/control")
                    .header("x-phone-control", "1")
                    .body(Body::from(r#"{"type":"tap","x":0.5,"y":0.5}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(missing.status(), StatusCode::BAD_REQUEST);

        let too_long = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/control")
                    .header("x-phone-control", "1")
                    .body(Body::from(
                        r#"{"type":"tap","x":0.5,"y":0.5,"ttl_ms":10000}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(too_long.status(), StatusCode::BAD_REQUEST);
    });
}

#[test]
fn direct_browser_control_timeout_before_dispatch_is_retry_safe_408() {
    block(async {
        let state = build_state_with_runner("http://127.0.0.1:9");
        let runner = state.runner.as_ref().unwrap().clone();
        let held = runner.lock().await;
        let app = http::router(state);

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/control")
                    .header("x-phone-control", "1")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"type":"tap","x":0.5,"y":0.5,"ttl_ms":30}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        drop(held);

        assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);
        assert!(response.headers().get(header::RETRY_AFTER).is_none());
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let legacy: serde_json::Value = serde_json::json!({
                "ok": false,
                "error": "not_sent",
                "outcome": "not_sent",
                "retry_safe": true
            });
        for (key, value) in legacy.as_object().unwrap() {
            assert_eq!(&json[key], value, "legacy field {key}");
        }
        assert_eq!(json["action_evidence"]["delivery"]["status"], "not_sent");
    });
}

#[test]
fn direct_browser_control_timeout_after_dispatch_is_unknown_504() {
    block(async {
        let action_count = Arc::new(AtomicUsize::new(0));
        let observed = action_count.clone();
        let (base, server) = mock_runner(3, move |request, _| {
            if request.starts_with("POST /session ") {
                Some((
                    std::time::Duration::ZERO,
                    r#"{"value":{"sessionId":"SESSION"}}"#.to_string(),
                ))
            } else if request.contains("/window/size") {
                Some((
                    std::time::Duration::ZERO,
                    r#"{"value":{"width":390,"height":844}}"#.to_string(),
                ))
            } else {
                observed.fetch_add(1, Ordering::SeqCst);
                Some((
                    std::time::Duration::from_millis(1_500),
                    r#"{"value":null}"#.to_string(),
                ))
            }
        });
        let app = http::router(build_state_with_runner(&base));

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/control")
                    .header("x-phone-control", "1")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"type":"tap","x":1.0,"y":1.0,"ttl_ms":1000}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        server.join().unwrap();

        assert_eq!(response.status(), StatusCode::GATEWAY_TIMEOUT);
        assert!(response.headers().get(header::RETRY_AFTER).is_none());
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let legacy: serde_json::Value = serde_json::json!({
                "ok": false,
                "error": "outcome_unknown",
                "outcome": "unknown",
                "retry_safe": false
            });
        for (key, value) in legacy.as_object().unwrap() {
            assert_eq!(&json[key], value, "legacy field {key}");
        }
        assert_eq!(json["action_evidence"]["delivery"]["status"], "uncertain");
        assert_eq!(action_count.load(Ordering::SeqCst), 1);
    });
}

#[test]
fn direct_browser_control_timeout_during_lookups_is_retry_safe_408() {
    // The deadline fires while the tap is still reading the screen size, a
    // read-only lookup. Nothing that can change the screen went out, so the
    // answer is `not_sent` / retry-safe, not `outcome_unknown`.
    block(async {
        let action_count = Arc::new(AtomicUsize::new(0));
        let observed = action_count.clone();
        let (base, server) = mock_runner(2, move |request, _| {
            if request.starts_with("POST /session ") {
                Some((
                    std::time::Duration::ZERO,
                    r#"{"value":{"sessionId":"SESSION"}}"#.to_string(),
                ))
            } else if request.contains("/window/size") {
                Some((
                    std::time::Duration::from_millis(600),
                    r#"{"value":{"width":390,"height":844}}"#.to_string(),
                ))
            } else {
                observed.fetch_add(1, Ordering::SeqCst);
                Some((std::time::Duration::ZERO, r#"{"value":null}"#.to_string()))
            }
        });
        let app = http::router(build_state_with_runner(&base));

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/control")
                    .header("x-phone-control", "1")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"type":"tap","x":1.0,"y":1.0,"ttl_ms":150}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        server.join().unwrap();

        assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["error"], "not_sent", "{json}");
        assert_eq!(json["retry_safe"], true, "{json}");
        assert_eq!(action_count.load(Ordering::SeqCst), 0);
    });
}

#[test]
fn agent_elements_surfaces_a_populated_system_alert() {
    block(async {
        // A single button plus a live UIAlertController. The flattened tree
        // handles alerts badly, so the daemon reports it as a first-class
        // `alert:{text,buttons}` block via runner's native /alert routes.
        let source = r#"{"value":{"type":"XCUIElementTypeApplication","children":[{"type":"XCUIElementTypeButton","label":"继续","rect":{"x":10,"y":20,"width":80,"height":44},"children":[]}]}}"#;
        let (base, server) = mock_runner(5, move |request, _| {
            if request.starts_with("POST /session ") {
                Some((
                    std::time::Duration::ZERO,
                    r#"{"value":{"sessionId":"SESSION"}}"#.to_string(),
                ))
            } else if request.contains("/source?format=json") {
                Some((std::time::Duration::ZERO, source.to_string()))
            } else if request.contains("/window/size") {
                Some((
                    std::time::Duration::ZERO,
                    r#"{"value":{"width":390,"height":844}}"#.to_string(),
                ))
            } else if request.contains("/alert/text") {
                Some((
                    std::time::Duration::ZERO,
                    r#"{"value":"以 li guo 的身份设置媒体与购买项目?"}"#.to_string(),
                ))
            } else {
                assert!(
                    request.contains("/wda/alert/buttons"),
                    "unexpected runner request: {request}"
                );
                Some((
                    std::time::Duration::ZERO,
                    r#"{"value":["继续","不是 li guo?","取消"]}"#.to_string(),
                ))
            }
        });
        let app = http::router(build_state_with_runner(&base));

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/agent/elements")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        server.join().unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["alert"]["text"], "以 li guo 的身份设置媒体与购买项目?");
        assert_eq!(
            json["alert"]["buttons"],
            serde_json::json!(["继续", "不是 li guo?", "取消"])
        );
        // The element tree is still present alongside the alert block.
        assert!(json["elements"]
            .as_array()
            .is_some_and(|rows| !rows.is_empty()));
    });
}

#[test]
fn direct_browser_control_can_tap_an_accessibility_label() {
    block(async {
        let click_count = Arc::new(AtomicUsize::new(0));
        let observed = click_count.clone();
        let (base, server) = mock_runner(3, move |request, _| {
            if request.starts_with("POST /session ") {
                Some((
                    std::time::Duration::ZERO,
                    r#"{"value":{"sessionId":"SESSION"}}"#.to_string(),
                ))
            } else if request.contains("/source?format=json") {
                Some((
                    std::time::Duration::ZERO,
                    r#"{"value":{"type":"XCUIElementTypeApplication","children":[{"type":"XCUIElementTypeButton","label":"完成","rect":{"x":300,"y":700,"width":60,"height":44}}]}}"#.to_string(),
                ))
            } else if request.contains("/actions") {
                observed.fetch_add(1, Ordering::SeqCst);
                Some((std::time::Duration::ZERO, r#"{"value":null}"#.to_string()))
            } else {
                panic!("unexpected runner request: {request}");
            }
        });
        let app = http::router(build_state_with_runner(&base));

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/control")
                    .header("x-phone-control", "1")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"type":"tap","label":"完成","ttl_ms":2000}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        server.join().unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(click_count.load(Ordering::SeqCst), 1);
    });
}

#[test]
fn direct_browser_label_tap_rejects_ambiguous_matches_without_tapping() {
    block(async {
        let (base, server) = mock_runner(1, move |request, _| {
            assert!(
                request.contains("/source?format=json"),
                "ambiguous label resolution must stop before an action: {request}"
            );
            Some((
                std::time::Duration::ZERO,
                r#"{"value":{"type":"XCUIElementTypeApplication","children":[{"type":"XCUIElementTypeButton","label":"关注","rawIdentifier":"author-a","rect":{"x":300,"y":200,"width":60,"height":44}},{"type":"XCUIElementTypeButton","label":"关注","rawIdentifier":"author-b","rect":{"x":300,"y":400,"width":60,"height":44}}]}}"#.to_string(),
            ))
        });
        let app = http::router(build_state_with_runner(&base));

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/control")
                    .header("x-phone-control", "1")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"type":"tap","label":"关注","ttl_ms":2000}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        server.join().unwrap();

        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["error"], "ambiguous_element_label");
        assert_eq!(json["outcome"], "not_sent");
        assert_eq!(json["retry_safe"], true);
    });
}

#[test]
fn direct_browser_label_tap_rejects_missing_match_without_tapping() {
    block(async {
        let (base, server) = mock_runner(1, move |request, _| {
            assert!(
                request.contains("/source?format=json"),
                "missing label resolution must stop before an action: {request}"
            );
            Some((
                std::time::Duration::ZERO,
                r#"{"value":{"type":"XCUIElementTypeApplication","children":[{"type":"XCUIElementTypeButton","label":"取消","rect":{"x":20,"y":700,"width":60,"height":44}}]}}"#.to_string(),
            ))
        });
        let app = http::router(build_state_with_runner(&base));

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/control")
                    .header("x-phone-control", "1")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"type":"tap","label":"完成","ttl_ms":2000}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        server.join().unwrap();

        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["error"], "element_not_found");
        assert_eq!(json["outcome"], "not_sent");
        assert_eq!(json["retry_safe"], true);
    });
}

#[test]
fn indexed_browser_tap_requires_an_element_snapshot() {
    block(async {
        let app = http::router(build_state_with_runner("http://127.0.0.1:9"));
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/control")
                    .header("x-phone-control", "1")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"type":"tap","element":0,"ttl_ms":2000}"#))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["error"], "invalid_element_snapshot");
        assert_eq!(json["outcome"], "not_sent");
        assert_eq!(json["retry_safe"], true);
    });
}

#[test]
fn indexed_browser_tap_applies_only_when_the_snapshot_still_matches() {
    block(async {
        let action_count = Arc::new(AtomicUsize::new(0));
        let observed = action_count.clone();
        let source = r#"{"value":{"type":"XCUIElementTypeApplication","children":[{"type":"XCUIElementTypeButton","label":"更多","rect":{"x":20,"y":40,"width":80,"height":44},"children":[]},{"type":"XCUIElementTypeButton","label":"更多","rect":{"x":20,"y":100,"width":80,"height":44},"children":[]}]}}"#;
        let source = source.replacen("\"label\":\"更多\"", "\"label\":\"菜单\"", 1);
        let (base, server) = mock_runner(7, move |request, _| {
            if request.starts_with("POST /session ") {
                Some((
                    std::time::Duration::ZERO,
                    r#"{"value":{"sessionId":"SESSION"}}"#.to_string(),
                ))
            } else if request.contains("/source?format=json") {
                Some((std::time::Duration::ZERO, source.to_string()))
            } else if request.contains("/window/size") {
                Some((
                    std::time::Duration::ZERO,
                    r#"{"value":{"width":390,"height":844}}"#.to_string(),
                ))
            } else if request.contains("/elements") {
                assert!(
                    request.contains("label == '更多'"),
                    "snapshot row must be re-resolved semantically: {request}"
                );
                Some((
                    std::time::Duration::ZERO,
                    r#"{"value":[{"ELEMENT":"MORE"}]}"#.to_string(),
                ))
            } else if request.contains("/alert/text") {
                // No system alert in this scenario (best-effort probe).
                Some((
                    std::time::Duration::ZERO,
                    r#"{"value":{"error":"no such alert","message":"no alert"}}"#.to_string(),
                ))
            } else if request.contains("/element/MORE/rect") {
                Some((
                    std::time::Duration::ZERO,
                    r#"{"value":{"x":20,"y":100,"width":80,"height":44}}"#.to_string(),
                ))
            } else {
                assert!(
                    request.contains("/element/MORE/click"),
                    "unexpected runner request: {request}"
                );
                observed.fetch_add(1, Ordering::SeqCst);
                Some((std::time::Duration::ZERO, r#"{"value":null}"#.to_string()))
            }
        });
        let app = http::router(build_state_with_runner(&base));

        let elements_response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/agent/elements")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(elements_response.status(), StatusCode::OK);
        let elements_body = elements_response
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes();
        let elements: serde_json::Value = serde_json::from_slice(&elements_body).unwrap();
        let snapshot = elements["snapshot"].as_str().unwrap();
        assert!(!snapshot.is_empty());

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/control")
                    .header("x-phone-control", "1")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({
                            "type": "tap",
                            "element": 1,
                            "snapshot": snapshot,
                            "ttl_ms": 2000
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        server.join().unwrap();

        let status = response.status();
        let response_body = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(
            status,
            StatusCode::OK,
            "unexpected response: {}",
            String::from_utf8_lossy(&response_body)
        );
        assert_eq!(action_count.load(Ordering::SeqCst), 1);
    });
}

#[test]
fn indexed_browser_tap_rejects_a_stale_snapshot_without_tapping() {
    block(async {
        let source_count = Arc::new(AtomicUsize::new(0));
        let observed_sources = source_count.clone();
        let action_count = Arc::new(AtomicUsize::new(0));
        let observed_actions = action_count.clone();
        let (base, server) = mock_runner(6, move |request, _| {
            if request.starts_with("POST /session ") {
                Some((
                    std::time::Duration::ZERO,
                    r#"{"value":{"sessionId":"SESSION"}}"#.to_string(),
                ))
            } else if request.contains("/source?format=json") {
                let source_index = observed_sources.fetch_add(1, Ordering::SeqCst);
                let y = if source_index == 0 { 40 } else { 240 };
                Some((
                    std::time::Duration::ZERO,
                    format!(
                        r#"{{"value":{{"type":"XCUIElementTypeApplication","children":[{{"type":"XCUIElementTypeButton","label":"更多","rect":{{"x":20,"y":{y},"width":80,"height":44}},"children":[]}}]}}}}"#
                    ),
                ))
            } else if request.contains("/window/size") {
                Some((
                    std::time::Duration::ZERO,
                    r#"{"value":{"width":390,"height":844}}"#.to_string(),
                ))
            } else if request.contains("/alert/text") {
                Some((
                    std::time::Duration::ZERO,
                    r#"{"value":{"error":"no such alert","message":"no alert"}}"#.to_string(),
                ))
            } else if request.starts_with("POST") && request.contains("/elements") {
                // The tap reuses the tree it just served and proves the row
                // live: lookup, then frame. The button has moved to y=240.
                Some((
                    std::time::Duration::ZERO,
                    r#"{"value":[{"ELEMENT":"MORE"}]}"#.to_string(),
                ))
            } else if request.contains("/element/MORE/rect") {
                Some((
                    std::time::Duration::ZERO,
                    r#"{"value":{"x":20,"y":240,"width":80,"height":44}}"#.to_string(),
                ))
            } else {
                observed_actions.fetch_add(1, Ordering::SeqCst);
                panic!("stale snapshot must not send a runner action: {request}");
            }
        });
        let app = http::router(build_state_with_runner(&base));

        let elements_response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/agent/elements")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let elements_body = elements_response
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes();
        let elements: serde_json::Value = serde_json::from_slice(&elements_body).unwrap();
        let snapshot = elements["snapshot"].as_str().unwrap();

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/control")
                    .header("x-phone-control", "1")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({
                            "type": "tap",
                            "element": 0,
                            "snapshot": snapshot,
                            "ttl_ms": 2000
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        server.join().unwrap();

        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["error"], "stale_element_snapshot");
        assert_eq!(json["outcome"], "not_sent");
        assert_eq!(json["retry_safe"], true);
        assert_eq!(action_count.load(Ordering::SeqCst), 0);
    });
}

#[test]
fn an_index_from_an_older_snapshot_still_taps_its_row_after_the_clock_ticks() {
    block(async {
        let source_count = Arc::new(AtomicUsize::new(0));
        let observed_sources = source_count.clone();
        let clicks = Arc::new(Mutex::new(Vec::new()));
        let observed_clicks = clicks.clone();
        let (base, _server) = mock_runner_at_most(40, move |request, _| {
            let ok = |body: &str| Some((std::time::Duration::ZERO, body.to_string()));
            let mutation = !request.starts_with("GET ")
                && !request.starts_with("POST /session ")
                && !(request.starts_with("POST") && request.contains("/elements"));
            if mutation && !request.contains("/click") {
                observed_clicks.lock().unwrap().push(request.lines().next().unwrap_or("").to_string());
            }
            if request.starts_with("POST /session ") {
                ok(r#"{"value":{"sessionId":"SESSION"}}"#)
            } else if request.contains("/source?format=json") {
                // The first read is what the agent indexes; later reads show
                // the same screen a minute on, with a row added above.
                let clock = if observed_sources.fetch_add(1, Ordering::SeqCst) == 0 { "10:41" } else { "10:42" };
                let extra = if clock == "10:41" { "" } else {
                    r#"{"type":"XCUIElementTypeStaticText","label":"新消息","rect":{"x":20,"y":10,"width":80,"height":20},"children":[]},"#
                };
                ok(&format!(
                    r#"{{"value":{{"type":"XCUIElementTypeApplication","label":"备忘录","children":[{extra}{{"type":"XCUIElementTypeStaticText","label":"{clock}","rect":{{"x":0,"y":0,"width":60,"height":20}},"children":[]}},{{"type":"XCUIElementTypeStaticText","label":"所有备忘录","rect":{{"x":20,"y":20,"width":200,"height":20}},"children":[]}},{{"type":"XCUIElementTypeButton","label":"文件夹","rect":{{"x":300,"y":20,"width":60,"height":20}},"children":[]}},{{"type":"XCUIElementTypeButton","label":"菜单","rect":{{"x":20,"y":40,"width":80,"height":44}},"children":[]}},{{"type":"XCUIElementTypeButton","label":"更多","rect":{{"x":20,"y":100,"width":80,"height":44}},"children":[]}},{{"type":"XCUIElementTypeButton","label":"新建","rect":{{"x":20,"y":160,"width":80,"height":44}},"children":[]}},{{"type":"XCUIElementTypeButton","label":"共享","rect":{{"x":20,"y":220,"width":80,"height":44}},"children":[]}}]}}}}"#
                ))
            } else if request.contains("/window/size") {
                ok(r#"{"value":{"width":390,"height":844}}"#)
            } else if request.contains("/alert/text") {
                // A rebind asks runner live whether an alert is up: none is.
                let body = r#"{"value":{"error":"no such alert","message":"no alert"}}"#;
                Some((std::time::Duration::ZERO, format!("HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())))
            } else if request.starts_with("POST") && request.contains("/elements") {
                let id = if request.contains("label == '更多'") { "MORE" } else { "MENU" };
                ok(&format!(r#"{{"value":[{{"ELEMENT":"{id}"}}]}}"#))
            } else if let Some(rest) = request.split("/element/").nth(1).filter(|_| request.contains("/click")) {
                observed_clicks.lock().unwrap().push(rest.split('/').next().unwrap_or("").to_string());
                ok(r#"{"value":null}"#)
            } else {
                ok(r#"{"value":null}"#)
            }
        });
        let app = http::router(build_state_with_runner(&base));
        let read = |app: axum::Router| async move {
            let response = app
                .oneshot(Request::builder().uri("/agent/elements").body(Body::empty()).unwrap())
                .await
                .unwrap();
            let body = response.into_body().collect().await.unwrap().to_bytes();
            serde_json::from_slice::<serde_json::Value>(&body).unwrap()
        };
        let first = read(app.clone()).await;
        let snapshot = first["snapshot"].as_str().unwrap().to_string();
        let more = first["elements"]
            .as_array()
            .unwrap()
            .iter()
            .position(|row| row["label"] == "更多")
            .unwrap();
        // Another read moves the daemon's tree on: the old token is now stale
        // as a whole-screen hash.
        let second = read(app.clone()).await;
        assert_ne!(second["snapshot"].as_str().unwrap(), snapshot);

        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/control")
                    .header("x-phone-control", "1")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({"type": "tap", "element": more, "snapshot": snapshot, "ttl_ms": 2000})
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        assert_eq!(*clicks.lock().unwrap(), vec!["MORE".to_string()]);
        // The caller is told its index was resolved on a changed screen.
        let live = second["elements"].as_array().unwrap().iter().position(|row| row["label"] == "更多").unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["rebound"], serde_json::json!({"from": more, "to": live}));

        // The tap was posted, so the next index from the same old snapshot
        // reads the tree afresh and still finds its row.
        let menu = first["elements"].as_array().unwrap().iter().position(|row| row["label"] == "菜单").unwrap();
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/control")
                    .header("x-phone-control", "1")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({"type": "tap", "element": menu, "snapshot": snapshot, "ttl_ms": 2000})
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(*clicks.lock().unwrap(), vec!["MORE".to_string(), "MENU".to_string()]);
    });
}

#[test]
fn webrtc_routes_are_gone() {
    // iPhone Mirroring and its WebRTC transport were removed in v0.9.
    block(async {
        for uri in ["/ws", "/turn-creds"] {
            let resp = http::router(build_state(None))
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{uri}");
        }
    });
}

#[test]
fn agent_input_rejects_wrong_bearer() {
    block(async {
        let app = http::router(build_state(Some("hunter2")));
        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/agent/input")
                    .header(header::AUTHORIZATION, "Bearer nope")
                    .body(Body::from(r#"{"type":"tap","x":0.5,"y":0.5}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    });
}

#[test]
fn all_mutating_api_posts_require_the_control_header() {
    block(async {
        let app = http::router(build_state(None));
        for (uri, body) in [
            (
                "/control",
                r#"{"type":"tap","x":0.5,"y":0.5,"ttl_ms":2000}"#,
            ),
            ("/agent/mode", r#"{"mode":"agent"}"#),
            ("/agent/input", r#"{"type":"home"}"#),
            (
                "/agent/actions",
                r#"{"steps":[{"kind":"action","action":{"type":"home"}}]}"#,
            ),
            ("/agent/inbox", r#"{"message":"hello"}"#),
            ("/agent/inbox/drain", ""),
        ] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(uri)
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "uri={uri}");
            let body = response.into_body().collect().await.unwrap().to_bytes();
            let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(json["error"], "missing_control_header", "uri={uri}");
            assert_eq!(json["required_header"], "X-Phone-Control: 1", "uri={uri}");
            assert!(
                json["hint"]
                    .as_str()
                    .is_some_and(|hint| hint.contains("X-Phone-Control: 1")),
                "uri={uri}"
            );
        }
    });
}

#[test]
fn agent_input_accepts_valid_message_with_bearer() {
    block(async {
        let app = http::router(build_state(Some("hunter2")));
        for body in [
            r#"{"type":"tap","x":0.5,"y":0.5}"#,
            r#"{"type":"scroll","x":0.5,"y":0.5,"dx":0.0,"dy":-12.0}"#,
            r#"{"type":"text","text":"hello"}"#,
            r#"{"type":"shortcut","name":"home"}"#,
        ] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/agent/input")
                        .header("x-phone-control", "1")
                        .header(header::AUTHORIZATION, "Bearer hunter2")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            // Bearer accepted (not 401) and the message parsed (not 400). The
            // status may be 409 "dropped" — no iPhone Mirroring window in the
            // test env to deliver the L3 event to (issue #25). This test covers
            // auth + parsing, so assert neither rejected it.
            assert_ne!(resp.status(), StatusCode::UNAUTHORIZED, "body={body}");
            assert_ne!(resp.status(), StatusCode::BAD_REQUEST, "body={body}");
        }
    });
}

#[test]
fn agent_input_rejects_garbage_body() {
    block(async {
        let app = http::router(build_state(Some("hunter2")));
        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/agent/input")
                    .header("x-phone-control", "1")
                    .header(header::AUTHORIZATION, "Bearer hunter2")
                    .body(Body::from("not json"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    });
}

#[test]
fn agent_actions_validates_the_entire_batch_before_touching_runner() {
    block(async {
        let app = http::router(build_state(None));
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/agent/actions")
                    .header("x-phone-control", "1")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"steps":[
                            {"kind":"action","action":{"type":"home"}},
                            {"kind":"action","action":{"type":"uninstall","bundle":"com.example.app"}}
                        ]}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["error"], "invalid_actions_request");
        assert_eq!(json["outcome"], "not_sent");
        assert_eq!(json["retry_safe"], true);
        assert!(json["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains("cannot batch destructive uninstall")));
    });
}

#[test]
fn agent_actions_executes_a_guarded_sequence_under_one_request() {
    block(async {
        // session, Home, source (reads go straight to the lite tree; no
        // front-app lookup after Home any more).
        let (base, server) = mock_runner(3, |request, _| {
            let body = if request.starts_with("POST /session ") {
                r#"{"value":{"sessionId":"SESSION"}}"#
            } else if request.contains("/wda/pressButton") {
                r#"{"value":null}"#
            } else if request.contains("/wda/apps/list") {
                r#"{"value":[]}"#
            } else {
                assert!(
                    request.contains("/source?format=json"),
                    "unexpected runner request: {request}"
                );
                r#"{"value":{
                    "type":"XCUIElementTypeApplication",
                    "label":"主屏幕",
                    "rect":{"x":0,"y":0,"width":390,"height":844},
                    "children":[{
                        "type":"XCUIElementTypeButton",
                        "label":"搜索",
                        "rect":{"x":160,"y":700,"width":70,"height":40},
                        "children":[]
                    }]
                }}"#
            };
            Some((std::time::Duration::ZERO, body.to_string()))
        });
        let app = http::router(build_state_with_runner(&base));
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/agent/actions")
                    .header("x-phone-control", "1")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"steps":[
                            {"kind":"action","action":{"type":"home"}},
                            {"kind":"wait_for","expect":{
                                "application":"主屏幕",
                                "present":[{"kind":"Button","label":"搜索"}]
                            },"timeout_ms":1000,"poll_ms":50}
                        ]}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        server.join().unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["ok"], true);
        assert_eq!(json["completed"], 2);
        assert_eq!(json["applied_actions"], 1);
        assert_eq!(json["steps"][1]["kind"], "wait_for");
        assert_eq!(json["steps"][1]["attempts"], 1);
        assert_eq!(json["steps"][1]["observation"]["application"], "主屏幕");
    });
}

#[test]
fn agent_actions_taps_one_strict_semantic_locator() {
    block(async {
        let action_count = Arc::new(AtomicUsize::new(0));
        let observed_actions = action_count.clone();
        let (base, server) = mock_runner(6, move |request, _| {
            let body = if request.starts_with("POST /session ") {
                r#"{"value":{"sessionId":"SESSION"}}"#.to_string()
            } else if request.contains("/source?format=json") {
                r#"{"value":{
                    "type":"XCUIElementTypeApplication",
                    "label":"测试应用",
                    "rect":{"x":0,"y":0,"width":390,"height":844},
                    "children":[{
                        "type":"XCUIElementTypeButton",
                        "label":"搜索",
                        "rawIdentifier":"search-action",
                        "isEnabled":true,
                        "isVisible":true,
                        "rect":{"x":160,"y":700,"width":70,"height":40},
                        "children":[]
                    }]
                }}"#
                .to_string()
            } else if request.contains("/elements") {
                assert!(
                    request.contains("enabled == 1 AND visible == 1"),
                    "strict locator state must reach the native runner query: {request}"
                );
                r#"{"value":[{"ELEMENT":"SEARCH"}]}"#.to_string()
            } else if request.contains("/window/size") {
                r#"{"value":{"width":390,"height":844}}"#.to_string()
            } else if request.contains("/element/SEARCH/rect") {
                r#"{"value":{"x":160,"y":700,"width":70,"height":40}}"#.to_string()
            } else {
                assert!(
                    request.contains("/element/SEARCH/ipu/tap"),
                    "unexpected runner request: {request}"
                );
                observed_actions.fetch_add(1, Ordering::SeqCst);
                r#"{"value":null}"#.to_string()
            };
            Some((std::time::Duration::ZERO, body))
        });
        let app = http::router(build_state_with_runner(&base));
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/agent/actions")
                    .header("x-phone-control", "1")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"steps":[{
                            "kind":"action",
                            "action":{
                                "type":"tap_locator",
                                "locator":{
                                    "identifier":"search-action",
                                    "kind":"Button",
                                    "enabled":true,
                                    "visible":true
                                }
                            }
                        }]}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        server.join().unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["completed"], 1);
        assert_eq!(json["applied_actions"], 1);
        assert_eq!(action_count.load(Ordering::SeqCst), 1);
    });
}

#[test]
fn agent_actions_wait_for_retries_one_stale_source_read() {
    block(async {
        let source_count = Arc::new(AtomicUsize::new(0));
        let observed_sources = source_count.clone();
        let (base, server) = mock_runner(2, move |request, _| {
            assert!(
                request.contains("/source?format=json"),
                "wait_for retries only its read-only source observation: {request}"
            );
            let body = if observed_sources.fetch_add(1, Ordering::SeqCst) == 0 {
                r#"{"value":{"error":"invalid session id","message":"stale source"}}"#.to_string()
            } else {
                r#"{"value":{
                        "type":"XCUIElementTypeApplication",
                        "label":"测试应用",
                        "children":[]
                    }}"#
                .to_string()
            };
            Some((std::time::Duration::ZERO, body))
        });
        let app = http::router(build_state_with_runner(&base));
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/agent/actions")
                    .header("x-phone-control", "1")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"steps":[{
                            "kind":"wait_for",
                            "expect":{"application":"测试应用"},
                            "timeout_ms":1000,
                            "poll_ms":50
                        }]}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        server.join().unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["completed"], 1);
        assert_eq!(json["steps"][0]["attempts"], 1);
        assert_eq!(source_count.load(Ordering::SeqCst), 2);
    });
}

#[test]
fn agent_actions_stops_before_later_steps_when_an_element_is_missing() {
    block(async {
        // session, Home, source (reads go straight to the lite tree; no
        // front-app lookup after Home any more).
        let (base, server) = mock_runner(3, |request, _| {
            let body = if request.starts_with("POST /session ") {
                r#"{"value":{"sessionId":"SESSION"}}"#
            } else if request.contains("/wda/pressButton") {
                r#"{"value":null}"#
            } else if request.contains("/wda/apps/list") {
                r#"{"value":[]}"#
            } else {
                assert!(
                    request.contains("/source?format=json"),
                    "unexpected runner request: {request}"
                );
                r#"{"value":{
                    "type":"XCUIElementTypeApplication",
                    "label":"测试应用",
                    "children":[]
                }}"#
            };
            Some((std::time::Duration::ZERO, body.to_string()))
        });
        let app = http::router(build_state_with_runner(&base));
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/agent/actions")
                    .header("x-phone-control", "1")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"steps":[
                            {"kind":"action","action":{"type":"home"}},
                            {"kind":"action","action":{"type":"tap","label":"不存在"}},
                            {"kind":"action","action":{"type":"home"}}
                        ]}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        server.join().unwrap();

        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["failed_step"], 1);
        assert_eq!(json["completed"], 1);
        assert_eq!(json["applied_actions"], 1);
        assert_eq!(json["error"], "element_not_found");
        assert_eq!(json["outcome"], "not_sent");
        assert_eq!(json["retry_safe"], false);
        assert_eq!(json["steps"].as_array().unwrap().len(), 1);
        assert_eq!(json["steps"][0]["index"], 0);
        assert_eq!(json["steps"][0]["ok"], true);
    });
}

#[test]
fn direct_agent_input_does_not_replay_after_response_loss() {
    block(async {
        let action_count = Arc::new(AtomicUsize::new(0));
        let observed = action_count.clone();
        let (base, server) = mock_runner(2, move |request, _| {
            if request.starts_with("POST /session ") {
                Some((
                    std::time::Duration::ZERO,
                    r#"{"value":{"sessionId":"SESSION"}}"#.to_string(),
                ))
            } else {
                observed.fetch_add(1, Ordering::SeqCst);
                None
            }
        });
        let app = http::router(build_state_with_runner(&base));
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/agent/input")
                    .header("x-phone-control", "1")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"type":"home"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        server.join().unwrap();

        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["error"], "outcome_unknown");
        assert_eq!(json["retry_safe"], false);
        assert_eq!(action_count.load(Ordering::SeqCst), 1);
    });
}

#[test]
fn delayed_cold_runner_session_eventually_becomes_actionable() {
    block(async {
        // /status, the session-less /wda/locked read, POST /session,
        // session /wda/locked, /wda/apps/list.
        let (base, server) = mock_runner(5, |request, _| {
            let (delay, body) = if request.starts_with("POST /session ") {
                (
                    std::time::Duration::from_millis(1_800),
                    r#"{"value":{"sessionId":"SESSION"}}"#,
                )
            } else if request.contains("/wda/locked") {
                (std::time::Duration::ZERO, r#"{"value":false}"#)
            } else if request.contains("/wda/apps/list") {
                (
                    std::time::Duration::ZERO,
                    r#"{"value":[{"bundleId":"com.apple.springboard","pid":123}]}"#,
                )
            } else {
                (std::time::Duration::ZERO, r#"{"value":{"ready":true}}"#)
            };
            Some((delay, body.to_string()))
        });
        let state = build_state_with_runner(&base);
        let app = http::router(state.clone());

        let first = app
            .oneshot(
                Request::builder()
                    .uri("/agent/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(first.status(), StatusCode::OK);
        // Keep polling the runtime until the cold-session probe actually
        // completes; a fixed sleep followed by a blocking thread join can
        // starve the async settings/lock/apps-list reads on a loaded host.
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !state.runner_health.lock().unwrap().actionable {
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
        }).await.expect("cold runner should become actionable within its probe budget");
        server.join().unwrap();

        let health = *state.runner_health.lock().unwrap();
        assert!(health.up);
        assert!(health.actionable);
        assert_eq!(health.locked, Some(false));
    });
}

#[test]
fn human_handoff_is_refused_when_runner_is_not_daemon_managed() {
    block(async {
        let app = http::router(build_state(None));
        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/agent/mode")
                    .header("x-phone-control", "1")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"mode":"human"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains("runner_is_externally_managed"), "{text}");
        assert!(text.contains("hand-off"), "{text}");
    });
}

#[test]
fn status_reports_a_human_handoff_only_while_released() {
    block(async {
        let state = build_state(None);
        let app = http::router(state.clone());
        // Flag set but the phone is not released: no hand-off is in effect.
        server::http::set_human_handoff(true);
        let resp = app
            .clone()
            .oneshot(Request::builder().uri("/agent/status").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        assert!(String::from_utf8_lossy(&body).contains(r#""human_handoff":false"#));
        state
            .released
            .store(true, std::sync::atomic::Ordering::Release);
        let resp = app
            .oneshot(Request::builder().uri("/agent/status").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let text = String::from_utf8_lossy(&body);
        server::http::set_human_handoff(false);
        assert!(text.contains(r#""human_handoff":true"#), "{text}");
        // The "handed to a human" hint needs a daemon-managed runner; this
        // state is externally managed, so the external hint wins there.
    });
}

#[test]
fn externally_managed_released_runner_is_not_bootstrapped_locally() {
    block(async {
        let state = build_state(None);
        state
            .released
            .store(true, std::sync::atomic::Ordering::Release);
        let observed = state.clone();
        let app = http::router(state);
        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/agent/input")
                    .header("x-phone-control", "1")
                    .body(Body::from(r#"{"type":"tap","x":0.1,"y":0.1}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        assert!(String::from_utf8_lossy(&body).contains("runner_is_externally_managed"));
        assert!(observed.released.load(std::sync::atomic::Ordering::Acquire));
        assert!(!observed.runner_lifecycle.is_reconnecting());
    });
}

/// `/agent/input` and `/agent/actions` pass one readiness check and answer
/// it the same way: JSON, the same error code, nothing sent.
#[test]
fn input_and_actions_refuse_a_released_phone_with_the_same_json() {
    block(async {
        let state = build_state(None);
        state
            .released
            .store(true, std::sync::atomic::Ordering::Release);
        let app = http::router(state);
        for (uri, body) in [
            ("/agent/input", r#"{"type":"tap","x":0.1,"y":0.1}"#),
            (
                "/agent/actions",
                r#"{"steps":[{"kind":"action","action":{"type":"tap","x":0.1,"y":0.1}}]}"#,
            ),
        ] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(uri)
                        .header("x-phone-control", "1")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE, "{uri}");
            assert_eq!(
                resp.headers()[axum::http::header::CONTENT_TYPE],
                "application/json",
                "{uri}"
            );
            let body = resp.into_body().collect().await.unwrap().to_bytes();
            let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(json["error"], "runner_is_externally_managed", "{uri}: {json}");
            assert_eq!(json["outcome"], "not_sent", "{uri}: {json}");
            assert_eq!(json["retry_safe"], true, "{uri}: {json}");
            if uri == "/agent/actions" {
                assert_eq!(json["batch_outcome"], "nothing_applied", "{json}");
            }
        }
    });
}

#[test]
fn agent_elements_reports_unavailable_instead_of_an_empty_success() {
    block(async {
        let app = http::router(build_state(None));
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/agent/elements")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["elements"], serde_json::json!([]));
        assert_eq!(json["error"], "runner_not_configured");
    });
}

#[test]
fn failed_element_read_revokes_cached_actionability() {
    block(async {
        let (base, server) = mock_runner(4, |request, _| {
            if request.starts_with("GET /status ") {
                // Idle: the read failed on its own, not behind a slow one.
                Some((
                    std::time::Duration::ZERO,
                    r#"{"value":{"ready":true,"busy":false}}"#.to_string(),
                ))
            } else if request.starts_with("POST /session ") {
                Some((
                    std::time::Duration::ZERO,
                    r#"{"value":{"sessionId":"SESSION"}}"#.to_string(),
                ))
            } else if request.contains("/alert/text") {
                // A failed read looks for a blocking system alert; none here.
                Some((
                    std::time::Duration::ZERO,
                    r#"{"value":{"error":"no such alert","message":"An attempt was made to operate on a modal dialog when one was not open"}}"#
                        .to_string(),
                ))
            } else {
                assert!(
                    request.contains("/source?format=json"),
                    "unexpected runner request: {request}"
                );
                Some((
                    std::time::Duration::ZERO,
                    r#"{"value":{"error":"unknown error","message":"source unavailable"}}"#
                        .to_string(),
                ))
            }
        });
        let state = build_state_with_runner(&base);
        state.runner_actionable.store(true, Ordering::Release);
        *state.runner_health.lock().unwrap() = server::runner::RunnerHealth {
            up: true,
            actionable: true,
            locked: Some(false),
        };
        let observed = state.clone();
        let app = http::router(state);

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/agent/elements")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        server.join().unwrap();

        // The read now gives up after a bounded number of failed reads (a
        // 502), well inside the 35 s budget; a 504 is still accepted should
        // the outer timer win on a slow machine. What this test guards is the
        // revocation below, so accept either and check the body agrees with
        // the status.
        let status = response.status();
        assert!(
            matches!(status, StatusCode::BAD_GATEWAY | StatusCode::GATEWAY_TIMEOUT),
            "unexpected source failure status: {status}"
        );
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        // The mock goes away after its four requests, so the later reads and
        // the last `/status` get no answer: that is a lost link.
        let expected_errors: &[&str] = if status == StatusCode::GATEWAY_TIMEOUT {
            &["runner_unreachable", "runner_source_timeout"]
        } else {
            &["runner_source_failed"]
        };
        assert!(
            expected_errors.iter().any(|error| json["error"] == *error),
            "{json}"
        );
        assert!(!observed.runner_actionable.load(Ordering::Acquire));
        let health = *observed.runner_health.lock().unwrap();
        assert!(health.up);
        assert!(!health.actionable);
        assert_eq!(health.locked, Some(false));
    });
}

#[test]
fn heavy_screen_read_waits_for_the_runner_and_answers_a_partial_tree() {
    // The field failure (iOS 27 Photos search results, 345 photos): the full
    // read fails while the runner is still serializing it. The daemon must
    // not pile more reads or a `POST /session` onto the runner's main thread,
    // must not mark the runner degraded, and should answer a bounded tree.
    block(async {
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let log = seen.clone();
        let status_calls = Arc::new(AtomicUsize::new(0));
        let statuses = status_calls.clone();
        let (base, server) = mock_runner(6, move |request, _| {
            let line = request.lines().next().unwrap_or_default().to_string();
            log.lock().unwrap().push(line.clone());
            let body = if line.starts_with("GET /status ") {
                if statuses.fetch_add(1, Ordering::SeqCst) == 0 {
                    r#"{"value":{"ready":true,"busy":true,"busyMs":5000}}"#
                } else {
                    r#"{"value":{"ready":true,"busy":false}}"#
                }
                .to_string()
            } else if line.starts_with("GET /source") && line.contains("max_depth=12") {
                r#"{"value":{"type":"XCUIElementTypeApplication","label":"Photos","rect":{"x":0,"y":0,"width":440,"height":956},"children":[{"type":"XCUIElementTypeCell","label":"Food","rect":{"x":0,"y":200,"width":146,"height":146},"children":[]}]}}"#.to_string()
            } else if line.starts_with("GET /source") {
                r#"{"value":{"error":"unknown error","message":"source unavailable"}}"#.to_string()
            } else if line.starts_with("POST /session ") {
                r#"{"value":{"sessionId":"SESSION"}}"#.to_string()
            } else if line.contains("/alert/text") {
                r#"{"value":{"error":"no such alert","message":"An attempt was made to operate on a modal dialog when one was not open"}}"#.to_string()
            } else {
                panic!("unexpected runner request: {line}");
            };
            Some((std::time::Duration::ZERO, body))
        });
        let state = build_state_with_runner(&base);
        state.runner_actionable.store(true, Ordering::Release);
        let observed = state.clone();
        let app = http::router(state);

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/agent/elements")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        server.join().unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["partial"], true, "{json}");
        assert!(
            json["elements"]
                .as_array()
                .is_some_and(|rows| rows.iter().any(|row| row["label"] == "Food")),
            "{json}"
        );
        assert!(observed.runner_actionable.load(Ordering::Acquire));
        assert!(!observed.runner_read_degraded.load(Ordering::Acquire));
        let seen = seen.lock().unwrap().clone();
        let idle_at = seen
            .iter()
            .rposition(|line| line.starts_with("GET /status "))
            .expect("asked whether the runner was busy");
        assert!(
            seen[..idle_at]
                .iter()
                .all(|line| !line.starts_with("POST /session ") && !line.contains("/alert/")),
            "nothing may queue behind the busy read: {seen:?}"
        );
        assert_eq!(
            seen.iter().filter(|line| line.starts_with("GET /source")).count(),
            2,
            "one failed full read, one bounded read: {seen:?}"
        );
    });
}

#[test]
fn failed_screenshot_read_revokes_cached_actionability() {
    block(async {
        let (base, server) = mock_runner(1, |request, _| {
            assert!(
                request.starts_with("GET /screenshot "),
                "unexpected runner request: {request}"
            );
            Some((
                std::time::Duration::ZERO,
                r#"{"value":{"error":"unknown error","message":"screenshot unavailable"}}"#
                    .to_string(),
            ))
        });
        let state = build_state_with_runner(&base);
        state.runner_actionable.store(true, Ordering::Release);
        *state.runner_health.lock().unwrap() = server::runner::RunnerHealth {
            up: true,
            actionable: true,
            locked: Some(false),
        };
        let observed = state.clone();
        let app = http::router(state);

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/agent/screenshot")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        server.join().unwrap();

        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        assert!(!observed.runner_actionable.load(Ordering::Acquire));
        let health = *observed.runner_health.lock().unwrap();
        assert!(health.up);
        assert!(!health.actionable);
        assert_eq!(health.locked, Some(false));
    });
}

#[test]
fn agent_elements_accepts_the_logged_in_browser_session() {
    block(async {
        let app = http::router(build_state(Some("hunter2")));
        let login = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/login")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from("password=hunter2"))
                    .unwrap(),
            )
            .await
            .unwrap();
        let cookie = login
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_string();

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/agent/elements")
                    .header(header::COOKIE, cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        // Auth passed. The test state has no runner, so the honest result is 503
        // rather than a misleading empty tree or an authentication failure.
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["error"], "runner_not_configured");
    });
}

#[test]
fn agent_open_mode_allows_without_bearer() {
    block(async {
        // No password configured → open LAN-dev mode; agent API is open too.
        let app = http::router(build_state(None));
        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/agent/input")
                    .header("x-phone-control", "1")
                    .body(Body::from(r#"{"type":"tap","x":0.1,"y":0.1}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        // Auth passed (open mode) — NOT rejected as 401. Status may be 409
        // "dropped": no iPhone Mirroring window in the test env to deliver the
        // L3 tap to (issue #25 — input reports deliverability, not a blind
        // "ok"). This test is about the auth gate, so assert auth let it through.
        assert_ne!(resp.status(), StatusCode::UNAUTHORIZED);
    });
}

#[test]
fn agent_screenshot_unauthed_is_401() {
    block(async {
        // Auth still required before any screenshot attempt.
        let app = http::router(build_state(Some("hunter2")));
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/agent/screenshot")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    });
}

#[test]
fn agent_screenshot_authed_returns_503_or_png_depending_on_platform() {
    block(async {
        // Authed: on macOS with no Mirroring window → 503; on non-macOS stub → 503.
        // Either way the response is not 401 (auth passed) and not 200 (no window
        // in the test environment).
        let app = http::router(build_state(Some("hunter2")));
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/agent/screenshot")
                    .header(header::AUTHORIZATION, "Bearer hunter2")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        // 503 = Mirroring window not found (expected in CI / no real phone connected).
        // 502 would indicate an unexpected panic in spawn_blocking — fail loudly.
        assert!(
            resp.status() == StatusCode::SERVICE_UNAVAILABLE || resp.status() == StatusCode::OK,
            "expected 503 (no window) or 200 (window present), got {}",
            resp.status()
        );
    });
}

#[test]
fn agent_auth_accepts_non_ascii_password_bearer() {
    block(async {
        // Regression: a Chinese password made HeaderValue::to_str() fail → 401
        // on every agent request. The byte-based bearer check must accept it.
        let pw = "测试密码123";
        let app = http::router(build_state(Some(pw)));
        let hv = axum::http::HeaderValue::from_bytes(format!("Bearer {pw}").as_bytes()).unwrap();
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/agent/status")
                    .header(header::AUTHORIZATION, hv)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        // Wrong non-ASCII token → still 401.
        let bad = axum::http::HeaderValue::from_bytes("Bearer 错误密码".as_bytes()).unwrap();
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/agent/status")
                    .header(header::AUTHORIZATION, bad)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    });
}

// ── Rate limiter integration tests ───────────────────────────────────────────
//
// Each test builds its own fresh AppState so limiters don't bleed.

#[test]
fn login_sixth_wrong_password_returns_429() {
    block(async {
        // Each test has its own fresh state — limiters are isolated.
        let state = build_state(Some("hunter2"));
        let app = http::router(state);

        // 5 failures — each should return 401.
        for i in 0..5 {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/login")
                        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                        .body(Body::from("password=wrong"))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::UNAUTHORIZED,
                "attempt {i} should be 401"
            );
        }

        // 6th attempt should be 429.
        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/login")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from("password=wrong"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(resp.headers().get(header::RETRY_AFTER).unwrap(), "30");
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let html = String::from_utf8_lossy(&body);
        assert!(html.contains("尝试次数过多。为保护手机，请 30 秒后再试"));
        assert!(html.contains(r#"aria-invalid="true""#));
    });
}

#[test]
fn login_correct_after_four_failures_succeeds_and_resets() {
    block(async {
        let state = build_state(Some("hunter2"));
        let app = http::router(state);

        // 4 wrong attempts — below the lockout threshold.
        for _ in 0..4 {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/login")
                        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                        .body(Body::from("password=wrong"))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        }

        // Correct password should succeed (303 + Set-Cookie) and reset the counter.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/login")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from("password=hunter2"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::SEE_OTHER,
            "correct login should succeed"
        );
        assert!(
            resp.headers().get(header::SET_COOKIE).is_some(),
            "should set session cookie"
        );

        // After a success the counter is reset — a 5th wrong attempt should be 401
        // (not 429 — the lockout was lifted).
        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/login")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from("password=wrong"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::UNAUTHORIZED,
            "first wrong after reset should be 401"
        );
    });
}

#[test]
fn agent_bearer_failures_trigger_lockout() {
    block(async {
        let state = build_state(Some("hunter2"));
        let app = http::router(state);

        // 5 wrong bearer attempts → limiter fills up.
        for i in 0..5 {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/agent/input")
                        .header(header::AUTHORIZATION, "Bearer nope")
                        .body(Body::from(r#"{"type":"tap","x":0.5,"y":0.5}"#))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::UNAUTHORIZED,
                "agent attempt {i} should be 401"
            );
        }

        // 6th wrong agent request → 429.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/agent/input")
                    .header(header::AUTHORIZATION, "Bearer nope")
                    .body(Body::from(r#"{"type":"tap","x":0.5,"y":0.5}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);

        // Locked-out agent/status also returns 429.
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/agent/status")
                    .header(header::AUTHORIZATION, "Bearer nope")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
    });
}

#[test]
fn valid_agent_bearer_survives_login_lockout() {
    block(async {
        // Login guesses share the limiter, but a valid bearer must still work.
        let state = build_state(Some("hunter2"));
        let app = http::router(state);

        for _ in 0..5 {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/login")
                        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                        .body(Body::from("password=wrong"))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        }

        // A valid bearer resets the lockout even when login guesses filled it.
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/agent/status")
                    .header(header::AUTHORIZATION, "Bearer hunter2")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "valid credentials must survive another client's failed guesses"
        );
    });
}

// ── Dedicated agent_token tests (issue #7) ───────────────────────────────────

/// (a) When `agent_token` is set, a bearer matching it passes; a bearer matching
///     the (human) password is rejected.
#[test]
fn agent_token_set_accepts_token_rejects_password_as_bearer() {
    block(async {
        let state = build_state_with_agent_token(Some("human-pass"), Some("sk-agent-secret"));
        let app = http::router(state);

        // Bearer = agent token → 200.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/agent/status")
                    .header(header::AUTHORIZATION, "Bearer sk-agent-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "agent token should be accepted"
        );

        // Bearer = human password → 401 (password is no longer a valid bearer).
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/agent/status")
                    .header(header::AUTHORIZATION, "Bearer human-pass")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::UNAUTHORIZED,
            "password must not be accepted as bearer when agent_token is configured"
        );
    });
}

/// (b) When `agent_token` is NOT set, the password-as-bearer path still works
///     (backward-compatibility: existing behavior is unchanged).
#[test]
fn agent_token_unset_password_still_valid_bearer() {
    block(async {
        // No agent_token → falls back to password-as-bearer (original behavior).
        let state = build_state(Some("hunter2"));
        let app = http::router(state);

        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/agent/status")
                    .header(header::AUTHORIZATION, "Bearer hunter2")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "password-as-bearer must still work when no agent_token is configured"
        );
    });
}

/// (c) A wrong `agent_token` bearer must count toward the rate-limit lockout,
///     eventually returning 429.
#[test]
fn wrong_agent_token_counts_toward_rate_limit_lockout() {
    block(async {
        let state = build_state_with_agent_token(Some("human-pass"), Some("sk-agent-secret"));
        let app = http::router(state);

        // 5 wrong bearer attempts (wrong agent token) → each should be 401.
        for i in 0..5 {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/agent/status")
                        .header(header::AUTHORIZATION, "Bearer wrong-token")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::UNAUTHORIZED,
                "wrong agent token attempt {i} should be 401"
            );
        }

        // 6th attempt (wrong token again) should be 429 — locked out.
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/agent/status")
                    .header(header::AUTHORIZATION, "Bearer wrong-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::TOO_MANY_REQUESTS,
            "wrong agent_token failures must trigger rate-limit lockout"
        );
    });
}

#[test]
fn valid_dedicated_bearer_clears_lockout_and_preserves_owner() {
    block(async {
        let state = build_state_with_agent_token(Some("human-pass"), Some("agent-secret"));
        let app = http::router(state.clone());
        for _ in 0..5 {
            let resp = app.clone().oneshot(Request::builder()
                .uri("/agent/status")
                .header(header::AUTHORIZATION, "Bearer wrong")
                .body(Body::empty()).unwrap()).await.unwrap();
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        }
        assert!(state.auth_limiter.lock().unwrap().is_locked());
        // An authenticated mutation must retain its named owner during lockout.
        let resp = app.clone().oneshot(Request::builder()
            .method("POST").uri("/agent/hold")
            .header(header::AUTHORIZATION, "Bearer agent-secret")
            .header("x-phone-control", "1")
            .header("x-phone-owner", "legitimate-client")
            .body(Body::from(r#"{"secs":30}"#)).unwrap()).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let resp = app.clone().oneshot(Request::builder().uri("/agent/status")
            .header(header::AUTHORIZATION, "Bearer agent-secret")
            .body(Body::empty()).unwrap()).await.unwrap();
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["owner"], "legitimate-client", "{json}");
        assert!(!state.auth_limiter.lock().unwrap().is_locked());
        let resp = app.oneshot(Request::builder().uri("/agent/status")
            .header(header::AUTHORIZATION, "Bearer wrong")
            .body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "the failure streak resets");
    });
}

// ── Shortcuts RPC inbox (/agent/inbox) ───────────────────────────────────────

#[test]
fn bare_probes_without_a_credential_never_lock_the_daemon() {
    block(async {
        let app = http::router(build_state(Some("hunter2")));

        // Ten requests that present nothing at all: no cookie, no bearer. A
        // scanner or a health check must not be able to lock the real client out.
        for i in 0..10 {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/agent/input")
                        .header("x-phone-control", "1")
                        .body(Body::from(r#"{"type":"tap","x":0.5,"y":0.5}"#))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "bare probe {i}");
        }
        // The correct bearer still works: nothing above counted as a guess.
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/agent/status")
                    .header(header::AUTHORIZATION, "Bearer hunter2")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "a bare probe is not a failed guess");
    });
}

#[test]
fn a_minted_session_survives_a_bearer_lockout() {
    block(async {
        let app = http::router(build_state(Some("hunter2")));
        // Sign in first: /login is itself limiter-gated.
        let cookie = login_cookie(&app, "hunter2").await;

        for _ in 0..5 {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/agent/status")
                        .header(header::AUTHORIZATION, "Bearer nope")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        }
        // Wrong bearer guesses remain locked while existing cookie sessions work.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/agent/status")
                    .header(header::AUTHORIZATION, "Bearer nope")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
        // The session minted before the attack is not a guess: it keeps
        // working on the browser-or-bearer route…
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/agent/status")
                    .header(header::COOKIE, cookie.as_str())
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "cookie session on /agent/status while locked");
        // …and on a route gated by `agent_auth_refusal` (the iPhone app's path).
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/agent/tasks")
                    .header(header::COOKIE, cookie.as_str())
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_ne!(resp.status(), StatusCode::TOO_MANY_REQUESTS, "cookie session on /agent/tasks while locked");
        assert_ne!(resp.status(), StatusCode::UNAUTHORIZED, "cookie session on /agent/tasks while locked");
    });
}

#[test]
fn inbox_get_peeks_and_explicit_post_drain_is_atomic() {
    block(async {
        let app = http::router(build_state(Some("hunter2")));

        // Phone (shortcut) POSTs a result.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/agent/inbox")
                    .header("x-phone-control", "1")
                    .header(header::AUTHORIZATION, "Bearer hunter2")
                    .body(Body::from(r#"{"verb":"battery","level":0.87}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        // Plain GET is safe and repeatable: both reads see the same item.
        for _ in 0..2 {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/agent/inbox")
                        .header(header::AUTHORIZATION, "Bearer hunter2")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            let body = resp.into_body().collect().await.unwrap().to_bytes();
            let json = String::from_utf8_lossy(&body);
            assert!(json.contains("\"verb\":\"battery\""), "{json}");
            assert!(json.contains("\"level\":0.87"), "{json}");
            assert!(json.contains("\"received_at\""), "{json}");
        }

        // The explicit, authenticated + CSRF-protected POST atomically drains.
        let drained = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/agent/inbox/drain")
                    .header("x-phone-control", "1")
                    .header(header::AUTHORIZATION, "Bearer hunter2")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(drained.status(), StatusCode::OK);
        let body = drained.into_body().collect().await.unwrap().to_bytes();
        assert!(String::from_utf8_lossy(&body).contains("\"verb\":\"battery\""));

        let empty = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/agent/inbox/drain")
                    .header("x-phone-control", "1")
                    .header(header::AUTHORIZATION, "Bearer hunter2")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = empty.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(String::from_utf8_lossy(&body), r#"{"items":[]}"#);
    });
}

#[test]
fn inbox_mutations_require_auth() {
    block(async {
        let app = http::router(build_state(Some("hunter2")));
        for uri in ["/agent/inbox", "/agent/inbox/drain"] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(uri)
                        .header("x-phone-control", "1")
                        .body(Body::from("{}"))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "uri={uri}");
        }
    });
}

#[test]
fn inbox_peek_does_not_drain() {
    block(async {
        let app = http::router(build_state(Some("hunter2")));
        app.clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/agent/inbox")
                    .header("x-phone-control", "1")
                    .header(header::AUTHORIZATION, "Bearer hunter2")
                    .body(Body::from(r#"{"k":1}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        // peek twice — item must persist.
        for _ in 0..2 {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/agent/inbox?peek=1")
                        .header(header::AUTHORIZATION, "Bearer hunter2")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let body = resp.into_body().collect().await.unwrap().to_bytes();
            assert!(String::from_utf8_lossy(&body).contains("\"k\":1"));
        }
    });
}

// auto-update.sh decides "in use" from real activity, not from runner being up:
// status reports how long since the last agent request, and a status poll
// itself must not reset that clock.
#[test]
fn status_reports_idle_secs_since_the_last_agent_request() {
    block(async {
        let state = build_state_with_agent_token(None, Some("tok"));
        let app = http::router(state.clone());
        let status = || {
            Request::builder()
                .uri("/agent/status")
                .header("authorization", "Bearer tok")
                .body(Body::empty())
                .unwrap()
        };
        let read = |response: axum::response::Response| async move {
            let body = response.into_body().collect().await.unwrap().to_bytes();
            serde_json::from_slice::<serde_json::Value>(&body).unwrap()
        };

        let an_hour_ago = std::time::Instant::now()
            .checked_sub(std::time::Duration::from_secs(3_600))
            .unwrap();
        *state.last_activity.lock().unwrap() = an_hour_ago;
        let json = read(app.clone().oneshot(status()).await.unwrap()).await;
        assert!(json["idle_secs"].as_u64().unwrap() >= 3_600, "{json}");
        // Polling status is not activity.
        let json = read(app.clone().oneshot(status()).await.unwrap()).await;
        assert!(json["idle_secs"].as_u64().unwrap() >= 3_600, "{json}");

        let hold = Request::builder()
            .method("POST")
            .uri("/agent/hold")
            .header("authorization", "Bearer tok")
            .header("x-phone-control", "1")
            .header("content-type", "application/json")
            .body(Body::from(r#"{"secs":0}"#))
            .unwrap();
        assert_eq!(app.clone().oneshot(hold).await.unwrap().status(), StatusCode::OK);
        let json = read(app.clone().oneshot(status()).await.unwrap()).await;
        assert!(json["idle_secs"].as_u64().unwrap() < 60, "{json}");
    });
}

// Issue #72: two sessions drove the same phone at once. A client that names
// itself owns the phone for the lease window; everyone else hears who does.
#[test]
fn a_second_session_is_refused_while_the_first_owns_the_phone() {
    block(async {
    let state = build_state_with_agent_token(None, Some("tok"));
    let app = http::router(state.clone());
    let hold = |owner: Option<&str>, takeover: bool| {
        let mut req = Request::builder()
            .method("POST")
            .uri("/agent/hold")
            .header("authorization", "Bearer tok")
            .header("x-phone-control", "1")
            .header("content-type", "application/json");
        if let Some(owner) = owner {
            req = req.header("x-phone-owner", owner);
        }
        if takeover {
            req = req.header("x-phone-owner-takeover", "1");
        }
        req.body(Body::from(r#"{"secs":30}"#)).unwrap()
    };

    let first = app.clone().oneshot(hold(Some("bank-flow"), false)).await.unwrap();
    assert_eq!(first.status(), StatusCode::OK);

    let second = app.clone().oneshot(hold(Some("tester"), false)).await.unwrap();
    assert_eq!(second.status(), StatusCode::CONFLICT);
    let body = second.into_body().collect().await.unwrap().to_bytes();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["error"], "phone_owned");
    assert_eq!(json["owner"], "bank-flow");
    assert_eq!(json["outcome"], "not_sent");

    let anonymous = app.clone().oneshot(hold(None, false)).await.unwrap();
    assert_eq!(anonymous.status(), StatusCode::CONFLICT, "legacy clients are refused too");

    let status = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/agent/status")
                .header("authorization", "Bearer tok")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let body = status.into_body().collect().await.unwrap().to_bytes();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["owner"], "bank-flow");
    assert!(json["owner_lease_remaining_secs"].as_u64().unwrap() > 250);

    // The owner may hand the phone back; then anyone may take it.
    let release = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/agent/owner")
                .header("authorization", "Bearer tok")
                .header("x-phone-control", "1")
                .header("x-phone-owner", "bank-flow")
                .body(Body::from(r#"{"release":true}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(release.status(), StatusCode::OK);
    let third = app.clone().oneshot(hold(Some("tester"), false)).await.unwrap();
    assert_eq!(third.status(), StatusCode::OK);

    // An explicit takeover replaces a live lease.
    let taken = app.clone().oneshot(hold(Some("bank-flow"), true)).await.unwrap();
    assert_eq!(taken.status(), StatusCode::OK);
    let refused = app.oneshot(hold(Some("tester"), false)).await.unwrap();
    assert_eq!(refused.status(), StatusCode::CONFLICT);
    })
}


/// #69: an agent parsing `/agent/elements` with a strict JSON parser hit
/// `Invalid control character` on screens whose accessibility labels contain
/// line breaks (App Store search, Messages previews, WKWebViews). Python's
/// `json.loads(..., strict=False)` tolerates it; `jq`, Go and serde do not, and
/// the failure surfaced far downstream as `invalid_element_snapshot` because
/// the parse had already died upstream.
///
/// The whole response body goes through one `serde_json::to_string`, which
/// escapes U+0000-U+001F per RFC 8259. This test exists to keep it that way:
/// the moment any part of this body is assembled by hand with `format!`, the
/// property silently breaks again and only shows up on a real device screen.
#[test]
fn element_labels_with_control_characters_serialize_as_valid_json() {
    let label = format!("Line one\nLine two\tcol{}", '\u{0001}');
    let row = server::runner::ElementRow {
        kind: "StaticText".to_string(),
        label: label.clone(),
        rect: [0.0, 0.0, 10.0, 10.0],
        depth: 1,
        ..Default::default()
    };
    let body = serde_json::json!({ "elements": [row] });
    let text = serde_json::to_string(&body).expect("serializes");

    // No raw control character may survive into the wire format.
    assert!(
        !text.chars().any(|c| (c as u32) < 0x20),
        "raw control character in body: {text}"
    );
    assert!(text.contains(r"\n"), "newline must be escaped: {text}");
    assert!(text.contains(r"\t"), "tab must be escaped: {text}");
    assert!(text.contains(r"\u0001"), "control char must be escaped: {text}");

    // And it must round-trip through a strict parser back to the original.
    let parsed: serde_json::Value = serde_json::from_str(&text).expect("strict parse");
    assert_eq!(parsed["elements"][0]["label"], serde_json::json!(label));
}

// ── Installed-app inventory (/agent/apps, issue #76) ─────────────────────────

#[test]
fn agent_apps_requires_bearer_and_serves_a_cached_inventory_without_devicectl() {
    block(async {
        // A configured target whose inventory is already cached: the handler
        // must answer from the cache and never shell out to devicectl (which
        // would reach whatever phone this test machine has paired).
        let udid = "00008150-0000000000A7E576";
        let state = build_state(Some("hunter2"));
        let mut state = match Arc::try_unwrap(state) {
            Ok(state) => state,
            Err(_) => panic!("test state unexpectedly shared"),
        };
        state.device_udid = Some(udid.to_string());
        let app = http::router(Arc::new(state));
        server::apps::cache_put(
            udid,
            &serde_json::json!({
                "ok": true, "udid": udid, "source": "devicectl",
                "apps": [
                    {"bundle": "com.apple.Health", "version": "1.0", "system": true},
                    {"bundle": "com.tencent.xin", "version": "8.0.76", "system": false}
                ]
            }),
        );

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/agent/apps")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        // Read-only: bearer alone, no X-Phone-Control.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/agent/apps")
                    .header(header::AUTHORIZATION, "Bearer hunter2")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["ok"], true);
        assert_eq!(json["apps"].as_array().unwrap().len(), 2);

        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/agent/apps?bundle=com.tencent.xin")
                    .header(header::AUTHORIZATION, "Bearer hunter2")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let apps = json["apps"].as_array().unwrap();
        assert_eq!(apps.len(), 1);
        assert_eq!(apps[0]["version"], "8.0.76");
    });
}

// ---------------------------------------------------------------------------
// Scan-to-connect pairing
// ---------------------------------------------------------------------------

async fn body_json(resp: axum::response::Response) -> serde_json::Value {
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&body).unwrap()
}

fn cookie_pair(resp: &axum::response::Response) -> String {
    resp.headers()
        .get(header::SET_COOKIE)
        .expect("a session cookie")
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string()
}

async fn login_cookie(app: &axum::Router, password: &str) -> String {
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/login")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(format!("password={password}")))
                .unwrap(),
        )
        .await
        .unwrap();
    cookie_pair(&resp)
}

async fn new_pair_code(app: &axum::Router, cookie: &str) -> serde_json::Value {
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/pair/new")
                .header(header::HOST, "192.168.1.11:45432")
                .header(header::COOKIE, cookie)
                .header("x-phone-control", "1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    body_json(resp).await
}

fn code_of(pair: &serde_json::Value) -> String {
    pair["url"]
        .as_str()
        .unwrap()
        .split("c=")
        .nth(1)
        .unwrap()
        .to_string()
}

fn pair_json_request(body: serde_json::Value) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri("/pair")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

#[test]
fn pair_new_requires_a_session_and_the_control_header() {
    block(async {
        let app = http::router(build_state(Some("hunter2")));
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/pair/new")
                    .header("x-phone-control", "1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        let cookie = login_cookie(&app, "hunter2").await;
        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/pair/new")
                    .header(header::COOKIE, cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    });
}

#[test]
fn a_login_link_signs_this_mac_in_once_without_the_password_in_any_url() {
    block(async {
        let app = http::router(build_state(Some("hunter2")));
        let link_request = |bearer: &str| {
            Request::builder()
                .method("POST")
                .uri("/agent/login-link")
                .header(header::HOST, "127.0.0.1:45432")
                .header(header::AUTHORIZATION, format!("Bearer {bearer}"))
                .header("x-phone-control", "1")
                .body(Body::empty())
                .unwrap()
        };
        let resp = app.clone().oneshot(link_request("wrong")).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        let resp = app.clone().oneshot(link_request("hunter2")).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let link = body_json(resp).await;
        let url = link["url"].as_str().unwrap();
        assert!(url.starts_with("http://127.0.0.1:45432/pair?c="), "{url}");
        assert!(url.ends_with("&to=browser"), "{url}");
        assert!(!url.contains("hunter2"));
        let code = url
            .split("c=")
            .nth(1)
            .unwrap()
            .trim_end_matches("&to=browser")
            .to_string();

        // Opening it does not spend the code; the page submits itself.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(url.trim_start_matches("http://127.0.0.1:45432"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let html = String::from_utf8_lossy(&resp.into_body().collect().await.unwrap().to_bytes())
            .to_string();
        assert!(html.contains("document.forms[0].submit()"), "{html}");
        assert!(!html.contains("iphoneuse://"), "{html}");

        let submit = || {
            Request::builder()
                .method("POST")
                .uri("/pair")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(format!("c={code}")))
                .unwrap()
        };
        let resp = app.clone().oneshot(submit()).await.unwrap();
        assert!(resp.status().is_redirection(), "{}", resp.status());
        assert!(!cookie_pair(&resp).is_empty());
        let resp = app.oneshot(submit()).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    });
}

#[test]
fn pair_url_uses_the_address_the_browser_reached() {
    block(async {
        let app = http::router(build_state(Some("hunter2")));
        let cookie = login_cookie(&app, "hunter2").await;
        let pair = new_pair_code(&app, &cookie).await;
        let url = pair["url"].as_str().unwrap();
        assert!(
            url.starts_with("http://192.168.1.11:45432/pair?c="),
            "{url}"
        );
        assert_eq!(pair["hosts"][0], "192.168.1.11");
        assert_eq!(pair["expires_in_secs"], 300);
        assert!(pair["svg"].as_str().unwrap().contains("<svg"));
    });
}

#[test]
fn app_trades_a_code_once_for_a_session_and_a_device_token() {
    block(async {
        let app = http::router(build_state(Some("hunter2")));
        let cookie = login_cookie(&app, "hunter2").await;
        let code = code_of(&new_pair_code(&app, &cookie).await);

        // The landing page offers the app link without consuming the code.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/pair?c={code}"))
                    .header(header::HOST, "192.168.1.11:45432")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let html = String::from_utf8_lossy(&resp.into_body().collect().await.unwrap().to_bytes())
            .to_string();
        assert!(
            html.contains(&format!(
                "iphoneuse://pair?u=http%3A%2F%2F192.168.1.11%3A45432&amp;c={code}"
            )),
            "{html}"
        );

        let resp = app
            .clone()
            .oneshot(pair_json_request(serde_json::json!({"code": code})))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let session = cookie_pair(&resp);
        let token = body_json(resp).await["device_token"]
            .as_str()
            .unwrap()
            .to_string();

        // The new session opens the control page.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/phone")
                    .header(header::COOKIE, session)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        // Single use.
        let resp = app
            .clone()
            .oneshot(pair_json_request(serde_json::json!({"code": code})))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        // The device token renews the session, and is not itself a cookie.
        let resp = app
            .clone()
            .oneshot(pair_json_request(
                serde_json::json!({"device_token": token}),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(cookie_pair(&resp).starts_with("phone_session="));
        // Renewal slides: a fresh device token comes back, so a paired phone
        // that keeps connecting never has to be paired again.
        let fresh = body_json(resp).await["device_token"].as_str().unwrap_or_default().to_string();
        assert!(!fresh.is_empty(), "renewal must return a fresh device token");
        let resp = app
            .clone()
            .oneshot(pair_json_request(serde_json::json!({"device_token": fresh})))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "the renewed token works");
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/phone")
                    .header(header::COOKIE, format!("phone_session={token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    });
}

#[test]
fn pairing_answers_carry_the_lan_addresses() {
    block(async {
        let app = http::router(build_state(Some("hunter2")));
        let cookie = login_cookie(&app, "hunter2").await;
        let code = code_of(&new_pair_code(&app, &cookie).await);
        let with_host = |body: serde_json::Value| {
            let mut req = pair_json_request(body);
            req.headers_mut()
                .insert(header::HOST, "192.168.1.11:45432".parse().unwrap());
            req
        };
        let resp = app
            .clone()
            .oneshot(with_host(serde_json::json!({"code": code})))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        let urls = body["lan_urls"].as_array().expect("lan_urls array");
        assert!(
            urls.iter().all(|u| u
                .as_str()
                .is_some_and(|u| u.starts_with("http://") && u.ends_with(":45432"))),
            "{body}"
        );
        let token = body["device_token"].as_str().unwrap().to_string();
        let lan_key = body["lan_key"].as_str().expect("lan_key").to_string();

        // A LAN address proves it is this daemon without any credential.
        let nonce = "0123456789abcdef0123456789abcdef";
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/pair/probe?n={nonce}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let key =
            base64::Engine::decode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, &lan_key)
                .unwrap();
        assert_eq!(
            body_json(resp).await["proof"],
            server::core_crate::auth::sign(&key, nonce),
            "the proof is the nonce signed with the lan_key the app got"
        );
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/pair/probe?n=short")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        // A renewal refreshes them too: the Mac's address may have changed.
        let resp = app
            .oneshot(with_host(serde_json::json!({"device_token": token})))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(body_json(resp).await["lan_urls"].is_array());
    });
}

#[test]
fn browser_form_trades_a_code_for_a_session() {
    block(async {
        let app = http::router(build_state(Some("hunter2")));
        let cookie = login_cookie(&app, "hunter2").await;
        let code = code_of(&new_pair_code(&app, &cookie).await);
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/pair")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(format!("c={code}")))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert_eq!(resp.headers()[header::LOCATION], "/phone");
        assert!(cookie_pair(&resp).starts_with("phone_session="));

        let resp = app
            .oneshot(
                Request::builder()
                    .uri(format!("/pair?c={code}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::GONE,
            "a used code's page says so"
        );
    });
}

#[test]
fn changing_the_password_revokes_device_tokens() {
    block(async {
        let app = http::router(build_state(Some("hunter2")));
        let cookie = login_cookie(&app, "hunter2").await;
        let code = code_of(&new_pair_code(&app, &cookie).await);
        let resp = app
            .oneshot(pair_json_request(serde_json::json!({"code": code})))
            .await
            .unwrap();
        let token = body_json(resp).await["device_token"]
            .as_str()
            .unwrap()
            .to_string();

        let other = http::router(build_state(Some("changed")));
        let resp = other
            .oneshot(pair_json_request(
                serde_json::json!({"device_token": token}),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(body_json(resp).await["error"], "device_token_invalid");
    });
}

#[test]
fn loopback_only_daemon_refuses_to_pair() {
    block(async {
        let state = build_state(None);
        let mut state = match Arc::try_unwrap(state) {
            Ok(state) => state,
            Err(_) => panic!("test state unexpectedly shared"),
        };
        state.pairing = Arc::new(server::pairing::Pairing::new(false));
        let app = http::router(Arc::new(state));
        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/pair/new")
                    .header("x-phone-control", "1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        assert_eq!(body_json(resp).await["error"], "loopback_only");
    });
}

#[test]
fn agent_answers_carry_runner_timing_in_body_and_server_timing() {
    block(async {
        // Answer whatever /agent/elements asks runner; the source read is slow on
        // purpose so it stands out in the breakdown. The server thread is left
        // waiting for requests that never come and ends with the process.
        let (base, _server) = mock_runner_at_most(16, move |request, _| {
            if request.contains("/source") {
                Some((
                    std::time::Duration::from_millis(50),
                    r#"{"value":{"type":"XCUIElementTypeApplication","children":[{"type":"XCUIElementTypeButton","label":"OK","rect":{"x":10,"y":10,"width":60,"height":44}}]}}"#.to_string(),
                ))
            } else if request.contains("/window/size") {
                Some((
                    std::time::Duration::ZERO,
                    r#"{"value":{"width":390,"height":844}}"#.to_string(),
                ))
            } else if request.starts_with("POST ") && request.contains("/session ") {
                Some((
                    std::time::Duration::ZERO,
                    r#"{"value":{"sessionId":"s1","capabilities":{}},"sessionId":"s1"}"#
                        .to_string(),
                ))
            } else {
                Some((std::time::Duration::ZERO, r#"{"value":null}"#.to_string()))
            }
        });
        let app = http::router(build_state_with_runner(&base));
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/agent/elements")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let server_timing = response
            .headers()
            .get("server-timing")
            .expect("Server-Timing header")
            .to_str()
            .unwrap()
            .to_string();
        assert!(server_timing.starts_with("total;dur="), "{server_timing}");
        assert!(
            server_timing.contains("runner-get-source;dur="),
            "{server_timing}"
        );
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let timing = &json["timing"];
        let source = timing["runner"]
            .as_array()
            .unwrap()
            .iter()
            .find(|call| call["call"] == "GET /source")
            .unwrap_or_else(|| panic!("no source call in {timing}"));
        assert!(source["ms"].as_u64().unwrap() >= 50, "{timing}");
        assert!(source["bytes"].as_u64().unwrap() > 0, "{timing}");
        assert!(timing["total_ms"].as_u64().unwrap() >= timing["runner_ms"].as_u64().unwrap());
    });
}

// ---------------------------------------------------------------------------
// Snapshot-bound taps when several live elements share the row's locator
// ---------------------------------------------------------------------------

/// Two `关闭` buttons; runner's label lookup returns `ids`. `rects` answers
/// `element/:id/rect` (None = runner fails that read). Taps snapshot row
/// `element` and returns (status, json, clicked element ids).
fn tap_with_duplicate_labels(
    ids: &'static [&'static str],
    rects: fn(&str) -> Option<&'static str>,
    element: usize,
) -> (StatusCode, serde_json::Value, Vec<String>) {
    block(async move {
        let clicked = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen = clicked.clone();
        let source = r#"{"value":{"type":"XCUIElementTypeApplication","children":[{"type":"XCUIElementTypeButton","label":"关闭","rect":{"x":24,"y":66,"width":36,"height":36},"children":[]},{"type":"XCUIElementTypeButton","label":"关闭","rect":{"x":300,"y":700,"width":60,"height":44},"children":[]}]}}"#;
        let (base, _server) = mock_runner_at_most(32, move |request, _| {
            let ok = |body: String| Some((std::time::Duration::ZERO, body));
            if request.starts_with("POST /session ") {
                ok(r#"{"value":{"sessionId":"SESSION"}}"#.to_string())
            } else if request.contains("/source?format=json") {
                ok(source.to_string())
            } else if request.contains("/window/size") {
                ok(r#"{"value":{"width":390,"height":844}}"#.to_string())
            } else if request.contains("/alert/") {
                ok(r#"{"value":{"error":"no such alert","message":"no alert"}}"#.to_string())
            } else if request.contains("/elements") {
                let list: Vec<String> = ids
                    .iter()
                    .map(|id| format!(r#"{{"ELEMENT":"{id}"}}"#))
                    .collect();
                ok(format!(r#"{{"value":[{}]}}"#, list.join(",")))
            } else if let Some(id) = request
                .split("/element/")
                .nth(1)
                .and_then(|rest| rest.strip_suffix_owned("/rect"))
            {
                match rects(&id) {
                    Some(rect) => ok(format!(r#"{{"value":{rect}}}"#)),
                    None => ok(
                        r#"{"value":{"error":"unknown error","message":"no frame"}}"#.to_string(),
                    ),
                }
            } else if let Some(id) = request
                .split("/element/")
                .nth(1)
                .and_then(|rest| rest.split("/click").next())
            {
                seen.lock().unwrap().push(id.to_string());
                ok(r#"{"value":null}"#.to_string())
            } else {
                ok(r#"{"value":null}"#.to_string())
            }
        });
        let app = http::router(build_state_with_runner(&base));
        let elements = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/agent/elements")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = elements.into_body().collect().await.unwrap().to_bytes();
        let snapshot = serde_json::from_slice::<serde_json::Value>(&body).unwrap()["snapshot"]
            .as_str()
            .unwrap()
            .to_string();
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/control")
                    .header("x-phone-control", "1")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({"type":"tap","element":element,"snapshot":snapshot,"ttl_ms":2000})
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let json = serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null);
        let clicked = clicked.lock().unwrap().clone();
        (status, json, clicked)
    })
}

trait StripSuffixOwned {
    fn strip_suffix_owned(&self, suffix: &str) -> Option<String>;
}
impl StripSuffixOwned for str {
    /// `"ID/rect HTTP/1.1..."` → `"ID"` when the path ends in `/rect`.
    fn strip_suffix_owned(&self, suffix: &str) -> Option<String> {
        let path = self.split_whitespace().next()?;
        path.strip_suffix(suffix).map(str::to_string)
    }
}

#[test]
fn snapshot_tap_picks_the_duplicate_whose_frame_matches_the_row() {
    let (status, json, clicked) = tap_with_duplicate_labels(
        &["TOP", "BOTTOM"],
        |id| match id {
            "TOP" => Some(r#"{"x":24,"y":66,"width":36,"height":36}"#),
            "BOTTOM" => Some(r#"{"x":300,"y":700,"width":60,"height":44}"#),
            _ => None,
        },
        1,
    );
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(clicked, vec!["BOTTOM".to_string()]);
}

#[test]
fn snapshot_tap_falls_back_to_document_order_when_frames_are_unreadable() {
    let (status, json, clicked) = tap_with_duplicate_labels(&["FIRST", "SECOND"], |_| None, 0);
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(clicked, vec!["FIRST".to_string()]);
}

#[test]
fn snapshot_tap_ignores_a_frame_match_when_another_frame_is_unreadable() {
    // TOP's frame matches row 0, BOTTOM's cannot be read; three live matches
    // against two snapshot rows also rule out document order. Nothing is sure.
    let (status, json, clicked) = tap_with_duplicate_labels(
        &["TOP", "BOTTOM", "EXTRA"],
        |id| match id {
            "TOP" => Some(r#"{"x":24,"y":66,"width":36,"height":36}"#),
            _ => None,
        },
        0,
    );
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{json}");
    assert!(clicked.is_empty());
}

#[test]
fn snapshot_tap_still_refuses_when_nothing_decides() {
    // runner sees three matches, the snapshot two, and no frame can be read.
    let (status, json, clicked) = tap_with_duplicate_labels(&["A", "B", "C"], |_| None, 1);
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{json}");
    assert_eq!(json["error"], "ambiguous_element_label");
    assert_eq!(json["outcome"], "not_sent");
    assert!(clicked.is_empty());
}

// ---------------------------------------------------------------------------
// Screens the app hides from capture
// ---------------------------------------------------------------------------

/// GET /agent/screenshot against a runner whose capture is a flat white screen
/// and whose tree is `source`. Returns (status, redacted header, png bytes).
fn screenshot_of_blank_capture(
    source: &'static str,
    uri: &'static str,
) -> (StatusCode, Option<String>, Vec<u8>) {
    use base64::Engine as _;
    let blank = server::redaction::encode_png(&server::redaction::Image {
        width: 390,
        height: 844,
        rgba: vec![255; 390 * 844 * 4],
    })
    .unwrap();
    let encoded = base64::engine::general_purpose::STANDARD.encode(&blank);
    block(async move {
        let (base, _server) = mock_runner_at_most(16, move |request, _| {
            let ok = |body: String| Some((std::time::Duration::ZERO, body));
            if request.starts_with("POST /session ") {
                ok(r#"{"value":{"sessionId":"SESSION"}}"#.to_string())
            } else if request.contains("/screenshot") {
                ok(format!(r#"{{"value":"{encoded}"}}"#))
            } else if request.contains("/source?format=json") {
                ok(source.to_string())
            } else if request.contains("/window/size") {
                ok(r#"{"value":{"width":390,"height":844}}"#.to_string())
            } else {
                ok(r#"{"value":{"error":"no such alert","message":"no alert"}}"#.to_string())
            }
        });
        let app = http::router(build_state_with_runner(&base));
        let response = app
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let redacted = response
            .headers()
            .get("x-capture-redacted")
            .map(|v| v.to_str().unwrap().to_string());
        let body = response
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec();
        (status, redacted, body)
    })
}

const PROTECTED_SOURCE: &str = r#"{"value":{"type":"XCUIElementTypeApplication","label":"PayPay","rect":{"x":0,"y":0,"width":390,"height":844},"children":[{"type":"XCUIElementTypeStaticText","label":"残高","rect":{"x":20,"y":120,"width":100,"height":24}},{"type":"XCUIElementTypeButton","label":"支払う","rect":{"x":20,"y":200,"width":160,"height":44}},{"type":"XCUIElementTypeButton","label":"チャージ","rect":{"x":200,"y":200,"width":160,"height":44}}]}}"#;

#[test]
fn a_capture_the_app_blanked_comes_back_as_a_labelled_wireframe() {
    let (status, redacted, png) =
        screenshot_of_blank_capture(PROTECTED_SOURCE, "/agent/screenshot");
    assert_eq!(status, StatusCode::OK);
    assert_eq!(redacted.as_deref(), Some("1"));
    let image = server::redaction::decode_png(&png).unwrap();
    assert!(
        !server::redaction::content_band_is_blank(&image),
        "the wireframe must draw over the blank band"
    );
}

#[test]
fn raw_returns_the_blank_capture_untouched() {
    let (status, redacted, png) =
        screenshot_of_blank_capture(PROTECTED_SOURCE, "/agent/screenshot?raw=1");
    assert_eq!(status, StatusCode::OK);
    assert_eq!(redacted, None);
    let image = server::redaction::decode_png(&png).unwrap();
    assert!(server::redaction::content_band_is_blank(&image));
}

#[test]
fn a_genuinely_empty_screen_is_not_called_redacted() {
    let empty = r#"{"value":{"type":"XCUIElementTypeApplication","label":"Notes","rect":{"x":0,"y":0,"width":390,"height":844},"children":[]}}"#;
    let (status, redacted, _) = screenshot_of_blank_capture(empty, "/agent/screenshot");
    assert_eq!(status, StatusCode::OK);
    assert_eq!(redacted, None);
}

#[test]
fn max_side_shrinks_the_capture_and_the_wireframe() {
    let empty = r#"{"value":{"type":"XCUIElementTypeApplication","label":"Notes","rect":{"x":0,"y":0,"width":390,"height":844},"children":[]}}"#;
    let (status, _, png) = screenshot_of_blank_capture(empty, "/agent/screenshot?max_side=422");
    assert_eq!(status, StatusCode::OK);
    let image = server::redaction::decode_png(&png).unwrap();
    assert_eq!((image.width, image.height), (195, 422));

    let (status, redacted, png) =
        screenshot_of_blank_capture(PROTECTED_SOURCE, "/agent/screenshot?max_side=422");
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        redacted.as_deref(),
        Some("1"),
        "still flagged after shrinking"
    );
    let image = server::redaction::decode_png(&png).unwrap();
    assert_eq!(image.height, 422);

    // `raw` is runner's capture untouched, size included.
    let (_, _, png) = screenshot_of_blank_capture(empty, "/agent/screenshot?raw=1&max_side=422");
    let image = server::redaction::decode_png(&png).unwrap();
    assert_eq!((image.width, image.height), (390, 844));

    // Already smaller than asked: left alone.
    let (_, _, png) = screenshot_of_blank_capture(empty, "/agent/screenshot?max_side=2000");
    let image = server::redaction::decode_png(&png).unwrap();
    assert_eq!((image.width, image.height), (390, 844));
}

// ---------------------------------------------------------------------------
// Label taps narrowed by kind, occlusion refusal, set_value read-back
// ---------------------------------------------------------------------------

/// POST `body` to /control against a runner whose tree is `source`; `value_now`
/// answers element value reads. Returns (status, json, runner request lines).
fn control_against(
    source: &'static str,
    value_now: &'static str,
    with_snapshot: bool,
    body: serde_json::Value,
) -> (StatusCode, serde_json::Value, Vec<String>) {
    control_against_clear(source, value_now, with_snapshot, body, false)
}

fn control_against_clear(
    source: &'static str,
    value_now: &'static str,
    with_snapshot: bool,
    body: serde_json::Value,
    fail_clear: bool,
) -> (StatusCode, serde_json::Value, Vec<String>) {
    control_against_at(source, value_now, with_snapshot, body, fail_clear, false)
}

/// As [`control_against_clear`]; `batch` sends the action as the only step
/// of `POST /agent/actions` instead of `/control`.
fn control_against_at(
    source: &'static str,
    value_now: &'static str,
    with_snapshot: bool,
    body: serde_json::Value,
    fail_clear: bool,
    batch: bool,
) -> (StatusCode, serde_json::Value, Vec<String>) {
    block(async move {
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let log = seen.clone();
        // "before|after": the field reads `before` until keys were typed.
        let (value_before_keys, value_after_keys) =
            value_now.split_once('|').unwrap_or((value_now, value_now));
        let (base, _server) = mock_runner_at_most(64, move |request, _| {
            let line = request.lines().next().unwrap_or("").to_string();
            log.lock().unwrap().push(line.clone());
            let keys_typed = log
                .lock()
                .unwrap()
                .iter()
                .any(|line| line.starts_with("POST") && line.contains("/wda/keys "));
            let value_now = if keys_typed { value_after_keys } else { value_before_keys };
            let ok = |body: String| Some((std::time::Duration::ZERO, body));
            if request.starts_with("POST /session ") {
                ok(r#"{"value":{"sessionId":"SESSION"}}"#.to_string())
            } else if request.contains("/source?format=json") {
                ok(source.to_string())
            } else if request.contains("/window/size") {
                ok(r#"{"value":{"width":390,"height":844}}"#.to_string())
            } else if request.contains("/alert/") {
                ok(r#"{"value":{"error":"no such alert","message":"no alert"}}"#.to_string())
            } else if line.starts_with("POST") && line.contains("/elements") {
                ok(r#"{"value":[{"ELEMENT":"FIELD"}]}"#.to_string())
            } else if source == ONE_TEXT_FIELD && line.starts_with("GET") && line.contains("/element/FIELD/rect ") {
                ok(r#"{"value":{"x":20,"y":700,"width":300,"height":40}}"#.to_string())
            } else if fail_clear && line.starts_with("POST") && line.contains("/clear ") {
                let body = r#"{"value":{"error":"unknown error","message":"clear interrupted; outcome unknown"}}"#;
                ok(format!("HTTP/1.1 500 Internal Server Error\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()))
            } else if line.starts_with("GET") && line.contains("/attribute/value") {
                ok(format!(r#"{{"value":"{value_now}"}}"#))
            } else {
                ok(r#"{"value":null}"#.to_string())
            }
        });
        let app = http::router(build_state_with_runner(&base));
        let mut body = body;
        if with_snapshot {
            let elements = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/agent/elements")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let raw = elements.into_body().collect().await.unwrap().to_bytes();
            let snapshot =
                serde_json::from_slice::<serde_json::Value>(&raw).unwrap()["snapshot"].clone();
            body["snapshot"] = snapshot;
        }
        let (uri, body) = if batch {
            ("/agent/actions", serde_json::json!({"steps":[{"kind":"action","action":body}]}))
        } else {
            ("/control", body)
        };
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(uri)
                    .header("x-phone-control", "1")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let raw = response.into_body().collect().await.unwrap().to_bytes();
        let json = serde_json::from_slice(&raw).unwrap_or(serde_json::Value::Null);
        let lines = seen.lock().unwrap().clone();
        (status, json, lines)
    })
}

const SAME_LABEL_BUTTON_AND_TEXT: &str = r#"{"value":{"type":"XCUIElementTypeApplication","label":"Card","rect":{"x":0,"y":0,"width":390,"height":844},"children":[{"type":"XCUIElementTypeStaticText","label":"カード番号を見る","rect":{"x":20,"y":200,"width":200,"height":20}},{"type":"XCUIElementTypeButton","label":"カード番号を見る","rect":{"x":20,"y":400,"width":200,"height":44}}]}}"#;

#[test]
fn a_label_tap_narrowed_by_kind_taps_the_one_match() {
    let (status, json, lines) = control_against(
        SAME_LABEL_BUTTON_AND_TEXT,
        "",
        false,
        serde_json::json!({"type":"tap","label":"カード番号を見る","kind":"Button","ttl_ms":2000}),
    );
    assert_eq!(status, StatusCode::OK, "{json}");
    assert!(
        lines.iter().any(|l| l.contains("/actions")),
        "a tap was dispatched: {lines:?}"
    );
}

#[test]
fn a_label_tap_without_kind_still_reports_both_matches() {
    let (status, json, lines) = control_against(
        SAME_LABEL_BUTTON_AND_TEXT,
        "",
        false,
        serde_json::json!({"type":"tap","label":"カード番号を見る","ttl_ms":2000}),
    );
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{json}");
    assert_eq!(json["error"], "ambiguous_element_label");
    assert!(!lines.iter().any(|l| l.contains("/actions")));
}

#[test]
fn a_label_tap_under_a_fixed_header_is_refused_unless_allowed() {
    let source = r#"{"value":{"type":"XCUIElementTypeApplication","label":"Rakuten","rect":{"x":0,"y":0,"width":390,"height":844},"children":[{"type":"XCUIElementTypeOther","rect":{"x":0,"y":50,"width":390,"height":60},"children":[{"type":"XCUIElementTypeButton","label":"ポイント","rect":{"x":150,"y":70,"width":120,"height":40}}]},{"type":"XCUIElementTypeTable","rect":{"x":0,"y":50,"width":390,"height":790},"children":[{"type":"XCUIElementTypeCell","label":"Apple Pay","rect":{"x":0,"y":66,"width":390,"height":44}}]}]}}"#;
    let source: &'static str = Box::leak(source.to_string().into_boxed_str());
    let (status, json, lines) = control_against(
        source,
        "",
        false,
        serde_json::json!({"type":"tap","label":"Apple Pay","ttl_ms":2000}),
    );
    assert_eq!(status, StatusCode::CONFLICT, "{json}");
    assert_eq!(json["error"], "element_occluded");
    assert_eq!(json["outcome"], "not_sent");
    assert!(!lines.iter().any(|l| l.contains("/actions")));

    let (status, json, _) = control_against(
        source,
        "",
        false,
        serde_json::json!({"type":"tap","label":"Apple Pay","allow_occluded":true,"ttl_ms":2000}),
    );
    assert_eq!(status, StatusCode::OK, "{json}");
}

const ONE_TEXT_FIELD: &str = r#"{"value":{"type":"XCUIElementTypeApplication","label":"PayPay","rect":{"x":0,"y":0,"width":390,"height":844},"children":[{"type":"XCUIElementTypeTextField","label":"メッセージ","rect":{"x":20,"y":700,"width":300,"height":40}}]}}"#;

#[test]
fn set_value_stops_after_clear_failure_without_writing_replacement() {
    let (status, json, lines) = control_against_clear(
        ONE_TEXT_FIELD,
        "old content",
        true,
        serde_json::json!({"type":"set_value","element":1,"value":"replacement","ttl_ms":2000}),
        true,
    );
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{json}");
    assert_eq!(json["retry_safe"], false, "{json}; requests={lines:?}");
    assert_eq!(
        lines
            .iter()
            .filter(|line| line.starts_with("POST") && line.contains("/clear "))
            .count(),
        1
    );
    assert!(
        !lines.iter().any(|line| line.starts_with("POST")
            && (line.contains("/value ") || line.contains("/wda/keys "))),
        "{lines:?}"
    );
}
#[test]
fn set_value_that_does_not_stick_is_reported_not_applied() {
    let (status, json, lines) = control_against(
        ONE_TEXT_FIELD,
        "",
        true,
        serde_json::json!({"type":"set_value","element":1,"value":"こんにちは","ttl_ms":2000}),
    );
    assert_eq!(status, StatusCode::CONFLICT, "{json}; requests={lines:?}");
    assert_eq!(json["error"], "value_not_applied");
    assert_eq!(json["outcome"], "no_effect");
}

#[test]
fn set_value_that_reads_back_formatted_is_applied() {
    let (status, json, lines) = control_against(
        ONE_TEXT_FIELD,
        "090-1234-5678",
        true,
        serde_json::json!({"type":"set_value","element":1,"value":"09012345678","ttl_ms":2000}),
    );
    assert_eq!(status, StatusCode::OK, "{json}; requests={lines:?}");
}

const ONE_WEB_PASSWORD_FIELD: &str = r#"{"value":{"type":"XCUIElementTypeApplication","label":"Shop","rect":{"x":0,"y":0,"width":390,"height":844},"children":[{"type":"XCUIElementTypeWebView","label":"WebView","rect":{"x":0,"y":0,"width":390,"height":844},"children":[{"type":"XCUIElementTypeSecureTextField","label":"Password","placeholderValue":"Password","value":"Password","rect":{"x":8,"y":215,"width":240,"height":34}}]}]}}"#;

#[test]
fn set_value_on_a_password_field_that_stays_empty_is_not_applied() {
    // Issue #449: a web view's password field acknowledged the write and
    // still showed its placeholder; ok:true came back. Now the keyboard
    // fallback runs, and a field that is still empty answers 409.
    for empty in ["Password", ""] {
        let (status, json, lines) = control_against(
            ONE_WEB_PASSWORD_FIELD,
            empty,
            true,
            serde_json::json!({"type":"set_value","element":2,"value":"s3cr.t","ttl_ms":2000}),
        );
        assert_eq!(status, StatusCode::CONFLICT, "{json}; requests={lines:?}");
        assert_eq!(json["error"], "value_not_applied");
        assert_eq!(json["outcome"], "no_effect");
        assert!(
            json["hint"].as_str().is_some_and(|hint| hint.contains("still empty")),
            "{json}"
        );
        assert!(
            lines.iter().any(|line| line.starts_with("POST") && line.contains("/wda/keys ")),
            "the keyboard fallback ran: {lines:?}"
        );
        assert!(!json.to_string().contains("s3cr.t"), "{json}");
    }
}

#[test]
fn set_value_on_a_password_field_falls_back_to_typing_after_a_tap() {
    // The direct write leaves the web field empty; typing into it after a
    // tap fills it, and that is a success.
    let (status, json, lines) = control_against(
        ONE_WEB_PASSWORD_FIELD,
        "Password|••••••••",
        true,
        serde_json::json!({"type":"set_value","element":2,"value":"s3cr.t","ttl_ms":2000}),
    );
    assert_eq!(status, StatusCode::OK, "{json}; requests={lines:?}");
    let keys = lines.iter().position(|line| line.starts_with("POST") && line.contains("/wda/keys "));
    let tap = lines.iter().position(|line| line.starts_with("POST") && line.contains("/actions "));
    assert!(tap.is_some() && keys.is_some() && tap < keys, "tap, then type: {lines:?}");
    assert!(
        !lines[keys.unwrap()..].iter().any(|line| line.contains("/clear ")),
        "a filled field is not cleared again: {lines:?}"
    );
}

#[test]
fn set_value_with_refuse_secure_never_writes_a_password_field() {
    // MCP's phone_run_steps set_value (#471) keeps passwords on phone_login
    // and the private hold: the daemon refuses before clearing or typing.
    for batch in [false, true] {
        let (status, json, lines) = control_against_at(
            ONE_WEB_PASSWORD_FIELD,
            "",
            true,
            serde_json::json!({"type":"set_value","element":2,"value":"s3cr.t","refuse_secure":true,"ttl_ms":2000}),
            false,
            batch,
        );
        assert_eq!(status, StatusCode::CONFLICT, "batch={batch} {json}; requests={lines:?}");
        let refusal = if batch { &json["failed_step"]["error"] } else { &json["error"] };
        assert!(json.to_string().contains("secure_field_use_phone_login"), "batch={batch} {json}");
        if !batch {
            assert_eq!(refusal, "secure_field_use_phone_login");
            assert_eq!(json["outcome"], "not_sent");
        }
        assert_eq!(json["retry_safe"], true, "batch={batch} {json}");
        assert!(
            !lines.iter().any(|line| line.starts_with("POST")
                && (line.contains("/clear ") || line.contains("/value ") || line.contains("/wda/keys ") || line.contains("/actions "))),
            "nothing reached the field: {lines:?}"
        );
        assert!(!json.to_string().contains("s3cr.t"), "{json}");
    }
}

#[test]
fn set_value_with_refuse_secure_still_writes_an_ordinary_field() {
    for batch in [false, true] {
        let (status, json, lines) = control_against_at(
            ONE_TEXT_FIELD,
            "090-1234-5678",
            true,
            serde_json::json!({"type":"set_value","element":1,"value":"09012345678","refuse_secure":true,"ttl_ms":2000}),
            false,
            batch,
        );
        assert_eq!(status, StatusCode::OK, "batch={batch} {json}; requests={lines:?}");
    }
}

#[test]
fn set_value_on_a_password_field_that_shows_dots_is_applied() {
    // A web view shows a fixed eight dots for any length (simulator, iOS
    // 27.2), so the dots prove the field is filled, not its length.
    let (status, json, lines) = control_against(
        ONE_WEB_PASSWORD_FIELD,
        "••••••••",
        true,
        serde_json::json!({"type":"set_value","element":2,"value":"s3cr.t","ttl_ms":2000}),
    );
    assert_eq!(status, StatusCode::OK, "{json}; requests={lines:?}");
    assert!(
        lines.iter().any(|line| line.starts_with("GET") && line.contains("/attribute/value")),
        "the field was read back: {lines:?}"
    );
    assert!(
        !lines.iter().any(|line| line.contains("/wda/keys ")),
        "no fallback once the field is filled: {lines:?}"
    );
}

#[test]
fn a_guessed_action_name_answers_with_the_real_request_shape() {
    let (status, json, lines) = control_against(
        ONE_TEXT_FIELD,
        "",
        false,
        serde_json::json!({"type":"scroll_into_view","element":1,"snapshot":"x","ttl_ms":2000}),
    );
    assert_eq!(status, StatusCode::BAD_REQUEST, "{json}");
    assert_eq!(json["error"], "invalid_action");
    assert!(
        json["hint"].as_str().unwrap().contains("scroll_to_visible"),
        "{json}"
    );
    assert!(!lines.iter().any(|l| l.contains("/actions")));
}

// ---------------------------------------------------------------------------
// Snapshot-bound taps reuse the tree the caller just read
// ---------------------------------------------------------------------------

/// Read /agent/elements, optionally send `between` to /control, then tap
/// snapshot row 1 (the 发送 button). `rect` answers the live frame check.
/// Returns (status, json, GET /source count, clicked ids).
fn tap_after_read(
    rect: &'static str,
    between: Option<serde_json::Value>,
) -> (StatusCode, serde_json::Value, usize, Vec<String>) {
    tap_after_read_with(rect, between, None)
}

/// [`tap_after_read`] with any tap body instead of the snapshot tap.
fn tap_after_read_with(
    rect: &'static str,
    between: Option<serde_json::Value>,
    tap: Option<serde_json::Value>,
) -> (StatusCode, serde_json::Value, usize, Vec<String>) {
    block(async move {
        let log = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen = log.clone();
        let source = r#"{"value":{"type":"XCUIElementTypeApplication","label":"Chat","rect":{"x":0,"y":0,"width":390,"height":844},"children":[{"type":"XCUIElementTypeButton","label":"发送","rect":{"x":300,"y":700,"width":60,"height":44}}]}}"#;
        let (base, _server) = mock_runner_at_most(64, move |request, _| {
            let line = request.lines().next().unwrap_or("").to_string();
            seen.lock().unwrap().push(line.clone());
            let ok = |body: String| Some((std::time::Duration::ZERO, body));
            if request.starts_with("POST /session ") {
                ok(r#"{"value":{"sessionId":"SESSION"}}"#.to_string())
            } else if line.contains("/source") {
                ok(source.to_string())
            } else if line.contains("/window/size") {
                ok(r#"{"value":{"width":390,"height":844}}"#.to_string())
            } else if line.contains("/alert/") {
                ok(r#"{"value":{"error":"no such alert","message":"no alert"}}"#.to_string())
            } else if line.starts_with("POST") && line.contains("/elements") {
                ok(r#"{"value":[{"ELEMENT":"SEND"}]}"#.to_string())
            } else if line.contains("/element/SEND/rect") {
                ok(format!(r#"{{"value":{rect}}}"#))
            } else {
                ok(r#"{"value":null}"#.to_string())
            }
        });
        let app = http::router(build_state_with_runner(&base));
        let post = |body: serde_json::Value| {
            // The browser's /control has no locator taps; agents send them.
            let uri = if body["type"] == "tap_locator" {
                "/agent/input"
            } else {
                "/control"
            };
            Request::builder()
                .method("POST")
                .uri(uri)
                .header("x-phone-control", "1")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap()
        };
        let elements = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/agent/elements")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let raw = elements.into_body().collect().await.unwrap().to_bytes();
        let snapshot =
            serde_json::from_slice::<serde_json::Value>(&raw).unwrap()["snapshot"].clone();
        if let Some(between) = between {
            let _ = app.clone().oneshot(post(between)).await.unwrap();
        }
        let tap = tap.unwrap_or_else(
            || serde_json::json!({"type":"tap","element":1,"snapshot":snapshot,"ttl_ms":2000}),
        );
        let response = app.oneshot(post(tap)).await.unwrap();
        let status = response.status();
        let raw = response.into_body().collect().await.unwrap().to_bytes();
        let json = serde_json::from_slice(&raw).unwrap_or(serde_json::Value::Null);
        let lines = log.lock().unwrap().clone();
        let sources = lines.iter().filter(|l| l.contains("/source")).count();
        let clicked = lines
            .iter()
            .filter(|l| l.contains("/click") || l.contains("/actions") || l.contains("/ipu/tap"))
            .map(|l| l.to_string())
            .collect();
        (status, json, sources, clicked)
    })
}

#[test]
fn a_snapshot_tap_right_after_a_read_does_not_read_the_tree_again() {
    let (status, json, sources, clicked) =
        tap_after_read(r#"{"x":300,"y":700,"width":60,"height":44}"#, None);
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(sources, 1, "only the elements read touches /source");
    assert_eq!(clicked.len(), 1);
}

#[test]
fn a_reused_row_that_moved_is_a_stale_snapshot_and_nothing_is_sent() {
    let (status, json, _, clicked) =
        tap_after_read(r#"{"x":300,"y":500,"width":60,"height":44}"#, None);
    assert_eq!(json["error"], "stale_element_snapshot", "{status} {json}");
    assert!(clicked.is_empty());
}

#[test]
fn anything_sent_in_between_makes_the_tap_read_the_tree_again() {
    let (status, json, sources, clicked) = tap_after_read(
        r#"{"x":300,"y":700,"width":60,"height":44}"#,
        Some(serde_json::json!({"type":"home","ttl_ms":2000})),
    );
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(sources, 2, "the tap re-read the tree after the home press");
    assert_eq!(clicked.len(), 1);
}

#[test]
fn label_and_locator_taps_right_after_a_read_reuse_its_tree() {
    for tap in [
        serde_json::json!({"type":"tap","label":"发送","ttl_ms":2000}),
        serde_json::json!({"type":"tap_locator","locator":{"label":"发送","kind":"Button"},"ttl_ms":2000}),
    ] {
        let (status, json, sources, clicked) = tap_after_read_with(
            r#"{"x":300,"y":700,"width":60,"height":44}"#,
            None,
            Some(tap.clone()),
        );
        assert_eq!(status, StatusCode::OK, "{tap} {json}");
        assert_eq!(sources, 1, "only the elements read touches /source: {tap}");
        assert_eq!(clicked.len(), 1, "{tap}");
    }
}

#[test]
fn a_label_or_locator_target_that_moved_since_the_read_is_read_again_not_refused() {
    for tap in [
        serde_json::json!({"type":"tap","label":"发送","ttl_ms":2000}),
        serde_json::json!({"type":"tap_locator","locator":{"label":"发送","kind":"Button"},"ttl_ms":2000}),
    ] {
        let (status, json, sources, clicked) = tap_after_read_with(
            r#"{"x":300,"y":500,"width":60,"height":44}"#,
            None,
            Some(tap.clone()),
        );
        assert_eq!(status, StatusCode::OK, "{tap} {json}");
        assert_eq!(
            sources, 2,
            "the moved target sent it back to a fresh read: {tap}"
        );
        assert_eq!(clicked.len(), 1, "{tap}");
    }
}

// ---------------------------------------------------------------------------
// Rows runner reports as not drawn (Chrome's tab grid behind the page)
// ---------------------------------------------------------------------------

const PAGE_OVER_HIDDEN_GRID: &str = r#"{"value":{"type":"XCUIElementTypeApplication","label":"Chrome","rect":{"x":0,"y":0,"width":390,"height":844},"children":[{"type":"XCUIElementTypeButton","label":"Close","rawIdentifier":"GridCellCloseButtonIdentifier","isVisible":false,"rect":{"x":179,"y":214,"width":33,"height":32}},{"type":"XCUIElementTypeButton","label":"Close","rect":{"x":20,"y":600,"width":80,"height":44}},{"type":"XCUIElementTypeButton","label":"Tab title","rawIdentifier":"GridCellIdentifierPrefix0","isVisible":false,"rect":{"x":17,"y":400,"width":195,"height":100}}]}}"#;

#[test]
fn a_label_tap_prefers_the_drawn_match_over_a_hidden_tab_grid_row() {
    let (status, json, lines) = control_against(
        PAGE_OVER_HIDDEN_GRID,
        "",
        false,
        serde_json::json!({"type":"tap","label":"Close","ttl_ms":2000}),
    );
    assert_eq!(status, StatusCode::OK, "{json}");
    assert!(lines.iter().any(|l| l.contains("/actions")), "{lines:?}");
}

#[test]
fn a_tap_on_a_row_runner_reports_not_visible_is_refused_unless_allowed() {
    let (status, json, lines) = control_against(
        PAGE_OVER_HIDDEN_GRID,
        "",
        false,
        serde_json::json!({"type":"tap","label":"Tab title","ttl_ms":2000}),
    );
    assert_eq!(status, StatusCode::CONFLICT, "{json}");
    assert_eq!(json["error"], "element_not_visible");
    assert_eq!(json["outcome"], "not_sent");
    assert!(!lines.iter().any(|l| l.contains("/actions")));

    let (status, json, _) = control_against(
        PAGE_OVER_HIDDEN_GRID,
        "",
        false,
        serde_json::json!({"type":"tap","label":"Tab title","allow_occluded":true,"ttl_ms":2000}),
    );
    assert_eq!(status, StatusCode::OK, "{json}");
}

// A viewer whose decoder dropped frames asks for a keyframe; the ask needs the
// same auth as the stream plus the mutation header (no CSRF-able request).
#[test]
fn a_viewer_can_ask_for_a_keyframe_only_with_auth_and_the_control_header() {
    block(async {
        // A password: without one the daemon runs open and needs no auth.
        let state = build_state_with_agent_token(Some("pw"), Some("tok"));
        let app = http::router(state.clone());
        let ask = |auth: bool, control: bool| {
            let mut req = Request::builder()
                .method("POST")
                .uri("/agent/h264/keyframe");
            if auth {
                req = req.header("authorization", "Bearer tok");
            }
            if control {
                req = req.header("x-phone-control", "1");
            }
            req.body(Body::empty()).unwrap()
        };
        let no_auth = app.clone().oneshot(ask(false, true)).await.unwrap();
        assert_eq!(no_auth.status(), StatusCode::UNAUTHORIZED);
        let no_header = app.clone().oneshot(ask(true, false)).await.unwrap();
        assert_ne!(no_header.status(), StatusCode::OK);
        let ok = app.clone().oneshot(ask(true, true)).await.unwrap();
        assert_eq!(ok.status(), StatusCode::OK);
    });
}

// Pre-warm is advisory: it answers at once, never takes the owner lease, and
// on a daemon that does not manage a runner it has nothing to start.
#[test]
fn prewarm_is_gated_and_never_takes_the_lease() {
    block(async {
        let state = build_state_with_agent_token(None, Some("tok"));
        let app = http::router(state.clone());
        let prewarm = |body: &'static str, control: bool| {
            let mut req = Request::builder()
                .method("POST")
                .uri("/agent/prewarm")
                .header("authorization", "Bearer tok")
                .header("x-phone-owner", "mcp-a")
                .header("content-type", "application/json");
            if control {
                req = req.header("x-phone-control", "1");
            }
            req.body(Body::from(body)).unwrap()
        };
        let read = |response: axum::response::Response| async move {
            let body = response.into_body().collect().await.unwrap().to_bytes();
            serde_json::from_slice::<serde_json::Value>(&body).unwrap()
        };

        let unauthenticated = Request::builder()
            .method("POST")
            .uri("/agent/prewarm")
            .header("x-phone-control", "1")
            .body(Body::from("{}"))
            .unwrap();
        assert_eq!(
            app.clone().oneshot(unauthenticated).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
        assert_ne!(
            app.clone().oneshot(prewarm("{}", false)).await.unwrap().status(),
            StatusCode::OK,
            "a state-changing request needs X-Phone-Control"
        );
        let bad = app.clone().oneshot(prewarm(r#"{"reason":"whenever"}"#, true)).await.unwrap();
        assert_eq!(bad.status(), StatusCode::BAD_REQUEST);

        let response = app
            .clone()
            .oneshot(prewarm(r#"{"reason":"session_start"}"#, true))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let json = read(response).await;
        assert_eq!(json["prewarm"], "skipped", "{json}");
        assert_eq!(json["skipped"], "not_managed", "{json}");
        assert_eq!(json["reason"], "session_start");
        assert!(state.owner.lock().unwrap().is_none(), "pre-warm must not take the lease");

        let status = Request::builder()
            .uri("/agent/status")
            .header("authorization", "Bearer tok")
            .body(Body::empty())
            .unwrap();
        let json = read(app.clone().oneshot(status).await.unwrap()).await;
        assert_eq!(json["warming"], false, "{json}");
    });
}

// While the person signs in on the phone (a private hold), nothing reads its
// screen: screenshots, the element tree and both live feeds are refused, and
// clearing the hold lets them through again.
#[test]
fn a_private_hold_keeps_the_screen_unread_until_it_is_cleared() {
    block(async {
        let state = build_state_with_agent_token(None, Some("tok"));
        let app = http::router(state.clone());
        let hold = |body: &'static str| {
            Request::builder()
                .method("POST")
                .uri("/agent/hold")
                .header("authorization", "Bearer tok")
                .header("x-phone-control", "1")
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap()
        };
        let get = |uri: &'static str| {
            Request::builder()
                .uri(uri)
                .header("authorization", "Bearer tok")
                .body(Body::empty())
                .unwrap()
        };
        const READS: [&str; 4] = [
            "/agent/screenshot",
            "/agent/elements",
            "/agent/mjpeg",
            "/agent/h264",
        ];

        let bad = app.clone().oneshot(hold(r#"{"secs":60,"private":"yes"}"#)).await.unwrap();
        assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
        assert_eq!(state.screen_private_secs(), 0, "a refused hold hides nothing");

        let taken = app.clone().oneshot(hold(r#"{"secs":60,"private":true}"#)).await.unwrap();
        assert_eq!(taken.status(), StatusCode::OK);
        assert!(body_json(taken).await["screen_private_secs"].as_u64().unwrap() > 0);
        for uri in READS {
            let refused = app.clone().oneshot(get(uri)).await.unwrap();
            assert_eq!(refused.status(), StatusCode::LOCKED, "{uri}");
            assert_eq!(body_json(refused).await["error"], "screen_private", "{uri}");
        }
        let status = body_json(app.clone().oneshot(get("/agent/status")).await.unwrap()).await;
        assert!(status["screen_private_secs"].as_u64().unwrap() > 0, "{status}");

        // A hold without `private` (here: clearing it) lifts it.
        let cleared = app.clone().oneshot(hold(r#"{"secs":0}"#)).await.unwrap();
        assert_eq!(body_json(cleared).await["screen_private_secs"], 0);
        for uri in READS {
            let answer = app.clone().oneshot(get(uri)).await.unwrap();
            assert_ne!(answer.status(), StatusCode::LOCKED, "{uri}");
        }
        let status = body_json(app.clone().oneshot(get("/agent/status")).await.unwrap()).await;
        assert_eq!(status["screen_private_secs"], 0, "{status}");
    });
}

// ---------------------------------------------------------------------------
// Language of the daemon's own pages (login, scan-to-connect)
// ---------------------------------------------------------------------------

async fn page(app: &axum::Router, request: Request<Body>) -> (StatusCode, String) {
    let resp = app.clone().oneshot(request).await.unwrap();
    let status = resp.status();
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8_lossy(&body).into_owned())
}

fn get_with(uri: &str, headers: &[(header::HeaderName, &str)]) -> Request<Body> {
    let mut builder = Request::builder().uri(uri);
    for (name, value) in headers {
        builder = builder.header(name, *value);
    }
    builder.body(Body::empty()).unwrap()
}

/// CJK left in an English page, apart from the switch's own `中文` label and
/// its bilingual aria-label.
fn stray_chinese(html: &str) -> Vec<char> {
    html.replace(">中文</a>", "")
        .replace("切换语言 / Switch language", "")
        .chars()
        .filter(|c| ('\u{4e00}'..='\u{9fff}').contains(c) || ('\u{3000}'..='\u{303f}').contains(c))
        .collect()
}

#[test]
fn login_page_follows_the_language_cookie_then_the_browser() {
    block(async {
        let app = http::router(build_state(Some("hunter2")));

        // No language at all: Chinese, as before, with a switch to English.
        let (status, html) = page(&app, get_with("/login", &[])).await;
        assert_eq!(status, StatusCode::OK);
        assert!(html.starts_with(r#"<!doctype html><html lang="zh-CN">"#));
        assert!(html.contains("<title>登录 · iphone-use</title>"));
        assert!(html.contains(r#"data-lang="en""#) && html.contains(">English</a>"));
        assert!(html.contains("iphone_use_lang="));

        // An English browser gets English.
        let en = [(header::ACCEPT_LANGUAGE, "en-US,en;q=0.9,zh-CN;q=0.8")];
        let (_, html) = page(&app, get_with("/login?next=%2Fschedules", &en)).await;
        assert!(html.starts_with(r#"<!doctype html><html lang="en">"#));
        assert!(html.contains(r#"<label for="password">Control password</label>"#));
        assert!(html.contains(r#"<button type="submit">Sign in</button>"#));
        assert!(html.contains(r#"data-lang="zh""#) && html.contains(">中文</a>"));
        assert!(html.contains(r#"<input type="hidden" name="next" value="/schedules">"#));
        assert!(stray_chinese(&html).is_empty(), "{:?}", stray_chinese(&html));

        // A Chinese browser gets Chinese.
        let (_, html) = page(&app, get_with("/login", &[(header::ACCEPT_LANGUAGE, "zh-CN,zh;q=0.9")])).await;
        assert!(html.contains(r#"<label for="password">控制密码</label>"#));

        // The switch's cookie outranks the browser, both ways.
        let (_, html) = page(
            &app,
            get_with("/login", &[(header::ACCEPT_LANGUAGE, "zh-CN"), (header::COOKIE, "iphone_use_lang=en")]),
        )
        .await;
        assert!(html.contains("Control password"));
        let (_, html) = page(
            &app,
            get_with("/login", &[(header::ACCEPT_LANGUAGE, "en-US"), (header::COOKIE, "iphone_use_lang=zh")]),
        )
        .await;
        assert!(html.contains("控制密码") && html.contains(">English</a>"));
    });
}

#[test]
fn login_errors_speak_the_request_language() {
    block(async {
        let app = http::router(build_state(Some("hunter2")));
        for (password, status, zh, en) in [
            ("", StatusCode::BAD_REQUEST, "请输入控制密码", "Enter the control password"),
            (
                "wrong",
                StatusCode::UNAUTHORIZED,
                "密码错误，请检查安装时保存的控制密码",
                "Wrong password. Check the control password you saved during installation",
            ),
        ] {
            for english in [false, true] {
                let mut builder = Request::builder()
                    .method("POST")
                    .uri("/login")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
                if english {
                    builder = builder.header(header::ACCEPT_LANGUAGE, "en-GB");
                }
                let (got, html) = page(&app, builder.body(Body::from(format!("password={password}"))).unwrap()).await;
                assert_eq!(got, status);
                assert!(html.contains(if english { en } else { zh }), "{html}");
                assert!(!html.contains(if english { zh } else { en }));
                if english {
                    assert!(stray_chinese(&html).is_empty(), "{:?}", stray_chinese(&html));
                }
            }
        }
    });
}

#[test]
fn pairing_pages_speak_the_scanning_phones_language() {
    block(async {
        let app = http::router(build_state(Some("hunter2")));
        let en = [(header::ACCEPT_LANGUAGE, "en-US")];

        let (status, html) = page(&app, get_with("/pair?c=AAAAAAAAAAAAAAAAAAAAAA", &en)).await;
        assert_eq!(status, StatusCode::GONE);
        assert!(html.contains("<h1>QR code expired</h1>"), "{html}");
        assert!(stray_chinese(&html).is_empty(), "{:?}", stray_chinese(&html));
        let (_, html) = page(&app, get_with("/pair?c=AAAAAAAAAAAAAAAAAAAAAA", &[])).await;
        assert!(html.contains("<h1>二维码已失效</h1>"));

        let cookie = login_cookie(&app, "hunter2").await;
        let code = code_of(&new_pair_code(&app, &cookie).await);
        let uri = format!("/pair?c={code}");
        let host = (header::HOST, "192.168.1.11:45432");
        let (status, html) = page(&app, get_with(&uri, &[en[0].clone(), host.clone()])).await;
        assert_eq!(status, StatusCode::OK);
        assert!(html.contains("<h1>Connect to the iPhone on this Mac</h1>"));
        assert!(html.contains(">Control in the browser</button>"));
        assert!(stray_chinese(&html).is_empty(), "{:?}", stray_chinese(&html));
        let (_, html) = page(&app, get_with(&uri, &[(header::ACCEPT_LANGUAGE, "zh-Hans-CN"), host])).await;
        assert!(html.contains("<h1>连接这台 Mac 上的 iPhone</h1>") && html.contains(">English</a>"));
    });
}

#[test]
fn a_released_phone_distinguishes_expired_and_active_private_holds() {
    block(async {
        for private in [false, true] {
            let state = build_state(None);
            state.released.store(true, Ordering::Release);
            let now = std::time::Instant::now();
            *state.private_until.lock().unwrap() = Some(if private {
                now + std::time::Duration::from_secs(30)
            } else {
                now - std::time::Duration::from_secs(1)
            });
            assert_eq!(state.screen_private_secs() > 0, private);
            let resp = http::router(state).oneshot(Request::builder()
                .method("POST").uri("/agent/actions")
                .header("x-phone-control", "1")
                .header("x-phone-owner", "client")
                .body(Body::from(r#"{"observe":true,"steps":[{"kind":"pause","ms":1}]}"#))
                .unwrap()).await.unwrap();
            assert_eq!(resp.status(), if private { StatusCode::LOCKED } else { StatusCode::SERVICE_UNAVAILABLE });
            let bytes = resp.into_body().collect().await.unwrap().to_bytes();
            let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(value["error"], if private { "screen_private" } else { "runner_is_externally_managed" }, "{value}");
            assert_eq!(value["outcome"], "not_sent", "{value}");
        }
    });
}

#[test]
fn invalid_launch_bundles_are_refused_before_any_batch_action_or_runner_call() {
    block(async {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let state = fixture_with_installed_apps(build_state_with_runner(
            &format!("http://{}", listener.local_addr().unwrap())), &["com.example.notes", "com.example.other"]);
        let app = http::router(state);
        for (uri, body) in [
            ("/agent/input", r#"{"type":"launch_app","bundle":"com.exmaple.notes","fresh":true}"#),
            ("/agent/actions", r#"{"steps":[{"kind":"action","action":{"type":"home"}},{"kind":"action","action":{"type":"launch_app","bundle":"com.exmaple.notes","fresh":true}}]}"#),
        ] {
            let response = app.clone().oneshot(Request::builder().method("POST").uri(uri)
                .header("x-phone-control", "1").body(Body::from(body)).unwrap()).await.unwrap();
            assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
            let bytes = response.into_body().collect().await.unwrap().to_bytes();
            let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(value["error"], "app_not_installed", "{value}");
            assert_eq!(value["retry_safe"], true);
            assert_eq!(value["outcome"], "not_sent");
            assert_eq!(value["candidates"][0]["bundle_id"], "com.example.notes", "{value}");
            assert_eq!(value["candidates"][0]["installed_verified"], true);
        }
        assert_no_runner_connection(&listener);
    });
}

#[test]
fn a_slow_managed_preflight_falls_back_to_the_last_inventory_of_that_phone() {
    block(async {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let mut state = Arc::try_unwrap(build_state_with_runner(
            &format!("http://{}", listener.local_addr().unwrap()))).ok().unwrap();
        state.managed_runner = true;
        let target = "synthetic-stale-inventory-phone".to_string();
        state.device_udid = Some(target.clone());
        // Older than every freshness window, so only the fallback can use it.
        srv::apps::cache_put_aged(&target, &serde_json::json!({"apps":[{"bundle":"com.example.notes","name":"Notes"}]}),
            std::time::Duration::from_secs(3600));
        let app = http::router(Arc::new(state));
        let refused = app.clone().oneshot(Request::builder().method("POST").uri("/agent/input")
            .header("x-phone-control", "1")
            .body(Body::from(r#"{"type":"launch_app","bundle":"com.example.missing"}"#)).unwrap()).await.unwrap();
        assert_eq!(refused.status(), StatusCode::SERVICE_UNAVAILABLE, "an app the old list lacks is still unverified");
        let bytes = refused.into_body().collect().await.unwrap().to_bytes();
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["error"], "app_inventory_unavailable", "{value}");
        let launched = app.oneshot(Request::builder().method("POST").uri("/agent/input")
            .header("x-phone-control", "1")
            .body(Body::from(r#"{"type":"launch_app","bundle":"com.example.notes"}"#)).unwrap()).await.unwrap();
        let bytes = launched.into_body().collect().await.unwrap().to_bytes();
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_ne!(value["error"], "app_inventory_unavailable", "{value}");
    });
}

#[test]
fn an_unselected_external_runner_does_not_validate_against_a_different_local_phone() {
    block(async {
        let state = build_state(None);
        let response = http::router(state).oneshot(Request::builder().method("POST").uri("/agent/input")
            .header("x-phone-control", "1")
            .body(Body::from(r#"{"type":"launch_app","bundle":"com.example.notes"}"#)).unwrap()).await.unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["error"], "app_inventory_unavailable", "{value}");
        assert_eq!(value["retry_safe"], true);
        assert_eq!(value["outcome"], "not_sent");
    });
}

#[test]
fn a_read_only_batch_on_a_released_managed_phone_never_bootstraps_automation() {
    block(async {
        let mut state = Arc::try_unwrap(build_state(None)).ok().unwrap();
        state.managed_runner = true;
        state.released.store(true, Ordering::Release);
        state.runner_bootstrap = |_, _, _| panic!("read-only wait must not restart the runner");
        let state = Arc::new(state);
        let response = http::router(state.clone()).oneshot(Request::builder().method("POST").uri("/agent/actions")
            .header("x-phone-control", "1")
            .body(Body::from(r#"{"steps":[{"kind":"wait_for","timeout_ms":0,"expect":{"application":"Settings"}}]}"#)).unwrap()).await.unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["error"], "device_transition_in_progress", "{value}");
        assert_eq!(value["outcome"], "not_sent");
        assert_eq!(value["retry_safe"], true);
        assert!(!state.runner_lifecycle.is_reconnecting());
        assert!(state.released.load(Ordering::Acquire));
    });
}

#[test]
fn another_computer_gets_its_own_revocable_access_and_no_other_credential() {
    block(async {
        let app = http::router(build_state(Some("hunter2")));
        let call = |method: &str, path: &str, bearer: &str, body: serde_json::Value| {
            let request = Request::builder()
                .method(method)
                .uri(path)
                .header(header::HOST, "127.0.0.1:45432")
                .header(header::AUTHORIZATION, format!("Bearer {bearer}"))
                .header("x-phone-control", "1")
                .body(Body::from(body.to_string()))
                .unwrap();
            app.clone().oneshot(request)
        };
        let none = serde_json::json!({});
        assert_eq!(call("POST", "/agent/host-invite", "wrong", none.clone()).await.unwrap().status(), StatusCode::UNAUTHORIZED);
        let grant = |name: &'static str| {
            let call = &call;
            async move {
                let invite = body_json(call("POST", "/agent/host-invite", "hunter2", serde_json::json!({})).await.unwrap()).await;
                assert!(!invite.to_string().contains("hunter2"));
                let spend = serde_json::json!({"code": invite["code"], "name": name});
                let resp = call("POST", "/pair/host", "", spend.clone()).await.unwrap();
                assert_eq!(resp.status(), StatusCode::OK);
                let answer = body_json(resp).await;
                // Once only.
                assert_eq!(call("POST", "/pair/host", "", spend).await.unwrap().status(), StatusCode::UNAUTHORIZED);
                (answer["id"].as_str().unwrap().to_string(), answer["token"].as_str().unwrap().to_string())
            }
        };
        let (mini_id, mini) = grant("mini").await;
        let (_, laptop) = grant("laptop").await;
        // An invite is not a browser or app pairing code, and the reverse.
        let invite = body_json(call("POST", "/agent/host-invite", "hunter2", none.clone()).await.unwrap()).await;
        let resp = app.clone().oneshot(Request::builder().method("POST").uri("/pair")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(serde_json::json!({"code": invite["code"]}).to_string())).unwrap()).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        assert_eq!(call("GET", "/agent/status", &mini, none.clone()).await.unwrap().status(), StatusCode::OK);
        // The agent API is open to it, the routes that hand out access are not.
        for (method, path) in [("POST", "/agent/login-link"), ("POST", "/agent/host-invite"), ("GET", "/agent/host-grants"),
            ("GET", "/agent/account"), ("POST", "/agent/account/logout"), ("POST", "/agent/host-grants/revoke")] {
            let resp = call(method, path, &mini, serde_json::json!({"id": mini_id})).await.unwrap();
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "{path}");
        }
        assert_eq!(call("POST", "/agent/phone-daemon/pair", &mini, none.clone()).await.unwrap().status(), StatusCode::FORBIDDEN);

        let list = body_json(call("GET", "/agent/host-grants", "hunter2", none.clone()).await.unwrap()).await;
        assert_eq!(list["computers"].as_array().unwrap().len(), 2);
        assert!(!list.to_string().contains(&mini) && !list.to_string().contains("hash"));

        // Revoked by the owner; the other computer keeps its access until it gives it up itself.
        assert_eq!(call("POST", "/agent/host-grants/revoke", "hunter2", serde_json::json!({"id": mini_id})).await.unwrap().status(), StatusCode::OK);
        assert_eq!(call("GET", "/agent/status", &mini, none.clone()).await.unwrap().status(), StatusCode::UNAUTHORIZED);
        assert_eq!(call("GET", "/agent/status", &laptop, none.clone()).await.unwrap().status(), StatusCode::OK);
        assert_eq!(call("POST", "/agent/host-grants/revoke", &laptop, serde_json::json!({"self": true})).await.unwrap().status(), StatusCode::OK);
        assert_eq!(call("GET", "/agent/status", &laptop, none).await.unwrap().status(), StatusCode::UNAUTHORIZED);
        // Ended between the two checks of one request: here a signed-in
        // browser's cookie lets it in, and it is still not the owner.
        let login = app.clone().oneshot(Request::builder().method("POST").uri("/login")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from("password=hunter2")).unwrap()).await.unwrap();
        let cookie = login.headers()[header::SET_COOKIE].to_str().unwrap().split(';').next().unwrap().to_string();
        let pair = |bearer: Option<String>| {
            let mut request = Request::builder().method("POST").uri("/agent/phone-daemon/pair")
                .header(header::COOKIE, cookie.clone()).header("x-phone-control", "1");
            if let Some(bearer) = bearer { request = request.header(header::AUTHORIZATION, format!("Bearer {bearer}")); }
            app.clone().oneshot(request.body(Body::empty()).unwrap())
        };
        assert_eq!(pair(Some(mini)).await.unwrap().status(), StatusCode::FORBIDDEN);
        assert_ne!(pair(None).await.unwrap().status(), StatusCode::FORBIDDEN);
    });
}

#[test]
fn lan_refresh_requires_password_and_explicit_request() {
    block(async {
        let app = http::router(build_state(Some("synthetic")));
        for (password, opt_in, issued) in [
            ("wrong", true, false),
            ("synthetic", false, false),
            ("synthetic", true, true),
        ] {
            let mut req = Request::builder()
                .method("POST")
                .uri("/login")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
            if opt_in {
                req = req.header("x-iphone-use-refresh-lan", "1");
            }
            let resp = app
                .clone()
                .oneshot(
                    req.body(Body::from(format!("password={password}")))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.headers().contains_key("x-iphone-use-lan-key"), issued);
            if issued {
                assert_eq!(resp.headers()["x-iphone-use-lan-key"].len(), 43);
                assert!(resp.headers().contains_key(header::SET_COOKIE));
                assert_eq!(resp.headers()[header::CACHE_CONTROL], "no-store");
            }
        }
    });
}
