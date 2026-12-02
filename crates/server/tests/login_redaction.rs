//! `POST /agent/login` moves credentials from the vault to the phone inside the
//! daemon. A sentinel password and username go in through a scripted `bwu`;
//! they must reach the phone (the runner's value writes and key presses) and
//! nothing else: not the HTTP responses, not an element read or diff, not the
//! flow draft, not the timing log, not a log line, not the `bwu` argv.

mod support;

use std::io::Write as _;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use http_body_util::BodyExt;
use tower::ServiceExt;

use support::{block, build_state_with_runner, mock_runner_with_apps};

const PASSWORD: &str = "SENTINEL_PASS_9zz";
const USERNAME: &str = "SENTINEL_USER_7fq@x.com";
const SESSION: &str = r#"{"value":{"sessionId":"SESSION"}}"#;

/// Fields on the scripted login page: a search box at the top, then the form.
const SEARCH_Y: f64 = 60.0;
const ACCOUNT_Y: f64 = 200.0;
const PASSWORD_Y: f64 = 260.0;
const LOGIN_Y: f64 = 380.0;
/// A second plain field some pages copy input into ("Notes").
const ECHO_Y: f64 = 440.0;
const FIELD_H: f64 = 44.0;

#[derive(Clone, Copy, PartialEq)]
enum Runner {
    /// A native form: the direct element write lands.
    Native,
    /// A web form: the direct write is acknowledged and ignored; typing into
    /// the focused field lands.
    Web,
    /// A web form whose taps focus the search box instead of the field.
    Stray,
}

#[derive(Clone, Copy)]
enum BrowserAddress { Native, PageOnly, Editing, Conflicting }

#[derive(Default)]
struct Phone {
    browser: Option<BrowserAddress>,
    redirect_after_account: bool,
    search: String,
    /// The page also copies whatever reaches the search box into a "Notes"
    /// field, so a stray value shows in two places.
    echo: bool,
    notes: String,
    account: String,
    password: String,
    focus: Option<&'static str>,
    logged_in: bool,
    /// An SMS-style login: a code field where the password field would be.
    code_form: bool,
    /// Log in was pressed (tap or click), whatever the outcome.
    login_pressed: bool,
    /// Safari zooms in on a small-font input: once the account is filled the
    /// password field moves and grows.
    zoom_on_account: bool,
    two_step: bool,
    account_submitted: bool,
    transition_reads: usize,
    never_password: bool,
    foreign_after_account: bool,
    account_submissions: usize,

    /// Element ids are handed out per lookup, as the runner does.
    lookups: usize,
    /// Every value write and key press, as the runner received it.
    received: Vec<String>,
}

impl Phone {
    fn password_ready(&self)->bool {
        !self.two_step || (self.account_submitted && self.transition_reads>=7 && !self.never_password)
    }
    fn submit(&mut self) {
        if self.two_step && !self.account_submitted {self.account_submitted=true;self.account_submissions+=1;}
        else {self.login_pressed=true;self.logged_in=self.account==USERNAME && self.password==PASSWORD;}
    }
    /// The password field's top and height, after any zoom.
    fn password_frame(&self) -> (f64, f64) {
        if self.zoom_on_account && !self.account.is_empty() {
            (PASSWORD_Y + 90.0, FIELD_H * 1.5)
        } else {
            (PASSWORD_Y, FIELD_H)
        }
    }

    fn field(&mut self, name: &str) -> &mut String {
        match name {
            "search" => &mut self.search,
            "notes" => &mut self.notes,
            "acct" => &mut self.account,
            _ => &mut self.password,
        }
    }

    fn tree(&self) -> String {
        let raw = self.native_tree();
        let Some(mode) = self.browser else { return raw; };
        let mut tree: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let root = &mut tree["value"];
        root["label"] = "Safari".into();
        let fields = root["children"].take();
        let host = if self.redirect_after_account && !self.account.is_empty() {
            "https://attacker.example.org/login"
        } else { "https://accounts.example.com/login?state=PRIVATE_URL_SENTINEL" };
        let address = serde_json::json!({"type":"XCUIElementTypeTextField","label":"Address and Search",
            "value":host,"isFocused":matches!(mode,BrowserAddress::Editing),"isVisible":true,
            "rect":{"x":20,"y":760,"width":350,"height":44}});
        let mut children = vec![serde_json::json!({"type":"XCUIElementTypeWebView","children":fields})];
        if matches!(mode,BrowserAddress::PageOnly) {
            children[0]["children"].as_array_mut().unwrap().push(address);
        } else {
            let mut addresses = vec![address];
            if matches!(mode,BrowserAddress::Conflicting) {
                addresses.push(serde_json::json!({"type":"XCUIElementTypeButton","label":"Address",
                    "value":"https://other.example.org","rect":{"x":20,"y":20,"width":350,"height":44}}));
            }
            children.push(serde_json::json!({"type":"XCUIElementTypeToolbar","children":addresses}));
        }
        root["children"] = children.into();
        tree.to_string()
    }

    fn native_tree(&self) -> String {
        if self.logged_in {
            return r#"{"value":{"type":"XCUIElementTypeApplication","label":"Shop",
                "rect":{"x":0,"y":0,"width":390,"height":844},"children":[
                  {"type":"XCUIElementTypeStaticText","label":"Welcome back",
                   "rect":{"x":20,"y":120,"width":350,"height":30},"children":[]}
                ]}}"#
                .to_string();
        }
        let value = |text: &str| {
            if text.is_empty() {
                String::new()
            } else {
                format!(r#""value":{},"#, serde_json::to_string(text).unwrap())
            }
        };
        let second = if !self.password_ready() {String::new()} else if self.code_form {
            format!(
                r#"{{"type":"XCUIElementTypeTextField","label":"","placeholderValue":"Verification code",
                "rect":{{"x":20,"y":{PASSWORD_Y},"width":350,"height":{FIELD_H}}},"isEnabled":true,"children":[]}},"#
            )
        } else {
            let (top, height) = self.password_frame();
            format!(
                r#"{{"type":"XCUIElementTypeSecureTextField","label":"","placeholderValue":"Password",{password}
                "rect":{{"x":20,"y":{top},"width":350,"height":{height}}},"isEnabled":true,"children":[]}},"#,
                // The worst case: the runner reporting the password itself.
                password = value(&self.password),
            )
        };
        format!(
            r#"{{"value":{{"type":"XCUIElementTypeApplication","label":"{app_name}",
            "rect":{{"x":0,"y":0,"width":390,"height":844}},"children":[
              {{"type":"XCUIElementTypeTextField","label":"","placeholderValue":"Search",{search}
                "rect":{{"x":20,"y":{SEARCH_Y},"width":350,"height":{FIELD_H}}},"isEnabled":true,"children":[]}},
              {{"type":"XCUIElementTypeTextField","label":"","placeholderValue":"Email",{account}
                "rect":{{"x":20,"y":{ACCOUNT_Y},"width":350,"height":{FIELD_H}}},"isEnabled":true,"children":[]}},
              {second}
              {{"type":"XCUIElementTypeButton","label":"Forgot password",
                "rect":{{"x":20,"y":320,"width":350,"height":{FIELD_H}}},"isEnabled":true,"children":[]}},
              {{"type":"XCUIElementTypeButton","label":"{submit}",
                "rect":{{"x":20,"y":{LOGIN_Y},"width":350,"height":{FIELD_H}}},"isEnabled":true,"children":[]}}{notes}
            ]}}}}"#,
            app_name=if self.foreign_after_account && self.password_ready() {"Unrelated"} else {"Shop"},
            submit=if self.two_step && !self.password_ready() {if self.account_submitted {"Loading"} else {"Continue"}} else {"Log in"},
            search = value(&self.search),
            account = value(&self.account),
            notes = if self.echo {
                format!(
                    r#",{{"type":"XCUIElementTypeTextField","label":"","placeholderValue":"Notes",{notes}
                "rect":{{"x":20,"y":{ECHO_Y},"width":350,"height":{FIELD_H}}},"isEnabled":true,"children":[]}}"#,
                    notes = value(&self.notes),
                )
            } else {
                String::new()
            },
        )
    }
}

fn runner_value(text: &str) -> String {
    format!(r#"{{"value":{}}}"#, serde_json::to_string(text).unwrap())
}

fn rect(y: f64) -> String {
    format!(r#"{{"value":{{"x":20,"y":{y},"width":350,"height":{FIELD_H}}}}}"#)
}

fn tapped_y(body: &str) -> Option<f64> {
    let json: serde_json::Value = serde_json::from_str(body).ok()?;
    json["actions"][0]["actions"]
        .as_array()?
        .iter()
        .find(|step| step["type"] == "pointerMove")
        .and_then(|step| step["y"].as_f64())
}

fn scripted_runner(mode: Runner, phone: Arc<Mutex<Phone>>) -> support::MockRunner {
    scripted_runner_apps(mode,phone,r#"[{"bundleId":"com.example.shop"}]"#)
}
fn scripted_runner_apps(mode:Runner,phone:Arc<Mutex<Phone>>,apps:&'static str)->support::MockRunner {
    mock_runner_with_apps(apps, move |request, _| {
        let line = request.lines().next().unwrap_or("");
        let body = request.split("\r\n\r\n").nth(1).unwrap_or("").to_string();
        let reply = |s: String| Some((Duration::ZERO, s));
        let mut phone = phone.lock().unwrap();
        if line.starts_with("POST /session ") {
            return reply(SESSION.to_string());
        }
        if line.contains("/source") {
            if phone.two_step && phone.account_submitted {phone.transition_reads+=1;}
            return reply(phone.tree());
        }
        if line.starts_with("POST /session/SESSION/elements ") {
            phone.lookups += 1;
            let n = phone.lookups;
            if body.contains("SecureTextField") {
                if phone.code_form {
                    return reply(r#"{"value":[]}"#.to_string());
                }
                return reply(format!(r#"{{"value":[{{"ELEMENT":"pw-{n}"}}]}}"#));
            }
            if body.contains("TextField") {
                if phone.code_form {
                    return reply(format!(
                        r#"{{"value":[{{"ELEMENT":"search-{n}"}},{{"ELEMENT":"acct-{n}"}},{{"ELEMENT":"code-{n}"}}]}}"#
                    ));
                }
                if phone.echo {
                    return reply(format!(
                        r#"{{"value":[{{"ELEMENT":"search-{n}"}},{{"ELEMENT":"acct-{n}"}},{{"ELEMENT":"notes-{n}"}}]}}"#
                    ));
                }
                return reply(format!(
                    r#"{{"value":[{{"ELEMENT":"search-{n}"}},{{"ELEMENT":"acct-{n}"}}]}}"#
                ));
            }
            if body.contains("Button") {
                return reply(format!(
                    r#"{{"value":[{{"ELEMENT":"forgot-{n}"}},{{"ELEMENT":"login-{n}"}}]}}"#
                ));
            }
            return reply(r#"{"value":[]}"#.to_string());
        }
        // The buttons: Forgot password, then Log in.
        for (id, y) in [("forgot", 320.0), ("login", LOGIN_Y)] {
            if !line.contains(&format!("/session/SESSION/element/{id}-")) {
                continue;
            }
            if line.contains("/rect") {
                return reply(rect(y));
            }
            if line.contains("/click") && id == "login" {
                phone.submit();
            }
            return reply(r#"{"value":null}"#.to_string());
        }
        for (id, y, placeholder) in [
            ("search", SEARCH_Y, "Search"),
            ("notes", ECHO_Y, "Notes"),
            ("acct", ACCOUNT_Y, "Email"),
            ("pw", PASSWORD_Y, "Password"),
            ("code", PASSWORD_Y, "Verification code"),
        ] {
            let element = format!("/session/SESSION/element/{id}-");
            if !line.contains(&element) {
                continue;
            }
            if line.ends_with("/rect HTTP/1.1") || line.contains("/rect ") {
                if id == "pw" {
                    let (top, height) = phone.password_frame();
                    return reply(format!(
                        r#"{{"value":{{"x":20,"y":{top},"width":350,"height":{height}}}}}"#
                    ));
                }
                return reply(rect(y));
            }
            if line.contains("/attribute/value") {
                // Web inputs read back their placeholder while empty; a
                // password field reads back bullets.
                let now = phone.field(id).clone();
                return reply(runner_value(match (now.is_empty(), id) {
                    (true, _) => placeholder,
                    (false, "pw") => "•••••••••••••••••",
                    (false, _) => &now,
                }));
            }
            if line.contains("/clear") {
                phone.field(id).clear();
            }
            if line.contains("/click") {
                phone.focus = Some(if mode == Runner::Stray { "search" } else { id });
            }
            if line.contains("/value ") {
                phone.received.push(body.clone());
                if mode == Runner::Native {
                    let json: serde_json::Value = serde_json::from_str(&body).unwrap();
                    *phone.field(id) = json["text"].as_str().unwrap_or_default().to_string();
                }
            }
            return reply(r#"{"value":null}"#.to_string());
        }
        if line.contains("/wda/keys") {
            phone.received.push(body.clone());
            let json: serde_json::Value = serde_json::from_str(&body).unwrap();
            let text: String = json["value"]
                .as_array()
                .map(|parts| parts.iter().filter_map(|p| p.as_str()).collect())
                .unwrap_or_default();
            if let Some(focus) = phone.focus {
                phone.field(focus).push_str(&text);
                if focus == "search" && phone.echo {
                    phone.notes.push_str(&text);
                }
            }
        }
        if line.contains("/actions") {
            if let Some(y) = tapped_y(&body) {
                let hit = |top: f64| y >= top && y <= top + FIELD_H;
                if hit(LOGIN_Y) {
                    phone.submit();
                } else if hit(ACCOUNT_Y) || hit(PASSWORD_Y) {
                    phone.focus = Some(match mode {
                        Runner::Stray => "search",
                        _ if hit(ACCOUNT_Y) => "acct",
                        _ => "pw",
                    });
                } else if hit(SEARCH_Y) {
                    phone.focus = Some("search");
                }
            }
        }
        reply(r#"{"value":null}"#.to_string())
    })
}

/// A captured log sink for the whole test binary.
#[derive(Clone, Default)]
struct Sink(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Sink {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct Harness {
    _dir: tempfile::TempDir,
    logs: Sink,
    timing: PathBuf,
    argv: PathBuf,
}

/// One scripted `bwu`, one log sink and one timing log for the whole binary
/// (the env var and the subscriber are process-wide).
fn harness() -> &'static Harness {
    static HARNESS: OnceLock<Harness> = OnceLock::new();
    HARNESS.get_or_init(|| {
        let dir = tempfile::tempdir().unwrap();
        let logs = Sink::default();
        let writer = logs.clone();
        let _ = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .try_init();
        let timing = dir.path().join("agent-timing.jsonl");
        server::timing::set_log_path(timing.clone());
        let argv = dir.path().join("bwu-argv.log");
        let bwu = dir.path().join("bwu");
        let mut script = std::fs::File::create(&bwu).unwrap();
        write!(
            script,
            r#"#!/bin/sh
printf '%s\n' "$*" >> '{argv}'
case "$1" in
  unlocked) exit 0 ;;
  list) printf '%s' '[{{"id":"note-1","name":"Secure note","user":null,"uris":null}},{{"id":"e-1","name":"Shop","user":"{USERNAME}","uris":["https://login.example.com/"]}},{{"id":"e-2","name":"Bank","user":"x@y.z","uris":["https://bank.example.org"]}}]' ;;
  get) printf '%s' '{{"data":{{"username":"{USERNAME}","password":"{PASSWORD}","totp":null}},"id":"e-1","name":"Shop"}}' ;;
  *) exit 1 ;;
esac
"#,
            argv = argv.display()
        )
        .unwrap();
        drop(script);
        std::fs::set_permissions(&bwu, std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .unwrap();
        std::env::set_var("IPHONE_USE_BWU", &bwu);
        Harness {
            _dir: dir,
            logs,
            timing,
            argv,
        }
    })
}

async fn call(
    state: &Arc<server::http::AppState>,
    method: &str,
    uri: &str,
    body: &str,
) -> (StatusCode, String) {
    let response = server::http::router(state.clone())
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .header("x-phone-control", "1")
                .header("x-phone-owner", "login-test")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

fn assert_clean(what: &str, text: &str) {
    assert!(
        !text.contains(PASSWORD),
        "{what} leaked the password: {text}"
    );
    assert!(
        !text.contains(USERNAME),
        "{what} leaked the username: {text}"
    );
}

/// Logs, timing records and the bwu argv, checked after every scenario.
fn assert_side_channels_clean() {
    let harness = harness();
    let logs = String::from_utf8_lossy(&harness.logs.0.lock().unwrap()).into_owned();
    let timing = std::fs::read_to_string(&harness.timing).unwrap_or_default();
    let argv = std::fs::read_to_string(&harness.argv).unwrap_or_default();
    for (what, text) in [
        ("daemon log", &logs),
        ("timing log", &timing),
        ("bwu argv", &argv),
    ] {
        assert!(!text.contains(PASSWORD), "{what} leaked the password");
        assert!(!text.contains(USERNAME), "{what} leaked the username");
        assert!(!text.contains("PRIVATE_URL_SENTINEL"), "{what} leaked the browser query");
    }
    assert!(
        argv.contains("get --raw --reveal e-1"),
        "bwu was asked by id: {argv}"
    );
    assert!(
        !timing.is_empty(),
        "the timing log was written, so the check means something"
    );
}

#[test]
fn credentials_reach_the_phone_and_nothing_else() {
    harness();
    let phone = Arc::new(Mutex::new(Phone::default()));
    let runner = scripted_runner(Runner::Native, phone.clone());
    let state = build_state_with_runner(runner.url());
    // The worst case for a read: the runner reporting a password field's
    // contents verbatim.
    phone.lock().unwrap().password = PASSWORD.to_string();

    block(async {
        let (status, before) = call(&state, "GET", "/agent/elements", "").await;
        assert_eq!(status, StatusCode::OK, "{before}");
        assert!(
            !before.contains(PASSWORD),
            "element read leaked the password: {before}"
        );
        assert!(
            before.contains("••••••••"),
            "the password field reads as filled: {before}"
        );
        let snapshot: serde_json::Value = serde_json::from_str(&before).unwrap();
        let snapshot = snapshot["snapshot"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        phone.lock().unwrap().password.clear();

        let (status, login) = call(&state, "POST", "/agent/login", "{}").await;
        assert_eq!(status, StatusCode::OK, "{login}");
        let json: serde_json::Value = serde_json::from_str(&login).unwrap();
        assert_eq!(json["ok"], true, "{login}");
        assert_eq!(json["entry"], "Shop");
        assert_eq!(json["account"], "SE***@x.com");
        assert_eq!(json["filled"], serde_json::json!(["account", "password"]));
        assert_eq!(json["submitted"], true, "{login}");
        assert!(
            phone.lock().unwrap().logged_in,
            "the scripted app accepted the login"
        );

        let (_, diff) = call(
            &state,
            "GET",
            &format!("/agent/elements?since={snapshot}"),
            "",
        )
        .await;
        let (_, draft) = call(&state, "GET", "/agent/flow/draft", "").await;
        let (_, missing) = call(&state, "POST", "/agent/login", r#"{"item":"nope"}"#).await;
        let (_, bad) = call(&state, "POST", "/agent/login", r#"{"password":"x"}"#).await;
        for (what, text) in [
            ("login response", &login),
            ("element diff", &diff),
            ("flow draft", &draft),
            ("no-entry response", &missing),
            ("invalid request", &bad),
        ] {
            assert_clean(what, text);
        }
        assert!(
            !missing.contains("--"),
            "a refusal names no bypass flag: {missing}"
        );
    });

    let received = phone.lock().unwrap().received.join("\n");
    assert!(
        received.contains(PASSWORD),
        "password never reached the phone"
    );
    assert!(
        received.contains(USERNAME),
        "username never reached the phone"
    );
    assert_side_channels_clean();
}

/// A web form ignores the direct write (hardware: Safari, iOS 27): the login
/// focuses each field and types into it instead.
#[test]
fn a_web_form_is_filled_by_typing_into_the_focused_field() {
    harness();
    let phone = Arc::new(Mutex::new(Phone::default()));
    let runner = scripted_runner(Runner::Web, phone.clone());
    let state = build_state_with_runner(runner.url());
    block(async {
        let (status, login) = call(&state, "POST", "/agent/login", "{}").await;
        assert_eq!(status, StatusCode::OK, "{login}");
        assert_clean("login response", &login);
        let json: serde_json::Value = serde_json::from_str(&login).unwrap();
        assert_eq!(
            json["filled"],
            serde_json::json!(["account", "password"]),
            "{login}"
        );
        assert!(
            phone.lock().unwrap().logged_in,
            "the scripted app accepted the login"
        );
    });
    assert_side_channels_clean();
}

/// Focusing a small-font web input zooms Safari (hardware: an admin login): the
/// password field moves and grows after the account is filled, and is found
/// again by its role rather than its old frame.
#[test]
fn a_page_that_zooms_after_the_account_still_gets_its_password() {
    harness();
    let phone = Arc::new(Mutex::new(Phone {
        zoom_on_account: true,
        ..Phone::default()
    }));
    let runner = scripted_runner(Runner::Native, phone.clone());
    let state = build_state_with_runner(runner.url());
    block(async {
        let (status, login) = call(&state, "POST", "/agent/login", "{}").await;
        assert_eq!(status, StatusCode::OK, "{login}");
        assert_clean("login response", &login);
        let json: serde_json::Value = serde_json::from_str(&login).unwrap();
        assert_eq!(
            json["filled"],
            serde_json::json!(["account", "password"]),
            "{login}"
        );
    });
    assert!(
        phone.lock().unwrap().logged_in,
        "the scripted app accepted the login"
    );
    assert_side_channels_clean();
}

/// An SMS-style login (hardware: PlayPop, phone number + code on one screen, and
/// "unregistered numbers are signed up on first login"). There is no password
/// page behind Log in, so pressing it would submit an empty code and could
/// create an account. Only the account is filled; nothing is submitted.
#[test]
fn a_code_login_fills_the_account_and_presses_nothing() {
    harness();
    let phone = Arc::new(Mutex::new(Phone {
        code_form: true,
        ..Phone::default()
    }));
    let runner = scripted_runner(Runner::Native, phone.clone());
    let state = build_state_with_runner(runner.url());
    block(async {
        let (status, login) = call(&state, "POST", "/agent/login", "{}").await;
        assert_eq!(status, StatusCode::OK, "{login}");
        assert_clean("login response", &login);
        let json: serde_json::Value = serde_json::from_str(&login).unwrap();
        assert_eq!(json["filled"], serde_json::json!(["account"]), "{login}");
        assert_eq!(json["submitted"], false, "{login}");
        assert!(json["needs_code"].is_object(), "{login}");
        assert!(
            json["hint"].as_str().unwrap_or_default().contains("one-time code"),
            "{login}"
        );
    });
    let phone = phone.lock().unwrap();
    assert_eq!(phone.account, USERNAME, "the account reached the phone");
    assert!(!phone.login_pressed, "Log in must not be pressed on a code login");
    drop(phone);
    assert_side_channels_clean();
}

/// When typing into the focus puts the value somewhere else, that field is
/// cleared at once and the login stops: a password must not sit in a plain
/// field on screen.
#[test]
fn a_value_that_lands_in_another_field_is_cleared() {
    harness();
    let phone = Arc::new(Mutex::new(Phone::default()));
    let runner = scripted_runner(Runner::Stray, phone.clone());
    let state = build_state_with_runner(runner.url());
    block(async {
        let (status, login) = call(&state, "POST", "/agent/login", "{}").await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{login}");
        assert_clean("login response", &login);
        let json: serde_json::Value = serde_json::from_str(&login).unwrap();
        assert_eq!(json["error"], "value_landed_elsewhere", "{login}");
    });
    let phone = phone.lock().unwrap();
    assert!(
        !phone.search.contains(USERNAME),
        "the stray value was cleared"
    );
    assert!(!phone.logged_in);
    drop(phone);
    assert_side_channels_clean();
}

/// A value that reached TWO other fields is cleared from both before the
/// login stops (the first cut stopped after clearing one, leaving the other
/// showing it in clear text).
#[test]
fn a_value_that_lands_in_several_fields_is_cleared_from_all() {
    harness();
    let phone = Arc::new(Mutex::new(Phone {
        echo: true,
        ..Phone::default()
    }));
    let runner = scripted_runner(Runner::Stray, phone.clone());
    let state = build_state_with_runner(runner.url());
    block(async {
        let (status, login) = call(&state, "POST", "/agent/login", "{}").await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{login}");
        assert_clean("login response", &login);
        let json: serde_json::Value = serde_json::from_str(&login).unwrap();
        assert_eq!(json["error"], "value_landed_elsewhere", "{login}");
    });
    let phone = phone.lock().unwrap();
    assert!(
        !phone.search.contains(USERNAME),
        "the search box was cleared"
    );
    assert!(
        !phone.notes.contains(USERNAME),
        "the echoed field was cleared too"
    );
    assert!(!phone.logged_in);
    drop(phone);
    assert_side_channels_clean();
}

/// A refusal names no way around itself (chrome-use #433: weaker models copy a
/// bypass straight out of an error message). The takeover header stays in the
/// docs for a person; the `phone_owned` answer does not suggest it.
#[test]
fn a_phone_owned_refusal_advises_release_or_wait_without_forced_takeover() {
    let runner = support::mock_runner(|_, _| Some((Duration::ZERO, SESSION.to_string())));
    let state = build_state_with_runner(runner.url());
    block(async {
        let claim = |owner: &'static str| {
            Request::builder()
                .method("POST")
                .uri("/agent/hold")
                .header("x-phone-control", "1")
                .header("x-phone-owner", owner)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"secs":0}"#))
                .unwrap()
        };
        let first = server::http::router(state.clone())
            .oneshot(claim("first"))
            .await
            .unwrap();
        assert_eq!(first.status(), StatusCode::OK);
        let second = server::http::router(state.clone())
            .oneshot(claim("second"))
            .await
            .unwrap();
        assert_eq!(second.status(), StatusCode::CONFLICT);
        let body = second.into_body().collect().await.unwrap().to_bytes();
        let body = String::from_utf8_lossy(&body);
        assert!(body.contains("phone_owned"), "{body}");
        let result:serde_json::Value=serde_json::from_str(&body).unwrap();
        assert_eq!(result["owner"],"first");assert_eq!(result["outcome"],"not_sent");
        assert!(result["hint"].as_str().unwrap().contains("phone_release_owner"));
        assert!(!body.to_lowercase().contains("x-phone-takeover"),"no forced takeover instruction: {body}");
        if body.to_lowercase().contains("takeover") {assert!(body.contains("ask the user before takeover"),"{body}");}

    });
}

#[test]
fn two_step_login_waits_through_a_stable_loading_page_before_filling_password() {
    harness();
    let phone=Arc::new(Mutex::new(Phone {two_step:true,..Default::default()}));
    let runner=scripted_runner(Runner::Native,phone.clone());let state=build_state_with_runner(runner.url());
    block(async {
        let (status,text)=call(&state,"POST","/agent/login","{}").await;
        assert_eq!(status,StatusCode::OK,"{text}");assert_clean("two-step result",&text);
        let result:serde_json::Value=serde_json::from_str(&text).unwrap();
        assert_eq!(result["filled"],serde_json::json!(["account","password"]));assert_eq!(result["submitted"],true);
        let phone=phone.lock().unwrap();assert!(phone.logged_in,"the password page must be completed, not merely the loading page");
        assert_eq!(phone.account_submissions,1);
        assert_eq!(phone.received.iter().filter(|body|body.contains(USERNAME)).count(),1,"account must not be written twice");
    });assert_side_channels_clean();
}
#[test]
fn existing_matching_account_on_password_page_is_retained_without_refill() {
    harness();
    let phone=Arc::new(Mutex::new(Phone {account:USERNAME.into(),..Default::default()}));
    let runner=scripted_runner(Runner::Native,phone.clone());let state=build_state_with_runner(runner.url());
    block(async {
        let (status,text)=call(&state,"POST","/agent/login","{}").await;
        assert_eq!(status,StatusCode::OK,"{text}");assert_clean("password-only result",&text);
        let result:serde_json::Value=serde_json::from_str(&text).unwrap();
        assert_eq!(result["filled"],serde_json::json!(["password"]));assert_eq!(result["account_already_present"],true);
        let phone=phone.lock().unwrap();assert!(phone.logged_in);assert_eq!(phone.account,USERNAME);
        assert!(!phone.received.iter().any(|body|body.contains(USERNAME)),"no account clear/refill path is needed on the password page");
    });assert_side_channels_clean();
}
#[test]
fn a_two_step_page_that_never_produces_password_returns_partial_progress_without_a_second_submit() {
    harness();
    let phone=Arc::new(Mutex::new(Phone {two_step:true,never_password:true,..Default::default()}));
    let runner=scripted_runner(Runner::Native,phone.clone());let state=build_state_with_runner(runner.url());
    block(async {
        let (status,text)=call(&state,"POST","/agent/login","{}").await;
        assert_eq!(status,StatusCode::CONFLICT,"{text}");assert_clean("transition failure",&text);
        let result:serde_json::Value=serde_json::from_str(&text).unwrap();assert_eq!(result["error"],"credential_step_not_ready");
        assert_eq!(result["account_submitted"],true);assert_eq!(result["password_submitted"],false);assert_eq!(result["retry_safe"],false);
        let phone=phone.lock().unwrap();assert_eq!(phone.account_submissions,1);assert!(!phone.login_pressed);assert!(phone.password.is_empty());
        assert!(!phone.received.iter().any(|body|body.contains(PASSWORD)));
    });assert_side_channels_clean();
}

#[test]
fn a_context_change_after_account_submit_withholds_password_from_the_new_page() {
    harness();
    let phone=Arc::new(Mutex::new(Phone {two_step:true,foreign_after_account:true,..Default::default()}));
    let runner=scripted_runner_apps(Runner::Native,phone.clone(),r#"[{"bundleId":"org.unrelated.container"}]"#);
    let state=build_state_with_runner(runner.url());
    block(async {
        let (status,text)=call(&state,"POST","/agent/login","{}").await;
        assert_eq!(status,StatusCode::FORBIDDEN,"{text}");assert_clean("changed context",&text);
        let result:serde_json::Value=serde_json::from_str(&text).unwrap();assert_eq!(result["error"],"item_not_for_this_app");
        assert_eq!(result["password_submitted"],false);assert_eq!(result["filled"],serde_json::json!(["account"]));
        let phone=phone.lock().unwrap();assert!(phone.password.is_empty());assert_eq!(phone.account_submissions,1);
        assert!(!phone.received.iter().any(|body|body.contains(PASSWORD)));
    });assert_side_channels_clean();
}

#[test]
fn an_account_step_reaching_code_reports_code_stage_without_sending_password_or_another_submit() {
    harness();
    let phone=Arc::new(Mutex::new(Phone {two_step:true,code_form:true,..Default::default()}));
    let runner=scripted_runner(Runner::Native,phone.clone());let state=build_state_with_runner(runner.url());
    block(async {
        let (status,text)=call(&state,"POST","/agent/login","{}").await;
        assert_eq!(status,StatusCode::OK,"{text}");assert_clean("code transition",&text);
        let result:serde_json::Value=serde_json::from_str(&text).unwrap();assert!(result["needs_code"].is_object());
        assert_eq!(result["filled"],serde_json::json!(["account"]));
        let phone=phone.lock().unwrap();assert_eq!(phone.account_submissions,1);assert!(!phone.login_pressed);
        assert!(phone.password.is_empty());assert!(!phone.received.iter().any(|body|body.contains(PASSWORD)));
    });assert_side_channels_clean();
}


#[test]
fn safari_and_sso_match_provider_site_without_browser_or_presenter_fallback() {
    harness();
    for apps in [r#"[{"bundleId":"com.apple.mobilesafari"}]"#,
        r#"[{"bundleId":"com.apple.SafariViewService"},{"bundleId":"org.unrelated.presenter"}]"#] {
        let phone = Arc::new(Mutex::new(Phone {browser:Some(BrowserAddress::Native),..Default::default()}));
        let runner = scripted_runner_apps(Runner::Native,phone.clone(),apps);
        let state = build_state_with_runner(runner.url());
        block(async {
            let (status,text) = call(&state,"POST","/agent/login",r#"{"submit":false}"#).await;
            assert_eq!(status,StatusCode::OK,"{text}"); assert_clean("browser login",&text);
            let result:serde_json::Value = serde_json::from_str(&text).unwrap();
            assert_eq!(result["matched_app"]["sheet_host"],"accounts.example.com");
            assert_eq!(result["matched_app"]["web_context"],true);
            assert!(!text.contains("PRIVATE_URL_SENTINEL"));
            let phone = phone.lock().unwrap();
            assert_eq!(phone.account,USERNAME); assert_eq!(phone.password,PASSWORD);
        });
    }
    assert_side_channels_clean();
}

#[test]
fn unproven_browser_address_and_wrong_site_never_receive_credentials() {
    harness();
    for (mode,item,error) in [
        (BrowserAddress::PageOnly,"e-1","web_origin_unproven"),
        (BrowserAddress::Editing,"e-1","web_origin_unproven"),
        (BrowserAddress::Conflicting,"e-1","web_origin_unproven"),
        (BrowserAddress::Native,"e-2","item_not_for_this_app"),
    ] {
        let phone = Arc::new(Mutex::new(Phone {browser:Some(mode),..Default::default()}));
        let runner = scripted_runner_apps(Runner::Native,phone.clone(),r#"[{"bundleId":"com.apple.mobilesafari"}]"#);
        let state = build_state_with_runner(runner.url());
        block(async {
            let (status,text) = call(&state,"POST","/agent/login",&serde_json::json!({"item":item}).to_string()).await;
            assert!(status.is_client_error(),"{text}"); assert_clean("refused browser login",&text);
            assert_eq!(serde_json::from_str::<serde_json::Value>(&text).unwrap()["error"],error);
            assert!(!text.contains("PRIVATE_URL_SENTINEL"));
        });
        assert!(phone.lock().unwrap().received.is_empty(),"no credential writes after refusal");
    }
}

#[test]
fn a_browser_redirect_after_account_fill_withholds_password() {
    harness();
    let phone = Arc::new(Mutex::new(Phone {browser:Some(BrowserAddress::Native),redirect_after_account:true,..Default::default()}));
    let runner = scripted_runner_apps(Runner::Native,phone.clone(),r#"[{"bundleId":"com.apple.mobilesafari"}]"#);
    let state = build_state_with_runner(runner.url());
    block(async {
        let (status,text) = call(&state,"POST","/agent/login","{}").await;
        assert_eq!(status,StatusCode::FORBIDDEN,"{text}"); assert_clean("browser redirect",&text);
        assert_eq!(serde_json::from_str::<serde_json::Value>(&text).unwrap()["error"],"item_not_for_this_app");
    });
    let phone = phone.lock().unwrap(); assert_eq!(phone.account,USERNAME);
    assert!(phone.password.is_empty()); assert!(!phone.received.iter().any(|s|s.contains(PASSWORD)));
}
