//! A system alert that holds the foreground app makes every `/source` fail.
//! `/agent/elements` must name the alert at once instead of retrying for the
//! whole read budget (hardware: Xiaohongshu's "Allow Paste" — 109 failed
//! reads, 35 s, then a bare timeout).

mod support;

use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use tower::ServiceExt;

use support::{block, build_state_with_runner, mock_runner};

#[test]
fn a_blocking_alert_is_named_instead_of_timing_out() {
    block(async {
        let runner = mock_runner(|request, _| {
            if request.starts_with("POST /session ") {
                return Some((Duration::ZERO, r#"{"value":{"sessionId":"SESSION"}}"#.to_string()));
            }
            if request.contains("/source") {
                return Some((
                    Duration::ZERO,
                    r#"{"value":{"error":"unknown error","message":"snapshot failed"}}"#.to_string(),
                ));
            }
            if request.contains("/alert/text") {
                return Some((Duration::ZERO, r#"{"value":"“小红书”想要粘贴来自“备忘录”的内容"}"#.to_string()));
            }
            if request.contains("/wda/alert/buttons") {
                return Some((Duration::ZERO, r#"{"value":["不允许粘贴","允许粘贴"]}"#.to_string()));
            }
            Some((Duration::ZERO, r#"{"value":null}"#.to_string()))
        });
        let state = build_state_with_runner(runner.url());
        let started = Instant::now();
        let response = server::http::router(state)
            .oneshot(Request::builder().uri("/agent/elements").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(status, StatusCode::CONFLICT, "{json}");
        assert_eq!(json["error"], "alert_blocking", "{json}");
        assert_eq!(json["alert"]["buttons"], serde_json::json!(["不允许粘贴", "允许粘贴"]));
        assert!(json["hint"].as_str().unwrap().contains("\"type\":\"alert\""));
        assert!(started.elapsed() < Duration::from_secs(5), "named at once, not after the read budget");
    });
}

/// A full runner response with the `X-IPU-Alert` answer beside the tree.
fn tree_with_alert_header(tree: &str, alert: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nX-IPU-Alert: {alert}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{tree}",
        tree.len()
    )
}

/// Hardware (17 Pro Max, GitHub's web sign-in sheet): a read of the sheet came
/// back with "no alert" beside it while an alert was up in another process, and
/// the `alert` action answered `no_alert`. A read's "no alert" may cover only
/// the processes that read searched, so an explicit alert action asks the
/// runner again (and the runner now searches every active process).
#[test]
fn an_alert_action_asks_again_after_a_read_said_no_alert() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    block(async {
        let asked = Arc::new(AtomicUsize::new(0));
        let pressed = Arc::new(AtomicUsize::new(0));
        let (asked_in, pressed_in) = (asked.clone(), pressed.clone());
        let tree = r#"{"value":{"type":"XCUIElementTypeApplication","label":"SafariViewService","rect":{"x":0,"y":0,"width":440,"height":956},"children":[{"type":"XCUIElementTypeButton","label":"关闭","rect":{"x":16,"y":65,"width":44,"height":44},"isEnabled":"1"}]}}"#;
        let runner = support::mock_native_runner(move |request, _| {
            if request.starts_with("POST /session ") {
                return Some((Duration::ZERO, r#"{"value":{"sessionId":"SESSION"}}"#.to_string()));
            }
            if request.contains("/source") {
                return Some((Duration::ZERO, tree_with_alert_header(tree, "0")));
            }
            if request.contains("/alert/text") {
                asked_in.fetch_add(1, Ordering::SeqCst);
                return Some((Duration::ZERO, r#"{"value":"github.com wants to open this page"}"#.to_string()));
            }
            if request.contains("/wda/alert/buttons") {
                return Some((Duration::ZERO, r#"{"value":["Cancel","Open"]}"#.to_string()));
            }
            if request.contains("/alert/accept") {
                pressed_in.fetch_add(1, Ordering::SeqCst);
                return Some((Duration::ZERO, r#"{"value":null}"#.to_string()));
            }
            Some((Duration::ZERO, r#"{"value":null}"#.to_string()))
        });
        let state = build_state_with_runner(runner.url());
        let read = server::http::router(state.clone())
            .oneshot(Request::builder().uri("/agent/elements").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(read.status(), StatusCode::OK);
        let asked_by_read = asked.load(Ordering::SeqCst);

        let response = server::http::router(state)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/agent/input")
                    .header("x-phone-control", "1")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"type":"alert","button":"Open"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(status, StatusCode::OK, "{json}");
        assert_eq!(json["ok"], true, "{json}");
        assert!(
            asked.load(Ordering::SeqCst) > asked_by_read,
            "the action asked /alert/text again: {json}"
        );
        assert_eq!(pressed.load(Ordering::SeqCst), 1, "the named button was pressed");
    });
}

#[test]
fn an_unproven_foreground_is_named_once_without_session_recovery_or_degradation() {
    use std::sync::{Arc, atomic::{AtomicBool, AtomicUsize, Ordering}};
    block(async {
        let ambiguous = Arc::new(AtomicBool::new(true));
        let sources = Arc::new(AtomicUsize::new(0));
        let sessions = Arc::new(AtomicUsize::new(0));
        let alerts = Arc::new(AtomicUsize::new(0));
        let (a,s,c,p) = (ambiguous.clone(),sources.clone(),sessions.clone(),alerts.clone());
        let runner = mock_runner(move |request, _| {
            if request.starts_with("POST /session ") {
                c.fetch_add(1,Ordering::Relaxed);
                return Some((Duration::ZERO,r#"{"value":{"sessionId":"SESSION"}}"#.into()));
            }
            if request.contains("/alert/") { p.fetch_add(1,Ordering::Relaxed); }
            if request.contains("/source") {
                s.fetch_add(1,Ordering::Relaxed);
                let (status, body) = if a.load(Ordering::Relaxed) {
                    ("409 Conflict",r#"{"value":{"error":"foreground_unproven","message":"distributed hits do not prove the foreground app"}}"#)
                } else {
                    ("200 OK",r#"{"value":{"type":"XCUIElementTypeApplication","label":"Settings","rect":{"x":0,"y":0,"width":390,"height":844},"children":[]}}"#)
                };
                return Some((Duration::ZERO,format!(
                    "HTTP/1.1 {status}\r\nX-IPU-Alert: 0\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len())));
            }
            Some((Duration::ZERO,r#"{"value":null}"#.into()))
        });
        let state = build_state_with_runner(runner.url());
        state.runner_actionable.store(true,Ordering::Release);
        let app = server::http::router(state.clone());
        let request = || Request::builder().uri("/agent/elements").body(Body::empty()).unwrap();
        let response = app.clone().oneshot(request()).await.unwrap();
        assert_eq!(response.status(),StatusCode::CONFLICT);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["error"],"foreground_unproven","{body}");
        // Which foreground check failed is the runner's own reason (#513).
        assert_eq!(body["runner_error"]["status"],409,"{body}");
        assert_eq!(body["runner_error"]["code"],"foreground_unproven","{body}");
        assert_eq!(body["foreground_check"],"no_hit_majority");
        assert_eq!(body["runner_error"]["message"],"distributed hits do not prove the foreground app","{body}");
        assert_eq!(body["ok"],false);
        assert_eq!(body["elements"],serde_json::json!([]));
        assert!(state.runner_actionable.load(Ordering::Acquire));
        assert!(!state.runner_read_degraded.load(Ordering::Acquire));
        assert_eq!(sources.load(Ordering::Relaxed),1,"no source retry");
        assert_eq!(alerts.load(Ordering::Relaxed),0,"no alert probe");
        assert_eq!(sessions.load(Ordering::Relaxed),0,"the read opens no session");
        ambiguous.store(false,Ordering::Relaxed);
        let response = app.oneshot(request()).await.unwrap();
        assert_eq!(response.status(),StatusCode::OK);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["elements"][0]["label"],"Settings","{body}");
        assert_eq!(sessions.load(Ordering::Relaxed),0,"next read recovers without creating a session");
    });
}


#[test]
fn a_native_source_deadline_stops_before_retry_alert_health_or_session_work() {
    for reason in ["source_ax_timeout; no further work", "source_work_budget_exhausted; no further work"] {
        block(async {
            let calls=std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let seen=calls.clone();
            let runner=mock_runner(move |request,_| {
                seen.lock().unwrap().push(request.to_string());
                assert!(request.starts_with("GET /source?"),"must not queue recovery work: {request}");
                let body=serde_json::json!({"value":{"error":"unknown error","message":reason}}).to_string();
                Some((Duration::ZERO,format!("HTTP/1.1 500 Internal Server Error\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len())))
            });
            let state=build_state_with_runner(runner.url());
            let response=server::http::router(state.clone()).oneshot(Request::builder().uri("/agent/elements").body(Body::empty()).unwrap()).await.unwrap();
            assert_eq!(response.status(),StatusCode::GATEWAY_TIMEOUT);
            let body:serde_json::Value=serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap();
            assert_eq!(body["error"],"runner_source_timeout");
            assert_eq!(body["native_timeout"],true);assert_eq!(body["source_attempts"],1);
            assert_eq!(calls.lock().unwrap().len(),1);
            assert!(!state.runner_read_degraded.load(std::sync::atomic::Ordering::Acquire),"a native app timeout must not mark the Runner for recovery");
        });
    }
}


/// #514: typing whose read-only `GET /wda/input-target` cannot prove the
/// foreground app sent no key, so it is a not-sent refusal that keeps the
/// runner's 409 reason, not an unknown outcome that drops the session.
#[test]
fn typing_with_an_unproven_foreground_is_not_sent_and_keeps_the_reason() {
    use std::sync::{Arc, atomic::{AtomicUsize, Ordering}};
    for (uri, body) in [
        ("/agent/input", r#"{"type":"text","text":"hello"}"#),
        ("/agent/actions", r#"{"steps":[{"kind":"action","action":{"type":"text","text":"hello"}}]}"#),
    ] {
        block(async {
            let keys = Arc::new(AtomicUsize::new(0));
            let sessions = Arc::new(AtomicUsize::new(0));
            let (k, s) = (keys.clone(), sessions.clone());
            let runner = mock_runner(move |request, _| {
                if request.starts_with("POST /session ") {
                    s.fetch_add(1, Ordering::Relaxed);
                    return Some((Duration::ZERO, r#"{"value":{"sessionId":"SESSION","capabilities":{"ipu:guardedInput":true}}}"#.into()));
                }
                if request.contains("/wda/input-target") {
                    let body = r#"{"value":{"error":"foreground_unproven","message":"the visible foreground application could not be proven from distributed screen hits; no application tree was returned"}}"#;
                    return Some((Duration::ZERO, format!(
                        "HTTP/1.1 409 Conflict\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())));
                }
                if request.contains("/wda/keys") || request.contains("/clear") {
                    k.fetch_add(1, Ordering::Relaxed);
                }
                Some((Duration::ZERO, r#"{"value":null}"#.into()))
            });
            let state = build_state_with_runner(runner.url());
            state.runner_actionable.store(true, Ordering::Release);
            let app = server::http::router(state.clone());
            let request = Request::builder()
                .method("POST")
                .uri(uri)
                .header("x-phone-control", "1")
                .header(axum::http::header::CONTENT_TYPE, "application/json")
                .body(Body::from(body))
                .unwrap();
            let response = app.oneshot(request).await.unwrap();
            let status = response.status();
            let bytes = response.into_body().collect().await.unwrap().to_bytes();
            let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(status, StatusCode::CONFLICT, "{uri}: {body}");
            assert_eq!(body["error"], "foreground_unproven", "{uri}: {body}");
            assert_eq!(body["outcome"], "not_sent", "{uri}: {body}");
            assert_eq!(body["retry_safe"], true, "{uri}: {body}");
            assert_eq!(body["runner_error"]["status"], 409, "{uri}: {body}");
            assert_eq!(body["runner_error"]["code"], "foreground_unproven", "{uri}: {body}");
            assert_eq!(body["runner_error"]["call"], "GET /wda/input-target", "{uri}: {body}");
            assert_eq!(keys.load(Ordering::Relaxed), 0, "{uri}: no key or clear was sent");
            assert_eq!(sessions.load(Ordering::Relaxed), 1, "{uri}: the session was not rebuilt");
            assert!(state.runner_actionable.load(Ordering::Acquire), "{uri}: the runner stays usable");
        });
    }
}

#[test]
fn after_a_deadline_auto_reads_are_bounded_and_never_queue_behind_busy_work() {
    use std::sync::{Arc, atomic::{AtomicBool, AtomicUsize, Ordering}};
    block(async {
        let busy = Arc::new(AtomicBool::new(true));
        let sources = Arc::new(AtomicUsize::new(0));
        let (b, s) = (busy.clone(), sources.clone());
        let runner = mock_runner(move |request, _| {
            if request.starts_with("GET /status") {
                return Some((Duration::ZERO, serde_json::json!({"value":{"ready":true,"busy":b.load(Ordering::Relaxed),"busyMs":22}}).to_string()));
            }
            assert!(request.starts_with("GET /source?"), "{request}");
            if s.fetch_add(1, Ordering::Relaxed) == 0 {
                let body = r#"{"value":{"error":"unknown error","message":"source_ax_timeout; fixture"}}"#;
                return Some((Duration::ZERO, format!("HTTP/1.1 500 Internal Server Error\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())));
            }
            assert!(request.contains("max_nodes=500") && request.contains("max_depth=8"));
            Some((Duration::ZERO, r#"{"value":{"type":"XCUIElementTypeApplication","label":"Map","rect":{"x":0,"y":0,"width":390,"height":844},"children":[]}}"#.into()))
        });
        let state = build_state_with_runner(runner.url());
        let app = server::http::router(state.clone());
        let request = || Request::builder().uri("/agent/elements").body(Body::empty()).unwrap();
        for _ in 0..2 {
            assert_eq!(app.clone().oneshot(request()).await.unwrap().status(), StatusCode::GATEWAY_TIMEOUT);
        }
        assert_eq!(sources.load(Ordering::Relaxed), 1);
        busy.store(false, Ordering::Relaxed);
        let response = app.oneshot(request()).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(body["read_reason"], "recent_source_timeout", "{body}");
        assert_eq!(body["partial"], true);
        assert_eq!(body["action_refs"], false);
        assert_eq!(sources.load(Ordering::Relaxed), 2);
        assert!(!state.runner_read_degraded.load(Ordering::Relaxed));
    });
}

/// Reads `/agent/elements` from a runner whose `/source` never answers and
/// whose `/status` answers only when `status_answers`.
fn read_with_a_silent_source(status_answers: bool) -> (StatusCode, serde_json::Value, bool) {
    block(async move {
        let runner = mock_runner(move |request, _| {
            if request.starts_with("GET /status") && status_answers {
                return Some((Duration::ZERO, r#"{"value":{"ready":true,"busy":false}}"#.to_string()));
            }
            // Everything else gets no reply, like a phone that left the Wi-Fi.
            None
        });
        let state = build_state_with_runner(runner.url());
        state.runner_actionable.store(true, std::sync::atomic::Ordering::Release);
        let response = server::http::router(state.clone())
            .oneshot(Request::builder().uri("/agent/elements").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let drivable = state.runner_actionable.load(std::sync::atomic::Ordering::Acquire);
        (status, serde_json::from_slice(&bytes).unwrap(), drivable)
    })
}

/// #568: a phone that dropped off the Wi-Fi was reported as a heavy page, so
/// the agent switched pages and waited instead of having it reconnected.
#[test]
fn a_read_with_a_silent_status_is_a_lost_link_not_a_heavy_page() {
    let (status, body, drivable) = read_with_a_silent_source(false);
    assert_eq!(status, StatusCode::GATEWAY_TIMEOUT, "{body}");
    assert_eq!(body["error"], "runner_unreachable", "{body}");
    assert_eq!(body["cause"], "link", "{body}");
    assert!(body["transport"].is_string(), "{body}");
    assert_eq!(body["elements"], serde_json::json!([]));
    let hint = body["hint"].as_str().unwrap();
    assert!(hint.contains("the link to the phone is slow or dropping"), "{hint}");
    assert!(!hint.contains("heavy page"), "{hint}");
    assert!(!drivable, "a runner nobody can reach is not drivable");
}

#[test]
fn a_failing_read_with_an_answering_status_is_not_blamed_on_the_link() {
    let (status, body, _) = read_with_a_silent_source(true);
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
    assert_eq!(body["error"], "runner_source_failed", "{body}");
    assert!(body.get("cause").is_none(), "{body}");
}
