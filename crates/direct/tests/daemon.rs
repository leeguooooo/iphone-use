//! The daemon's own client against the direct channel, with a made-up phone.

use axum::{body::Body, http::Request};
use direct::{
    gesture::Stroke,
    http::Server,
    phone::{Button, Phone, Trouble},
    tree::{Element, Rect, Tree},
    typing::Typed,
};
use server::{
    runner::{CheckedTapOutcome, RunnerClient, RunnerHttpError},
    runner_token::{self, TokenSource},
};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tower::ServiceExt as _;

#[derive(Clone, Default)]
struct Fake(Arc<Mutex<Scene>>);

#[derive(Default)]
struct Scene {
    elements: Vec<Element>,
    /// What the phone was asked to do, besides reading.
    sent: Vec<String>,
    reads: usize,
    locked: bool,
    /// The outcome of all input, if not success.
    trouble: Option<Trouble>,
    touch_takes: Duration,
}

impl Fake {
    fn scene<T>(&self, with: impl FnOnce(&mut Scene) -> T) -> T {
        with(&mut self.0.lock().unwrap())
    }

    fn sent(&self) -> Vec<String> {
        self.scene(|scene| scene.sent.clone())
    }

    async fn act(&self, what: String) -> Result<(), Trouble> {
        self.scene(|scene| {
            scene.sent.push(what);
            scene.trouble.clone().map_or(Ok(()), Err)
        })
    }
}

impl Phone for Fake {
    async fn locked(&mut self) -> Result<bool, Trouble> {
        Ok(self.scene(|scene| scene.locked))
    }

    async fn tree(&mut self) -> Result<Tree, Trouble> {
        self.scene(|scene| {
            scene.reads += 1;
            if scene.elements.is_empty() { return Err(Trouble::Unread("the phone is not connected by USB".into())) }
            Ok(Tree { elements: scene.elements.clone(), whole: true })
        })
    }

    async fn screenshot(&mut self) -> Result<Vec<u8>, Trouble> {
        Ok(b"\x89PNG picture".to_vec())
    }

    async fn bundles(&mut self, pids: Vec<u64>) -> Result<Vec<Option<String>>, Trouble> {
        Ok(pids.iter().map(|pid| (*pid == 7).then(|| "com.apple.Preferences".into())).collect())
    }

    async fn touch(&mut self, strokes: Vec<Stroke>, _: (f64, f64)) -> Result<(), Trouble> {
        let takes = self.scene(|scene| scene.touch_takes);
        self.scene(|scene| scene.sent.push("finger down".into()));
        tokio::time::sleep(takes).await;
        let ends: Vec<_> = strokes.iter().map(|stroke| (stroke.at(stroke.start()), stroke.at(stroke.end()))).collect();
        self.act(format!("touch {ends:?}")).await
    }

    async fn enter(&mut self, typed: Vec<Typed>) -> Result<(), Trouble> {
        self.act(format!("enter {typed:?}")).await
    }

    async fn press(&mut self, button: Button) -> Result<(), Trouble> {
        self.act(format!("press {button:?}")).await
    }

    async fn launch(&mut self, bundle: String) -> Result<(), Trouble> {
        self.act(format!("launch {bundle}")).await
    }

    async fn quit(&mut self, bundle: String) -> Result<bool, Trouble> {
        self.act(format!("quit {bundle}")).await.map(|()| true)
    }

    async fn rest(&mut self, _: bool) {}
}

fn element(object: u64, kind: &'static str, label: &str, [x, y, w, h]: [f64; 4]) -> Element {
    Element {
        key: (7, object),
        parent: (object > 1).then_some(0),
        kind,
        label: Some(label.into()),
        value: None,
        placeholder: None,
        identifier: None,
        frame: Some(Rect { x, y, w, h }),
        enabled: true,
        selected: false,
        editing: false,
    }
}

const APP: [f64; 4] = [0.0, 0.0, 390.0, 844.0];
const ROW: [f64; 4] = [0.0, 300.0, 390.0, 44.0];

fn settings() -> Vec<Element> {
    vec![element(1, "Application", "Settings", APP), element(2, "Button", "General", ROW), element(3, "SearchField", "Search", [28.0, 778.0, 334.0, 28.0])]
}

struct Setup {
    phone: Fake,
    client: RunnerClient,
    server: Server<Fake>,
    url: String,
    dir: tempfile::TempDir,
}

async fn setup() -> Setup {
    let phone = Fake::default();
    phone.scene(|scene| scene.elements = settings());
    let dir = tempfile::tempdir().unwrap();
    runner_token::rotate(dir.path()).unwrap();
    let server = Server::new(phone.clone(), runner_token::path_in(dir.path()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let router = server.router();
    tokio::spawn(async move { axum::serve(listener, router).await });
    let client = client(&url, &dir);
    Setup { phone, client, server, url, dir }
}

fn client(url: &str, dir: &tempfile::TempDir) -> RunnerClient {
    RunnerClient::new(url).unwrap().with_runner_auth(TokenSource::at(dir.path()))
}

fn nothing_sent(error: &anyhow::Error) -> bool {
    error.downcast_ref::<RunnerHttpError>().is_some_and(RunnerHttpError::nothing_sent)
}

#[tokio::test]
async fn the_daemon_finds_the_phone_ready_and_reads_its_screen() {
    let Setup { phone, mut client, server: _server, dir: _dir, .. } = setup().await;
    let health = client.probe_health().await;
    assert!(health.up && health.actionable && health.locked == Some(false));
    let snapshot = client.element_snapshot().await.unwrap();
    assert!(snapshot.coverage.is_complete());
    let rows: Vec<_> = snapshot.rows.iter().map(|row| (row.kind.as_str(), row.label.as_str(), row.rect)).collect();
    assert!(rows.contains(&("Button", "General", ROW)), "{rows:?}");
    assert_eq!(client.active_bundle().await.unwrap().as_deref(), Some("com.apple.Preferences"));
    assert_eq!(client.window_size().await.unwrap(), (390.0, 844.0));
    assert_eq!(client.alert_summary().await.unwrap(), None);
    assert!(client.screenshot_png().await.unwrap().starts_with(b"\x89PNG"));
    assert!(phone.sent().is_empty(), "reading sends nothing");
}

#[tokio::test]
async fn a_locked_or_missing_phone_is_not_ready() {
    let Setup { phone, mut client, server: _server, dir: _dir, .. } = setup().await;
    phone.scene(|scene| scene.locked = true);
    let health = client.probe_health().await;
    assert!(health.up && !health.actionable && health.locked == Some(true));
    phone.scene(|scene| (scene.locked, scene.elements) = (false, vec![]));
    assert!(!client.probe_health().await.actionable);
    let refused = client.tap_point(10.0, 10.0).await.unwrap_err();
    assert!(nothing_sent(&refused), "{refused:#}");
}

#[tokio::test]
async fn taps_by_label_point_and_checked_frame_arrive_once() {
    let Setup { phone, mut client, server: _server, dir: _dir, .. } = setup().await;
    client.click_label("General").await.unwrap();
    let tap = "touch [((195.0, 322.0), (195.0, 322.0))]";
    assert_eq!(phone.sent(), ["finger down", tap]);

    let query = "type == 'XCUIElementTypeButton' AND (label == 'General' OR name == 'General') AND visible == 1";
    let found = client.find_element_matches("predicate string", query).await.unwrap();
    assert!(found.coverage.is_complete() && found.ids.len() == 1);
    let id = &found.ids[0];
    assert_eq!(client.element_rect(id).await.unwrap(), ROW);
    let target = |label: &str| serde_json::json!({"label": label, "kind": "Button", "enabled": true});
    let outcome = client.checked_element_tap(id, ROW, Some((50.0, 310.0)), &target("General")).await.unwrap();
    assert_eq!(outcome, CheckedTapOutcome::Applied);
    assert_eq!(phone.sent()[3], "touch [((50.0, 310.0), (50.0, 310.0))]");

    // Something else than what the caller saw is not tapped.
    let moved = [0.0, 200.0, 390.0, 44.0];
    assert_eq!(client.checked_element_tap(id, moved, None, &target("General")).await.unwrap(), CheckedTapOutcome::TargetChanged);
    assert_eq!(client.checked_element_tap(id, ROW, None, &target("Other")).await.unwrap(), CheckedTapOutcome::TargetChanged);
    phone.scene(|scene| scene.elements[1].label = Some("Privacy".into()));
    tokio::time::sleep(Duration::from_millis(1600)).await;
    assert_eq!(client.checked_element_tap(id, ROW, None, &target("General")).await.unwrap(), CheckedTapOutcome::TargetChanged);
    assert!(client.click_element(id).await.is_err());
    assert_eq!(phone.sent().len(), 4);
}

#[tokio::test]
async fn drags_keep_their_direction_and_points_off_the_screen_are_refused() {
    let Setup { phone, mut client, server: _server, dir: _dir, .. } = setup().await;
    client.scroll(195.0, 600.0, 195.0, 300.0, 600).await.unwrap();
    client.longpress_point(195.0, 322.0, 800).await.unwrap();
    assert_eq!(phone.sent()[1], "touch [((195.0, 600.0), (195.0, 300.0))]");
    assert_eq!(phone.sent()[3], "touch [((195.0, 322.0), (195.0, 322.0))]");
    for refused in [client.tap_point(195.0, 900.0).await, client.hold_points(&[(1.0, 1.0), (9.0, 9.0)], 100).await] {
        assert!(nothing_sent(&refused.unwrap_err()));
    }
    phone.scene(|scene| scene.elements[0].frame = Some(Rect { x: 0.0, y: 0.0, w: 844.0, h: 390.0 }));
    client.launch_app("com.apple.Preferences").await.unwrap();
    assert!(nothing_sent(&client.tap_point(10.0, 10.0).await.unwrap_err()), "a phone held sideways");
    assert_eq!(phone.sent().len(), 5);
}

#[tokio::test]
async fn text_goes_only_where_the_keyboard_is() {
    let Setup { phone, mut client, server: _server, dir: _dir, .. } = setup().await;
    assert!(nothing_sent(&client.keys("你好").await.unwrap_err()));
    assert!(nothing_sent(&client.named_key("return").await.unwrap_err()));
    assert!(phone.sent().is_empty());
    phone.scene(|scene| scene.elements[2].editing = true);
    tokio::time::sleep(Duration::from_millis(1600)).await;
    client.keys("你好").await.unwrap();
    client.named_key("return").await.unwrap();
    assert_eq!(phone.sent(), [r#"enter [Paste("你好")]"#, "enter [Keys([40])]"]);
    client.clear_active().await.unwrap();
    assert_eq!(phone.sent()[2], "enter [Keys([227, 4]), Keys([42])]");
}

#[tokio::test]
async fn apps_and_home() {
    let Setup { phone, mut client, server: _server, dir: _dir, .. } = setup().await;
    client.launch_app("com.example.a").await.unwrap();
    assert!(client.terminate_app("com.example.a").await.unwrap());
    client.press_home().await.unwrap();
    assert_eq!(phone.sent(), ["launch com.example.a", "quit com.example.a", "press Home"]);
    assert!(client.open_url("https://example.com").await.is_err());
}

#[tokio::test]
async fn input_that_may_have_arrived_is_not_called_unsent_and_not_repeated() {
    let Setup { phone, mut client, server: _server, dir: _dir, .. } = setup().await;
    phone.scene(|scene| scene.trouble = Some(Trouble::MaybeSent("the connection broke".into())));
    let error = client.tap_point(10.0, 10.0).await.unwrap_err();
    assert!(!nothing_sent(&error) && format!("{error:#}").contains("may have reached"), "{error:#}");
    assert_eq!(phone.sent().iter().filter(|sent| sent.starts_with("touch")).count(), 1);
    phone.scene(|scene| scene.trouble = Some(Trouble::NotSent("no input session".into())));
    assert!(nothing_sent(&client.tap_point(10.0, 10.0).await.unwrap_err()));
}

#[tokio::test]
async fn a_caller_that_leaves_does_not_leave_a_finger_down_or_a_tap_behind() {
    let Setup { phone, client: mut first, url, dir, server } = setup().await;
    first.window_size().await.unwrap();
    phone.scene(|scene| scene.touch_takes = Duration::from_millis(700));
    let mut second = client(&url, &dir);
    second.window_size().await.unwrap();
    let begun = async {
        let _ = tokio::time::timeout(Duration::from_millis(200), first.tap_point(10.0, 10.0)).await;
    };
    let waiting = async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let _ = tokio::time::timeout(Duration::from_millis(300), second.tap_point(20.0, 20.0)).await;
    };
    tokio::join!(begun, waiting);
    assert_eq!(phone.sent(), ["finger down"], "still under way");
    // Closing waits for the first touch; the second was never begun.
    server.close().await;
    tokio::time::sleep(Duration::from_millis(900)).await;
    assert_eq!(phone.sent(), ["finger down", "touch [((10.0, 10.0), (10.0, 10.0))]"]);
}

#[tokio::test]
async fn a_busy_phone_still_answers_status() {
    let Setup { phone, mut client, url, dir, server: _server } = setup().await;
    client.window_size().await.unwrap();
    assert_eq!(client.main_busy_ms().await, None);
    phone.scene(|scene| scene.touch_takes = Duration::from_millis(600));
    let other = self::client(&url, &dir);
    let ask = async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        other.main_busy_ms().await
    };
    let (tapped, busy) = tokio::join!(client.tap_point(10.0, 10.0), ask);
    tapped.unwrap();
    assert!(busy.is_some_and(|ms| ms >= 100), "{busy:?}");
    assert_eq!(client.main_busy_ms().await, None);
}

#[tokio::test]
async fn one_reading_serves_a_search_and_the_tap_after_it() {
    let Setup { phone, mut client, server: _server, dir: _dir, .. } = setup().await;
    let id = client.find_element("accessibility id", "General").await.unwrap();
    client.click_element(&id).await.unwrap();
    assert_eq!(phone.scene(|scene| scene.reads), 1);
    client.find_element("accessibility id", "General").await.unwrap();
    assert_eq!(phone.scene(|scene| scene.reads), 2, "a tap makes a reading old");
}

#[tokio::test]
async fn only_signed_requests_are_served_and_each_signature_once() {
    let Setup { phone, server, dir, .. } = setup().await;
    let ask = async |signature: Option<String>, body: &'static str| {
        let mut request = Request::post("/wda/apps/launch");
        if let Some(signature) = signature { request = request.header("authorization", signature) }
        server.router().oneshot(request.body(Body::from(body)).unwrap()).await.unwrap().status().as_u16()
    };
    const BODY: &str = r#"{"bundleId":"com.example.a"}"#;
    let sign = || TokenSource::at(dir.path()).authorization("POST", "/wda/apps/launch", BODY.as_bytes());
    assert_eq!(ask(None, BODY).await, 401);
    let signature = sign();
    assert_eq!(ask(signature.clone(), r#"{"bundleId":"com.example.b"}"#).await, 401, "another body");
    assert_eq!(ask(signature.clone(), BODY).await, 200);
    assert_eq!(ask(signature, BODY).await, 401, "used");
    let old = sign();
    runner_token::rotate(dir.path()).unwrap();
    assert_eq!(ask(old, BODY).await, 401, "another launch's token");
    assert_eq!(phone.sent(), ["launch com.example.a"]);
}
