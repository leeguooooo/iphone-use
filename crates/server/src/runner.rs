//! Device control through the iphone-use device runner.
//!
//! The runner (`runner/IPhoneUseRunner`) is an XCTest bundle that runs *on the
//! phone* (default `http://127.0.0.1:8100` through the relay), reads iOS's own
//! accessibility tree and synthesizes the events itself — so nothing touches
//! the Mac's cursor, coordinates do not drift, and text goes in as a real
//! string (no keycode / Pinyin-IME caveat).
//!
//! This module is the daemon-side HTTP client for the runner's (W3C-ish) API.
//! Browser and agent input route here and fail closed when the device service
//! is unavailable.
//! Request shapes follow WebDriverAgent's routes (`/wda/...`), which the runner
//! serves for compatibility, and response parsers reject
//! both HTTP failures and W3C error envelopes.

use crate::timing::SendTimed as _;
use anyhow::{anyhow, Context, Result};
use std::time::Duration;

/// One finger's straight travel, runner points: `(from, to)`.
pub type FingerStroke = ((f64, f64), (f64, f64));

fn bounded_move_duration_ms(duration_ms: u64) -> u64 {
    duration_ms.clamp(80, 2_000)
}

/// Budget for the actionability half of [`RunnerClient::probe_health`]. Every
/// caller wraps the whole probe in a 15–20s timeout; a locked phone can stall
/// `POST /session` for the reqwest client's full 20s, which used to make the
/// *entire* observation vanish — a reachable runner then reported `runner:false`
/// for the whole reconnect and setup-runner.sh's hand-off verdict failed on it.
const ACTIONABILITY_PROBE_BUDGET: Duration = Duration::from_secs(10);
const WINDOW_SIZE_TTL: Duration = Duration::from_secs(30);

/// Budget for the session-less `GET /wda/locked` that precedes session
/// creation in `probe_health`. It is a plain in-process read on the runner.
const UNATTACHED_LOCK_BUDGET: Duration = Duration::from_secs(3);

/// How long the runner's main thread may stay on one request before "busy"
/// stops meaning "working". `/status` is answered off main and reports
/// `busy`/`busyMs` while a request runs there; a heavy screen's tree read
/// takes seconds to tens of seconds (hardware, iOS 27 Photos search grid:
/// ~29 s), so anything shorter is a slow page, not a dead runner.
pub const RUNNER_WEDGED_MS: u64 = 90_000;

/// How long the runner's main thread has been on its current request, from a
/// `/status` body (`{"value":{"busy":true,"busyMs":…}}`); `None` when idle or
/// when the runner does not say.
pub fn status_busy_ms(status: &serde_json::Value) -> Option<u64> {
    let value = status.get("value").unwrap_or(status);
    if value.get("busy").and_then(serde_json::Value::as_bool) != Some(true) {
        return None;
    }
    Some(value.get("busyMs").and_then(serde_json::Value::as_u64).unwrap_or(0))
}

/// What [`RunnerClient::reach`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunnerReach {
    /// `/status` answered; `busy_ms` as in [`status_busy_ms`].
    Answered { busy_ms: Option<u64> },
    /// `/status` got no HTTP answer at all.
    Silent,
}

/// Busy, but not for so long that the request it is on must be stuck: the
/// runner is serving a slow read and must be left to finish it.
pub fn busy_working(busy_ms: Option<u64>) -> bool {
    busy_ms.is_some_and(|ms| ms < RUNNER_WEDGED_MS)
}

/// The cheapest read that still proves the accessibility client works: the
/// foreground app's root element only. A heavy screen costs about what a
/// light one does here, so a failure means the runner cannot read at all.
pub const MINIMAL_READ_QUERY: &str =
    "format=json&excluded_attributes=visible,accessible&max_depth=1&max_nodes=1&extension_calls=0";

/// The bounded read an elements request falls back to once a full read
/// stalled on a heavy screen: deep enough for a grid's cells and their
/// labels, capped so the runner cannot spend half a minute on it.
pub const BOUNDED_READ_DEPTH: u32 = 12;
pub const BOUNDED_READ_NODES: u32 = 1500;

/// The `/source` query of [`RunnerClient::elements_bounded`]. An explicit
/// `max_depth` also turns off the runner's frontier re-rooting.
fn bounded_read_query() -> String {
    format!(
        "format=json&excluded_attributes=visible,accessible&max_depth={BOUNDED_READ_DEPTH}&max_nodes={BOUNDED_READ_NODES}&extension_calls=0"
    )
}

pub enum VolumeButton {
    Up,
    Down,
}

#[derive(Debug, PartialEq, Eq)]
pub enum VolumeButtonOutcome {
    Unsupported,
    ScopeChanged,
    Requested,
}

/// Pre-dispatch refusal or an acknowledged request; post-dispatch uncertainty is an error.
#[derive(Debug)]
pub enum SystemCaptureOutcome {
    Unsupported,
    ScopeChanged,
    Requested(serde_json::Value),
}

/// Session/settings and element lookups do not dispatch phone input. Shared
/// with the transport fence so a refused setup preserves known no-write receipts.
pub(crate) fn post_mutates_screen(path: &str) -> bool {
    let path = path.split('?').next().unwrap_or(path);
    !(path.ends_with("/session") || path.ends_with("/appium/settings")
        || path.ends_with("/elements") || path.ends_with("/element"))
}

/// How many complete trees [`RunnerClient::served_tree`] can look back over.
/// An agent acts on a tree it read moments ago; a few cover a batch.
const SERVED_TREES_CAP: usize = 8;

type ReadScope = std::sync::Arc<dyn Fn() -> bool + Send + Sync>;

/// A runner endpoint plus a lazily-created session id.
pub struct RunnerClient {
    base: String, // e.g. "http://192.168.0.190:8100"
    http: reqwest::Client,
    /// Signs every request with the device runner's per-launch token.
    auth: std::sync::Arc<crate::runner_token::TokenSource>,
    session: Option<String>,
    /// Last `GET /window/size` answer and when it was read. Every coordinate
    /// gesture needs the size to map normalized points, and the read costs
    /// ~180 ms on a real phone — more than a third of a tap. A short TTL keeps
    /// a burst of gestures on one read and still notices a rotation.
    window: Option<((f64, f64), std::time::Instant)>,
    /// The runner's own `GET /window/size` answer and when it was read: the
    /// screen as the UI is oriented, the same size the runner checks touch
    /// points against. A tree's Application frame may seed [`Self::window`]
    /// only when it matches this (#520: on iOS 15 a landscape app's root
    /// frame reads 375×812 while the oriented screen is 812×375).
    window_read: Option<((f64, f64), std::time::Instant)>,
    /// The last tree's Application frame, for reads that describe that tree
    /// ([`Self::screen_size_for_read`]); never used to map a gesture.
    tree_frame: Option<(f64, f64)>,
    /// When anything was last POSTed to runner (every gesture, key, value write,
    /// launch — and harmless lookups too: over-counting only skips a cache).
    posted_at: Option<std::time::Instant>,
    /// When the alert probe last found no alert. A tree read from the native
    /// runner sets it too: its `X-IPU-Alert: 0` header answers the same
    /// question from the same snapshot.
    no_alert_at: Option<std::time::Instant>,
    /// Whether the runner answers `GET /wda/settle` (on-device settle):
    /// `None` until asked, `Some(false)` after a 404 (WebDriverAgent, an older
    /// runner). Asked again whenever a new session starts (a new runner).
    device_settle: Option<bool>,
    value_read: bool,
    element_subtree: bool,
    element_evidence: bool,
    guarded_input: bool,
    selected_input_target: bool,
    input_continuation: bool,
    pending_input: crate::input_continuation::Store,
    volume_buttons: bool,
    system_capture_request: bool,
    /// The last tree read and when: snapshot-bound actions reuse it instead
    /// of reading the whole tree again (see [`Self::recent_tree`]).
    last_tree: Option<(std::sync::Arc<Vec<ElementRow>>, std::time::Instant)>,
    /// The last few complete trees read, newest last. A snapshot-bound action
    /// whose token no longer matches the live tree looks its snapshot up here
    /// to learn which element the index named (see [`Self::served_tree`]).
    /// Each keeps the authorization it was read under, so a tree read before
    /// an owner change or a privacy hold is never used afterwards.
    served_trees: std::collections::VecDeque<(std::sync::Arc<Vec<ElementRow>>, Option<ReadScope>)>,
    /// `(snapshot index, live index)` when the current snapshot-bound action
    /// found its row in a changed tree; the response reports it.
    pub rebound_row: Option<(usize, usize)>,
    pub(crate) activity_rebound_rect: Option<[f64;4]>,
    /// Whether the last [`Self::elements`] kept the tree read without
    /// `isVisible` (see [`Self::bounded_source`]): its rows' `visible` is
    /// geometric, and the next read keeps that mode until the tree shrinks
    /// well below the limit.
    lite_source: bool,
    /// What the read path has learned about tree sizes; decides when a read
    /// needs the size probe (see [`ProbeMemory::should_probe`]).
    probe: ProbeMemory,
    /// After a source deadline, avoid another full read on this device (#463).
    pub(crate) slow_source_until: Option<std::time::Instant>,
    /// `IPHONE_USE_SOURCE_VISIBLE=1`: read trees with `isVisible` again
    /// (size-probed). Off by default: every read skips it.
    full_visibility: bool,
    /// The screen as it stood after the last action settled, kept in memory
    /// only so `/agent/screenshot` can answer without a new capture. Dropped
    /// by the next screen-changing POST.
    settled_frame: Option<(std::sync::Arc<Capture>, std::time::Instant)>,
    settled_frame_generation: u64,
    observation_scope: Option<std::sync::Arc<dyn Fn() -> bool + Send + Sync>>,
    tree_scope: Option<std::sync::Arc<dyn Fn() -> bool + Send + Sync>>,
    /// Until when screenshots are not used to judge "settled" (a frame was
    /// slow or failed; see `settle_frame` in http.rs).
    settle_frames_paused_until: Option<std::time::Instant>,
    /// How long `probe_health` waits for session/lock/apps-list before
    /// settling on "up, not actionable". Tests shrink it.
    actionability_budget: Duration,
    /// The actionability the last full health probe found, reported again
    /// while the runner is busy on a slow read instead of queueing session
    /// and apps-list requests behind it.
    last_actionable: bool,
}

/// Smoothed round trip of runner's no-op `/status`, in ms (0 = not measured).
static RUNNER_RTT_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn record_rtt(elapsed: Duration) {
    use std::sync::atomic::Ordering;
    let sample = elapsed.as_millis().min(60_000) as u64;
    let previous = RUNNER_RTT_MS.load(Ordering::Relaxed);
    // Exponential smoothing: one Wi-Fi hiccup should not swing the reading.
    let next = if previous == 0 { sample } else { (previous * 3 + sample) / 4 };
    RUNNER_RTT_MS.store(next.max(1), Ordering::Relaxed);
}

/// The transport's round trip to runner as last measured, if it has been.
pub fn runner_rtt_ms() -> Option<u64> {
    match RUNNER_RTT_MS.load(std::sync::atomic::Ordering::Relaxed) {
        0 => None,
        ms => Some(ms),
    }
}

/// What a screenshot asks the runner for (see [`RunnerClient::screenshot_sized`]).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ShotRequest {
    /// Longest side in pixels; `None` = full resolution.
    pub max_side: Option<u32>,
    /// JPEG at `quality` (0–1) instead of PNG.
    pub jpeg: bool,
    pub quality: f32,
}

impl ShotRequest {
    /// JPEG quality for sized screenshots: text stays crisp at 1024–1600 px,
    /// a phone screen comes to ~50–100 KB.
    pub const DEFAULT_QUALITY: f32 = 0.7;

    pub fn jpeg(max_side: Option<u32>) -> Self {
        Self {
            max_side,
            jpeg: true,
            quality: Self::DEFAULT_QUALITY,
        }
    }

    /// The WebDriverAgent-compatible full-resolution PNG (no query at all).
    pub fn full_png() -> Self {
        Self {
            max_side: None,
            jpeg: false,
            quality: Self::DEFAULT_QUALITY,
        }
    }

    /// `?max_side=…&format=…&quality=…`, or nothing for [`Self::full_png`]
    /// (an old runner and WebDriverAgent see exactly the request they know).
    pub fn query(&self) -> String {
        if *self == Self::full_png() {
            return String::new();
        }
        let mut query = Vec::new();
        if let Some(side) = self.max_side {
            query.push(format!("max_side={side}"));
        }
        if self.jpeg {
            query.push("format=jpeg".to_string());
            query.push(format!("quality={:.2}", self.quality.clamp(0.0, 1.0)));
        } else {
            query.push("format=png".to_string());
        }
        format!("?{}", query.join("&"))
    }
}

/// An image's encoding, from its first bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageFormat {
    Png,
    Jpeg,
    Other,
}

impl ImageFormat {
    pub fn of(bytes: &[u8]) -> Self {
        if bytes.starts_with(&[0x89, b'P', b'N', b'G']) {
            Self::Png
        } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
            Self::Jpeg
        } else {
            Self::Other
        }
    }
}

/// One screenshot as the runner sent it.
#[derive(Clone, Debug, PartialEq)]
pub struct Capture {
    pub bytes: Vec<u8>,
    pub format: ImageFormat,
    /// Pixel size of `bytes` and of the full capture, from the runner's
    /// `X-IPU-Image-*` headers; `None` from a runner that does not size
    /// screenshots (it sent the full PNG and ignored the query).
    pub size: Option<(u32, u32)>,
    pub source_size: Option<(u32, u32)>,
}

impl Capture {
    /// A full-resolution PNG from the old path.
    pub fn full_png(bytes: Vec<u8>) -> Self {
        Self {
            format: ImageFormat::of(&bytes),
            bytes,
            size: None,
            source_size: None,
        }
    }

    fn from_runner(bytes: Vec<u8>, headers: &reqwest::header::HeaderMap) -> Self {
        let number = |name: &str| {
            headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.trim().parse::<u32>().ok())
                .filter(|&v| v > 0)
        };
        let pair = |w: &str, h: &str| number(w).zip(number(h));
        Self {
            format: ImageFormat::of(&bytes),
            bytes,
            size: pair("x-ipu-image-width", "x-ipu-image-height"),
            source_size: pair("x-ipu-image-source-width", "x-ipu-image-source-height"),
        }
    }

    /// The runner sized this capture itself (it answered the sizing query).
    pub fn sized_on_device(&self) -> bool {
        self.size.is_some()
    }

    /// Whether this capture can answer a request for `max_side` (`None`:
    /// full resolution) without losing pixels: a full capture answers
    /// anything, a shrunk one only requests no larger than itself.
    pub fn covers(&self, max_side: Option<u32>) -> bool {
        let full = match (self.size, self.source_size) {
            (None, _) => true,
            (Some(size), Some(source)) => size == source,
            (Some(_), None) => false,
        };
        if full {
            return true;
        }
        match (max_side, self.size) {
            (Some(side), Some((w, h))) => side <= w.max(h),
            _ => false,
        }
    }
}

/// Why a screenshot failed, for the caller (`cause` in the 502/504 body).
/// `timeout` and `body_truncated` are what a degraded link does to a large
/// capture (the relay closes mid-body) — worth one smaller retry; the rest
/// are not.
pub fn screenshot_failure_cause(error: &anyhow::Error) -> &'static str {
    for cause in error.chain() {
        if cause.downcast_ref::<RunnerHttpError>().is_some() {
            return "runner_error";
        }
        if let Some(error) = cause.downcast_ref::<reqwest::Error>() {
            if error.is_timeout() {
                return "timeout";
            }
            if error.is_connect() {
                return "connect";
            }
            if error.is_body() || error.is_decode() {
                return "body_truncated";
            }
            if error.is_status() {
                return "runner_error";
            }
            if error.is_request() {
                return "connection_lost";
            }
        }
    }
    let text = format!("{error:#}");
    if text.contains("response is not JSON") || text.contains("decode screenshot base64") {
        // A body cut short parses as broken JSON.
        "body_truncated"
    } else if text.contains("GET /screenshot failed (") {
        "runner_error"
    } else {
        "other"
    }
}

/// Whether a screenshot failure is the link's, so one smaller retry may get
/// through.
pub fn screenshot_failure_retryable(cause: &str) -> bool {
    matches!(cause, "timeout" | "body_truncated" | "connection_lost")
}

impl RunnerClient {
    /// `base_url` is the runner server root, e.g. `http://<phone-ip>:8100` (LAN) or
    /// `http://127.0.0.1:8100` when tunneled over USB with `iproxy 8100 8100`.
    pub fn new(base_url: impl Into<String>) -> Result<Self> {
        let http = Self::build_http()?;
        Ok(Self {
            base: base_url.into().trim_end_matches('/').to_string(),
            http,
            auth: std::sync::Arc::new(crate::runner_token::TokenSource::instance()),
            session: None,
            window: None,
            window_read: None,
            tree_frame: None,
            posted_at: None,
            no_alert_at: None,
            device_settle: None,
            value_read: false,
            element_subtree: false,
            element_evidence: false,
            guarded_input: false,
            selected_input_target: false,
            input_continuation: false,
            pending_input: crate::input_continuation::Store::default(),
            volume_buttons: false,
            system_capture_request: false,
            last_tree: None,
            served_trees: std::collections::VecDeque::new(),
            rebound_row: None,
            activity_rebound_rect: None,
            lite_source: false,
            probe: ProbeMemory::default(),
            slow_source_until: None,
            full_visibility: full_visibility_requested(),
            settled_frame: None,
            settled_frame_generation: 0,
            observation_scope: None,
            tree_scope: None,
            settle_frames_paused_until: None,
            actionability_budget: ACTIONABILITY_PROBE_BUDGET,
            last_actionable: false,
        })
    }

    fn build_http() -> Result<reqwest::Client> {
        reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(3))
            .timeout(Duration::from_secs(20))
            .build()
            .context("build reqwest client for runner")
    }

    /// Forget everything learned from the runner that was serving until now:
    /// its session and what was read through it, the cached launch token, and
    /// every pooled connection (which may still lead into a relay or tunnel
    /// that served the previous launch). Setup calls this through
    /// `POST /agent/runner-handoff` when it has just verified a NEW runner
    /// and the daemon still cannot reach it.
    pub fn forget_runner(&mut self) {
        self.invalidate_session();
        self.last_actionable = false;
        self.device_settle = None;
        self.settled_frame = None;
        self.settle_frames_paused_until = None;
        self.auth.forget();
        if let Ok(http) = Self::build_http() {
            self.http = http;
        }
    }

    /// Sign requests with the token in `source` instead of this instance's
    /// (tests, tools pointed at another state dir).
    pub fn with_runner_auth(mut self, source: crate::runner_token::TokenSource) -> Self {
        self.auth = std::sync::Arc::new(source);
        self
    }

    /// `GET /status` — health/liveness probe (no session required).
    /// Returns true when runner answers with a ready state. Each answer also
    /// feeds [`runner_rtt_ms`]: `/status` does no work on the phone, so its time
    /// is the transport's round trip.
    pub async fn is_up(&self) -> bool {
        self.status_probe().await.is_ok()
    }

    /// [`Self::is_up`] with the reason when it is not: the transport error,
    /// or the status and error the runner answered with (a 401 is a request
    /// signed with another launch's token, or not signed at all).
    pub async fn status_probe(&self) -> std::result::Result<(), String> {
        self.status_probe_busy().await.map(|_| ())
    }

    /// [`Self::status_probe`] that also returns how long the runner's main
    /// thread has been busy (see [`status_busy_ms`]).
    pub async fn status_probe_busy(&self) -> std::result::Result<Option<u64>, String> {
        let started = std::time::Instant::now();
        match self
            .http
            .get(format!("{}/status", self.base))
            .send_signed(&self.auth)
            .await
        {
            Ok(r) => {
                record_rtt(started.elapsed());
                let status = r.status();
                if status.is_success() {
                    // What the runner says about the daemon it hosts on the
                    // phone (`phone_daemon` in /agent/status).
                    let body: serde_json::Value = r.json().await.unwrap_or_default();
                    crate::phone_daemon::note_runner_status(&body);
                    return Ok(status_busy_ms(&body));
                }
                let body = r.text().await.unwrap_or_default();
                let error = serde_json::from_str::<serde_json::Value>(&body)
                    .ok()
                    .and_then(|v| {
                        let value = v.get("value")?;
                        let code = value.get("error")?.as_str()?.to_string();
                        let message = value.get("message").and_then(|m| m.as_str());
                        Some(match message {
                            Some(message) => format!("{code}: {message}"),
                            None => code,
                        })
                    })
                    .unwrap_or_else(|| body_summary(&body));
                Err(format!(
                    "GET /status answered HTTP {} ({error})",
                    status.as_u16()
                ))
            }
            Err(error) => Err(format!("GET /status: {error:#}")),
        }
    }

    /// Device screen lock state (`GET /wda/locked`). XCUITest cannot drive a
    /// locked phone, so this disambiguates a "ready but won't act" runner (locked,
    /// recoverable by unlocking) from a genuinely wedged one.
    pub async fn locked(&mut self) -> Result<bool> {
        let sid = self.ensure_session().await?.to_string();
        self.locked_in_session(&sid).await
    }

    async fn locked_in_session(&self, sid: &str) -> Result<bool> {
        let body = self
            .http
            .get(format!("{}/session/{}/wda/locked", self.base, sid))
            .send_signed(&self.auth)
            .await
            .context("GET /wda/locked")?
            .error_for_status()
            .context("/wda/locked status")?
            .text()
            .await
            .context("parse /wda/locked")?;
        parse_runner_value(&body, "GET /wda/locked")?
            .as_bool()
            .ok_or_else(|| {
                anyhow!("GET /wda/locked returned a non-boolean value ({})", body_summary(&body))
            })
    }

    /// Session-less `GET /wda/locked`. runner serves this route `withoutSession`
    /// (FBCustomCommands), so it answers even while a locked phone would stall
    /// `POST /session` — which is exactly when the answer matters most.
    pub async fn locked_unattached(&self) -> Result<bool> {
        let body = self
            .http
            .get(format!("{}/wda/locked", self.base))
            .send_signed(&self.auth)
            .await
            .context("GET /wda/locked (unattached)")?
            .error_for_status()
            .context("/wda/locked (unattached) status")?
            .text()
            .await
            .context("parse /wda/locked (unattached)")?;
        parse_runner_value(&body, "GET /wda/locked (unattached)")?
            .as_bool()
            .ok_or_else(|| {
                anyhow!("GET /wda/locked returned a non-boolean value ({})", body_summary(&body))
            })
    }

    /// Unlock a phone that has no passcode (`POST /wda/unlock`). The native
    /// runner presses Home until it opens (a dark Face ID phone needs two
    /// presses) and refuses without pressing anything when a passcode is set.
    pub async fn unlock(&mut self) -> Result<()> {
        let response = self
            .post_req(format!("{}/wda/unlock", self.base))
            .json(&serde_json::json!({}))
            .send_signed(&self.auth)
            .await
            .context("POST /wda/unlock")?;
        ensure_runner_success(response, "POST /wda/unlock").await?;
        Ok(())
    }

    /// A handle for the runner's keep-awake lease that does not need this
    /// client's lock: renewing it must never wait behind a slow tree read.
    pub fn keep_awake_endpoint(&self) -> KeepAwakeEndpoint {
        KeepAwakeEndpoint {
            base: self.base.clone(),
            http: self.http.clone(),
            auth: self.auth.clone(),
        }
    }

    /// The runner's address and signing for the on-phone daemon's routes,
    /// without holding this client's lock across the request.
    pub fn phone_daemon_endpoint(&self) -> crate::phone_daemon::Endpoint {
        crate::phone_daemon::Endpoint {
            base: self.base.clone(),
            http: self.http.clone(),
            auth: self.auth.clone(),
        }
    }

    /// Probe runner at the ACTION level, not just `/status`. `GET /status` lies:
    /// it keeps reporting `ready` even when every UI action fails Code=41 "Not
    /// authorized for performing UI testing actions" — the "zombie ready" state
    /// caused by a locked phone, sleep, or a severed testmanagerd/CoreDevice
    /// connection (e.g. after a WARP toggle). To catch that, additionally run a
    /// cheap real action (`wda/apps/list`, which needs the live test connection);
    /// only if THAT succeeds is the runner actually drivable.
    ///
    /// Do not use `wda/activeAppInfo` here. runner implements that route by
    /// resolving the current application object, which can request a full
    /// accessibility snapshot. Large views such as WeChat's chat list can make
    /// that supposedly cheap health probe hang until the daemon marks an
    /// otherwise healthy runner unavailable. `wda/apps/list` asks
    /// testmanagerd for the active process list without traversing the
    /// foreground app's element tree, and is also safe on the Home screen.
    pub async fn probe_health(&mut self) -> RunnerHealth {
        self.probe_health_detailed().await.0
    }

    /// [`Self::probe_health`] plus, when the runner did not answer `/status`,
    /// why (see [`Self::status_probe`]).
    pub async fn probe_health_detailed(&mut self) -> (RunnerHealth, Option<String>) {
        let busy = match self.status_probe_busy().await {
            Ok(busy) => busy,
            Err(error) => return (RunnerHealth::down(), Some(error)),
        };
        // Main is still on a slow request (a heavy tree read): session,
        // lock and apps-list requests would only queue behind it, time out,
        // drop the session and queue a `POST /session` too — the pile-up seen
        // on a Photos search grid. Keep the last verdict; the next probe
        // after the read finishes decides.
        if busy_working(busy) {
            tracing::debug!(
                busy_ms = busy.unwrap_or(0),
                "runner main thread busy on a slow request; keeping the last health verdict"
            );
            // The runner answers a known lock state off main, so a phone
            // that locked during the slow read is still reported.
            let locked = tokio::time::timeout(UNATTACHED_LOCK_BUDGET, self.locked_unattached())
                .await
                .ok()
                .and_then(Result::ok);
            return (
                RunnerHealth {
                    up: true,
                    actionable: self.last_actionable && locked != Some(true),
                    locked,
                },
                None,
            );
        }
        let health = self.probe_reachable_health().await;
        self.last_actionable = health.actionable;
        (health, None)
    }

    /// How long the runner's main thread has been on its current request,
    /// asked through `/status` (answered off main, so it never queues behind
    /// the request it reports on). `None` when idle or unreachable.
    pub async fn main_busy_ms(&self) -> Option<u64> {
        tokio::time::timeout(Duration::from_secs(3), self.status_probe_busy())
            .await
            .ok()
            .and_then(Result::ok)
            .flatten()
    }

    /// Whether anything answers at the runner's address, asked after a read got
    /// nothing back. `/status` is answered off the main thread, so a runner
    /// stuck on a heavy tree still answers it: silence means the connection
    /// (or the runner) is gone, not that the page is slow.
    pub async fn reach(&self) -> RunnerReach {
        let reply = self
            .http
            .get(format!("{}/status", self.base))
            .send_signed(&self.auth);
        match tokio::time::timeout(Duration::from_secs(3), reply).await {
            // Any HTTP reply, an error status included, came over the link.
            Ok(Ok(reply)) => {
                let body = tokio::time::timeout(Duration::from_secs(1), reply.json()).await;
                RunnerReach::Answered {
                    busy_ms: body
                        .ok()
                        .and_then(std::result::Result::ok)
                        .as_ref()
                        .and_then(status_busy_ms),
                }
            }
            Ok(Err(_)) | Err(_) => RunnerReach::Silent,
        }
    }

    /// The rest of [`Self::probe_health`] once `/status` answered.
    async fn probe_reachable_health(&mut self) -> RunnerHealth {
        // Reachability is settled here; everything below only decides
        // actionability. Read the lock state without a session first: a
        // locked phone stalls `POST /session`, so asking after would mean
        // learning "locked" only from a timeout. Answered up front, a locked
        // phone is reported immediately and session creation is skipped.
        let unattached_locked =
            tokio::time::timeout(UNATTACHED_LOCK_BUDGET, self.locked_unattached())
                .await
                .ok()
                .and_then(Result::ok);
        if unattached_locked == Some(true) {
            self.invalidate_session();
            return RunnerHealth {
                up: true,
                actionable: false,
                locked: Some(true),
            };
        }
        // Session creation can still stall past the callers' probe budget.
        // When it does, the honest answer is "up, not actionable" with
        // whatever lock state the unattached read gave — not "no observation".
        match tokio::time::timeout(self.actionability_budget, self.probe_actionability()).await {
            Ok(health) => health,
            Err(_) => {
                self.invalidate_session();
                RunnerHealth {
                    up: true,
                    actionable: false,
                    locked: unattached_locked,
                }
            }
        }
    }

    /// The session-scoped half of [`Self::probe_health`]: lock state plus a
    /// real testmanagerd-backed action. Always reports `up: true`.
    async fn probe_actionability(&mut self) -> RunnerHealth {
        let sid = match self.ensure_session().await {
            Ok(s) => s.to_string(),
            Err(_) => {
                return RunnerHealth {
                    up: true,
                    actionable: false,
                    locked: None,
                }
            }
        };
        // After the unattached lock gate and session creation, both GETs
        // are independent. Overlap their network round trips while keeping
        // the exclusive RunnerClient borrow and requiring both verdicts.
        let apps = async {
            let reply = self.http
                .get(format!("{}/session/{}/wda/apps/list", self.base, sid))
                .send_signed(&self.auth)
                .await?;
            ensure_runner_success(reply, "GET /wda/apps/list").await
        };
        let (lock, apps) = tokio::join!(self.locked_in_session(&sid), apps);
        let locked = lock.ok();
        let active_apps_actionable = apps.is_ok();
        // A live testmanagerd connection is necessary but not sufficient:
        // runner can still answer apps/list while the iPhone is locked. Treat an
        // unreadable or positive lock state as non-actionable so callers never
        // inject a gesture into the lock screen after the phone sleeps.
        let actionable = locked == Some(false) && active_apps_actionable;
        if !actionable {
            // Drop the severed session so the next caller re-creates one.
            self.invalidate_session();
        }
        RunnerHealth {
            up: true,
            actionable,
            locked,
        }
    }

    /// Ensure a session exists, creating one if needed. runner accepts an empty
    /// capabilities match and returns a session id (mirrored at top level and
    /// under `value.sessionId` across versions — we accept either).
    pub async fn ensure_session(&mut self) -> Result<&str> {
        if self.session.is_none() {
            // XCUITest waits for the app to go idle and for animations to
            // cool off around every action — up to 10 s in an app that never
            // stops animating (a carousel, a video). The daemon observes the
            // screen itself (MJPEG, its own settle reads), so the wait buys
            // nothing and turns a 0.3 s tap into seconds.
            let body = serde_json::json!({
                "capabilities": {
                    "alwaysMatch": { "shouldWaitForQuiescence": false },
                    "firstMatch": [{}]
                }
            });
            let text = self
                .post_req(format!("{}/session", self.base))
                .json(&body)
                .send_signed(&self.auth)
                .await
                .context("POST /session")?
                .error_for_status()
                .context("POST /session status")?
                .text()
                .await
                .context("POST /session body")?;
            self.session = Some(parse_session_id(&text)?);
            self.window = None;
            self.window_read = None;
            self.no_alert_at = None;
            self.pending_input.clear();
            self.input_continuation = serde_json::from_str::<serde_json::Value>(&text).ok()
                .and_then(|value| value.pointer("/value/capabilities/ipu:inputContinuation").and_then(serde_json::Value::as_bool)) == Some(true);
            self.guarded_input = serde_json::from_str::<serde_json::Value>(&text).ok()
                .and_then(|value| value.pointer("/value/capabilities/ipu:guardedInput").and_then(serde_json::Value::as_bool)) == Some(true);
            self.selected_input_target = serde_json::from_str::<serde_json::Value>(&text).ok()
                .and_then(|value| value.pointer("/value/capabilities/ipu:selectedInputTarget").and_then(serde_json::Value::as_bool)) == Some(true);
            self.value_read = serde_json::from_str::<serde_json::Value>(&text).ok()
                .and_then(|value| value.pointer("/value/capabilities/ipu:valueRead").and_then(serde_json::Value::as_bool)) == Some(true);
            self.element_subtree = serde_json::from_str::<serde_json::Value>(&text).ok()
                .and_then(|value| value.pointer("/value/capabilities/ipu:elementSubtree").and_then(serde_json::Value::as_bool)) == Some(true);
            self.element_evidence = serde_json::from_str::<serde_json::Value>(&text).ok()
                .and_then(|value| value.pointer("/value/capabilities/ipu:elementEvidence").and_then(serde_json::Value::as_bool)) == Some(true);
            self.volume_buttons = serde_json::from_str::<serde_json::Value>(&text).ok()
                .and_then(|value| value.pointer("/value/capabilities/ipu:volumeButtons").and_then(serde_json::Value::as_bool)) == Some(true);
            self.system_capture_request = serde_json::from_str::<serde_json::Value>(&text).ok()
                .and_then(|value| value.pointer("/value/capabilities/ipu:systemCaptureRequest").and_then(serde_json::Value::as_bool)) == Some(true);
            self.device_settle = None;
            {
                let sid = self.session.as_deref().unwrap().to_string();
                let result = self
                    .post_req(format!("{}/session/{}/appium/settings", self.base, sid))
                    .json(&serde_json::json!({ "settings": {
                        "waitForIdleTimeout": 0,
                        "animationCoolOffTimeout": 0,
                    }}))
                    // A runner slow to answer must not hold session setup.
                    .timeout(Duration::from_secs(2))
                    .send_signed(&self.auth)
                    .await;
                // Best effort: an older runner without these settings still
                // works, just slower.
                match result {
                    Ok(response) => {
                        if let Err(error) =
                            ensure_runner_success(response, "POST /appium/settings (idle)").await
                        {
                            tracing::debug!("could not disable runner idle waits: {error:#}");
                        }
                    }
                    Err(error) => tracing::debug!("could not disable runner idle waits: {error:#}"),
                }
            }
            // Opt-in bounded-snapshot settings (issue #44): apps with an
            // enormous accessibility tree (hardware-reported with KakaoTalk)
            // can make runner's hierarchy snapshot run so long that testmanagerd
            // kills the whole runner (`** BUILD INTERRUPTED **`) and the
            // device goes blocked. runner's `snapshotMaxDepth` /
            // `customSnapshotTimeout` settings live in its process-global
            // configuration, so applying them once per session also bounds the
            // session-less `/source` reads behind `/agent/elements`. Off by
            // default — behavior is byte-identical unless the operator sets
            // the env vars. Best-effort: a failure to apply must not take
            // down session creation.
            if let Some(settings) = snapshot_settings_from_env() {
                let sid = self.session.as_deref().unwrap().to_string();
                let result = self
                    .post_req(format!("{}/session/{}/appium/settings", self.base, sid))
                    .json(&serde_json::json!({ "settings": settings }))
                    .send_signed(&self.auth)
                    .await;
                match result {
                    Ok(response) => {
                        if let Err(error) =
                            ensure_runner_success(response, "POST /appium/settings (snapshot)").await
                        {
                            tracing::warn!("apply runner snapshot settings: {error:#}");
                        }
                    }
                    Err(error) => tracing::warn!("apply runner snapshot settings: {error:#}"),
                }
            }
        }
        Ok(self.session.as_deref().unwrap())
    }

    /// Session-less `GET /source?format=json` — the active UI tree as JSON.
    ///
    /// runner explicitly exposes this route without a session and resolves the
    /// current active application itself. That matters for system-owned remote
    /// views such as the document picker: an app-scoped session can go stale or
    /// stay bound to the presenting app while the visible picker is elsewhere.
    /// Source reads are read-only, so avoiding session creation also removes a
    /// source/session churn loop during relay recovery.
    pub async fn source(&mut self) -> Result<serde_json::Value> {
        let mut tree=self.source_excluding(None).await?;
        if let Some(root)=tree.as_object_mut(){root.remove("_ipu_tree_coverage");}
        Ok(tree)
    }

    /// Can the runner read the screen right now? A light tree read (no
    /// visibility or accessibility attributes), used to tell a runner that
    /// only answers `/status` from one that can do its job.
    ///
    /// Only the root element is read ([`MINIMAL_READ_QUERY`]): a full tree on
    /// a heavy screen takes tens of seconds and would make a working runner
    /// look broken, and every such read queues on the runner's main thread
    /// in front of the caller's own reads.
    pub async fn read_probe(&mut self) -> bool {
        let url = format!("{}/source?{MINIMAL_READ_QUERY}", self.base);
        let Ok(response) = self.http.get(url).send_signed(&self.auth).await else {
            return false;
        };
        let status = response.status();
        let Ok(body) = response.text().await else {
            return false;
        };
        if !status.is_success() {
            // A foreground refusal is the runner reading and answering: the
            // read path works, the screen is just ambiguous (#447).
            return RunnerHttpError::from_body("GET /source (minimal)", status, &body)
                .foreground_unproven();
        }
        parse_runner_value(&body, "GET /source (minimal)").is_ok()
    }

    /// [`Self::source`] with runner's `excluded_attributes` (comma-separated
    /// attribute names such as `visible`), which runner then never computes.
    async fn source_excluding(&mut self, excluded: Option<&str>) -> Result<serde_json::Value> {
        let mut url = match excluded {
            Some(names) => format!("{}/source?format=json&excluded_attributes={names}", self.base),
            None => format!("{}/source?format=json", self.base),
        };
        // The native runner answers "is a system alert up?" beside the tree.
        // It is free when the tree already shows it; otherwise it costs a
        // SpringBoard snapshot, so ask only when the alert probe would have to
        // go out anyway (WebDriverAgent ignores the parameter).
        if !self.no_alert_known() {
            url.push_str("&alert_scan=1");
        }
        let asked_at = std::time::Instant::now();
        let response = self
            .http
            .get(url)
            .send_signed(&self.auth)
            .await
            .context("GET /source")?;
        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            return Err(RunnerHttpError::from_body("GET /source", status, &body).into());
        }
        // The native runner checks for a system alert in the same pass
        // (`X-IPU-Alert`), so the alert probe after this read costs nothing.
        let alert = response
            .headers()
            .get("x-ipu-alert")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let coverage = SnapshotCoverage::from_headers(response.headers());
        let body = response.text().await.context("parse /source")?;
        let mut value = parse_runner_value(&body, "GET /source")?;
        let root=value.as_object_mut().ok_or_else(||anyhow::anyhow!("/source must return a tree object"))?;
        root.insert("_ipu_tree_coverage".into(),coverage.as_str().into());
        match alert.as_deref() {
            Some("0") => self.no_alert_at = Some(asked_at),
            Some("1") => self.no_alert_at = None,
            _ => {}
        }
        Ok(value)
    }

    /// Wait on the phone until the screen stops changing (`GET /wda/settle`,
    /// native runner only): small grayscale captures compared every ~50 ms
    /// there, instead of full screenshots shipped here and compared. `None`
    /// when the runner lacks the route (remembered until the next session) or
    /// the call failed; the caller then settles the old way.
    pub async fn device_settle(
        &mut self,
        budget: Duration,
        quiet: Duration,
        min_wait: Duration,
    ) -> Option<DeviceSettle> {
        if self.device_settle == Some(false) {
            return None;
        }
        let url = format!(
            "{}/wda/settle?budget_ms={}&quiet_ms={}&min_ms={}",
            self.base,
            budget.as_millis(),
            quiet.as_millis(),
            min_wait.as_millis()
        );
        let response = self
            .http
            .get(url)
            .timeout(budget + min_wait + Duration::from_secs(3))
            .send_signed(&self.auth)
            .await;
        let value = match response {
            Ok(response) => match ensure_runner_success(response, "GET /wda/settle").await {
                Ok(value) => value,
                Err(error) => {
                    if runner_error_is_not_found(&error)
                        || format!("{error:#}").contains("unknown command")
                    {
                        self.device_settle = Some(false);
                    } else {
                        tracing::debug!("on-device settle failed: {error:#}");
                    }
                    return None;
                }
            },
            Err(error) => {
                tracing::debug!("on-device settle failed: {error:#}");
                return None;
            }
        };
        let stable = value.get("stable").and_then(serde_json::Value::as_bool)?;
        let frames = value
            .get("frames")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        // Fewer than two frames compared (a capture failed or timed out) is
        // no verdict at all: the caller settles the old way rather than
        // reporting a still screen as unsettled.
        if !stable && frames < 2 {
            if let Some(error) = value.get("error").and_then(serde_json::Value::as_str) {
                tracing::info!("on-device settle compared {frames} frame(s): {error}");
            }
            return None;
        }
        self.device_settle = Some(true);
        Some(DeviceSettle {
            stable,
            blank: value
                .get("blank")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false),
            frames,
        })
    }

    /// Find one element. `using` is a runner locator strategy — "accessibility id"
    /// (the iOS accessibility label, e.g. a button's title), "class chain",
    /// "predicate string", "name", or "xpath". Returns the element id.
    pub async fn find_element(&mut self, using: &str, value: &str) -> Result<String> {
        let sid = self.ensure_session().await?.to_string();
        let text = self
            .post_req(format!("{}/session/{}/element", self.base, sid))
            .json(&serde_json::json!({ "using": using, "value": value }))
            .send_signed(&self.auth)
            .await
            .context("POST /element")?
            .error_for_status()
            .context("POST /element status")?
            .text()
            .await
            .context("POST /element body")?;
        parse_element_id(&text).with_context(|| format!("no element for {using}={value}: {text}"))
    }

    /// Find ALL elements matching a locator (`POST .../elements`, plural), in
    /// document order. Returns their element ids. Used to address the Nth
    /// element of a kind (e.g. the 3 columns of a date PickerWheel) when none
    /// has a usable label.
    pub async fn find_elements(&mut self, using: &str, value: &str) -> Result<Vec<String>> {
        Ok(self.find_element_matches(using, value).await?.ids)
    }

    /// Live matches with producer coverage. A one-item prefix is not a unique target.
    pub async fn find_element_matches(&mut self, using: &str, value: &str) -> Result<ElementMatches> {
        self.element_matches("elements".into(), using, value).await
    }

    /// The same below one already resolved element, whose subtree is read afresh.
    pub async fn find_element_matches_within(&mut self, container: &str, using: &str, value: &str) -> Result<ElementMatches> {
        self.element_matches(format!("element/{container}/elements"), using, value).await
    }

    async fn element_matches(&mut self, path: String, using: &str, value: &str) -> Result<ElementMatches> {
        let sid = self.ensure_session().await?.to_string();
        let response = self
            .post_req(format!("{}/session/{}/{path}", self.base, sid))
            .json(&serde_json::json!({ "using": using, "value": value }))
            .send_signed(&self.auth)
            .await
            .context("POST /elements")?;
        let coverage = SnapshotCoverage::from_headers(response.headers());
        let value = ensure_runner_success(response, "POST /elements").await?;
        let elements = value.as_array()
            .ok_or_else(|| anyhow!("POST /elements returned non-array value"))?;
        let ids = elements.iter().map(|element| {
            element.get("ELEMENT")
                .or_else(|| element.get("element-6066-11e4-a52e-4f735466cecf"))
                .and_then(|value| value.as_str()).filter(|value| !value.is_empty())
                .map(String::from).ok_or_else(|| anyhow!("POST /elements returned an invalid element reference"))
        }).collect::<Result<Vec<_>>>()?;
        Ok(ElementMatches { ids, coverage })
    }

    /// Resolve a unique action target; singular /element remains a read API.
    async fn find_unique_element(&mut self, using: &str, value: &str) -> Result<String> {
        let matches = self.find_element_matches(using, value).await?;
        if !matches.coverage.is_complete() { return Err(anyhow!("element target scope is not proven complete")); }
        match matches.ids.as_slice() {
            [id] => Ok(id.clone()),
            _ => Err(anyhow!("element action needs exactly one proven match")),
        }
    }

    /// One explicitly selected element's full AX value. Older runners refuse;
    /// their bounded snapshot string is never promoted to a complete value.
    pub async fn read_element_value(&mut self, id: &str, max_utf16: u32) -> Result<serde_json::Value> {
        let sid=self.ensure_session().await?.to_string();
        if !self.value_read {
            return Err(RunnerHttpError {
                operation: "GET element value".into(), status: reqwest::StatusCode::NOT_IMPLEMENTED,
                code: Some("unsupported operation".into()), message: Some("runner lacks ipu:valueRead".into()),
            }.into());
        }
        let response=self.http.get(format!("{}/session/{}/element/{}/value?complete=1",self.base,sid,id))
            .query(&[("max_utf16",max_utf16)]).send_signed(&self.auth).await?;
        ensure_runner_success(response,"GET element value").await
    }

    /// Fetch only the retained AX element's bounded subtree on the phone.
    /// Rows are read-only local indices: they are NOT saved in the screen-token
    /// cache. Keep the original snapshot/locator to address later actions.
    /// Legacy runners explicitly refuse; never fetch /source as a substitute.
    pub async fn element_subtree(
        &mut self, element_id: &str, max_depth: u32, max_nodes: u32,
    ) -> Result<ElementSubtree> {
        if !(1..=64).contains(&max_depth) || !(1..=5000).contains(&max_nodes) {
            return Err(anyhow!("subtree requires max_depth in 1..=64 and max_nodes in 1..=5000"));
        }
        let sid = self.ensure_session().await?.to_owned();
        if !self.element_subtree {
            return Err(unsupported_element_read("GET element subtree", "ipu:elementSubtree"));
        }
        let mut url = reqwest::Url::parse(&format!("{}/session/", self.base))?;
        url.path_segments_mut().map_err(|_| anyhow!("runner base cannot hold path segments"))?
            .pop_if_empty().extend([sid.as_str(), "element", element_id, "ipu", "subtree"]);
        let response = self.http.get(url)
            .query(&[("max_depth", max_depth), ("max_nodes", max_nodes)])
            .send_signed(&self.auth).await.context("GET element subtree")?;
        let coverage = SnapshotCoverage::from_headers(response.headers());
        let root = ensure_runner_success(response, "GET element subtree").await?;
        if !root.is_object() { return Err(anyhow!("element subtree must return a tree object")); }
        let mut rows = Vec::new();
        flatten_tree(&root, 0, &mut rows);
        Ok(ElementSubtree { root, rows, coverage })
    }

    /// One shallow element read, or at most four frame samples polled inside
    /// the phone. Missing attributes are None, never evidence of true/false.
    /// Does not mutate, retry input, fetch a whole tree, or update screen tokens.
    pub async fn element_evidence(
        &mut self, element_id: &str, stability: bool,
    ) -> Result<ElementEvidence> {
        let sid = self.ensure_session().await?.to_owned();
        if !self.element_evidence {
            return Err(unsupported_element_read("GET element evidence", "ipu:elementEvidence"));
        }
        let mut url = reqwest::Url::parse(&format!("{}/session/", self.base))?;
        url.path_segments_mut().map_err(|_| anyhow!("runner base cannot hold path segments"))?
            .pop_if_empty().extend([sid.as_str(), "element", element_id, "ipu", "evidence"]);
        let response = self.http.get(url).query(&[("stability", if stability { "1" } else { "0" })])
            .send_signed(&self.auth).await.context("GET element evidence")?;
        let value = ensure_runner_success(response, "GET element evidence").await?;
        serde_json::from_value(value).context("parse element evidence")
    }

    /// Request one iOS system capture under a live screen/owner permit;
    /// an acknowledged request still says nothing about Photos persistence.
    pub async fn request_system_capture(&mut self, allowed: &(dyn Fn() -> bool + Sync)) -> Result<SystemCaptureOutcome> {
        if !allowed() { return Ok(SystemCaptureOutcome::ScopeChanged); }
        let sid = self.ensure_session().await?.to_string();
        if !self.system_capture_request {
            return Ok(SystemCaptureOutcome::Unsupported);
        }
        let (client, request) = self.post_req(format!("{}/session/{}/ipu/system-capture", self.base, sid))
            .json(&serde_json::json!({})).build_split();
        let mut request = request.context("build system capture")?;
        crate::runner_token::sign_request(&self.auth, &mut request);
        // Session creation and signing may outlive privacy/owner changes.
        // Refuse before transport admission, never re-send after admission.
        if !allowed() { return Ok(SystemCaptureOutcome::ScopeChanged); }
        let response = crate::timing::execute_timed(client, request).await
            .context("POST system capture")?;
        let value = ensure_runner_success(response, "POST system capture").await?;
        match (value.get("invoked").and_then(serde_json::Value::as_bool), value.get("acknowledged").and_then(serde_json::Value::as_bool)) {
            (Some(false), Some(false)) => Ok(SystemCaptureOutcome::Unsupported),
            (Some(true), Some(true)) => Ok(SystemCaptureOutcome::Requested(serde_json::json!({
                "requested": true, "destination": "iPhone Photos", "saved_verified": false,
                "verification_scope": "system_capture_request_acknowledged",
                "hint": "If a full-screen preview is open, inspect it and save that existing image with Done/Save to Photos. Check Photos or its picker; never take another screenshot to finish a pending save."
            }))),
            _ => anyhow::bail!("system capture dispatch was not acknowledged; outcome unknown; do not repeat"),
        }
    }

    /// Set a date/option PickerWheel to a target value (issue #23). A `scroll`
    /// gesture doesn't reach the wheel's recognizer; the reliable path is
    /// XCUITest's `adjustToPickerWheelValue:`, which runner triggers when you POST
    /// a value to the wheel element. `column` selects which wheel (0-based, the
    /// order they appear — e.g. month=0, day=1, year=2). On-device, so no
    /// cursor/frontmost requirement.
    pub async fn set_picker(&mut self, column: usize, value: &str) -> Result<()> {
        let wheels = self
            .find_elements("class chain", "**/XCUIElementTypePickerWheel")
            .await?;
        let id = wheels.get(column).ok_or_else(|| {
            anyhow!(
                "picker column {column} out of range ({} wheel(s) on screen)",
                wheels.len()
            )
        })?;
        // POST a BARE value array (not type_into's {value,text} — the extra
        // `text` makes runner keyboard-type instead of calling
        // adjustToPickerWheelValue, so the wheel reported ok but never moved).
        let sid = self.ensure_session().await?.to_string();
        let response = self
            .post_req(format!(
                "{}/session/{}/element/{}/value",
                self.base, sid, id
            ))
            .json(&serde_json::json!({ "value": [value] }))
            .send_signed(&self.auth)
            .await
            .context("POST pickerwheel value")?;
        ensure_runner_success(response, "POST pickerwheel value").await?;
        Ok(())
    }

    /// Tap an element by id (`POST .../element/:id/click`). Lands on the element
    /// regardless of where it is or what's frontmost — no host cursor involved.
    pub async fn click_element(&mut self, element_id: &str) -> Result<()> {
        let sid = self.ensure_session().await?.to_string();
        let response = self
            .post_req(format!(
                "{}/session/{}/element/{}/click",
                self.base, sid, element_id
            ))
            .json(&serde_json::json!({}))
            .send_signed(&self.auth)
            .await
            .context("POST element/click")?;
        ensure_runner_success(response, "POST element/click").await?;
        Ok(())
    }

    /// A new endpoint binds the final event to the caller's checked frame.
    /// Legacy route absence never permits an unguarded click fallback.
    pub async fn checked_element_tap(&mut self, element_id: &str, expected: [f64; 4], point: Option<(f64, f64)>, expected_target: &impl serde::Serialize) -> Result<CheckedTapOutcome> {
        if expected.iter().any(|value| !value.is_finite()) || expected[2] <= 0.0 || expected[3] <= 0.0
            || point.is_some_and(|(x,y)| !x.is_finite() || !y.is_finite()) {
            return Ok(CheckedTapOutcome::CheckFailed);
        }
        let sid = self.ensure_session().await?.to_string();
        let mut body = serde_json::json!({"expected_rect":expected,"expected_target":expected_target});
        if let Some((x,y)) = point { body["point"] = serde_json::json!([x,y]); }
        let response = self.post_req(format!("{}/session/{}/element/{}/ipu/tap",self.base,sid,element_id))
            .json(&body).send_signed(&self.auth).await.context("POST checked element tap")?;
        let no_event = response.headers().get("x-ipu-tap-phase").is_some_and(|value| value.as_bytes() == b"not_sent");
        match ensure_runner_success(response,"POST checked element tap").await {
            Ok(_) => Ok(CheckedTapOutcome::Applied),
            Err(error) => {
                if let Some(http) = error.downcast_ref::<RunnerHttpError>() {
                    if no_event && http.status == reqwest::StatusCode::BAD_REQUEST
                        && http.code.as_deref() == Some("invalid argument")
                        && http.message.as_deref() == Some("unknown checked tap field") {
                        return Ok(CheckedTapOutcome::Unsupported);
                    }
                    if http.status == reqwest::StatusCode::CONFLICT && http.code.as_deref() == Some("target changed") {
                        return Ok(CheckedTapOutcome::TargetChanged);
                    }
                    if http.status == reqwest::StatusCode::NOT_FOUND {
                        match http.code.as_deref() {
                            Some("unknown command") => return Ok(CheckedTapOutcome::Unsupported),
                            Some("stale element reference" | "no such element") => return Ok(CheckedTapOutcome::TargetChanged),
                            _ => {}
                        }
                    }
                }
                if no_event { return Ok(CheckedTapOutcome::CheckFailed); }
                Err(error)
            }
        }
    }

    /// Type a literal string into an element (`POST .../element/:id/value`).
    /// runner sends it through the on-device text input, so **CJK goes in directly**
    /// — no keycode mapping, no input-method interference.
    pub async fn type_into(&mut self, element_id: &str, text: &str) -> Result<()> {
        let sid = self.ensure_session().await?.to_string();
        let response = self
            .post_req(format!(
                "{}/session/{}/element/{}/value",
                self.base, sid, element_id
            ))
            // runner accepts both `value: [chars]` (W3C) and `text: "..."`; send text.
            .json(&serde_json::json!({ "value": [text], "text": text }))
            .send_signed(&self.auth)
            .await
            .context("POST element/value")?;
        ensure_runner_success(response, "POST element/value").await?;
        Ok(())
    }

    /// Clear a specific element's text (`POST .../element/:id/clear`). Unlike
    /// [`Self::clear_active`] this does not depend on keyboard focus, so a
    /// `set_value` action can replace a field's contents without tapping it
    /// first.
    pub async fn clear_element(&mut self, element_id: &str) -> Result<()> {
        let sid = self.ensure_session().await?.to_string();
        let response = self
            .post_req(format!(
                "{}/session/{}/element/{}/clear",
                self.base, sid, element_id
            ))
            // A bodyless POST is rejected with 400 by current runner builds
            // (hardware-hit on 9.15.3 during the set_value("") validation);
            // send the same empty JSON object every other element POST sends.
            .json(&serde_json::json!({}))
            .send_signed(&self.auth)
            .await
            .context("POST element/clear")?;
        ensure_runner_success(response, "POST element/clear").await?;
        Ok(())
    }

    /// Find ALL elements matching a locator UNDER an already-resolved element
    /// (`POST .../element/:id/elements`), in document order. Used to address a
    /// composite control's children (e.g. a Stepper's Increment/Decrement
    /// buttons) without widening the search to the whole tree.
    pub async fn find_elements_from(
        &mut self,
        element_id: &str,
        using: &str,
        value: &str,
    ) -> Result<Vec<String>> {
        let sid = self.ensure_session().await?.to_string();
        let response = self
            .post_req(format!(
                "{}/session/{}/element/{}/elements",
                self.base, sid, element_id
            ))
            .json(&serde_json::json!({ "using": using, "value": value }))
            .send_signed(&self.auth)
            .await
            .context("POST element/elements")?;
        let value = ensure_runner_success(response, "POST element/elements").await?;
        let elements = value
            .as_array()
            .ok_or_else(|| anyhow!("POST element/elements returned non-array value: {value}"))?;
        Ok(elements
            .iter()
            .filter_map(|e| {
                e.get("ELEMENT")
                    .or_else(|| e.get("element-6066-11e4-a52e-4f735466cecf"))
                    .and_then(|x| x.as_str())
                    .map(String::from)
            })
            .collect())
    }

    /// POST one element-scoped `/wda/element/:id/<command>` gesture. Every
    /// call sends a JSON body (at least `{}`) because a bodyless POST is
    /// rejected with 400 by current runner builds (see [`Self::clear_element`]).
    async fn post_element_gesture(
        &mut self,
        element_id: &str,
        command: &str,
        body: serde_json::Value,
    ) -> Result<()> {
        let sid = self.ensure_session().await?.to_string();
        let operation = format!("POST wda/element/{command}");
        let response = self
            .post_req(format!(
                "{}/session/{}/wda/element/{}/{}",
                self.base, sid, element_id, command
            ))
            .json(&body)
            .send_signed(&self.auth)
            .await
            .with_context(|| operation.clone())?;
        if response.status().is_client_error() {
            // Keep runner's own explanation: `error_for_status` drops the body,
            // and for a refused gesture the body is the only place that says
            // why (issue #90).
            let status = response.status();
            let text = response.text().await.unwrap_or_default();
            if command == "forceTouch" && force_press_refused(&text) {
                return Err(anyhow::Error::new(ForcePressUnsupported));
            }
            return Err(anyhow!("{operation} HTTP status: {status}: {text}"));
        }
        ensure_runner_success(response, &operation).await?;
        Ok(())
    }

    /// Long-press an element (`POST .../wda/element/:id/touchAndHold`) — the
    /// element-scoped context-menu ("secondary action") gesture. runner computes
    /// the geometry, so this is immune to stale source-tree rectangles.
    pub async fn touch_and_hold_element(
        &mut self,
        element_id: &str,
        duration_s: f64,
    ) -> Result<()> {
        self.post_element_gesture(
            element_id,
            "touchAndHold",
            serde_json::json!({ "duration": duration_s }),
        )
        .await
    }

    /// Double-tap an element (`POST .../wda/element/:id/doubleTap`).
    pub async fn double_tap_element(&mut self, element_id: &str) -> Result<()> {
        self.post_element_gesture(element_id, "doubleTap", serde_json::json!({}))
            .await
    }

    /// Two-finger tap an element (`POST .../wda/element/:id/twoFingerTap`).
    pub async fn two_finger_tap_element(&mut self, element_id: &str) -> Result<()> {
        self.post_element_gesture(element_id, "twoFingerTap", serde_json::json!({}))
            .await
    }

    /// Scroll an element into view (`POST .../wda/element/:id/scrollTo`).
    pub async fn scroll_element_to_visible(&mut self, element_id: &str) -> Result<()> {
        self.post_element_gesture(element_id, "scrollTo", serde_json::json!({}))
            .await
    }

    /// Pinch an element (`POST .../wda/element/:id/pinch`). `scale` above 1
    /// zooms in, below 1 zooms out; XCUITest wants `velocity`'s sign to match.
    pub async fn pinch_element(
        &mut self,
        element_id: &str,
        scale: f64,
        velocity: f64,
    ) -> Result<()> {
        self.post_element_gesture(
            element_id,
            "pinch",
            serde_json::json!({ "scale": scale, "velocity": velocity }),
        )
        .await
    }

    /// Rotate an element (`POST .../wda/element/:id/rotate`). `rotation` is in
    /// radians; XCUITest wants `velocity`'s sign to match the rotation's.
    pub async fn rotate_element(
        &mut self,
        element_id: &str,
        rotation: f64,
        velocity: f64,
    ) -> Result<()> {
        self.post_element_gesture(
            element_id,
            "rotate",
            serde_json::json!({ "rotation": rotation, "velocity": velocity }),
        )
        .await
    }

    /// Force-press an element (`POST .../wda/element/:id/forceTouch`). runner
    /// treats `pressure` and `duration` as a required pair: an empty body is
    /// answered with `400 Bad Request` on runner 9.15.3 (issue #57), so a caller
    /// that omits either — or both — still gets explicit defaults
    /// (pressure 1.0, duration 0.5 s) on the wire.
    pub async fn force_touch_element(
        &mut self,
        element_id: &str,
        pressure: Option<f64>,
        duration_s: Option<f64>,
    ) -> Result<()> {
        self.post_element_gesture(
            element_id,
            "forceTouch",
            force_touch_body(pressure, duration_s),
        )
        .await
    }

    /// Move a picker wheel one notch (`POST .../wda/pickerwheel/:id/select`).
    /// `order` is `"next"` (increment) or `"previous"` (decrement); `offset`
    /// is runner's tap offset from the wheel's center (0.2 is its documented
    /// sweet spot for one-notch moves).
    pub async fn pickerwheel_select(
        &mut self,
        element_id: &str,
        order: &str,
        offset: f64,
    ) -> Result<()> {
        let sid = self.ensure_session().await?.to_string();
        let response = self
            .post_req(format!(
                "{}/session/{}/wda/pickerwheel/{}/select",
                self.base, sid, element_id
            ))
            .json(&serde_json::json!({ "order": order, "offset": offset }))
            .send_signed(&self.auth)
            .await
            .context("POST wda/pickerwheel/select")?;
        ensure_runner_success(response, "POST wda/pickerwheel/select").await?;
        Ok(())
    }

    /// Adjust a wheel/slider by POSTing a BARE `{"value":[…]}` to
    /// `element/:id/value` — no `text` key, exactly like [`Self::set_picker`]:
    /// the extra `text` makes runner keyboard-type instead of calling
    /// `adjustToPickerWheelValue:` / `adjustToNormalizedSliderPosition:`.
    pub async fn adjust_element_value(&mut self, element_id: &str, value: &str) -> Result<()> {
        let sid = self.ensure_session().await?.to_string();
        let response = self
            .post_req(format!(
                "{}/session/{}/element/{}/value",
                self.base, sid, element_id
            ))
            .json(&serde_json::json!({ "value": [value] }))
            .send_signed(&self.auth)
            .await
            .context("POST element/value (adjust)")?;
        ensure_runner_success(response, "POST element/value (adjust)").await?;
        Ok(())
    }

    /// Coordinate tap via the W3C Actions API (`POST /session/<id>/actions`, a
    /// touch down-up at the point). Useful when there's no addressable element;
    /// still synthesized on the phone, so no host-cursor contention. Coords are
    /// runner points (top-left origin), NOT our normalized [0,1] — convert via
    /// window size first.
    ///
    /// The older `/wda/tap/0` helper 404s on current runner builds (verified on
    /// 14.1.1 / iOS 27): the route was element-scoped (`/wda/tap/<element>`) and
    /// element `0` no longer resolves. `/actions` is the W3C-standard path and is
    /// present across builds.
    pub async fn tap_point(&mut self, x: f64, y: f64) -> Result<()> {
        let sid = self.ensure_session().await?.to_string();
        let response = self
            .post_req(format!("{}/session/{}/actions", self.base, sid))
            .json(&serde_json::json!({
                "actions": [{
                    "type": "pointer",
                    "id": "finger1",
                    "parameters": { "pointerType": "touch" },
                    "actions": [
                        { "type": "pointerMove", "duration": 0, "x": x, "y": y },
                        { "type": "pointerDown", "button": 0 },
                        { "type": "pointerUp", "button": 0 }
                    ]
                }]
            }))
            .send_signed(&self.auth)
            .await
            .context("POST /actions")?;
        ensure_runner_success(response, "POST /actions").await?;
        Ok(())
    }

    /// Hold one touch at a coordinate for `duration_ms`, then release it.
    ///
    /// This is a real on-device long press.  The old browser dispatcher mapped
    /// `longpress` to [`Self::tap_point`], so context menus and edit affordances
    /// never appeared even though the UI claimed success.
    pub async fn longpress_point(&mut self, x: f64, y: f64, duration_ms: u64) -> Result<()> {
        self.hold_points(&[(x, y)], duration_ms.clamp(300, 2_000))
            .await
    }

    /// Simultaneous touches, dispatched once; never fall back to a single touch.
    pub async fn hold_points(&mut self, points: &[(f64, f64)], duration_ms: u64) -> Result<()> {
        anyhow::ensure!(
            (1..=5).contains(&points.len()) && (1..=10_000).contains(&duration_ms),
            "hold needs 1–5 points and duration_ms from 1 to 10000"
        );
        let actions: Vec<_> = points
            .iter()
            .enumerate()
            .map(|(i, &(x, y))| {
                serde_json::json!({
                    "type":"pointer", "id":format!("finger{}", i + 1),
                    "parameters":{"pointerType":"touch"},
                    "actions":[
                        {"type":"pointerMove", "duration":0, "x":x, "y":y},
                        {"type":"pointerDown", "button":0},
                        {"type":"pause", "duration":duration_ms},
                        {"type":"pointerUp", "button":0}
                    ]
                })
            })
            .collect();
        let sid = self.ensure_session().await?.to_string();
        let response = self
            .post_req(format!("{}/session/{}/actions", self.base, sid))
            .json(&serde_json::json!({"actions":actions}))
            .send_signed(&self.auth)
            .await
            .context("POST /actions (hold)")?;
        ensure_runner_success(response, "POST /actions (hold)").await?;
        Ok(())
    }

    /// Several fingers that go down together, each travel a straight line over
    /// the same `duration_ms`, rest, and lift together: one synthesized
    /// gesture (a pinch is two strokes). Coordinates are runner points. The
    /// short rest before lifting keeps a scroll view from carrying zoom or pan
    /// momentum past the end of the gesture.
    pub async fn move_fingers(
        &mut self,
        strokes: &[FingerStroke],
        duration_ms: u64,
    ) -> Result<()> {
        anyhow::ensure!(
            (2..=5).contains(&strokes.len()),
            "a multi-finger move needs 2–5 strokes"
        );
        let actions: Vec<_> = strokes
            .iter()
            .enumerate()
            .map(|(i, &((x1, y1), (x2, y2)))| {
                serde_json::json!({
                    "type":"pointer", "id":format!("finger{}", i + 1),
                    "parameters":{"pointerType":"touch"},
                    "actions":[
                        {"type":"pointerMove", "duration":0, "x":x1, "y":y1},
                        {"type":"pointerDown", "button":0},
                        {"type":"pause", "duration":50},
                        {"type":"pointerMove", "duration":bounded_move_duration_ms(duration_ms), "x":x2, "y":y2},
                        {"type":"pause", "duration":120},
                        {"type":"pointerUp", "button":0}
                    ]
                })
            })
            .collect();
        let sid = self.ensure_session().await?.to_string();
        let response = self
            .post_req(format!("{}/session/{}/actions", self.base, sid))
            .json(&serde_json::json!({"actions":actions}))
            .send_signed(&self.auth)
            .await
            .context("POST /actions (multi-finger move)")?;
        ensure_runner_success(response, "POST /actions (multi-finger move)").await?;
        Ok(())
    }

    /// Read the current runner, without caching across a runner replacement.
    /// Old runners accept W3C pauses but interpolate through them.
    pub async fn supports_timed_drag_path(&mut self) -> Result<bool> {
        let sid = self.ensure_session().await?.to_string();
        let value: serde_json::Value = self
            .http
            .get(format!("{}/session/{}", self.base, sid))
            .timeout(Duration::from_secs(3))
            .send_signed(&self.auth)
            .await?
            .error_for_status()?
            .json()
            .await?;
        Ok(value
            .pointer("/value/capabilities/ipu:timedDragPath")
            .and_then(serde_json::Value::as_bool)
            == Some(true))
    }

    /// A continuous drag, including pauses at intermediate points. All timing
    /// is explicit and validated before any mutation; this sends exactly once.
    pub async fn drag_path(&mut self, path: &core::drag::Path) -> Result<()> {
        path.validate().map_err(|error| anyhow!(error))?;
        let (width, height) = self.window_size().await?;
        let actions = path
            .actions(width, height)
            .map_err(|error| anyhow!(error))?;
        let sid = self.ensure_session().await?.to_string();
        let response = self.post_req(format!("{}/session/{}/actions", self.base, sid))
            .json(&serde_json::json!({"actions":[{
                "type":"pointer", "id":"finger1", "parameters":{"pointerType":"touch"}, "actions":actions
            }]}))
            .send_signed(&self.auth).await.context("POST /actions (drag path)")?;
        ensure_runner_success(response, "POST /actions (drag path)").await?;
        Ok(())
    }

    /// Press, hold, drag, and release one on-device touch.
    pub async fn drag(
        &mut self,
        x1: f64,
        y1: f64,
        x2: f64,
        y2: f64,
        hold_ms: u64,
        duration_ms: u64,
    ) -> Result<()> {
        let sid = self.ensure_session().await?.to_string();
        let response = self
            .post_req(format!("{}/session/{}/actions", self.base, sid))
            .json(&serde_json::json!({
                "actions": [{
                    "type": "pointer",
                    "id": "finger1",
                    "parameters": { "pointerType": "touch" },
                    "actions": [
                        { "type": "pointerMove", "duration": 0, "x": x1, "y": y1 },
                        { "type": "pointerDown", "button": 0 },
                        { "type": "pause", "duration": hold_ms.clamp(0, 2_000) },
                        {
                            "type": "pointerMove",
                            "duration": bounded_move_duration_ms(duration_ms),
                            "x": x2,
                            "y": y2
                        },
                        { "type": "pointerUp", "button": 0 }
                    ]
                }]
            }))
            .send_signed(&self.auth)
            .await
            .context("POST /actions (drag)")?;
        ensure_runner_success(response, "POST /actions (drag)").await?;
        Ok(())
    }

    /// Swipe/scroll gesture via the W3C Actions API — a single touch that
    /// presses at `(x1,y1)`, drags to `(x2,y2)` over `duration_ms`, and lifts.
    /// Synthesized on the phone like [`Self::tap_point`]. Coords are runner points
    /// (top-left origin), NOT normalized — convert via [`Self::window_size`].
    ///
    /// A short press-pause before the move makes XCUITest register a drag
    /// rather than a flick, so the content tracks the finger predictably.
    pub async fn swipe(
        &mut self,
        x1: f64,
        y1: f64,
        x2: f64,
        y2: f64,
        duration_ms: u64,
    ) -> Result<()> {
        let sid = self.ensure_session().await?.to_string();
        let response = self
            .post_req(format!("{}/session/{}/actions", self.base, sid))
            .json(&serde_json::json!({
                "actions": [{
                    "type": "pointer",
                    "id": "finger1",
                    "parameters": { "pointerType": "touch" },
                    "actions": [
                        { "type": "pointerMove", "duration": 0, "x": x1, "y": y1 },
                        { "type": "pointerDown", "button": 0 },
                        { "type": "pause", "duration": 80 },
                        {
                            "type": "pointerMove",
                            "duration": bounded_move_duration_ms(duration_ms),
                            "x": x2,
                            "y": y2
                        },
                        { "type": "pointerUp", "button": 0 }
                    ]
                }]
            }))
            .send_signed(&self.auth)
            .await
            .context("POST /actions (swipe)")?;
        ensure_runner_success(response, "POST /actions (swipe)").await?;
        Ok(())
    }

    /// Scroll without a fling: the last <=30 points travel at <=120 pt/s.
    /// A constant-speed swipe keeps decelerating after lift; the next tap can
    /// then only stop the list instead of selecting its target. Keep the finger
    /// moving slowly at the end rather than pausing (UIKit retains velocity
    /// across a stationary hold). Explicit swipes retain their flick semantics.
    pub async fn scroll(
        &mut self,
        x1: f64,
        y1: f64,
        x2: f64,
        y2: f64,
        duration_ms: u64,
    ) -> Result<()> {
        let distance = (x2 - x1).hypot(y2 - y1);
        let tail = if distance > 0.0 {
            0.15_f64.min(30.0 / distance)
        } else {
            0.0
        };
        let fast_ms = bounded_move_duration_ms(duration_ms)
            .saturating_sub(250)
            .max(80);
        let sid = self.ensure_session().await?.to_string();
        let response = self
            .post_req(format!("{}/session/{}/actions", self.base, sid))
            .json(&serde_json::json!({"actions": [{
                "type": "pointer", "id": "finger1", "parameters": {"pointerType": "touch"},
                "actions": [
                    {"type": "pointerMove", "duration": 0, "x": x1, "y": y1},
                    {"type": "pointerDown", "button": 0},
                    {"type": "pause", "duration": 80},
                    {"type": "pointerMove", "duration": fast_ms,
                     "x": x2 - (x2 - x1) * tail, "y": y2 - (y2 - y1) * tail},
                    {"type": "pointerMove", "duration": 250, "x": x2, "y": y2},
                    {"type": "pointerUp", "button": 0}
                ]
            }]}))
            .send_signed(&self.auth)
            .await
            .context("POST /actions (scroll)")?;
        ensure_runner_success(response, "POST /actions (scroll)").await?;
        Ok(())
    }

    /// Confirms only the button request, never the audible volume level.
    /// Scope is checked again after session setup and signing, before admission.
    pub async fn request_volume_button(
        &mut self,
        button: VolumeButton,
        allowed: &(dyn Fn() -> bool + Sync),
    ) -> Result<VolumeButtonOutcome> {
        if !allowed() { return Ok(VolumeButtonOutcome::ScopeChanged); }
        let sid = self.ensure_session().await?.to_string();
        if !self.volume_buttons { return Ok(VolumeButtonOutcome::Unsupported); }
        let name = match button {
            VolumeButton::Up => "volumeUp",
            VolumeButton::Down => "volumeDown",
        };
        let (client, request) = self
            .post_req(format!("{}/session/{}/wda/pressButton", self.base, sid))
            .json(&serde_json::json!({"name": name})).build_split();
        let mut request = request.context("build volume button request")?;
        crate::runner_token::sign_request(&self.auth, &mut request);
        if !allowed() { return Ok(VolumeButtonOutcome::ScopeChanged); }
        let response = crate::timing::execute_timed(client, request).await
            .context("POST /wda/pressButton volume")?;
        ensure_runner_success(response, "POST /wda/pressButton volume").await?;
        Ok(VolumeButtonOutcome::Requested)
    }

    /// Press the Home button on-device (`POST /wda/pressButton` `{name:home}`).
    /// The reliable "go home".
    pub async fn press_home(&mut self) -> Result<()> {
        let sid = self.ensure_session().await?.to_string();
        let response = self
            .post_req(format!("{}/session/{}/wda/pressButton", self.base, sid))
            .json(&serde_json::json!({ "name": "home" }))
            .send_signed(&self.auth)
            .await
            .context("POST /wda/pressButton home")?;
        ensure_runner_success(response, "POST /wda/pressButton home").await?;
        Ok(())
    }

    /// Spotlight's search field is on screen (one lookup, at most 2 s).
    async fn spotlight_field_shown(&mut self) -> bool {
        matches!(
            tokio::time::timeout(
                Duration::from_secs(2),
                self.find_elements("predicate string", SPOTLIGHT_FIELD),
            )
            .await,
            Ok(Ok(found)) if !found.is_empty()
        )
    }

    /// Open Spotlight from SpringBoard through its accessibility element.
    ///
    /// A coordinate tap on the Search pill can be acknowledged by runner without
    /// changing the screen. Resolve the localized accessibility element and
    /// click it instead, then verify that Spotlight's text field appeared
    /// before reporting success.
    pub async fn open_spotlight(&mut self) -> Result<()> {
        self.press_home().await?;

        // Poll rather than sleep a fixed 450 ms, but only once SpringBoard is
        // the ONLY active app: until then the app being left may still answer
        // for a "搜索" button of its own, and while a notification banner is up
        // SpringBoard is listed next to that app in no fixed order. A runner
        // without `apps/list` gets the old fixed wait; one that answers but
        // never shows SpringBoard alone is an error, not a search in the app.
        // Every query is bounded by what is left of its phase's deadline.
        let left = |deadline: std::time::Instant| {
            deadline.saturating_duration_since(std::time::Instant::now())
        };
        let mut deadline = std::time::Instant::now() + Duration::from_secs(3);
        let mut list_answered = false;
        // Spotlight runs as its own process on iOS 26 and can stay listed
        // after Home (alone, for over 3 s, through a whole call on hardware):
        // it is no app that could answer for a "搜索" button, so give it
        // longer, and if it never leaves, it may simply still be open.
        let mut only_system = false;
        let mut extended = false;
        loop {
            match tokio::time::timeout(left(deadline), self.active_bundles()).await {
                Ok(Ok(bundles)) if bundles == ["com.apple.springboard"] => break,
                Ok(Ok(bundles)) => {
                    list_answered = true;
                    only_system = only_springboard_or_spotlight(&bundles);
                }
                Ok(Err(_)) if !list_answered => {
                    tokio::time::sleep(Duration::from_millis(450)).await;
                    break;
                }
                Ok(Err(_)) | Err(_) => {}
            }
            if std::time::Instant::now() >= deadline {
                if only_system && !extended {
                    extended = true;
                    deadline = std::time::Instant::now() + Duration::from_secs(3);
                    continue;
                }
                if only_system {
                    if self.spotlight_field_shown().await {
                        return Ok(());
                    }
                    break;
                }
                if list_answered {
                    return Err(anyhow!(
                        "the Home Screen did not come to the front, so Spotlight was not opened"
                    ));
                }
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        let element = 'found: loop {
            // The pill's identifier first: it names one element on every
            // runner, while the localized label also names the pill's own
            // image and text where a lookup matches labels as well.
            for label in ["spotlight-pill", "搜索", "Search", "検索"] {
                let Ok(elements) = tokio::time::timeout(
                    left(deadline),
                    self.find_elements("accessibility id", label),
                )
                .await
                else {
                    break;
                };
                let elements = elements?;
                match elements.as_slice() {
                    [element] => break 'found element.clone(),
                    [] => {}
                    // iOS 26 nests the pill in a wrapper with the same
                    // identifier and frame (hardware, iPhone 13): several
                    // elements on one frame are one control.
                    [first, rest @ ..] => {
                        let frame = self.element_rect(first).await?;
                        let mut same = true;
                        for other in rest {
                            if self.element_rect(other).await? != frame {
                                same = false;
                                break;
                            }
                        }
                        if same {
                            break 'found first.clone();
                        }
                        return Err(anyhow!("Spotlight Search element is ambiguous for {label}"));
                    }
                }
            }
            if std::time::Instant::now() >= deadline {
                return Err(anyhow!("Spotlight Search element not found"));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        self.click_element(&element).await?;

        // Same for the search field: ask for it alone until it shows, then
        // confirm on the full tree only if it never did.
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            let found = tokio::time::timeout(
                left(deadline),
                self.find_elements("predicate string", SPOTLIGHT_FIELD),
            )
            .await;
            if matches!(found, Ok(Ok(found)) if !found.is_empty()) {
                return Ok(());
            }
            if std::time::Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let rows = self.elements().await?;
        let opened = rows.iter().any(|row| {
            row.kind == "TextField"
                && (row.label == "SpotlightSearchField"
                    || row
                        .placeholder
                        .as_deref()
                        .is_some_and(|value| matches!(value, "搜索" | "Search" | "検索")))
        });
        if !opened {
            return Err(anyhow!(
                "Spotlight Search click was acknowledged but no search field appeared"
            ));
        }
        Ok(())
    }

    /// Navigate back via the universal iOS edge-swipe-from-left gesture (works
    /// in almost every app, unlike a nav-bar back button whose label/position
    /// varies). A short swipe from the very left edge to ~55% width at mid
    /// height.
    pub async fn back(&mut self) -> Result<()> {
        let (sw, sh) = self.window_size().await?;
        let y = sh * 0.5;
        self.swipe(1.0, y, sw * 0.55, y, 250).await
    }

    /// Clear the currently-focused text field (`GET /element/active` →
    /// `POST /element/:id/clear`). Lets `text` REPLACE a field's contents
    /// instead of appending to stale text (the "ClaudeClaude" search-box bug).
    pub async fn clear_active(&mut self) -> Result<()> {
        let sid = self.ensure_session().await?.to_string();
        let body = self
            .http
            .get(format!("{}/session/{}/element/active", self.base, sid))
            .send_signed(&self.auth)
            .await
            .context("GET /element/active")?
            .error_for_status()
            .context("/element/active status")?
            .text()
            .await
            .context("/element/active body")?;
        let id = parse_element_id(&body)?;
        let response = self
            .post_req(format!(
                "{}/session/{}/element/{}/clear",
                self.base, sid, id
            ))
            // Same bodyless-POST 400 as clear_element on current runner builds.
            .json(&serde_json::json!({}))
            .send_signed(&self.auth)
            .await
            .context("POST /element/clear")?;
        ensure_runner_success(response, "POST /element/clear").await?;
        Ok(())
    }

    /// Tune runner's built-in MJPEG screen stream (`POST /appium/settings`). The
    /// defaults cap at ~9 fps; bumping `mjpegServerFramerate` and shrinking the
    /// frame (`mjpegScalingFactor` %, `mjpegServerScreenshotQuality` %) lifts it
    /// to ~28 fps with a still-legible image. The stream itself is served on the
    /// device's MJPEG port (9100) — see `/agent/mjpeg`.
    pub async fn set_mjpeg_settings(
        &mut self,
        framerate: u32,
        scaling: u32,
        quality: u32,
    ) -> Result<()> {
        let sid = self.ensure_session().await?.to_string();
        let response = self
            .post_req(format!("{}/session/{}/appium/settings", self.base, sid))
            .json(&serde_json::json!({ "settings": {
                "mjpegServerFramerate": framerate,
                "mjpegScalingFactor": scaling,
                "mjpegServerScreenshotQuality": quality,
            }}))
            .send_signed(&self.auth)
            .await
            .context("POST /appium/settings (mjpeg)")?;
        ensure_runner_success(response, "POST /appium/settings (mjpeg)").await?;
        Ok(())
    }

    /// Authoritative cached runner dimensions, without a network request.
    /// The best screen size known without a round trip, for reads and
    /// records that describe a tree: the confirmed cache, else a fresh runner
    /// answer, else the last tree's Application frame. Never used to map a
    /// gesture ([`Self::window_size`] does that).
    pub fn cached_window_size(&self) -> Option<(f64, f64)> {
        let fresh = |read: &((f64, f64), std::time::Instant)| read.1.elapsed() < WINDOW_SIZE_TTL;
        self.window
            .filter(fresh)
            .or(self.window_read.filter(fresh))
            .map(|(size, _)| size)
            .or(self.tree_frame)
    }

    /// Window size in runner points for mapping normalized coordinates.
    pub async fn window_size(&mut self) -> Result<(f64, f64)> {
        // A tree read keeps this only when its Application frame matches the
        // runner's own answer (see `rows_from_tree`); a rotation or a frame
        // that disagrees (#520) clears it, so the next gesture asks again. Measured on real sessions: the 3 s TTL re-read
        // the size on almost every request (~0.24 s each, 6.8 % of runner time).
        if let Some((size, at)) = self.window {
            if at.elapsed() < WINDOW_SIZE_TTL {
                return Ok(size);
            }
        }
        let size = self.read_window_size().await?;
        let read = (size, std::time::Instant::now());
        self.window = Some(read);
        self.window_read = Some(read);
        Ok(size)
    }

    /// The screen size to report next to a tree just read, without a
    /// network round trip when one is known: the runner's oriented size
    /// (cached or recently read), else the tree's own Application frame, and
    /// only when neither exists a `GET /window/size`. Reads keep working
    /// without opening a session; gestures use [`Self::window_size`].
    pub async fn screen_size_for_read(&mut self) -> Result<(f64, f64)> {
        match self.cached_window_size() {
            Some(size) => Ok(size),
            None => self.window_size().await,
        }
    }

    async fn read_window_size(&mut self) -> Result<(f64, f64)> {
        let sid = self.ensure_session().await?.to_string();
        let response = self
            .http
            .get(format!("{}/session/{}/window/size", self.base, sid))
            .send_signed(&self.auth)
            .await
            .context("GET /window/size")?;
        let value = ensure_runner_success(response, "GET /window/size").await?;
        let w = value.get("width").and_then(|x| x.as_f64());
        let h = value.get("height").and_then(|x| x.as_f64());
        match (w, h) {
            (Some(w), Some(h)) if w > 0.0 && h > 0.0 => Ok((w, h)),
            _ => Err(anyhow!("bad window size: {value}")),
        }
    }

    /// Launch (or foreground) an app by bundle id (`POST /wda/apps/launch`).
    /// This bypasses the Home-Screen icon grid entirely — those icons report
    /// `rect [0,0,0,0]` and don't navigate on a label/coordinate tap (issue
    /// #18-A), so launching by bundle id is the only reliable way to open a
    /// system app. Examples: Settings = `com.apple.Preferences`, Photos =
    /// `com.apple.mobileslideshow`.
    pub async fn launch_app(&mut self, bundle_id: &str) -> Result<()> {
        self.app_lifecycle_scoped("launch", bundle_id, &|| true).await?;
        Ok(())
    }

    /// Quit an app, returning whether it was running.
    pub async fn terminate_app(&mut self, bundle_id: &str) -> Result<bool> {
        Ok(self.app_lifecycle_scoped("terminate", bundle_id, &|| true).await?
            .and_then(|value| value.get("value").and_then(serde_json::Value::as_bool))
            .unwrap_or(true))
    }

    /// None means authorization expired before admission. Recheck after async
    /// session setup and signing; never mark a mutation before that final check.
    pub(crate) async fn app_lifecycle_scoped(
        &mut self,
        action: &str,
        bundle_id: &str,
        allowed: &(dyn Fn() -> bool + Sync),
    ) -> Result<Option<serde_json::Value>> {
        if !allowed() { return Ok(None); }
        let sid = self.ensure_session().await?.to_string();
        let url = format!("{}/session/{}/wda/apps/{action}", self.base, sid);
        let (client, request) = self.http.post(&url)
            .json(&serde_json::json!({"bundleId": bundle_id})).build_split();
        let mut request = request.context("build app lifecycle request")?;
        crate::runner_token::sign_request(&self.auth, &mut request);
        if !allowed() { return Ok(None); }
        // Track admission using the same cache invalidation as other mutations.
        self.mark_post(&url);
        let response = crate::timing::execute_timed(client, request).await
            .with_context(|| format!("POST /wda/apps/{action}"))?;
        ensure_runner_success(response, &format!("POST /wda/apps/{action}")).await.map(Some)
    }

    /// Bundle id of the foreground app (`GET /session/:sid/wda/apps/list`,
    /// which lists only the active app and never walks its element tree —
    /// unlike `wda/activeAppInfo`, see `probe_health`).
    pub async fn active_bundle(&mut self) -> Result<Option<String>> {
        Ok(self.active_bundles().await?.into_iter().next())
    }

    /// Every app iOS reports as active. More than one while SpringBoard shows
    /// a notification banner over the foreground app.
    pub async fn active_bundles(&mut self) -> Result<Vec<String>> {
        let sid = self.ensure_session().await?.to_string();
        let response = self
            .http
            .get(format!("{}/session/{}/wda/apps/list", self.base, sid))
            .send_signed(&self.auth)
            .await
            .context("GET /wda/apps/list")?;
        // ensure_runner_success already unwraps the W3C `value`.
        let apps = ensure_runner_success(response, "GET /wda/apps/list").await?;
        Ok(apps
            .as_array()
            .map(|apps| {
                apps.iter()
                    .filter_map(|app| app.get("bundleId").and_then(serde_json::Value::as_str))
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default())
    }

    /// Open a URL on the device via runner's **session-scoped** `POST /session/:sid/url`.
    ///
    /// appium-webdriveragent registers this route both with and without a
    /// session (`FBSessionCommands.m`), and the handler uses the modern
    /// system `open` path — no Safari detour. The sessionless form is the one
    /// the design originally reached for (a deep link such as
    /// `shortcuts://run-shortcut?...` for the semantic intents channel would
    /// then fire without establishing a session), but it 404s on runner 9.15.3
    /// — hardware-verified — so this takes the session out first. The JSON
    /// body is required: current runner rejects bodyless POSTs with a 400, so
    /// the URL always rides in `{"url": ...}`.
    pub async fn open_url(&mut self, url: &str) -> Result<()> {
        // Session-scoped route: the sessionless `POST /url` the design
        // expected 404s on runner 9.15.3 (hardware-verified); the W3C
        // `POST /session/:sid/url` opens the deep link fine.
        let sid = self.ensure_session().await?.to_string();
        let response = self
            .post_req(format!("{}/session/{}/url", self.base, sid))
            .json(&serde_json::json!({ "url": url }))
            .send_signed(&self.auth)
            .await
            .context("POST /session/:sid/url")?;
        ensure_runner_success(response, "POST /session/:sid/url").await?;
        Ok(())
    }

    /// Type a string into whatever currently has keyboard focus
    /// (`POST /wda/keys`). The string goes in as Unicode — CJK lands cleanly
    /// even with a Pinyin keyboard active (hardware-validated).
    pub async fn keys(&mut self, text: &str) -> Result<()> {
        let sid = self.ensure_session().await?.to_string();
        let response = self
            .post_req(format!("{}/session/{}/wda/keys", self.base, sid))
            .json(&serde_json::json!({ "value": [text] }))
            .send_signed(&self.auth)
            .await
            .context("POST /wda/keys")?;
        ensure_runner_success(response, "POST /wda/keys").await?;
        Ok(())
    }

    pub(crate) fn supports_input_continuation(&self) -> bool {
        self.guarded_input && self.input_continuation
    }

    pub(crate) fn discard_input_continuation(&mut self) {
        self.pending_input.clear();
    }

    pub(crate) fn save_input_continuation(
        &mut self,
        scope: crate::input_continuation::Scope,
        target: String,
        remaining: String,
        budget_ms: u64,
    ) -> Option<String> {
        if !self.supports_input_continuation() {
            return None;
        }
        let session = self.session.clone()?;
        self.pending_input.issue(
            scope,
            session,
            target,
            remaining,
            budget_ms,
            std::time::Instant::now(),
        )
    }

    pub(crate) fn take_input_continuation(
        &mut self,
        token: &str,
        scope: &crate::input_continuation::Scope,
    ) -> Option<crate::input_continuation::Pending> {
        let session = self.session.clone()?;
        self.pending_input
            .take(token, scope, &session, std::time::Instant::now())
    }

    /// Bind text to the live focused field on a supporting runner. Once advertised,
    /// failure to bind is an error, never permission to fall back to unguarded typing.
    pub async fn input_target(&mut self) -> Result<Option<String>> {
        self.input_target_for_text("").await
    }

    /// Bind the explicitly selected original, with at most one guarded initial
    /// focus tap. Once advertised, failure never permits a legacy replacement.
    pub async fn input_target_for_element(&mut self, id: &str, text: &str) -> Result<Option<String>> {
        let sid = self.ensure_session().await?.to_string();
        if !self.selected_input_target { return Ok(None); }
        let response = self.post_req(format!("{}/session/{}/ipu/element/{}/input-target", self.base, sid, id))
            .json(&serde_json::json!({"multiline":text.contains(['\n','\r'])}))
            .send_signed(&self.auth).await.context("POST selected input target")?;
        let value = ensure_runner_success(response, "POST selected input target").await?;
        let token = value.get("token").and_then(serde_json::Value::as_str)
            .filter(|token| !token.is_empty() && token.len() <= 128
                && token.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))
            .context("selected input target response missing or invalid token")?;
        Ok(Some(token.to_string()))
    }

    pub(crate) async fn input_target_for_text(&mut self, text: &str) -> Result<Option<String>> {
        let sid = self.ensure_session().await?.to_string();
        if !self.guarded_input {
            return Ok(None);
        }
        let response = self
            .http
            .get(format!(
                "{}/session/{}/wda/input-target{}",
                self.base,
                sid,
                if text.contains('\n') || text.contains('\r') {
                    "?multiline=1"
                } else {
                    ""
                }
            ))
            .send_signed(&self.auth)
            .await
            .context("GET /wda/input-target")?;
        let value = ensure_runner_success(response, "GET /wda/input-target").await?;
        let token = value
            .get("token")
            .and_then(serde_json::Value::as_str)
            .filter(|token| {
                !token.is_empty()
                    && token.len() <= 128
                    && token
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            })
            .context("input target response missing or invalid token")?;
        Ok(Some(token.to_string()))
    }

    /// Clear only the bound field; the runner checks focus without tapping to regain it.
    pub async fn clear_input_target(&mut self, token: &str) -> Result<()> {
        let sid = self.ensure_session().await?.to_string();
        let response = self
            .post_req(format!(
                "{}/session/{}/element/{}/clear",
                self.base, sid, token
            ))
            .json(&serde_json::json!({"inputTarget":token}))
            .send_signed(&self.auth)
            .await
            .context("POST guarded element/clear")?;
        ensure_runner_success(response, "POST guarded element/clear").await?;
        Ok(())
    }

    // A dedicated route prevents older Runners silently typing one character at a time.
    pub(crate) async fn paste_to_target(&mut self, text: &str, token: &str) -> Result<bool> {
        let sid = self.ensure_session().await?.to_string();
        let response = self
            .post_req(format!("{}/session/{}/wda/paste", self.base, sid))
            .json(&serde_json::json!({"text":text,"inputTarget":token}))
            .send_signed(&self.auth)
            .await
            .context("POST guarded /wda/paste")?;
        let body = ensure_runner_success(response, "POST guarded /wda/paste").await?;
        if body.get("verified").and_then(serde_json::Value::as_bool) != Some(true) {
            anyhow::bail!("paste outcome unknown: missing field verification");
        }
        Ok(body["redrawn"] == true)
    }

    /// Each chunk is checked on the phone immediately before dispatch. A rejection must not
    /// trigger target reselection, refocusing or fallback to ordinary keys.
    pub async fn keys_to_target(
        &mut self,
        text: &str,
        token: &str,
        timeout: Duration,
    ) -> Result<Option<bool>> {
        let sid = self.ensure_session().await?.to_string();
        let response = self
            .post_req(format!("{}/session/{}/wda/keys", self.base, sid))
            .timeout(timeout)
            .json(&serde_json::json!({"value":[text],"inputTarget":token}))
            .send_signed(&self.auth)
            .await
            .context("POST guarded /wda/keys")?;
        let body = ensure_runner_success(response, "POST guarded /wda/keys").await?;
        // A legacy null ACK carries no readback proof. Never synthesize true.
        Ok(body.get("verified").and_then(serde_json::Value::as_bool))
    }

    /// [`Self::keys`] with its own request timeout, for one chunk of a long
    /// text: the client's 20 s default is too short for a big chunk and too
    /// long when the action's deadline is nearly spent.
    pub async fn keys_with_timeout(&mut self, text: &str, timeout: Duration) -> Result<()> {
        let sid = self.ensure_session().await?.to_string();
        let response = self
            .post_req(format!("{}/session/{}/wda/keys", self.base, sid))
            .timeout(timeout)
            .json(&serde_json::json!({ "value": [text] }))
            .send_signed(&self.auth)
            .await
            .context("POST /wda/keys")?;
        ensure_runner_success(response, "POST /wda/keys").await?;
        Ok(())
    }

    /// Send one named WebDriver key through runner.
    ///
    /// WebDriver represents non-text keys with Unicode code points in the
    /// private-use range.  Keeping the mapping here gives HTTP, MCP, and the web
    /// client one device-native implementation instead of falling back to Mac
    /// keyboard events.
    ///
    /// Dispatched through the W3C Actions API (`POST /session/<id>/actions`)
    /// with a **key input source**, NOT through [`Self::keys`]. `/wda/keys`
    /// bottoms out in `FBKeyboard typeText:`, which is literal text entry: it
    /// never interprets the private-use code points, so it *typed* them into the
    /// focused field while runner still answered `{"ok":true}` (issue #42 —
    /// `return` left the search unsubmitted, `delete` made the text longer).
    /// Only the Actions key source translates `\u{E007}` &co. into real key
    /// events. Plain text keeps using [`Self::keys`], which is correct for it.
    pub async fn named_key(&mut self, name: &str) -> Result<()> {
        let value = match name {
            // `send`/`go`/`search` are the same physical Return key an agent
            // reaches for to submit a chat message ("发送"), a URL bar ("前往"),
            // or a search field — coordinate-tapping a third-party keyboard's
            // 发送 glyph ACKs but does not fire, so route them to the real key
            // event instead (issue #63).
            "return" | "enter" | "send" | "go" | "search" => "\u{E007}",
            "escape" => "\u{E00C}",
            "space" => "\u{E00D}",
            "tab" => "\u{E004}",
            "delete" | "backspace" => "\u{E003}",
            "left" => "\u{E012}",
            "up" => "\u{E013}",
            "right" => "\u{E014}",
            "down" => "\u{E015}",
            _ => anyhow::bail!("unsupported named key: {name}"),
        };
        let sid = self.ensure_session().await?.to_string();
        let response = self
            .post_req(format!("{}/session/{}/actions", self.base, sid))
            .json(&serde_json::json!({
                "actions": [{
                    "type": "key",
                    "id": "keyboard",
                    "actions": [
                        { "type": "keyDown", "value": value },
                        { "type": "keyUp",   "value": value }
                    ]
                }]
            }))
            .send_signed(&self.auth)
            .await
            .context("POST /actions (key)")?;
        ensure_runner_success(response, "POST /actions").await?;
        Ok(())
    }

    /// Dismiss the on-screen keyboard so it stops covering a web page's own
    /// submit/next buttons.
    ///
    /// For a web keyboard the dismiss affordance is the **form-assistant-bar
    /// button** ("Hide keyboard" / CN "隐藏键盘"), which lives *outside* the
    /// `XCUIElementTypeKeyboard` subtree — so runner's own `POST
    /// /wda/keyboard/dismiss` (it only taps keyboard *keys*) is a no-op here.
    /// Hardware-verified: tapping that accessory button is what actually works.
    /// So we find a Button whose name/label is one of the locale-specific
    /// dismiss labels and tap it; if none is present we fall back to the native
    /// `/wda/keyboard/dismiss` (covers system keyboards that do have a Done key).
    /// If no keyboard is present, runner treats the native dismiss request as a
    /// successful no-op (the desired postcondition already holds). Transport
    /// failures and W3C error envelopes are returned to the caller, so an HTTP
    /// ACK never claims that an unconfirmed click landed.
    pub async fn dismiss_keyboard(&mut self) -> Result<()> {
        self.dismiss_keyboard_mode(false).await
    }

    /// Only explicit hide-keyboard affordances; never Done, Return or Search.
    pub async fn dismiss_keyboard_only(&mut self) -> Result<()> {
        self.dismiss_keyboard_mode(true).await
    }

    async fn dismiss_keyboard_mode(&mut self, dismiss_only: bool) -> Result<()> {
        let sid = self.ensure_session().await?.to_string();
        const LABELS: &[&str] = &[
            "Hide keyboard",
            "隐藏键盘",
            "キーボードを閉じる",
            "閉じる",
            "完了",
            "Done",
            "收起键盘",
            "關閉鍵盤",
        ];
        const HIDE_LABELS: &[&str] = &[
            "Hide keyboard",
            "隐藏键盘",
            "キーボードを閉じる",
            "收起键盘",
            "關閉鍵盤",
        ];
        let labels = if dismiss_only { HIDE_LABELS } else { LABELS };
        // NSPredicate: match the accessory dismiss button by name OR label.
        let quoted = labels
            .iter()
            .map(|l| format!("'{}'", l.replace('\'', "\\'")))
            .collect::<Vec<_>>()
            .join(", ");
        let predicate = format!(
            "type == 'XCUIElementTypeButton' AND (name IN {{{quoted}}} OR label IN {{{quoted}}})"
        );
        if let Ok(eid) = self.find_unique_element("predicate string", &predicate).await {
            // Do not retry or fall back after dispatching the click: if its
            // response is lost, replaying another dismiss action would violate
            // the at-most-once contract used by Direct control.
            return self
                .click_element(&eid)
                .await
                .context("dismiss keyboard accessory click");
        }
        // No accessory button (native keyboard or already gone) — ask runner to
        // establish the same postcondition with its native dismiss endpoint.
        let response = self
            .post_req(format!(
                "{}/session/{}/wda/keyboard/dismiss",
                self.base, sid
            ))
            .json(&serde_json::json!({ "keyNames": if dismiss_only {
                HIDE_LABELS
            } else {
                &["Done", "完了", "return", "前往", "search"][..]
            } }))
            .send_signed(&self.auth)
            .await
            .context("POST /wda/keyboard/dismiss")?;
        ensure_runner_success(response, "POST /wda/keyboard/dismiss").await?;
        Ok(())
    }

    /// The phone screen sized and encoded on the phone (`GET
    /// /screenshot?max_side=&format=&quality=`): a slow link then carries a
    /// ~50–100 KB JPEG instead of a multi-megabyte full-resolution PNG
    /// (17 Pro Max: 1320×2868). A runner without that support ignores the
    /// query and sends the full PNG; [`Capture::sized_on_device`] says which
    /// came back. `timeout` bounds this one request (the client's own is 20 s).
    pub async fn screenshot_sized(
        &mut self,
        request: ShotRequest,
        timeout: Duration,
    ) -> Result<Capture> {
        let response = self
            .http
            .get(format!("{}/screenshot{}", self.base, request.query()))
            .timeout(timeout)
            .send_signed(&self.auth)
            .await
            .context("GET /screenshot")?;
        let headers = response.headers().clone();
        let value = ensure_runner_success(response, "GET /screenshot").await?;
        let encoded = value
            .as_str()
            .ok_or_else(|| anyhow!("GET /screenshot returned non-string value"))?;
        use base64::Engine as _;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(encoded.trim())
            .context("decode screenshot base64")?;
        Ok(Capture::from_runner(bytes, &headers))
    }

    /// Current phone screen as PNG bytes (`GET /screenshot`, base64 in the
    /// envelope). The capture happens on the phone.
    pub async fn screenshot_png(&mut self) -> Result<Vec<u8>> {
        // Session-less endpoint; no ensure_session needed.
        let response = self
            .http
            .get(format!("{}/screenshot", self.base))
            .send_signed(&self.auth)
            .await
            .context("GET /screenshot")?;
        let value = ensure_runner_success(response, "GET /screenshot").await?;
        let encoded = value
            .as_str()
            .ok_or_else(|| anyhow!("GET /screenshot returned non-string value"))?;
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD
            .decode(encoded.trim())
            .context("decode screenshot base64")
    }

    /// The element tree flattened to agent-friendly rows (type, label, rect).
    /// An agent reasons over this the way it reasons over a screenshot, but
    /// it's text — an order of magnitude cheaper, and it carries the labels
    /// needed for [`Self::find_element`]/[`Self::click_element`].
    pub async fn elements(&mut self) -> Result<Vec<ElementRow>> {
        Ok(self.element_snapshot().await?.rows)
    }

    pub async fn element_snapshot(&mut self) -> Result<ElementSnapshot> {
        let (tree, lite) = self.bounded_source().await?;
        let coverage = SnapshotCoverage::from_tree(&tree);
        Ok(ElementSnapshot {
            rows: self.rows_from_tree(&tree, lite),
            coverage,
        })
    }

    /// One source request, without the optional full/lite pre-probe or retry.
    /// Used by zero-timeout waits whose one observation must stay one read.
    pub async fn element_snapshot_once(&mut self) -> Result<ElementSnapshot> {
        let skip_probe =
            std::env::var("IPHONE_USE_SOURCE_PROBE").is_ok_and(|value| value.trim() == "0");
        let lite = !skip_probe && !self.full_visibility;
        let tree = self
            .source_excluding(if lite {
                Some(PROBE_EXCLUDED_ATTRIBUTES)
            } else {
                None
            })
            .await?;
        self.probe.record(&tree, full_source_max_nodes());
        self.lite_source = lite;
        let coverage = SnapshotCoverage::from_tree(&tree);
        Ok(ElementSnapshot {
            rows: self.rows_from_tree(&tree, lite),
            coverage,
        })
    }

    /// [`Self::elements`] over a depth- and node-capped read
    /// ([`BOUNDED_READ_DEPTH`], [`BOUNDED_READ_NODES`], no frontier
    /// re-rooting): what an elements request falls back to after a full read
    /// stalled on a heavy screen. The rows may stop short of the deepest
    /// content, so the caller marks the answer `partial`.
    pub async fn elements_bounded(&mut self) -> Result<Vec<ElementRow>> {
        let url = format!("{}/source?{}", self.base, bounded_read_query());
        let response = self
            .http
            .get(url)
            .send_signed(&self.auth)
            .await
            .context("GET /source (bounded)")?;
        let tree = ensure_runner_success(response, "GET /source (bounded)").await?;
        // Read without `isVisible`, like a lite read: visibility is geometric.
        self.lite_source = true;
        Ok(self.rows_from_tree(&tree, true))
    }

    /// Explicit capped source read: no visibility probe, session setup or retry.
    pub async fn elements_capped(&mut self, bounds: core::element_read::Bounds) -> Result<Vec<ElementRow>> {
        anyhow::ensure!((1..=16).contains(&bounds.max_depth)&&(1..=1500).contains(&bounds.max_nodes),"invalid capped source limits");
        let query=format!("format=json&excluded_attributes=visible,accessible&max_depth={}&max_nodes={}&extension_calls=0",bounds.max_depth,bounds.max_nodes);
        let response=self.http.get(format!("{}/source?{}",self.base,query)).send_signed(&self.auth).await?;
        let mut tree=ensure_runner_success(response,"GET capped source").await?;
        anyhow::ensure!(tree.is_object()&&tree.get("type").and_then(serde_json::Value::as_str).is_some(),"capped source did not return a native JSON tree");
        tree["_ipu_tree_coverage"]="partial".into();
        self.lite_source=true;
        Ok(self.rows_from_tree(&tree,true))
    }

    /// Browser credential evidence preserves native ancestry: an explicit
    /// depth disables frontier re-rooting and visibility is read natively.
    pub async fn browser_snapshot(&mut self)->Result<ElementSnapshot> {
        let response=self.http.get(format!("{}/source?format=json&max_depth=64&max_nodes=20000&extension_calls=0",self.base))
            .send_signed(&self.auth).await?;
        let coverage=SnapshotCoverage::from_headers(response.headers());
        let mut tree=ensure_runner_success(response,"GET browser source").await?;
        anyhow::ensure!(tree.is_object(),"browser source did not return a native tree");
        tree["_ipu_tree_coverage"]=coverage.as_str().into();
        self.lite_source=false;
        Ok(ElementSnapshot {rows:self.rows_from_tree(&tree,false),coverage})
    }

    /// Flatten a tree read and remember it (window size, last tree).
    fn rows_from_tree(&mut self, tree: &serde_json::Value, lite: bool) -> Vec<ElementRow> {
        let mut rows = Vec::new();
        flatten_tree(tree, 0, &mut rows);
        if lite {
            mark_rows_outside_root(tree, &mut rows);
        }
        // The Application node's frame is the window in points on current
        // iOS: when it matches the runner's own oriented size, keep the
        // window-size cache fresh for free instead of a GET /window/size.
        // Read it from the raw root (an unlabeled root is not emitted as a
        // row). A frame that differs — a rotation, or iOS 15 reporting a
        // landscape app's root in portrait (#520) — clears the cache so the
        // next gesture asks the runner, never maps against the tree's frame.
        self.window = None;
        self.tree_frame = None;
        if tree.get("type").and_then(|t| t.as_str()) == Some("XCUIElementTypeApplication") {
            let field = |name: &str| {
                tree.get("rect")
                    .and_then(|rect| rect.get(name))
                    .and_then(serde_json::Value::as_f64)
            };
            if let (Some(x), Some(y), Some(w), Some(h)) =
                (field("x"), field("y"), field("width"), field("height"))
            {
                if x == 0.0 && y == 0.0 && w > 0.0 && h > 0.0 {
                    self.tree_frame = Some((w, h));
                    self.window = self.window_read.filter(|(size, at)| {
                        *size == (w, h) && at.elapsed() < WINDOW_SIZE_TTL
                    });
                }
            }
        }
        self.last_tree = SnapshotCoverage::from_tree(tree).is_complete()
            .then(|| (std::sync::Arc::new(rows.clone()), std::time::Instant::now()));
        if let Some((tree, _)) = &self.last_tree {
            let scope = self.tree_scope.clone().or_else(|| self.observation_scope.clone());
            self.served_trees.push_back((tree.clone(), scope));
            while self.served_trees.len() > SERVED_TREES_CAP {
                self.served_trees.pop_front();
            }
        }
        rows
    }

    /// The tree for [`Self::elements`], never asking runner for a read that can
    /// outlive the runner. Returns the tree and whether it is the lite one.
    ///
    /// runner's `isVisible` costs a hit-test per node. On a screen whose tree is
    /// huge that is fatal: WeChat's chat list exposes every conversation
    /// (hardware: 637 Cells, 3450 nodes), the full JSON read ran past 35 s,
    /// and testmanagerd killed the runner — the "Mode B" of the agent
    /// reference. The same screen without `visible` reads in ~5 s, and a
    /// normal screen in ~0.3 s instead of ~1.5 s. So: read without
    /// `visible` first; when that tree is small, read again with it, so
    /// normal screens keep runner's exact occlusion answer; when it is large,
    /// keep the lite tree and judge visibility by geometry instead.
    /// Probing every read (not once per app) matters: one app can hold both
    /// kinds of screen, and backing out of a WeChat chat lands on the list.
    async fn bounded_source(&mut self) -> Result<(serde_json::Value, bool)> {
        if std::env::var("IPHONE_USE_SOURCE_PROBE").is_ok_and(|value| value.trim() == "0") {
            return Ok((self.source_excluding(None).await?, false));
        }
        // Every read skips `isVisible` unless asked otherwise (the approach
        // callstack/agent-device takes: no per-node hit-testing, visibility
        // from geometry). Hardware, Settings root: 1225 ms with it, 165 ms
        // without. The price: a row drawn behind something else INSIDE the
        // screen (Chrome's tab grid) no longer reads `visible:false`; rows
        // off-screen or scrolled out of their list still do.
        if !self.full_visibility {
            let lite = self
                .source_excluding(Some(PROBE_EXCLUDED_ATTRIBUTES))
                .await?;
            self.probe.record(&lite, full_source_max_nodes());
            self.lite_source = true;
            return Ok((lite, true));
        }
        let limit = full_source_max_nodes();
        let untouched = self
            .probe
            .small_tree_at
            .is_some_and(|at| self.posted_at.is_none_or(|posted| posted < at));
        // After an app switch, ask runner which app is in front (~20 ms) rather
        // than probe (~150 ms): a known-small app reads in full at once.
        if self.probe.app_switched && !untouched && !self.lite_source {
            // Bounded: a slow answer must not hold up the read it is meant
            // to speed up; unknown simply means probe.
            let bundles =
                tokio::time::timeout(Duration::from_secs(1), self.active_bundles()).await;
            self.probe.switched_bundle = match bundles {
                Ok(Ok(bundles)) => bundles.into_iter().next(),
                Ok(Err(error)) => {
                    tracing::debug!("elements: frontmost app unknown, probing: {error:#}");
                    None
                }
                Err(_) => {
                    tracing::debug!("elements: frontmost app lookup timed out, probing");
                    None
                }
            };
        }
        if !self.probe.should_probe(limit, untouched, self.lite_source) {
            let full = self.source_excluding(None).await?;
            self.probe.record(&full, limit);
            if self.probe.last_nodes() > limit {
                // Grew past the limit without a probe: it was read, but the
                // app now always probes.
                tracing::warn!("elements: {} nodes read in full without a probe", self.probe.last_nodes());
            }
            return Ok((full, false));
        }
        // The probe also skips `isAccessible` (Calculator: 70 ms vs 90 ms
        // with it, full read 370 ms; WeChat's list 2.3 s vs 5.3 s). Rows of a
        // tree kept lite carry no `accessible`; nothing decides on it.
        let lite = self.source_excluding(Some(PROBE_EXCLUDED_ATTRIBUTES)).await?;
        self.probe.record(&lite, limit);
        let nodes = self.probe.last_nodes();
        if keep_lite_source(nodes, limit, self.lite_source) {
            tracing::info!("elements: {nodes} nodes, keeping the tree read without isVisible");
            self.lite_source = true;
            self.probe.small_tree_at = None;
            return Ok((lite, true));
        }
        self.lite_source = false;
        // A small tree whose full read still fails points at runner itself, not
        // at the tree: report it like any failed read rather than hide it
        // behind the probe.
        let full = self.source_excluding(None).await?;
        Ok((full, false))
    }

    /// Whether the last [`Self::elements`] judged `visible` by geometry
    /// rather than by runner (a tree above the node limit).
    pub fn visibility_is_geometric(&self) -> bool {
        self.lite_source
    }

    /// The last tree read, if nothing has been POSTed to runner since and it is
    /// younger than `max_age`. The screen can still have changed on its own
    /// (a timer, a network load, a person's finger); callers must verify the
    /// element live before acting on it.
    pub fn recent_tree(&self, max_age: Duration) -> Option<std::sync::Arc<Vec<ElementRow>>> {
        if self.tree_scope.as_ref().or(self.observation_scope.as_ref()).is_some_and(|allowed| !allowed()) { return None; }
        let (rows, read_at) = self.last_tree.as_ref()?;
        let untouched = self.posted_at.is_none_or(|posted| posted < *read_at);
        (untouched && read_at.elapsed() < max_age).then(|| rows.clone())
    }

    /// The newest recently read complete tree that `is_snapshot` accepts (the
    /// caller matches its snapshot token). Unlike [`Self::recent_tree`] it may
    /// predate later actions: it says which element an old index named, never
    /// what the screen shows now.
    pub fn served_tree(
        &self,
        is_snapshot: impl Fn(&[ElementRow]) -> bool,
    ) -> Option<std::sync::Arc<Vec<ElementRow>>> {
        if self.tree_scope.as_ref().or(self.observation_scope.as_ref()).is_some_and(|allowed| !allowed()) { return None; }
        self.served_trees
            .iter()
            .rev()
            .filter(|(_, scope)| scope.as_ref().is_none_or(|allowed| allowed()))
            .find(|(rows, _)| is_snapshot(rows))
            .map(|(rows, _)| rows.clone())
    }

    pub fn settle_frames_usable(&self) -> bool {
        self.settle_frames_paused_until
            .is_none_or(|until| std::time::Instant::now() >= until)
    }

    pub fn pause_settle_frames(&mut self, for_how_long: Duration) {
        self.settle_frames_paused_until = Some(std::time::Instant::now() + for_how_long);
    }

    /// Discard frames from an earlier caller privacy generation without waiting
    /// for a screen-changing native command or sacrificing normal cache reuse.
    pub fn fence_settled_frame(&mut self, generation: u64) {
        if self.settled_frame_generation != generation {
            self.settled_frame = None;
            self.settled_frame_generation = generation;
        }
    }

    /// Keep `frame` as the settled screen (see `settled_frame`).
    pub fn remember_settled_frame(&mut self, frame: Capture) {
        self.settled_frame = Some((std::sync::Arc::new(frame), std::time::Instant::now()));
    }

    /// The settled screen, when it is younger than `max_age` and nothing that
    /// changes the screen was sent since it was captured.
    pub fn settled_frame(&self, max_age: Duration) -> Option<std::sync::Arc<Capture>> {
        self.settled_frame_at(max_age, self.settled_frame_generation).map(|(frame, _)| frame)
    }

    pub(crate) fn settled_frame_at(&self, max_age: Duration, generation: u64) -> Option<(std::sync::Arc<Capture>, std::time::Instant)> {
        if generation != self.settled_frame_generation || !self.observation_scope_current() { return None; }
        let (frame, at) = self.settled_frame.as_ref()?;
        let untouched = self.posted_at.is_none_or(|posted| posted < *at);
        (untouched && at.elapsed() < max_age).then(|| (frame.clone(), *at))
    }

    /// Drop the reusable tree so the next snapshot-bound action reads afresh.
    pub fn forget_tree(&mut self) {
        self.last_tree = None;
    }

    pub fn bind_observation_scope(&mut self, allowed: std::sync::Arc<dyn Fn() -> bool + Send + Sync>) {
        // Trees already served stay: each lapses on its own scope, and a batch
        // or an observed action must not forget the snapshot its steps name.
        let mut served = std::mem::take(&mut self.served_trees);
        served.retain(|(_, scope)| scope.is_some());
        self.forget_observations();
        self.served_trees = served;
        self.tree_scope = None;
        self.observation_scope = Some(allowed);
    }

    /// Attribute the next fresh element tree without changing frame/alert authorization.
    pub fn begin_element_read(&mut self, allowed: std::sync::Arc<dyn Fn() -> bool + Send + Sync>) {
        self.forget_tree();
        self.tree_scope = Some(allowed);
    }

    pub(crate) fn observation_scope_current(&self) -> bool {
        self.observation_scope.as_ref().is_none_or(|allowed| allowed())
    }

    /// Discard screen-derived data after the caller's authorization scope changes.
    pub fn forget_observations(&mut self) {
        self.activity_rebound_rect=None;
        self.last_tree = None;
        self.served_trees.clear();
        self.settled_frame = None;
        self.no_alert_at = None;
    }

    /// Drop a reused "no alert" answer so the next probe asks runner.
    pub fn forget_alert_probe(&mut self) {
        self.no_alert_at = None;
    }

    /// `self.http.post`, remembering that something that can change the screen
    /// was sent. Session creation, settings and element lookups are POSTs
    /// too but touch nothing on screen; counting them would void every cache
    /// keyed on "nothing sent since" (the alert probe opens a session right
    /// after a tree read).
    /// When the last request that can change the screen was sent.
    pub fn last_post(&self) -> Option<std::time::Instant> {
        self.posted_at
    }

    fn post_req(&mut self, url: String) -> reqwest::RequestBuilder {
        self.mark_post(&url);
        self.http.post(url)
    }

    fn mark_post(&mut self, url: &str) {
        let path = url.split('?').next().unwrap_or(url);
        if post_mutates_screen(path) {
            let app_switched = path.ends_with("/wda/apps/launch")
                || path.ends_with("/wda/apps/activate")
                || path.ends_with("/wda/pressButton")
                || path.ends_with("/wda/homescreen")
                || path.ends_with("/url");
            self.mark_screen_mutation(app_switched);
        }
    }

    /// Used by both the Runner and the independent hardware key transport so
    /// cancellation after dispatch never reports that no input was sent.
    pub(crate) fn mark_screen_mutation(&mut self, app_switched: bool) {
        self.pending_input.clear();
        if app_switched {
            self.probe.app_switched = true;
            // A hardware shortcut can change orientation just like a runner action.
            self.window = None;
            self.window_read = None;
        }
        self.posted_at = Some(std::time::Instant::now());
        self.settled_frame = None;
    }

    /// Find an element by its visible label and tap it. Tries the
    /// "accessibility id" strategy first (exact accessibility label), then a
    /// predicate on `name`/`label`. This is the primary L2 action: no
    /// coordinates, no host cursor, immune to layout drift.
    pub async fn click_label(&mut self, label: &str) -> Result<()> {
        // Escape single quotes for the NSPredicate string literal.
        let esc = label.replace('\'', "\\'");
        let attempts = [
            ("accessibility id", label.to_string()),
            (
                "predicate string",
                format!("name == '{esc}' OR label == '{esc}' OR value == '{esc}'"),
            ),
        ];
        let mut last_err = None;
        for (using, value) in attempts {
            match self.find_unique_element(using, &value).await {
                Ok(eid) => return self.click_element(&eid).await,
                Err(e) => last_err = Some(e),
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow!("element not found: {label}")))
    }

    /// One element's frame in runner points (`GET .../element/:id/rect`).
    /// Used to match a semantic-less source-tree row onto its live XCUIElement
    /// when nothing but geometry identifies it (e.g. a bare `UISwitch`).
    pub async fn element_rect(&mut self, element_id: &str) -> Result<[f64; 4]> {
        let sid = self.ensure_session().await?.to_string();
        let response = self
            .http
            .get(format!(
                "{}/session/{}/element/{}/rect",
                self.base, sid, element_id
            ))
            .send_signed(&self.auth)
            .await
            .context("GET element/rect")?;
        let value = ensure_runner_success(response, "GET element/rect").await?;
        let g = |k: &str| value.get(k).and_then(serde_json::Value::as_f64);
        match (g("x"), g("y"), g("width"), g("height")) {
            (Some(x), Some(y), Some(w), Some(h)) => Ok([x, y, w, h]),
            _ => Err(anyhow!("GET element/rect returned bad frame: {value}")),
        }
    }

    /// An element's current `value` attribute (`GET .../element/:id/attribute/value`):
    /// a picker wheel's selected option, a slider's percent, a field's text.
    /// `None` when runner reports no value.
    pub async fn element_value(&mut self, element_id: &str) -> Result<Option<String>> {
        let sid = self.ensure_session().await?.to_string();
        let response = self
            .http
            .get(format!(
                "{}/session/{}/element/{}/attribute/value",
                self.base, sid, element_id
            ))
            .send_signed(&self.auth)
            .await
            .context("GET element/attribute/value")?;
        let value = ensure_runner_success(response, "GET element/attribute/value").await?;
        Ok(match value {
            serde_json::Value::String(s) => Some(s),
            serde_json::Value::Number(n) => Some(n.to_string()),
            serde_json::Value::Bool(b) => Some(b.to_string()),
            _ => None,
        })
    }

    /// The system alert (`UIAlertController`) currently on screen, through
    /// runner's native alert routes: `(text, button names)`; `None` when no alert
    /// is up. Alerts are the one UI layer the flattened `/source` tree handles
    /// badly (hardware-hit on stock Settings: the alert was absent from the
    /// tree, and an element click on its button was ACKed without effect), so
    /// agents get them as a first-class block instead.
    /// A "no alert" answer stays true until something is sent to the phone:
    /// reads in a row (settle polling, wait_for, repeated elements) skip the
    /// two runner round trips. Anything POSTed since, or 2 s passing, asks again.
    fn no_alert_known(&self) -> bool {
        const NO_ALERT_REUSE: Duration = Duration::from_secs(2);
        self.observation_scope_current() && self.no_alert_at.is_some_and(|at| {
            at.elapsed() < NO_ALERT_REUSE && self.posted_at.is_none_or(|posted| posted < at)
        })
    }

    /// Fresh text only: semantic alert waits must neither reuse a negative
    /// observation nor wait for the independent buttons endpoint.
    pub async fn alert_text_fresh(&mut self) -> Result<Option<String>> {
        self.no_alert_at = None;
        let sid = self.ensure_session().await?.to_string();
        let response = self.http
            .get(format!("{}/session/{}/alert/text", self.base, sid))
            .send_signed(&self.auth).await.context("GET /alert/text")?;
        match ensure_runner_success(response, "GET /alert/text").await {
            Ok(value) => value.as_str().map(|text| Some(text.to_string()))
                .context("GET /alert/text returned a non-string value"),
            Err(error) if runner_error_is_not_found(&error) => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub async fn alert_summary(&mut self) -> Result<Option<(String, Vec<String>)>> {
        if self.no_alert_known() {
            return Ok(None);
        }
        let asked_at = std::time::Instant::now();
        let sid = self.ensure_session().await?.to_string();
        let response = self
            .http
            .get(format!("{}/session/{}/alert/text", self.base, sid))
            .send_signed(&self.auth)
            .await
            .context("GET /alert/text")?;
        let text = match ensure_runner_success(response, "GET /alert/text").await {
            Ok(value) => value.as_str().unwrap_or("").to_string(),
            // W3C maps "no such alert" to HTTP 404.
            Err(error) if runner_error_is_not_found(&error) => {
                self.no_alert_at = Some(asked_at);
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        let response = self
            .http
            .get(format!("{}/session/{}/wda/alert/buttons", self.base, sid))
            .send_signed(&self.auth)
            .await
            .context("GET /wda/alert/buttons")?;
        let buttons = match ensure_runner_success(response, "GET /wda/alert/buttons").await {
            Ok(value) => value
                .as_array()
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|item| item.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default(),
            Err(_) => Vec::new(),
        };
        Ok(Some((text, buttons)))
    }

    /// Press one alert button by name (`POST /alert/accept {"name"}`), or the
    /// default accept button when `button` is `None`.
    pub async fn alert_accept(&mut self, button: Option<&str>) -> Result<()> {
        let sid = self.ensure_session().await?.to_string();
        let body = match button {
            Some(name) => serde_json::json!({ "name": name }),
            None => serde_json::json!({}),
        };
        let response = self
            .post_req(format!("{}/session/{}/alert/accept", self.base, sid))
            .json(&body)
            .send_signed(&self.auth)
            .await
            .context("POST /alert/accept")?;
        ensure_runner_success(response, "POST /alert/accept").await?;
        Ok(())
    }

    /// Dismiss the current alert (`POST /alert/dismiss`, the cancel/default
    /// dismiss button).
    pub async fn alert_dismiss(&mut self) -> Result<()> {
        let sid = self.ensure_session().await?.to_string();
        let response = self
            .post_req(format!("{}/session/{}/alert/dismiss", self.base, sid))
            .json(&serde_json::json!({}))
            .send_signed(&self.auth)
            .await
            .context("POST /alert/dismiss")?;
        ensure_runner_success(response, "POST /alert/dismiss").await?;
        Ok(())
    }

    /// Drop the cached session (e.g. after an error that suggests it went
    /// stale); the next call re-creates one via [`Self::ensure_session`].
    pub fn invalidate_session(&mut self) {
        self.activity_rebound_rect=None;
        self.session = None;
        self.window_read = None;
        self.value_read = false;
        self.element_subtree = false;
        self.element_evidence = false;
        self.guarded_input = false;
        self.selected_input_target = false;
        self.input_continuation = false;
        self.pending_input.clear();
        self.volume_buttons = false;
        self.system_capture_request = false;
        self.window = None;
        self.no_alert_at = None;
        self.last_tree = None;
        self.served_trees.clear();
    }

    /// Drop the cached window size, returning it: the next gesture reads the
    /// size the runner checks its points against again.
    pub fn forget_window_size(&mut self) -> Option<(f64, f64)> {
        self.window_read = None;
        self.window.take().map(|(size, _)| size)
    }

    /// `POST /session/:id/wda/lock` — lock the phone's screen.
    ///
    /// This is a generic runner primitive. Backend selection is persisted at
    /// daemon startup and this method must not be used as a runtime mode switch.
    pub async fn lock(&mut self) -> Result<()> {
        if matches!(
            tokio::time::timeout(UNATTACHED_LOCK_BUDGET, self.locked_unattached()).await,
            Ok(Ok(true))
        ) {
            self.last_actionable = false;
            self.invalidate_session();
            return Ok(());
        }
        let sid = self.ensure_session().await?.to_string();
        let response = self
            .post_req(format!("{}/session/{}/wda/lock", self.base, sid))
            .json(&serde_json::json!({}))
            .send_signed(&self.auth)
            .await
            .context("POST wda/lock")?;
        ensure_runner_success(response, "POST wda/lock").await?;
        self.last_actionable = false;
        self.invalidate_session();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let mut last_probe_error: Option<String> = None;
        let mut saw_unlocked = false;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            let probe_budget = remaining.min(Duration::from_millis(500));
            match tokio::time::timeout(probe_budget, self.locked_unattached()).await {
                Ok(Ok(true)) => return Ok(()),
                Ok(Ok(false)) => {
                    saw_unlocked = true;
                    last_probe_error = None;
                }
                Ok(Err(error)) => last_probe_error = Some(format!("{error:#}")),
                // A final probe may have only a few milliseconds left. A
                // deadline cut-off must not replace a real response or a
                // full-budget failure. Still accept a late positive above.
                Err(_) if saw_unlocked && probe_budget < Duration::from_millis(500) => break,
                Err(_) => last_probe_error = Some("GET /wda/locked timed out".to_string()),
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            tokio::time::sleep(remaining.min(Duration::from_millis(150))).await;
        }
        match last_probe_error {
            Some(error) => Err(anyhow!(
                "POST wda/lock was accepted, but lock confirmation failed within 2s: {error}"
            )),
            None => Err(anyhow!(
                "POST wda/lock was accepted, but the screen did not report locked within 2s"
            )),
        }
    }
}

/// Node count above which [`RunnerClient::bounded_source`] keeps the tree read
/// without `isVisible`. 1000 is about a quarter of the WeChat list that
/// killed the runner; `IPHONE_USE_SOURCE_MAX_NODES` overrides it.
fn full_source_max_nodes() -> usize {
    std::env::var("IPHONE_USE_SOURCE_MAX_NODES")
        .ok()
        .and_then(|value| value.trim().parse::<usize>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(1000)
}

/// `IPHONE_USE_SOURCE_VISIBLE=1`: read trees with runner's `isVisible` again
/// (size-probed, as before every read went lite).
fn full_visibility_requested() -> bool {
    std::env::var("IPHONE_USE_SOURCE_VISIBLE").is_ok_and(|value| value.trim() == "1")
}

/// runner attributes the size probe does not compute: the two per-node
/// accessibility queries that make a huge tree's read outlive the runner.
const PROBE_EXCLUDED_ATTRIBUTES: &str = "visible,accessible";

/// Reads per app that always probe before the app has shown its sizes: an
/// app restored into a small screen (WeChat reopening into a chat) must not
/// back out into its huge list on a full read before it was ever measured.
const PROBE_WARMUP_READS: u32 = 6;

/// What [`RunnerClient::bounded_source`] has seen of tree sizes. The probe costs
/// a second `/source` on every small screen (bench: tap label 0.9 s -> 1.15 s,
/// Settings observed step 5.4 s -> 6.8 s), so it runs only when the next
/// tree could plausibly be huge. Everything here lives for the daemon run:
/// agents launch an app, read a few times and leave, so per-visit counts
/// would never finish warming up.
#[derive(Debug, Default)]
struct ProbeMemory {
    /// Something that changes app (launch, activate, Home, open URL) was
    /// sent since the last read.
    app_switched: bool,
    /// After a switch: the frontmost bundle, when runner could name it.
    switched_bundle: Option<String>,
    /// Root `Application` label of the last tree read.
    current: Option<String>,
    /// Per app label: sizes seen so far.
    apps: std::collections::HashMap<String, AppSizes>,
    /// Bundle id -> app label, learned on the first read after a switch, so
    /// the next switch to a known-small app skips the probe.
    bundle_labels: std::collections::HashMap<String, String>,
    /// When a tree under the limit was last read; until something is POSTed
    /// after it the screen cannot have become huge on its own.
    small_tree_at: Option<std::time::Instant>,
}

#[derive(Debug, Default, Clone, Copy)]
struct AppSizes {
    /// Reads of this app, ever (this daemon run).
    reads: u32,
    /// Nodes in its last tree.
    last_nodes: usize,
    /// It has shown a tree over the limit at least once.
    heavy: bool,
}

impl ProbeMemory {
    /// The app the next read lands in, as far as is known.
    fn next_app(&self) -> Option<&str> {
        if self.app_switched {
            let bundle = self.switched_bundle.as_deref()?;
            return self.bundle_labels.get(bundle).map(String::as_str);
        }
        self.current.as_deref()
    }

    /// `untouched`: nothing was POSTed since `small_tree_at`.
    fn should_probe(&self, limit: usize, untouched: bool, lite: bool) -> bool {
        if lite {
            return true; // hysteresis decides when to leave lite
        }
        if untouched {
            return false; // wait_for polls, settle re-reads
        }
        let Some(sizes) = self.next_app().and_then(|app| self.apps.get(app)) else {
            return true; // an app never measured, or a switch to who knows where
        };
        sizes.heavy || sizes.last_nodes * 5 >= limit * 4 || sizes.reads < PROBE_WARMUP_READS
    }

    fn record(&mut self, tree: &serde_json::Value, limit: usize) {
        let app = tree
            .get("label")
            .and_then(serde_json::Value::as_str)
            .filter(|label| !label.is_empty())
            .or_else(|| tree.get("name").and_then(serde_json::Value::as_str))
            .unwrap_or("")
            .to_string();
        let nodes = count_nodes(tree);
        if let Some(bundle) = self.switched_bundle.take() {
            self.bundle_labels.insert(bundle, app.clone());
        }
        let sizes = self.apps.entry(app.clone()).or_default();
        sizes.reads = sizes.reads.saturating_add(1);
        sizes.last_nodes = nodes;
        if nodes > limit {
            sizes.heavy = true;
            self.small_tree_at = None;
        } else {
            self.small_tree_at = Some(std::time::Instant::now());
        }
        self.app_switched = false;
        self.current = Some(app);
    }

    fn last_nodes(&self) -> usize {
        self.current
            .as_deref()
            .and_then(|app| self.apps.get(app))
            .map_or(0, |sizes| sizes.last_nodes)
    }
}

/// Read mode with hysteresis: a tree above `limit` keeps the lite read, and
/// once lite it stays lite until the tree drops below 80% of `limit`. Settle
/// and `wait_for` compare snapshot ids, which hash `visible`; a screen near
/// the limit must not alternate between runner's and the geometric answer, or
/// two reads of an unchanged screen would never match. The band is below
/// the limit only: going above it would send a full read to a bigger tree.
fn keep_lite_source(nodes: usize, limit: usize, was_lite: bool) -> bool {
    nodes > limit || (was_lite && nodes * 5 >= limit * 4)
}

fn count_nodes(node: &serde_json::Value) -> usize {
    1 + node
        .get("children")
        .and_then(serde_json::Value::as_array)
        .map_or(0, |children| children.iter().map(count_nodes).sum())
}

/// Geometric stand-in for runner's `isVisible` on a lite tree: a row lying
/// wholly outside the root's frame (a list cell scrolled away) or with no
/// area is `visible:false`; everything else stays unknown (`None`), as runner's
/// own answer would have been omitted for a visible row.
fn mark_rows_outside_root(tree: &serde_json::Value, rows: &mut [ElementRow]) {
    let field = |name: &str| {
        tree.get("rect")
            .and_then(|rect| rect.get(name))
            .and_then(serde_json::Value::as_f64)
    };
    let (Some(rx), Some(ry), Some(rw), Some(rh)) =
        (field("x"), field("y"), field("width"), field("height"))
    else {
        return;
    };
    if rw <= 0.0 || rh <= 0.0 {
        return;
    }
    for row in rows.iter_mut() {
        let [x, y, w, h] = row.rect;
        let outside = w <= 0.0
            || h <= 0.0
            || x + w <= rx
            || y + h <= ry
            || x >= rx + rw
            || y >= ry + rh;
        if outside {
            row.visible = Some(false);
        }
    }
    mark_rows_clipped_by_scroll_containers(tree, rows);
}

/// Kinds that clip their content to their own frame.
const SCROLL_CONTAINER_KINDS: &[&str] = &["ScrollView", "Table", "CollectionView", "WebView"];

/// A row scrolled out of its nearest list or scroll view is not drawn even
/// when its frame is still inside the screen (callstack/agent-device's
/// visibility fold). Containers are often unlabeled and so not rows, hence
/// the walk over the raw tree: each node gets the clip of its nearest
/// container ancestor, and rows — a pre-order subsequence of the nodes — are
/// matched back by kind and frame.
fn mark_rows_clipped_by_scroll_containers(tree: &serde_json::Value, rows: &mut [ElementRow]) {
    fn frame(node: &serde_json::Value) -> [f64; 4] {
        let field = |name: &str| {
            node.get("rect")
                .and_then(|rect| rect.get(name))
                .and_then(serde_json::Value::as_f64)
                .unwrap_or(0.0)
        };
        [field("x"), field("y"), field("width"), field("height")]
    }
    fn intersects(a: [f64; 4], b: [f64; 4]) -> bool {
        a[2] > 0.0
            && a[3] > 0.0
            && a[0] < b[0] + b[2]
            && a[0] + a[2] > b[0]
            && a[1] < b[1] + b[3]
            && a[1] + a[3] > b[1]
    }
    fn walk(
        node: &serde_json::Value,
        clip: Option<[f64; 4]>,
        out: &mut Vec<(String, [f64; 4], bool)>,
    ) {
        let kind = node
            .get("type")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .trim_start_matches("XCUIElementType")
            .to_string();
        let rect = frame(node);
        let clipped = clip.is_some_and(|clip| !intersects(rect, clip));
        let inner =
            if SCROLL_CONTAINER_KINDS.contains(&kind.as_str()) && rect[2] > 0.0 && rect[3] > 0.0 {
                Some(rect)
            } else {
                clip
            };
        out.push((kind, rect, clipped));
        if let Some(children) = node.get("children").and_then(serde_json::Value::as_array) {
            for child in children {
                walk(child, inner, out);
            }
        }
    }
    let mut nodes = Vec::new();
    walk(tree, None, &mut nodes);
    let mut next = 0;
    for (kind, rect, clipped) in nodes {
        let Some(row) = rows.get_mut(next) else {
            break;
        };
        if row.kind == kind && row.rect == rect {
            if clipped {
                row.visible = Some(false);
            }
            next += 1;
        }
    }
}

/// Bounded-snapshot runner settings from the environment (issue #44), applied
/// once per created session. `IPHONE_USE_RUNNER_SNAPSHOT_MAX_DEPTH` maps to
/// runner's `snapshotMaxDepth` (tree levels; runner's own default is 50) and
/// `IPHONE_USE_RUNNER_SNAPSHOT_TIMEOUT_S` to `customSnapshotTimeout` (seconds;
/// runner's default 15). Unset or unparseable values are simply omitted, so the
/// default daemon applies no settings at all.
fn snapshot_settings_from_env() -> Option<serde_json::Map<String, serde_json::Value>> {
    snapshot_settings(
        std::env::var("IPHONE_USE_RUNNER_SNAPSHOT_MAX_DEPTH")
            .ok()
            .as_deref(),
        std::env::var("IPHONE_USE_RUNNER_SNAPSHOT_TIMEOUT_S")
            .ok()
            .as_deref(),
    )
}

/// Pure half of [`snapshot_settings_from_env`], split out so the opt-in rules
/// are testable without mutating process-wide env (mirrors
/// [`crate::macos::front_deadline`]'s split).
///
/// A rejected value must be *omitted*, never sent as a degenerate setting: a
/// `snapshotMaxDepth` of 0 would ask runner for an empty tree, and a 0s
/// `customSnapshotTimeout` would fail every snapshot — both are worse than
/// the unbounded default this is meant to protect against.
fn snapshot_settings(
    max_depth: Option<&str>,
    timeout_s: Option<&str>,
) -> Option<serde_json::Map<String, serde_json::Value>> {
    let mut settings = serde_json::Map::new();
    if let Some(depth) = max_depth
        .and_then(|value| value.trim().parse::<u32>().ok())
        .filter(|depth| *depth > 0)
    {
        settings.insert("snapshotMaxDepth".to_string(), depth.into());
    }
    if let Some(timeout) = timeout_s
        .and_then(|value| value.trim().parse::<f64>().ok())
        .filter(|timeout| timeout.is_finite() && *timeout > 0.0)
    {
        settings.insert("customSnapshotTimeout".to_string(), timeout.into());
    }
    (!settings.is_empty()).then_some(settings)
}

/// One source observation, with completeness kept beside the rows rather than
/// inferred from count or lost when the provider's headers are consumed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapshotCoverage {
    Complete,
    Truncated,
    Unknown,
}
impl SnapshotCoverage {
    fn from_headers(headers: &reqwest::header::HeaderMap) -> Self {
        match (headers.get("x-ipu-truncated").map(|v| v.as_bytes()),
               headers.get("x-ipu-tree-complete").map(|v| v.as_bytes())) {
            (Some(b"1"), _) => Self::Truncated,
            (Some(b"0"), Some(b"1")) => Self::Complete,
            _ => Self::Unknown,
        }
    }
    pub fn is_complete(self) -> bool {
        self == Self::Complete
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Complete => "complete",
            Self::Truncated => "partial",
            Self::Unknown => "unknown",
        }
    }
    fn from_tree(tree: &serde_json::Value) -> Self {
        match tree
            .get("_ipu_tree_coverage")
            .and_then(serde_json::Value::as_str)
        {
            Some("complete") => Self::Complete,
            Some("partial") => Self::Truncated,
            _ => Self::Unknown,
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckedTapOutcome { Applied, TargetChanged, Unsupported, CheckFailed }

pub struct ElementMatches {
    pub ids: Vec<String>,
    pub coverage: SnapshotCoverage,
}
pub struct ElementSnapshot {
    pub rows: Vec<ElementRow>,
    pub coverage: SnapshotCoverage,
}

/// Indices in `rows` are local to this read, never actionable screen refs.
pub struct ElementSubtree {
    pub root: serde_json::Value,
    pub rows: Vec<ElementRow>,
    pub coverage: SnapshotCoverage,
}

#[derive(Debug, serde::Deserialize, serde::Serialize)]
pub struct ElementEvidence {
    pub enabled: Option<bool>,
    pub editable: Option<bool>,
    pub stable: Option<bool>,
    pub rect: ElementEvidenceRect,
    pub samples: u32,
}

#[derive(Debug, serde::Deserialize, serde::Serialize)]
pub struct ElementEvidenceRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

fn unsupported_element_read(operation: &str, capability: &str) -> anyhow::Error {
    RunnerHttpError {
        operation: operation.into(), status: reqwest::StatusCode::NOT_IMPLEMENTED,
        code: Some("unsupported operation".into()),
        message: Some(format!("runner lacks {capability}; no whole-screen fallback")),
    }.into()
}

/// One row of the flattened element tree.
///
/// Serialized through [`ElementRowJson`], which prints whole-point
/// coordinates as `24`, not `24.0` — a fifth of every row was ".0".
#[derive(Debug, Clone, Default, serde::Serialize, PartialEq)]
#[serde(into = "ElementRowJson")]
pub struct ElementRow {
    /// Internal provenance: inherited through omitted native WebView containers.
    /// Browser-origin selection must never treat page controls as browser chrome.
    pub web_content: bool,
    /// Internal native bar ancestry; omitted bars still establish chrome context.
    pub browser_chrome: bool,

    /// Internal AX modal ancestry from this tree only. Node ordinals identify
    /// Menu/MenuItem/Alert/Sheet/Popover layers even when their unlabeled
    /// containers are omitted from the wire. Never serialized or action refs.
    pub modal_path: Option<Vec<(usize, &'static str)>>,

    /// Internal tree position: this node's ordinal and the first ordinal after
    /// its subtree. Depth alone cannot tell a child from the child of an
    /// omitted sibling. `None` when the row did not come from a tree.
    pub span: Option<(usize, usize)>,

    /// Element type without the `XCUIElementType` prefix (e.g. `Button`).
    pub kind: String,
    /// User-facing accessibility label. When runner has no label, this falls back
    /// to its name so existing label-based clients keep a useful target.
    pub label: String,
    /// Stable accessibility identifier (`rawIdentifier` in runner JSON), when the
    /// application supplies one. This is a durable locator candidate; unlike a
    /// snapshot index or runner element id it may be persisted in a flow.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub identifier: Option<String>,
    /// Position + size in runner points: `[x, y, w, h]`.
    pub rect: [f64; 4],
    /// Tree depth (purely presentational).
    pub depth: u32,
    /// Current value/state, when the element has one (issue #20): a Switch's
    /// `"0"`/`"1"`, a Slider's fraction, a PickerWheel's selected option, a
    /// TextField's current text. `None` for elements without a value (most
    /// Buttons/Cells) so the JSON stays lean. This is what makes pickers /
    /// switches / sliders drivable without vision.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    /// Raw provider value could not be normalized to a supported scalar. Internal
    /// only: query projection must not turn this into known value absence.
    pub value_unavailable: bool,
    /// Provider explicitly reported a truncated snapshot value; absence is not proof of completeness.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value_truncated: Option<bool>,
    /// Preserve known enabled state internally for exact selectors. The wire
    /// form omits true unless the caller explicitly filters by enabled.
    /// runner emits these flags for every source node. Keep the common healthy
    /// state sparse to avoid inflating every MCP response: `enabled:false` and
    /// `visible:false` are emitted only for exceptional nodes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub visible: Option<bool>,
    /// Positive accessibility state is useful for strict locators; false is
    /// omitted. Focus retains known true/false internally; its wire form omits false.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub accessible: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub focused: Option<bool>,
    /// Text-input placeholder when runner exposes it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<String>,
    /// Derived non-default affordances (`IPHONE_USE_ELEMENTS_AFFORDANCES=1`
    /// only): the named `perform` actions this element supports beyond the
    /// universal tap/longpress family, from `type` + accessibility traits +
    /// min/max — e.g. `["increment","decrement","adjust"]`. Emitted only for
    /// kinds the daemon can actually drive, so plain Buttons/Cells/StaticText
    /// emit nothing and the default JSON stays byte-identical.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actions: Option<Vec<String>>,
    /// Selected (a picked photo in select mode, the current tab, a chosen
    /// segment): the runner's `isSelected` attribute, or with the affordances
    /// flag the `Selected` trait; only `true` is emitted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selected: Option<bool>,
    /// Slider/Stepper range, parsed from runner's `minValue`/`maxValue` strings.
    /// Affordances flag only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max: Option<f64>,
    /// Verbatim accessibility trait names (`IPHONE_USE_ELEMENTS_TRAITS=1`
    /// only, for debugging/forward-compat) — most values duplicate `kind`, so
    /// this is not part of the default or affordances payload.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub traits: Option<Vec<String>>,
    /// Set on rows that belong to a SpringBoard layer drawn over the app
    /// rather than to the app itself (issue #78): `"notification"` (a banner
    /// or a Notification Center / Lock Screen platter), `"dynamic_island"`
    /// (a Live Activity in the island), `"cover_sheet"` (the Lock Screen /
    /// Notification Center sheet). A tap on such a row opens or dismisses the
    /// system surface, not the page control underneath. Absent otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub overlay: Option<String>,
}

/// The wire form of [`ElementRow`]; field order and skip rules are the row's.
#[derive(serde::Serialize)]
pub struct ElementRowJson {
    kind: String,
    label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    identifier: Option<String>,
    rect: [Coordinate; 4],
    depth: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    value: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    value_truncated: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    visible: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    accessible: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    focused: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    placeholder: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    actions: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    selected: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    min: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    traits: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    overlay: Option<String>,
}

/// A point coordinate: an integer when it is whole, else as runner gave it.
struct Coordinate(f64);

impl serde::Serialize for Coordinate {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if self.0.fract() == 0.0 && self.0.abs() < 1e15 {
            serializer.serialize_i64(self.0 as i64)
        } else {
            serializer.serialize_f64(self.0)
        }
    }
}

impl From<ElementRow> for ElementRowJson {
    fn from(row: ElementRow) -> Self {
        Self {
            kind: row.kind,
            label: row.label,
            identifier: row.identifier,
            rect: row.rect.map(Coordinate),
            depth: row.depth,
            value: row.value.filter(|value| !value.is_empty()),
            value_truncated: row.value_truncated,
            enabled: row.enabled.filter(|enabled| !enabled),
            visible: row.visible.filter(|visible| !visible),
            accessible: row.accessible,
            focused: row.focused.filter(|focused| *focused),
            placeholder: row.placeholder,
            actions: row.actions,
            selected: row.selected,
            min: row.min,
            max: row.max,
            traits: row.traits,
            overlay: row.overlay,
        }
    }
}

/// Which system overlay an accessibility identifier roots, if any. These are
/// SpringBoard's own identifiers, captured on iOS 27.0 (iPhone 17 Pro Max):
/// a notification platter is `NotificationShortLookView` with
/// `ShortLook.Platter…` children (its tappable Button is
/// `ShortLook.Platter.Content.Seamless` and carries the message text as its
/// label, which is why it read as page content), the Dynamic Island is
/// `jindo-container-view:N`, and the Lock Screen / Notification Center sheet
/// is the `SBCoverSheetWindow` window. Identifiers are not localized.
fn overlay_kind(identifier: &str) -> Option<&'static str> {
    if identifier == "NotificationShortLookView" || identifier.starts_with("ShortLook.Platter") {
        Some("notification")
    } else if identifier.starts_with("jindo-container-view") {
        Some("dynamic_island")
    } else if identifier == "SBCoverSheetWindow" {
        Some("cover_sheet")
    } else {
        None
    }
}


fn runner_bool(node: &serde_json::Value, key: &str) -> Option<bool> {
    match node.get(key)? {
        serde_json::Value::Bool(value) => Some(*value),
        serde_json::Value::Number(value) => value.as_i64().and_then(|value| match value {
            0 => Some(false),
            1 => Some(true),
            _ => None,
        }),
        serde_json::Value::String(value) => match value.trim().to_ascii_lowercase().as_str() {
            "0" | "false" => Some(false),
            "1" | "true" => Some(true),
            _ => None,
        },
        _ => None,
    }
}

/// An accessibility identifier is opaque. Whitespace is part of its identity.
fn accessibility_identifier(node: &serde_json::Value) -> Option<String> {
    node.get("rawIdentifier").and_then(serde_json::Value::as_str)
        .filter(|value| !value.is_empty()).map(str::to_string)
}

fn non_empty_string(node: &serde_json::Value, key: &str) -> Option<String> {
    node.get(key)
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

/// Element kinds an agent can act on directly. Shared between the tree
/// flattener (row inclusion) and the `/agent/elements` `ax_stats` block
/// (`n_interactive`), so the two can never drift apart.
pub const INTERACTIVE_KINDS: [&str; 12] = [
    "Button",
    "MenuItem",
    "Cell",
    "TextField",
    "SecureTextField",
    "SearchField",
    "Switch",
    "Slider",
    "TextView",
    "PickerWheel",
    "Picker",
    "Stepper",
];

/// A finite number runner emits either natively or as an `NSNumber.stringValue`
/// string (`minValue`/`maxValue` arrive as strings on v9.15.3).
fn runner_number(node: &serde_json::Value, key: &str) -> Option<f64> {
    match node.get(key)? {
        serde_json::Value::Number(value) => value.as_f64(),
        serde_json::Value::String(value) => value.trim().parse::<f64>().ok(),
        _ => None,
    }
    .filter(|value| value.is_finite())
}

/// The node's `UIAccessibilityTraits` names, from runner's comma-separated
/// `traits` string (e.g. `"Button, Selected"`).
fn node_traits(node: &serde_json::Value) -> Vec<String> {
    node.get("traits")
        .and_then(serde_json::Value::as_str)
        .map(|traits| {
            traits
                .split(',')
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// Derive the sparse non-default `perform` affordances for one element.
///
/// Only kinds the daemon can actually drive are listed (a bare `Adjustable`
/// trait on an `Other` row has no reachable runner increment path, so emitting
/// it would advertise an action `perform` must refuse). Universal gestures
/// (tap, longpress/menu, double_tap, swipes) are deliberately NOT listed per
/// row — `perform` still accepts them everywhere.
fn derived_actions(
    kind: &str,
    traits: &[String],
    min: Option<f64>,
    max: Option<f64>,
) -> Option<Vec<String>> {
    let actions: &[&str] = match kind {
        "PickerWheel" | "Slider" => &["increment", "decrement", "adjust"],
        "Stepper" => &["increment", "decrement"],
        "Switch" => &["toggle"],
        // iOS 17+ marks on/off buttons that are not tree-level Switches.
        _ if traits.iter().any(|name| name == "ToggleButton") => &["toggle"],
        // A min/max pair on an otherwise untyped control is Stepper-like.
        _ if min.is_some() && max.is_some() => &["increment", "decrement"],
        _ => return None,
    };
    Some(actions.iter().map(|action| action.to_string()).collect())
}

/// Opt-in extras for [`flatten_tree`], read from the environment once per
/// flatten (mirroring the `snapshot_settings_from_env` opt-in pattern). Both
/// default to off, which keeps the emitted JSON byte-identical.
#[derive(Debug, Clone, Copy, Default)]
struct FlattenOptions {
    /// `IPHONE_USE_ELEMENTS_AFFORDANCES=1`: emit sparse `actions`,
    /// `selected`, `min`, and `max` derived from traits + min/max values.
    affordances: bool,
    /// `IPHONE_USE_ELEMENTS_TRAITS=1`: emit the verbatim `traits` names.
    raw_traits: bool,
}

fn env_flag(name: &str) -> bool {
    std::env::var(name).is_ok_and(|value| value.trim() == "1")
}

fn flatten_options_from_env() -> FlattenOptions {
    FlattenOptions {
        affordances: env_flag("IPHONE_USE_ELEMENTS_AFFORDANCES"),
        raw_traits: env_flag("IPHONE_USE_ELEMENTS_TRAITS"),
    }
}

/// Recursively flatten a runner `/source?format=json` tree, keeping only rows an
/// agent can act on or learn from: anything with a non-empty label, or an
/// interactive type. Order is document order (roughly top-to-bottom).
fn flatten_tree(node: &serde_json::Value, depth: u32, out: &mut Vec<ElementRow>) {
    flatten_tree_with(node, depth, out, flatten_options_from_env());
}

/// The label of a node's single labeled Button child, if there is exactly one.
fn single_labeled_child_button(node: &serde_json::Value) -> Option<String> {
    let children = node.get("children").and_then(|c| c.as_array())?;
    let mut found: Option<String> = None;
    for child in children {
        let is_button = child.get("type").and_then(|t| t.as_str()) == Some("XCUIElementTypeButton");
        if !is_button {
            continue;
        }
        let label = child
            .get("label")
            .and_then(|l| l.as_str())
            .filter(|s| !s.is_empty())
            .or_else(|| child.get("name").and_then(|l| l.as_str()).filter(|s| !s.is_empty()));
        if let Some(label) = label {
            if found.is_some() {
                return None; // two labeled buttons: ambiguous, leave the Cell alone
            }
            found = Some(label.to_string());
        }
    }
    found
}

fn flatten_tree_with(
    node: &serde_json::Value,
    depth: u32,
    out: &mut Vec<ElementRow>,
    options: FlattenOptions,
) {
    let mut ordinal = 0;
    flatten_node(node, depth, out, options, None, &[], &mut ordinal, false, false);
}

/// One node of [`flatten_tree_with`]. `overlay` is the system overlay an
/// ancestor opened (see [`ElementRow::overlay`]); it is inherited through the
/// real tree, not inferred from the flattened rows, because the unlabeled
/// containers that would separate an overlay from the app are not emitted.
#[allow(clippy::too_many_arguments)] // recursive walker: the arguments are its traversal state
fn flatten_node(
    node: &serde_json::Value,
    depth: u32,
    out: &mut Vec<ElementRow>,
    options: FlattenOptions,
    overlay: Option<&'static str>,
    modal_path: &[(usize, &'static str)],
    ordinal: &mut usize,
    web_content: bool,
    browser_chrome: bool,
) {
    let node_ordinal = *ordinal;
    *ordinal += 1;
    // The innermost overlay wins: a notification platter inside the Lock
    // Screen sheet is a `notification`.
    let overlay = node
        .get("rawIdentifier")
        .and_then(serde_json::Value::as_str)
        .and_then(overlay_kind)
        .or(overlay);
    let kind = node
        .get("type")
        .and_then(|t| t.as_str())
        .unwrap_or("")
        .trim_start_matches("XCUIElementType")
        .to_string();
    let web_content=web_content||kind=="WebView";
    let browser_chrome=browser_chrome||matches!(kind.as_str(),"NavigationBar"|"Toolbar");
    let modal_kind = match kind.as_str() {
        "Menu" => Some("Menu"), "MenuItem" => Some("MenuItem"),
        "Alert" => Some("Alert"), "Sheet" => Some("Sheet"), "Popover" => Some("Popover"), _ => None,
    };
    let mut layers = modal_path.to_vec();
    if let Some(kind) = modal_kind { layers.push((node_ordinal,kind)); }
    let mut label = node
        .get("label")
        .and_then(|l| l.as_str())
        .filter(|s| !s.is_empty())
        .or_else(|| node.get("name").and_then(|l| l.as_str()))
        .unwrap_or("")
        .to_string();
    // A WKWebView <select> popup lists its options as unlabeled Cells whose
    // single child Button carries the option text (hardware-verified on a
    // 200-option <select>, #70: `Cell "" → Button "Country 001" → Image
    // "已选择"`). The text was in the tree all along, one row below the Cell —
    // but every consumer keys on the Cell, and an agent reading only Cell
    // rows saw 27 empty labels and gave up. Lift the child's label onto the
    // Cell when it is the Cell's only labeled child, so the row an agent taps
    // is the row that names the option. The child row is still emitted.
    if label.is_empty() && kind == "Cell" {
        if let Some(only) = single_labeled_child_button(node) {
            label = only;
        }
    }
    let mut emitted = None;
    if !label.is_empty() || INTERACTIVE_KINDS.contains(&kind.as_str()) {
        emitted = Some(out.len());
        let r = node.get("rect").cloned().unwrap_or_default();
        let g = |k: &str| r.get(k).and_then(|v| v.as_f64()).unwrap_or(0.0);
        // Current value/state (issue #20). runner reports `value` as a string
        // ("1"/"0" for a Switch), a number (Slider fraction), or a bool —
        // preserve known strings (including empty) internally; the wire stays sparse.
        let value_unavailable = node.get("value").is_some_and(|value|
            matches!(value, serde_json::Value::Array(_) | serde_json::Value::Object(_)));
        let value = node.get("value").and_then(|v| match v {
            serde_json::Value::String(s) => Some(s.clone()),
            serde_json::Value::Number(n) => Some(n.to_string()),
            serde_json::Value::Bool(b) => Some(b.to_string()),
            _ => None,
        });
        // A password field never leaves the daemon with its contents — not
        // even as bullets, whose count is the password's length. Its
        // placeholder (shown while empty) is not secret and stays.
        let placeholder = non_empty_string(node, "placeholderValue");
        let value = if kind == "SecureTextField" {
            value.filter(|value| !value.is_empty()).map(|v| {
                if placeholder.as_deref() == Some(v.as_str()) {
                    v
                } else {
                    SECURE_VALUE_MASK.to_string()
                }
            })
        } else {
            value
        };
        let enabled = runner_bool(node, "isEnabled");
        let visible = runner_bool(node, "isVisible");
        let accessible = runner_bool(node, "isAccessible").filter(|value| *value);
        let focused = runner_bool(node, "isFocused");
        // Affordance extras (both env-gated; the default daemon parses none of
        // this and every field stays None → byte-identical serialized rows).
        let traits = if options.affordances || options.raw_traits {
            node_traits(node)
        } else {
            Vec::new()
        };
        // The runner reports known selection states. Compact rows retain only
        // positive selection: a picked photo or current tab. Read on every tree.
        let selected_attribute = runner_bool(node, "isSelected").filter(|value| *value);
        let (actions, selected, min, max) = if options.affordances {
            let min = runner_number(node, "minValue");
            let max = runner_number(node, "maxValue");
            (
                derived_actions(&kind, &traits, min, max),
                traits.iter().any(|name| name == "Selected").then_some(true),
                min,
                max,
            )
        } else {
            (None, None, None, None)
        };
        let selected = selected_attribute.or(selected);
        let traits = (options.raw_traits && !traits.is_empty()).then_some(traits);
        let value_truncated = (kind != "SecureTextField").then(||runner_bool(node,"value_truncated").filter(|flag|*flag)).flatten();
        out.push(ElementRow {
            modal_path: Some(layers.clone()),
            span: None,
            web_content,
            browser_chrome,
            kind,
            label,
            identifier: accessibility_identifier(node),
            rect: [g("x"), g("y"), g("width"), g("height")],
            depth,
            value_truncated,
            value,
            value_unavailable,
            enabled,
            visible,
            accessible,
            focused,
            placeholder,
            actions,
            selected,
            min,
            max,
            traits,
            overlay: overlay.map(str::to_string),
        });
    }
    if let Some(children) = node.get("children").and_then(|c| c.as_array()) {
        for c in children {
            flatten_node(c, depth + 1, out, options, overlay, &layers, ordinal, web_content, browser_chrome);
        }
    }
    if let Some(row) = emitted {
        out[row].span = Some((node_ordinal, *ordinal));
    }
}

/// What a non-empty password field reads as in every element row.
pub const SECURE_VALUE_MASK: &str = "••••••••";

/// The native runner's keep-awake lease (`POST /wda/keepawake`).
#[derive(Clone)]
pub struct KeepAwakeEndpoint {
    base: String,
    http: reqwest::Client,
    auth: std::sync::Arc<crate::runner_token::TokenSource>,
}

/// What a keep-awake renewal reported about the phone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct KeepAwakeReport {
    pub active: bool,
    pub locked: Option<bool>,
    pub passcode: Option<bool>,
    /// The Auto-Lock setting, when the runner could read it.
    pub auto_lock: Option<crate::lock_readiness::AutoLock>,
}

/// A keep-awake renewal that did not take.
#[derive(Debug)]
pub enum KeepAwakeError {
    /// The runner does not know the route (WebDriverAgent, or a native runner
    /// older than this daemon).
    Unsupported,
    Failed(anyhow::Error),
}

impl KeepAwakeEndpoint {
    /// Keep the phone from auto-locking for `secs` more seconds (0 ends it).
    /// The runner never acts on a locked phone; the deadline lives on the
    /// phone, so a daemon that stops renewing lets Auto-Lock take over again.
    pub async fn renew(&self, secs: u64) -> std::result::Result<KeepAwakeReport, KeepAwakeError> {
        let request = self
            .http
            .post(format!("{}/wda/keepawake", self.base))
            .json(&serde_json::json!({ "secs": secs }))
            .timeout(Duration::from_secs(3));
        let response = crate::runner_token::send(request, &self.auth)
            .await
            .map_err(|error| KeepAwakeError::Failed(anyhow!(error).context("POST /wda/keepawake")))?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Err(KeepAwakeError::Unsupported);
        }
        let value = ensure_runner_success(response, "POST /wda/keepawake")
            .await
            .map_err(KeepAwakeError::Failed)?;
        Ok(parse_keep_awake(&value))
    }

    /// `GET /wda/keepawake`: the same report without touching the lease.
    pub async fn read(&self) -> std::result::Result<KeepAwakeReport, KeepAwakeError> {
        let request = self
            .http
            .get(format!("{}/wda/keepawake", self.base))
            .timeout(Duration::from_secs(3));
        let response = crate::runner_token::send(request, &self.auth)
            .await
            .map_err(|error| {
                KeepAwakeError::Failed(anyhow!(error).context("GET /wda/keepawake"))
            })?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Err(KeepAwakeError::Unsupported);
        }
        let value = ensure_runner_success(response, "GET /wda/keepawake")
            .await
            .map_err(KeepAwakeError::Failed)?;
        Ok(parse_keep_awake(&value))
    }
}

fn parse_keep_awake(value: &serde_json::Value) -> KeepAwakeReport {
    KeepAwakeReport {
        active: value
            .get("active")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false),
        locked: value.get("locked").and_then(serde_json::Value::as_bool),
        passcode: value
            .get("passcodeEnabled")
            .and_then(serde_json::Value::as_bool),
        auto_lock: crate::lock_readiness::AutoLock::from_runner(
            value
                .get("autoLockSecs")
                .and_then(serde_json::Value::as_i64),
            value
                .get("autoLockNever")
                .and_then(serde_json::Value::as_bool),
        ),
    }
}

/// Action-level runner health (see [`RunnerClient::probe_health`]). Distinguishes a
/// runner that merely answers `/status` from one that can actually act.
#[derive(Debug, Clone, Copy)]
pub struct RunnerHealth {
    /// `/status` answered 2xx (runner process + HTTP server alive).
    pub up: bool,
    /// A real UI-test action succeeded — the testmanagerd connection is live.
    /// `up && !actionable` is the "zombie ready" state (locked phone / revoked
    /// automation / wedged tunnel) that `/status` alone cannot see.
    pub actionable: bool,
    /// Device lock state, when it could be read.
    pub locked: Option<bool>,
}

impl RunnerHealth {
    /// Nothing reachable — runner not configured or `/status` down.
    pub fn down() -> Self {
        Self {
            up: false,
            actionable: false,
            locked: None,
        }
    }
}

/// runner answers 404 for W3C "no such alert" / "no such element" conditions;
/// `ensure_runner_success` surfaces that as an HTTP-status error.
pub fn runner_error_is_not_found(error: &anyhow::Error) -> bool {
    format!("{error:#}").contains("404 Not Found")
}

/// What the runner's on-device settle saw (see [`RunnerClient::device_settle`]).
#[derive(Debug, Clone, Copy)]
pub struct DeviceSettle {
    /// The screen stayed unchanged for the quiet window within the budget.
    pub stable: bool,
    /// The last capture's content band was one colour: an app that hides its
    /// screen from capture, whose frames prove nothing about settling.
    pub blank: bool,
    /// Captures compared.
    pub frames: u64,
}

/// Require both HTTP success and a successful W3C `value` envelope.
///
/// runner commonly reports command failures as HTTP 200 with
/// `{"value":{"error":...}}`. Every action that can produce a user-facing ACK
/// must consume and validate the body rather than trusting the status code.
async fn ensure_runner_success(
    response: reqwest::Response,
    operation: &str,
) -> Result<serde_json::Value> {
    let status = response.status();
    if !status.is_success() {
        // `error_for_status` dropped the body, and with it the runner's own
        // reason (issue #257: a refused swipe surfaced only as "400 Bad
        // Request for url (http://no.url.provided.local/)").
        let body = response.text().await.unwrap_or_default();
        return Err(anyhow::Error::new(RunnerHttpError::from_body(
            operation, status, &body,
        )));
    }
    let body = response
        .text()
        .await
        .with_context(|| format!("{operation} response body"))?;
    parse_runner_value(&body, operation)
}

/// The longest runner error message carried into logs and responses.
const RUNNER_MESSAGE_MAX_CHARS: usize = 300;

/// The device runner answered a request with a non-2xx status. Only the W3C
/// error envelope's `error` code and `message` are kept, never the raw body
/// (see [`body_summary`]): the message is the runner's own sentence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunnerHttpError {
    pub operation: String,
    pub status: reqwest::StatusCode,
    pub code: Option<String>,
    pub message: Option<String>,
}

impl RunnerHttpError {
    pub fn from_body(operation: &str, status: reqwest::StatusCode, body: &str) -> Self {
        let value = serde_json::from_str::<serde_json::Value>(body)
            .ok()
            .and_then(|root| root.get("value").cloned());
        let field = |name: &str| {
            value
                .as_ref()
                .and_then(|v| v.get(name))
                .and_then(serde_json::Value::as_str)
                .filter(|s| !s.is_empty())
                .map(|s| {
                    if s.chars().count() > RUNNER_MESSAGE_MAX_CHARS {
                        let cut: String = s.chars().take(RUNNER_MESSAGE_MAX_CHARS).collect();
                        format!("{cut}…")
                    } else {
                        s.to_string()
                    }
                })
        };
        Self {
            operation: operation.to_string(),
            status,
            code: field("error"),
            message: field("message"),
        }
    }

    /// The runner said it refused the request before acting on the phone.
    /// Its `/actions` route checks every touch point against the screen
    /// before it synthesizes anything, and that refusal (HTTP 400, "invalid
    /// argument") ends "nothing was sent". Element actionability refusals
    /// use "invalid element state" with the same explicit no-dispatch suffix.
    /// A 400 alone proves nothing: the
    /// same status can follow touches already played.
    pub fn nothing_sent(&self) -> bool {
        self.status == reqwest::StatusCode::BAD_REQUEST
            && matches!(self.code.as_deref(), Some("invalid argument" | "invalid element state"))
            && self
                .message
                .as_deref()
                .is_some_and(|m| m.trim_end().ends_with("nothing was sent"))
    }

    /// The runner's 409 `foreground_unproven` refusal: it answered, but could
    /// not prove which app is in front, so it returned no tree. That is a
    /// verdict about the screen, not a broken runner (#447, #481).
    pub fn foreground_unproven(&self) -> bool {
        self.status == reqwest::StatusCode::CONFLICT
            && self.code.as_deref() == Some("foreground_unproven")
    }

    /// `runner_error` for a response body.
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "call": self.operation,
            "status": self.status.as_u16(),
            "code": self.code,
            "message": self.message,
        })
    }
}

impl std::fmt::Display for RunnerHttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // "HTTP status 404 Not Found": callers match the status text.
        write!(f, "{} HTTP status {}", self.operation, self.status)?;
        if let Some(code) = &self.code {
            write!(f, ": {code}")?;
        }
        if let Some(message) = &self.message {
            write!(f, ": {message}")?;
        }
        Ok(())
    }
}

impl std::error::Error for RunnerHttpError {}

/// The runner's HTTP error behind `error`, if that is what failed.
pub fn runner_http_error(error: &anyhow::Error) -> Option<&RunnerHttpError> {
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<RunnerHttpError>())
}

/// Errors never quote a runner response: a /source body is the whole screen,
/// including field values. Name its size instead.
fn body_summary(body: &str) -> String {
    format!("{} bytes", body.len())
}

/// Parse a W3C response value while preserving error semantics. runner sometimes
/// returns a JSON error envelope that still has a decodable `value`; treating
/// that object as a successful source tree or `false` lock state is unsafe.
fn parse_runner_value(body: &str, operation: &str) -> Result<serde_json::Value> {
    let root: serde_json::Value = serde_json::from_str(body)
        .with_context(|| format!("{operation} response is not JSON ({})", body_summary(body)))?;
    let value = root
        .get("value")
        .ok_or_else(|| anyhow!("{operation} response has no value ({})", body_summary(body)))?;
    if let Some(code) = value.get("error").and_then(serde_json::Value::as_str) {
        let message = value
            .get("message")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("no message");
        return Err(anyhow!("{operation} failed ({code}): {message}"));
    }
    Ok(value.clone())
}

/// Pull the session id out of a `POST /session` response, accepting both the
/// top-level `sessionId` (older runner) and `value.sessionId` (W3C) placements.
fn parse_session_id(body: &str) -> Result<String> {
    let v: serde_json::Value =
        serde_json::from_str(body).with_context(|| format!("session resp not JSON ({})", body_summary(body)))?;
    if let Some(code) = v
        .get("value")
        .and_then(|value| value.get("error"))
        .and_then(serde_json::Value::as_str)
    {
        let message = v
            .get("value")
            .and_then(|value| value.get("message"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or("no message");
        return Err(anyhow!("POST /session failed ({code}): {message}"));
    }
    if let Some(s) = v.get("sessionId").and_then(|s| s.as_str()) {
        return Ok(s.to_string());
    }
    if let Some(s) = v
        .get("value")
        .and_then(|val| val.get("sessionId"))
        .and_then(|s| s.as_str())
    {
        return Ok(s.to_string());
    }
    Err(anyhow!("no sessionId in runner response ({})", body_summary(body)))
}

/// Pull an element id out of a find/`POST element` response. runner returns it
/// under `value.ELEMENT` (legacy) and the W3C key
/// `element-6066-11e4-a52e-4f735466cecf`; accept either.
fn parse_element_id(body: &str) -> Result<String> {
    const W3C_KEY: &str = "element-6066-11e4-a52e-4f735466cecf";
    let v: serde_json::Value =
        serde_json::from_str(body).with_context(|| format!("element resp not JSON ({})", body_summary(body)))?;
    let val = v.get("value").ok_or_else(|| anyhow!("element resp has no value ({})", body_summary(body)))?;
    for key in ["ELEMENT", W3C_KEY] {
        if let Some(s) = val.get(key).and_then(|s| s.as_str()) {
            return Ok(s.to_string());
        }
    }
    Err(anyhow!("no element id in runner response ({})", body_summary(body)))
}

/// runner refused a force press because the device has no pressure-sensitive
/// touch (no 3D Touch: every iPhone since the XR / 11). runner checks
/// `XCUIDevice.supportsPressureInteraction` and answers 400 before it
/// synthesizes any touch, so nothing reached the screen (issue #90).
#[derive(Debug)]
pub struct ForcePressUnsupported;

impl std::fmt::Display for ForcePressUnsupported {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("runner refused force press: this device has no pressure-sensitive touch")
    }
}

impl std::error::Error for ForcePressUnsupported {}

/// Is this runner error body the "no pressure touch" refusal from
/// `XCUIElement+FBForceTouch.m`? Matched on runner's fixed English message.
fn force_press_refused(body: &str) -> bool {
    body.contains("Force press is not supported on this device")
}

/// The body a force press puts on the wire. runner 9.15.3 rejects `{}` outright,
/// so both fields are always present; an omitted one falls back to runner's own
/// documented default rather than to no field at all.
fn force_touch_body(pressure: Option<f64>, duration_s: Option<f64>) -> serde_json::Value {
    serde_json::json!({
        "pressure": pressure.unwrap_or(1.0),
        "duration": duration_s.unwrap_or(0.5),
    })
}

/// Spotlight's search field, on every runner and in each localized UI.
const SPOTLIGHT_FIELD: &str = "type == 'XCUIElementTypeTextField' AND (label == 'SpotlightSearchField' \
     OR placeholderValue IN {'搜索', 'Search', '検索'})";

/// Every listed app is SpringBoard or Spotlight (and at least one is listed).
fn only_springboard_or_spotlight(bundles: &[String]) -> bool {
    !bundles.is_empty()
        && bundles.iter().all(|b| b == "com.apple.springboard" || b == "com.apple.Spotlight")
}

#[cfg(test)]
mod tests {
    #[test]
    fn browser_provenance_survives_omitted_containers_and_stays_internal() {
        let control=serde_json::json!({"type":"XCUIElementTypeButton","label":"URL","value":"example.com",
            "rect":{"x":20,"y":40,"width":350,"height":44}});
        let tree=serde_json::json!({"type":"XCUIElementTypeApplication","label":"Safari",
            "rect":{"x":0,"y":0,"width":390,"height":844},"children":[
            {"type":"XCUIElementTypeWebView","children":[{"type":"XCUIElementTypeToolbar","children":[control.clone()]}]},
            {"type":"XCUIElementTypeToolbar","children":[control]}]});
        let mut rows=Vec::new();flatten_tree(&tree,0,&mut rows);
        let controls:Vec<_>=rows.iter().filter(|row|row.label=="URL").collect();
        assert_eq!(controls.len(),2);
        assert!(controls[0].web_content&&controls[0].browser_chrome);
        assert!(!controls[1].web_content&&controls[1].browser_chrome);
        assert_eq!(crate::login_web::location(&rows).unwrap().host(),"example.com");
        let wire=serde_json::to_string(&rows).unwrap();
        assert!(!wire.contains("web_content")&&!wire.contains("browser_chrome"));
    }

    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    #[test]
    fn unlabeled_native_menu_items_preserve_unserialized_modal_context() {
        let tree=serde_json::json!({"type":"XCUIElementTypeApplication","label":"Editor","children":[
            {"type":"XCUIElementTypeButton","label":"Page","children":[]},
            {"type":"XCUIElementTypeMenu","children":[
                {"type":"XCUIElementTypeMenuItem","rect":{"x":20,"y":220,"width":80,"height":40},"children":[]}]},
            {"type":"XCUIElementTypeSheet","children":[{"type":"XCUIElementTypeButton","label":"Modal","children":[]}]}]});
        let mut rows=Vec::new();flatten_tree(&tree,0,&mut rows);
        assert_eq!(rows.len(),4,"unlabeled modal containers stay off the wire");
        assert_eq!(rows[2].kind,"MenuItem");assert!(rows[2].label.is_empty());
        assert!(INTERACTIVE_KINDS.contains(&"MenuItem"));
        let menu=rows[2].modal_path.as_ref().unwrap();
        assert_eq!(menu.iter().map(|(_,kind)|*kind).collect::<Vec<_>>(),vec!["Menu","MenuItem"]);
        assert!(rows[1].modal_path.as_ref().unwrap().is_empty());
        assert!(!menu.starts_with(rows[3].modal_path.as_ref().unwrap()));
        let wire=serde_json::to_value(&rows).unwrap();
        let mut without_context=rows.clone();for row in &mut without_context {row.modal_path=None;}
        assert_eq!(wire,serde_json::to_value(without_context).unwrap(),"context must not change tokens or client row fields");
    }

    #[test]
    fn unlabeled_app_root_still_supplies_cached_viewport() {
        let mut client=RunnerClient::new("http://127.0.0.1:9").unwrap();
        client.window_read=Some(((440.0,956.0),std::time::Instant::now()));
        let rows=client.rows_from_tree(&serde_json::json!({"type":"XCUIElementTypeApplication","rect":{"x":0,"y":0,"width":440,"height":956},"children":[{"type":"XCUIElementTypeButton","label":"Done"}]}), false);
        assert!(!rows.iter().any(|row|row.kind=="Application"));
        assert_eq!(client.cached_window_size(),Some((440.0,956.0)));
    }

    #[test]
    fn element_reads_require_explicit_session_capabilities() {
        for capability in [serde_json::json!({}), serde_json::json!({"ipu:elementSubtree": false, "ipu:elementEvidence": false})] {
            let (base, task) = mock_runner(2, move |request| {
                if request.starts_with("POST /session ") {
                    return serde_json::json!({"value":{"sessionId":"S","capabilities":capability}}).to_string();
                }
                assert!(request.starts_with("POST /session/S/appium/settings "), "{request}");
                r#"{"value":null}"#.into()
            });
            let mut client = RunnerClient::new(base).unwrap();
            let subtree = block(client.element_subtree("E", 2, 10)).err().unwrap();
            let evidence = block(client.element_evidence("E", true)).err().unwrap();
            for error in [subtree, evidence] {
                let error = error.downcast_ref::<RunnerHttpError>().unwrap();
                assert_eq!(error.status, reqwest::StatusCode::NOT_IMPLEMENTED);
                assert_eq!(error.code.as_deref(), Some("unsupported operation"));
            }
            task.join().unwrap();
        }
    }

    #[test]
    fn subtree_preserves_provider_coverage_without_screen_cache() {
        for (headers, expected) in [
            ("X-IPU-Truncated: 0\r\nX-IPU-Tree-Complete: 1\r\n", SnapshotCoverage::Complete),
            ("X-IPU-Truncated: 1\r\nX-IPU-Tree-Complete: 1\r\n", SnapshotCoverage::Truncated),
            ("", SnapshotCoverage::Unknown),
        ] {
            let (base, task) = mock_runner(1, move |request| {
                assert!(request.starts_with("GET /session/S/element/E%2Fchild/ipu/subtree?max_depth=3&max_nodes=10 "), "{request}");
                let body = r#"{"value":{"type":"XCUIElementTypeCell","rect":{"x":0,"y":0,"width":20,"height":20},"children":[{"type":"XCUIElementTypeButton","label":"Inside","rect":{"x":1,"y":1,"width":10,"height":10}}]}}"#;
                format!("HTTP/1.1 200 OK\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
            });
            let mut client = RunnerClient::new(base).unwrap();
            client.session = Some("S".into());
            client.element_subtree = true;
            let result = block(client.element_subtree("E/child", 3, 10)).unwrap();
            assert_eq!(result.coverage, expected);
            assert_eq!(result.root["type"], "XCUIElementTypeCell");
            assert!(result.rows.iter().any(|row| row.label == "Inside"));
            assert!(client.last_tree.is_none());
            assert!(client.served_trees.is_empty());
            assert!(client.window.is_none());
            task.join().unwrap();
        }
    }

    #[test]
    fn element_evidence_retains_unknown_and_false() {
        for stability in [false, true] {
            let (base, task) = mock_runner(1, move |request| {
                let expected = if stability { "1" } else { "0" };
                assert!(request.starts_with(&format!("GET /session/S/element/E/ipu/evidence?stability={expected} ")), "{request}");
                r#"{"value":{"enabled":false,"editable":null,"rect":{"x":1,"y":2,"width":3,"height":4},"samples":1}}"#.into()
            });
            let mut client = RunnerClient::new(base).unwrap();
            client.session = Some("S".into()); client.element_evidence = true;
            let result = block(client.element_evidence("E", stability)).unwrap();
            assert_eq!(result.enabled, Some(false));
            assert_eq!(result.editable, None); assert_eq!(result.stable, None);
            assert_eq!(result.samples, 1);
            task.join().unwrap();
        }
    }

    #[test]
    fn element_read_failures_never_retry_or_fetch_source() {
        for subtree in [false, true] {
            let (base, task) = mock_runner(1, move |request| {
                let endpoint = if subtree { "subtree" } else { "evidence" };
                assert!(request.contains(&format!("/element/E/ipu/{endpoint}?")), "{request}");
                http_400(r#"{"value":{"error":"unsupported operation","message":"AX unavailable"}}"#)
            });
            let mut client = RunnerClient::new(base).unwrap();
            client.session = Some("S".into()); client.element_subtree = true; client.element_evidence = true;
            if subtree { assert!(block(client.element_subtree("E", 2, 10)).is_err()); }
            else { assert!(block(client.element_evidence("E", true)).is_err()); }
            task.join().unwrap();
        }
    }

    #[test]
    fn invalid_subtree_limits_do_not_contact_runner() {
        let mut client = RunnerClient::new("http://127.0.0.1:1").unwrap();
        for (depth, count) in [(0,10),(65,10),(2,0),(2,5001)] {
            assert!(block(client.element_subtree("E",depth,count)).is_err());
            assert!(client.session.is_none());
        }
    }

    #[test]
    fn native_actionability_refusal_requires_explicit_no_dispatch_proof() {
        for (status, message, expected) in [
            (400, "element is disabled; nothing was sent", true),
            (400, "element frame is unstable or unavailable; nothing was sent", true),
            (400, "element is not editable; nothing was sent", true),
            (400, "invalid element state after input", false),
            (500, "element is disabled; nothing was sent", false),
        ] {
            let error = RunnerHttpError {
                operation: "POST element/click".into(),
                status: reqwest::StatusCode::from_u16(status).unwrap(),
                code: Some("invalid element state".into()), message: Some(message.into()),
            };
            assert_eq!(error.nothing_sent(), expected, "{error}");
        }
    }

    // Selected target capability failures never authorize an alternate input path.
    #[test]
    fn selected_target_negotiates_capability_and_preserves_literal_request() {
        for supported in [false, true] {
            let (base, task) = mock_runner(if supported { 3 } else { 2 }, move |request| {
                if request.starts_with("POST /session ") {
                    return serde_json::json!({"value":{"sessionId":"S","capabilities":{"ipu:selectedInputTarget":supported}}}).to_string();
                }
                if request.contains("/appium/settings ") { return r#"{"value":null}"#.into(); }
                assert!(request.starts_with("POST /session/S/ipu/element/selected/input-target "), "{request}");
                let body:serde_json::Value=serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap();
                assert_eq!(body,serde_json::json!({"multiline":true}));
                r#"{"value":{"token":"bound-original"}}"#.into()
            });
            let mut client=RunnerClient::new(base).unwrap();
            assert_eq!(block(client.input_target_for_element("selected","new\nline")).unwrap(),supported.then(||"bound-original".to_string()));
            task.join().unwrap();
            client.invalidate_session();assert!(!client.selected_input_target);
        }
    }

    #[test]
    fn selected_target_failure_never_tries_legacy_focusing_or_typing() {
        let (base,task)=mock_runner(1,|request| {
            assert!(request.starts_with("POST /session/S/ipu/element/selected/input-target "),"{request}");
            r#"{"value":{"error":"unknown error","message":"focus outcome unknown"}}"#.into()
        });
        let mut client=RunnerClient::new(base).unwrap();client.session=Some("S".into());client.selected_input_target=true;
        assert!(block(client.input_target_for_element("selected","literal")).is_err());
        task.join().unwrap();
    }

    #[test]
    fn continuation_survives_reads_but_not_mutation_or_session_reset() {
        let scope = crate::input_continuation::Scope {
            owner: "writer".into(),
            epoch: 1,
            privacy_epoch: 0,
            lifecycle_stamp: 256,
        };
        for reset in [false, true] {
            let mut client = RunnerClient::new("http://127.0.0.1:1").unwrap();
            client.session = Some("SESSION".into());
            client.guarded_input = true;
            client.input_continuation = true;
            let first = client
                .save_input_continuation(scope.clone(), "field".into(), "remaining".into(), 6000)
                .unwrap();
            client.mark_post("http://127.0.0.1:1/session/SESSION/elements");
            assert!(client.take_input_continuation(&first, &scope).is_some());
            let next = client
                .save_input_continuation(scope.clone(), "field".into(), "remaining".into(), 6000)
                .unwrap();
            if reset {
                client.invalidate_session();
                client.session = Some("SESSION".into());
            } else {
                client.mark_post("http://127.0.0.1:1/session/SESSION/wda/keys");
            }
            assert!(client.take_input_continuation(&next, &scope).is_none());
        }
    }

    #[test]
    fn value_truncation_survives_flattening_without_password_length_metadata() {
        let source=serde_json::json!({"type":"XCUIElementTypeApplication","label":"Fixture","children":[
            {"type":"XCUIElementTypeTextField","label":"Draft","value":"PREFIX","value_truncated":true},
            {"type":"XCUIElementTypeSecureTextField","label":"Password","value":"secret","value_truncated":true}]});
        let mut rows=Vec::new();flatten_tree(&source,0,&mut rows);
        let field=rows.iter().find(|row|row.kind=="TextField").unwrap();assert_eq!(field.value_truncated,Some(true));
        assert_eq!(serde_json::to_value(field).unwrap()["value_truncated"],true);
        let secure=rows.iter().find(|row|row.kind=="SecureTextField").unwrap();assert_eq!(secure.value_truncated,None);
        assert!(!serde_json::to_value(secure).unwrap().to_string().contains("secret"));
    }

    #[test]
    fn runner_http_errors_keep_the_envelope_reason_and_status_text() {
        let refused = RunnerHttpError::from_body(
            "POST /actions (swipe)",
            reqwest::StatusCode::BAD_REQUEST,
            r#"{"value":{"error":"invalid argument","message":"action point (196, 489) is outside the 852x393 screen; nothing was sent"}}"#,
        );
        assert!(refused.nothing_sent());
        assert_eq!(
            refused.to_string(),
            "POST /actions (swipe) HTTP status 400 Bad Request: invalid argument: action point (196, 489) is outside the 852x393 screen; nothing was sent"
        );
        let other = RunnerHttpError::from_body(
            "POST /actions",
            reqwest::StatusCode::BAD_REQUEST,
            r#"{"value":{"error":"invalid argument","message":"unsupported pointer action 'x'"}}"#,
        );
        assert!(!other.nothing_sent(), "a 400 alone proves nothing");
        let server = RunnerHttpError::from_body(
            "POST /actions",
            reqwest::StatusCode::INTERNAL_SERVER_ERROR,
            r#"{"value":{"error":"invalid argument","message":"x; nothing was sent"}}"#,
        );
        assert!(!server.nothing_sent());
        // A body that is not an envelope is never quoted.
        let raw = RunnerHttpError::from_body(
            "GET /source",
            reqwest::StatusCode::NOT_FOUND,
            "<html>secret screen text</html>",
        );
        assert_eq!(raw.to_string(), "GET /source HTTP status 404 Not Found");
        // The 404 checks read the status text.
        assert!(runner_error_is_not_found(&anyhow::Error::new(raw)));
        let long = RunnerHttpError::from_body(
            "POST /x",
            reqwest::StatusCode::BAD_REQUEST,
            &serde_json::json!({"value":{"message":"m".repeat(1000)}}).to_string(),
        );
        assert_eq!(
            long.message.unwrap().chars().count(),
            RUNNER_MESSAGE_MAX_CHARS + 1
        );
    }

    // Issue #57: a force press with no explicit pressure/duration used to send
    // an empty body, which runner 9.15.3 answers with 400 Bad Request.
    #[test]
    fn force_touch_always_sends_pressure_and_duration() {
        assert_eq!(
            force_touch_body(None, None),
            serde_json::json!({"pressure": 1.0, "duration": 0.5})
        );
        assert_eq!(
            force_touch_body(Some(2.5), None),
            serde_json::json!({"pressure": 2.5, "duration": 0.5})
        );
        assert_eq!(
            force_touch_body(None, Some(1.25)),
            serde_json::json!({"pressure": 1.0, "duration": 1.25})
        );
    }

    #[test]
    fn force_touch_request_body_is_never_empty() {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let recorder = std::sync::Arc::clone(&seen);
        let (base, task) = mock_runner(3, move |request| {
            if request.starts_with("POST /session ") {
                return r#"{"sessionId":"S-1","value":{}}"#.to_string();
            }
            if request.contains("/appium/settings") {
                return r#"{"value":null}"#.to_string();
            }
            if request.contains("forceTouch") {
                let body = request.split("\r\n\r\n").nth(1).unwrap_or("").to_string();
                *recorder.lock().unwrap() = body;
            }
            r#"{"value":null}"#.to_string()
        });
        let mut client = RunnerClient::new(base).unwrap();
        block(client.force_touch_element("42", None, None)).unwrap();
        task.join().unwrap();
        let body = seen.lock().unwrap().clone();
        assert!(
            body.contains("\"pressure\":1.0") && body.contains("\"duration\":0.5"),
            "force press must carry explicit parameters, got: {body}"
        );
    }

    /// runner 9.15.3's answer to a force press on an iPhone without 3D Touch,
    /// captured verbatim from an iPhone 17 Pro Max on iOS 27.0 (issue #90).
    pub(crate) const FORCE_PRESS_UNSUPPORTED_BODY: &str = r#"{
  "value" : {
    "error" : "invalid element state",
    "message" : "Error Domain=com.facebook.WebDriverAgent Code=1 \"Force press is not supported on this device\" UserInfo={NSLocalizedDescription=Force press is not supported on this device}",
    "traceback" : ""
  },
  "sessionId" : "6F9B166A-6336-42B4-94F6-5E301C9FC79A"
}"#;

    pub(crate) fn http_400(body: &str) -> String {
        format!(
            "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    // Issue #90: the 400 runner sends when the device has no pressure touch is a
    // refusal before any touch, and must come back as a typed error the
    // router can map to "not sent", not as an opaque transport failure.
    #[test]
    fn force_press_refusal_is_a_typed_error() {
        let (base, task) = mock_runner(3, |request| {
            if request.starts_with("POST /session ") {
                return r#"{"sessionId":"S-1","value":{}}"#.to_string();
            }
            if request.contains("/appium/settings") {
                return r#"{"value":null}"#.to_string();
            }
            http_400(FORCE_PRESS_UNSUPPORTED_BODY)
        });
        let mut client = RunnerClient::new(base).unwrap();
        let error = block(client.force_touch_element("42", None, None)).unwrap_err();
        task.join().unwrap();
        assert!(
            error.is::<ForcePressUnsupported>(),
            "expected ForcePressUnsupported, got: {error:#}"
        );
    }

    // Any other 4xx keeps runner's body in the message, and a 404 still reads as
    // a missing element to the router's `404 Not Found` check.
    #[test]
    fn other_gesture_client_errors_keep_status_and_body() {
        let (base, task) = mock_runner(3, |request| {
            if request.starts_with("POST /session ") {
                return r#"{"sessionId":"S-1","value":{}}"#.to_string();
            }
            if request.contains("/appium/settings") {
                return r#"{"value":null}"#.to_string();
            }
            let body = r#"{"value":{"error":"no such element","message":"gone"}}"#;
            format!(
                "HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
        });
        let mut client = RunnerClient::new(base).unwrap();
        let error = block(client.force_touch_element("42", None, None)).unwrap_err();
        task.join().unwrap();
        let text = format!("{error:#}");
        assert!(!error.is::<ForcePressUnsupported>());
        assert!(text.contains("404 Not Found") && text.contains("no such element"), "{text}");
    }

    #[test]
    fn touch_move_duration_is_bounded() {
        assert_eq!(bounded_move_duration_ms(0), 80);
        assert_eq!(bounded_move_duration_ms(80), 80);
        assert_eq!(bounded_move_duration_ms(450), 450);
        assert_eq!(bounded_move_duration_ms(2_000), 2_000);
        assert_eq!(bounded_move_duration_ms(u64::MAX), 2_000);
    }

    #[test]
    fn volume_scope_revoked_before_setup_does_not_contact_runner() {
        let mut client = RunnerClient::new("http://127.0.0.1:1").unwrap();
        block(async {
            assert_eq!(client.request_volume_button(VolumeButton::Up, &|| false).await.unwrap(),
                VolumeButtonOutcome::ScopeChanged);
        });
    }

    #[test]
    fn volume_scope_revoked_during_setup_never_posts_a_button() {
        use std::sync::{Arc, atomic::{AtomicBool, Ordering}};
        let allowed = Arc::new(AtomicBool::new(true));
        let revoked = allowed.clone();
        let (base, task) = mock_runner(2, move |request| {
            if request.starts_with("POST /session ") {
                revoked.store(false, Ordering::SeqCst);
                r#"{"value":{"sessionId":"S","capabilities":{"ipu:volumeButtons":true}}}"#.into()
            } else {
                assert!(request.contains("/appium/settings "), "button dispatched after revocation");
                r#"{"value":null}"#.into()
            }
        });
        let mut client = RunnerClient::new(base).unwrap();
        block(async {
            assert_eq!(client.request_volume_button(VolumeButton::Down,
                &|| allowed.load(Ordering::SeqCst)).await.unwrap(), VolumeButtonOutcome::ScopeChanged);
        });
        task.join().unwrap();
    }

    #[test]
    fn volume_buttons_require_an_explicit_current_session_capability() {
        for capabilities in [
            serde_json::json!({}),
            serde_json::json!({"ipu:volumeButtons": false}),
            serde_json::json!({"ipu:volumeButtons": "true"}),
        ] {
            let (base, task) = mock_runner(2, move |request| {
                if request.starts_with("POST /session ") {
                    serde_json::json!({"value":{"sessionId":"S","capabilities":capabilities}})
                        .to_string()
                } else {
                    assert!(
                        request.contains("/appium/settings "),
                        "unsupported button was dispatched: {request}"
                    );
                    r#"{"value":null}"#.into()
                }
            });
            let mut client = RunnerClient::new(base).unwrap();
            // A previously capable session must not leak into a new one.
            client.volume_buttons = true;
            client.invalidate_session();
            block(async {
                assert_eq!(client.request_volume_button(VolumeButton::Up, &|| true).await.unwrap(), VolumeButtonOutcome::Unsupported);
            });
            task.join().unwrap();
        }
    }

    #[test]
    fn volume_buttons_send_exactly_one_native_request_each() {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let observed = seen.clone();
        let (base, task) = mock_runner(4, move |request| {
            if request.starts_with("POST /session ") {
                return r#"{"value":{"sessionId":"S","capabilities":{"ipu:volumeButtons":true}}}"#
                    .into();
            }
            if !request.contains("/appium/settings ") {
                assert!(request.starts_with("POST /session/S/wda/pressButton "));
                let body: serde_json::Value =
                    serde_json::from_str(request.split("\r\n\r\n").nth(1).unwrap()).unwrap();
                observed
                    .lock()
                    .unwrap()
                    .push(body["name"].as_str().unwrap().to_string());
            }
            r#"{"value":null}"#.into()
        });
        let mut client = RunnerClient::new(base).unwrap();
        block(async {
            assert_eq!(client.request_volume_button(VolumeButton::Up, &|| true).await.unwrap(), VolumeButtonOutcome::Requested);
            assert_eq!(client.request_volume_button(VolumeButton::Down, &|| true).await.unwrap(), VolumeButtonOutcome::Requested);
        });
        task.join().unwrap();
        assert_eq!(*seen.lock().unwrap(), ["volumeUp", "volumeDown"]);
    }

    #[test]
    fn volume_button_lost_ack_does_not_trigger_a_fallback_or_replay() {
        let (base, task) = mock_runner(1, |request| {
            assert!(request.starts_with("POST /session/S/wda/pressButton "));
            "HTTP/1.1 200 OK\r\nContent-Length: 20\r\nConnection: close\r\n\r\n".into()
        });
        let mut client = RunnerClient::new(base).unwrap();
        client.session = Some("S".into());
        client.volume_buttons = true;
        block(async {
            assert!(client
                .request_volume_button(VolumeButton::Up, &|| true)
                .await
                .is_err());
        });
        task.join().unwrap();
    }

    fn mock_runner(
        requests: usize,
        responder: impl Fn(&str) -> String + Send + 'static,
    ) -> (String, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let task = std::thread::spawn(move || {
            for _ in 0..requests {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = [0_u8; 8_192];
                let read = stream.read(&mut request).unwrap();
                let request = String::from_utf8_lossy(&request[..read]);
                let body = responder(&request);
                // A responder that returns a full HTTP response (status line
                // first) is sent verbatim, so a test can script a non-200.
                let response = if body.starts_with("HTTP/1.1 ") {
                    body
                } else {
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                };
                // A client that timed out on this request has already hung
                // up; the mock must not panic on that EPIPE.
                let _ = stream.write_all(response.as_bytes());
            }
        });
        (format!("http://{address}"), task)
    }

    /// A runner that signs-checks like the real one (RunnerAuth): every
    /// request must carry a valid signature over its method, target and body,
    /// and each nonce works once; anything else is a 401 and does nothing.
    /// Returns the base URL, the count of requests it acted on, and its thread.
    fn signing_runner(
        token: &str,
        requests: usize,
    ) -> (
        String,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
        std::thread::JoinHandle<()>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let acted = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = std::sync::Arc::clone(&acted);
        let token = token.to_string();
        let task = std::thread::spawn(move || {
            let mut seen = std::collections::HashSet::new();
            for _ in 0..requests {
                let (mut stream, _) = listener.accept().unwrap();
                let mut raw = Vec::new();
                let mut chunk = [0_u8; 8_192];
                let (head, body) = loop {
                    let read = stream.read(&mut chunk).unwrap_or(0);
                    if read == 0 {
                        break (String::new(), Vec::new());
                    }
                    raw.extend_from_slice(&chunk[..read]);
                    let Some(end) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
                        continue;
                    };
                    let head = String::from_utf8_lossy(&raw[..end]).to_string();
                    let length = head
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                        })
                        .unwrap_or(0);
                    if raw.len() >= end + 4 + length {
                        break (head, raw[end + 4..end + 4 + length].to_vec());
                    }
                };
                let mut line = head.lines().next().unwrap_or_default().split(' ');
                let (method, target) = (
                    line.next().unwrap_or_default(),
                    line.next().unwrap_or_default(),
                );
                let authorization = head.lines().find_map(|l| {
                    l.split_once(':')
                        .filter(|(name, _)| name.eq_ignore_ascii_case("authorization"))
                        .map(|(_, value)| value.trim().to_string())
                });
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_secs() as i64;
                let verdict = core::runner_auth::verify(
                    &token,
                    method,
                    target,
                    &body,
                    authorization.as_deref(),
                    now,
                )
                .ok()
                .filter(|credentials| seen.insert(credentials.nonce.clone()));
                let response = match verdict {
                    Some(_) => {
                        counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        let body = r#"{"value":{"ready":true}}"#;
                        format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
                    }
                    None => {
                        let body = r#"{"value":{"error":"unauthorized","message":"authorization required"}}"#;
                        format!("HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
                    }
                };
                let _ = stream.write_all(response.as_bytes());
            }
        });
        (format!("http://{address}"), acted, task)
    }

    #[test]
    fn a_signing_runner_refuses_unsigned_and_foreign_requests_and_accepts_ours() {
        let dir = tempfile::tempdir().unwrap();
        let token = crate::runner_token::rotate(dir.path()).unwrap();
        let (base, acted, task) = signing_runner(&token, 7);

        // No token (an unconfigured client): refused, nothing done.
        let unsigned = RunnerClient::new(base.clone())
            .unwrap()
            .with_runner_auth(crate::runner_token::TokenSource::none());
        assert!(!block(unsigned.is_up()));
        // Another launch's token: refused.
        let other = tempfile::tempdir().unwrap();
        crate::runner_token::rotate(other.path()).unwrap();
        let stale = RunnerClient::new(base.clone())
            .unwrap()
            .with_runner_auth(crate::runner_token::TokenSource::at(other.path()));
        assert!(!block(stale.is_up()));
        assert_eq!(acted.load(std::sync::atomic::Ordering::SeqCst), 0);

        // This launch's token: GET and a POST with a body both verify, and so
        // does the keep-awake lease (its own request path).
        let mut ours = RunnerClient::new(base.clone())
            .unwrap()
            .with_runner_auth(crate::runner_token::TokenSource::at(dir.path()));
        assert!(block(ours.is_up()));
        block(ours.unlock()).unwrap();
        assert!(block(ours.keep_awake_endpoint().renew(30)).is_ok());

        // A captured request replayed byte for byte is refused.
        let replay = {
            let target = "/status";
            let value = core::runner_auth::authorization(&token, "GET", target, b"");
            let mut stream =
                std::net::TcpStream::connect(base.trim_start_matches("http://")).unwrap();
            let request =
                format!("GET {target} HTTP/1.1\r\nHost: x\r\nAuthorization: {value}\r\n\r\n");
            stream.write_all(request.as_bytes()).unwrap();
            let mut first = String::new();
            let _ = stream.read_to_string(&mut first);
            assert!(first.starts_with("HTTP/1.1 200"), "{first}");
            request
        };
        let mut stream = std::net::TcpStream::connect(base.trim_start_matches("http://")).unwrap();
        stream.write_all(replay.as_bytes()).unwrap();
        let mut second = String::new();
        let _ = stream.read_to_string(&mut second);
        assert!(second.starts_with("HTTP/1.1 401"), "{second}");
        task.join().unwrap();
        assert_eq!(acted.load(std::sync::atomic::Ordering::SeqCst), 4);
    }

    fn block<F: std::future::Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(future)
    }

    #[test]
    fn only_a_lingering_spotlight_earns_more_time() {
        let v = |b: &[&str]| b.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(only_springboard_or_spotlight(&v(&["com.apple.Spotlight"])));
        assert!(only_springboard_or_spotlight(&v(&["com.apple.Spotlight", "com.apple.springboard"])));
        assert!(!only_springboard_or_spotlight(&v(&["com.apple.shortcuts", "com.apple.springboard"])));
        assert!(!only_springboard_or_spotlight(&v(&[])));
    }

    #[test]
    fn active_bundles_lists_every_active_app_in_order() {
        // Hardware shape while SpringBoard shows a banner over Shortcuts.
        let (base, server) = mock_runner(1, |request| {
            assert!(request.contains("/wda/apps/list"), "unexpected: {request}");
            r#"{"value":[{"pid":11146,"bundleId":"com.apple.shortcuts"},{"pid":37,"bundleId":"com.apple.springboard"}],"sessionId":"SESSION"}"#.to_string()
        });
        let mut client = RunnerClient::new(base).unwrap();
        client.session = Some("SESSION".to_string());
        let active = block(client.active_bundles()).unwrap();
        assert_eq!(active, ["com.apple.shortcuts", "com.apple.springboard"]);
        server.join().unwrap();
    }

    #[test]
    fn a_tree_read_refreshes_the_window_size_without_asking_runner() {
        // Only the two source reads (probe + full). A GET /window/size would
        // hang the test.
        let (base, server) = mock_runner(2, |request| {
            assert!(request.contains("/source"), "unexpected: {request}");
            r#"{"value":{"type":"XCUIElementTypeApplication","rect":{"x":0,"y":0,"width":440,"height":956},"children":[]}}"#.to_string()
        });
        let mut client = RunnerClient::new(base).unwrap();
        client.full_visibility = true; // these cases test the size probe
        client.session = Some("SESSION".to_string());
        // The runner already said 440×956; a tree that agrees keeps it.
        client.window_read = Some(((440.0, 956.0), std::time::Instant::now()));
        block(async {
            client.elements().await.unwrap();
            assert_eq!(client.window_size().await.unwrap(), (440.0, 956.0));
        });
        server.join().unwrap();
    }

    /// #520: iOS 15 reports a landscape app's Application frame in portrait
    /// (375×812) while the runner's oriented screen is 812×375. The tree
    /// frame must not become the size normalized taps are mapped against.
    #[test]
    fn a_tree_frame_that_disagrees_with_the_runner_is_not_the_window_size() {
        let (base, server) = mock_runner(4, |request| {
            if request.contains("/window/size") {
                return r#"{"value":{"width":812,"height":375}}"#.to_string();
            }
            assert!(request.contains("/source"), "unexpected: {request}");
            r#"{"value":{"type":"XCUIElementTypeApplication","rect":{"x":0,"y":0,"width":375,"height":812},"children":[]}}"#.to_string()
        });
        let mut client = RunnerClient::new(base).unwrap();
        client.full_visibility = true;
        client.session = Some("SESSION".to_string());
        block(async {
            assert_eq!(client.window_size().await.unwrap(), (812.0, 375.0));
            client.elements().await.unwrap();
            assert!(client.window.is_none(), "portrait tree frame must not seed the gesture size");
            assert_eq!(client.cached_window_size(), Some((812.0, 375.0)), "reads prefer the runner's answer");
            // Asks the runner again (the 4th request) and maps in landscape.
            let (sw, sh) = client.window_size().await.unwrap();
            assert_eq!((sw, sh), (812.0, 375.0));
            assert_eq!((0.72 * sw, 0.88 * sh), (0.72 * 812.0, 330.0));
        });
        server.join().unwrap();
    }

    /// Without any runner answer yet, a tree frame is not trusted either.
    #[test]
    fn a_tree_frame_alone_does_not_seed_the_window_size() {
        let mut client = RunnerClient::new("http://127.0.0.1:9").unwrap();
        client.rows_from_tree(&serde_json::json!({"type":"XCUIElementTypeApplication","rect":{"x":0,"y":0,"width":375,"height":812},"children":[]}), false);
        assert!(client.window.is_none());
        // Reads (bounded elements, activity records) still get the tree's frame.
        assert_eq!(client.cached_window_size(), Some((375.0, 812.0)));
    }

    /// Reads report a size without a round trip: the runner's oriented answer
    /// when one is fresh, else the tree's own frame (no session needed).
    #[test]
    fn a_read_reports_the_runner_size_first_and_the_tree_frame_otherwise() {
        let mut client = RunnerClient::new("http://127.0.0.1:9").unwrap();
        let portrait = serde_json::json!({"type":"XCUIElementTypeApplication","rect":{"x":0,"y":0,"width":375,"height":812},"children":[]});
        client.rows_from_tree(&portrait, false);
        assert_eq!(block(client.screen_size_for_read()).unwrap(), (375.0, 812.0));
        client.window_read = Some(((812.0, 375.0), std::time::Instant::now()));
        client.rows_from_tree(&portrait, false);
        assert_eq!(block(client.screen_size_for_read()).unwrap(), (812.0, 375.0));
    }

    /// Launching or switching apps may change orientation: forget the size.
    #[test]
    fn an_app_switch_forgets_the_window_size() {
        let mut client = RunnerClient::new("http://127.0.0.1:9").unwrap();
        let read = ((375.0, 812.0), std::time::Instant::now());
        client.window = Some(read);
        client.window_read = Some(read);
        client.mark_post("http://127.0.0.1:9/session/S/wda/apps/launch");
        assert!(client.window.is_none());
        assert!(client.window_read.is_none());
        client.window = Some(read);
        client.window_read = Some(read);
        client.mark_post("http://127.0.0.1:9/session/S/actions");
        assert_eq!(client.window.map(|(size, _)| size), Some((375.0, 812.0)), "a tap keeps it");
    }

    fn tree_with_cells(cells: usize, off_screen_label: &str) -> String {
        let mut children: Vec<serde_json::Value> = (0..cells)
            .map(|index| {
                serde_json::json!({"type":"XCUIElementTypeCell","label":format!("chat {index}"),
                    "rect":{"x":0,"y":100,"width":440,"height":60}})
            })
            .collect();
        children.push(serde_json::json!({"type":"XCUIElementTypeCell","label":off_screen_label,
            "rect":{"x":0,"y":38_000,"width":440,"height":60}}));
        serde_json::json!({"value":{"type":"XCUIElementTypeApplication","label":"WeChat",
            "rect":{"x":0,"y":0,"width":440,"height":956},"children":children}})
        .to_string()
    }

    #[test]
    fn a_small_tree_is_read_again_with_visibility() {
        let (base, server) = mock_runner(2, |request| {
            if request.starts_with("GET /source?format=json&excluded_attributes=visible,accessible&alert_scan=1 ") {
                tree_with_cells(3, "far")
            } else {
                // A fresh client has no "no alert" answer yet: the read asks
                // the runner for one beside the tree.
                assert!(request.starts_with("GET /source?format=json&alert_scan=1 "), "{request}");
                r#"{"value":{"type":"XCUIElementTypeApplication","rect":{"x":0,"y":0,"width":440,"height":956},
                   "children":[{"type":"XCUIElementTypeButton","label":"behind","isVisible":"0",
                   "rect":{"x":0,"y":100,"width":40,"height":40}}]}}"#
                    .to_string()
            }
        });
        let mut client = RunnerClient::new(base).unwrap();
        client.full_visibility = true; // these cases test the size probe
        let rows = block(client.elements()).unwrap();
        server.join().unwrap();
        // runner's own occlusion answer survives for a normal screen.
        let behind = rows.iter().find(|row| row.label == "behind").unwrap();
        assert_eq!(behind.visible, Some(false));
        assert!(rows.iter().all(|row| row.label != "far"), "the probe tree must not be used");
    }

    #[test]
    fn a_huge_tree_is_never_read_with_visibility() {
        // Hardware: WeChat's chat list, 3450 nodes; with isVisible the read
        // outlived the runner. One request only — a second would hang.
        let (base, server) = mock_runner(1, |request| {
            assert!(
                request.starts_with("GET /source?format=json&excluded_attributes=visible,accessible&alert_scan=1 "),
                "{request}"
            );
            tree_with_cells(1_200, "scrolled away")
        });
        let mut client = RunnerClient::new(base).unwrap();
        client.full_visibility = true; // these cases test the size probe
        let rows = block(client.elements()).unwrap();
        server.join().unwrap();
        let far = rows.iter().find(|row| row.label == "scrolled away").unwrap();
        assert_eq!(far.visible, Some(false));
        let near = rows.iter().find(|row| row.label == "chat 0").unwrap();
        assert_eq!(near.visible, None);
    }

    #[test]
    fn by_default_a_tree_is_read_once_without_visibility_and_clipped_by_geometry() {
        let (base, server) = mock_runner(1, |request| {
            assert!(
                request
                    .starts_with("GET /source?format=json&excluded_attributes=visible,accessible&alert_scan=1 "),
                "{request}"
            );
            r#"{"value":{"type":"XCUIElementTypeApplication","label":"设置","rect":{"x":0,"y":0,"width":440,"height":956},
               "children":[{"type":"XCUIElementTypeTable","rect":{"x":0,"y":100,"width":440,"height":600},
                 "children":[
                   {"type":"XCUIElementTypeCell","label":"通用","rect":{"x":0,"y":120,"width":440,"height":50}},
                   {"type":"XCUIElementTypeCell","label":"滚出列表","rect":{"x":0,"y":800,"width":440,"height":50}}]},
                 {"type":"XCUIElementTypeButton","label":"屏幕外","rect":{"x":0,"y":2000,"width":40,"height":40}}]}}"#
                .to_string()
        });
        let mut client = RunnerClient::new(base).unwrap();
        client.full_visibility = false;
        let rows = block(client.elements()).unwrap();
        server.join().unwrap();
        let visible = |label: &str| rows.iter().find(|row| row.label == label).unwrap().visible;
        assert_eq!(visible("通用"), None, "inside its list and the screen");
        assert_eq!(
            visible("滚出列表"),
            Some(false),
            "on screen but scrolled out of its list"
        );
        assert_eq!(visible("屏幕外"), Some(false), "outside the screen");
        assert!(client.visibility_is_geometric());
    }

    #[test]
    fn the_read_mode_only_switches_back_well_below_the_limit() {
        assert!(!keep_lite_source(1_000, 1_000, false));
        assert!(keep_lite_source(1_001, 1_000, false));
        // Once lite, a screen hovering just under the limit stays lite...
        assert!(keep_lite_source(950, 1_000, true));
        assert!(keep_lite_source(800, 1_000, true));
        // ...until it is clearly smaller.
        assert!(!keep_lite_source(799, 1_000, true));
        assert!(!keep_lite_source(950, 1_000, false));
    }

    #[test]
    fn a_huge_tree_keeps_the_next_read_lite_until_it_shrinks() {
        // 1200 nodes, then 900 (inside the band: still lite, probe only),
        // then 500 (clearly smaller: probe + full read).
        let probes = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = probes.clone();
        let (base, server) = mock_runner(4, move |request| {
            if !request.contains("excluded_attributes=visible") {
                return tree_with_cells(10, "far");
            }
            match seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
                0 => tree_with_cells(1_200, "far"),
                1 => tree_with_cells(900, "far"),
                _ => tree_with_cells(500, "far"),
            }
        });
        let mut client = RunnerClient::new(base).unwrap();
        client.full_visibility = true; // these cases test the size probe
        block(async {
            client.elements().await.unwrap();
            assert!(client.visibility_is_geometric());
            client.elements().await.unwrap();
            assert!(client.visibility_is_geometric(), "900 nodes stays lite once lite");
            client.elements().await.unwrap();
            assert!(!client.visibility_is_geometric());
        });
        server.join().unwrap();
        assert_eq!(probes.load(std::sync::atomic::Ordering::SeqCst), 3);
    }

    #[test]
    fn a_small_tree_is_reread_without_a_probe_until_something_is_sent() {
        // read: probe + full · read again: full only · tap · read: probe + full.
        let order = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = order.clone();
        let (base, server) = mock_runner(6, move |request| {
            let what = if request.contains("excluded_attributes=visible") {
                "probe"
            } else if request.contains("/source") {
                "full"
            } else {
                "post"
            };
            seen.lock().unwrap().push(what);
            if what == "post" {
                r#"{"value":null}"#.to_string()
            } else {
                tree_with_cells(3, "far")
            }
        });
        let mut client = RunnerClient::new(base).unwrap();
        client.full_visibility = true; // these cases test the size probe
        client.session = Some("SESSION".to_string());
        block(async {
            client.elements().await.unwrap();
            client.elements().await.unwrap();
            client.tap_point(10.0, 10.0).await.unwrap();
            client.elements().await.unwrap();
        });
        server.join().unwrap();
        assert_eq!(
            *order.lock().unwrap(),
            ["probe", "full", "full", "post", "probe", "full"]
        );
    }

    fn app_tree(app: &str, cells: usize) -> serde_json::Value {
        let children: Vec<serde_json::Value> = (0..cells)
            .map(|_| serde_json::json!({"type":"XCUIElementTypeCell"}))
            .collect();
        serde_json::json!({"type":"XCUIElementTypeApplication","label":app,"children":children})
    }

    #[test]
    fn the_probe_runs_only_where_a_huge_tree_is_plausible() {
        let mut memory = ProbeMemory::default();
        assert!(memory.should_probe(1_000, false, false), "nothing known yet");
        for _ in 0..PROBE_WARMUP_READS {
            assert!(memory.should_probe(1_000, false, false), "warm-up");
            memory.record(&app_tree("Calculator", 40), 1_000);
        }
        // A measured small app after input: straight to the full read.
        assert!(!memory.should_probe(1_000, false, false));
        // Near the limit: probe.
        memory.record(&app_tree("Calculator", 850), 1_000);
        assert!(memory.should_probe(1_000, false, false));
        memory.record(&app_tree("Calculator", 40), 1_000);
        // An app that was ever huge keeps probing, even on its small screens.
        memory.record(&app_tree("微信", 3_400), 1_000);
        for _ in 0..10 {
            memory.record(&app_tree("微信", 70), 1_000);
        }
        assert!(memory.should_probe(1_000, false, false));
        // Nothing sent since a small tree: never, whatever the app.
        assert!(!memory.should_probe(1_000, true, false));
        // Lite mode always probes; hysteresis decides when to leave it.
        assert!(memory.should_probe(1_000, true, true));
    }

    #[test]
    fn an_app_switch_probes_unless_the_frontmost_app_is_known_small() {
        // A switch to an app runner cannot name, or a bundle never read: probe.
        let mut memory = ProbeMemory {
            app_switched: true,
            ..ProbeMemory::default()
        };
        assert!(memory.should_probe(1_000, false, false));
        memory.switched_bundle = Some("com.apple.calculator".into());
        assert!(memory.should_probe(1_000, false, false));
        memory.record(&app_tree("Calculator", 40), 1_000);
        for _ in 1..PROBE_WARMUP_READS {
            memory.record(&app_tree("Calculator", 40), 1_000);
        }
        // Away and back: the warm-up does not restart on re-entry, and the
        // bundle is known small, so the first read after the launch is full.
        memory.record(&app_tree("主屏幕", 120), 1_000);
        memory.app_switched = true;
        memory.switched_bundle = Some("com.apple.calculator".into());
        assert!(!memory.should_probe(1_000, false, false));
        // A heavy app stays probed after a switch.
        memory.app_switched = true;
        memory.switched_bundle = Some("com.tencent.xin".into());
        memory.record(&app_tree("微信", 3_400), 1_000);
        memory.record(&app_tree("主屏幕", 120), 1_000);
        memory.app_switched = true;
        memory.switched_bundle = Some("com.tencent.xin".into());
        assert!(memory.should_probe(1_000, false, false));
    }

    #[test]
    fn an_app_switch_post_marks_the_next_read_for_a_probe() {
        let mut client = RunnerClient::new("http://127.0.0.1:9").unwrap();
        let _ = client.post_req("http://127.0.0.1:9/session/S/actions".to_string());
        assert!(!client.probe.app_switched);
        let _ = client.post_req("http://127.0.0.1:9/session/S/wda/apps/launch".to_string());
        assert!(client.probe.app_switched);
    }

    #[test]
    fn rows_without_area_or_outside_the_root_are_not_visible() {
        let tree = serde_json::json!({"rect":{"x":0,"y":0,"width":440,"height":956}});
        let row = |rect: [f64; 4]| ElementRow { rect, ..Default::default() };
        let mut rows = vec![
            row([0.0, 900.0, 440.0, 100.0]),  // straddles the bottom edge
            row([0.0, 956.0, 440.0, 60.0]),   // starts right below
            row([-60.0, 10.0, 60.0, 60.0]),   // ends right at the left edge
            row([10.0, 10.0, 0.0, 30.0]),     // no width
        ];
        mark_rows_outside_root(&tree, &mut rows);
        let visible: Vec<_> = rows.iter().map(|row| row.visible).collect();
        assert_eq!(visible, [None, Some(false), Some(false), Some(false)]);
    }

    #[test]
    fn a_no_alert_answer_is_reused_until_something_is_sent() {
        let (base, server) = mock_runner(3, |request| {
            if request.contains("/alert/text") {
                "HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nContent-Length: 37\r\nConnection: close\r\n\r\n{\"value\":{\"error\":\"no such alert\"}}  ".to_string()
            } else {
                r#"{"value":null}"#.to_string()
            }
        });
        let mut client = RunnerClient::new(base).unwrap();
        client.session = Some("SESSION".to_string());
        block(async {
            assert!(client.alert_summary().await.unwrap().is_none()); // asks (1)
            assert!(client.alert_summary().await.unwrap().is_none()); // reused
            client.tap_point(10.0, 10.0).await.unwrap(); // POST (2)
            assert!(client.alert_summary().await.unwrap().is_none()); // asks again (3)
        });
        server.join().unwrap();
    }

    #[test]
    fn session_id_top_level() {
        let body = r#"{"sessionId":"ABC-123","value":{"capabilities":{}}}"#;
        assert_eq!(parse_session_id(body).unwrap(), "ABC-123");
    }

    #[test]
    fn session_id_w3c_nested() {
        let body = r#"{"value":{"sessionId":"XYZ-9","capabilities":{}}}"#;
        assert_eq!(parse_session_id(body).unwrap(), "XYZ-9");
    }

    #[test]
    fn session_id_missing_errs() {
        assert!(parse_session_id(r#"{"value":{}}"#).is_err());
    }

    #[test]
    fn session_id_rejects_w3c_error_envelope() {
        let error = parse_session_id(
            r#"{"value":{"error":"session not created","message":"automation unavailable"}}"#,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("session not created"), "{error}");
        assert!(error.contains("automation unavailable"), "{error}");
    }

    #[test]
    fn element_id_legacy_key() {
        let body = r#"{"value":{"ELEMENT":"E1","element-6066-11e4-a52e-4f735466cecf":"E1"}}"#;
        assert_eq!(parse_element_id(body).unwrap(), "E1");
    }

    #[test]
    fn element_id_w3c_only() {
        let body = r#"{"value":{"element-6066-11e4-a52e-4f735466cecf":"W3"}}"#;
        assert_eq!(parse_element_id(body).unwrap(), "W3");
    }

    #[test]
    fn element_id_not_found_errs() {
        // A W3C "no such element" error payload has no element key.
        let body = r#"{"value":{"error":"no such element","message":"unable to find"}}"#;
        assert!(parse_element_id(body).is_err());
    }

    #[test]
    fn runner_value_rejects_w3c_error_envelope() {
        let body = r#"{"value":{"error":"invalid element state","message":"device is locked"}}"#;
        let error = parse_runner_value(body, "GET /source")
            .unwrap_err()
            .to_string();
        assert!(error.contains("invalid element state"));
        assert!(error.contains("device is locked"));
    }

    #[test]
    fn runner_value_returns_success_payload() {
        let body = r#"{"value":{"type":"XCUIElementTypeApplication","children":[]}}"#;
        let value = parse_runner_value(body, "GET /source").unwrap();
        assert_eq!(
            value.get("type").and_then(serde_json::Value::as_str),
            Some("XCUIElementTypeApplication")
        );
    }

    #[test]
    fn source_uses_sessionless_active_application_endpoint() {
        let (base, server) = mock_runner(1, |request| {
            // A fresh client has no "no alert" answer yet: the read asks
                // the runner for one beside the tree.
                assert!(request.starts_with("GET /source?format=json&alert_scan=1 "), "{request}");
            assert!(!request.contains("/session/"), "{request}");
            r#"{"value":{"type":"XCUIElementTypeApplication","label":"Files","children":[]}}"#
                .to_string()
        });
        let mut client = RunnerClient::new(base).unwrap();
        client.session = Some("STALE-APP-SCOPED-SESSION".to_string());

        let source = block(client.source()).unwrap();
        server.join().unwrap();

        assert_eq!(
            source.get("label").and_then(serde_json::Value::as_str),
            Some("Files")
        );
        assert_eq!(client.session.as_deref(), Some("STALE-APP-SCOPED-SESSION"));
    }

    #[test]
    fn action_rejects_http_200_w3c_error_envelope() {
        let (base, server) = mock_runner(1, |_| {
            r#"{"value":{"error":"invalid session id","message":"response lost"}}"#.to_string()
        });
        let mut client = RunnerClient::new(base).unwrap();
        client.session = Some("SESSION".to_string());

        let error = block(client.tap_point(10.0, 20.0)).unwrap_err().to_string();
        server.join().unwrap();

        assert!(error.contains("invalid session id"), "{error}");
        assert!(error.contains("response lost"), "{error}");
    }

    #[test]
    fn checked_tap_classifies_only_explicit_pre_input_refusals_without_fallback() {
        for (status, code, expected) in [
            ("409 Conflict", "target changed", Some(CheckedTapOutcome::TargetChanged)),
            ("404 Not Found", "unknown command", Some(CheckedTapOutcome::Unsupported)),
            ("404 Not Found", "stale element reference", Some(CheckedTapOutcome::TargetChanged)),
            ("500 Internal Server Error", "unknown error", None),
        ] {
            let (base, server) = mock_runner(1, move |request| {
                assert!(request.starts_with("POST /session/S/element/E1/ipu/tap "), "{request}");
                let body:serde_json::Value = serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap();
                assert_eq!(body["expected_rect"], serde_json::json!([16.0,180.0,358.0,36.0]));
                assert_eq!(body["point"], serde_json::json!([195.0,190.0]));
                assert_eq!(body["expected_target"], serde_json::json!({"identifier":"primary"}));
                let reply=serde_json::json!({"value":{"error":code,"message":"fixture"}}).to_string();
                format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",reply.len())
            });
            let mut client=RunnerClient::new(base).unwrap();client.session=Some("S".into());
            let result=block(client.checked_element_tap("E1",[16.0,180.0,358.0,36.0],Some((195.0,190.0)),&serde_json::json!({"identifier":"primary"})));
            server.join().unwrap();
            match expected { Some(value)=>assert_eq!(result.unwrap(),value),None=>assert!(result.is_err()) }
        }
    }

    #[test]
    fn semantic_checked_tap_detects_old_runner_without_sending_fallback() {
        for (phase, message, expected) in [
            (true,"unknown checked tap field",Some(CheckedTapOutcome::Unsupported)),
            (true,"other argument error",Some(CheckedTapOutcome::CheckFailed)),
            (false,"unknown checked tap field",None),
        ] {
            let (base, server)=mock_runner(1,move |_| {
                let body=serde_json::json!({"value":{"error":"invalid argument","message":message}}).to_string();
                let header=if phase {"X-IPU-Tap-Phase: not_sent\r\n"} else {""};
                format!("HTTP/1.1 400 Bad Request\r\n{header}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len())
            });
            let mut client=RunnerClient::new(base).unwrap();client.session=Some("S".into());
            let result=block(client.checked_element_tap("E",[1.0,2.0,3.0,4.0],None,&serde_json::json!({"label":"Done"})));
            server.join().unwrap();
            match expected {Some(value)=>assert_eq!(result.unwrap(),value),None=>assert!(result.is_err())}
        }
    }

    #[test]
    fn checked_tap_honors_native_no_event_phase_and_rejects_nonfinite_input_locally() {
        let (base, server)=mock_runner(1, |_| {
            let body=r#"{"value":{"error":"unknown error","message":"precondition read failed"}}"#;
            format!("HTTP/1.1 500 Internal Server Error\r\nX-IPU-Tap-Phase: not_sent\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len())
        });
        let mut client=RunnerClient::new(base).unwrap();client.session=Some("S".into());
        assert_eq!(block(client.checked_element_tap("E",[1.0,2.0,3.0,4.0],None,&serde_json::json!({"identifier":"primary"}))).unwrap(),CheckedTapOutcome::CheckFailed);
        server.join().unwrap();
        let listener=std::net::TcpListener::bind("127.0.0.1:0").unwrap();listener.set_nonblocking(true).unwrap();
        let mut client=RunnerClient::new(format!("http://{}",listener.local_addr().unwrap())).unwrap();
        assert_eq!(block(client.checked_element_tap("E",[f64::NAN,2.0,3.0,4.0],None,&serde_json::json!({"identifier":"primary"}))).unwrap(),CheckedTapOutcome::CheckFailed);
        assert_eq!(listener.accept().unwrap_err().kind(),std::io::ErrorKind::WouldBlock);
    }

    #[test]
    fn action_singleton_query_requires_complete_valid_and_exactly_one_match() {
        for (headers, body, allowed) in [
            ("X-IPU-Truncated: 0\r\nX-IPU-Tree-Complete: 1\r\n", r#"{"value":[{"ELEMENT":"E1"}]}"#, true),
            ("X-IPU-Truncated: 1\r\nX-IPU-Tree-Complete: 0\r\n", r#"{"value":[{"ELEMENT":"E1"}]}"#, false),
            ("", r#"{"value":[{"ELEMENT":"E1"}]}"#, false),
            ("X-IPU-Truncated: 0\r\nX-IPU-Tree-Complete: 1\r\n", r#"{"value":[{"ELEMENT":"E1"},{"ELEMENT":"E2"}]}"#, false),
            ("X-IPU-Truncated: 0\r\nX-IPU-Tree-Complete: 1\r\n", r#"{"value":[{"ELEMENT":"E1"},{}]}"#, false),
        ] {
            let (base, server) = mock_runner(1, move |request| {
                assert!(request.starts_with("POST /session/SESSION/elements "), "{request}");
                format!("HTTP/1.1 200 OK\r\n{headers}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
            });
            let mut client = RunnerClient::new(base).unwrap();
            client.session = Some("SESSION".into());
            let result = block(client.find_unique_element("accessibility id", "Done"));
            server.join().unwrap();
            assert_eq!(result.is_ok(), allowed, "{result:?}");
        }
    }

    #[test]
    fn dismiss_only_never_looks_for_form_commit_or_submit_keys() {
        let (base, server) = mock_runner(2, |request| {
            let body: serde_json::Value =
                serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap();
            if request.contains("/elements ") {
                let predicate = body["value"].as_str().unwrap();
                for key in ["Done", "完了", "return", "前往", "search"] {
                    assert!(!predicate.contains(key), "{predicate}");
                }
                let body = r#"{"value":[]}"#;
                return format!("HTTP/1.1 200 OK\r\nX-IPU-Truncated: 0\r\nX-IPU-Tree-Complete: 1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            }
            assert!(request.contains("/wda/keyboard/dismiss "), "{request}");
            let names = body["keyNames"].as_array().unwrap();
            assert!(names.contains(&serde_json::json!("Hide keyboard")));
            for key in ["Done", "完了", "return", "前往", "search"] {
                assert!(!names.contains(&serde_json::json!(key)));
            }
            r#"{"value":null}"#.into()
        });
        let mut client = RunnerClient::new(base).unwrap();
        client.session = Some("SESSION".into());
        block(client.dismiss_keyboard_only()).unwrap();
        server.join().unwrap();
    }

    #[test]
    fn named_key_uses_actions_key_source_not_runner_keys() {
        // issue #42: /wda/keys goes through `FBKeyboard typeText:`, which typed
        // the private-use code point into the field instead of pressing the key.
        // Only a key input source on /actions produces a real key event.
        let (base, server) = mock_runner(1, |request| {
            assert!(
                request.starts_with("POST /session/SESSION/actions "),
                "{request}"
            );
            assert!(!request.contains("/wda/keys"), "{request}");
            assert!(request.contains(r#""type":"key""#), "{request}");
            assert!(request.contains(r#""id":"keyboard""#), "{request}");
            assert!(request.contains(r#""keyDown""#), "{request}");
            assert!(request.contains(r#""keyUp""#), "{request}");
            // U+E007 (WebDriver "Enter") travels as raw UTF-8 in the JSON body.
            assert!(request.contains('\u{E007}'), "{request}");
            r#"{"value":null}"#.to_string()
        });
        let mut client = RunnerClient::new(base).unwrap();
        client.session = Some("SESSION".to_string());

        let sent = block(client.named_key("return"));
        server.join().unwrap();
        sent.unwrap();
    }

    // issue #44: a huge accessibility tree (KakaoTalk) runs the snapshot long
    // enough that testmanagerd kills the whole runner. These knobs are the
    // opt-in bound; they were shipped without tests, so pin the opt-in rules.
    #[test]
    fn snapshot_settings_are_absent_unless_asked_for() {
        assert!(snapshot_settings(None, None).is_none());
    }

    #[test]
    fn snapshot_settings_carry_each_knob_under_runners_own_name() {
        let depth = snapshot_settings(Some("8"), None).expect("depth alone opts in");
        assert_eq!(depth.get("snapshotMaxDepth"), Some(&serde_json::json!(8)));
        assert!(depth.get("customSnapshotTimeout").is_none());

        let timeout = snapshot_settings(None, Some("2.5")).expect("timeout alone opts in");
        assert_eq!(
            timeout.get("customSnapshotTimeout"),
            Some(&serde_json::json!(2.5))
        );
        assert!(timeout.get("snapshotMaxDepth").is_none());

        let both = snapshot_settings(Some(" 12 "), Some(" 3 ")).expect("both, whitespace trimmed");
        assert_eq!(both.get("snapshotMaxDepth"), Some(&serde_json::json!(12)));
        assert_eq!(
            both.get("customSnapshotTimeout"),
            Some(&serde_json::json!(3.0))
        );
    }

    // A degenerate value must be dropped, not forwarded: depth 0 asks runner for
    // an empty tree and a 0s timeout fails every snapshot — each is worse than
    // the unbounded default these knobs exist to bound.
    #[test]
    fn snapshot_settings_reject_degenerate_and_unparseable_values() {
        for bad in ["0", "-1", "", "  ", "lots", "1e400"] {
            assert!(
                snapshot_settings(Some(bad), None).is_none(),
                "depth {bad:?} must be omitted"
            );
        }
        for bad in ["0", "0.0", "-2.5", "", "nope", "inf", "NaN"] {
            assert!(
                snapshot_settings(None, Some(bad)).is_none(),
                "timeout {bad:?} must be omitted"
            );
        }
        // One bad knob must not suppress the other good one.
        let only_good = snapshot_settings(Some("0"), Some("4")).expect("valid timeout survives");
        assert_eq!(only_good.len(), 1);
        assert_eq!(
            only_good.get("customSnapshotTimeout"),
            Some(&serde_json::json!(4.0))
        );
    }

    #[test]
    fn named_key_send_go_search_alias_the_return_key() {
        // issue #63: coordinate-tapping a third-party keyboard's 发送 / 前往 key
        // ACKs but does not submit; `send`/`go`/`search` must map to the real
        // Return key event (U+E007) so a chat/search actually fires.
        for name in ["send", "go", "search"] {
            let (base, server) = mock_runner(1, |request| {
                assert!(request.contains(r#""type":"key""#), "{request}");
                assert!(request.contains('\u{E007}'), "{request}");
                r#"{"value":null}"#.to_string()
            });
            let mut client = RunnerClient::new(base).unwrap();
            client.session = Some("SESSION".to_string());
            let sent = block(client.named_key(name));
            server.join().unwrap();
            sent.unwrap_or_else(|error| panic!("{name}: {error}"));
        }
    }

    #[test]
    fn named_key_rejects_unsupported_name() {
        let mut client = RunnerClient::new("http://127.0.0.1:1".to_string()).unwrap();
        client.session = Some("SESSION".to_string());

        let error = block(client.named_key("f13")).unwrap_err().to_string();
        assert!(error.contains("unsupported named key: f13"), "{error}");
    }

    #[test]
    fn health_rejects_active_apps_http_200_error_envelope() {
        // /status, unattached /wda/locked, session /wda/locked, /wda/apps/list
        let (base, server) = mock_runner(4, |request| {
            if request.contains("/wda/locked") {
                r#"{"value":false}"#.to_string()
            } else if request.contains("/wda/apps/list") {
                r#"{"value":{"error":"invalid element state","message":"device is locked"}}"#
                    .to_string()
            } else {
                r#"{"value":{"ready":true}}"#.to_string()
            }
        });
        let mut client = RunnerClient::new(base).unwrap();
        client.session = Some("SESSION".to_string());

        let health = block(client.probe_health());
        server.join().unwrap();

        assert!(health.up);
        assert!(!health.actionable);
        assert_eq!(health.locked, Some(false));
    }

    #[test]
    fn health_reads_lock_state_without_a_session_and_skips_session_creation() {
        let (base, server) = mock_runner(2, |request| {
            assert!(!request.starts_with("POST /session "), "{request}");
            if request.starts_with("GET /wda/locked ") {
                r#"{"value":true}"#.to_string()
            } else {
                r#"{"value":{"ready":true}}"#.to_string()
            }
        });
        let mut client = RunnerClient::new(base).unwrap();

        let health = block(client.probe_health());
        server.join().unwrap();

        assert!(health.up);
        assert!(!health.actionable);
        assert_eq!(health.locked, Some(true));
        assert!(client.session.is_none());
    }

    #[test]
    fn health_reports_up_but_not_actionable_when_session_creation_stalls() {
        // A locked phone can hold `POST /session` for the client's full 20s
        // timeout. The reachability verdict must survive that: `up:true`,
        // `actionable:false`, lock state unknown — and the probe must return
        // within its own budget so callers never discard the observation.
        // /status, unattached /wda/locked (non-boolean → unknown), POST /session
        let (base, server) = mock_runner(3, |request| {
            if request.starts_with("POST /session ") {
                std::thread::sleep(std::time::Duration::from_millis(600));
                r#"{"sessionId":"LATE","value":{}}"#.to_string()
            } else {
                r#"{"value":{"ready":true}}"#.to_string()
            }
        });
        let mut client = RunnerClient::new(base).unwrap();
        client.actionability_budget = std::time::Duration::from_millis(150);

        let started = std::time::Instant::now();
        let health = block(client.probe_health());
        let elapsed = started.elapsed();
        server.join().unwrap();

        assert!(health.up);
        assert!(!health.actionable);
        assert_eq!(health.locked, None);
        assert!(
            elapsed < std::time::Duration::from_millis(550),
            "{elapsed:?}"
        );
        assert!(client.session.is_none(), "stalled session must not be kept");
    }

    #[test]
    fn health_probe_does_not_queue_behind_a_busy_runner() {
        // /status (answered off main) says main has been on a request for 8 s
        // — a heavy screen's tree read. The probe must stop there: no lock
        // read, no `POST /session`, no apps list, and keep its last verdict.
        let (base, server) = mock_runner(4, |request| {
            if request.starts_with("GET /wda/locked ") {
                return r#"{"value":false}"#.to_string();
            }
            assert!(request.starts_with("GET /status "), "queued behind main: {request}");
            r#"{"value":{"ready":true,"busy":true,"busyMs":8000}}"#.to_string()
        });
        let mut client = RunnerClient::new(base).unwrap();
        client.session = Some("SESSION".to_string());
        client.last_actionable = true;

        let health = block(client.probe_health());
        assert!(health.up);
        assert!(health.actionable, "a slow read keeps the last verdict");
        assert_eq!(health.locked, Some(false));
        assert_eq!(client.session.as_deref(), Some("SESSION"), "session kept");

        client.last_actionable = false;
        let health = block(client.probe_health());
        server.join().unwrap();
        assert!(!health.actionable, "and never invents one");
    }

    #[test]
    fn read_probe_reads_only_the_root_element() {
        let (base, server) = mock_runner(1, |request| {
            let line = request.lines().next().unwrap_or_default();
            assert!(
                line.starts_with("GET /source?") && line.contains("max_depth=1&max_nodes=1"),
                "{line}"
            );
            r#"{"value":{"type":"XCUIElementTypeApplication"}}"#.to_string()
        });
        let mut client = RunnerClient::new(base).unwrap();
        assert!(block(client.read_probe()));
        server.join().unwrap();
    }

    #[test]
    fn read_probe_counts_a_foreground_refusal_as_a_working_read() {
        // #447: a 409 foreground_unproven is the runner reading and answering;
        // only that refusal passes, any other error still fails the probe.
        let probe = |status: &'static str, body: &'static str| {
            let (base, server) = mock_runner(1, move |_| {
                format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
            });
            let mut client = RunnerClient::new(base).unwrap();
            let ok = block(client.read_probe());
            server.join().unwrap();
            ok
        };
        assert!(probe(
            "409 Conflict",
            r#"{"value":{"error":"foreground_unproven","message":"distributed hits do not prove the foreground app"}}"#
        ));
        assert!(!probe(
            "409 Conflict",
            r#"{"value":{"error":"unknown error","message":"x"}}"#
        ));
        assert!(!probe(
            "500 Internal Server Error",
            r#"{"value":{"error":"foreground_unproven","message":"x"}}"#
        ));
    }

    #[test]
    fn bounded_elements_read_is_capped_and_geometric() {
        let (base, server) = mock_runner(1, |request| {
            let line = request.lines().next().unwrap_or_default();
            assert!(line.contains("max_depth=12"), "{line}");
            assert!(line.contains("max_nodes=1500"), "{line}");
            assert!(line.contains("extension_calls=0"), "{line}");
            assert!(line.contains("excluded_attributes=visible,accessible"), "{line}");
            r#"{"value":{"type":"XCUIElementTypeApplication","rect":{"x":0,"y":0,"width":440,"height":956},"children":[{"type":"XCUIElementTypeCell","label":"Food","rect":{"x":0,"y":200,"width":146,"height":146}}]}}"#.to_string()
        });
        let mut client = RunnerClient::new(base).unwrap();
        let rows = block(client.elements_bounded()).unwrap();
        server.join().unwrap();
        assert!(rows.iter().any(|row| row.label == "Food"), "{rows:?}");
        assert!(client.visibility_is_geometric());
        assert!(client.last_tree.is_none(), "bounded source cannot authorize uniqueness through cache reuse");
    }

    #[test]
    fn health_rejects_locked_device_even_when_active_apps_succeeds() {
        // The unattached lock read answers `true`, so the probe stops after
        // /status + /wda/locked — no session traffic against a locked phone.
        let (base, server) = mock_runner(2, |request| {
            if request.contains("/wda/locked") {
                r#"{"value":true}"#.to_string()
            } else if request.contains("/wda/apps/list") {
                r#"{"value":[{"pid":123,"bundleId":"com.apple.springboard"}]}"#.to_string()
            } else {
                r#"{"value":{"ready":true}}"#.to_string()
            }
        });
        let mut client = RunnerClient::new(base).unwrap();
        client.session = Some("SESSION".to_string());

        let health = block(client.probe_health());
        server.join().unwrap();

        assert!(health.up);
        assert!(!health.actionable);
        assert_eq!(health.locked, Some(true));
    }

    /// #70: a WKWebView <select> popup's option rows are unlabeled Cells with
    /// one labeled Button child. The Cell must carry the option text.
    #[test]
    fn flatten_lifts_single_child_button_label_onto_unlabeled_cell() {
        let tree: serde_json::Value = serde_json::from_str(
            r#"{
              "type":"XCUIElementTypeApplication","label":"",
              "rect":{"x":0,"y":0,"width":440,"height":956},
              "children":[
                {"type":"XCUIElementTypeCell","label":"",
                 "rect":{"x":109,"y":102,"width":251,"height":36},
                 "children":[
                   {"type":"XCUIElementTypeButton","label":"Country 001",
                    "rect":{"x":109,"y":102,"width":251,"height":36}},
                   {"type":"XCUIElementTypeImage","label":"已选择",
                    "rect":{"x":129,"y":115,"width":12,"height":10}}
                 ]},
                {"type":"XCUIElementTypeCell","label":"",
                 "rect":{"x":109,"y":138,"width":251,"height":36},
                 "children":[
                   {"type":"XCUIElementTypeButton","label":"A",
                    "rect":{"x":109,"y":138,"width":100,"height":36}},
                   {"type":"XCUIElementTypeButton","label":"B",
                    "rect":{"x":209,"y":138,"width":100,"height":36}}
                 ]}
              ]
            }"#,
        )
        .unwrap();
        let mut rows = Vec::new();
        flatten_tree(&tree, 0, &mut rows);
        let cells: Vec<&ElementRow> = rows.iter().filter(|r| r.kind == "Cell").collect();
        assert_eq!(cells.len(), 2);
        // One labeled child → lifted.
        assert_eq!(cells[0].label, "Country 001");
        // Two labeled children → ambiguous, left empty.
        assert_eq!(cells[1].label, "");
        // The child Button row is still emitted after its Cell.
        let first_cell = rows.iter().position(|r| r.kind == "Cell").unwrap();
        assert_eq!(rows[first_cell + 1].kind, "Button");
        assert_eq!(rows[first_cell + 1].label, "Country 001");
    }

    #[test]
    fn row_json_prints_whole_points_as_integers_and_keeps_identifiers() {
        let row = |identifier: &str, label: &str| ElementRow {
            kind: "Button".to_string(),
            label: label.to_string(),
            identifier: Some(identifier.to_string()),
            rect: [24.0, 66.5, 36.0, 0.0],
            ..Default::default()
        };
        assert_eq!(
            serde_json::to_string(&row("SidebarButton", "历史记录")).unwrap(),
            r#"{"kind":"Button","label":"历史记录","identifier":"SidebarButton","rect":[24,66.5,36,0],"depth":0}"#
        );
        assert_eq!(
            serde_json::to_string(&row("AllClear", "AllClear")).unwrap(),
            r#"{"kind":"Button","label":"AllClear","identifier":"AllClear","rect":[24,66.5,36,0],"depth":0}"#
        );
    }


    #[test]
    fn flatten_preserves_opaque_identifier_bytes_for_exact_name_and_identifier_selectors() {
        for identifier in ["  opaque\nID  ", "\t", "\u{3000}标识\u{3000}"] {
            let tree=serde_json::json!({"type":"XCUIElementTypeButton","label":"Literal control","rawIdentifier":identifier,
                "placeholderValue":"  Search  ","rect":{"x":20,"y":80,"width":330,"height":70}});
            let mut rows=Vec::new();flatten_tree(&tree,0,&mut rows);
            assert_eq!(rows.len(),1);
            assert_eq!(rows[0].identifier.as_deref(),Some(identifier));
            // Placeholder normalization is a separate existing policy.
            assert_eq!(rows[0].placeholder.as_deref(),Some("Search"));
            let wire=serde_json::to_value(&rows[0]).unwrap();
            assert_eq!(wire["identifier"],identifier);
            for field in ["identifier","name"] {
                let selector:core::element_selector::ElementSelector=serde_json::from_value(serde_json::json!({(field):identifier})).unwrap();
                assert!(selector.validate().is_ok());assert!(selector.matches(&wire));
                let trimmed:core::element_selector::ElementSelector=serde_json::from_value(serde_json::json!({(field):identifier.trim()})).unwrap();
                assert!(!trimmed.matches(&wire));
            }
        }
        for raw in [serde_json::Value::Null,serde_json::json!(""),serde_json::json!(false)] {
            let mut rows=Vec::new();flatten_tree(&serde_json::json!({"type":"XCUIElementTypeButton","label":"Fallback","rawIdentifier":raw,"rect":{"x":20,"y":80,"width":330,"height":70}}),0,&mut rows);
            assert_eq!(rows[0].identifier,None);
            let selector:core::element_selector::ElementSelector=serde_json::from_value(serde_json::json!({"name":"Fallback"})).unwrap();
            assert!(selector.matches(&serde_json::to_value(&rows[0]).unwrap()));
        }
    }

    #[test]
    fn flatten_preserves_boolean_knowledge_while_wire_stays_sparse() {
        for reported in [None, Some(serde_json::json!(true)), Some(serde_json::json!(false)), Some(serde_json::json!({"invalid":true}))] {
            let known=reported.as_ref().and_then(serde_json::Value::as_bool);
            let mut tree=serde_json::json!({"type":"XCUIElementTypeButton","label":"Control"});
            if let Some(value)=reported { for key in ["isEnabled","isVisible","isFocused"] {tree[key]=value.clone();} }
            let mut rows=Vec::new();flatten_tree(&tree,0,&mut rows);
            assert_eq!(rows[0].enabled,known);assert_eq!(rows[0].visible,known);assert_eq!(rows[0].focused,known);
            let wire=serde_json::to_value(&rows[0]).unwrap();
            assert_eq!(wire.get("enabled").cloned(),known.filter(|value| !value).map(serde_json::Value::Bool));
            assert_eq!(wire.get("visible").cloned(),known.filter(|value| !value).map(serde_json::Value::Bool));
            assert_eq!(wire.get("focused").cloned(),known.filter(|value| *value).map(serde_json::Value::Bool));
        }
    }

    #[test]
    fn flatten_keeps_labels_and_interactive_skips_noise() {
        let tree: serde_json::Value = serde_json::from_str(
            r#"{
              "type":"XCUIElementTypeApplication","label":"",
              "rect":{"x":0,"y":0,"width":440,"height":956},
              "children":[
                {"type":"XCUIElementTypeOther","label":"","children":[
                  {"type":"XCUIElementTypeButton","label":"新备忘录",
                   "rawIdentifier":"new-note-button",
                   "isEnabled":"1","isVisible":"1","isAccessible":"1","isFocused":"0",
                   "rect":{"x":369,"y":885,"width":38,"height":38}},
                  {"type":"XCUIElementTypeStaticText","label":"你好世界",
                   "isEnabled":true,"isVisible":0,
                   "rect":{"x":10,"y":20,"width":100,"height":20}},
                  {"type":"XCUIElementTypeImage","label":""}
                ]}
              ]
            }"#,
        )
        .unwrap();
        let mut rows = Vec::new();
        flatten_tree(&tree, 0, &mut rows);
        // unlabeled Application/Other/Image dropped; Button + labeled text kept
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].kind, "Button");
        assert_eq!(rows[0].label, "新备忘录");
        assert_eq!(rows[0].identifier.as_deref(), Some("new-note-button"));
        assert_eq!(rows[0].rect, [369.0, 885.0, 38.0, 38.0]);
        assert_eq!(rows[0].enabled, Some(true));
        assert_eq!(rows[0].visible, Some(true));
        assert_eq!(rows[0].accessible, Some(true));
        assert_eq!(rows[0].focused, Some(false));
        assert_eq!(rows[1].label, "你好世界");
        assert_eq!(rows[1].visible, Some(false));
        // Plain button has no value
        assert_eq!(rows[0].value, None);
    }

    #[test]
    fn flatten_captures_value_for_switch_slider_picker() {
        // issue #20: switches/sliders/pickers must carry their value/state so an
        // agent can drive them without vision. Includes a value-bearing element
        // with NO label (a Switch) to prove INTERACTIVE inclusion + value.
        let tree: serde_json::Value = serde_json::from_str(
            r#"{
              "type":"XCUIElementTypeApplication","label":"",
              "children":[
                {"type":"XCUIElementTypeSwitch","label":"Wi-Fi","value":"1",
                 "rect":{"x":300,"y":100,"width":51,"height":31}},
                {"type":"XCUIElementTypeSwitch","label":"","value":0,
                 "rect":{"x":300,"y":160,"width":51,"height":31}},
                {"type":"XCUIElementTypeSlider","label":"亮度","value":"45%",
                 "rect":{"x":20,"y":200,"width":380,"height":30}},
                {"type":"XCUIElementTypePickerWheel","label":"","value":"March",
                 "rect":{"x":40,"y":300,"width":120,"height":200}}
              ]
            }"#,
        )
        .unwrap();
        let mut rows = Vec::new();
        flatten_tree(&tree, 0, &mut rows);
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0].value.as_deref(), Some("1")); // string switch
        assert_eq!(rows[1].kind, "Switch"); // unlabeled but interactive → kept
        assert_eq!(rows[1].value.as_deref(), Some("0")); // numeric → "0"
        assert_eq!(rows[2].value.as_deref(), Some("45%")); // slider
        assert_eq!(rows[3].value.as_deref(), Some("March")); // picker wheel
    }

    #[test]
    fn flatten_keeps_sparse_locator_state_and_placeholder() {
        let tree = serde_json::json!({
            "type": "XCUIElementTypeApplication",
            "children": [{
                "type": "XCUIElementTypeTextField",
                "label": "搜索",
                "rawIdentifier": "search-field",
                "placeholderValue": "搜索笔记",
                "isEnabled": "0",
                "isVisible": "false",
                "isAccessible": 1,
                "isFocused": true,
                "rect": {"x": 20, "y": 40, "width": 300, "height": 44}
            }]
        });
        let mut rows = Vec::new();
        flatten_tree(&tree, 0, &mut rows);

        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row.identifier.as_deref(), Some("search-field"));
        assert_eq!(row.placeholder.as_deref(), Some("搜索笔记"));
        assert_eq!(row.enabled, Some(false));
        assert_eq!(row.visible, Some(false));
        assert_eq!(row.accessible, Some(true));
        assert_eq!(row.focused, Some(true));

        let json = serde_json::to_value(row).unwrap();
        assert_eq!(json["identifier"], "search-field");
        assert_eq!(json["placeholder"], "搜索笔记");
        assert_eq!(json["enabled"], false);
        assert_eq!(json["visible"], false);
        assert_eq!(json["accessible"], true);
        assert_eq!(json["focused"], true);
    }

    #[test]
    fn flatten_omits_common_locator_state_from_json() {
        let tree = serde_json::json!({
            "type": "XCUIElementTypeButton",
            "label": "发布",
            "isEnabled": "1",
            "isVisible": true,
            "isAccessible": "0",
            "isFocused": 0,
            "rect": {"x": 300, "y": 40, "width": 60, "height": 44}
        });
        let mut rows = Vec::new();
        flatten_tree(&tree, 0, &mut rows);

        let json = serde_json::to_value(&rows[0]).unwrap();
        assert!(json.get("enabled").is_none());
        assert!(json.get("visible").is_none());
        assert!(json.get("accessible").is_none());
        assert!(json.get("focused").is_none());
    }

    /// A tree that carries `traits`/`minValue`/`maxValue`; the affordance
    /// tests below all parse this one fixture.
    fn affordance_tree() -> serde_json::Value {
        serde_json::json!({
            "type": "XCUIElementTypeApplication",
            "children": [
                {"type": "XCUIElementTypeSwitch", "label": "Wi-Fi", "value": "1",
                 "traits": "Button",
                 "rect": {"x": 300, "y": 100, "width": 51, "height": 31}},
                {"type": "XCUIElementTypeSlider", "label": "亮度", "value": "45%",
                 "traits": "Adjustable", "minValue": "0", "maxValue": "1",
                 "rect": {"x": 20, "y": 200, "width": 380, "height": 30}},
                {"type": "XCUIElementTypePickerWheel", "label": "", "value": "三月",
                 "traits": "Adjustable",
                 "rect": {"x": 40, "y": 300, "width": 120, "height": 200}},
                {"type": "XCUIElementTypeStepper", "label": "份数",
                 "traits": "Adjustable", "minValue": "1", "maxValue": "10",
                 "rect": {"x": 40, "y": 520, "width": 94, "height": 32}},
                {"type": "XCUIElementTypeButton", "label": "浏览",
                 "traits": "Button, Selected",
                 "rect": {"x": 0, "y": 900, "width": 110, "height": 48}},
                {"type": "XCUIElementTypeButton", "label": "静音",
                 "traits": "ToggleButton",
                 "rect": {"x": 120, "y": 900, "width": 110, "height": 48}},
                {"type": "XCUIElementTypeOther", "label": "自定义调节",
                 "traits": "Adjustable",
                 "rect": {"x": 20, "y": 600, "width": 400, "height": 44}}
            ]
        })
    }

    #[test]
    fn flatten_default_is_byte_identical_with_traits_present() {
        // With the affordance flags unset (the default in this test process),
        // a tree carrying traits/minValue/maxValue must serialize exactly like
        // the same tree without them — existing snapshot-token hashes and
        // clients see no difference.
        let with_extras = affordance_tree();
        let mut without_extras = with_extras.clone();
        for child in without_extras["children"].as_array_mut().unwrap() {
            let child = child.as_object_mut().unwrap();
            child.remove("traits");
            child.remove("minValue");
            child.remove("maxValue");
        }

        let mut rows = Vec::new();
        flatten_tree(&with_extras, 0, &mut rows);
        let mut plain_rows = Vec::new();
        flatten_tree(&without_extras, 0, &mut plain_rows);

        assert_eq!(rows, plain_rows);
        assert_eq!(
            serde_json::to_string(&rows).unwrap(),
            serde_json::to_string(&plain_rows).unwrap()
        );
        assert!(!serde_json::to_string(&rows).unwrap().contains("actions"));
    }

    #[test]
    fn flatten_with_affordances_derives_actions_selected_and_range() {
        let mut rows = Vec::new();
        flatten_tree_with(
            &affordance_tree(),
            0,
            &mut rows,
            FlattenOptions {
                affordances: true,
                raw_traits: false,
            },
        );
        assert_eq!(rows.len(), 7);

        let by_kind = |kind: &str| rows.iter().find(|row| row.kind == kind).unwrap();
        assert_eq!(
            by_kind("Switch").actions.as_deref(),
            Some(&["toggle".to_string()][..])
        );
        let slider = by_kind("Slider");
        assert_eq!(
            slider.actions.as_deref(),
            Some(
                &[
                    "increment".to_string(),
                    "decrement".to_string(),
                    "adjust".to_string()
                ][..]
            )
        );
        assert_eq!(slider.min, Some(0.0));
        assert_eq!(slider.max, Some(1.0));
        assert_eq!(
            by_kind("PickerWheel").actions.as_deref(),
            Some(
                &[
                    "increment".to_string(),
                    "decrement".to_string(),
                    "adjust".to_string()
                ][..]
            )
        );
        let stepper = by_kind("Stepper");
        assert_eq!(
            stepper.actions.as_deref(),
            Some(&["increment".to_string(), "decrement".to_string()][..])
        );
        assert_eq!(stepper.min, Some(1.0));
        assert_eq!(stepper.max, Some(10.0));

        // Selected trait → state, not an action; the plain tab Button gets
        // no actions list at all.
        let tab = rows.iter().find(|row| row.label == "浏览").unwrap();
        assert_eq!(tab.selected, Some(true));
        assert_eq!(tab.actions, None);

        // ToggleButton trait on a Button → toggle.
        let mute = rows.iter().find(|row| row.label == "静音").unwrap();
        assert_eq!(mute.actions.as_deref(), Some(&["toggle".to_string()][..]));
        assert_eq!(mute.selected, None);

        // Bare Adjustable on an untyped row has no reachable runner increment
        // path — advertise nothing rather than an action perform must refuse.
        let custom = by_kind("Other");
        assert_eq!(custom.actions, None);

        // Raw traits stay behind their own flag.
        assert!(rows.iter().all(|row| row.traits.is_none()));
    }

    /// Photos select mode: the picked thumbnails carry `isSelected:"1"` and
    /// read as `selected` with no flag; the others carry nothing.
    #[test]
    fn flatten_reads_the_selected_attribute_by_default() {
        let tree = serde_json::json!({
            "type": "XCUIElementTypeApplication", "label": "照片",
            "rect": {"x": 0, "y": 0, "width": 390, "height": 844},
            "children": [
                {"type": "XCUIElementTypeImage", "label": "截屏, 10月19日, 上午9:09",
                 "rect": {"x": 0, "y": 100, "width": 128, "height": 128}, "isSelected": "1"},
                {"type": "XCUIElementTypeImage", "label": "截屏, 10月19日, 上午9:10",
                 "rect": {"x": 130, "y": 100, "width": 128, "height": 128}, "isSelected": "0"},
                {"type": "XCUIElementTypeImage", "label": "截屏, 10月19日, 上午9:11",
                 "rect": {"x": 260, "y": 100, "width": 128, "height": 128}}
            ]
        });
        let mut rows = Vec::new();
        flatten_tree_with(&tree, 0, &mut rows, FlattenOptions::default());
        let selected: Vec<Option<bool>> = rows.iter().skip(1).map(|row| row.selected).collect();
        assert_eq!(selected, [Some(true), None, None]);
        let json = serde_json::to_string(&rows[1..]).unwrap();
        assert_eq!(json.matches("\"selected\"").count(), 1, "{json}");
    }

    #[test]
    fn flatten_with_raw_traits_emits_verbatim_names() {
        let mut rows = Vec::new();
        flatten_tree_with(
            &affordance_tree(),
            0,
            &mut rows,
            FlattenOptions {
                affordances: false,
                raw_traits: true,
            },
        );
        let tab = rows.iter().find(|row| row.label == "浏览").unwrap();
        assert_eq!(
            tab.traits.as_deref(),
            Some(&["Button".to_string(), "Selected".to_string()][..])
        );
        // Traits alone never derive actions/selected/min/max.
        assert!(rows.iter().all(|row| row.actions.is_none()
            && row.selected.is_none()
            && row.min.is_none()
            && row.max.is_none()));
        let switch = rows.iter().find(|row| row.kind == "Switch").unwrap();
        assert_eq!(switch.traits.as_deref(), Some(&["Button".to_string()][..]));
    }

    #[test]
    fn runner_number_parses_nsnumber_strings_and_numbers() {
        let node = serde_json::json!({
            "minValue": "0.25",
            "maxValue": 10,
            "bad": "wide open",
            "inf": "inf"
        });
        assert_eq!(runner_number(&node, "minValue"), Some(0.25));
        assert_eq!(runner_number(&node, "maxValue"), Some(10.0));
        assert_eq!(runner_number(&node, "bad"), None);
        assert_eq!(runner_number(&node, "inf"), None);
        assert_eq!(runner_number(&node, "missing"), None);
    }
}


#[cfg(test)]
mod overlay_tests {
    //! System-overlay marker (issue #78, item 5).
    use super::*;

    fn node(kind: &str, label: &str, id: Option<&str>, children: Vec<serde_json::Value>) -> serde_json::Value {
        let mut n = serde_json::json!({
            "type": format!("XCUIElementType{kind}"),
            "label": label,
            "rect": {"x": 0, "y": 0, "width": 10, "height": 10},
            "children": children,
        });
        if let Some(id) = id {
            n["rawIdentifier"] = serde_json::Value::String(id.to_string());
        }
        n
    }

    fn flatten(tree: &serde_json::Value) -> Vec<ElementRow> {
        let mut rows = Vec::new();
        flatten_tree_with(tree, 0, &mut rows, FlattenOptions::default());
        rows
    }

    fn overlay_of<'a>(rows: &'a [ElementRow], label: &str) -> Option<&'a str> {
        rows.iter()
            .find(|row| row.label == label)
            .unwrap_or_else(|| panic!("no row {label}: {rows:?}"))
            .overlay
            .as_deref()
    }

    /// The shape captured on an iPhone 17 Pro Max (iOS 27.0) while a Clock
    /// timer's Live Activity sat in the Dynamic Island and the Lock Screen
    /// listed a notification. Identifiers are verbatim; texts are neutral.
    #[test]
    fn island_sheet_and_platter_from_the_captured_springboard_tree() {
        let tree = node("Application", " ", None, vec![
            node("Other", "", None, vec![
                node("Other", "jindo-container-view:1", Some("jindo-container-view:1"), vec![
                    node("StaticText", "0:04", Some("remaining-time"), vec![]),
                ]),
            ]),
            node("Window", "SBCoverSheetWindow", Some("SBCoverSheetWindow"), vec![
                node("Other", "combined-list-view", Some("combined-list-view"), vec![
                    node("Button", "App, 27 min ago, 1 notification", Some("ListCell"), vec![
                        node("Other", "", Some("NotificationShortLookView"), vec![
                            node("Other", "ShortLook.Platter", Some("ShortLook.Platter"), vec![
                                node("Button", "27 min ago, App, 1 notification", Some("ShortLook.Platter.Content.Seamless"), vec![
                                    node("StaticText", "App", Some("NotificationTitle"), vec![]),
                                ]),
                            ]),
                        ]),
                    ]),
                ]),
                node("Button", "Flashlight", Some("flashlight-orb-button"), vec![]),
            ]),
        ]);
        let rows = flatten(&tree);
        assert_eq!(overlay_of(&rows, " "), None, "the application row itself");
        assert_eq!(overlay_of(&rows, "jindo-container-view:1"), Some("dynamic_island"));
        assert_eq!(overlay_of(&rows, "0:04"), Some("dynamic_island"));
        assert_eq!(overlay_of(&rows, "SBCoverSheetWindow"), Some("cover_sheet"));
        assert_eq!(overlay_of(&rows, "App, 27 min ago, 1 notification"), Some("cover_sheet"));
        // The platter's tappable Button (message text as its label) and its
        // title are notifications, although they also sit in the sheet.
        assert_eq!(overlay_of(&rows, "27 min ago, App, 1 notification"), Some("notification"));
        assert_eq!(overlay_of(&rows, "App"), Some("notification"));
        assert_eq!(overlay_of(&rows, "Flashlight"), Some("cover_sheet"), "back in the sheet");
    }

    /// A banner dropped over an app: the app's rows before and after it stay
    /// unmarked even though the containers between them are not emitted.
    #[test]
    fn a_banner_over_an_app_is_marked_and_the_app_is_not() {
        let deep = |leaf: serde_json::Value| {
            node("Other", "", None, vec![node("Other", "", None, vec![node("Other", "", None, vec![leaf])])])
        };
        let tree = node("Application", "Bank", None, vec![
            node("Window", "", None, vec![deep(node("TextField", "Password", None, vec![]))]),
            node("Window", "", None, vec![node("Other", "", Some("NotificationShortLookView"), vec![
                node("Button", "Alice: are you there?", Some("ShortLook.Platter.Content.Seamless"), vec![]),
            ])]),
            node("Window", "", None, vec![deep(node("Button", "Next", None, vec![]))]),
        ]);
        let rows = flatten(&tree);
        assert_eq!(overlay_of(&rows, "Password"), None);
        assert_eq!(overlay_of(&rows, "Alice: are you there?"), Some("notification"));
        assert_eq!(overlay_of(&rows, "Next"), None);
    }

    #[test]
    fn rows_without_overlays_serialize_without_the_field() {
        let rows = flatten(&node("Button", "OK", Some("ok-button"), vec![]));
        assert!(!serde_json::to_string(&rows).unwrap().contains("overlay"));
    }
}

#[cfg(test)]
mod body_summary_tests {
    use super::*;

    #[test]
    fn malformed_responses_never_quote_the_body() {
        let secret = "hunter2-sentinel";
        let not_json = format!("<html>{secret}</html>");
        let error = parse_runner_value(&not_json, "source").unwrap_err();
        assert!(!format!("{error:#}").contains(secret), "{error:#}");

        let no_value = format!(r#"{{"tree":"{secret}"}}"#);
        let error = parse_runner_value(&no_value, "source").unwrap_err();
        assert!(!format!("{error:#}").contains(secret), "{error:#}");

        let error = parse_element_id(&no_value).unwrap_err();
        assert!(!format!("{error:#}").contains(secret), "{error:#}");
        let error = parse_element_id(&not_json).unwrap_err();
        assert!(!format!("{error:#}").contains(secret), "{error:#}");
    }
}

#[cfg(test)]
mod sized_screenshot_tests {
    use super::*;

    #[test]
    fn the_full_png_request_carries_no_query() {
        assert_eq!(ShotRequest::full_png().query(), "");
        assert_eq!(
            ShotRequest::jpeg(Some(1024)).query(),
            "?max_side=1024&format=jpeg&quality=0.70"
        );
        assert_eq!(ShotRequest::jpeg(None).query(), "?format=jpeg&quality=0.70");
        let png = ShotRequest {
            max_side: Some(800),
            jpeg: false,
            quality: 0.7,
        };
        assert_eq!(png.query(), "?max_side=800&format=png");
    }

    #[test]
    fn the_signature_covers_the_sizing_query() {
        let url = reqwest::Url::parse(&format!(
            "http://127.0.0.1:8100/screenshot{}",
            ShotRequest::jpeg(Some(1024)).query()
        ))
        .unwrap();
        let mut request = reqwest::Request::new(reqwest::Method::GET, url);
        let dir = tempfile::tempdir().unwrap();
        let token = crate::runner_token::rotate(dir.path()).unwrap();
        let source = crate::runner_token::TokenSource::at(dir.path());
        crate::runner_token::sign_request(&source, &mut request);
        let authorization = request
            .headers()
            .get(reqwest::header::AUTHORIZATION)
            .expect("signed")
            .to_str()
            .unwrap()
            .to_string();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        // Verifies only against the target with its query.
        let verify = |target: &str| {
            crate::core_crate::runner_auth::verify(&token, "GET", target, b"", Some(&authorization), now)
        };
        assert!(verify("/screenshot?max_side=1024&format=jpeg&quality=0.70").is_ok());
        assert!(verify("/screenshot?max_side=4000&format=jpeg&quality=0.70").is_err());
    }

    #[test]
    fn a_sized_capture_answers_only_requests_no_larger_than_itself() {
        let sized = Capture {
            bytes: vec![0xff, 0xd8, 0xff, 0xe0],
            format: ImageFormat::Jpeg,
            size: Some((736, 1600)),
            source_size: Some((1320, 2868)),
        };
        assert!(sized.covers(Some(1200)));
        assert!(sized.covers(Some(1600)));
        assert!(!sized.covers(Some(2000)));
        assert!(!sized.covers(None), "a full-resolution request captures anew");
        let old_runner = Capture::full_png(vec![0x89, b'P', b'N', b'G']);
        assert!(!old_runner.sized_on_device());
        assert!(old_runner.covers(None) && old_runner.covers(Some(4000)));
        let full = Capture {
            size: Some((1320, 2868)),
            ..sized.clone()
        };
        assert!(full.covers(None), "a capture the phone did not shrink is full");
    }

    #[test]
    fn image_formats_from_magic_bytes() {
        assert_eq!(ImageFormat::of(&[0x89, b'P', b'N', b'G', 0x0d]), ImageFormat::Png);
        assert_eq!(ImageFormat::of(&[0xff, 0xd8, 0xff, 0xdb]), ImageFormat::Jpeg);
        assert_eq!(ImageFormat::of(b"{\"value\""), ImageFormat::Other);
    }

    #[test]
    fn only_link_faults_are_worth_a_smaller_retry() {
        assert_eq!(
            screenshot_failure_cause(&anyhow!(
                "GET /screenshot failed (unknown error): screenshot failed"
            )),
            "runner_error"
        );
        assert_eq!(
            screenshot_failure_cause(
                &anyhow!("EOF while parsing").context("GET /screenshot response is not JSON (9 bytes)")
            ),
            "body_truncated"
        );
        for cause in ["timeout", "body_truncated", "connection_lost"] {
            assert!(screenshot_failure_retryable(cause));
        }
        for cause in ["connect", "runner_error", "other"] {
            assert!(!screenshot_failure_retryable(cause));
        }
    }

    #[test]
    fn lock_confirms_delayed_transition_rejects_unconfirmed_and_skips_session_when_locked() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            use std::sync::atomic::{AtomicUsize, Ordering};
            use std::sync::Arc;
            use tokio::io::{AsyncReadExt, AsyncWriteExt};

            async fn spawn_mock(
                handler: impl Fn(&str) -> (u16, String) + Send + Sync + 'static,
            ) -> (String, tokio::task::JoinHandle<()>) {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let addr = listener.local_addr().unwrap();
                let handler = Arc::new(handler);
                let task = tokio::spawn(async move {
                    while let Ok((mut stream, _)) = listener.accept().await {
                        let handler = handler.clone();
                        tokio::spawn(async move {
                            let mut buf = [0u8; 4096];
                            let n = stream.read(&mut buf).await.unwrap_or(0);
                            if n == 0 {
                                return;
                            }
                            let req = String::from_utf8_lossy(&buf[..n]);
                            let first_line = req.lines().next().unwrap_or("");
                            let (status, body) = handler(first_line);
                            let reason = if status == 200 { "OK" } else { "Internal Server Error" };
                            let resp = format!(
                                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = stream.write_all(resp.as_bytes()).await;
                        });
                    }
                });
                (format!("http://{addr}"), task)
            }

            // 1. Delayed lock confirmation succeeds on the 3rd post-lock poll.
            let polls = Arc::new(AtomicUsize::new(0));
            let polls_c = polls.clone();
            let (base, task) = spawn_mock(move |line| {
                if line.starts_with("POST /session ") {
                    (200, r#"{"value":{"sessionId":"S1"}}"#.to_string())
                } else if line.starts_with("POST /session/S1/wda/lock ") {
                    (200, r#"{"value":null}"#.to_string())
                } else if line.starts_with("GET /wda/locked ") {
                    let count = polls_c.fetch_add(1, Ordering::AcqRel);
                    let locked = count >= 3;
                    (200, format!(r#"{{"value":{locked}}}"#))
                } else {
                    (200, r#"{"value":null}"#.to_string())
                }
            })
            .await;
            let mut client = RunnerClient::new(&base).unwrap();
            client.lock().await.expect("delayed lock confirms");
            assert!(polls.load(Ordering::Acquire) >= 4);
            task.abort();

            // 2. Already-locked phone confirms immediately without creating a session.
            let sessions = Arc::new(AtomicUsize::new(0));
            let locks = Arc::new(AtomicUsize::new(0));
            let sessions_c = sessions.clone();
            let locks_c = locks.clone();
            let (base, task) = spawn_mock(move |line| {
                if line.starts_with("POST /session ") {
                    sessions_c.fetch_add(1, Ordering::Relaxed);
                    (500, r#"{"value":{"error":"session_blocked_while_locked"}}"#.to_string())
                } else if line.contains("/wda/lock ") && line.starts_with("POST ") {
                    locks_c.fetch_add(1, Ordering::Relaxed);
                    (500, r#"{"value":{"error":"unexpected_lock"}}"#.to_string())
                } else if line.starts_with("GET /wda/locked ") {
                    (200, r#"{"value":true}"#.to_string())
                } else {
                    (200, r#"{"value":null}"#.to_string())
                }
            })
            .await;
            let mut client = RunnerClient::new(&base).unwrap();
            client.lock().await.expect("already locked succeeds");
            assert_eq!(sessions.load(Ordering::Relaxed), 0);
            assert_eq!(locks.load(Ordering::Relaxed), 0);
            task.abort();

            // 3. Persistent false fails within the bounded deadline.
            let (base, task) = spawn_mock(move |line| {
                if line.starts_with("POST /session ") {
                    (200, r#"{"value":{"sessionId":"S1"}}"#.to_string())
                } else if line.starts_with("POST /session/S1/wda/lock ") {
                    (200, r#"{"value":null}"#.to_string())
                } else if line.starts_with("GET /wda/locked ") {
                    (200, r#"{"value":false}"#.to_string())
                } else {
                    (200, r#"{"value":null}"#.to_string())
                }
            })
            .await;
            let mut client = RunnerClient::new(&base).unwrap();
            let started = std::time::Instant::now();
            let err = client.lock().await.unwrap_err();
            assert!(
                err.to_string().contains("did not report locked"),
                "unexpected error: {err:#}"
            );
            assert!(
                started.elapsed() < Duration::from_secs(3),
                "exceeded lock deadline: {:?}",
                started.elapsed()
            );
            task.abort();

            // 4. Failed lock-status reads after POST wda/lock fail as unconfirmed.
            let post_sent = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let post_sent_c = post_sent.clone();
            let (base, task) = spawn_mock(move |line| {
                if line.starts_with("POST /session ") {
                    (200, r#"{"value":{"sessionId":"S1"}}"#.to_string())
                } else if line.starts_with("POST /session/S1/wda/lock ") {
                    post_sent_c.store(true, Ordering::Release);
                    (200, r#"{"value":null}"#.to_string())
                } else if line.starts_with("GET /wda/locked ") {
                    if post_sent_c.load(Ordering::Acquire) {
                        (500, r#"{"value":{"error":"read_failed"}}"#.to_string())
                    } else {
                        (200, r#"{"value":false}"#.to_string())
                    }
                } else {
                    (200, r#"{"value":null}"#.to_string())
                }
            })
            .await;
            let mut client = RunnerClient::new(&base).unwrap();
            let err = client.lock().await.unwrap_err();
            assert!(
                err.to_string().contains("lock confirmation failed"),
                "unexpected error: {err:#}"
            );
            task.abort();

            // 5. Confirmed lock clears `last_actionable`, so a later busy-main
            // probe with an unreadable lock state never restores `actionable: true`.
            let locked = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let busy_unreadable = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let locked_c = locked.clone();
            let busy_c = busy_unreadable.clone();
            let (base, task) = spawn_mock(move |line| {
                if line.starts_with("GET /status ") {
                    if busy_c.load(Ordering::Acquire) {
                        (
                            200,
                            r#"{"value":{"ready":true,"busy":true,"busyMs":5000}}"#.to_string(),
                        )
                    } else {
                        (200, r#"{"value":{"ready":true}}"#.to_string())
                    }
                } else if line.starts_with("POST /session ") {
                    (200, r#"{"value":{"sessionId":"S1"}}"#.to_string())
                } else if line.starts_with("POST /session/S1/wda/lock ") {
                    locked_c.store(true, Ordering::Release);
                    (200, r#"{"value":null}"#.to_string())
                } else if line.contains("/wda/locked") {
                    if busy_c.load(Ordering::Acquire) {
                        (500, r#"{"value":{"error":"unavailable"}}"#.to_string())
                    } else {
                        let is_locked = locked_c.load(Ordering::Acquire);
                        (200, format!(r#"{{"value":{is_locked}}}"#))
                    }
                } else if line.contains("/wda/apps/list") {
                    (200, r#"{"value":[{"bundleId":"com.apple.springboard","pid":1}]}"#.to_string())
                } else {
                    (200, r#"{"value":null}"#.to_string())
                }
            })
            .await;
            let mut client = RunnerClient::new(&base).unwrap();
            let (before_health, _) = client.probe_health_detailed().await;
            assert!(before_health.actionable);
            client.lock().await.expect("lock confirms");
            busy_unreadable.store(true, Ordering::Release);
            let (after_health, _) = client.probe_health_detailed().await;
            assert!(after_health.up);
            assert!(!after_health.actionable);
            assert_eq!(after_health.locked, None);
            task.abort();

            // 6. Unconfirmed lock (POST accepted, confirmation times out) also
            // clears `last_actionable`, so a later busy-main probe with an
            // unreadable lock state cannot report `actionable: true`.
            let busy_unconfirmed = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let busy_u = busy_unconfirmed.clone();
            let (base, task) = spawn_mock(move |line| {
                if line.starts_with("GET /status ") {
                    if busy_u.load(Ordering::Acquire) {
                        (
                            200,
                            r#"{"value":{"ready":true,"busy":true,"busyMs":5000}}"#.to_string(),
                        )
                    } else {
                        (200, r#"{"value":{"ready":true}}"#.to_string())
                    }
                } else if line.starts_with("POST /session ") {
                    (200, r#"{"value":{"sessionId":"S1"}}"#.to_string())
                } else if line.starts_with("POST /session/S1/wda/lock ") {
                    (200, r#"{"value":null}"#.to_string())
                } else if line.contains("/wda/locked") {
                    if busy_u.load(Ordering::Acquire) {
                        (500, r#"{"value":{"error":"unavailable"}}"#.to_string())
                    } else {
                        (200, r#"{"value":false}"#.to_string())
                    }
                } else if line.contains("/wda/apps/list") {
                    (200, r#"{"value":[{"bundleId":"com.apple.springboard","pid":1}]}"#.to_string())
                } else {
                    (200, r#"{"value":null}"#.to_string())
                }
            })
            .await;
            let mut client = RunnerClient::new(&base).unwrap();
            let (before_health, _) = client.probe_health_detailed().await;
            assert!(before_health.actionable);
            assert!(client.lock().await.is_err());
            busy_unconfirmed.store(true, Ordering::Release);
            let (after_health, _) = client.probe_health_detailed().await;
            assert!(after_health.up);
            assert!(!after_health.actionable);
            assert_eq!(after_health.locked, None);
            task.abort();
        });
    }
}
