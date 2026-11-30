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
        Arc,
    },
    time::Duration,
};
use support::{block, build_state_with_runner, mock_runner};
use tower::ServiceExt;

#[test]
fn target_refusals_include_bounded_current_evidence_and_revoke_queued_diagnostics() {
    block(async {
        let reads = Arc::new(AtomicUsize::new(0));
        let seen = reads.clone();
        let mutations = Arc::new(AtomicUsize::new(0));
        let writes = mutations.clone();
        let runner = mock_runner(move |request, _| {
            let body = if request.starts_with("POST /session ") {
                json!({"value":{"sessionId":"SESSION"}}).to_string()
            } else if request.contains("/source?") {
                seen.fetch_add(1, Ordering::SeqCst);
                json!({"value":{"type":"XCUIElementTypeApplication","label":"Example","rect":{"x":0,"y":0,"width":390,"height":844},"children":[
                        {"type":"XCUIElementTypeButton","label":"Done","value":"PRIVATE_PREVIEW","value_truncated":true,
                            "rect":{"x":20,"y":40,"width":80,"height":40},"children":[]}]}}).to_string()
            } else if request.contains("/window/size") {
                json!({"value":{"width":390,"height":844}}).to_string()
            } else {
                if request.starts_with("POST ") {
                    writes.fetch_add(1, Ordering::SeqCst);
                }
                json!({"value":null}).to_string()
            };
            Some((Duration::ZERO, body))
        });
        let state = build_state_with_runner(runner.url());
        for batch in [false, true] {
            for revoke in ["none", "owner", "privacy"] {
                let before = reads.load(Ordering::SeqCst);
                let action = json!({"type":"tap_locator","locator":{"label":"Done","value":"PRIVATE_REQUESTED"}});
                let payload = if batch {
                    json!({"steps":[{"kind":"action","action":action}],"observe":false})
                } else {
                    action
                };
                let response = server::http::router(state.clone())
                    .oneshot(
                        Request::builder()
                            .method("POST")
                            .uri(if batch {
                                "/agent/actions"
                            } else {
                                "/agent/input"
                            })
                            .header("x-phone-control", "1")
                            .header("x-phone-owner", "diagnostics")
                            .header("content-type", "application/json")
                            .body(Body::from(payload.to_string()))
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::CONFLICT);
                match revoke {
                    "owner" => {
                        state.owner_epoch.fetch_add(1, Ordering::AcqRel);
                    }
                    "privacy" => {
                        state.privacy_epoch.fetch_add(1, Ordering::AcqRel);
                    }
                    _ => {}
                }
                let bytes = response.into_body().collect().await.unwrap().to_bytes();
                let body: Value = serde_json::from_slice(&bytes).unwrap();
                if revoke == "none" {
                    assert_eq!(body["error"], "target_state_unproven", "{body}");
                    let candidate = &body["target_diagnostics"]["candidates"][0];
                    assert_eq!(candidate["kind"], "Button", "{body}");
                    assert!(candidate["index"].as_u64().is_some());
                    assert_eq!(candidate["rect"], json!([20.0, 40.0, 80.0, 40.0]));
                    assert_eq!(candidate["unproven"][0]["field"], "value");
                    assert_eq!(candidate["unproven"][0]["predicate"], "equals_requested");
                    assert_eq!(candidate["unproven"][0]["reason"], "value_truncated");
                } else {
                    assert!(body.get("target_diagnostics").is_none(), "{body}");
                    assert_ne!(body["error"], "target_state_unproven", "{body}");
                }
                assert!(
                    !body.to_string().contains("PRIVATE"),
                    "values leaked: {body}"
                );
                assert_eq!(
                    reads.load(Ordering::SeqCst) - before,
                    1,
                    "diagnostics must reuse the refused action's tree"
                );
                assert_eq!(
                    mutations.load(Ordering::SeqCst),
                    0,
                    "unproven targets must not dispatch any input"
                );
                if batch {
                    assert_eq!(body["applied_actions"], 0);
                } else {
                    assert_eq!(body["outcome"], "not_sent");
                    assert_eq!(body["retry_safe"], true);
                }
            }
        }
        for revoke in [false, true] {
            let payload = json!({"steps":[
                {"kind":"action","action":{"type":"tap","x":0.1,"y":0.1}},
                {"kind":"action","action":{"type":"tap_locator","locator":{"label":"Done","value":"PRIVATE_REQUESTED"}}}],"observe":false});
            let response = server::http::router(state.clone())
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/agent/actions")
                        .header("x-phone-control", "1")
                        .header("x-phone-owner", "diagnostics")
                        .header("content-type", "application/json")
                        .body(Body::from(payload.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            if revoke {
                state.privacy_epoch.fetch_add(1, Ordering::AcqRel);
            }
            let bytes = response.into_body().collect().await.unwrap().to_bytes();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["applied_actions"], 1, "{body}");
            assert_eq!(body["retry_safe"], false, "{body}");
            assert_eq!(body["target_diagnostics"].is_object(), !revoke, "{body}");
            assert!(!body.to_string().contains("PRIVATE"));
        }
        assert_eq!(
            mutations.load(Ordering::SeqCst),
            2,
            "only the two explicitly requested raw taps may run"
        );
    });
}
