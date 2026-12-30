//! Live video as H.264.
//!
//! The device runner encodes H.264 on the phone (`GET /h264` on its MJPEG
//! port, see runner/README.md): the daemon passes those access units through
//! to every subscriber, ~0.4–2 Mbit/s and no decode or encode on the Mac.
//!
//! WebDriverAgent and older runners only serve MJPEG: every frame a full
//! JPEG, ~55–120 KiB at 660×1434, which is 12–40 Mbit/s at 28 fps. For those
//! this module transcodes: one upstream MJPEG connection per daemon, each
//! JPEG decoded (zune-jpeg) and re-encoded on the Mac's hardware encoder
//! (VideoToolbox), and the encoded access units fanned out to every
//! subscriber. Only this path keeps the newest JPEG for `live_frame`.
//!
//! The encoder runs only while somebody watches. A new subscriber forces an
//! IDR so its decoder has an entry point, and a slow encoder never queues:
//! only the newest JPEG waits for it, older ones are dropped.
//!
//! Two viewing modes ([`VideoMode`], `?mode=performance|quality` on
//! `/agent/h264` and `/agent/mjpeg`): performance (half size, ≤30 fps,
//! ~1.5 Mbit/s) is the default; quality asks the runner for full size, up to
//! 60 fps and ~10 Mbit/s. One upstream serves every viewer, so it runs in
//! quality while any quality viewer is connected and drops back when the last
//! one leaves.
//!
//! A mode the phone cannot stream falls back to the other one: an upstream
//! that yields no frame within [`FIRST_FRAME_TIMEOUT`] marks its mode failed
//! for [`MODE_FAILURE_TTL`] ([`ModeFailures`]), and the hub reconnects in the
//! other mode. Viewers keep their connection and just get the other size (a
//! keyframe carries the new SPS). An iPhone X on iOS 16 answered
//! `mode=quality` with no frames at all while performance streamed fine.
//!
//! Wire format of `GET /agent/h264` (see [`frame_message`]): a stream of
//! messages, each `[u32 BE length of the rest][u8 flags][u64 BE pts µs][Annex-B
//! access unit]`, flags bit 0 = keyframe. Keyframes carry SPS and PPS in-band,
//! so a client can derive the codec string from the SPS and start decoding at
//! any keyframe.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;

/// One encoded access unit.
#[derive(Debug, Clone)]
pub struct H264Frame {
    /// Annex-B bytes; SPS+PPS+IDR on keyframes.
    pub data: Bytes,
    pub keyframe: bool,
    pub pts_micros: u64,
}

/// Flags byte, bit 0.
pub const FLAG_KEYFRAME: u8 = 0x01;

/// A keyframe with its SPS rewritten so decoders show every frame at once
/// (see [`crate::h264sps`]). The SPS is the same on every keyframe of a
/// stream, so the last rewrite is reused.
fn low_delay(mut frame: H264Frame) -> H264Frame {
    if !frame.keyframe {
        return frame;
    }
    thread_local! {
        static LAST: std::cell::RefCell<Option<(Bytes, Bytes)>> = const { std::cell::RefCell::new(None) };
    }
    let cached = LAST.with(|last| {
        last.borrow()
            .as_ref()
            .filter(|(input, _)| *input == frame.data)
            .map(|(_, output)| output.clone())
    });
    if let Some(output) = cached {
        frame.data = output;
        return frame;
    }
    if let Some(rewritten) = crate::h264sps::low_delay_access_unit(&frame.data) {
        let rewritten = Bytes::from(rewritten);
        LAST.with(|last| *last.borrow_mut() = Some((frame.data.clone(), rewritten.clone())));
        frame.data = rewritten;
    }
    frame
}

/// How a viewer wants the live screen: small and cheap, or sharp.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VideoMode {
    /// Half size, up to 30 fps, ~1.5 Mbit/s; unchanged frames are skipped.
    #[default]
    Performance,
    /// Full size, as many frames as the phone captures (up to 60), ~10 Mbit/s.
    Quality,
    /// A third of the size, 12 fps, ~0.3 Mbit/s: for a viewer on a slow link
    /// (the app asks for it over the relay). Only while every viewer wants it.
    Saver,
}

impl VideoMode {
    /// `quality` (or `画质`) is quality; anything else, including nothing, is
    /// performance.
    pub fn parse(value: Option<&str>) -> Self {
        match value.map(str::trim) {
            Some(v) if v.eq_ignore_ascii_case("quality") || v == "画质" => Self::Quality,
            Some(v) if v.eq_ignore_ascii_case("saver") || v == "省流" => Self::Saver,
            _ => Self::Performance,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Performance => "performance",
            Self::Quality => "quality",
            Self::Saver => "saver",
        }
    }

    /// The runner's `/h264` query. `performance_kbps` is the configured
    /// performance bitrate (`IPHONE_USE_H264_KBPS`); quality keeps the
    /// runner's own preset.
    pub fn runner_query(self, performance_kbps: u32) -> String {
        match self {
            Self::Performance => format!("mode=performance&kbps={performance_kbps}"),
            Self::Quality => "mode=quality".to_string(),
            // The runner's performance preset with its explicit overrides.
            Self::Saver => format!("mode=performance&kbps={}&fps=12&scale=33", performance_kbps.min(SAVER_KBPS)),
        }
    }

    /// `(framerate, scaling %, JPEG quality)` for an MJPEG upstream.
    pub fn mjpeg_settings(self) -> (u32, u32, u32) {
        match self {
            Self::Performance => (30, 50, 60),
            Self::Quality => (30, 100, 85),
            Self::Saver => (12, 33, 50),
        }
    }

    /// Bitrate for the Mac-side encoder (the MJPEG transcode path).
    fn transcode_bitrate(self, performance_bitrate: u32) -> u32 {
        match self {
            Self::Performance => performance_bitrate,
            Self::Quality => performance_bitrate.max(8_000_000),
            Self::Saver => performance_bitrate.min(SAVER_KBPS * 1000),
        }
    }
}

/// Saver's bitrate cap, kbit/s: fits a weak cellular link (0.7 Mbit/s measured).
const SAVER_KBPS: u32 = 300;

/// How long a new upstream connection may go without a frame before its mode
/// counts as failed. The runner forces a keyframe for every new connection and
/// sends a heartbeat frame every second on a still screen, so a healthy stream
/// has its first frame well inside this.
pub const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(3);
/// A failed mode is not asked for again for this long (unless the other mode
/// fails too); then it is retried, so a runner that was replaced gets its
/// chance.
pub const MODE_FAILURE_TTL: Duration = Duration::from_secs(600);

/// Which modes recently produced no frame on this upstream.
#[derive(Debug, Default)]
pub struct ModeFailures {
    performance: Option<std::time::Instant>,
    quality: Option<std::time::Instant>,
}

impl ModeFailures {
    fn slot(&mut self, mode: VideoMode) -> &mut Option<std::time::Instant> {
        match mode {
            // Saver is the runner's performance preset: it fails with it.
            VideoMode::Performance | VideoMode::Saver => &mut self.performance,
            VideoMode::Quality => &mut self.quality,
        }
    }

    fn failed(&self, mode: VideoMode, now: std::time::Instant) -> bool {
        let at = match mode {
            VideoMode::Performance | VideoMode::Saver => self.performance,
            VideoMode::Quality => self.quality,
        };
        at.is_some_and(|at| now.saturating_duration_since(at) < MODE_FAILURE_TTL)
    }

    /// `mode` produced no frame. Returns true when this is news (it was not
    /// already marked), so the caller logs once per failure.
    pub fn mark_failed(&mut self, mode: VideoMode, now: std::time::Instant) -> bool {
        let fresh = !self.failed(mode, now);
        *self.slot(mode) = Some(now);
        fresh
    }

    /// `mode` streamed a frame: it works.
    pub fn mark_ok(&mut self, mode: VideoMode) {
        *self.slot(mode) = None;
    }

    /// The mode to ask the upstream for when viewers want `wanted`: the other
    /// one while `wanted` is marked failed and the other is not. With both
    /// failed, the wanted one (nothing better to offer).
    pub fn resolve(&self, wanted: VideoMode, now: std::time::Instant) -> VideoMode {
        let other = match wanted {
            VideoMode::Performance | VideoMode::Saver => VideoMode::Quality,
            VideoMode::Quality => VideoMode::Performance,
        };
        if self.failed(wanted, now) && !self.failed(other, now) {
            other
        } else {
            wanted
        }
    }
}

/// Serialize one frame for the `/agent/h264` stream.
pub fn frame_message(frame: &H264Frame) -> Bytes {
    let rest = 1 + 8 + frame.data.len();
    let mut out = Vec::with_capacity(4 + rest);
    out.extend_from_slice(&(rest as u32).to_be_bytes());
    out.push(if frame.keyframe { FLAG_KEYFRAME } else { 0 });
    out.extend_from_slice(&frame.pts_micros.to_be_bytes());
    out.extend_from_slice(&frame.data);
    Bytes::from(out)
}

// ---------------------------------------------------------------------------
// MJPEG splitting
// ---------------------------------------------------------------------------

/// Splits a `multipart/x-mixed-replace` MJPEG byte stream into JPEG frames.
///
/// runner labels every part with `Content-Length`, which is the exact and cheap
/// path. A part without one falls back to scanning for the JPEG end marker
/// (`FF D9`), which entropy-coded data cannot contain because every `FF` there
/// is followed by a stuffed `00`.
#[derive(Default)]
pub struct MjpegSplitter {
    buf: Vec<u8>,
}

/// Upper bound on buffered bytes, so a stream that never yields a frame (a
/// misconfigured upstream) cannot grow the buffer without limit.
const MAX_BUFFERED: usize = 8 * 1024 * 1024;

impl MjpegSplitter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed bytes; returns every complete JPEG they finished.
    pub fn push(&mut self, chunk: &[u8]) -> Vec<Bytes> {
        self.buf.extend_from_slice(chunk);
        let mut frames = Vec::new();
        while let Some(frame) = self.next_frame() {
            frames.push(frame);
        }
        if self.buf.len() > MAX_BUFFERED {
            self.buf.clear();
        }
        frames
    }

    fn next_frame(&mut self) -> Option<Bytes> {
        let soi = find(&self.buf, &[0xFF, 0xD8])?;
        // Headers of the part this JPEG belongs to: the text between the last
        // blank line before the SOI and the SOI itself.
        let length = content_length(&self.buf[..soi]);
        let end = match length {
            Some(len) if soi + len <= self.buf.len() => soi + len,
            Some(_) => return None, // wait for the rest of the part
            None => soi + 2 + find(&self.buf[soi + 2..], &[0xFF, 0xD9])? + 2,
        };
        let frame = Bytes::copy_from_slice(&self.buf[soi..end]);
        self.buf.drain(..end);
        Some(frame)
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// `Content-Length` of the most recent part header in `headers`, if any.
fn content_length(headers: &[u8]) -> Option<usize> {
    let text = String::from_utf8_lossy(headers);
    let part = text.rsplit("--").next().unwrap_or(&text);
    part.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.trim()
            .eq_ignore_ascii_case("content-length")
            .then(|| value.trim().parse().ok())
            .flatten()
    })
}

// ---------------------------------------------------------------------------
// The hub: one upstream, one encoder, many subscribers
// ---------------------------------------------------------------------------

/// How long the pipeline lingers after its last subscriber leaves, so a page
/// reload does not tear down and rebuild the encoder.
const IDLE_LINGER: Duration = Duration::from_secs(10);

#[derive(Default)]
struct VideoPrivacy {
    until: Option<std::time::Instant>,
    generation: u64,
    viewers: Arc<AtomicUsize>,
}

impl VideoPrivacy {
    fn permits(&self, generation: u64) -> bool {
        self.generation == generation && self.until.is_none_or(|until| until <= std::time::Instant::now())
    }
}

/// The asynchronous VideoToolbox callback retains this fence, so a queued
/// encoded frame cannot outlive a private on/off transition and reach a new viewer.
#[derive(Clone)]
struct FrameSink {
    tx: tokio::sync::broadcast::Sender<H264Frame>,
    privacy: Arc<Mutex<VideoPrivacy>>,
    generation: u64,
}

impl FrameSink {
    fn send(&self, frame: H264Frame) -> bool {
        let privacy = self.privacy.lock().unwrap_or_else(|e| e.into_inner());
        if !privacy.permits(self.generation) { return false; }
        let _ = self.tx.send(frame);
        true
    }
}

pub struct VideoHub {
    mjpeg_url: String,
    tx: tokio::sync::broadcast::Sender<H264Frame>,
    subscribers: Arc<AtomicUsize>,
    /// Subscribers that asked for [`VideoMode::Quality`] (also counted in
    /// `subscribers`).
    quality_subscribers: Arc<AtomicUsize>,
    saver_subscribers: Arc<AtomicUsize>,
    force_idr: Arc<AtomicBool>,
    /// Modes that produced no frame on the runner's own H.264 (see
    /// [`ModeFailures`]).
    mode_failures: Mutex<ModeFailures>,
    /// Wakes the passthrough loop as soon as a keyframe is asked for or a
    /// viewer arrives, instead of at its next read timeout (up to 1 s on a
    /// still screen, where the runner sends one frame a second).
    wake: tokio::sync::Notify,
    running: Mutex<bool>,
    bitrate: u32,
    /// The live frame's content band is one flat colour (checked every few
    /// frames while someone watches). See [`crate::redaction`].
    frame_blank: Arc<AtomicBool>,
    /// Daemon verdict: the blank frame is a screen the app hides from
    /// capture (its tree has labelled content), not an empty one.
    capture_redacted: AtomicBool,
    /// When the verdict was last decided, and whether a check is running.
    verdict_at: Mutex<Option<std::time::Instant>>,
    verdict_running: AtomicBool,
    /// The newest upstream JPEG and when it arrived, while the pipeline runs.
    latest_jpeg: Mutex<Option<(Bytes, std::time::Instant)>>,
    /// The screen is private until then (see [`VideoHub::hide_until`]).
    privacy: Arc<Mutex<VideoPrivacy>>,
}

/// Keeps a subscription counted; dropping it lets the pipeline wind down.
pub struct Subscription {
    pub frames: tokio::sync::broadcast::Receiver<H264Frame>,
    subscribers: Arc<AtomicUsize>,
    privacy_viewers: Arc<AtomicUsize>,
    quality: Option<Arc<AtomicUsize>>,
    saver: Option<Arc<AtomicUsize>>,
}

impl Drop for Subscription {
    fn drop(&mut self) {
        if let Some(quality) = &self.quality {
            quality.fetch_sub(1, Ordering::AcqRel);
        }
        if let Some(saver) = &self.saver {
            saver.fetch_sub(1, Ordering::AcqRel);
        }
        self.subscribers.fetch_sub(1, Ordering::AcqRel);
        self.privacy_viewers.fetch_sub(1, Ordering::AcqRel);
    }
}

impl VideoHub {
    pub fn new(mjpeg_url: String) -> Arc<Self> {
        let bitrate = std::env::var("IPHONE_USE_H264_KBPS")
            .ok()
            .and_then(|v| v.trim().parse::<u32>().ok())
            .filter(|kbps| (300..=20_000).contains(kbps))
            .unwrap_or(1_500)
            * 1000;
        let (tx, _) = tokio::sync::broadcast::channel(64);
        Arc::new(Self {
            mjpeg_url,
            tx,
            subscribers: Arc::new(AtomicUsize::new(0)),
            quality_subscribers: Arc::new(AtomicUsize::new(0)),
            saver_subscribers: Arc::new(AtomicUsize::new(0)),
            force_idr: Arc::new(AtomicBool::new(true)),
            mode_failures: Mutex::new(ModeFailures::default()),
            wake: tokio::sync::Notify::new(),
            running: Mutex::new(false),
            bitrate,
            frame_blank: Arc::new(AtomicBool::new(false)),
            capture_redacted: AtomicBool::new(false),
            verdict_at: Mutex::new(None),
            verdict_running: AtomicBool::new(false),
            latest_jpeg: Mutex::new(None),
            privacy: Arc::new(Mutex::new(VideoPrivacy::default())),
        })
    }

    /// Someone is watching and the picture they get is blank.
    pub fn watching_a_blank_frame(&self) -> bool {
        self.subscribers.load(Ordering::Acquire) > 0 && self.frame_blank.load(Ordering::Acquire)
    }

    /// The current verdict, reset as soon as the picture is no longer blank.
    pub fn capture_redacted(&self) -> bool {
        self.watching_a_blank_frame() && self.capture_redacted.load(Ordering::Acquire)
    }

    /// Claim the right to decide the verdict again: the frame is blank and the
    /// last decision is older than `max_age`. Returns false when a check is
    /// already running or none is due.
    pub fn begin_verdict(&self, max_age: Duration) -> bool {
        if !self.watching_a_blank_frame() {
            return false;
        }
        let due = self
            .verdict_at
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_none_or(|at| at.elapsed() >= max_age);
        due && self
            .verdict_running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    pub fn finish_verdict(&self, redacted: Option<bool>) {
        if let Some(redacted) = redacted {
            self.capture_redacted.store(redacted, Ordering::Release);
            *self.verdict_at.lock().unwrap_or_else(|e| e.into_inner()) =
                Some(std::time::Instant::now());
        }
        self.verdict_running.store(false, Ordering::Release);
    }

    /// The live frame, when it is current enough to stand in for a runner
    /// screenshot: it arrived within the last half second (runner streams even a
    /// still screen), and later than `not_before` — the last action sent, plus
    /// the stream's own lag — so it shows the screen after that action.
    /// `None` while nobody watches, and for a blank picture, which the
    /// screenshot path has to look at itself.
    pub fn live_frame(&self, not_before: Option<std::time::Instant>) -> Option<Bytes> {
        self.live_frame_at(not_before).map(|(frame, _)| frame)
    }

    pub(crate) fn live_frame_at(&self, not_before: Option<std::time::Instant>) -> Option<(Bytes, std::time::Instant)> {
        const STREAM_LAG: Duration = Duration::from_millis(300);
        const MAX_AGE: Duration = Duration::from_millis(500);
        if !*self.running.lock().unwrap_or_else(|e| e.into_inner())
            || self.frame_blank.load(Ordering::Acquire)
        {
            return None;
        }
        let privacy = self.privacy.lock().unwrap_or_else(|e| e.into_inner());
        if !privacy.permits(privacy.generation) { return None; }
        let latest = self.latest_jpeg.lock().unwrap_or_else(|e| e.into_inner());
        let (jpeg, at) = latest.as_ref()?;
        let after_action = not_before.is_none_or(|sent| *at > sent + STREAM_LAG);
        (at.elapsed() < MAX_AGE && after_action).then(|| (jpeg.clone(), *at))
    }

    /// Whether this build can serve H.264. The Mac can always (it transcodes
    /// with VideoToolbox when the runner cannot encode); the on-phone daemon
    /// only passes the runner's own H.264 through, which our runner serves.
    pub fn supported() -> bool {
        cfg!(target_os = "macos") || (cfg!(target_os = "ios") && passthrough_enabled())
    }

    /// The mode viewers ask for: quality while any viewer wants it, saver
    /// only while every viewer does (one slow viewer never blurs the rest).
    pub fn wanted_mode(&self) -> VideoMode {
        let savers = self.saver_subscribers.load(Ordering::Acquire);
        if self.quality_subscribers.load(Ordering::Acquire) > 0 {
            VideoMode::Quality
        } else if savers > 0 && savers >= self.subscribers.load(Ordering::Acquire) {
            VideoMode::Saver
        } else {
            VideoMode::Performance
        }
    }

    /// The mode the upstream should run in: the wanted one, unless it
    /// recently produced no frame and the other one did not.
    pub fn effective_mode(&self) -> VideoMode {
        self.mode_failures
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .resolve(self.wanted_mode(), std::time::Instant::now())
    }

    /// Subscribe to the encoded stream, starting the pipeline if needed.
    pub fn subscribe(self: &Arc<Self>, mode: VideoMode) -> Subscription {
        let (privacy_viewers, visible) = {
            let privacy = self.privacy.lock().unwrap_or_else(|e| e.into_inner());
            let visible = privacy.permits(privacy.generation);
            // A subscription refused while private never becomes authority
            // merely because the deadline later expires.
            let viewers = if visible {privacy.viewers.clone()} else {Arc::new(AtomicUsize::new(0))};
            viewers.fetch_add(1, Ordering::AcqRel);
            (viewers, visible)
        };
        let frames = self.tx.subscribe();
        let quality = (mode == VideoMode::Quality).then(|| {
            self.quality_subscribers.fetch_add(1, Ordering::AcqRel);
            Arc::clone(&self.quality_subscribers)
        });
        let saver = (mode == VideoMode::Saver).then(|| {
            self.saver_subscribers.fetch_add(1, Ordering::AcqRel);
            Arc::clone(&self.saver_subscribers)
        });
        self.subscribers.fetch_add(1, Ordering::AcqRel);
        // The newcomer's decoder needs an entry point now, not at the next GOP.
        self.force_idr.store(true, Ordering::Release);
        self.wake.notify_one();
        let mut running = self.running.lock().unwrap_or_else(|e| e.into_inner());
        if !*running && visible {
            *running = true;
            let hub = Arc::clone(self);
            tokio::spawn(async move {
                // `run` clears `running` itself, under the lock, at the moment
                // it decides to stop; clearing it here could clobber a pipeline
                // a newer subscriber already started.
                if let Err(error) = hub.run().await {
                    tracing::warn!("h264 pipeline stopped: {error:#}");
                }
            });
        }
        Subscription {
            frames,
            subscribers: Arc::clone(&self.subscribers),
            privacy_viewers,
            quality,
            saver,
        }
    }

    /// Ask for an IDR on the next encoded frame (a subscriber fell behind).
    pub fn request_keyframe(&self) {
        self.force_idr.store(true, Ordering::Release);
        self.wake.notify_one();
    }

    pub fn subscriber_count(&self) -> usize {
        self.subscribers.load(Ordering::Acquire)
    }

    async fn run(self: Arc<Self>) -> anyhow::Result<()> {
        loop {
            let generation = self.privacy_generation();
            let result = self.pipeline(generation).await;
            if result.is_err() { self.mark_stopped(); }
            // A viewer may arrive after the hold is lifted but before this old
            // producer has drained. Restart once, under the same running gate;
            // do not leave that viewer waiting for the inactivity timeout.
            if self.privacy_generation() != generation && self.current_privacy_has_viewers() {
                let mut running = self.running.lock().unwrap_or_else(|e| e.into_inner());
                if !*running {
                    *running = true;
                    drop(running);
                    continue;
                }
            }
            return result;
        }
    }

    fn mark_stopped(&self) {
        let mut running = self.running.lock().unwrap_or_else(|e| e.into_inner());
        *running = false;
        *self.latest_jpeg.lock().unwrap_or_else(|e| e.into_inner()) = None;
        // No picture any more: nothing is blank, nothing is redacted.
        self.frame_blank.store(false, Ordering::Release);
    }

    async fn pipeline(&self, generation: u64) -> anyhow::Result<()> {
        // The device runner encodes H.264 itself: pass that through and skip
        // the MJPEG decode + Mac re-encode. WebDriverAgent and older runners
        // answer `/h264` with their MJPEG stream; those take the transcode
        // path below.
        if passthrough_enabled() {
            let mut idle_since: Option<std::time::Instant> = None;
            loop {
                match self.passthrough_in_epoch(&mut idle_since, generation).await {
                    Passthrough::Stopped => return Ok(()),
                    Passthrough::Unsupported => break,
                    // A viewer switched modes, or the mode yielded no frame:
                    // reconnect at once with the (new) effective one.
                    Passthrough::ModeChanged | Passthrough::NoFrames => {}
                    Passthrough::Lost => {
                        tokio::time::sleep(Duration::from_millis(500)).await;
                        if self.should_stop_in_epoch(&mut idle_since, generation) { return Ok(()); }
                    }
                }
            }
        }
        self.transcode(generation).await
    }

    /// Relay the runner's own H.264 (`GET /h264` on its MJPEG port, framed
    /// exactly like `/agent/h264`) until nobody watches or the stream ends.
    #[cfg(test)]
    async fn passthrough(&self, idle_since: &mut Option<std::time::Instant>) -> Passthrough {
        self.passthrough_in_epoch(idle_since, self.privacy_generation()).await
    }

    async fn passthrough_in_epoch(&self, idle_since: &mut Option<std::time::Instant>, generation: u64) -> Passthrough {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        if self.should_stop_in_epoch(idle_since, generation) { return Passthrough::Stopped; }
        let sink = self.frame_sink(generation);
        let Some((host, port)) = reqwest::Url::parse(&self.mjpeg_url)
            .ok()
            .and_then(|url| Some((url.host_str()?.to_string(), url.port_or_known_default()?)))
        else {
            return Passthrough::Unsupported;
        };
        let connect = tokio::time::timeout(
            Duration::from_secs(3),
            tokio::net::TcpStream::connect((host.as_str(), port)),
        )
        .await;
        let Ok(Ok(mut stream)) = connect else {
            return Passthrough::Lost;
        };
        if self.should_stop_in_epoch(idle_since, generation) { return Passthrough::Stopped; }
        let _ = stream.set_nodelay(true);
        let mode = self.effective_mode();
        let target = format!("/h264?{}", mode.runner_query(self.bitrate / 1000));
        let request = format!(
            "GET {target} HTTP/1.1\r\nHost: {host}:{port}\r\n{}\r\n",
            crate::runner_token::header_line(
                crate::runner_token::instance_source(),
                "GET",
                &target,
                b""
            )
        );
        if stream.write_all(request.as_bytes()).await.is_err() {
            return Passthrough::Lost;
        }
        let connected_at = std::time::Instant::now();

        // Response head: the runner marks its H.264 stream; anything else
        // (an MJPEG multipart answer) means this upstream cannot do it.
        let mut buf: Vec<u8> = Vec::with_capacity(16 * 1024);
        let head_end = loop {
            if let Some(end) = find(&buf, b"\r\n\r\n") {
                break end + 4;
            }
            if buf.len() > 16 * 1024 {
                return Passthrough::Unsupported;
            }
            let mut chunk = [0u8; 4096];
            match tokio::time::timeout(Duration::from_secs(5), stream.read(&mut chunk)).await {
                Ok(Ok(n)) if n > 0 => buf.extend_from_slice(&chunk[..n]),
                // Accepted and silent for seconds: as good as no frame.
                Err(_) => return self.no_frames(mode),
                _ => return Passthrough::Lost,
            }
        };
        let head = String::from_utf8_lossy(&buf[..head_end]).to_ascii_lowercase();
        if !(head.starts_with("http/1.0 200") || head.starts_with("http/1.1 200"))
            || !head.contains("x-video-format: iphone-use-h264-annexb-v1")
        {
            return Passthrough::Unsupported;
        }
        buf.drain(..head_end);
        tracing::info!(
            "h264: passing the device runner's own H.264 through ({})",
            mode.as_str()
        );
        // No JPEG frames on this path: screenshots go to the runner.
        *self.latest_jpeg.lock().unwrap_or_else(|e| e.into_inner()) = None;

        let mut chunk = vec![0u8; 64 * 1024];
        let mut streamed = false;
        loop {
            while let Some((frame, blank)) = take_message(&mut buf) {
                self.frame_blank.store(blank, Ordering::Release);
                if !sink.send(low_delay(frame)) { self.mark_stopped(); return Passthrough::Stopped; }
                if !streamed {
                    streamed = true;
                    self.mode_failures
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .mark_ok(mode);
                }
            }
            if self.should_stop_in_epoch(idle_since, generation) {
                return Passthrough::Stopped;
            }
            if !streamed && connected_at.elapsed() >= FIRST_FRAME_TIMEOUT {
                return self.no_frames(mode);
            }
            if self.effective_mode() != mode {
                // The new connection starts with a keyframe for everyone.
                return Passthrough::ModeChanged;
            }
            // A new or lagging viewer needs an entry point: any byte asks the
            // runner for a keyframe.
            if self.force_idr.swap(false, Ordering::AcqRel) && stream.write_all(b"K").await.is_err()
            {
                return Passthrough::Lost;
            }
            let read = tokio::select! {
                read = tokio::time::timeout(Duration::from_secs(1), stream.read(&mut chunk)) => read,
                // A keyframe request or a new viewer: handle it at the top of the loop.
                () = self.wake.notified() => continue,
            };
            match read {
                // Closed without ever sending a frame, after the grace: the
                // mode does not work here. Sooner, it is a restart.
                Ok(Ok(0)) | Ok(Err(_))
                    if !streamed && connected_at.elapsed() >= FIRST_FRAME_TIMEOUT =>
                {
                    return self.no_frames(mode)
                }
                Ok(Ok(0)) | Ok(Err(_)) => return Passthrough::Lost,
                Ok(Ok(n)) => buf.extend_from_slice(&chunk[..n]),
                Err(_) => {} // a still screen sends little; check viewers again
            }
            if buf.len() > MAX_BUFFERED {
                return Passthrough::Lost;
            }
        }
    }

    /// `mode` produced no frame on this upstream: mark it failed (logging
    /// once) so the next connection uses the other mode.
    fn no_frames(&self, mode: VideoMode) -> Passthrough {
        let now = std::time::Instant::now();
        let (fresh, next) = {
            let mut failures = self.mode_failures.lock().unwrap_or_else(|e| e.into_inner());
            let fresh = failures.mark_failed(mode, now);
            (fresh, failures.resolve(self.wanted_mode(), now))
        };
        if fresh {
            tracing::warn!(
                "h264: the runner sent no {} frame in {} s; streaming {} instead",
                mode.as_str(),
                FIRST_FRAME_TIMEOUT.as_secs(),
                next.as_str()
            );
        }
        Passthrough::NoFrames
    }

    /// The MJPEG → H.264 path: decode each upstream JPEG and encode it on the
    /// Mac.
    async fn transcode(&self, generation: u64) -> anyhow::Result<()> {
        use futures_util::StreamExt;

        // Latest-wins handoff to the encoder thread: a slow encode drops stale
        // JPEGs instead of queueing them (queueing is latency).
        let slot: Arc<(Mutex<Option<Bytes>>, std::sync::Condvar)> =
            Arc::new((Mutex::new(None), std::sync::Condvar::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let encoder_thread = {
            let slot = Arc::clone(&slot);
            let stop = Arc::clone(&stop);
            let tx = self.frame_sink(generation);
            let force_idr = Arc::clone(&self.force_idr);
            let frame_blank = Arc::clone(&self.frame_blank);
            let bitrate = self.effective_mode().transcode_bitrate(self.bitrate);
            std::thread::Builder::new()
                .name("h264-encoder".into())
                .spawn(move || encoder_loop(slot, stop, tx, force_idr, frame_blank, bitrate))?
        };

        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(3))
            .build()?;
        let mut idle_since: Option<std::time::Instant> = None;
        'outer: loop {
            if self.should_stop_in_epoch(&mut idle_since, generation) { break; }
            if encoder_thread.is_finished() {
                // The encoder could not start (or died): stop, so the next
                // subscriber starts a fresh pipeline instead of feeding a
                // thread that is gone.
                // `run` owns the error transition. Clearing here as well
                // could let a new producer start before `run` clears it again.
                anyhow::bail!("the H.264 encoder stopped");
            }
            // A relay that accepts the connection but never answers must not
            // hold the pipeline past its last viewer.
            let sent = tokio::time::timeout(
                Duration::from_secs(5),
                crate::runner_token::send(
                    client.get(&self.mjpeg_url),
                    crate::runner_token::instance_source(),
                ),
            )
            .await;
            let response = match sent {
                Ok(Ok(response)) if response.status().is_success() => response,
                outcome => {
                    match outcome {
                        Ok(Ok(response)) => {
                            tracing::debug!("h264: MJPEG upstream answered {}", response.status())
                        }
                        Ok(Err(error)) => {
                            tracing::debug!("h264: MJPEG upstream unreachable: {error:#}")
                        }
                        Err(_) => tracing::debug!("h264: MJPEG upstream sent no headers in 5 s"),
                    }
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    if self.should_stop_in_epoch(&mut idle_since, generation) {
                        break;
                    }
                    continue;
                }
            };
            let mut body = response.bytes_stream();
            let mut splitter = MjpegSplitter::new();
            loop {
                let next = tokio::time::timeout(Duration::from_secs(1), body.next()).await;
                if self.should_stop_in_epoch(&mut idle_since, generation) {
                    break 'outer;
                }
                if encoder_thread.is_finished() {
                    break; // the check at the top of the outer loop stops us
                }
                let chunk = match next {
                    Ok(Some(Ok(chunk))) => chunk,
                    Ok(Some(Err(_))) | Ok(None) => break, // reconnect
                    Err(_) => continue,                   // a static screen sends slowly
                };
                if let Some(jpeg) = splitter.push(&chunk).pop() {
                    if !self.remember_live_jpeg(generation, jpeg.clone()) {
                        self.mark_stopped();
                        break 'outer;
                    }
                    let (lock, ready) = &*slot;
                    *lock.lock().unwrap_or_else(|e| e.into_inner()) = Some(jpeg);
                    ready.notify_one();
                }
            }
        }
        stop.store(true, Ordering::Release);
        slot.1.notify_one();
        let _ = tokio::task::spawn_blocking(move || encoder_thread.join()).await;
        Ok(())
    }

    /// True once nobody has watched for [`IDLE_LINGER`] — and then the
    /// pipeline is already marked stopped. The decision and the mark happen
    /// under the `running` lock, which `subscribe` takes after counting
    /// itself: a newcomer either keeps this pipeline alive or finds it
    /// stopped and starts its own, never attaches to one that is leaving.
    /// The person is signing in on the phone until `until` (a private hold):
    /// stop capturing now rather than after [`IDLE_LINGER`], and drop the
    /// newest frame so a screenshot taken later cannot be served from it.
    /// `None` lifts it early.
    pub fn hide_until(&self, until: Option<std::time::Instant>) {
        let mut privacy = self.privacy.lock().unwrap_or_else(|e| e.into_inner());
        let now = std::time::Instant::now();
        let was_private = privacy.until.is_some_and(|deadline| deadline > now);
        let will_be_private = until.is_some_and(|deadline| deadline > now);
        let changed = privacy.until != until && (was_private || will_be_private);
        privacy.until = until;
        if changed {
            privacy.generation = privacy.generation.wrapping_add(1);
            privacy.viewers = Arc::new(AtomicUsize::new(0));
            *self.latest_jpeg.lock().unwrap_or_else(|e| e.into_inner()) = None;
            self.wake.notify_one();
        }
    }

    fn privacy_generation(&self) -> u64 {
        self.privacy.lock().unwrap_or_else(|e| e.into_inner()).generation
    }

    fn current_privacy_has_viewers(&self) -> bool {
        let privacy = self.privacy.lock().unwrap_or_else(|e| e.into_inner());
        privacy.permits(privacy.generation) && privacy.viewers.load(Ordering::Acquire) > 0
    }

    fn frame_sink(&self, generation: u64) -> FrameSink {
        FrameSink { tx:self.tx.clone(), privacy:self.privacy.clone(), generation }
    }

    fn remember_live_jpeg(&self, generation: u64, jpeg: Bytes) -> bool {
        let privacy = self.privacy.lock().unwrap_or_else(|e| e.into_inner());
        if !privacy.permits(generation) { return false; }
        *self.latest_jpeg.lock().unwrap_or_else(|e| e.into_inner()) = Some((jpeg, std::time::Instant::now()));
        true
    }

    #[cfg(test)]
    fn should_stop(&self, idle_since: &mut Option<std::time::Instant>) -> bool {
        self.should_stop_in_epoch(idle_since, self.privacy_generation())
    }

    fn should_stop_in_epoch(&self, idle_since: &mut Option<std::time::Instant>, generation: u64) -> bool {
        let (permitted, viewers) = {
            let privacy = self.privacy.lock().unwrap_or_else(|e| e.into_inner());
            (privacy.permits(generation), privacy.viewers.load(Ordering::Acquire))
        };
        if !permitted {
            self.mark_stopped();
            return true;
        }
        if viewers > 0 {
            *idle_since = None;
            return false;
        }
        let since = idle_since.get_or_insert_with(std::time::Instant::now);
        if since.elapsed() < IDLE_LINGER {
            return false;
        }
        let mut running = self.running.lock().unwrap_or_else(|e| e.into_inner());
        let privacy = self.privacy.lock().unwrap_or_else(|e| e.into_inner());
        if privacy.permits(generation) && privacy.viewers.load(Ordering::Acquire) > 0 {
            *idle_since = None;
            return false;
        }
        *running = false;
        self.frame_blank.store(false, Ordering::Release);
        true
    }
}

/// How one passthrough attempt ended.
enum Passthrough {
    /// Nobody watches any more; the pipeline is marked stopped.
    Stopped,
    /// The upstream does not serve H.264 (WebDriverAgent, an older runner).
    Unsupported,
    /// Connection refused, dropped or stalled; try again.
    Lost,
    /// The effective [`VideoMode`] changed; reconnect with the new one.
    ModeChanged,
    /// Connected, but no frame came within [`FIRST_FRAME_TIMEOUT`]; the mode
    /// is marked failed, reconnect in whatever is effective now.
    NoFrames,
}

/// Runner flag: the frame's content band is one flat colour.
const FLAG_BLANK: u8 = 0x02;

/// `IPHONE_USE_H264_PASSTHROUGH=0` always re-encodes on the Mac.
fn passthrough_enabled() -> bool {
    std::env::var("IPHONE_USE_H264_PASSTHROUGH").map_or(true, |value| value.trim() != "0")
}

/// One complete runner message off the front of `buf`: the frame and its
/// blank flag. `None` until the whole message has arrived.
fn take_message(buf: &mut Vec<u8>) -> Option<(H264Frame, bool)> {
    if buf.len() < 4 {
        return None;
    }
    let rest = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
    if buf.len() < 4 + rest {
        return None;
    }
    let message: Vec<u8> = buf.drain(..4 + rest).collect();
    if rest < 9 {
        return None;
    }
    let flags = message[4];
    let mut pts = [0u8; 8];
    pts.copy_from_slice(&message[5..13]);
    Some((
        H264Frame {
            data: Bytes::copy_from_slice(&message[13..]),
            keyframe: flags & FLAG_KEYFRAME != 0,
            pts_micros: u64::from_be_bytes(pts),
        },
        flags & FLAG_BLANK != 0,
    ))
}

/// Decode the newest JPEG, encode it, repeat until told to stop.
fn encoder_loop(
    slot: Arc<(Mutex<Option<Bytes>>, std::sync::Condvar)>,
    stop: Arc<AtomicBool>,
    tx: FrameSink,
    force_idr: Arc<AtomicBool>,
    frame_blank: Arc<AtomicBool>,
    bitrate: u32,
) {
    let started = std::time::Instant::now();
    let mut decoded_frames: u64 = 0;
    let mut encoder: Option<imp::Encoder> = None;
    let mut pixels: Vec<u8> = Vec::new();
    loop {
        let jpeg = {
            let (lock, ready) = &*slot;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if stop.load(Ordering::Acquire) {
                    return;
                }
                if let Some(jpeg) = guard.take() {
                    break jpeg;
                }
                guard = ready
                    .wait_timeout(guard, Duration::from_millis(500))
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
            }
        };
        let (width, height) = match decode_bgra(&jpeg, &mut pixels) {
            Ok(size) => size,
            Err(error) => {
                tracing::debug!("h264: undecodable JPEG frame: {error}");
                continue;
            }
        };
        // A few times a second is plenty to notice a protected screen.
        if decoded_frames.is_multiple_of(10) {
            frame_blank.store(
                crate::redaction::band_is_flat(width, height, &pixels),
                Ordering::Release,
            );
        }
        decoded_frames += 1;
        if encoder.as_ref().is_none_or(|e| e.size() != (width, height)) {
            // First frame, or the phone rotated: a new size needs a new session.
            encoder = match imp::Encoder::new(width, height, bitrate, tx.clone()) {
                Ok(encoder) => Some(encoder),
                Err(error) => {
                    tracing::warn!("h264: could not start the encoder: {error:#}");
                    return;
                }
            };
            force_idr.store(true, Ordering::Release);
        }
        let pts = started.elapsed().as_micros() as u64;
        let idr = force_idr.swap(false, Ordering::AcqRel);
        if let Some(encoder) = &encoder {
            encoder.encode_bgra(&pixels, pts, idr);
        }
    }
}

/// Decode a JPEG into tightly packed BGRA; returns `(width, height)`.
fn decode_bgra(jpeg: &[u8], out: &mut Vec<u8>) -> Result<(usize, usize), String> {
    use zune_jpeg::zune_core::colorspace::ColorSpace;
    use zune_jpeg::zune_core::options::DecoderOptions;
    let options = DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::BGRA);
    let reader = zune_jpeg::zune_core::bytestream::ZCursor::new(jpeg);
    let mut decoder = zune_jpeg::JpegDecoder::new_with_options(reader, options);
    decoder.decode_headers().map_err(|e| e.to_string())?;
    let (width, height) = decoder.dimensions().ok_or("no dimensions")?;
    out.resize(width * height * 4, 0);
    decoder.decode_into(out).map_err(|e| e.to_string())?;
    Ok((width, height))
}

#[cfg(not(target_os = "macos"))]
mod imp {
    use super::FrameSink;

    pub struct Encoder;

    impl Encoder {
        pub fn new(
            _width: usize,
            _height: usize,
            _bitrate: u32,
            _tx: FrameSink,
        ) -> anyhow::Result<Self> {
            anyhow::bail!("H.264 encoding needs VideoToolbox (macOS)")
        }
        pub fn size(&self) -> (usize, usize) {
            (0, 0)
        }
        pub fn encode_bgra(&self, _pixels: &[u8], _pts_micros: u64, _keyframe: bool) {}
    }
}

#[cfg(target_os = "macos")]
mod imp {
    //! VideoToolbox H.264 encoder fed with BGRA pixel buffers. The session,
    //! callback and Annex-B conversion follow the encoder the iPhone
    //! Mirroring backend shipped with (hardware-validated), minus the capture.

    use super::{FrameSink, H264Frame};
    use std::ffi::c_void;
    use std::ptr::NonNull;

    use objc2_core_foundation::{
        kCFBooleanFalse, kCFBooleanTrue, kCFTypeDictionaryKeyCallBacks,
        kCFTypeDictionaryValueCallBacks, CFDictionary, CFNumber, CFNumberType, CFRetained,
        CFString, CFType,
    };
    use objc2_core_media::{
        kCMSampleAttachmentKey_NotSync, kCMVideoCodecType_H264, CMBlockBuffer, CMSampleBuffer,
        CMVideoFormatDescriptionGetH264ParameterSetAtIndex,
    };
    use objc2_core_video::{
        kCVPixelFormatType_32BGRA, CVPixelBuffer, CVPixelBufferCreate, CVPixelBufferGetBaseAddress,
        CVPixelBufferGetBytesPerRow, CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags,
        CVPixelBufferUnlockBaseAddress,
    };
    use objc2_video_toolbox::{
        kVTCompressionPropertyKey_AllowFrameReordering, kVTCompressionPropertyKey_AverageBitRate,
        kVTCompressionPropertyKey_ExpectedFrameRate, kVTCompressionPropertyKey_MaxKeyFrameInterval,
        kVTCompressionPropertyKey_ProfileLevel, kVTCompressionPropertyKey_RealTime,
        kVTEncodeFrameOptionKey_ForceKeyFrame, kVTProfileLevel_H264_Main_AutoLevel,
        VTCompressionSession, VTEncodeInfoFlags, VTSessionSetProperty,
    };

    struct Context {
        tx: FrameSink,
    }

    pub struct Encoder {
        session: CFRetained<VTCompressionSession>,
        context: *mut Context,
        width: usize,
        height: usize,
    }

    // SAFETY: the session is only driven from the single encoder thread; the
    // context pointer is freed in Drop after the session is invalidated.
    unsafe impl Send for Encoder {}

    impl Encoder {
        pub fn new(
            width: usize,
            height: usize,
            bitrate: u32,
            tx: FrameSink,
        ) -> anyhow::Result<Self> {
            let context = Box::into_raw(Box::new(Context { tx }));
            let mut out: *mut VTCompressionSession = std::ptr::null_mut();
            let status = unsafe {
                VTCompressionSession::create(
                    None,
                    width as i32,
                    height as i32,
                    kCMVideoCodecType_H264,
                    None,
                    None,
                    None,
                    Some(output_callback),
                    context as *mut c_void,
                    NonNull::new(&mut out).unwrap(),
                )
            };
            if status != 0 || out.is_null() {
                unsafe { drop(Box::from_raw(context)) };
                anyhow::bail!("VTCompressionSessionCreate failed: status={status}");
            }
            let session = unsafe { CFRetained::from_raw(NonNull::new(out).unwrap()) };
            unsafe {
                set_bool(&session, kVTCompressionPropertyKey_RealTime, true)?;
                // B-frames would add a frame of latency for no visible gain.
                set_bool(
                    &session,
                    kVTCompressionPropertyKey_AllowFrameReordering,
                    false,
                )?;
                set_string(
                    &session,
                    kVTCompressionPropertyKey_ProfileLevel,
                    kVTProfileLevel_H264_Main_AutoLevel,
                )?;
                set_int(
                    &session,
                    kVTCompressionPropertyKey_AverageBitRate,
                    bitrate as i32,
                )?;
                set_int(&session, kVTCompressionPropertyKey_ExpectedFrameRate, 30)?;
                // A keyframe every 2 s bounds how long a lost frame smears.
                set_int(&session, kVTCompressionPropertyKey_MaxKeyFrameInterval, 60)?;
                let _ = session.prepare_to_encode_frames();
            }
            Ok(Self {
                session,
                context,
                width,
                height,
            })
        }

        pub fn size(&self) -> (usize, usize) {
            (self.width, self.height)
        }

        /// Encode one tightly packed BGRA frame of this encoder's size.
        pub fn encode_bgra(&self, pixels: &[u8], pts_micros: u64, keyframe: bool) {
            let Some(buffer) = pixel_buffer(self.width, self.height, pixels) else {
                return;
            };
            let pts = objc2_core_media::CMTime {
                value: pts_micros as i64,
                timescale: 1_000_000,
                flags: objc2_core_media::CMTimeFlags(1),
                epoch: 0,
            };
            let invalid = objc2_core_media::CMTime {
                value: 0,
                timescale: 0,
                flags: objc2_core_media::CMTimeFlags(0),
                epoch: 0,
            };
            let properties = keyframe.then(force_keyframe);
            let mut info = VTEncodeInfoFlags(0);
            let status = unsafe {
                self.session.encode_frame(
                    &buffer,
                    pts,
                    invalid,
                    properties.as_deref(),
                    std::ptr::null_mut(),
                    &mut info,
                )
            };
            if status != 0 {
                tracing::debug!("VTCompressionSessionEncodeFrame failed: status={status}");
            }
        }
    }

    impl Drop for Encoder {
        fn drop(&mut self) {
            let invalid = objc2_core_media::CMTime {
                value: 0,
                timescale: 0,
                flags: objc2_core_media::CMTimeFlags(0),
                epoch: 0,
            };
            unsafe {
                let _ = self.session.complete_frames(invalid);
                self.session.invalidate();
                drop(Box::from_raw(self.context));
            }
        }
    }

    /// Copy packed BGRA rows into a new pixel buffer (its rows may be padded).
    fn pixel_buffer(
        width: usize,
        height: usize,
        pixels: &[u8],
    ) -> Option<CFRetained<CVPixelBuffer>> {
        let mut out: *mut CVPixelBuffer = std::ptr::null_mut();
        let status = unsafe {
            CVPixelBufferCreate(
                None,
                width,
                height,
                kCVPixelFormatType_32BGRA,
                None,
                NonNull::new(&mut out).unwrap(),
            )
        };
        if status != 0 || out.is_null() {
            return None;
        }
        let buffer = unsafe { CFRetained::from_raw(NonNull::new(out).unwrap()) };
        unsafe {
            if CVPixelBufferLockBaseAddress(&buffer, CVPixelBufferLockFlags(0)) != 0 {
                return None;
            }
            let base = CVPixelBufferGetBaseAddress(&buffer) as *mut u8;
            let stride = CVPixelBufferGetBytesPerRow(&buffer);
            let row = width * 4;
            if !base.is_null() && stride >= row && pixels.len() >= row * height {
                for y in 0..height {
                    std::ptr::copy_nonoverlapping(
                        pixels.as_ptr().add(y * row),
                        base.add(y * stride),
                        row,
                    );
                }
            }
            CVPixelBufferUnlockBaseAddress(&buffer, CVPixelBufferLockFlags(0));
        }
        Some(buffer)
    }

    extern "C-unwind" fn output_callback(
        output_ref_con: *mut c_void,
        _source_frame_ref_con: *mut c_void,
        status: i32,
        _info_flags: VTEncodeInfoFlags,
        sample_buffer: *mut CMSampleBuffer,
    ) {
        if output_ref_con.is_null() || status != 0 || sample_buffer.is_null() {
            return;
        }
        // SAFETY: the Context outlives the session (freed after invalidate).
        let context = unsafe { &*(output_ref_con as *const Context) };
        // SAFETY: VT guarantees a valid sample for the duration of the call.
        let sample = unsafe { &*sample_buffer };
        match encoded_frame(sample) {
            Ok(frame) => {
                let _ = context.tx.send(super::low_delay(frame));
            }
            Err(error) => tracing::debug!("h264 output: {error}"),
        }
    }

    fn is_keyframe(sample: &CMSampleBuffer) -> bool {
        let Some(array) = (unsafe { sample.sample_attachments_array(false) }) else {
            return true;
        };
        if array.count() == 0 {
            return true;
        }
        let dict = unsafe { array.value_at_index(0) };
        if dict.is_null() {
            return true;
        }
        let dict = unsafe { &*(dict as *const CFDictionary) };
        let key = unsafe { kCMSampleAttachmentKey_NotSync } as *const CFString as *const c_void;
        unsafe { dict.value(key) }.is_null()
    }

    fn encoded_frame(sample: &CMSampleBuffer) -> Result<H264Frame, String> {
        let keyframe = is_keyframe(sample);
        let pts = unsafe { sample.presentation_time_stamp() };
        let pts_micros = if pts.timescale != 0 {
            ((pts.value as i128) * 1_000_000 / pts.timescale as i128).max(0) as u64
        } else {
            0
        };
        let mut sps: &[u8] = &[];
        let mut pps: &[u8] = &[];
        let _format_hold;
        if keyframe {
            let format = unsafe { sample.format_description() }
                .ok_or("keyframe without a format description")?;
            let (mut sps_ptr, mut sps_len) = (std::ptr::null(), 0usize);
            let (mut pps_ptr, mut pps_len) = (std::ptr::null(), 0usize);
            let mut count = 0usize;
            let mut nal_header = 0i32;
            let first = unsafe {
                CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                    &format,
                    0,
                    &mut sps_ptr,
                    &mut sps_len,
                    &mut count,
                    &mut nal_header,
                )
            };
            let second = unsafe {
                CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                    &format,
                    1,
                    &mut pps_ptr,
                    &mut pps_len,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            };
            if first != 0 || second != 0 || sps_ptr.is_null() || pps_ptr.is_null() {
                return Err(format!("parameter sets unavailable: {first}/{second}"));
            }
            if nal_header != 4 {
                return Err(format!("unexpected NAL length size {nal_header}"));
            }
            // SAFETY: valid while `format` is retained, which `_format_hold` does.
            sps = unsafe { std::slice::from_raw_parts(sps_ptr, sps_len) };
            pps = unsafe { std::slice::from_raw_parts(pps_ptr, pps_len) };
            _format_hold = format;
        }
        let block: CFRetained<CMBlockBuffer> =
            unsafe { sample.data_buffer() }.ok_or("sample without data")?;
        let total = unsafe { block.data_length() };
        let mut data: *mut std::os::raw::c_char = std::ptr::null_mut();
        let (mut at_offset, mut total_len) = (0usize, 0usize);
        let status = unsafe { block.data_pointer(0, &mut at_offset, &mut total_len, &mut data) };
        if status != 0 || data.is_null() || at_offset < total {
            return Err(format!("block buffer unreadable: status={status}"));
        }
        // SAFETY: `total` contiguous bytes at `data` for the call duration.
        let avcc = unsafe { std::slice::from_raw_parts(data as *const u8, total) };
        let annex_b = super::avcc_to_annex_b(avcc, keyframe.then_some((sps, pps)))?;
        Ok(H264Frame {
            data: bytes::Bytes::from(annex_b),
            keyframe,
            pts_micros,
        })
    }

    fn force_keyframe() -> CFRetained<CFDictionary> {
        unsafe {
            let key = kVTEncodeFrameOptionKey_ForceKeyFrame as *const CFString as *const c_void;
            let value = kCFBooleanTrue.expect("kCFBooleanTrue") as *const _ as *const c_void;
            let mut keys = [key];
            let mut values = [value];
            CFDictionary::new(
                None,
                keys.as_mut_ptr(),
                values.as_mut_ptr(),
                1,
                &kCFTypeDictionaryKeyCallBacks,
                &kCFTypeDictionaryValueCallBacks,
            )
            .expect("CFDictionaryCreate")
        }
    }

    unsafe fn set_int(
        session: &VTCompressionSession,
        key: &CFString,
        value: i32,
    ) -> anyhow::Result<()> {
        let number = CFNumber::new(
            None,
            CFNumberType::SInt32Type,
            &value as *const i32 as *const c_void,
        )
        .ok_or_else(|| anyhow::anyhow!("CFNumberCreate failed"))?;
        let status = VTSessionSetProperty(session.as_ref(), key, Some(number.as_ref() as &CFType));
        anyhow::ensure!(
            status == 0,
            "VTSessionSetProperty(int) failed: status={status}"
        );
        Ok(())
    }

    unsafe fn set_bool(
        session: &VTCompressionSession,
        key: &CFString,
        value: bool,
    ) -> anyhow::Result<()> {
        let flag = if value {
            kCFBooleanTrue
        } else {
            kCFBooleanFalse
        }
        .ok_or_else(|| anyhow::anyhow!("kCFBoolean missing"))?;
        let status = VTSessionSetProperty(
            session.as_ref(),
            key,
            Some(&*(flag as *const _ as *const CFType)),
        );
        anyhow::ensure!(
            status == 0,
            "VTSessionSetProperty(bool) failed: status={status}"
        );
        Ok(())
    }

    unsafe fn set_string(
        session: &VTCompressionSession,
        key: &CFString,
        value: &CFString,
    ) -> anyhow::Result<()> {
        let status = VTSessionSetProperty(session.as_ref(), key, Some(value as &CFType));
        anyhow::ensure!(
            status == 0,
            "VTSessionSetProperty(string) failed: status={status}"
        );
        Ok(())
    }
}

const START_CODE: [u8; 4] = [0x00, 0x00, 0x00, 0x01];

/// Convert AVCC (`[4-byte BE length][NALU]`…) to Annex-B, prepending SPS and
/// PPS when given (keyframes).
pub fn avcc_to_annex_b(avcc: &[u8], param_sets: Option<(&[u8], &[u8])>) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(avcc.len() + 16);
    if let Some((sps, pps)) = param_sets {
        out.extend_from_slice(&START_CODE);
        out.extend_from_slice(sps);
        out.extend_from_slice(&START_CODE);
        out.extend_from_slice(pps);
    }
    let mut i = 0usize;
    while i + 4 <= avcc.len() {
        let len = u32::from_be_bytes([avcc[i], avcc[i + 1], avcc[i + 2], avcc[i + 3]]) as usize;
        i += 4;
        if len == 0 || i + len > avcc.len() {
            return Err(format!("corrupt AVCC: nal_len={len} at {i}"));
        }
        out.extend_from_slice(&START_CODE);
        out.extend_from_slice(&avcc[i..i + len]);
        i += len;
    }
    if i != avcc.len() {
        return Err(format!("trailing AVCC bytes: {i} of {}", avcc.len()));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_capture_verdict_follows_the_live_picture() {
        let hub = VideoHub::new("http://127.0.0.1:1".into());
        // Nobody watching, nothing blank: no check is due.
        assert!(!hub.begin_verdict(Duration::ZERO));
        hub.subscribers.store(1, Ordering::Release);
        hub.privacy.lock().unwrap().viewers.store(1, Ordering::Release);
        assert!(
            !hub.begin_verdict(Duration::ZERO),
            "a live picture needs no verdict"
        );
        hub.frame_blank.store(true, Ordering::Release);
        assert!(hub.begin_verdict(Duration::ZERO));
        assert!(!hub.begin_verdict(Duration::ZERO), "one check at a time");
        hub.finish_verdict(Some(true));
        assert!(hub.capture_redacted());
        assert!(
            !hub.begin_verdict(Duration::from_secs(60)),
            "fresh verdicts are reused"
        );
        // The picture comes back: the verdict no longer applies.
        hub.frame_blank.store(false, Ordering::Release);
        assert!(!hub.capture_redacted());
        // A failed check leaves the old verdict and frees the slot.
        hub.frame_blank.store(true, Ordering::Release);
        assert!(hub.begin_verdict(Duration::ZERO));
        hub.finish_verdict(None);
        assert!(hub.capture_redacted());
        assert!(hub.begin_verdict(Duration::ZERO));
        hub.finish_verdict(Some(false));
        assert!(!hub.capture_redacted());
    }

    fn part(jpeg: &[u8], with_length: bool) -> Vec<u8> {
        let mut out = b"--BoundaryString\r\nContent-type: image/jpg\r\n".to_vec();
        if with_length {
            out.extend_from_slice(format!("Content-Length: {}\r\n", jpeg.len()).as_bytes());
        }
        out.extend_from_slice(b"\r\n");
        out.extend_from_slice(jpeg);
        out.extend_from_slice(b"\r\n");
        out
    }

    const JPEG_A: &[u8] = &[0xFF, 0xD8, 1, 2, 3, 0xFF, 0x00, 4, 0xFF, 0xD9];
    const JPEG_B: &[u8] = &[0xFF, 0xD8, 9, 8, 0xFF, 0xD9];

    #[test]
    fn a_private_screen_stops_capture_at_once_even_with_viewers() {
        let hub = VideoHub::new("http://127.0.0.1:1".into());
        *hub.running.lock().unwrap() = true;
        hub.subscribers.store(1, Ordering::Release);
        hub.privacy.lock().unwrap().viewers.store(1, Ordering::Release);
        *hub.latest_jpeg.lock().unwrap() = Some((Bytes::from_static(JPEG_A), std::time::Instant::now()));

        hub.hide_until(Some(std::time::Instant::now() + Duration::from_secs(60)));
        assert!(hub.latest_jpeg.lock().unwrap().is_none(), "no frame outlives the hold");
        let mut idle = None;
        assert!(hub.should_stop(&mut idle), "no linger while private");
        assert!(!*hub.running.lock().unwrap());

        // Old viewers cannot restart a producer after unhide. A new viewer
        // after an expired private hold may capture again.
        hub.hide_until(None);
        assert!(!hub.current_privacy_has_viewers());
        hub.hide_until(Some(std::time::Instant::now() - Duration::from_secs(1)));
        hub.privacy.lock().unwrap().viewers.store(1, Ordering::Release);
        *hub.running.lock().unwrap() = true;
        assert!(!hub.should_stop(&mut idle), "an expired private hold allows fresh viewers");
    }

    #[test]
    fn stopping_is_decided_and_marked_under_the_running_lock() {
        let hub = VideoHub::new("http://127.0.0.1:1".into());
        *hub.running.lock().unwrap() = true;
        let long_ago = std::time::Instant::now() - IDLE_LINGER - Duration::from_secs(1);

        // A viewer counted before the decision keeps the pipeline running
        // and resets the idle clock.
        hub.subscribers.store(1, Ordering::Release);
        hub.privacy.lock().unwrap().viewers.store(1, Ordering::Release);
        let mut idle = Some(long_ago);
        assert!(!hub.should_stop(&mut idle));
        assert!(idle.is_none());
        assert!(*hub.running.lock().unwrap());

        // Nobody watching past the linger: stop, and the mark is already
        // down when should_stop returns, so the next subscribe starts afresh.
        hub.subscribers.store(0, Ordering::Release);
        hub.privacy.lock().unwrap().viewers.store(0, Ordering::Release);
        let mut idle = Some(long_ago);
        assert!(hub.should_stop(&mut idle));
        assert!(!*hub.running.lock().unwrap());

        // Inside the linger nothing changes.
        *hub.running.lock().unwrap() = true;
        let mut idle = None;
        assert!(!hub.should_stop(&mut idle));
        assert!(*hub.running.lock().unwrap());
    }

    #[test]
    fn content_length_parts_split_exactly_even_across_chunks() {
        let mut stream = part(JPEG_A, true);
        stream.extend(part(JPEG_B, true));
        let mut splitter = MjpegSplitter::new();
        let mut frames = Vec::new();
        for chunk in stream.chunks(3) {
            frames.extend(splitter.push(chunk));
        }
        assert_eq!(frames.len(), 2);
        assert_eq!(&frames[0][..], JPEG_A);
        assert_eq!(&frames[1][..], JPEG_B);
    }

    #[test]
    fn parts_without_a_length_fall_back_to_the_end_marker() {
        let mut stream = part(JPEG_A, false);
        stream.extend(part(JPEG_B, false));
        let frames = MjpegSplitter::new().push(&stream);
        assert_eq!(frames.len(), 2);
        assert_eq!(&frames[0][..], JPEG_A);
        assert_eq!(&frames[1][..], JPEG_B);
    }

    #[test]
    fn an_incomplete_part_waits_for_its_remaining_bytes() {
        let stream = part(JPEG_A, true);
        let mut splitter = MjpegSplitter::new();
        assert!(splitter.push(&stream[..stream.len() - 6]).is_empty());
        assert_eq!(splitter.push(&stream[stream.len() - 6..]).len(), 1);
    }

    #[test]
    fn frame_messages_carry_length_flags_and_timestamp() {
        let frame = H264Frame {
            data: Bytes::from_static(&[0, 0, 0, 1, 0x65]),
            keyframe: true,
            pts_micros: 0x0102,
        };
        let message = frame_message(&frame);
        assert_eq!(&message[..4], &(1u32 + 8 + 5).to_be_bytes());
        assert_eq!(message[4], FLAG_KEYFRAME);
        assert_eq!(&message[5..13], &0x0102u64.to_be_bytes());
        assert_eq!(&message[13..], &[0, 0, 0, 1, 0x65]);
    }

    #[test]
    fn avcc_converts_to_annex_b_with_parameter_sets_on_keyframes() {
        let avcc = [0, 0, 0, 2, 0x65, 0xAA];
        let out = avcc_to_annex_b(&avcc, Some((&[0x67, 1], &[0x68, 2]))).unwrap();
        assert_eq!(
            out,
            [0, 0, 0, 1, 0x67, 1, 0, 0, 0, 1, 0x68, 2, 0, 0, 0, 1, 0x65, 0xAA]
        );
        assert!(avcc_to_annex_b(&[0, 0, 0, 9, 1], None).is_err());
    }

    #[test]
    fn decoding_a_real_jpeg_yields_bgra_of_its_size() {
        // 8×16, made with `sips` from a phone screenshot.
        let jpeg = include_bytes!("../tests/fixtures/tiny.jpg");
        let mut pixels = Vec::new();
        let size = decode_bgra(jpeg, &mut pixels).expect("decodes");
        assert_eq!(size, (8, 16));
        assert_eq!(pixels.len(), 8 * 16 * 4);
        assert!(decode_bgra(&jpeg[..20], &mut pixels).is_err());
    }

    fn runner_message(flags: u8, pts: u64, data: &[u8]) -> Vec<u8> {
        let mut out = ((1 + 8 + data.len()) as u32).to_be_bytes().to_vec();
        out.push(flags);
        out.extend_from_slice(&pts.to_be_bytes());
        out.extend_from_slice(data);
        out
    }

    #[test]
    fn runner_messages_split_across_reads_and_carry_the_blank_flag() {
        let mut stream = runner_message(FLAG_KEYFRAME, 7, &[0, 0, 0, 1, 0x67]);
        stream.extend(runner_message(FLAG_BLANK, 9, &[0, 0, 0, 1, 0x41, 1]));
        let mut buf = Vec::new();
        let mut out = Vec::new();
        for chunk in stream.chunks(5) {
            buf.extend_from_slice(chunk);
            while let Some(message) = take_message(&mut buf) {
                out.push(message);
            }
        }
        assert_eq!(out.len(), 2);
        assert!(out[0].0.keyframe && !out[0].1);
        assert_eq!(out[0].0.pts_micros, 7);
        assert!(
            !out[1].0.keyframe && out[1].1,
            "blank flag read, not a keyframe"
        );
        assert_eq!(&out[1].0.data[..], &[0, 0, 0, 1, 0x41, 1]);
        // Forwarded to viewers, only the keyframe bit survives.
        assert_eq!(frame_message(&out[1].0)[4], 0);
        assert!(buf.is_empty());
    }

    /// One-connection fake upstream: answers the first request with `head`
    /// then `body`, and reports the request line and any bytes sent after it.
    async fn fake_upstream(
        head: &'static str,
        body: Vec<u8>,
    ) -> (String, tokio::sync::oneshot::Receiver<(String, Vec<u8>)>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = vec![0u8; 4096];
            let n = socket.read(&mut request).await.unwrap();
            let line = String::from_utf8_lossy(&request[..n])
                .lines()
                .next()
                .unwrap_or("")
                .to_string();
            socket.write_all(head.as_bytes()).await.unwrap();
            socket.write_all(&body).await.unwrap();
            let mut extra = Vec::new();
            let mut byte = [0u8; 16];
            if let Ok(Ok(n)) =
                tokio::time::timeout(Duration::from_millis(1500), socket.read(&mut byte)).await
            {
                extra.extend_from_slice(&byte[..n]);
            }
            let _ = tx.send((line, extra));
        });
        (url, rx)
    }

    /// `#[tokio::test]` expands to `::core::…`, which this crate's `core`
    /// dependency shadows.
    fn block_on<F: std::future::Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap()
            .block_on(future)
    }

    #[test]
    fn the_runners_h264_is_passed_through_and_a_keyframe_requested() {
        block_on(passes_through_and_requests_a_keyframe());
    }

    #[test]
    fn an_mjpeg_answer_means_the_upstream_cannot_pass_h264_through() {
        block_on(mjpeg_answer_is_unsupported());
    }

    async fn passes_through_and_requests_a_keyframe() {
        let mut body = runner_message(FLAG_KEYFRAME, 1, &[0, 0, 0, 1, 0x67, 0x42]);
        body.extend(runner_message(0, 2, &[0, 0, 0, 1, 0x41]));
        let (url, seen) = fake_upstream(
            "HTTP/1.0 200 OK\r\nX-Video-Format: iphone-use-h264-annexb-v1\r\n\r\n",
            body,
        )
        .await;
        let hub = VideoHub::new(url);
        hub.subscribers.store(1, Ordering::Release);
        hub.privacy.lock().unwrap().viewers.store(1, Ordering::Release);
        let mut frames = hub.tx.subscribe();
        hub.force_idr.store(true, Ordering::Release);
        let run = {
            let hub = Arc::clone(&hub);
            tokio::spawn(async move {
                let mut idle = None;
                matches!(hub.passthrough(&mut idle).await, Passthrough::Lost)
            })
        };
        let wait = Duration::from_secs(3);
        let first = tokio::time::timeout(wait, frames.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(first.keyframe);
        assert_eq!(&first.data[..], &[0, 0, 0, 1, 0x67, 0x42]);
        let second = tokio::time::timeout(wait, frames.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(!second.keyframe);
        let (line, extra) = seen.await.unwrap();
        assert!(
            line.starts_with("GET /h264?mode=performance&kbps=1500 "),
            "{line}"
        );
        assert_eq!(
            extra, b"K",
            "the pending keyframe request reaches the runner"
        );
        assert!(
            run.await.unwrap(),
            "a closed upstream is lost, to be retried"
        );
    }

    #[test]
    fn modes_parse_and_map_to_runner_and_mjpeg_settings() {
        assert_eq!(VideoMode::parse(None), VideoMode::Performance);
        assert_eq!(VideoMode::parse(Some("nonsense")), VideoMode::Performance);
        assert_eq!(VideoMode::parse(Some("Quality")), VideoMode::Quality);
        assert_eq!(VideoMode::parse(Some("画质")), VideoMode::Quality);
        assert_eq!(
            VideoMode::Performance.runner_query(1500),
            "mode=performance&kbps=1500"
        );
        assert_eq!(VideoMode::Quality.runner_query(1500), "mode=quality");
        assert_eq!(VideoMode::Performance.mjpeg_settings(), (30, 50, 60));
        assert_eq!(VideoMode::Quality.mjpeg_settings().1, 100);
    }

    #[test]
    fn saver_runs_only_while_every_viewer_wants_it() {
        // subscribing starts the pipeline task, which needs a runtime
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let _guard = runtime.enter();
        assert_eq!(VideoMode::parse(Some("saver")), VideoMode::Saver);
        assert_eq!(VideoMode::Saver.runner_query(1500), "mode=performance&kbps=300&fps=12&scale=33");
        let hub = VideoHub::new("http://127.0.0.1:9".into());
        let slow = hub.subscribe(VideoMode::Saver);
        assert_eq!(hub.wanted_mode(), VideoMode::Saver);
        let fast = hub.subscribe(VideoMode::Performance);
        assert_eq!(hub.wanted_mode(), VideoMode::Performance, "a fast viewer is never blurred");
        drop(fast);
        assert_eq!(hub.wanted_mode(), VideoMode::Saver);
        drop(slow);
        assert_eq!(hub.wanted_mode(), VideoMode::Performance);
    }

    #[test]
    fn the_upstream_runs_in_quality_while_any_quality_viewer_watches() {
        let hub = VideoHub::new("http://127.0.0.1:9".into());
        assert_eq!(hub.effective_mode(), VideoMode::Performance);
        hub.quality_subscribers.fetch_add(1, Ordering::AcqRel);
        hub.subscribers.fetch_add(1, Ordering::AcqRel);
        let quality = Subscription {
            frames: hub.tx.subscribe(),
            subscribers: Arc::clone(&hub.subscribers),
            privacy_viewers: Arc::new(AtomicUsize::new(1)),
            quality: Some(Arc::clone(&hub.quality_subscribers)),
            saver: None,
        };
        hub.subscribers.fetch_add(1, Ordering::AcqRel);
        let performance = Subscription {
            frames: hub.tx.subscribe(),
            subscribers: Arc::clone(&hub.subscribers),
            privacy_viewers: Arc::new(AtomicUsize::new(1)),
            quality: None,
            saver: None,
        };
        assert_eq!(hub.effective_mode(), VideoMode::Quality);
        drop(performance);
        assert_eq!(hub.effective_mode(), VideoMode::Quality);
        drop(quality);
        assert_eq!(hub.effective_mode(), VideoMode::Performance);
        assert_eq!(hub.subscriber_count(), 0);
    }

    #[test]
    fn a_quality_viewer_asks_the_runner_for_quality_and_a_switch_reconnects() {
        block_on(quality_request_and_switch());
    }

    async fn quality_request_and_switch() {
        let (url, seen) = fake_upstream_open(
            "HTTP/1.0 200 OK\r\nX-Video-Format: iphone-use-h264-annexb-v1\r\n\r\n",
            runner_message(FLAG_KEYFRAME, 1, &[0, 0, 0, 1, 0x67, 0x64]),
        )
        .await;
        let hub = VideoHub::new(url);
        hub.subscribers.store(1, Ordering::Release);
        hub.privacy.lock().unwrap().viewers.store(1, Ordering::Release);
        hub.quality_subscribers.store(1, Ordering::Release);
        let mut frames = hub.tx.subscribe();
        let run = {
            let hub = Arc::clone(&hub);
            tokio::spawn(async move {
                let mut idle = None;
                matches!(hub.passthrough(&mut idle).await, Passthrough::ModeChanged)
            })
        };
        let wait = Duration::from_secs(3);
        tokio::time::timeout(wait, frames.recv())
            .await
            .unwrap()
            .unwrap();
        let line = tokio::time::timeout(wait, seen).await.unwrap().unwrap();
        assert!(line.starts_with("GET /h264?mode=quality "), "{line}");
        // The quality viewer leaves: the open upstream is dropped for a
        // performance one.
        hub.quality_subscribers.store(0, Ordering::Release);
        assert!(tokio::time::timeout(wait, run).await.unwrap().unwrap());
    }

    /// Like [`fake_upstream`], but keeps the connection open after the body so
    /// only the daemon can end it; reports the request line.
    async fn fake_upstream_open(
        head: &'static str,
        body: Vec<u8>,
    ) -> (String, tokio::sync::oneshot::Receiver<String>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = vec![0u8; 1024];
            let n = socket.read(&mut request).await.unwrap();
            let line = String::from_utf8_lossy(&request[..n])
                .lines()
                .next()
                .unwrap_or_default()
                .to_string();
            let _ = tx.send(line);
            socket.write_all(head.as_bytes()).await.unwrap();
            socket.write_all(&body).await.unwrap();
            let mut sink = [0u8; 64];
            while matches!(socket.read(&mut sink).await, Ok(n) if n > 0) {}
        });
        (url, rx)
    }

    async fn mjpeg_answer_is_unsupported() {
        let (url, _seen) = fake_upstream(
            "HTTP/1.0 200 OK\r\nContent-Type: multipart/x-mixed-replace; boundary=--BoundaryString\r\n\r\n",
            part(JPEG_A, true),
        )
        .await;
        let hub = VideoHub::new(url);
        hub.subscribers.store(1, Ordering::Release);
        hub.privacy.lock().unwrap().viewers.store(1, Ordering::Release);
        let mut idle = None;
        assert!(matches!(
            hub.passthrough(&mut idle).await,
            Passthrough::Unsupported
        ));
    }

    #[test]
    fn a_failed_mode_falls_back_to_the_other_until_it_expires() {
        let now = std::time::Instant::now();
        let mut failures = ModeFailures::default();
        assert_eq!(
            failures.resolve(VideoMode::Quality, now),
            VideoMode::Quality
        );
        assert!(failures.mark_failed(VideoMode::Quality, now));
        // Logged once: the same failure again is not news.
        assert!(!failures.mark_failed(VideoMode::Quality, now));
        assert_eq!(
            failures.resolve(VideoMode::Quality, now),
            VideoMode::Performance
        );
        assert_eq!(
            failures.resolve(VideoMode::Performance, now),
            VideoMode::Performance
        );
        // Both failed: nothing better than what was asked for.
        failures.mark_failed(VideoMode::Performance, now);
        assert_eq!(
            failures.resolve(VideoMode::Quality, now),
            VideoMode::Quality
        );
        assert_eq!(
            failures.resolve(VideoMode::Performance, now),
            VideoMode::Performance
        );
        // A frame in performance clears it again.
        failures.mark_ok(VideoMode::Performance);
        assert_eq!(
            failures.resolve(VideoMode::Quality, now),
            VideoMode::Performance
        );
        // After the TTL quality gets another chance.
        let later = now + MODE_FAILURE_TTL;
        assert_eq!(
            failures.resolve(VideoMode::Quality, later),
            VideoMode::Quality
        );
        failures.mark_ok(VideoMode::Quality);
        assert_eq!(
            failures.resolve(VideoMode::Quality, now),
            VideoMode::Quality
        );
    }

    #[test]
    fn a_quality_upstream_that_sends_nothing_falls_back_to_performance() {
        block_on(silent_quality_falls_back());
    }

    async fn silent_quality_falls_back() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        // A runner like the iPhone X's: `mode=quality` answers its header and
        // then nothing; performance streams.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let (lines_tx, mut lines) = tokio::sync::mpsc::unbounded_channel::<String>();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let lines_tx = lines_tx.clone();
                tokio::spawn(async move {
                    let mut request = vec![0u8; 1024];
                    let n = socket.read(&mut request).await.unwrap_or(0);
                    let line = String::from_utf8_lossy(&request[..n])
                        .lines()
                        .next()
                        .unwrap_or_default()
                        .to_string();
                    let _ = lines_tx.send(line.clone());
                    let _ = socket
                        .write_all(
                            b"HTTP/1.0 200 OK\r\nX-Video-Format: iphone-use-h264-annexb-v1\r\n\r\n",
                        )
                        .await;
                    if !line.contains("mode=quality") {
                        let _ = socket
                            .write_all(&runner_message(FLAG_KEYFRAME, 1, &[0, 0, 0, 1, 0x65, 1]))
                            .await;
                    }
                    let mut sink = [0u8; 64];
                    while matches!(socket.read(&mut sink).await, Ok(n) if n > 0) {}
                });
            }
        });
        let hub = VideoHub::new(url);
        hub.subscribers.store(1, Ordering::Release);
        hub.privacy.lock().unwrap().viewers.store(1, Ordering::Release);
        hub.quality_subscribers.store(1, Ordering::Release);
        assert_eq!(hub.effective_mode(), VideoMode::Quality);
        let mut idle = None;
        let started = std::time::Instant::now();
        let outcome = tokio::time::timeout(Duration::from_secs(10), hub.passthrough(&mut idle))
            .await
            .expect("passthrough gave up on the silent stream");
        assert!(matches!(outcome, Passthrough::NoFrames));
        assert!(started.elapsed() >= FIRST_FRAME_TIMEOUT);
        assert!(lines.recv().await.unwrap().contains("mode=quality"));
        // The viewer still wants quality; the upstream now runs performance.
        assert_eq!(hub.wanted_mode(), VideoMode::Quality);
        assert_eq!(hub.effective_mode(), VideoMode::Performance);

        let mut frames = hub.tx.subscribe();
        let hub2 = Arc::clone(&hub);
        let run = tokio::spawn(async move {
            let mut idle = None;
            hub2.passthrough(&mut idle).await
        });
        let frame = tokio::time::timeout(Duration::from_secs(5), frames.recv())
            .await
            .expect("no frame after the fallback")
            .unwrap();
        assert!(frame.keyframe);
        assert!(lines.recv().await.unwrap().contains("mode=performance"));
        hub.subscribers.store(0, Ordering::Release);
        hub.privacy.lock().unwrap().viewers.store(0, Ordering::Release);
        hub.quality_subscribers.store(0, Ordering::Release);
        run.abort();
    }
    #[test]
    fn queued_encoded_frames_and_jpeg_cache_cannot_cross_a_private_on_off_transition() {
        let hub = VideoHub::new("http://127.0.0.1:1".into());
        let mut frames = hub.tx.subscribe();
        let generation = hub.privacy_generation();
        let old_callback = hub.frame_sink(generation);
        let frame = H264Frame {data:Bytes::from_static(&[0,0,0,1,0x65,1]), keyframe:true, pts_micros:1};
        assert!(old_callback.send(frame.clone()));
        assert_eq!(frames.try_recv().unwrap().pts_micros,1);
        assert!(hub.remember_live_jpeg(generation,Bytes::from_static(JPEG_A)));
        hub.hide_until(Some(std::time::Instant::now()+Duration::from_secs(60)));
        hub.hide_until(None);
        assert!(!old_callback.send(frame.clone()),"a late VideoToolbox callback must stay fenced after unhide");
        assert!(!hub.remember_live_jpeg(generation,Bytes::from_static(JPEG_A)));
        assert!(hub.latest_jpeg.lock().unwrap().is_none());
        assert!(frames.try_recv().is_err());
        assert!(hub.frame_sink(hub.privacy_generation()).send(frame));
        assert_eq!(frames.try_recv().unwrap().pts_micros,1);
        assert!(hub.remember_live_jpeg(hub.privacy_generation(),Bytes::from_static(JPEG_B)));
    }

    #[test]
    fn private_on_off_keeps_old_subscribers_from_restarting_capture() {
        let runtime=tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(async {
            let hub=VideoHub::new("http://127.0.0.1:1".into());
            // Avoid starting networking: only subscription accounting is under test.
            *hub.running.lock().unwrap()=true;
            let old=hub.subscribe(VideoMode::Performance);
            let generation=hub.privacy_generation();
            assert!(hub.current_privacy_has_viewers());
            hub.hide_until(Some(std::time::Instant::now()+Duration::from_secs(60)));
            hub.hide_until(None);
            assert!(!hub.current_privacy_has_viewers(),"stale subscriptions cannot authorize new capture");
            assert!(hub.should_stop_in_epoch(&mut None,generation));
            *hub.running.lock().unwrap()=true;
            let fresh=hub.subscribe(VideoMode::Performance);
            assert!(hub.current_privacy_has_viewers());
            drop(fresh);
            assert!(!hub.current_privacy_has_viewers());
            assert_eq!(hub.subscriber_count(),1);
            let mut idle=Some(std::time::Instant::now()-IDLE_LINGER-Duration::from_secs(1));
            assert!(hub.should_stop_in_epoch(&mut idle,hub.privacy_generation()),"stale subscriptions cannot extend capture linger");
            *hub.running.lock().unwrap()=true;
            let fresh=hub.subscribe(VideoMode::Performance);
            drop(old);
            assert!(hub.current_privacy_has_viewers(),"dropping an old subscription must not subtract a fresh one");
            drop(fresh);
            assert!(!hub.current_privacy_has_viewers());
        });
    }

    #[test]
    fn a_new_viewer_after_unhide_restarts_only_after_the_old_producer_drains() {
        block_on(async {
            use tokio::io::{AsyncReadExt,AsyncWriteExt};
            let listener=tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address=listener.local_addr().unwrap();
            let (started_tx,started_rx)=tokio::sync::oneshot::channel();
            let (release_tx,release_rx)=tokio::sync::oneshot::channel();
            let source=tokio::spawn(async move {
                let (mut old,_)=listener.accept().await.unwrap();
                let mut request=[0u8;4096];let _=old.read(&mut request).await;
                let _=started_tx.send(());let _=release_rx.await;
                let head=b"HTTP/1.0 200 OK\r\nX-Video-Format: iphone-use-h264-annexb-v1\r\n\r\n";
                let _=old.write_all(head).await;
                let _=old.write_all(&runner_message(FLAG_KEYFRAME,1,&[0,0,0,1,0x65,1])).await;
                let (mut fresh,_)=listener.accept().await.unwrap();
                let _=fresh.read(&mut request).await;
                fresh.write_all(head).await.unwrap();
                fresh.write_all(&runner_message(FLAG_KEYFRAME,2,&[0,0,0,1,0x65,2])).await.unwrap();
                let _=fresh.read(&mut request).await;
            });
            let hub=VideoHub::new(format!("http://{address}"));
            let old=hub.subscribe(VideoMode::Performance);
            tokio::time::timeout(Duration::from_secs(3),started_rx).await.unwrap().unwrap();
            hub.hide_until(Some(std::time::Instant::now()+Duration::from_secs(60)));
            hub.hide_until(None);
            let mut fresh=hub.subscribe(VideoMode::Performance);
            drop(old);
            let _=release_tx.send(());
            let frame=tokio::time::timeout(Duration::from_secs(4),fresh.frames.recv()).await.unwrap().unwrap();
            assert_eq!(frame.pts_micros,2,"the previous producer must never forward its delayed frame to the fresh viewer");
            drop(fresh);
            hub.hide_until(Some(std::time::Instant::now()+Duration::from_secs(60)));
            source.abort();
        });
    }

    #[test]
    fn expired_privacy_normalization_preserves_newer_video_subscribers() {
        block_on(async {
            let hub=VideoHub::new("http://127.0.0.1:1".into());
            let before=hub.frame_sink(hub.privacy_generation());
            hub.hide_until(Some(std::time::Instant::now()+Duration::from_secs(60)));
            // Model time passing without another policy operation. The HTTP
            // and Simulator checks separately exercise real deadline expiry.
            hub.privacy.lock().unwrap().until=Some(std::time::Instant::now()-Duration::from_secs(1));
            let generation=hub.privacy_generation();
            *hub.running.lock().unwrap()=true;
            let mut fresh=hub.subscribe(VideoMode::Performance);
            let after=hub.frame_sink(generation);
            assert!(hub.remember_live_jpeg(generation,Bytes::from_static(JPEG_A)));
            hub.hide_until(None);
            assert_eq!(hub.privacy_generation(),generation,"clearing an expired deadline is not a new private transition");
            assert!(hub.current_privacy_has_viewers());
            assert!(hub.live_frame(None).is_some());
            let frame=H264Frame{data:Bytes::from_static(&[0,0,0,1,0x65]),keyframe:true,pts_micros:1};
            assert!(!before.send(frame.clone()),"pre-private work must remain revoked");
            assert!(after.send(frame));
            assert_eq!(fresh.frames.try_recv().unwrap().pts_micros,1);
        });
    }

    #[test]
    fn subscriptions_admitted_while_private_cannot_revive_after_expiry() {
        block_on(async {
            let hub=VideoHub::new("http://127.0.0.1:1".into());
            hub.hide_until(Some(std::time::Instant::now()+Duration::from_secs(60)));
            let refused=hub.subscribe(VideoMode::Performance);
            hub.privacy.lock().unwrap().until=Some(std::time::Instant::now()-Duration::from_secs(1));
            assert!(!hub.current_privacy_has_viewers(),"a private subscription is not newly authorized by expiry");
            assert!(!*hub.running.lock().unwrap());
            hub.hide_until(None);
            assert!(!hub.current_privacy_has_viewers());
            drop(refused);
        });
    }

}
