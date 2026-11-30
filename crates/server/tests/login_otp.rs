//! Synthetic vault/phone end-to-end OTP cases; no real vault or messages.
mod support;
use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use std::{
    io::Write,
    os::unix::fs::PermissionsExt,
    sync::{Arc, Mutex},
    time::Duration,
};
use support::{block, build_state_with_runner, mock_runner_with_apps};
use tower::ServiceExt;
#[derive(Clone)]
struct Sink(Arc<Mutex<Vec<u8>>>);
impl Write for Sink {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
fn assert_string_values_clean(value: &Value) {
    match value {
        Value::String(value) => assert!(
            !value.contains(USER) && !value.contains("830517") && !value.contains("73840625")
        ),
        Value::Array(values) => values.iter().for_each(assert_string_values_clean),
        Value::Object(values) => values.values().for_each(assert_string_values_clean),
        _ => {}
    }
}
const USER: &str = "otp-fixture@example.test";
#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Direct,
    Full,
    Truncated,
    Web,
    Auto,
    Fail,
    Reorder,
    Partial,
    Password,
    Ambiguous,
    WrongLength,
}
struct Phone {
    phase: u8,
    mode: Mode,
    digits: Vec<String>,
    writes: Vec<(usize, String)>,
    clears: usize,
    clicks: usize,
    focus: usize,
    keyboard: bool,
}
impl Phone {
    fn rect(&self, index: usize) -> Value {
        let index = if self.mode == Mode::Reorder && !self.writes.is_empty() && index == 1 {
            2
        } else if self.mode == Mode::Reorder && !self.writes.is_empty() && index == 2 {
            1
        } else {
            index
        };
        json!({"x":20+index*44,"y":if self.keyboard {240}else{200},"width":36,"height":44})
    }
    fn tree(&self) -> String {
        let fields = if self.phase == 0 {
            vec![
                json!({"type":"XCUIElementTypeTextField","label":"Email","value":USER,"rect":{"x":20,"y":100,"width":300,"height":44}}),
                json!({"type":"XCUIElementTypeTextField","label":"Verification code","rect":{"x":20,"y":300,"width":300,"height":44}}),
            ]
        } else if self.phase == 2 {
            vec![
                json!({"type":"XCUIElementTypeStaticText","label":"Welcome"}),
                json!({"type":"XCUIElementTypeButton","label":"Continue","rect":{"x":20,"y":380,"width":300,"height":44}}),
            ]
        } else if self.mode == Mode::Password {
            vec![
                json!({"type":"XCUIElementTypeSecureTextField","label":"Password code","rect":{"x":20,"y":200,"width":300,"height":44}}),
            ]
        } else {
            let mut fields = vec![
                json!({"type":"XCUIElementTypeStaticText","label":"Enter the verification code","rect":{"x":20,"y":80,"width":300,"height":44}}),
            ];
            fields.extend(self.digits.iter().enumerate().map(|(index,value)|json!({"type":"XCUIElementTypeTextField","label":format!("Digit {}",index+1),"value":value,"rect":self.rect(index)})));
            fields.push(json!({"type":"XCUIElementTypeButton","label":"Verify","rect":{"x":20,"y":380,"width":300,"height":44}}));
            fields
        };
        json!({"value":{"type":"XCUIElementTypeApplication","label":"OTPFixture","rect":{"x":0,"y":0,"width":390,"height":844},"children":fields}}).to_string()
    }
    fn write(&mut self, index: usize, value: &str, code: &str) {
        assert_eq!(value.len(), 1, "a box must never receive the whole code");
        assert!(
            self.clears >= self.digits.len(),
            "clear the old suffix before any new digit"
        );
        self.digits[index] = value.into();
        self.writes.push((index, value.into()));
        self.focus = (index + 1).min(self.digits.len() - 1);
        if self.mode == Mode::Auto && self.digits.concat() == code {
            self.phase = 2;
        }
    }
}
async fn call(
    state: Arc<server::http::AppState>,
    path: &str,
    body: &str,
) -> (StatusCode, String, Value) {
    let response = server::http::router(state)
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(path)
                .header("x-phone-control", "1")
                .header("x-phone-owner", "otp-fixture")
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let text = String::from_utf8(bytes.to_vec()).unwrap();
    let value = serde_json::from_str(&text).unwrap();
    (status, text, value)
}
#[test]
fn digit_boxes_use_original_fields_stop_on_uncertainty_and_do_not_click_after_auto_advance() {
    let dir = tempfile::tempdir().unwrap();
    let logs = Arc::new(Mutex::new(Vec::new()));
    let writer = logs.clone();
    tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::TRACE)
        .with_writer(move || Sink(writer.clone()))
        .try_init()
        .unwrap();
    let timing = dir.path().join("timing.jsonl");
    server::timing::set_log_path(timing.clone());
    let code_path = dir.path().join("code");
    let argv = dir.path().join("argv");
    let bwu = dir.path().join("bwu");
    let mut script = std::fs::File::create(&bwu).unwrap();
    writeln!(script,r#"#!/bin/sh
printf '%s\n' "$*" >> '{}'
case "$1" in
 unlocked) exit 0 ;;
 list) printf '%s' '[{{"id":"otp-fixture","name":"OTPFixture","user":"{USER}","uris":["iosapp://com.example.otp"]}}]' ;;
 get) printf '%s' '{{"data":{{"username":"{USER}","password":"unused-fixture-password","totp":"fixture-only"}}}}' ;;
 code) cat '{}' ;;
 *) exit 1 ;;
esac
"#,argv.display(),code_path.display()).unwrap();
    drop(script);
    std::fs::set_permissions(&bwu, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::env::set_var("IPHONE_USE_BWU", &bwu);
    block(async {
        for (mode, count, code) in [
            (Mode::Direct, 6, "830517"),
            (Mode::Direct, 8, "73840625"),
            (Mode::Full, 6, "830517"),
            (Mode::Truncated, 6, "830517"),
            (Mode::Web, 6, "830517"),
            (Mode::Auto, 6, "830517"),
            (Mode::Fail, 6, "830517"),
            (Mode::Reorder, 6, "830517"),
            (Mode::Partial, 6, "830517"),
            (Mode::Password, 6, "830517"),
            (Mode::Ambiguous, 6, "830517"),
            (Mode::WrongLength, 4, "830517"),
        ] {
            std::fs::write(&code_path, code).unwrap();
            let phone = Arc::new(Mutex::new(Phone {
                phase: 0,
                mode,
                digits: vec!["9".into(); count],
                writes: vec![],
                clears: 0,
                clicks: 0,
                focus: 0,
                keyboard: false,
            }));
            let view = phone.clone();
            let expected = code.to_string();
            let runner = mock_runner_with_apps(
                r#"[{"bundleId":"com.example.otp"}]"#,
                move |request, _| {
                    let line = request.lines().next().unwrap();
                    let body: Value = request
                        .split("\r\n\r\n")
                        .nth(1)
                        .and_then(|body| serde_json::from_str(body).ok())
                        .unwrap_or(Value::Null);
                    let mut p = view.lock().unwrap();
                    let response = if line.starts_with("POST /session ") {
                        json!({"value":{"sessionId":"SESSION","capabilities":{"ipu:selectedInputTarget":p.mode==Mode::Web,"ipu:guardedInput":p.mode==Mode::Web,"ipu:valueRead":matches!(p.mode,Mode::Full|Mode::Truncated)}}}).to_string()
                    } else if line.contains("/source?") {
                        let body = p.tree();
                        if p.phase == 1 && p.mode == Mode::Partial {
                            return Some((Duration::ZERO,format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nX-IPU-Truncated: 1\r\nX-IPU-Tree-Complete: 0\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len())));
                        }
                        body
                    } else if line.starts_with("POST ") && line.contains("/elements ") {
                        let ids: Vec<_> = if body.to_string().contains("Hide keyboard") {
                            vec![]
                        } else if p.phase == 0 {
                            vec![json!({"ELEMENT":"acct"}), json!({"ELEMENT":"single"})]
                        } else if body.to_string().contains("Button") {
                            vec![json!({"ELEMENT":"verify"})]
                        } else {
                            let mut ids = (0..p.digits.len())
                                .map(|index| json!({"ELEMENT":format!("box-{index}")}))
                                .collect::<Vec<_>>();
                            if p.mode == Mode::Ambiguous {
                                ids.push(json!({"ELEMENT":"duplicate"}));
                            }
                            ids
                        };
                        json!({"value":ids}).to_string()
                    } else if line.contains("/wda/keys ") {
                        let token = body["inputTarget"]
                            .as_str()
                            .expect("never type into an unbound focus");
                        let index: usize = token.strip_prefix("token-").unwrap().parse().unwrap();
                        assert_eq!(p.focus, index);
                        let digit = body["value"][0].as_str().unwrap();
                        p.write(index, digit, &expected);
                        json!({"value":{"verified":true}}).to_string()
                    } else if line.contains("/ipu/element/box-") && line.contains("/input-target ")
                    {
                        let index: usize = line
                            .split("/box-")
                            .nth(1)
                            .unwrap()
                            .split('/')
                            .next()
                            .unwrap()
                            .parse()
                            .unwrap();
                        p.focus = index;
                        p.keyboard = true;
                        json!({"value":{"token":format!("token-{index}")}}).to_string()
                    } else if line.contains("/element/") {
                        let id = line
                            .split("/element/")
                            .nth(1)
                            .unwrap()
                            .split('/')
                            .next()
                            .unwrap();
                        if id == "acct" || id == "single" {
                            if line.contains("/rect ") {
                                json!({"value":{"x":20,"y":if id=="acct" {100}else{300},"width":300,"height":44}}).to_string()
                            } else if line.contains("/attribute/value ") {
                                json!({"value":if id=="acct" {USER}else{""}}).to_string()
                            } else {
                                json!({"value":null}).to_string()
                            }
                        } else if id == "verify" {
                            if line.contains("/rect ") {
                                json!({"value":{"x":20,"y":380,"width":300,"height":44}})
                                    .to_string()
                            } else {
                                p.clicks += 1;
                                if p.phase != 2 && p.digits.concat() == expected {
                                    p.phase = 2;
                                }
                                json!({"value":null}).to_string()
                            }
                        } else {
                            let index = if id == "duplicate" {
                                0
                            } else {
                                id.strip_prefix("box-").unwrap().parse::<usize>().unwrap()
                            };
                            if line.contains("/rect ") {
                                json!({"value":p.rect(index)}).to_string()
                            } else if line.contains("/value?complete=1") {
                                let value = &p.digits[index];
                                let size = value.encode_utf16().count();
                                let truncated = p.mode == Mode::Truncated;
                                json!({"value":{"value":value,"source":"ax_value_attribute","utf16_length":size+usize::from(truncated),
                                    "returned_utf16_length":size,"limit_utf16":32,"complete":!truncated,"truncated":truncated}}).to_string()
                            } else if line.contains("/attribute/value ") {
                                if p.phase == 2 {
                                    json!({"value":{"error":"no such element","message":"original box left the screen"}}).to_string()
                                } else {
                                    json!({"value":p.digits[index]}).to_string()
                                }
                            } else if line.contains("/clear ") {
                                p.digits[index].clear();
                                p.clears += 1;
                                json!({"value":null}).to_string()
                            } else if line.contains("/value ") {
                                let digit = body["value"][0].as_str().unwrap();
                                assert_eq!(digit.len(), 1);
                                if p.mode != Mode::Web {
                                    p.write(index, digit, &expected);
                                }
                                if p.mode == Mode::Fail && index == 2 {
                                    json!({"value":{"error":"unknown error","message":format!("fixture echo {expected}")}}).to_string()
                                } else {
                                    json!({"value":null}).to_string()
                                }
                            } else {
                                panic!("unexpected element call: {request}")
                            }
                        }
                    } else {
                        assert!(
                            !line.contains("/click ") && !line.contains("/actions "),
                            "unexpected extra input: {request}"
                        );
                        json!({"value":null}).to_string()
                    };
                    Some((Duration::ZERO, response))
                },
            );
            let state = build_state_with_runner(runner.url());
            let (status, text, result) = call(state.clone(), "/agent/login", "{}").await;
            assert_eq!(status, StatusCode::OK, "initial session: {text}");
            assert!(result["needs_code"].is_object());
            phone.lock().unwrap().phase = 1;
            let before = std::fs::read_to_string(&argv)
                .unwrap()
                .matches("code otp-fixture")
                .count();
            let (status, text, result) =
                call(state, "/agent/login/code", r#"{"via":"totp"}"#).await;
            assert!(
                !text.contains(code) && !text.contains(USER),
                "secret reflected: {text}"
            );
            let p = phone.lock().unwrap();
            match mode {
                Mode::Direct | Mode::Full | Mode::Web | Mode::Auto => {
                    assert_eq!(status, StatusCode::OK, "{text}");
                    assert_eq!(result["ok"], true);
                    assert_eq!(p.writes.len(), count);
                    assert_eq!(p.digits.concat(), code);
                    assert_eq!(
                        p.clicks,
                        if mode == Mode::Auto { 0 } else { 1 },
                        "no Continue tap after auto-advance"
                    );
                    assert_eq!(result["auto_advanced"], mode == Mode::Auto);
                    assert_eq!(
                        result["verified_digits"],
                        if mode == Mode::Auto { count - 1 } else { count },
                        "readback proof must not be invented"
                    );
                }
                Mode::Fail => {
                    assert_eq!(result["error"], "code_entry_unverified", "{text}");
                    assert_eq!(result["verified_digits"], 2);
                    assert_eq!(p.writes.len(), 3);
                    assert_eq!(p.clicks, 0);
                }
                Mode::Reorder => {
                    assert_eq!(result["error"], "code_entry_unverified", "{text}");
                    assert_eq!(p.writes.len(), 1);
                    assert_eq!(p.clicks, 0);
                }
                Mode::Partial | Mode::Password => {
                    assert_eq!(
                        std::fs::read_to_string(&argv)
                            .unwrap()
                            .matches("code otp-fixture")
                            .count(),
                        before,
                        "do not fetch code for an unproven/password form"
                    );
                    assert!(p.writes.is_empty());
                    assert_eq!(p.clears, 0);
                    assert_ne!(status, StatusCode::OK);
                }
                Mode::Truncated => {
                    assert_eq!(result["error"], "code_entry_unverified", "{text}");
                    assert!(p.writes.is_empty());
                    assert_eq!(p.clicks, 0);
                }
                Mode::Ambiguous | Mode::WrongLength => {
                    assert_ne!(status, StatusCode::OK, "{text}");
                    assert!(p.writes.is_empty());
                    assert_eq!(p.clears, 0);
                    assert_eq!(p.clicks, 0);
                }
            }
        }
    });
    let logs = String::from_utf8(logs.lock().unwrap().clone()).unwrap();
    assert!(
        !logs.contains(USER) && !logs.contains("830517") && !logs.contains("73840625"),
        "logs exposed fixture secrets"
    );
    for digit in '0'..='9' {
        assert!(
            !logs.contains(&format!(r#""value":["{digit}"]"#)),
            "a digit payload was logged"
        );
    }
    let timing = std::fs::read_to_string(timing).unwrap();
    assert!(!timing.is_empty());
    for line in timing.lines() {
        if let Ok(value) = serde_json::from_str::<Value>(line) {
            assert_string_values_clean(&value);
        }
    }
    let args = std::fs::read_to_string(&argv).unwrap();
    assert!(!args.contains(USER) && !args.contains("830517") && !args.contains("73840625"));
}
