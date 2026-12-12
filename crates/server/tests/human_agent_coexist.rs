//! A person and an agent on one phone (#522).
//!
//! Gestures from a person's remote viewer (`ios-remote`, a `/phone` browser's
//! `web-…` name) never take or renew the owner lease and are never refused
//! because an agent holds it. For a short window after one, agent control is
//! refused `409 human_active` before anything is sent; a gesture also drops
//! the agents' element snapshots. Agent against agent stays one lease.
mod support;
use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use http_body_util::BodyExt;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use support::{block, build_state_with_runner, mock_runner, MockRunner};
use tower::ServiceExt;

const TREE: &str = r#"{"value":{"type":"XCUIElementTypeApplication","label":"App","rect":{"x":0,"y":0,"width":390,"height":844},"children":[{"type":"XCUIElementTypeButton","label":"OK","rect":{"x":20,"y":100,"width":80,"height":44},"children":[]},{"type":"XCUIElementTypeButton","label":"Dup","rect":{"x":20,"y":200,"width":80,"height":44},"children":[]},{"type":"XCUIElementTypeButton","label":"Dup","rect":{"x":20,"y":300,"width":80,"height":44},"children":[]}]}}"#;

/// A runner that answers every read, and counts every input it receives.
fn runner(inputs: Arc<AtomicUsize>) -> MockRunner {
    mock_runner(move |request, _| {
        let body = if request.starts_with("POST /session ") {
            r#"{"value":{"sessionId":"S"}}"#
        } else if request.contains("/window/size") {
            r#"{"value":{"width":390,"height":844}}"#
        } else if request.contains("/source") {
            TREE
        } else if request.contains("/alert/text") {
            r#"{"value":{"error":"no such alert","message":"no alert"}}"#
        } else if request.starts_with("POST ") && request.contains("/elements ") && request.contains("Dup") {
            r#"{"value":[{"ELEMENT":"D1"},{"ELEMENT":"D2"}]}"#
        } else if request.starts_with("POST ") && request.contains("/elements ") {
            r#"{"value":[{"ELEMENT":"OK"}]}"#
        } else if request.contains("/element/OK/rect") {
            r#"{"value":{"x":20,"y":100,"width":80,"height":44}}"#
        } else if request.contains("/element/D1/rect") {
            r#"{"value":{"x":20,"y":200,"width":80,"height":44}}"#
        } else if request.contains("/element/D2/rect") {
            r#"{"value":{"x":20,"y":300,"width":80,"height":44}}"#
        } else {
            if request.starts_with("POST ") && (request.contains("/actions ") || request.contains("/click ") || request.contains("/tap")) {
                inputs.fetch_add(1, Ordering::SeqCst);
            }
            r#"{"value":null}"#
        };
        Some((Duration::ZERO, body.to_string()))
    })
}

fn post(uri: &str, owner: &str, body: serde_json::Value) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(uri)
        .header("x-phone-control", "1")
        .header("x-phone-owner", owner)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

fn get(uri: &str, owner: &str) -> Request<Body> {
    Request::builder().uri(uri).header("x-phone-owner", owner).body(Body::empty()).unwrap()
}

/// A viewer gesture: `/control` with the short TTL the clients send.
fn gesture(owner: &str) -> Request<Body> {
    post("/control", owner, serde_json::json!({"type":"tap","x":0.5,"y":0.5,"ttl_ms":2000}))
}

fn agent_tap(owner: &str) -> Request<Body> {
    post("/agent/input", owner, serde_json::json!({"type":"tap","x":0.5,"y":0.5}))
}

async fn send(app: &axum::Router, request: Request<Body>) -> (StatusCode, axum::http::HeaderMap, serde_json::Value) {
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, headers, serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null))
}

async fn status(app: &axum::Router) -> serde_json::Value {
    send(app, get("/agent/status", "observer")).await.2
}

/// Pretend the last person's gesture was long enough ago to be over.
fn end_human_window(state: &server::http::AppState) {
    *state.last_human_input.lock().unwrap() = Some(Instant::now() - Duration::from_secs(10));
}

#[test]
fn a_viewer_gesture_goes_through_an_agent_lease_without_touching_it() {
    block(async {
        let inputs = Arc::new(AtomicUsize::new(0));
        let mock = runner(inputs.clone());
        let state = build_state_with_runner(mock.url());
        let app = server::http::router(state.clone());

        let (code, _, body) = send(&app, agent_tap("claude-1")).await;
        assert_eq!(code, StatusCode::OK, "{body}");
        let before = status(&app).await;
        assert_eq!(before["owner"], "claude-1");
        assert_eq!(before["human_active"], false);
        assert_eq!(before["last_human_input_ms_ago"], serde_json::Value::Null);
        let epoch = before["control_lease"]["owner_epoch"].clone();

        for viewer in ["ios-remote", "web-0123456789ab"] {
            let (code, _, body) = send(&app, gesture(viewer)).await;
            assert_eq!(code, StatusCode::OK, "{viewer}: {body}");
            let after = status(&app).await;
            assert_eq!(after["owner"], "claude-1", "a gesture never takes the lease: {after}");
            assert_eq!(after["control_lease"]["owner_epoch"], epoch, "nor revokes it");
            assert_eq!(after["human_active"], true);
            let left = after["human_active_ms_left"].as_u64().unwrap();
            assert!(left > 0 && left <= 3_000, "{after}");
            assert!(after["last_human_input_ms_ago"].as_u64().unwrap() < 3_000, "{after}");
        }
        assert_eq!(inputs.load(Ordering::SeqCst), 3);
    });
}

#[test]
fn agent_control_waits_out_the_human_window_then_goes_through() {
    block(async {
        let inputs = Arc::new(AtomicUsize::new(0));
        let mock = runner(inputs.clone());
        let state = build_state_with_runner(mock.url());
        let app = server::http::router(state.clone());

        assert_eq!(send(&app, agent_tap("claude-1")).await.0, StatusCode::OK);
        assert_eq!(send(&app, gesture("ios-remote")).await.0, StatusCode::OK);
        let sent = inputs.load(Ordering::SeqCst);

        let batch = serde_json::json!({"steps":[{"kind":"action","action":{"type":"tap","x":0.5,"y":0.5}}]});
        for request in [agent_tap("claude-1"), post("/agent/actions", "claude-1", batch.clone()),
            post("/agent/input", "claude-1", serde_json::json!({"type":"launch_app","bundle":"com.apple.Preferences"}))] {
            let (code, headers, body) = send(&app, request).await;
            assert_eq!(code, StatusCode::CONFLICT, "{body}");
            assert_eq!(body["error"], "human_active");
            assert_eq!(body["outcome"], "not_sent");
            assert_eq!(body["retry_safe"], true);
            let wait = body["retry_after_ms"].as_u64().unwrap();
            assert!(wait > 0 && wait <= 3_000, "{body}");
            let header = headers.get(header::RETRY_AFTER).unwrap().to_str().unwrap();
            assert!(matches!(header, "1" | "2" | "3"), "{header}");
        }
        assert_eq!(inputs.load(Ordering::SeqCst), sent, "nothing reached the phone");
        assert_eq!(status(&app).await["owner"], "claude-1", "the refusal kept the agent's lease");

        // A person's own browser replaying a flow is that person: never
        // human_active. Here another session holds the lease: phone_owned.
        let (code, _, body) = send(&app, post("/agent/actions", "web-0123456789ab", batch.clone())).await;
        assert_eq!(code, StatusCode::CONFLICT);
        assert_eq!(body["error"], "phone_owned", "{body}");

        end_human_window(&state);
        let after = status(&app).await;
        assert_eq!(after["human_active"], false);
        assert_eq!(after["human_active_ms_left"], 0);
        let (code, _, body) = send(&app, agent_tap("claude-1")).await;
        assert_eq!(code, StatusCode::OK, "{body}");
        assert_eq!(inputs.load(Ordering::SeqCst), sent + 1);
    });
}

#[test]
fn a_viewers_own_flow_replay_does_not_wait_out_its_gesture() {
    block(async {
        let inputs = Arc::new(AtomicUsize::new(0));
        let mock = runner(inputs.clone());
        let state = build_state_with_runner(mock.url());
        let app = server::http::router(state.clone());

        assert_eq!(send(&app, gesture("web-0123456789ab")).await.0, StatusCode::OK);
        assert_eq!(status(&app).await["human_active"], true);
        let batch = serde_json::json!({"steps":[{"kind":"action","action":{"type":"tap","x":0.5,"y":0.5}}]});
        let (code, _, body) = send(&app, post("/agent/actions", "web-0123456789ab", batch)).await;
        assert_eq!(code, StatusCode::OK, "{body}");
        assert_eq!(inputs.load(Ordering::SeqCst), 2);
    });
}

#[test]
fn a_gesture_makes_the_agents_element_snapshot_stale() {
    block(async {
        let inputs = Arc::new(AtomicUsize::new(0));
        let mock = runner(inputs.clone());
        let state = build_state_with_runner(mock.url());
        let app = server::http::router(state.clone());

        let (code, _, elements) = send(&app, get("/agent/elements", "claude-1")).await;
        assert_eq!(code, StatusCode::OK, "{elements}");
        let snapshot = elements["snapshot"].as_str().unwrap().to_string();
        let index = elements["elements"].as_array().unwrap().iter()
            .position(|row| row["label"] == "OK").unwrap();
        let tap = || post("/agent/input", "claude-1",
            serde_json::json!({"type":"tap","element":index,"snapshot":snapshot}));
        let (code, _, body) = send(&app, tap()).await;
        assert_eq!(code, StatusCode::OK, "the snapshot is good before the gesture: {body}");

        assert_eq!(send(&app, gesture("ios-remote")).await.0, StatusCode::OK);
        end_human_window(&state);
        let sent = inputs.load(Ordering::SeqCst);
        let (code, _, body) = send(&app, tap()).await;
        assert_eq!(code, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"], "stale_element_snapshot");
        assert_eq!(body["outcome"], "not_sent");
        assert_eq!(inputs.load(Ordering::SeqCst), sent, "the stale tap was not sent");

        // Reading again serves the same tree under the same token; now it taps.
        let (_, _, reread) = send(&app, get("/agent/elements", "claude-1")).await;
        assert_eq!(reread["snapshot"], snapshot.as_str());
        let (code, _, body) = send(&app, tap()).await;
        assert_eq!(code, StatusCode::OK, "{body}");
        assert_eq!(inputs.load(Ordering::SeqCst), sent + 1);
    });
}

#[test]
fn agent_against_agent_is_still_one_lease_even_while_a_person_drives() {
    block(async {
        let inputs = Arc::new(AtomicUsize::new(0));
        let mock = runner(inputs.clone());
        let state = build_state_with_runner(mock.url());
        let app = server::http::router(state.clone());

        assert_eq!(send(&app, agent_tap("claude-1")).await.0, StatusCode::OK);
        let (code, _, body) = send(&app, agent_tap("claude-2")).await;
        assert_eq!(code, StatusCode::CONFLICT);
        assert_eq!(body["error"], "phone_owned");
        assert_eq!(body["owner"], "claude-1");

        // In the window the second agent still hears phone_owned: waiting the
        // window out would not get it the phone.
        assert_eq!(send(&app, gesture("ios-remote")).await.0, StatusCode::OK);
        let (code, _, body) = send(&app, agent_tap("claude-2")).await;
        assert_eq!(code, StatusCode::CONFLICT);
        assert_eq!(body["error"], "phone_owned", "{body}");
        assert_eq!(status(&app).await["owner"], "claude-1");
    });
}

#[test]
fn a_person_stops_a_running_batch_before_its_next_step() {
    block(async {
        let inputs = Arc::new(AtomicUsize::new(0));
        let mock = runner(inputs.clone());
        let state = build_state_with_runner(mock.url());
        let app = server::http::router(state.clone());

        let tap = serde_json::json!({"kind":"action","action":{"type":"tap","x":0.5,"y":0.5}});
        let batch = post("/agent/actions", "claude-1",
            serde_json::json!({"steps":[tap, {"kind":"pause","ms":800}, tap]}));
        let person = async {
            // Once the first tap has landed, during the pause.
            while inputs.load(Ordering::SeqCst) < 1 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            send(&app, gesture("ios-remote")).await
        };
        let ((code, headers, body), (person_code, _, person_body)) = tokio::join!(send(&app, batch), person);
        assert_eq!(code, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"], "human_active");
        // Stopped before the pause or the second tap, never after it.
        assert!(matches!(body["failed_step"].as_u64(), Some(1 | 2)), "{body}");
        assert_eq!(body["applied_actions"], 1);
        assert_eq!(body["outcome"], "not_sent");
        assert_eq!(body["batch_outcome"], "partially_applied");
        assert_eq!(body["retry_safe"], false, "a partial batch is never replayed");
        assert!(body["retry_after_ms"].as_u64().unwrap() > 0, "{body}");
        assert!(headers.contains_key(header::RETRY_AFTER));
        // The person's tap waited for the batch's runner turn and then landed.
        assert_eq!(person_code, StatusCode::OK, "{person_body}");
        assert_eq!(inputs.load(Ordering::SeqCst), 2);
    });
}

/// The observer half of #522: reads by a session that does not own the phone
/// work and change nothing about the owner's lease or snapshot.
#[test]
fn a_second_session_reads_while_another_owns_without_disturbing_it() {
    block(async {
        let inputs = Arc::new(AtomicUsize::new(0));
        let mock = runner(inputs.clone());
        let state = build_state_with_runner(mock.url());
        let app = server::http::router(state.clone());

        let (code, _, elements) = send(&app, get("/agent/elements", "claude-1")).await;
        assert_eq!(code, StatusCode::OK, "{elements}");
        let snapshot = elements["snapshot"].as_str().unwrap().to_string();
        let index = elements["elements"].as_array().unwrap().iter()
            .position(|row| row["label"] == "OK").unwrap();
        assert_eq!(send(&app, agent_tap("claude-1")).await.0, StatusCode::OK);
        let before = status(&app).await;
        assert_eq!(before["owner"], "claude-1");

        let (code, _, observed) = send(&app, get("/agent/elements", "watcher")).await;
        assert_eq!(code, StatusCode::OK, "{observed}");
        assert!(observed["elements"].as_array().is_some_and(|rows| !rows.is_empty()));
        let (code, _, watched) = send(&app, get("/agent/status", "watcher")).await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(watched["owner"], "claude-1");
        assert_eq!(watched["control_lease"]["owner_epoch"], before["control_lease"]["owner_epoch"]);

        assert!(state.element_snapshots.lock().unwrap().iter().any(|(id, _)| *id == snapshot),
            "the observer's read kept the owner's snapshot");
        let (code, _, body) = send(&app, post("/agent/input", "claude-1",
            serde_json::json!({"type":"tap","element":index,"snapshot":snapshot}))).await;
        assert_eq!(code, StatusCode::OK, "the owner's snapshot survived the observer: {body}");
    });
}

#[test]
fn another_sessions_read_does_not_refresh_a_stale_snapshot() {
    block(async {
        let inputs = Arc::new(AtomicUsize::new(0));
        let mock = runner(inputs.clone());
        let state = build_state_with_runner(mock.url());
        let app = server::http::router(state.clone());

        let (_, _, elements) = send(&app, get("/agent/elements", "claude-1")).await;
        let snapshot = elements["snapshot"].as_str().unwrap().to_string();
        let index = elements["elements"].as_array().unwrap().iter()
            .position(|row| row["label"] == "OK").unwrap();
        assert_eq!(send(&app, gesture("ios-remote")).await.0, StatusCode::OK);
        // A watcher reads the very same tree: same content, same token.
        let (_, _, watched) = send(&app, get("/agent/elements", "watcher")).await;
        assert_eq!(watched["snapshot"], snapshot.as_str());
        end_human_window(&state);

        let tap = || post("/agent/input", "claude-1",
            serde_json::json!({"type":"tap","element":index,"snapshot":snapshot}));
        let (code, _, body) = send(&app, tap()).await;
        assert_eq!(code, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"], "stale_element_snapshot");
        send(&app, get("/agent/elements", "claude-1")).await;
        assert_eq!(send(&app, tap()).await.0, StatusCode::OK, "its own read makes it current");
    });
}

#[test]
fn an_ambiguity_answers_snapshot_goes_stale_after_a_gesture() {
    block(async {
        let inputs = Arc::new(AtomicUsize::new(0));
        let mock = runner(inputs.clone());
        let state = build_state_with_runner(mock.url());
        let app = server::http::router(state.clone());

        let (code, _, body) = send(&app, post("/agent/input", "claude-1",
            serde_json::json!({"type":"tap","label":"Dup"}))).await;
        assert_eq!(code, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["error"], "ambiguous_element_label");
        let snapshot = body["snapshot"].as_str().expect("candidates carry a snapshot").to_string();
        let index = body["matches"][0]["index"].as_u64().unwrap();
        let tap = || post("/agent/input", "claude-1",
            serde_json::json!({"type":"tap","element":index,"snapshot":snapshot}));

        assert_eq!(send(&app, gesture("ios-remote")).await.0, StatusCode::OK);
        end_human_window(&state);
        let sent = inputs.load(Ordering::SeqCst);
        let (code, _, body) = send(&app, tap()).await;
        assert_eq!(code, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"], "stale_element_snapshot");
        assert_eq!(inputs.load(Ordering::SeqCst), sent);
    });
}

#[test]
fn an_ambiguity_answers_snapshot_still_taps_without_a_gesture() {
    block(async {
        let inputs = Arc::new(AtomicUsize::new(0));
        let mock = runner(inputs.clone());
        let state = build_state_with_runner(mock.url());
        let app = server::http::router(state.clone());
        // A gesture long ago: the generation is past zero, the window over.
        assert_eq!(send(&app, gesture("ios-remote")).await.0, StatusCode::OK);
        end_human_window(&state);

        let (_, _, body) = send(&app, post("/agent/input", "claude-1",
            serde_json::json!({"type":"tap","label":"Dup"}))).await;
        assert_eq!(body["error"], "ambiguous_element_label", "{body}");
        let snapshot = body["snapshot"].as_str().unwrap().to_string();
        let index = body["matches"][0]["index"].as_u64().unwrap();
        let (code, _, body) = send(&app, post("/agent/input", "claude-1",
            serde_json::json!({"type":"tap","element":index,"snapshot":snapshot}))).await;
        assert_eq!(code, StatusCode::OK, "{body}");
    });
}

/// A read that started before a gesture ended carries the older generation,
/// even though it registers its snapshot afterwards.
#[test]
fn a_read_in_flight_across_a_gesture_hands_out_a_stale_snapshot() {
    block(async {
        let inputs = Arc::new(AtomicUsize::new(0));
        let slow_first_source = Arc::new(AtomicUsize::new(0));
        let counted = inputs.clone();
        let mock = mock_runner(move |request, _| {
            let delay = if request.contains("/source") && slow_first_source.fetch_add(1, Ordering::SeqCst) == 0 {
                Duration::from_millis(400)
            } else { Duration::ZERO };
            let body = if request.starts_with("POST /session ") { r#"{"value":{"sessionId":"S"}}"# }
                else if request.contains("/window/size") { r#"{"value":{"width":390,"height":844}}"# }
                else if request.contains("/source") { TREE }
                else if request.contains("/alert/text") { r#"{"value":{"error":"no such alert","message":"no alert"}}"# }
                else if request.starts_with("POST ") && request.contains("/elements ") { r#"{"value":[{"ELEMENT":"OK"}]}"# }
                else if request.contains("/element/OK/rect") { r#"{"value":{"x":20,"y":100,"width":80,"height":44}}"# }
                else {
                    if request.starts_with("POST ") && request.contains("/click") { counted.fetch_add(1, Ordering::SeqCst); }
                    r#"{"value":null}"#
                };
            Some((delay, body.to_string()))
        });
        let state = build_state_with_runner(mock.url());
        let app = server::http::router(state.clone());

        let read = send(&app, get("/agent/elements", "claude-1"));
        let gesture_ends = async {
            tokio::time::sleep(Duration::from_millis(150)).await;
            // What a viewer gesture does when it ends.
            state.human_generation.fetch_add(1, Ordering::AcqRel);
        };
        let ((code, _, elements), ()) = tokio::join!(read, gesture_ends);
        assert_eq!(code, StatusCode::OK, "{elements}");
        let snapshot = elements["snapshot"].as_str().unwrap().to_string();
        let index = elements["elements"].as_array().unwrap().iter()
            .position(|row| row["label"] == "OK").unwrap();
        let (code, _, body) = send(&app, post("/agent/input", "claude-1",
            serde_json::json!({"type":"tap","element":index,"snapshot":snapshot}))).await;
        assert_eq!(code, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"], "stale_element_snapshot");
        assert_eq!(inputs.load(Ordering::SeqCst), 0);
    });
}

/// Once a gesture has happened, every surface that hands out a snapshot still
/// hands out one this caller can act on.
#[test]
fn snapshots_handed_out_after_a_gesture_stay_usable() {
    block(async {
        let inputs = Arc::new(AtomicUsize::new(0));
        let mock = runner(inputs.clone());
        let state = build_state_with_runner(mock.url());
        let app = server::http::router(state.clone());
        assert_eq!(send(&app, gesture("ios-remote")).await.0, StatusCode::OK);
        end_human_window(&state);

        let (_, _, elements) = send(&app, get("/agent/elements", "claude-1")).await;
        let index = elements["elements"].as_array().unwrap().iter()
            .position(|row| row["label"] == "OK").unwrap();
        let tap = |snapshot: &str| post("/agent/input", "claude-1",
            serde_json::json!({"type":"tap","element":index,"snapshot":snapshot}));

        // An observed single action.
        let (code, _, observed) = send(&app, post("/agent/input?return=delta", "claude-1",
            serde_json::json!({"type":"tap","label":"OK"}))).await;
        assert_eq!(code, StatusCode::OK, "{observed}");
        let snapshot = observed["snapshot"].as_str().expect("observed input carries a snapshot").to_string();
        let (code, _, body) = send(&app, tap(&snapshot)).await;
        assert_eq!(code, StatusCode::OK, "observed input: {body}");

        // An observed batch.
        let (code, _, batch) = send(&app, post("/agent/actions", "claude-1",
            serde_json::json!({"steps":[{"kind":"action","action":{"type":"tap","label":"OK"}}],"observe":true}))).await;
        assert_eq!(code, StatusCode::OK, "{batch}");
        let snapshot = batch["snapshot"].as_str().expect("observed batch carries a snapshot").to_string();
        let (code, _, body) = send(&app, tap(&snapshot)).await;
        assert_eq!(code, StatusCode::OK, "observed batch: {body}");
        let (code, _, body) = send(&app, post("/agent/actions", "claude-1",
            serde_json::json!({"steps":[{"kind":"action","action":{"type":"tap","element":index,"snapshot":snapshot}}]}))).await;
        assert_eq!(code, StatusCode::OK, "batch step: {body}");
    });
}

#[test]
fn a_refused_viewer_request_does_not_pause_agents() {
    block(async {
        let inputs = Arc::new(AtomicUsize::new(0));
        let mock = runner(inputs.clone());
        let state = build_state_with_runner(mock.url());
        let app = server::http::router(state.clone());

        assert_eq!(send(&app, agent_tap("claude-1")).await.0, StatusCode::OK);
        let sent = inputs.load(Ordering::SeqCst);
        // Seen on a real phone: a gesture refused before dispatch (here a
        // deadline the daemon will not accept) still paused the agent.
        for body in [serde_json::json!({"type":"tap","x":0.5,"y":0.5,"ttl_ms":600000}),
            serde_json::json!({"type":"tap","x":0.5,"y":0.5})] {
            let (code, _, refused) = send(&app, post("/control", "web-0123456789ab", body)).await;
            assert_eq!(code, StatusCode::BAD_REQUEST, "{refused}");
        }
        assert_eq!(inputs.load(Ordering::SeqCst), sent, "the refused gestures sent nothing");
        let now = status(&app).await;
        assert_eq!(now["human_active"], false, "{now}");
        assert_eq!(now["last_human_input_ms_ago"], serde_json::Value::Null, "{now}");
        let (code, _, body) = send(&app, agent_tap("claude-1")).await;
        assert_eq!(code, StatusCode::OK, "the agent is not paused: {body}");
    });
}
