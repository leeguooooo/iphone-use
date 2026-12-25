//! #531: a page whose element tree cannot be read (a WeChat mini program, a
//! game) must not make the phone undrivable: coordinate taps still work.
mod support;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use support::{block, build_state_with_runner, mock_runner};
use tower::ServiceExt;

async fn send(app: &axum::Router, request: Request<Body>) -> (StatusCode, serde_json::Value) {
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null))
}

fn get(uri: &str) -> Request<Body> {
    Request::builder().uri(uri).body(Body::empty()).unwrap()
}

/// Polls status like a client until `done` holds.
async fn poll_status(
    app: &axum::Router,
    done: impl Fn(&serde_json::Value) -> bool,
) -> serde_json::Value {
    for _ in 0..100 {
        let (_, status) = send(app, get("/agent/status")).await;
        if done(&status) {
            return status;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let (_, status) = send(app, get("/agent/status")).await;
    panic!("status never got there: {status}");
}

#[test]
fn a_page_that_cannot_be_read_keeps_the_phone_drivable_by_coordinates() {
    block(async {
        let readable = Arc::new(AtomicBool::new(false));
        let taps = Arc::new(AtomicUsize::new(0));
        let (readable_in, taps_in) = (readable.clone(), taps.clone());
        let runner = mock_runner(move |request, _| {
            let line = request.lines().next().unwrap_or("");
            let body = if line.starts_with("POST /session ") {
                r#"{"value":{"sessionId":"SESSION"}}"#
            } else if line.contains("/wda/locked") {
                r#"{"value":false}"#
            } else if line.contains("/alert/text") {
                r#"{"value":{"error":"no such alert","message":"no dialog is open"}}"#
            } else if line.contains("/window/size") {
                r#"{"value":{"width":390,"height":844}}"#
            } else if line.contains("/source") {
                if !readable_in.load(Ordering::SeqCst) {
                    let body = r#"{"value":{"error":"unknown error","message":"snapshot failed"}}"#;
                    return Some((Duration::ZERO, format!(
                        "HTTP/1.1 500 Internal Server Error\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )));
                }
                r#"{"value":{"type":"XCUIElementTypeApplication","label":"App","rect":{"x":0,"y":0,"width":390,"height":844},"children":[]}}"#
            } else {
                if line.starts_with("POST ") && (line.contains("/actions") || line.contains("/tap")) {
                    taps_in.fetch_add(1, Ordering::SeqCst);
                }
                r#"{"value":null}"#
            };
            Some((Duration::ZERO, body.to_string()))
        });
        let state = build_state_with_runner(runner.url());
        *state.runner_health.lock().unwrap() = server::runner::RunnerHealth {
            up: true,
            actionable: true,
            locked: Some(false),
        };
        state.runner_actionable.store(true, Ordering::Release);
        let app = server::http::router(state.clone());

        let (code, body) = send(&app, get("/agent/elements")).await;
        assert_eq!(code, StatusCode::BAD_GATEWAY, "{body}");

        let status = poll_status(&app, |s| s["drivable"] == true).await;
        assert_eq!(status["screen_reads_ok"], false, "{status}");
        assert_eq!(status["device_state"], "ready", "{status}");
        assert!(status["hint"].as_str().unwrap().contains("phone_tap_text"), "{status}");
        assert!(status["next_step"].is_null(), "nothing for a person to do: {status}");

        let (code, body) = send(
            &app,
            Request::builder()
                .method("POST")
                .uri("/agent/input")
                .header("x-phone-control", "1")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"type":"tap","x":0.5,"y":0.5}"#))
                .unwrap(),
        )
        .await;
        assert_eq!(code, StatusCode::OK, "{body}");
        assert!(taps.load(Ordering::SeqCst) >= 1, "the tap reached the runner");

        readable.store(true, Ordering::SeqCst);
        let status = poll_status(&app, |s| s["screen_reads_ok"] == true).await;
        assert_eq!(status["drivable"], true, "{status}");
        assert_eq!(status["hint"], "", "{status}");
    });
}
