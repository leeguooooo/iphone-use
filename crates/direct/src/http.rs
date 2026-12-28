//! The device runner's HTTP protocol, as far as the direct channel has it.
//!
//! What the daemon must be able to tell apart: a refusal before anything went
//! out (400, "nothing was sent"), input that may have arrived (500), and a
//! route that is not there (404). Input is never sent twice from here.

use crate::{
    gesture::{self, Stroke},
    phone::{Button, Phone, Trouble},
    query::Query,
    screen::{Screen, points},
    typing::{self, Typed},
};
use axum::{
    Router,
    body::{Body, Bytes, to_bytes},
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use base64::Engine as _;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    future::Future,
    path::PathBuf,
    sync::{Arc, Mutex as Lock, PoisonError},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::{Mutex, OwnedMutexGuard};

const LARGEST_BODY: usize = 2 << 20;
/// How old a reading may be when nothing was sent since. The daemon reads,
/// searches and taps in a row; each reading takes over a second.
const FRESH: Duration = Duration::from_millis(1500);
/// The size of the screen changes only by turning the phone.
const SIZE_FRESH: Duration = Duration::from_secs(10);
/// From a tap on a field to its keyboard being up.
const FOCUS: Duration = Duration::from_millis(700);
const ELEMENT: &str = "element-6066-11e4-a52e-4f735466cecf";

/// The one phone and the last reading of it. Whoever holds it has the phone.
struct Desk<P> {
    phone: P,
    seen: Option<(Instant, Arc<Screen>)>,
}

/// An answer other than success.
#[derive(Debug)]
struct Fault {
    status: u16,
    code: &'static str,
    message: String,
}

type Answer = Result<Reply, Fault>;

struct Reply {
    value: Value,
    headers: Vec<(&'static str, &'static str)>,
}

impl From<Value> for Reply {
    fn from(value: Value) -> Self {
        Self { value, headers: Vec::new() }
    }
}

impl From<Trouble> for Fault {
    fn from(trouble: Trouble) -> Self {
        match trouble {
            Trouble::Unread(why) => Self { status: 500, code: "unknown error", message: why },
            Trouble::NotSent(why) => refused(why),
            Trouble::MaybeSent(why) => {
                Self { status: 500, code: "unknown error", message: format!("{why}; it may have reached the phone, do not send it again") }
            }
        }
    }
}

fn refused(why: impl std::fmt::Display) -> Fault {
    Fault { status: 400, code: "invalid argument", message: format!("{why}; nothing was sent") }
}

fn missing(code: &'static str, message: &str) -> Fault {
    Fault { status: 404, code, message: message.into() }
}

fn stale() -> Fault {
    missing("stale element reference", "the element is no longer on the screen; nothing was sent")
}

fn done() -> Answer {
    Ok(Value::Null.into())
}

impl<P: Phone> Desk<P> {
    async fn read(&mut self, fresh: Duration) -> Result<Arc<Screen>, Trouble> {
        if let Some((_, screen)) = self.seen.as_ref().filter(|(at, _)| at.elapsed() < fresh) {
            return Ok(screen.clone());
        }
        self.seen = None;
        let tree = self.phone.tree().await?;
        let screen = Screen::new(tree).ok_or_else(|| Trouble::Unread("no application is in front".into()))?;
        let screen = Arc::new(screen);
        self.seen = Some((Instant::now(), screen.clone()));
        Ok(screen)
    }

    /// For input: a reading that fails means nothing has been sent.
    async fn look(&mut self, fresh: Duration) -> Result<Arc<Screen>, Fault> {
        self.read(fresh).await.map_err(|trouble| match trouble {
            Trouble::Unread(why) => refused(format!("the screen could not be read: {why}")),
            other => other.into(),
        })
    }

    async fn touch(&mut self, strokes: Vec<Stroke>, size: (f64, f64)) -> Result<(), Fault> {
        if size.0 > size.1 {
            return Err(refused("the direct channel does not support a phone held sideways"));
        }
        for (_, (x, y)) in strokes.iter().flat_map(|stroke| &stroke.path) {
            if !(0.0..=size.0).contains(x) || !(0.0..=size.1).contains(y) {
                return Err(refused(format!("action point ({x:.0}, {y:.0}) is outside the {:.0}x{:.0} screen", size.0, size.1)));
            }
        }
        self.seen = None;
        Ok(self.phone.touch(strokes, size).await?)
    }

    async fn tap(&mut self, screen: &Screen, place: usize) -> Result<(), Fault> {
        let point = screen.tap_point(place).map_err(refused)?;
        self.touch(vec![Stroke::tap(point)], screen.size).await
    }

    /// Types where the keyboard is. Without one the keys could do anything.
    async fn enter(&mut self, typed: Vec<Typed>) -> Result<(), Fault> {
        if typed.is_empty() { return Ok(()) }
        let screen = self.look(FRESH).await?;
        if screen.focused().is_none() && !screen.has_keyboard() {
            return Err(refused("no text field has the keyboard"));
        }
        self.seen = None;
        Ok(self.phone.enter(typed).await?)
    }

    /// Types into one element, which is tapped first unless it has the
    /// keyboard already.
    async fn enter_into(&mut self, id: &str, typed: Vec<Typed>) -> Result<(), Fault> {
        let screen = self.look(FRESH).await?;
        let place = screen.by_id(id).ok_or_else(stale)?;
        let element = &screen.tree.elements[place];
        if !matches!(element.kind, "TextField" | "SecureTextField" | "SearchField") {
            return Err(refused("the element is not a text field"));
        }
        if !element.editing {
            self.tap(&screen, place).await?;
            tokio::time::sleep(FOCUS).await;
            let now = self.read(Duration::ZERO).await.map_err(|_| after_tap("the screen could not be read"))?;
            // A field may move when it opens; another one must not be used.
            if now.focused().is_none_or(|focused| now.tree.elements[focused].key != element.key) {
                return Err(after_tap("the field did not get the keyboard"));
            }
        }
        self.seen = None;
        Ok(self.phone.enter(typed).await?)
    }
}

/// The tap that opens a field went out, so this is no "nothing was sent".
fn after_tap(why: &str) -> Fault {
    Fault { status: 500, code: "unknown error", message: format!("{why} after it was tapped; no text was sent") }
}

struct Shared<P> {
    desk: Arc<Mutex<Desk<P>>>,
    /// Since when the phone has been busy with one request.
    busy: Arc<Lock<Option<Instant>>>,
    token_file: PathBuf,
    /// Signatures already used, until their time has passed.
    used: Lock<HashMap<String, i64>>,
    session: String,
}

/// A server for one phone.
pub struct Server<P>(Arc<Shared<P>>);

impl<P: Phone> Server<P> {
    /// Requests must be signed with the token in `token_file`, as for the
    /// runner. The file is read anew each time, so it can be replaced.
    pub fn new(phone: P, token_file: PathBuf) -> Self {
        Self(Arc::new(Shared {
            desk: Arc::new(Mutex::new(Desk { phone, seen: None })),
            busy: Arc::default(),
            token_file,
            used: Lock::default(),
            session: uuid::Uuid::new_v4().to_string(),
        }))
    }

    pub fn router(&self) -> Router {
        Router::new().fallback(handle::<P>).with_state(self.0.clone())
    }

    /// Lets go of the phone's input when nobody has used it for a while.
    pub async fn rest_when_idle(&self) {
        loop {
            tokio::time::sleep(Duration::from_secs(5)).await;
            if let Ok(mut desk) = self.0.desk.clone().try_lock_owned() { desk.phone.rest(false).await }
        }
    }

    /// Waits for what is under way, then lets go of the phone's input.
    pub async fn close(&self) {
        self.0.desk.lock().await.phone.rest(true).await;
    }
}

fn locked<T>(lock: &Lock<T>) -> std::sync::MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(PoisonError::into_inner)
}

impl<P: Phone> Shared<P> {
    /// Checks the signature. A signature works once.
    fn admits(&self, method: &str, target: &str, headers: &HeaderMap, body: &[u8]) -> bool {
        let Some(token) = ipu_core::runner_auth::read_token_file(&self.token_file) else { return false };
        let given = headers.get(header::AUTHORIZATION).and_then(|value| value.to_str().ok());
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |now| now.as_secs() as i64);
        let Ok(credentials) = ipu_core::runner_auth::verify(&token, method, target, body, given, now) else { return false };
        let mut used = locked(&self.used);
        used.retain(|_, until| *until >= now);
        used.insert(credentials.nonce, credentials.ts + ipu_core::runner_auth::MAX_SKEW_SECS).is_none()
    }

    /// Runs `work` with the phone. A caller that goes away while waiting for
    /// its turn takes its request along; once begun, the work is finished, so
    /// that no finger stays down.
    async fn with<F>(&self, work: impl FnOnce(OwnedMutexGuard<Desk<P>>) -> F) -> Answer
    where
        F: Future<Output = Answer> + Send + 'static,
    {
        let desk = self.desk.clone().lock_owned().await;
        *locked(&self.busy) = Some(Instant::now());
        let (work, busy) = (work(desk), self.busy.clone());
        tokio::spawn(async move {
            let answer = work.await;
            *locked(&busy) = None;
            answer
        })
        .await
        .unwrap_or_else(|_| {
            *locked(&self.busy) = None;
            Err(Trouble::MaybeSent("the request broke off".into()).into())
        })
    }

    fn status(&self) -> Reply {
        let busy = locked(&self.busy).map(|since| since.elapsed().as_millis() as u64);
        json!({
            "ready": true, "state": "success", "message": "iphone-use direct channel is ready to accept commands",
            "build": {"version": env!("CARGO_PKG_VERSION"), "channel": "direct"},
            "busy": busy.is_some(), "busyMs": busy.unwrap_or(0),
        })
        .into()
    }
}

async fn handle<P: Phone>(State(shared): State<Arc<Shared<P>>>, request: Request<Body>) -> Response {
    let (parts, body) = request.into_parts();
    let answer = match to_bytes(body, LARGEST_BODY).await {
        Err(_) => Err(refused("the request is too large or broke off")),
        Ok(body) => {
            let target = parts.uri.path_and_query().map_or("/", |target| target.as_str());
            if shared.admits(parts.method.as_str(), target, &parts.headers, &body) {
                route(&shared, &parts.method, parts.uri.path(), &body).await
            } else {
                Err(Fault { status: 401, code: "unauthorized", message: "the request is not signed with this launch's token".into() })
            }
        }
    };
    let (status, headers, value) = match answer {
        Ok(reply) => (200, reply.headers, reply.value),
        Err(Fault { status, code, message }) => {
            // For the checked tap: 409 and 404 also mean that nothing went out.
            let unsent = message.ends_with("nothing was sent");
            (status, if unsent { vec![("x-ipu-tap-phase", "not_sent")] } else { vec![] }, json!({"error": code, "message": message}))
        }
    };
    let body = json!({"value": value, "sessionId": shared.session}).to_string();
    let mut response = (StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR), body).into_response();
    response.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
    for (name, value) in headers {
        response.headers_mut().insert(name, HeaderValue::from_static(value));
    }
    response
}

async fn route<P: Phone>(shared: &Shared<P>, method: &Method, path: &str, body: &Bytes) -> Answer {
    let all: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
    // Every route works with and without a session, whichever it is.
    let parts = match &all[..] {
        ["session", _, rest @ ..] if !rest.is_empty() => rest,
        other => other,
    };
    let sending = method == Method::POST;
    let body: Value = match body.is_empty() {
        true => json!({}),
        false => serde_json::from_slice(body).map_err(|_| refused("the body is not JSON"))?,
    };
    if !sending { return get(shared, method, parts).await }
    match parts {
        ["session"] => Ok(json!({"sessionId": shared.session, "capabilities": {"platformName": "iOS"}}).into()),
        // Nothing here waits for an application to calm down.
        ["appium", "settings"] => Ok(json!({}).into()),
        ["element"] => shared.with(|desk| search(desk, body, None, true)).await,
        ["elements"] => shared.with(|desk| search(desk, body, None, false)).await,
        ["element", id, "elements"] => {
            let id = Some(id.to_string());
            shared.with(|desk| search(desk, body, id, false)).await
        }
        ["element", id, "click"] => {
            let id = id.to_string();
            shared.with(|desk| click(desk, id)).await
        }
        ["element", id, "ipu", "tap"] => {
            let id = id.to_string();
            shared.with(|desk| checked_tap(desk, id, body)).await
        }
        ["element", id, "value"] => {
            let (id, typed) = (id.to_string(), typing::read(&text(&body)?).map_err(refused)?);
            shared.with(|mut desk| async move { desk.enter_into(&id, typed).await.and_then(|()| done()) }).await
        }
        ["element", id, "clear"] => {
            let id = id.to_string();
            shared.with(|mut desk| async move { desk.enter_into(&id, typing::clear()).await.and_then(|()| done()) }).await
        }
        ["actions"] => {
            let (strokes, keys) = gesture::read(&body).map_err(refused)?;
            let typed = typing::read(&keys).map_err(refused)?;
            if !strokes.is_empty() && !typed.is_empty() { return Err(refused("touches and keys must be sent one after the other")) }
            shared.with(|desk| act(desk, strokes, typed)).await
        }
        ["wda", "keys"] => {
            if !body["inputTarget"].is_null() { return Err(refused("the direct channel has no input targets")) }
            let typed = typing::read(&text(&body)?).map_err(refused)?;
            shared.with(|mut desk| async move { desk.enter(typed).await.and_then(|()| done()) }).await
        }
        ["wda", "keyboard", "dismiss"] => shared.with(|desk| dismiss_keyboard(desk, body)).await,
        ["wda", "homescreen"] => press(shared, Button::Home).await,
        ["wda", "pressButton"] => match body["name"].as_str() {
            Some(name) if name.eq_ignore_ascii_case("home") => press(shared, Button::Home).await,
            _ => Err(refused("the direct channel has only the Home button")),
        },
        ["wda", "lock"] => press(shared, Button::Lock).await,
        ["wda", "unlock"] => shared.with(unlock).await,
        ["wda", "apps", action @ ("launch" | "activate" | "terminate")] => {
            let bundle = body["bundleId"].as_str().filter(|bundle| !bundle.is_empty()).ok_or_else(|| refused("'bundleId' is missing"))?;
            let (bundle, quit) = (bundle.to_string(), *action == "terminate");
            shared.with(move |desk| app(desk, bundle, quit)).await
        }
        // The buttons of an alert are ordinary elements here.
        ["alert", "accept" | "dismiss"] => Err(missing("no such alert", "alerts are ordinary elements on the direct channel; nothing was sent")),
        _ => Err(missing("unknown command", "the direct channel does not have this; nothing was sent")),
    }
}

async fn get<P: Phone>(shared: &Shared<P>, method: &Method, parts: &[&str]) -> Answer {
    let unknown = || missing("unknown command", "the direct channel does not have this; nothing was sent");
    if method != Method::GET { return Err(unknown()) }
    match parts {
        // Answered without the phone, also while it is busy.
        ["status"] => Ok(shared.status()),
        ["session", id] => Ok(json!({"sessionId": id, "capabilities": {"platformName": "iOS"}}).into()),
        ["wda", "locked"] => shared.with(|mut desk| async move { Ok(json!(desk.phone.locked().await?).into()) }).await,
        ["wda", "apps", "list"] => shared.with(applications).await,
        ["source"] => shared.with(source).await,
        ["window", "size"] => {
            shared
                .with(|mut desk| async move {
                    let (width, height) = desk.read(SIZE_FRESH).await?.size;
                    Ok(json!({"width": width, "height": height}).into())
                })
                .await
        }
        ["screenshot"] => {
            shared
                .with(|mut desk| async move {
                    let png = desk.phone.screenshot().await?;
                    Ok(json!(base64::engine::general_purpose::STANDARD.encode(png)).into())
                })
                .await
        }
        ["alert", "text"] | ["wda", "alert", "buttons"] => Err(missing("no such alert", "alerts are ordinary elements on the direct channel")),
        ["element", "active"] => shared.with(active).await,
        ["element", id, "rect"] => attribute(shared, id, None).await,
        ["element", id, "attribute", name] => attribute(shared, id, Some(name)).await,
        _ => Err(unknown()),
    }
}

/// The text of a `value` that is a string or a list of strings.
fn text(body: &Value) -> Result<String, Fault> {
    match &body["value"] {
        Value::String(text) => Ok(text.clone()),
        Value::Array(parts) => parts.iter().map(Value::as_str).collect::<Option<String>>().ok_or_else(|| refused("'value' must hold strings")),
        _ => Err(refused("'value' is missing")),
    }
}

fn reference(screen: &Screen, place: usize) -> Value {
    let id = screen.id(place);
    json!({"ELEMENT": id, ELEMENT: id})
}

/// Tells the daemon whether a search saw everything there is.
fn coverage(screen: &Screen) -> Vec<(&'static str, &'static str)> {
    if screen.tree.whole { vec![("x-ipu-truncated", "0"), ("x-ipu-tree-complete", "1")] } else { vec![("x-ipu-truncated", "1")] }
}

async fn source<P: Phone>(mut desk: OwnedMutexGuard<Desk<P>>) -> Answer {
    let screen = desk.read(Duration::ZERO).await?;
    Ok(Reply { value: screen.json(), headers: coverage(&screen) })
}

async fn search<P: Phone>(mut desk: OwnedMutexGuard<Desk<P>>, body: Value, within: Option<String>, one: bool) -> Answer {
    let part = |name: &str| body[name].as_str().unwrap_or_default();
    let query = Query::new(part("using"), part("value"))
        .map_err(|why| Fault { status: 400, code: "invalid selector", message: why })?;
    let screen = desk.read(FRESH).await?;
    let within = within.map(|id| screen.by_id(&id).ok_or_else(stale)).transpose()?;
    let found = screen.find(&query, within);
    if one {
        let first = found.first().ok_or_else(|| missing("no such element", "nothing on the screen matches"))?;
        return Ok(reference(&screen, *first).into());
    }
    let found: Vec<Value> = found.into_iter().map(|place| reference(&screen, place)).collect();
    Ok(Reply { value: found.into(), headers: coverage(&screen) })
}

async fn attribute<P: Phone>(shared: &Shared<P>, id: &str, name: Option<&str>) -> Answer {
    let (id, name) = (id.to_string(), name.map(String::from));
    shared
        .with(|mut desk| async move {
            let screen = desk.read(FRESH).await?;
            let place = screen.by_id(&id).ok_or_else(stale)?;
            Ok(match name {
                None => points(screen.tree.elements[place].frame),
                Some(name) => json!(screen.attribute(place, &name)),
            }
            .into())
        })
        .await
}

async fn active<P: Phone>(mut desk: OwnedMutexGuard<Desk<P>>) -> Answer {
    let screen = desk.read(FRESH).await?;
    let place = screen.focused().ok_or_else(|| missing("no such element", "no element has the keyboard"))?;
    Ok(reference(&screen, place).into())
}

async fn applications<P: Phone>(mut desk: OwnedMutexGuard<Desk<P>>) -> Answer {
    let pids = desk.read(FRESH).await?.applications();
    let bundles = desk.phone.bundles(pids.clone()).await?;
    Ok(pids.iter().zip(bundles).map(|(pid, bundle)| json!({"pid": pid, "bundleId": bundle})).collect::<Value>().into())
}

async fn click<P: Phone>(mut desk: OwnedMutexGuard<Desk<P>>, id: String) -> Answer {
    let screen = desk.look(FRESH).await?;
    let place = screen.by_id(&id).ok_or_else(stale)?;
    desk.tap(&screen, place).await?;
    done()
}

/// A tap that only counts while the element is what and where the caller
/// saw it.
async fn checked_tap<P: Phone>(mut desk: OwnedMutexGuard<Desk<P>>, id: String, body: Value) -> Answer {
    let changed = |what: &str| Fault { status: 409, code: "target changed", message: format!("{what}; nothing was sent") };
    let screen = desk.look(FRESH).await?;
    let place = screen.by_id(&id).ok_or_else(stale)?;
    let element = &screen.tree.elements[place];
    let frame = element.frame.ok_or_else(|| changed("the element has no place on the screen"))?;
    let numbers = |name: &str| -> Option<Vec<f64>> { body[name].as_array()?.iter().map(Value::as_f64).collect() };
    let expected = numbers("expected_rect").filter(|rect| rect.len() == 4).ok_or_else(|| refused("'expected_rect' must be four numbers"))?;
    if expected.iter().zip([frame.x, frame.y, frame.w, frame.h]).any(|(then, now)| (then - now).abs() > 2.0) {
        return Err(changed("the element has moved"));
    }
    for (name, wanted) in body["expected_target"].as_object().into_iter().flatten() {
        let field = match name.as_str() {
            "kind" => "type",
            "label" | "identifier" | "value" | "focused" | "enabled" | "visible" => name,
            _ => return Err(refused("unknown checked tap field")),
        };
        let wanted = match wanted {
            Value::Bool(on) => Some(u8::from(*on).to_string()),
            Value::String(kind) if name == "kind" => Some(format!("XCUIElementType{kind}")),
            Value::String(text) => Some(text.clone()),
            _ => return Err(refused("unknown checked tap field")),
        };
        // The daemon fills an empty label with the identifier.
        let same = screen.attribute(place, field) == wanted || (name == "label" && screen.attribute(place, "name") == wanted);
        if !same { return Err(changed("the element is not what it was")) }
    }
    if !element.enabled { return Err(refused("the element is disabled")) }
    match numbers("point").as_deref() {
        None => desk.tap(&screen, place).await?,
        Some(&[x, y]) if frame.contains((x, y)) => desk.touch(vec![Stroke::tap((x, y))], screen.size).await?,
        Some(_) => return Err(refused("the point is not on the element")),
    }
    done()
}

async fn act<P: Phone>(mut desk: OwnedMutexGuard<Desk<P>>, strokes: Vec<Stroke>, typed: Vec<Typed>) -> Answer {
    if !strokes.is_empty() {
        let size = desk.look(SIZE_FRESH).await?.size;
        desk.touch(strokes, size).await?;
    }
    desk.enter(typed).await?;
    done()
}

async fn dismiss_keyboard<P: Phone>(mut desk: OwnedMutexGuard<Desk<P>>, body: Value) -> Answer {
    let screen = desk.look(FRESH).await?;
    if !screen.has_keyboard() { return done() }
    let names: Vec<&str> = body["keyNames"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    let key = screen.tree.elements.iter().position(|element| {
        matches!(element.kind, "Button" | "Key") && element.label.as_deref().is_some_and(|label| names.contains(&label))
    });
    desk.tap(&screen, key.ok_or_else(|| refused("no key puts the keyboard away"))?).await?;
    done()
}

async fn press<P: Phone>(shared: &Shared<P>, button: Button) -> Answer {
    shared
        .with(move |mut desk| async move {
            desk.seen = None;
            desk.phone.press(button).await?;
            done()
        })
        .await
}

async fn unlock<P: Phone>(mut desk: OwnedMutexGuard<Desk<P>>) -> Answer {
    match desk.phone.locked().await {
        Ok(false) => done(),
        _ => Err(refused("a person must unlock the phone")),
    }
}

async fn app<P: Phone>(mut desk: OwnedMutexGuard<Desk<P>>, bundle: String, quit: bool) -> Answer {
    desk.seen = None;
    if quit { return Ok(json!(desk.phone.quit(bundle).await?).into()) }
    desk.phone.launch(bundle).await?;
    done()
}
