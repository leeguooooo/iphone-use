mod support;
use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use support::{block, build_state_with_runner, mock_runner};
use tower::ServiceExt;
async fn post(
    state: Arc<server::http::AppState>,
    payload: Value,
    batch: bool,
) -> (StatusCode, Value) {
    let response = server::http::router(state)
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(if batch {
                    "/agent/actions"
                } else {
                    "/agent/input"
                })
                .header("x-phone-control", "1")
                .header("x-phone-owner", "edit-menu-test")
                .header("content-type", "application/json")
                .body(Body::from(payload.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap())
}
async fn elements(state: Arc<server::http::AppState>) -> Value {
    let response = server::http::router(state)
        .oneshot(
            Request::builder()
                .uri("/agent/elements")
                .header("x-phone-owner", "edit-menu-test")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap()
}
#[test]
fn edit_callout_uses_semantic_target_once_in_label_snapshot_locator_and_batch_paths() {
    block(async {
        let covered = Arc::new(AtomicBool::new(false));
        let cover = covered.clone();
        let inputs = Arc::new(Mutex::new(Vec::<String>::new()));
        let events = inputs.clone();
        let runner = mock_runner(move |request, _| {
            let body = if request.starts_with("POST /session ") {
                json!({"value":{"sessionId":"SESSION"}}).to_string()
            } else if request.contains("/source?") {
                let mut children = vec![
                    json!({"type":"XCUIElementTypeSearchField","label":"Editor","rect":{"x":50,"y":200,"width":300,"height":100},"children":[]}),
                    json!({"type":"XCUIElementTypeButton","label":"Page button","rect":{"x":40,"y":215,"width":60,"height":50},"children":[]}),
                    json!({"type":"XCUIElementTypeMenu","label":"Edit menu","children":[
                            {"type":"XCUIElementTypeMenuItem","label":"Copy","rect":{"x":20,"y":220,"width":80,"height":40},"children":[]}]}),
                ];
                if cover.load(Ordering::SeqCst) {
                    children.push(json!({"type":"XCUIElementTypeSheet","children":[{"type":"XCUIElementTypeButton","label":"Cover","rect":{"x":0,"y":200,"width":390,"height":100},"children":[]}]}));
                }
                json!({"value":{"type":"XCUIElementTypeApplication","label":"Editor","rect":{"x":0,"y":0,"width":390,"height":844},"children":children}}).to_string()
            } else if request.contains("/window/size") {
                json!({"value":{"width":390,"height":844}}).to_string()
            } else if request.contains("/elements ") {
                json!({"value":[{"ELEMENT":"MENU"}]}).to_string()
            } else if request.contains("/element/MENU/rect") {
                json!({"value":{"x":20,"y":220,"width":80,"height":40}}).to_string()
            } else if request.starts_with("POST ") {
                // A label/snapshot clicks its retained semantic reference;
                // locator taps carry their checked frame and target.
                assert!(
                    request.contains("/actions ")
                        || request.contains("/element/MENU/click ")
                        || request.contains("/element/MENU/ipu/tap "),
                    "unexpected input/reveal/fallback: {request}"
                );
                events.lock().unwrap().push(request.to_string());
                json!({"value":null}).to_string()
            } else {
                json!({"value":null}).to_string()
            };
            Some((Duration::ZERO, body))
        });
        let state = build_state_with_runner(runner.url());
        for mode in ["label", "snapshot", "locator", "batch"] {
            state.runner.as_ref().unwrap().lock().await.forget_tree();
            let action = if mode == "snapshot" {
                let tree = elements(state.clone()).await;
                let (position, row) = tree["elements"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .enumerate()
                    .find(|(_, row)| row["kind"] == "MenuItem")
                    .unwrap();
                json!({"type":"tap","element":row["index"].as_u64().unwrap_or(position as u64),"snapshot":tree["snapshot"]})
            } else if mode == "label" {
                json!({"type":"tap","label":"Copy","kind":"MenuItem"})
            } else {
                json!({"type":"tap_locator","locator":{"label":"Copy","kind":"MenuItem"}})
            };
            let batch = mode == "batch";
            let payload = if batch {
                json!({"steps":[{"kind":"action","action":action}],"observe":false})
            } else {
                action
            };
            let before = inputs.lock().unwrap().len();
            let (status, body) = post(state.clone(), payload, batch).await;
            assert_eq!(status, StatusCode::OK, "{mode}: {body}");
            assert_eq!(body["ok"], true, "{mode}: {body}");
            assert_eq!(
                inputs.lock().unwrap().len() - before,
                1,
                "{mode} must dispatch exactly once"
            );
            let events = inputs.lock().unwrap();
            let sent = events.last().unwrap();
            let expected = match mode {
                "label" => "/actions ",
                "snapshot" => "/element/MENU/click ",
                _ => "/element/MENU/ipu/tap ",
            };
            assert!(
                sent.contains(expected),
                "{mode} changed its dispatch path: {sent}"
            );
        }
        // A real control above the callout still refuses ordinary semantic
        // taps before dispatch; no allow_occluded flag is added automatically.
        covered.store(true, Ordering::SeqCst);
        state.runner.as_ref().unwrap().lock().await.forget_tree();
        let (status, body) = post(
            state.clone(),
            json!({"type":"tap","label":"Copy","kind":"MenuItem"}),
            false,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["error"], "element_occluded", "{body}");
        assert_eq!(body["outcome"], "not_sent");
        assert_eq!(inputs.lock().unwrap().len(), 4);
        let events = inputs.lock().unwrap();
        for request in events.iter().filter(|r| r.contains("/ipu/tap ")) {
            let body: Value =
                serde_json::from_str(request.split("\r\n\r\n").nth(1).unwrap()).unwrap();
            assert_eq!(body["expected_target"]["kind"], "MenuItem");
            assert_eq!(body["expected_target"]["label"], "Copy");
            assert_eq!(body["expected_rect"], json!([20.0, 220.0, 80.0, 40.0]));
        }
    });
}
