//! Process-global opt-in is set before this binary's single test starts work.
mod support;
use axum::{body::Body, http::Request};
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

async fn request(
    state: Arc<server::http::AppState>,
    body: Value,
    batch: bool,
) -> axum::response::Response {
    server::http::router(state)
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(if batch {
                    "/agent/actions"
                } else {
                    "/agent/input"
                })
                .header("x-phone-control", "1")
                .header("x-phone-owner", "checkout-test")
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap()
}
async fn value(response: axum::response::Response) -> Value {
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap()
}
#[test]
fn checkout_guard_checks_each_tap_without_replaying_and_fences_derived_screen_info() {
    std::env::set_var("IPHONE_USE_CHECKOUT_TAP_GUARD", "1");
    block(async {
        // 0=paywall, 1=normal, 2=hidden purchase, 3=partial, 4=source error,
        // 5=normal before first mutation opens the paywall.
        let mode = Arc::new(AtomicUsize::new(0));
        let mutations = Arc::new(AtomicUsize::new(0));
        let reads = Arc::new(AtomicUsize::new(0));
        let (m, n, r) = (mode.clone(), mutations.clone(), reads.clone());
        let runner = mock_runner(move |request, _| {
            let body = if request.starts_with("POST /session ") {
                json!({"value":{"sessionId":"SESSION"}}).to_string()
            } else if request.contains("/source?") {
                r.fetch_add(1, Ordering::SeqCst);
                let mode = m.load(Ordering::SeqCst);
                if mode == 4 {
                    return Some((
                        Duration::ZERO,
                        json!({"value":{"error":"unknown error","message":"unavailable"}})
                            .to_string(),
                    ));
                }
                let label = if mode == 0 || mode == 2 {
                    "Subscribe"
                } else {
                    "Next"
                };
                let body=json!({"value":{"type":"XCUIElementTypeApplication","rect":{"x":0,"y":0,"width":390,"height":844},"children":[
                    {"type":"XCUIElementTypeButton","label":label,"isVisible":mode!=2,
                        "rect":{"x":20,"y":40,"width":100,"height":40},"children":[]}]}}).to_string();
                let complete = if mode == 3 { 0 } else { 1 };
                return Some((Duration::ZERO,format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nX-IPU-Tree-Complete: {complete}\r\nX-IPU-Truncated: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",1-complete,body.len())));
            } else if request.contains("/window/size") {
                json!({"value":{"width":390,"height":844}}).to_string()
            } else if request.starts_with("POST ")
                && (request.contains("/actions ") || request.contains("/wda/homescreen"))
            {
                n.fetch_add(1, Ordering::SeqCst);
                if m.load(Ordering::SeqCst) == 5 {
                    m.store(0, Ordering::SeqCst);
                }
                json!({"value":null}).to_string()
            } else {
                json!({"value":null}).to_string()
            };
            Some((Duration::ZERO, body))
        });
        let state = build_state_with_runner(runner.url());
        let tap = json!({"type":"tap","x":0.5,"y":0.5});
        let result = value(request(state.clone(), tap.clone(), false).await).await;
        assert_eq!(
            result["error"], "checkout_confirmation_required",
            "{result}"
        );
        assert_eq!(result["outcome"], "not_sent");
        assert_eq!(mutations.load(Ordering::SeqCst), 0);
        for scene in [1, 2] {
            mode.store(scene, Ordering::SeqCst);
            let result = value(request(state.clone(), tap.clone(), false).await).await;
            assert_eq!(result["ok"], true, "scene {scene}: {result}");
        }
        assert_eq!(mutations.load(Ordering::SeqCst), 2);
        for scene in [3, 4] {
            mode.store(scene, Ordering::SeqCst);
            let result = value(request(state.clone(), tap.clone(), false).await).await;
            assert_eq!(
                result["error"], "checkout_screen_unproven",
                "scene {scene}: {result}"
            );
        }
        assert_eq!(mutations.load(Ordering::SeqCst), 2);
        let before = reads.load(Ordering::SeqCst);
        let mut confirmed = tap.clone();
        confirmed["confirm_checkout"] = true.into();
        let result = value(request(state.clone(), confirmed.clone(), false).await).await;
        assert_eq!(result["ok"], true, "{result}");
        assert_eq!(
            reads.load(Ordering::SeqCst),
            before,
            "confirmed tap must not require guard source"
        );
        mode.store(5, Ordering::SeqCst);
        let result = value(
            request(
                state.clone(),
                json!({"steps":[{"kind":"action","action":confirmed},
            {"kind":"action","action":tap}],"observe":false}),
                true,
            )
            .await,
        )
        .await;
        assert_eq!(
            result["error"], "checkout_confirmation_required",
            "{result}"
        );
        assert_eq!(result["applied_actions"], 1, "{result}");
        assert_eq!(result["failed_step"], 1, "{result}");
        assert_eq!(result["retry_safe"], false, "{result}");
        assert_eq!(mutations.load(Ordering::SeqCst), 4);
        let result=value(request(state.clone(),json!({"steps":[{"kind":"action","action":{"type":"home"}},
            {"kind":"action","action":{"type":"tap","x":0.5,"y":0.5,"confirm_checkout":"yes"}}],"observe":false}),true).await).await;
        assert_eq!(result["ok"], false, "{result}");
        assert_eq!(
            mutations.load(Ordering::SeqCst),
            4,
            "malformed later step must prevent earlier mutation"
        );
        mode.store(5, Ordering::SeqCst);
        let response = request(
            state.clone(),
            json!({"steps":[
            {"kind":"action","action":{"type":"tap","x":0.5,"y":0.5,"confirm_checkout":true}},
            {"kind":"action","action":tap}],"observe":false}),
            true,
        )
        .await;
        state.privacy_epoch.fetch_add(1, Ordering::AcqRel);
        let result = value(response).await;
        assert_eq!(result["error"], "screen_privacy_changed", "{result}");
        assert_eq!(
            result["applied_actions"], 1,
            "prior action receipt must survive: {result}"
        );
        assert_eq!(result["retry_safe"], false);
        assert!(!result
            .to_string()
            .contains("checkout_confirmation_required"));
        // Publication can happen after ownership/privacy has changed. Billing
        // classification is screen-derived and must be withheld at that point.
        for revoke in ["owner", "privacy"] {
            let response = request(state.clone(), tap.clone(), false).await;
            if revoke == "owner" {
                state.owner_epoch.fetch_add(1, Ordering::AcqRel);
            } else {
                state.privacy_epoch.fetch_add(1, Ordering::AcqRel);
            }
            let result = value(response).await;
            assert_eq!(
                result["error"], "control_scope_changed",
                "{revoke}: {result}"
            );
            assert_eq!(result["outcome"], "not_sent");
            assert!(!result.to_string().contains("billing"));
        }
        assert_eq!(mutations.load(Ordering::SeqCst), 5);
    });
}
