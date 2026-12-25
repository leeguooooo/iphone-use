//! `within` limits a locator to one container, and `value_contains` to a part of
//! the value. An unclear container is reported, never resolved to the first.
mod support;
use axum::{body::Body, http::{Request, StatusCode}};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use support::{block, build_state_with_runner, mock_runner, MockRunner};
use tower::ServiceExt;

fn reply(body: &Value, complete: bool) -> Option<(Duration, String)> {
    let body = body.to_string();
    let (truncated, whole) = if complete { (0, 1) } else { (1, 0) };
    Some((Duration::ZERO, format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nX-IPU-Truncated: {truncated}\r\nX-IPU-Tree-Complete: {whole}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())))
}

fn button(label: &str, value: &str, y: i64) -> Value {
    json!({"type":"XCUIElementTypeButton","label":label,"value":value,"rect":{"x":250,"y":y,"width":80,"height":40}})
}

/// Two cells with the same button. The last group is unlabeled, so its row is
/// omitted and its button follows Bob's cell one level deeper than the cell.
fn tree() -> Value {
    json!({"value":{"type":"XCUIElementTypeApplication","label":"Fixture","rect":{"x":0,"y":0,"width":390,"height":844},"children":[
        {"type":"XCUIElementTypeCell","label":"Alice","rect":{"x":0,"y":100,"width":390,"height":60},"children":[button("Delete","50% used",110)]},
        {"type":"XCUIElementTypeCell","label":"Bob","rect":{"x":0,"y":200,"width":390,"height":60},"children":[button("Delete","70% used",210)]},
        {"type":"XCUIElementTypeOther","label":"","rect":{"x":0,"y":300,"width":390,"height":60},"children":[button("Archive","",310)]}
    ]}})
}

fn runner(seen: Arc<Mutex<Vec<String>>>, containers: &'static [&'static str], containers_complete: bool) -> MockRunner {
    mock_runner(move |request, _| {
        seen.lock().unwrap().push(request.to_string());
        if request.contains("/source?") {
            return reply(&tree(), true);
        }
        if request.starts_with("POST ") && request.contains("/element/C1/elements ") {
            return reply(&json!({"value":[{"ELEMENT":"E1"}]}), true);
        }
        if request.starts_with("POST ") && request.contains("/elements ") {
            let ids: Vec<_> = containers.iter().map(|id| json!({"ELEMENT":id})).collect();
            return reply(&json!({"value":ids}), containers_complete);
        }
        let body = if request.starts_with("POST /session ") {
            json!({"value":{"sessionId":"SESSION"}})
        } else if request.contains("/element/E1/rect") {
            json!({"value":{"x":250,"y":110,"width":80,"height":40}})
        } else if request.contains("/window/size") {
            json!({"value":{"width":390,"height":844}})
        } else {
            json!({"value":null})
        };
        Some((Duration::ZERO, body.to_string()))
    })
}

async fn call(url: &str, request: Request<Body>) -> (StatusCode, Value) {
    let response = server::http::router(build_state_with_runner(url)).oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap())
}

async fn step(url: &str, step: Value) -> (StatusCode, Value) {
    let body = json!({"observe":false,"steps":[step]}).to_string();
    call(url, Request::builder().method("POST").uri("/agent/actions").header("x-phone-control", "1")
        .header("content-type", "application/json").body(Body::from(body)).unwrap()).await
}

fn taps(seen: &Arc<Mutex<Vec<String>>>) -> Vec<String> {
    seen.lock().unwrap().iter().filter(|request| request.starts_with("POST ")
        && (request.contains("/ipu/tap ") || request.contains("/click ") || request.contains("/actions "))).cloned().collect()
}

#[test]
fn a_tap_within_one_container_searches_below_it_and_rechecks_exact_fields() {
    block(async {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let runner = runner(seen.clone(), &["C1"], true);
        let locator = json!({"label":"Delete","value_contains":"50%","within":{"kind":"Cell","label":"Alice"}});
        let (status, body) = step(runner.url(), json!({"kind":"action","action":{"type":"tap_locator","locator":locator}})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let taps = taps(&seen);
        assert_eq!(taps.len(), 1, "{taps:?}");
        assert!(taps[0].contains("/element/E1/ipu/tap "), "{taps:?}");
        let sent: Value = serde_json::from_str(taps[0].split("\r\n\r\n").nth(1).unwrap()).unwrap();
        // Runners already in use know only exact fields.
        assert_eq!(sent["expected_target"], json!({"label":"Delete","value":"50% used"}));
    });
}

#[test]
fn an_unclear_or_missing_container_sends_no_tap() {
    block(async {
        for (within, live, live_complete, error) in [
            (json!({"kind":"Cell"}), &["C1"][..], true, "container_ambiguous"),
            (json!({"label":"Alice"}), &["C1", "C2"][..], true, "container_ambiguous"),
            (json!({"label":"Alice"}), &["C1"][..], false, "target_scope_unproven"),
            (json!({"label":"Carol"}), &["C1"][..], true, "element_not_found"),
        ] {
            let seen = Arc::new(Mutex::new(Vec::new()));
            let runner = runner(seen.clone(), live, live_complete);
            let action = json!({"type":"tap_locator","locator":{"label":"Delete","within":within}});
            let (_, body) = step(runner.url(), json!({"kind":"action","action":action})).await;
            assert_eq!(body["error"], error, "{within}: {body}");
            assert_eq!(body["outcome"], "not_sent", "{body}");
            assert_eq!(taps(&seen).len(), 0, "{within}");
        }
    });
}

#[test]
fn invalid_containers_are_refused_before_the_phone_is_read() {
    block(async {
        for locator in [
            json!({"within":{"kind":"Cell"}}),
            json!({"label":"Delete","within":{}}),
            json!({"label":"Delete","within":{"kind":"Cell","within":{"kind":"Table"}}}),
            json!({"label":"Delete","value_contains":""}),
        ] {
            for step_body in [
                json!({"kind":"action","action":{"type":"tap_locator","locator":locator}}),
                json!({"kind":"wait_for","expect":{"present":[locator]},"timeout_ms":0}),
            ] {
                let (status, body) = step("http://127.0.0.1:1", step_body).await;
                assert_eq!(status, StatusCode::BAD_REQUEST, "{locator}: {body}");
            }
        }
    });
}

#[test]
fn a_wait_counts_only_rows_inside_the_container() {
    block(async {
        for (mode, locator, met, within) in [
            ("present", json!({"label":"Delete","within":{"label":"Bob"}}), true, "found"),
            ("present", json!({"label":"Delete","value_contains":"50%","within":{"label":"Bob"}}), false, "found"),
            // Deeper than Bob's cell and after it, but not inside it.
            ("absent", json!({"label":"Archive","within":{"label":"Bob"}}), true, "found"),
            ("absent", json!({"label":"Delete","within":{"label":"Carol"}}), true, "not_found"),
            ("present", json!({"label":"Delete","within":{"kind":"Cell"}}), false, "ambiguous"),
            ("absent", json!({"label":"Delete","within":{"kind":"Cell"}}), false, "ambiguous"),
        ] {
            let runner = runner(Arc::default(), &[], true);
            let (_, body) = step(runner.url(), json!({"kind":"wait_for","expect":{mode:[locator]},"timeout_ms":0})).await;
            assert_eq!(body["ok"], met, "{mode} {locator}: {body}");
            if !met {
                assert_eq!(body["observation"][format!("{mode}_counts")][0]["within"], within, "{body}");
            }
        }
    });
}

#[test]
fn an_element_read_filters_by_container_and_reports_an_unclear_one() {
    block(async {
        let read = |selector: Value| {
            let mut url = reqwest::Url::parse("http://daemon/agent/elements").unwrap();
            url.query_pairs_mut().append_pair("selector", &selector.to_string()).append_pair("ocr", "off");
            Request::builder().uri(format!("{}?{}", url.path(), url.query().unwrap())).body(Body::empty()).unwrap()
        };
        let runner = runner(Arc::default(), &[], true);
        let selector = json!({"kind":"Button","value_contains":"70%","within":{"label":"Bob"}});
        let (status, body) = call(runner.url(), read(selector.clone())).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["elements"].as_array().unwrap().len(), 1, "{body}");
        assert_eq!(body["elements"][0]["index"], 4);
        assert!(body["elements"][0].get("within_match").is_none(), "{body}");
        assert_eq!(body["filter"]["selector"], selector);
        assert_eq!(body["filter"]["within"], "found");
        let (_, body) = call(runner.url(), read(json!({"kind":"Button","within":{"label":"Carol"}}))).await;
        assert_eq!((&body["elements"], &body["filter"]["within"]), (&json!([]), &json!("not_found")), "{body}");
        let (status, body) = call(runner.url(), read(json!({"kind":"Button","within":{"kind":"Cell"}}))).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"], "container_ambiguous");
        assert_eq!(body["elements"], json!([]));
    });
}
