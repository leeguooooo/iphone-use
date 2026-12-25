mod support;
use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use support::{block, build_state_with_runner, mock_runner};
use tower::ServiceExt;
async fn request(state: Arc<server::http::AppState>, query: &str) -> axum::response::Response {
    server::http::router(state)
        .oneshot(
            Request::builder()
                .uri(format!("/agent/elements?{query}"))
                .header("x-phone-owner", "bounded-reader")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap()
}
async fn value(response: axum::response::Response) -> Value {
    serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap()
}
#[test]
fn bounded_read_is_one_native_capped_call_without_probes_full_fallback_or_complete_baselines() {
    block(async {
        let scene = Arc::new(AtomicUsize::new(0));
        let mode = scene.clone();
        let calls = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen = calls.clone();
        let runner = mock_runner(move |r, _| {
            seen.lock().unwrap().push(r.into());
            // Only a read that timed out asks whether the runner still answers.
            if mode.load(Ordering::SeqCst) == 2 && r.starts_with("GET /status ") {
                let idle = json!({"value":{"ready":true,"busy":false}}).to_string();
                return Some((Duration::ZERO, idle));
            }
            assert!(
                r.starts_with("GET /source?"),
                "bounded path must not set up sessions or probe: {r}"
            );
            for field in [
                "max_depth=4",
                "max_nodes=25",
                "excluded_attributes=visible,accessible",
                "extension_calls=0",
            ] {
                assert!(r.contains(field), "{r}");
            }
            let mode = mode.load(Ordering::SeqCst);
            let body=if mode==3 {json!({"value":"unsupported XML source"})} else if mode==1 {json!({"value":{"error":"unknown error","message":"source unavailable"}})} else {
                json!({"value":{"type":"XCUIElementTypeApplication","label":"Heavy","rect":{"x":0,"y":0,"width":390,"height":844},"children":[
                    {"type":"XCUIElementTypeStaticText","label":"Header","children":[]},
                    {"type":"XCUIElementTypeButton","label":"Open","rect":{"x":20,"y":80,"width":100,"height":40},"children":[]}]}})
            }.to_string();
            Some((
                if mode == 2 {
                    Duration::from_millis(3500)
                } else {
                    Duration::ZERO
                },
                body,
            ))
        });
        let state = build_state_with_runner(runner.url());
        let q = "read_mode=bounded&max_depth=4&max_nodes=25&scope=interactive&image=auto";
        let response = request(state.clone(), q).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = value(response).await;
        assert_eq!(body["read_mode"], "bounded");
        assert_eq!(body["partial"], true);
        assert_eq!(body["action_refs"], false);
        assert_eq!(body["read_limits"], json!({"max_depth":4,"max_nodes":25}));
        assert_eq!(body["elements"][0]["label"], "Open");
        assert_eq!(body["elements"][0]["index"], 2);
        assert_eq!(calls.lock().unwrap().len(), 1);
        assert!(body.get("image").is_none());
        assert!(
            state.element_snapshots.lock().unwrap().is_empty(),
            "bounded rows must not enter the complete baseline cache"
        );
        let since = body["snapshot"].as_str().unwrap();
        let response = request(state.clone(), &format!("scope=changed&since={since}")).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(value(response).await["error"], "baseline_unavailable");
        for bad in [
            "read_mode=bounded&since=S",
            "read_mode=bounded&max_depth=0",
            "read_mode=bounded&max_nodes=1501",
            "read_mode=full",
            "max_depth=4",
            "scope=unknown",
            "read_mode=bounded&ocr=force",
        ] {
            assert_eq!(
                request(state.clone(), bad).await.status(),
                StatusCode::BAD_REQUEST,
                "{bad}"
            );
        }
        assert_eq!(
            calls.lock().unwrap().len(),
            1,
            "validation must happen before reads"
        );
        scene.store(1, Ordering::SeqCst);
        let response = request(state.clone(), q).await;
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        assert_eq!(value(response).await["error"], "bounded_read_failed");
        assert_eq!(calls.lock().unwrap().len(), 2);
        scene.store(3, Ordering::SeqCst);
        let response = request(state.clone(), q).await;
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        assert_eq!(value(response).await["error"], "bounded_read_failed");
        assert_eq!(calls.lock().unwrap().len(), 3);
        scene.store(2, Ordering::SeqCst);
        let response = request(state.clone(), q).await;
        assert_eq!(response.status(), StatusCode::GATEWAY_TIMEOUT);
        assert_eq!(value(response).await["error"], "bounded_read_timeout");
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 5);
        assert!(calls[3].starts_with("GET /source?"));
        assert!(calls[4].starts_with("GET /status "));
    });
}

#[test]
fn default_bounded_limits_are_sent_on_the_first_source_request() {
    block(async {
        let runner = mock_runner(|request, _| {
            assert!(
                request.starts_with("GET /source?")
                    && request.contains("max_depth=8")
                    && request.contains("max_nodes=500"),
                "{request}"
            );
            Some((Duration::ZERO,json!({"value":{"type":"XCUIElementTypeApplication","label":"App","rect":{"x":0,"y":0,"width":390,"height":844},"children":[]}}).to_string()))
        });
        let state = build_state_with_runner(runner.url());
        let response = request(state, "read_mode=bounded").await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = value(response).await;
        assert_eq!(body["read_limits"], json!({"max_depth":8,"max_nodes":500}));
        assert_eq!(body["partial"], true);
    });
}

#[test]
fn malformed_bounded_limits_are_authenticated_before_validation() {
    block(async {
        let state = support::build_state(Some("fixture-password"));
        for query in [
            "read_mode=bounded&max_depth=not-a-number",
            "read_mode=bounded&max_nodes=-1",
        ] {
            let response = request(state.clone(), query).await;
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        }
    });
}
