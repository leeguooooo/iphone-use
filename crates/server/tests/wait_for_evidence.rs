//! `POST /agent/actions` — a screen nobody could read must never pass for
//! evidence that something is gone.
//!
//! `wait_for`'s `absent` expectation is the dangerous one: an empty or
//! container-only tree satisfies it vacuously. runner hands back exactly such a
//! tree mid-transition and whenever the read path is degraded, so the endpoint
//! has to tell "I looked and it is not there" apart from "I could not see".

mod support;

use std::time::Duration;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use http_body_util::BodyExt;
use tower::ServiceExt;

use support::{block, build_state_with_runner, mock_runner};

const SESSION: &str = r#"{"value":{"sessionId":"SESSION"}}"#;

/// Application row only: readable, but nothing to act on.
const CONTAINER_ONLY: &str = r#"{"value":{
    "type":"XCUIElementTypeApplication",
    "label":"测试应用",
    "rect":{"x":0,"y":0,"width":390,"height":844},
    "children":[]
}}"#;

/// A real screen that genuinely does not contain the button under test.
const OTHER_SCREEN: &str = r#"{"value":{
    "type":"XCUIElementTypeApplication",
    "label":"测试应用",
    "rect":{"x":0,"y":0,"width":390,"height":844},
    "children":[{
        "type":"XCUIElementTypeButton",
        "label":"完成",
        "rect":{"x":160,"y":700,"width":70,"height":40},
        "isEnabled":true,
        "children":[]
    }]
}}"#;

/// A screen that DOES contain the button the `absent` expectation forbids.
const PRESENT_SCREEN: &str = r#"{"value":{
    "type":"XCUIElementTypeApplication",
    "label":"测试应用",
    "rect":{"x":0,"y":0,"width":390,"height":844},
    "children":[{
        "type":"XCUIElementTypeButton",
        "label":"搜索",
        "rect":{"x":160,"y":700,"width":70,"height":40},
        "isEnabled":true,
        "children":[]
    }]
}}"#;

// The window is wider than these cases need. Each one is about WHICH outcome
// the daemon reports, not about how fast it gets there, and a tight window
// made that depend on how loaded the machine was — a test that silently
// switches which scenario it exercises is worse than one that fails.
const WAIT_FOR_ABSENT: &str = r#"{"steps":[
    {"kind":"wait_for",
     "expect":{"absent":[{"kind":"Button","label":"搜索"}]},
     "timeout_ms":2000,"poll_ms":100}
]}"#;

async fn run_actions(base: &str, body: &str) -> (StatusCode, serde_json::Value) {
    run_actions_with_state(build_state_with_runner(base), body).await
}

async fn run_actions_with_state(
    state: std::sync::Arc<server::http::AppState>, body: &str,
) -> (StatusCode, serde_json::Value) {
    let app = server::http::router(state);
    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/agent/actions")
                .header("x-phone-control", "1")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null),
    )
}

fn scripted(tree: &'static str) -> support::MockRunner {
    mock_runner(move |request, _| {
        if request.starts_with("POST /session ") {
            return Some((Duration::ZERO, SESSION.to_string()));
        }
        if request.contains("/source?format=json") {
            return Some((Duration::ZERO, tree.to_string()));
        }
        None
    })
}

#[test]
fn a_container_only_tree_never_proves_an_element_is_absent() {
    block(async {
        let runner = scripted(CONTAINER_ONLY);
        let (status, json) = run_actions(runner.url(), WAIT_FOR_ABSENT).await;

        assert_eq!(status, StatusCode::CONFLICT, "{json}");
        assert_eq!(json["ok"], false);
        assert_eq!(json["error"], "expectation_timeout");
        assert_eq!(json["failed_step"], 0, "the 0-based failed step is preserved");
        let observation = &json["observation"];
        assert_eq!(observation["read"], true, "the tree WAS read: {json}");
        assert_eq!(observation["sparse"], true);
        assert_eq!(
            observation["absent_unproven"],
            serde_json::json!([0]),
            "the absent expectation was not proven, only unobservable: {json}"
        );
        assert_eq!(observation["violated_absent"], serde_json::json!([]));
    });
}

#[test]
fn a_real_screen_without_the_element_does_satisfy_absent() {
    block(async {
        let runner = scripted(OTHER_SCREEN);
        let (status, json) = run_actions(runner.url(), WAIT_FOR_ABSENT).await;

        assert_eq!(status, StatusCode::OK, "{json}");
        assert_eq!(json["ok"], true);
        assert_eq!(json["completed"], 1);
        let observation = &json["steps"][0]["observation"];
        assert_eq!(observation["read"], true);
        assert_eq!(observation["sparse"], false);
        assert_eq!(observation["absent_unproven"], serde_json::json!([]));
    });
}

/// Never obtaining a tree is a THIRD outcome, and it must not arrive as a null
/// observation a caller can squint at and read as "nothing was there".
#[test]
fn a_tree_that_never_reads_says_so_instead_of_reporting_nothing() {
    block(async {
        let runner = mock_runner(move |request, _| {
            if request.starts_with("POST /session ") {
                return Some((Duration::ZERO, SESSION.to_string()));
            }
            None // every source read loses the connection
        });
        let (status, json) = run_actions(runner.url(), WAIT_FOR_ABSENT).await;

        // Whether the window ends on a failed read or on the deadline is a
        // race; both are honest. What must NOT vary is the evidence.
        assert!(
            status == StatusCode::BAD_GATEWAY || status == StatusCode::CONFLICT,
            "{status} {json}"
        );
        assert!(
            json["error"] == "runner_source_failed" || json["error"] == "expectation_timeout",
            "{json}"
        );
        assert_eq!(json["outcome"], "not_sent");
        assert_eq!(json["retry_safe"], true, "nothing was sent, so retrying is safe");
        let observation = &json["observation"];
        assert!(!observation.is_null(), "must not be a bare null: {json}");
        assert_eq!(observation["read"], false);
        assert_eq!(observation["reads"], 0, "no read ever succeeded: {json}");
        assert!(observation["stale"].is_null(), "nothing to be stale about");
        assert!(observation["attempts"].as_u64().unwrap() >= 1);
        assert!(observation["read_error"].is_string(), "{json}");
        assert!(observation["hint"]
            .as_str()
            .is_some_and(|hint| hint.contains("absent")));
    });
}

/// A late run of read failures must not erase the reads that DID succeed. The
/// screen was seen; the last look just failed. That is `stale`, not "never
/// read" — reporting the latter would throw away the only real evidence the
/// caller has.
#[test]
fn one_good_read_survives_a_failing_tail() {
    block(async {
        let reads = std::sync::atomic::AtomicUsize::new(0);
        let runner = mock_runner(move |request, _| {
            if request.starts_with("POST /session ") {
                return Some((Duration::ZERO, SESSION.to_string()));
            }
            if request.contains("/source?format=json") {
                // One good look at a screen that still holds the button the
                // caller is waiting to see GO — then the read path dies.
                let n = reads.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                if n == 0 {
                    return Some((Duration::ZERO, PRESENT_SCREEN.to_string()));
                }
                return None;
            }
            None
        });
        let (status, json) = run_actions(runner.url(), WAIT_FOR_ABSENT).await;

        assert!(
            status == StatusCode::BAD_GATEWAY || status == StatusCode::CONFLICT,
            "{status} {json}"
        );
        let observation = &json["observation"];
        assert_eq!(observation["read"], true, "one read DID succeed: {json}");
        assert_eq!(observation["reads"], 1);
        assert_eq!(observation["stale"], true, "the last read failed: {json}");
        assert!(observation["read_error"].is_string());
        // The evidence from that one good read is intact: the button was there,
        // which is why the `absent` expectation was violated rather than
        // unproven.
        assert_eq!(observation["violated_absent"], serde_json::json!([0]));
        assert_eq!(observation["sparse"], false);
        assert_eq!(json["applied_actions"], 0, "no mutation was in this flow");
        assert_eq!(json["outcome"], "not_sent");
    });
}

/// A read that HANGS is a failed read too. Distinct from a dropped connection,
/// and it must reach the caller as staleness rather than as a fresh look.
#[test]
fn a_good_read_followed_by_a_hanging_one_is_reported_stale() {
    block(async {
        let reads = std::sync::atomic::AtomicUsize::new(0);
        let runner = mock_runner(move |request, _| {
            if request.starts_with("POST /session ") {
                return Some((Duration::ZERO, SESSION.to_string()));
            }
            if request.contains("/source?format=json") {
                let n = reads.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                if n == 0 {
                    return Some((Duration::ZERO, PRESENT_SCREEN.to_string()));
                }
                // Hangs past the wait window instead of dropping.
                return Some((Duration::from_secs(5), PRESENT_SCREEN.to_string()));
            }
            None
        });
        let (status, json) = run_actions(runner.url(), WAIT_FOR_ABSENT).await;

        assert_eq!(status, StatusCode::CONFLICT, "{json}");
        assert_eq!(json["error"], "expectation_timeout");
        let observation = &json["observation"];
        assert_eq!(observation["read"], true);
        assert_eq!(observation["reads"], 1);
        assert_eq!(observation["stale"], true, "the read that ended the window hung: {json}");
        assert!(observation["read_error"]
            .as_str()
            .is_some_and(|error| error.contains("timed out")), "{json}");
        assert_eq!(observation["violated_absent"], serde_json::json!([0]));
    });
}

/// The first read hanging means nothing was ever seen — `read:false`, and the
/// reason has to say "timed out", not go missing because no connection broke.
#[test]
fn a_first_read_that_hangs_reports_never_read_with_a_timeout_reason() {
    block(async {
        let runner = mock_runner(move |request, _| {
            if request.starts_with("POST /session ") {
                return Some((Duration::ZERO, SESSION.to_string()));
            }
            if request.contains("/source?format=json") {
                return Some((Duration::from_secs(5), PRESENT_SCREEN.to_string()));
            }
            None
        });
        let (status, json) = run_actions(runner.url(), WAIT_FOR_ABSENT).await;

        assert_eq!(status, StatusCode::CONFLICT, "{json}");
        let observation = &json["observation"];
        assert_eq!(observation["read"], false, "{json}");
        assert_eq!(observation["reads"], 0);
        assert!(observation["stale"].is_null(), "nothing to be stale about");
        assert!(observation["read_error"]
            .as_str()
            .is_some_and(|error| error.contains("timed out")), "{json}");
        assert!(observation["hint"]
            .as_str()
            .is_some_and(|hint| hint.contains("absent")));
    });
}

/// The `wait_for` ceiling moved for the same reason the observation budget
/// did — one element read can cost six or seven seconds, so a 10s ceiling left
/// room for a single poll. What did NOT move is the cumulative cap: a longer
/// single wait must not let a batch run longer overall.
#[test]
fn a_single_wait_may_now_be_thirty_seconds_but_the_batch_cap_holds() {
    block(async {
        let runner = scripted(OTHER_SCREEN);

        // 30s exactly: accepted.
        let (status, json) = run_actions(
            runner.url(),
            r#"{"steps":[{"kind":"wait_for",
                "expect":{"absent":[{"kind":"Button","label":"搜索"}]},
                "timeout_ms":30000,"poll_ms":100}]}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "30s must be accepted: {json}");

        // One millisecond over: refused, and nothing is sent.
        let (status, json) = run_actions(
            runner.url(),
            r#"{"steps":[{"kind":"wait_for",
                "expect":{"absent":[{"kind":"Button","label":"搜索"}]},
                "timeout_ms":30001,"poll_ms":100}]}"#,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{json}");
        assert_eq!(json["outcome"], "not_sent");

        // Three 30s waits declare 90s, over the unchanged 60s cumulative cap.
        let (status, json) = run_actions(
            runner.url(),
            r#"{"steps":[
                {"kind":"wait_for","expect":{"present":[{"kind":"Button"}]},"timeout_ms":30000,"poll_ms":100},
                {"kind":"wait_for","expect":{"present":[{"kind":"Button"}]},"timeout_ms":30000,"poll_ms":100},
                {"kind":"wait_for","expect":{"present":[{"kind":"Button"}]},"timeout_ms":30000,"poll_ms":100}
            ]}"#,
        )
        .await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "a longer single wait must not lengthen a batch: {json}"
        );
        assert_eq!(json["outcome"], "not_sent");
    });
}

/// A `present` wait polls runner for just its targets while they are missing,
/// and reads the whole tree once they appear — the verdict still comes from
/// that full read.
#[test]
fn a_present_wait_polls_the_target_not_the_whole_tree() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    block(async {
        let probes = Arc::new(AtomicUsize::new(0));
        let sources = Arc::new(AtomicUsize::new(0));
        let (p, s) = (Arc::clone(&probes), Arc::clone(&sources));
        let runner = mock_runner(move |request, _| {
            if request.starts_with("POST /session ") {
                return Some((Duration::ZERO, SESSION.to_string()));
            }
            if request.contains("/elements") {
                // Missing for the first three polls, then there.
                let found = if p.fetch_add(1, Ordering::SeqCst) < 3 {
                    r#"{"value":[]}"#
                } else {
                    r#"{"value":[{"ELEMENT":"E1"}]}"#
                };
                return Some((Duration::ZERO, found.to_string()));
            }
            if request.contains("/source?format=json") {
                s.fetch_add(1, Ordering::SeqCst);
                return Some((Duration::ZERO, PRESENT_SCREEN.to_string()));
            }
            None
        });
        let (status, json) = run_actions(
            runner.url(),
            r#"{"steps":[{"kind":"wait_for",
                "expect":{"present":[{"kind":"Button","label":"搜索"}]},
                "timeout_ms":5000,"poll_ms":50}]}"#,
        )
        .await;

        assert_eq!(status, StatusCode::OK, "{json}");
        assert_eq!(json["steps"][0]["probe_misses"], 3, "{json}");
        assert_eq!(json["steps"][0]["observation"]["read"], true);
        assert_eq!(
            sources.load(Ordering::SeqCst),
            1,
            "one full read, on the hit: {json}"
        );
    });
}


/// A narrow query can miss something the full source reports (for example a
/// system sheet or a normalized label). The final read takes longer than a
/// poll interval, so leaving it until that interval guarantees a false timeout.
#[test]
fn probe_misses_leave_time_for_a_slow_full_read() {
    block(async {
        let runner = mock_runner(move |request, _| {
            if request.starts_with("POST /session ") {
                return Some((Duration::ZERO, SESSION.to_string()));
            }
            if request.contains("/elements") {
                return Some((Duration::ZERO, r#"{"value":[]}"#.to_string()));
            }
            if request.contains("/source?format=json") {
                return Some((Duration::from_millis(500), PRESENT_SCREEN.to_string()));
            }
            None
        });
        let (status, json) = run_actions(
            runner.url(),
            r#"{"steps":[{"kind":"wait_for",
                "expect":{"present":[{"kind":"Button","label":"搜索"}]},
                "timeout_ms":2000,"poll_ms":50}]}"#,
        ).await;
        assert_eq!(status, StatusCode::OK, "the full read must get a usable budget: {json}");
        assert_eq!(json["applied_actions"], 0);
        assert!(json["steps"][0]["probe_misses"].as_u64().unwrap() > 0);
        assert_eq!(json["steps"][0]["observation"]["read"], true);
        assert_eq!(json["steps"][0]["observation"]["missing_present"], serde_json::json!([]));
    });
}

/// A slow probe is only an optimization; it must time out before the wait
/// itself does. The mock serves requests sequentially like the runner, so the
/// full read also has to wait for the abandoned probe to finish on the phone.
#[test]
fn a_slow_probe_cannot_consume_the_full_wait_window() {
    block(async {
        let runner = mock_runner(move |request, _| {
            if request.starts_with("POST /session ") {
                return Some((Duration::ZERO, SESSION.to_string()));
            }
            if request.contains("/elements") {
                return Some((Duration::from_millis(1800), r#"{"value":[]}"#.to_string()));
            }
            if request.contains("/source?format=json") {
                return Some((Duration::from_millis(300), PRESENT_SCREEN.to_string()));
            }
            None
        });
        let (status, json) = run_actions(
            runner.url(),
            r#"{"steps":[{"kind":"wait_for",
                "expect":{"present":[{"kind":"Button","label":"搜索"}]},
                "timeout_ms":3000,"poll_ms":50}]}"#,
        ).await;
        assert_eq!(status, StatusCode::OK, "a probe timeout must fall through to the full read: {json}");
        assert_eq!(json["applied_actions"], 0);
        assert_eq!(json["steps"][0]["observation"]["read"], true);
    });
}


/// A fast-path hit is only a reason to read the screen, never a verdict.
#[test]
fn a_probe_hit_cannot_satisfy_a_wait_the_full_tree_does_not_confirm() {
    block(async {
        let runner = mock_runner(move |request, _| {
            if request.starts_with("POST /session ") {
                return Some((Duration::ZERO, SESSION.to_string()));
            }
            if request.contains("/elements") {
                return Some((Duration::ZERO, r#"{"value":[{"ELEMENT":"E1"}]}"#.to_string()));
            }
            if request.contains("/source?format=json") {
                return Some((Duration::ZERO, OTHER_SCREEN.to_string()));
            }
            None
        });
        let (status, json) = run_actions(
            runner.url(),
            r#"{"steps":[{"kind":"wait_for",
                "expect":{"present":[{"kind":"Button","label":"搜索"}]},
                "timeout_ms":1000,"poll_ms":50}]}"#,
        ).await;
        assert_eq!(status, StatusCode::CONFLICT, "{json}");
        assert_eq!(json["error"], "expectation_timeout");
        assert_eq!(json["applied_actions"], 0);
        assert_eq!(json["observation"]["read"], true);
        assert_eq!(json["observation"]["missing_present"], serde_json::json!([0]));
    });
}

#[test]
fn alert_wait_uses_alert_text_when_the_app_tree_is_unreadable() {
    block(async {
        let runner = mock_runner(|request, _| {
            assert!(!request.contains("/wda/alert/buttons"), "text-only wait queried buttons");
            if request.starts_with("POST /session ") {
                return Some((Duration::ZERO, SESSION.into()));
            }
            if request.contains("/alert/text") {
                return Some((
                    Duration::ZERO,
                    serde_json::json!({"value":"Delete “SoundCloud”?"}).to_string(),
                ));
            }
            assert!(!request.contains("/wda/alert/buttons"), "text-only waits must not wait for buttons");
            assert!(
                !request.contains("/source"),
                "alert-only waits must not queue behind a blocked app tree"
            );
            assert!(!request.contains("/alert/accept") && !request.contains("/alert/dismiss"));
            None
        });
        let body = serde_json::json!({"steps":[{"kind":"wait_for","expect":{"present":[{"kind":"Alert","label":"Delete “SoundCloud”?"}]},"timeout_ms":2000}]}).to_string();
        let state = build_state_with_runner(runner.url());
        state.runner_health.lock().unwrap().actionable = false;
        state.runner_read_degraded.store(true, std::sync::atomic::Ordering::Release);
        let (status, json) = run_actions_with_state(state.clone(), &body).await;
        assert!(!state.runner_health.lock().unwrap().actionable,
            "an alert observation cannot restore input readiness");
        assert!(state.runner_read_degraded.load(std::sync::atomic::Ordering::Acquire));
        assert_eq!(status, StatusCode::OK, "{json}");
        assert_eq!(json["applied_actions"], 0);
        assert_eq!(json["steps"][0]["observation"]["source"], "alert");
    });
}

#[test]
fn alert_text_cannot_prove_other_labels_app_identity_or_absence() {
    block(async {
        let runner = mock_runner(|request, _| {
            if request.starts_with("POST /session ") {
                return Some((Duration::ZERO, SESSION.into()));
            }
            if request.contains("/alert/text") {
                return Some((Duration::ZERO, r#"{"value":"Different alert"}"#.into()));
            }
            if request.contains("/wda/alert/buttons") {
                return Some((Duration::ZERO, r#"{"value":["Cancel"]}"#.into()));
            }
            if request.contains("/source?format=json") {
                return Some((Duration::ZERO, CONTAINER_ONLY.into()));
            }
            None
        });
        for expect in [
            serde_json::json!({"present":[{"kind":"Alert","label":"Expected alert"}]}),
            serde_json::json!({"application":"Another app","present":[{"kind":"Alert","label":"Different alert"}]}),
            serde_json::json!({"present":[{"kind":"Alert","label":"Different alert"}],"absent":[{"label":"Delete"}]}),
            serde_json::json!({"present":[{"kind":"Alert","label":"Different alert","identifier":"secret-id"}]}),
        ] {
            let body = serde_json::json!({"steps":[{"kind":"wait_for","expect":expect,"timeout_ms":500,"poll_ms":100}]}).to_string();
            let (status, json) = run_actions(runner.url(), &body).await;
            assert_eq!(status, StatusCode::CONFLICT, "{json}");
            assert_eq!(json["error"], "expectation_timeout", "{json}");
        }
    });
}

#[test]
fn alert_wait_does_not_reuse_the_negative_alert_cache() {
    block(async {
        // The mock callback is Fn; the count is shared across fresh polls.
        let seen = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = seen.clone();
        let runner = mock_runner(move |request, _| {
            if request.starts_with("POST /session ") {
                return Some((Duration::ZERO, SESSION.into()));
            }
            if request.contains("/alert/text") {
                if count.fetch_add(1, std::sync::atomic::Ordering::Relaxed) == 0 {
                    let body = r#"{"value":{"error":"no such alert"}}"#;
                    return Some((Duration::ZERO, format!("HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())));
                }
                return Some((Duration::ZERO, r#"{"value":"Now present"}"#.into()));
            }
            if request.contains("/wda/alert/buttons") {
                return Some((Duration::ZERO, r#"{"value":["OK"]}"#.into()));
            }
            None
        });
        let body = serde_json::json!({"steps":[{"kind":"wait_for","expect":{"present":[{"kind":"Alert","label":"Now present"}]},"timeout_ms":1500,"poll_ms":100}]}).to_string();
        let (status, json) = run_actions(runner.url(), &body).await;
        assert_eq!(status, StatusCode::OK, "{json}");
        assert!(seen.load(std::sync::atomic::Ordering::Relaxed) >= 2);
    });
}

#[test]
fn a_private_hold_blocks_alert_waits_before_any_runner_read() {
    block(async {
        let runner = mock_runner(|request, _| panic!("private screen was read: {request}"));
        let state = build_state_with_runner(runner.url());
        *state.private_until.lock().unwrap() = Some(std::time::Instant::now() + Duration::from_secs(60));
        let body = r#"{"steps":[{"kind":"wait_for","expect":{"present":[{"kind":"Alert"}]}}]}"#;
        let (status, json) = run_actions_with_state(state, body).await;
        assert_eq!(status, StatusCode::LOCKED, "{json}");
        assert_eq!(json["error"], "screen_private");
        assert_eq!(json["applied_actions"], 0);
        assert_eq!(json["retry_safe"], true);
    });
}

#[test]
fn an_alert_read_in_flight_is_discarded_when_the_screen_turns_private() {
    block(async {
        let slot = std::sync::Arc::new(std::sync::Mutex::new(None::<std::sync::Arc<server::http::AppState>>));
        let holder = slot.clone();
        let runner = mock_runner(move |request, _| {
            if request.starts_with("POST /session ") {
                return Some((Duration::ZERO, SESSION.into()));
            }
            if request.contains("/alert/text") {
                let state = holder.lock().unwrap().clone().unwrap();
                *state.private_until.lock().unwrap() = Some(std::time::Instant::now() + Duration::from_secs(60));
                return Some((Duration::ZERO, r#"{"value":"PRIVATE SECRET"}"#.into()));
            }
            None
        });
        let state = build_state_with_runner(runner.url());
        *slot.lock().unwrap() = Some(state.clone());
        let body = r#"{"steps":[{"kind":"wait_for","expect":{"present":[{"kind":"Alert"}]}}]}"#;
        let (status, json) = run_actions_with_state(state, body).await;
        assert_eq!(status, StatusCode::LOCKED, "{json}");
        assert_eq!(json["error"], "screen_private");
        assert!(!json.to_string().contains("SECRET"), "{json}");
        *slot.lock().unwrap() = None;
    });
}

#[test]
fn single_read_waits_honor_literal_substrings_and_never_poll_or_probe() {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    for (mode, fragment, expected) in [
        ("present", "索", true),
        ("present", "不存在", false),
        ("absent", "不存在", true),
        ("absent", "索", false),
    ] {
        block(async {
            let reads = Arc::new(AtomicUsize::new(0));
            let sources = reads.clone();
            let probes = Arc::new(AtomicUsize::new(0));
            let queries = probes.clone();
            let runner = mock_runner(move |request, _| {
                if request.starts_with("POST /session ") {
                    return Some((Duration::ZERO, SESSION.into()));
                }
                if request.contains("/elements") {
                    queries.fetch_add(1, Ordering::SeqCst);
                    return Some((Duration::ZERO, r#"{"value":[]}"#.into()));
                }
                if request.contains("/source") {
                    sources.fetch_add(1, Ordering::SeqCst);
                    return Some((Duration::ZERO, PRESENT_SCREEN.into()));
                }
                None
            });
            let input=serde_json::json!({"observe":false,"steps":[{"kind":"wait_for","expect":{mode:[{"kind":"Button","label_contains":fragment}]},"timeout_ms":0,"poll_ms":50}]}).to_string();
            let (status, result) = run_actions(runner.url(), &input).await;
            assert_eq!(result["ok"], expected, "{result}");
            assert_eq!(result["applied_actions"], 0);
            assert_eq!(reads.load(Ordering::SeqCst), 1, "{result}");
            assert_eq!(probes.load(Ordering::SeqCst), 0);
            if expected {
                assert_eq!(status, StatusCode::OK);
                assert_eq!(result["steps"][0]["attempts"], 1);
                assert_eq!(result["steps"][0]["reads"], 1);
                assert_eq!(result["steps"][0]["single_read"], true);
            } else {
                assert_eq!(status, StatusCode::CONFLICT);
                assert_eq!(result["observation"]["attempts"], 1);
                assert_eq!(result["observation"]["reads"], 1);
                assert_eq!(result["observation"]["single_read"], true);
            }
        });
    }
}

#[test]
fn a_single_read_source_error_or_timeout_never_retries_or_proves_absence() {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    for slow in [false, true] {
        block(async {
            let count = Arc::new(AtomicUsize::new(0));
            let source = count.clone();
            let runner = mock_runner(move |request, _| {
                if request.starts_with("POST /session ") {
                    return Some((Duration::ZERO, SESSION.into()));
                }
                if request.contains("/source") {
                    source.fetch_add(1, Ordering::SeqCst);
                    return Some((
                        if slow {
                            Duration::from_secs(5)
                        } else {
                            Duration::ZERO
                        },
                        if slow {
                            PRESENT_SCREEN.into()
                        } else {
                            "HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into()
                        },
                    ));
                }
                None
            });
            let started = std::time::Instant::now();
            let (status,result)=run_actions(runner.url(),r#"{"observe":false,"steps":[{"kind":"wait_for","expect":{"absent":[{"label_contains":"gone"}]},"timeout_ms":0,"poll_ms":50}]}"#).await;
            assert!(started.elapsed() < Duration::from_secs(2));
            assert!(
                status.is_client_error() || status.is_server_error(),
                "{result}"
            );
            assert_eq!(result["ok"], false);
            assert_eq!(result["applied_actions"], 0);
            assert_eq!(result["observation"]["read"], false);
            assert_eq!(result["observation"]["attempts"], 1);
            assert_eq!(result["observation"]["reads"], 0);
            assert_eq!(result["observation"]["single_read"], true);
            assert_eq!(
                count.load(Ordering::SeqCst),
                1,
                "no source retry allowed: {result}"
            );
        });
    }
}

#[test]
fn invalid_contains_ocr_zero_and_hidden_single_read_budget_are_refused_before_source() {
    block(async {
        let state = build_state_with_runner("http://127.0.0.1:1");
        for body in [
            serde_json::json!({"steps":[{"kind":"wait_for","expect":{"present":[{"identifier":"save","label_contains":""}]},"timeout_ms":0}]}),
            serde_json::json!({"steps":[{"kind":"wait_for","expect":{"ocr_present":["ready"]},"timeout_ms":0}]}),
            serde_json::json!({"steps":[{"kind":"wait_for","expect":{"present":[{"label_contains":"Save"}]},"timeout_ms":0},{"kind":"wait_for","expect":{"ocr_present":["ready"]},"timeout_ms":60000}]}),
        ] {
            let (status, result) = run_actions_with_state(state.clone(), &body.to_string()).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{result}");
        }
    });
}

#[test]
fn a_single_read_wait_is_bounded_while_queued_for_the_runner() {
    block(async {
        let state = build_state_with_runner("http://127.0.0.1:1");
        let runner = state.runner.as_ref().unwrap().clone();
        let _held = runner.lock().await;
        let body = r#"{"observe":false,"steps":[{"kind":"wait_for","expect":{"present":[{"label_contains":"ready"}]},"timeout_ms":0}]}"#;
        let (status, result) =
            tokio::time::timeout(Duration::from_secs(2), run_actions_with_state(state, body))
                .await
                .expect("single read must not wait for the batch's normal75s deadline");
        assert_eq!(status, StatusCode::REQUEST_TIMEOUT);
        assert_eq!(result["error"], "batch_deadline");
        assert_eq!(result["applied_actions"], 0);
    });
}

#[test]
fn privacy_revocation_during_a_single_read_withholds_the_returned_tree() {
    block(async {
        let started = std::sync::Arc::new(tokio::sync::Notify::new());
        let signal = started.clone();
        let runner = mock_runner(move |request, _| {
            if request.starts_with("POST /session ") {
                return Some((Duration::ZERO, SESSION.into()));
            }
            if request.contains("/source") {
                signal.notify_one();
                return Some((Duration::from_millis(200), PRESENT_SCREEN.into()));
            }
            None
        });
        let state = build_state_with_runner(runner.url());
        let pending_state = state.clone();
        let worker = tokio::spawn(async move {
            run_actions_with_state(pending_state,r#"{"observe":false,"steps":[{"kind":"wait_for","expect":{"present":[{"label_contains":"索"}]},"timeout_ms":0}]}"#).await
        });
        tokio::time::timeout(Duration::from_secs(2), started.notified())
            .await
            .unwrap();
        for private in [true, false] {
            let reply = server::http::router(state.clone())
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/agent/hold")
                        .header("x-phone-owner", "wait-fixture")
                        .header("x-phone-control", "1")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(
                            serde_json::json!({"secs":if private {60} else {0},"private":private})
                                .to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(reply.status(), StatusCode::OK);
        }
        let (status, result) = tokio::time::timeout(Duration::from_secs(2), worker)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(status, StatusCode::LOCKED);
        assert_eq!(result["applied_actions"], 0);
        assert!(!result.to_string().contains("搜索"));
    });
}

#[test]
fn a_single_read_timeout_preserves_an_existing_runner_session() {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    block(async {
        let sessions = Arc::new(AtomicUsize::new(0));
        let count = sessions.clone();
        let runner = mock_runner(move |request, _| {
            if request.starts_with("POST /session ") {
                count.fetch_add(1, Ordering::SeqCst);
                return Some((Duration::ZERO, SESSION.into()));
            }
            if request.contains("/source") {
                return Some((Duration::from_secs(5), PRESENT_SCREEN.into()));
            }
            None
        });
        let state = build_state_with_runner(runner.url());
        state
            .runner
            .as_ref()
            .unwrap()
            .lock()
            .await
            .ensure_session()
            .await
            .unwrap();
        let (status,result)=run_actions_with_state(state.clone(),r#"{"observe":false,"steps":[{"kind":"wait_for","expect":{"present":[{"label_contains":"ready"}]},"timeout_ms":0}]}"#).await;
        assert_eq!(status, StatusCode::GATEWAY_TIMEOUT);
        assert_eq!(result["error"], "single_read_timeout");
        assert_eq!(result["observation"]["read"], false);
        let handle = state.runner.as_ref().unwrap().clone();
        tokio::time::timeout(Duration::from_secs(1), async {
            handle
                .lock()
                .await
                .ensure_session()
                .await
                .map(str::to_owned)
        })
        .await
        .expect("existing session must not be discarded after a deliberately short observation")
        .unwrap();
        assert_eq!(sessions.load(Ordering::SeqCst), 1);
    });
}

#[test]
fn wait_ordinals_use_producer_truncation_headers_without_losing_known_presence() {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    for (header, mode, index, expected, unproven) in [
        ("0", "absent", 1, true, false),
        ("1", "absent", 1, false, true),
        ("garbage", "absent", 1, false, true),
        ("1", "present", 0, true, false),
        ("0", "present", 1, false, false),
    ] {
        block(async {
            let calls = Arc::new(AtomicUsize::new(0));
            let count = calls.clone();
            let runner = mock_runner(move |request, _| {
                if request.starts_with("POST /session ") {
                    return Some((Duration::ZERO, SESSION.into()));
                }
                if request.contains("/source") {
                    count.fetch_add(1, Ordering::SeqCst);
                    return Some((Duration::ZERO,format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nX-IPU-Truncated: {header}\r\nX-IPU-Tree-Complete: 1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{PRESENT_SCREEN}",PRESENT_SCREEN.len())));
                }
                None
            });
            let input=serde_json::json!({"observe":false,"steps":[{"kind":"wait_for","expect":{mode:[{"kind":"Button","label_contains":"索","index":index}]},"timeout_ms":0,"poll_ms":50}]}).to_string();
            let (_, result) = run_actions(runner.url(), &input).await;
            assert_eq!(result["ok"], expected, "{result}");
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            let observation = if expected {
                &result["steps"][0]["observation"]
            } else {
                &result["observation"]
            };
            assert_eq!(
                observation[format!("{mode}_unproven")],
                if unproven {
                    serde_json::json!([0])
                } else {
                    serde_json::json!([])
                }
            );
            assert_eq!(
                observation[format!("{mode}_counts")][0]["required_matches"],
                index + 1
            );
            assert_eq!(observation[format!("{mode}_counts")][0]["known_matches"], 1);
            assert_eq!(
                observation["coverage"],
                if header == "0" {
                    "complete"
                } else if header == "1" {
                    "partial"
                } else {
                    "unknown"
                }
            );
        });
    }
}

#[test]
fn invalid_wait_index_and_indexed_actions_are_refused_before_dispatch() {
    block(async {
        let state = build_state_with_runner("http://127.0.0.1:1");
        for index in [
            serde_json::json!(200),
            serde_json::json!(-1),
            serde_json::json!(true),
            serde_json::Value::Null,
            serde_json::json!(1.5),
        ] {
            let input=serde_json::json!({"steps":[{"kind":"wait_for","expect":{"present":[{"label_contains":"Save","index":index}]},"timeout_ms":0}]}).to_string();
            let (status, result) = run_actions_with_state(state.clone(), &input).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{result}");
        }
        for input in [
            serde_json::json!({"steps":[{"kind":"wait_for","expect":{"present":[{"index":2}]},"timeout_ms":0}]}),
            serde_json::json!({"steps":[{"kind":"action","action":{"type":"tap_locator","locator":{"label":"Save","index":1}}}]}),
        ] {
            let (status, result) = run_actions_with_state(state.clone(), &input.to_string()).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{result}");
        }
    });
}

#[test]
fn agent_elements_exposes_native_truncation_without_changing_rows() {
    block(async {
        let runner = mock_runner(move |request, _| {
            if request.starts_with("POST /session ") {
                return Some((Duration::ZERO, SESSION.into()));
            }
            if request.contains("/source") {
                return Some((Duration::ZERO,format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nX-IPU-Truncated: 1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{PRESENT_SCREEN}",PRESENT_SCREEN.len())));
            }
            None
        });
        let state = build_state_with_runner(runner.url());
        let response = server::http::router(state)
            .oneshot(
                Request::builder()
                    .uri("/agent/elements?ocr=off")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["partial"], true);
        assert_eq!(body["elements"].as_array().unwrap().len(), 2);
        assert_eq!(body["elements"][1]["label"], "搜索");
        assert!(!body.to_string().contains("_ipu_tree_"));
    });
}

#[test]
fn legacy_or_unacknowledged_coverage_never_proves_wait_shortage() {
    block(async {
        let runner = mock_runner(move |request, _| {
            if request.starts_with("POST /session ") {
                return Some((Duration::ZERO, SESSION.into()));
            }
            if request.contains("/source") {
                return Some((Duration::ZERO,format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nX-IPU-Truncated: 0\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{OTHER_SCREEN}",OTHER_SCREEN.len())));
            }
            None
        });
        let (_,result)=run_actions(runner.url(),r#"{"observe":false,"steps":[{"kind":"wait_for","expect":{"absent":[{"label":"Save","index":1}]},"timeout_ms":0}]}"#).await;
        assert_eq!(result["ok"], false);
        assert_eq!(result["observation"]["coverage"], "unknown");
        assert_eq!(
            result["observation"]["absent_unproven"],
            serde_json::json!([0])
        );
    });
}

#[test]
fn malformed_source_is_not_a_readable_complete_snapshot() {
    block(async {
        let runner = mock_runner(move |request, _| {
            if request.starts_with("POST /session ") {
                return Some((Duration::ZERO, SESSION.into()));
            }
            if request.contains("/source") {
                return Some((Duration::ZERO, r#"{"value":[]}"#.into()));
            }
            None
        });
        let (_,result)=run_actions(runner.url(),r#"{"observe":false,"steps":[{"kind":"wait_for","expect":{"absent":[{"label":"Save"}]},"timeout_ms":0}]}"#).await;
        assert_eq!(result["ok"], false);
        assert_eq!(result["observation"]["read"], false);
    });
}

/// #447: a `wait_for` whose reads the runner refuses with 409
/// `foreground_unproven` saw a working runner that could not prove the app in
/// front. It must fail as that refusal, never mark the read path broken (the
/// daemon would then keep the runner undrivable) and never rebuild the session.
#[test]
fn an_unproven_foreground_in_wait_for_keeps_the_runner_drivable() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    for (single_read, body) in [
        (true, r#"{"steps":[{"kind":"wait_for","expect":{"absent":[{"kind":"Button","label":"搜索"}]},"timeout_ms":0}]}"#),
        (false, r#"{"steps":[{"kind":"wait_for","expect":{"absent":[{"kind":"Button","label":"搜索"}]},"timeout_ms":600,"poll_ms":100}]}"#),
    ] {
        block(async {
            let sessions = Arc::new(AtomicUsize::new(0));
            let sources = Arc::new(AtomicUsize::new(0));
            let (s, r) = (sessions.clone(), sources.clone());
            let runner = mock_runner(move |request, _| {
                if request.starts_with("POST /session ") {
                    s.fetch_add(1, Ordering::SeqCst);
                    return Some((Duration::ZERO, SESSION.to_string()));
                }
                if request.contains("/source") {
                    r.fetch_add(1, Ordering::SeqCst);
                    let body = r#"{"value":{"error":"foreground_unproven","message":"distributed hits do not prove the foreground app"}}"#;
                    return Some((Duration::ZERO, format!(
                        "HTTP/1.1 409 Conflict\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )));
                }
                Some((Duration::ZERO, r#"{"value":null}"#.to_string()))
            });
            let state = build_state_with_runner(runner.url());
            state.runner_actionable.store(true, Ordering::Release);
            let (status, json) = run_actions_with_state(state.clone(), body).await;

            assert_eq!(status, StatusCode::CONFLICT, "single_read={single_read}: {json}");
            if single_read {
                assert_eq!(json["error"], "foreground_unproven", "{json}");
            } else {
                // The window may end on a refused read or on the deadline;
                // neither is a broken read path.
                assert!(
                    json["error"] == "foreground_unproven" || json["error"] == "expectation_timeout",
                    "{json}"
                );
            }
            assert_eq!(json["outcome"], "not_sent", "{json}");
            assert_eq!(json["retry_safe"], true, "{json}");
            assert!(
                json["observation"]["read_error"].as_str().is_some_and(|e| e.contains("foreground_unproven")),
                "{json}"
            );
            assert!(sources.load(Ordering::SeqCst) >= 1, "{json}");
            assert!(
                state.runner_actionable.load(Ordering::Acquire),
                "single_read={single_read}: the runner stays drivable"
            );
            assert!(
                !state.runner_read_degraded.load(Ordering::Acquire),
                "single_read={single_read}: the read path is not marked degraded"
            );
            assert!(
                sessions.load(Ordering::SeqCst) <= 1,
                "single_read={single_read}: the refusal never rebuilt the session ({} sessions)",
                sessions.load(Ordering::SeqCst)
            );
        });
    }
}
