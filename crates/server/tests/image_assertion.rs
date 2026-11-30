mod support;
use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use base64::Engine;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};
use support::{block, build_state_with_runner, mock_runner};
use tower::ServiceExt;
fn pattern(visitor: bool) -> Vec<u8> {
    let mut rgba = Vec::new();
    for y in 0..16 {
        for x in 0..16 {
            let (x, y) = if visitor { (y, x) } else { (x, y) };
            rgba.extend_from_slice(&[
                (x * 15) as u8,
                (y * 10) as u8,
                if x < 5 && y > 7 { 250 } else { 10 },
                255,
            ]);
        }
    }
    server::redaction::encode_png(&server::redaction::Image {
        width: 16,
        height: 16,
        rgba,
    })
    .unwrap()
}
async fn request(state: Arc<server::http::AppState>, steps: Value) -> axum::response::Response {
    server::http::router(state)
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/agent/actions")
                .header("x-phone-control", "1")
                .header("x-phone-owner", "canvas-image-test")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"steps":steps,"observe":false}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap()
}
async fn decode(response: axum::response::Response) -> Value {
    serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap()
}
#[test]
fn image_guard_stops_before_next_tap_and_distinguishes_unreadable_from_missing_with_scope_fences() {
    block(async {
        let state_of_screen = Arc::new(AtomicUsize::new(0));
        let scene = state_of_screen.clone();
        let inputs = Arc::new(AtomicUsize::new(0));
        let writes = inputs.clone();
        let captures = Arc::new(AtomicUsize::new(0));
        let reads = captures.clone();
        let capture_started = Arc::new(tokio::sync::Notify::new());
        let signal = capture_started.clone();
        let runner = mock_runner(move |r, _| {
            let body = if r.contains("/screenshot?") {
                reads.fetch_add(1, Ordering::SeqCst);
                let bytes = if scene.load(Ordering::SeqCst) == 2 {
                    b"unreadable".to_vec()
                } else {
                    pattern(scene.load(Ordering::SeqCst) == 1)
                };
                let body = json!({"value":base64::engine::general_purpose::STANDARD.encode(bytes)})
                    .to_string();
                if scene.load(Ordering::SeqCst) == 3 {
                    signal.notify_one();
                    return Some((Duration::from_millis(300), body));
                }
                body
            } else if r.starts_with("POST /session ") {
                json!({"value":{"sessionId":"SESSION"}}).to_string()
            } else if r.contains("/window/size") {
                json!({"value":{"width":390,"height":844}}).to_string()
            } else if r.starts_with("POST ") && r.contains("/actions ") {
                writes.fetch_add(1, Ordering::SeqCst);
                json!({"value":null}).to_string()
            } else {
                assert!(!r.starts_with("POST "), "unexpected non-tap input: {r}");
                assert!(
                    !r.contains("/source"),
                    "image assertions must not serialize the AX tree: {r}"
                );
                json!({"value":null}).to_string()
            };
            Some((Duration::ZERO, body))
        });
        let state = build_state_with_runner(runner.url());
        let template = base64::engine::general_purpose::STANDARD.encode(pattern(false));
        let assertion = json!({"kind":"assert_image","expect":{"reference_png":template}});
        let tap = json!({"kind":"action","action":{"type":"tap","x":0.5,"y":0.5}});
        for (scene, error, expected_inputs) in [
            (0, None, 2),
            (1, Some("image_mismatch"), 1),
            (2, Some("image_unreadable"), 1),
        ] {
            state_of_screen.store(scene, Ordering::SeqCst);
            let before = inputs.load(Ordering::SeqCst);
            let reads = captures.load(Ordering::SeqCst);
            let response = request(state.clone(), json!([tap, assertion, tap])).await;
            let status = response.status();
            let body = decode(response).await;
            assert_eq!(
                inputs.load(Ordering::SeqCst) - before,
                expected_inputs,
                "{body}"
            );
            assert_eq!(captures.load(Ordering::SeqCst) - reads, 1);
            if let Some(error) = error {
                assert_eq!(status, StatusCode::CONFLICT);
                assert_eq!(body["error"], error, "{body}");
                assert_eq!(
                    body["observation"]["checked_region"],
                    json!([0.0, 0.0, 1.0, 1.0])
                );
                if scene == 2 {
                    assert!(body["observation"]["similarity"].is_null());
                }
                assert_eq!(body["failed_step"], 1);
                assert_eq!(body["applied_actions"], 1);
                assert_eq!(body["retry_safe"], false);
            } else {
                assert_eq!(body["ok"], true, "{body}");
                assert_eq!(body["steps"][1]["observation"]["matched"], true);
            }
            assert!(
                !body.to_string().contains(&template),
                "reference pixels must never be reflected in result"
            );
        }
        // Every reference is decoded and validated before the first input.
        let before = inputs.load(Ordering::SeqCst);
        let body = decode(
            request(
                state.clone(),
                json!([tap,{"kind":"assert_image","expect":{"reference_png":"broken"}}]),
            )
            .await,
        )
        .await;
        assert_eq!(body["ok"], false);
        assert_eq!(inputs.load(Ordering::SeqCst), before);
        let truncated = base64::engine::general_purpose::STANDARD.encode(&pattern(false)[..33]);
        let body = decode(
            request(
                state.clone(),
                json!([tap,{"kind":"assert_image","expect":{"reference_png":truncated}}]),
            )
            .await,
        )
        .await;
        assert_eq!(body["ok"], false);
        assert_eq!(inputs.load(Ordering::SeqCst), before);
        state_of_screen.store(3, Ordering::SeqCst);
        let worker = state.clone();
        let guarded_steps = json!([assertion, tap]);
        let pending = tokio::spawn(async move { request(worker, guarded_steps).await });
        tokio::time::timeout(Duration::from_secs(2), capture_started.notified())
            .await
            .unwrap();
        state.owner_epoch.fetch_add(1, Ordering::AcqRel);
        let body = decode(pending.await.unwrap()).await;
        assert_eq!(body["ok"], false);
        assert_eq!(
            inputs.load(Ordering::SeqCst),
            before,
            "owner loss during capture must withhold following tap"
        );
        assert!(body.get("observation").is_none());
        state_of_screen.store(0, Ordering::SeqCst);
        let response = request(state.clone(), json!([assertion])).await;
        state.privacy_epoch.fetch_add(1, Ordering::AcqRel);
        let body = decode(response).await;
        assert_eq!(body["error"], "screen_privacy_changed", "{body}");
        assert!(body["steps"][0].get("observation").is_none());
        assert!(
            body["steps"][0].get("ok").is_none(),
            "a matched bit is also private UI evidence"
        );
        assert!(body.get("completed").is_none());
        assert_eq!(inputs.load(Ordering::SeqCst), before);
    });
}
