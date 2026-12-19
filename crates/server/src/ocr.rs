//! Vision OCR fallback: recognized text as element-like rows.
//!
//! Some screens have no usable accessibility tree (games, canvases,
//! Flutter/Unity apps). For those the daemon runs Apple's Vision text
//! recognizer on the screenshot through a small Swift helper
//! (`scripts/ocr/ocr.swift`, embedded here) that is compiled into the
//! instance state dir on first use and recompiled when the embedded source
//! changes. The rows it yields look like `/agent/elements` rows with kind
//! `OCRText` and `source: "ocr"`, so a tap by coordinate works from `rect`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Context as _, Result};
use serde::Deserialize;
use serde_json::Value;

/// The helper's Swift source, built into the binary so the daemon does not
/// depend on the repository at run time.
pub const SOURCE: &str = include_str!("../../../scripts/ocr/ocr.swift");

/// Rows Vision is less sure of than this are dropped.
pub const MIN_CONFIDENCE: f64 = 0.3;

/// Hard cap on one helper run. A run with Vision's compiled models in place
/// takes 0.3–1.4 s. Without them (first use, after macOS discards the cache in
/// `~/Library/Caches/iphone-use-ocr/com.apple.e5rt.e5bundlecache`, or for a
/// model variant no earlier screen needed) the helper compiles them for the
/// Neural Engine first: 13–61 s of CPU per run on a Mac at load 10–27
/// (measured 2026-12-19, macOS 27.0.1). A compile killed half-way leaves only
/// a `.tmp.<pid>` bundle, so the next run starts over: the old 60 s cap killed
/// runs at 55–60 s and kept OCR cold. The cap only ends a hung helper; callers
/// stop waiting much earlier and the run finishes in the background lane.
pub const RUN_TIMEOUT: Duration = Duration::from_secs(180);

/// A cold `swiftc -O` of the helper takes several seconds; allow headroom.
const COMPILE_TIMEOUT: Duration = Duration::from_secs(180);

const HELPER_NAME: &str = "iphone-use-ocr";

/// One recognized line of text, in runner points.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct OcrRow {
    pub text: String,
    /// Vision's confidence, 0..=1.
    pub confidence: f64,
    /// `[x, y, w, h]` in points, top-left origin.
    pub rect: [f64; 4],
}

/// The helper's wire row: pixels, top-left origin.
#[derive(Debug, Deserialize)]
struct HelperRow {
    text: String,
    confidence: f64,
    rect: [f64; 4],
}

/// A recognizer standing in for the Vision helper.
pub type StandIn = std::sync::Arc<dyn Fn(&[u8], f64) -> Result<Vec<OcrRow>> + Send + Sync>;

static STAND_IN: std::sync::Mutex<Option<StandIn>> = std::sync::Mutex::new(None);

/// Replace [`recognize`] with `stand_in` (`None` restores Vision). For tests
/// of the HTTP layer, which cannot run the helper off macOS.
#[doc(hidden)]
pub fn set_stand_in(stand_in: Option<StandIn>) {
    *STAND_IN
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = stand_in;
}

// One background recognition per daemon. A caller timing out may leave the
// cold worker warming Vision, but retries must not start additional helpers or
// accumulate an unbounded queue of screenshots.
static BACKGROUND_LANE: std::sync::OnceLock<std::sync::Arc<tokio::sync::Semaphore>> =
    std::sync::OnceLock::new();

/// Admission held from before capture until the background recognition ends.
pub struct RecognitionReservation {
    _permit: tokio::sync::OwnedSemaphorePermit,
}

/// When the running background recognition started, if one is running.
static BACKGROUND_STARTED: std::sync::Mutex<Option<std::time::Instant>> =
    std::sync::Mutex::new(None);

fn set_background_started(at: Option<std::time::Instant>) {
    *BACKGROUND_STARTED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = at;
}

/// How long the background recognition in flight has been running, if one is.
/// A run that outlived its caller is usually Vision loading its models after
/// idle; it ends on its own and the next read is fast.
pub fn busy_for() -> Option<Duration> {
    BACKGROUND_STARTED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .map(|started| started.elapsed())
}

fn reserve_on(lane: &std::sync::Arc<tokio::sync::Semaphore>) -> Result<RecognitionReservation> {
    let permit = lane.clone().try_acquire_owned().map_err(|_| match busy_for() {
        Some(running) => anyhow::anyhow!(
            "OCR is already recognizing a screen ({} s so far: Vision is probably compiling its text models for this Mac, which happens on first use and after macOS clears that cache); retry a fresh read in about 15 s",
            running.as_secs()
        ),
        None => anyhow::anyhow!("OCR is already recognizing a screen; retry a fresh read after the current run finishes"),
    })?;
    Ok(RecognitionReservation { _permit: permit })
}

/// Wait up to `wait` for the lane, then refuse like [`reserve_on`].
async fn reserve_on_within(
    lane: &std::sync::Arc<tokio::sync::Semaphore>,
    wait: Duration,
) -> Result<RecognitionReservation> {
    match tokio::time::timeout(wait, lane.clone().acquire_owned()).await {
        Ok(Ok(permit)) => Ok(RecognitionReservation { _permit: permit }),
        Ok(Err(_)) => bail!("OCR lane closed"),
        Err(_) => reserve_on(lane),
    }
}

/// Like [`reserve_background`], but waits up to `wait` for a running
/// recognition to end instead of refusing at once. A cold run that outlived
/// an earlier caller usually ends within seconds, and the run after it is
/// warm, so a standalone OCR read waits rather than answering `ocr_busy`.
pub async fn reserve_background_within(wait: Duration) -> Result<RecognitionReservation> {
    let lane = BACKGROUND_LANE.get_or_init(|| std::sync::Arc::new(tokio::sync::Semaphore::new(1)));
    reserve_on_within(lane, wait).await
}

/// Refuse busy OCR before asking the phone for another screenshot.
pub fn reserve_background() -> Result<RecognitionReservation> {
    let lane = BACKGROUND_LANE.get_or_init(|| std::sync::Arc::new(tokio::sync::Semaphore::new(1)));
    reserve_on(lane)
}

async fn run_reserved<F, T>(reservation: RecognitionReservation, work: F) -> Result<T>
where
    F: std::future::Future<Output = Result<T>> + Send + 'static,
    T: Send + 'static,
{
    tokio::spawn(async move {
        // Declared after the reservation, so it drops first: the start time
        // is cleared before the lane opens, even when the work panics.
        struct Running;
        impl Drop for Running {
            fn drop(&mut self) {
                set_background_started(None);
            }
        }
        let _reservation = reservation;
        let _running = Running;
        set_background_started(Some(std::time::Instant::now()));
        work.await
    })
    .await
    .context("OCR background task")?
}

#[cfg(test)]
async fn bounded_background<F, T>(
    lane: &std::sync::Arc<tokio::sync::Semaphore>,
    work: F,
) -> Result<T>
where
    F: std::future::Future<Output = Result<T>> + Send + 'static,
    T: Send + 'static,
{
    run_reserved(reserve_on(lane)?, work).await
}

/// Keep an admitted cold recognition alive after its caller's read deadline.
/// There is no result cache: every admitted call recognizes its own screenshot.
pub async fn recognize_background(
    reservation: RecognitionReservation,
    png: Vec<u8>,
    scale: f64,
) -> Result<Vec<OcrRow>> {
    run_reserved(reservation, async move { recognize(&png, scale).await }).await
}

/// Recognize the helper's own rendered sample once, so the model compile a
/// cold cache needs (see [`RUN_TIMEOUT`]) happens at daemon start instead of
/// on an agent's first read. It does not take the recognition lane: a real
/// read that arrives meanwhile runs at once and is never refused or made to
/// wait for the warm-up (if the cache is cold, both may compile; the second
/// finishes no later than it would have alone). Warm-ups of several daemons
/// take turns on the helper's lock file. Does nothing (`Ok(None)`) off
/// macOS, under a stand-in, or when this instance never compiled the helper
/// (nobody used OCR here). Returns how long the warm run took.
pub async fn prewarm() -> Result<Option<Duration>> {
    if STAND_IN
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .is_some()
        || !cfg!(target_os = "macos")
    {
        return Ok(None);
    }
    prewarm_in(crate::instance::current().state_dir.clone()).await
}

async fn prewarm_in(state_dir: PathBuf) -> Result<Option<Duration>> {
    if !helper_paths(&state_dir).bin.is_file() {
        return Ok(None);
    }
    tokio::spawn(async move {
        let helper = ensure_helper(&state_dir).await?;
        let started = std::time::Instant::now();
        let output = run_helper(&helper, std::ffi::OsStr::new(WARM_ARG)).await?;
        if !output.status.success() {
            bail!(
                "OCR warm-up failed ({}): {}",
                output.status,
                first_lines(&String::from_utf8_lossy(&output.stderr))
            );
        }
        Ok(Some(started.elapsed()))
    })
    .await
    .context("OCR warm-up task")?
}

/// The helper argument that recognizes its rendered sample instead of a file.
const WARM_ARG: &str = "--warm";

/// Run the helper once, killed only at [`RUN_TIMEOUT`].
async fn run_helper(helper: &Path, arg: &std::ffi::OsStr) -> Result<std::process::Output> {
    let run = tokio::process::Command::new(helper)
        .arg(arg)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    tokio::time::timeout(RUN_TIMEOUT, run)
        .await
        .map_err(|_| anyhow::anyhow!("OCR timed out after {}s", RUN_TIMEOUT.as_secs()))?
        .with_context(|| format!("OCR: run {}", helper.display()))
}

/// Recognize the text in a PNG screenshot. `scale` is pixels per point (the
/// screenshot's width over the screen's width in points, e.g. 3.0).
pub async fn recognize(png: &[u8], scale: f64) -> Result<Vec<OcrRow>> {
    let stand_in = STAND_IN
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    if let Some(stand_in) = stand_in {
        return stand_in(png, scale);
    }
    if !cfg!(target_os = "macos") {
        bail!(
            "OCR needs macOS (Apple's Vision framework); this daemon runs on {}",
            std::env::consts::OS
        );
    }
    check_scale(scale)?;
    let helper = ensure_helper(&crate::instance::current().state_dir).await?;
    let mut image = tempfile::Builder::new()
        .prefix("iphone-use-ocr-")
        .suffix(".png")
        .tempfile()
        .context("OCR: create a temporary screenshot file")?;
    std::io::Write::write_all(&mut image, png).context("OCR: write the temporary screenshot")?;
    let output = run_helper(&helper, image.path().as_os_str()).await?;
    if !output.status.success() {
        bail!(
            "OCR failed ({}): {}",
            output.status,
            first_lines(&String::from_utf8_lossy(&output.stderr))
        );
    }
    parse(&String::from_utf8_lossy(&output.stdout), scale)
}

/// Map OCR rows to `/agent/elements` rows: kind `OCRText`, the text as
/// `label`, `rect` in points, depth 0, plus `source: "ocr"` and the rounded
/// `confidence` so an agent can tell recognized text from accessibility
/// elements. There is no element behind such a row: tap its rect's center.
pub fn rows_for_elements(ocr: &[OcrRow]) -> Vec<Value> {
    ocr.iter()
        .map(|row| {
            let element = crate::runner::ElementRow {
                kind: "OCRText".to_string(),
                label: row.text.clone(),
                rect: row.rect,
                depth: 0,
                ..Default::default()
            };
            let mut value = serde_json::to_value(element).unwrap_or(Value::Null);
            if let Some(object) = value.as_object_mut() {
                object.insert("source".into(), "ocr".into());
                object.insert("confidence".into(), round_to(row.confidence, 100.0).into());
            }
            value
        })
        .collect()
}

/// Parse the helper's stdout: convert pixel rects to points, drop empty and
/// low-confidence rows, sort in reading order.
pub fn parse(stdout: &str, scale: f64) -> Result<Vec<OcrRow>> {
    check_scale(scale)?;
    let raw: Vec<HelperRow> =
        serde_json::from_str(stdout.trim()).context("OCR: unreadable helper output")?;
    let rows = raw
        .into_iter()
        .filter_map(|row| {
            let text = row.text.trim();
            let usable = !text.is_empty()
                && row.confidence.is_finite()
                && row.confidence >= MIN_CONFIDENCE
                && row.rect.iter().all(|v| v.is_finite());
            usable.then(|| OcrRow {
                text: text.to_string(),
                confidence: row.confidence.min(1.0),
                rect: to_points(row.rect, scale),
            })
        })
        .collect();
    Ok(reading_order(rows))
}

fn check_scale(scale: f64) -> Result<()> {
    if !(scale.is_finite() && scale > 0.0) {
        bail!("OCR: invalid screen scale {scale}");
    }
    Ok(())
}

/// Pixels to points, rounded to a tenth of a point (thirds of a point would
/// print as long decimals).
fn to_points(rect: [f64; 4], scale: f64) -> [f64; 4] {
    rect.map(|v| round_to(v / scale, 10.0))
}

fn round_to(value: f64, per_unit: f64) -> f64 {
    (value * per_unit).round() / per_unit
}

/// Top-to-bottom, then left-to-right within a line. Rows whose vertical
/// centers lie within half the shorter row's height of the line's first row
/// share that line, so a slightly taller word does not jump ahead.
fn reading_order(mut rows: Vec<OcrRow>) -> Vec<OcrRow> {
    let center = |r: &OcrRow| r.rect[1] + r.rect[3] / 2.0;
    rows.sort_by(|a, b| {
        center(a)
            .total_cmp(&center(b))
            .then(a.rect[0].total_cmp(&b.rect[0]))
    });
    let mut ordered = Vec::with_capacity(rows.len());
    let mut line: Vec<OcrRow> = Vec::new();
    for row in rows {
        let joins = line.first().is_some_and(|first| {
            (center(&row) - center(first)).abs() <= first.rect[3].min(row.rect[3]) / 2.0
        });
        if !joins {
            flush_line(&mut line, &mut ordered);
        }
        line.push(row);
    }
    flush_line(&mut line, &mut ordered);
    ordered
}

fn flush_line(line: &mut Vec<OcrRow>, ordered: &mut Vec<OcrRow>) {
    line.sort_by(|a, b| a.rect[0].total_cmp(&b.rect[0]));
    ordered.append(line);
}

// ── the helper binary ───────────────────────────────────────────────────────

/// Identifies one helper source; a changed source (an upgrade) recompiles.
pub fn cache_key(source: &str) -> String {
    crate::setup::legacy_ios::sha256_hex(source.as_bytes())[..16].to_string()
}

struct HelperPaths {
    bin: PathBuf,
    source: PathBuf,
    stamp: PathBuf,
}

fn helper_paths(state_dir: &Path) -> HelperPaths {
    let dir = state_dir.join("bin");
    HelperPaths {
        bin: dir.join(HELPER_NAME),
        source: dir.join(format!("{HELPER_NAME}.swift")),
        stamp: dir.join(format!("{HELPER_NAME}.key")),
    }
}

/// The compiled helper is current when it exists and its stamp names the
/// embedded source's key.
fn is_current(paths: &HelperPaths, key: &str) -> bool {
    paths.bin.is_file()
        && std::fs::read_to_string(&paths.stamp).is_ok_and(|stamp| stamp.trim() == key)
}

/// Serializes compiles: two concurrent first uses must not race `swiftc`.
static COMPILE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The compiled helper, building it first when missing or stale.
async fn ensure_helper(state_dir: &Path) -> Result<PathBuf> {
    let paths = helper_paths(state_dir);
    let key = cache_key(SOURCE);
    if is_current(&paths, &key) {
        return Ok(paths.bin);
    }
    let _guard = COMPILE.lock().await;
    if is_current(&paths, &key) {
        return Ok(paths.bin);
    }
    let dir = paths.bin.parent().unwrap_or(state_dir);
    std::fs::create_dir_all(dir).with_context(|| format!("OCR: create {}", dir.display()))?;
    std::fs::write(&paths.source, SOURCE)
        .with_context(|| format!("OCR: write {}", paths.source.display()))?;
    let staging = paths.bin.with_extension("new");
    let compile = tokio::process::Command::new("xcrun")
        .args(["swiftc", "-O"])
        .arg(&paths.source)
        .arg("-o")
        .arg(&staging)
        .kill_on_drop(true)
        .output();
    let output = tokio::time::timeout(COMPILE_TIMEOUT, compile)
        .await
        .map_err(|_| {
            anyhow::anyhow!(
                "OCR: compiling the helper timed out after {}s",
                COMPILE_TIMEOUT.as_secs()
            )
        })?
        .context("OCR needs the Xcode command-line tools (xcrun swiftc)")?;
    if !output.status.success() {
        let _ = std::fs::remove_file(&staging);
        bail!(
            "OCR: could not compile the helper with xcrun swiftc: {}",
            first_lines(&String::from_utf8_lossy(&output.stderr))
        );
    }
    std::fs::rename(&staging, &paths.bin)
        .with_context(|| format!("OCR: install {}", paths.bin.display()))?;
    std::fs::write(&paths.stamp, &key)
        .with_context(|| format!("OCR: write {}", paths.stamp.display()))?;
    tracing::info!(helper = %paths.bin.display(), key = %key, "compiled the OCR helper");
    Ok(paths.bin)
}

fn first_lines(text: &str) -> String {
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .take(5)
        .collect();
    if lines.is_empty() {
        "no error output".to_string()
    } else {
        lines.join(" | ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn row(text: &str, rect: [f64; 4]) -> OcrRow {
        OcrRow {
            text: text.into(),
            confidence: 0.9,
            rect,
        }
    }

    #[test]
    fn parses_helper_output_and_converts_pixels_to_points() {
        let out = r#"[{"text":"设置","confidence":0.98,"rect":[60,300,120,51]}]"#;
        let rows = parse(out, 3.0).unwrap();
        assert_eq!(
            rows,
            vec![OcrRow {
                text: "设置".into(),
                confidence: 0.98,
                rect: [20.0, 100.0, 40.0, 17.0]
            }]
        );
    }

    #[test]
    fn thirds_of_a_point_round_to_a_tenth() {
        assert_eq!(to_points([10.0, 20.0, 1.0, 2.0], 3.0), [3.3, 6.7, 0.3, 0.7]);
        assert_eq!(
            to_points([10.0, 20.0, 30.0, 40.0], 2.0),
            [5.0, 10.0, 15.0, 20.0]
        );
    }

    #[test]
    fn empty_low_confidence_and_non_finite_rows_are_dropped() {
        let out = json!([
            {"text": "  ", "confidence": 0.99, "rect": [0, 0, 10, 10]},
            {"text": "blurry", "confidence": 0.29, "rect": [0, 20, 10, 10]},
            {"text": "edge", "confidence": 0.3, "rect": [0, 40, 10, 10]},
            {"text": " OK ", "confidence": 0.8, "rect": [0, 60, 10, 10]},
        ])
        .to_string();
        let rows = parse(&out, 1.0).unwrap();
        let texts: Vec<&str> = rows.iter().map(|r| r.text.as_str()).collect();
        assert_eq!(texts, ["edge", "OK"]);
    }

    #[test]
    fn malformed_output_and_bad_scales_are_errors() {
        assert!(parse("not json", 3.0).is_err());
        assert!(parse(r#"[{"text":"a","confidence":1}]"#, 3.0).is_err());
        assert!(parse("[]", 0.0).is_err());
        assert!(parse("[]", f64::NAN).is_err());
        assert_eq!(parse(" []\n", 3.0).unwrap(), vec![]);
    }

    #[test]
    fn rows_sort_top_to_bottom_then_left_to_right() {
        let rows = vec![
            row("bottom", [0.0, 200.0, 50.0, 20.0]),
            row("right", [100.0, 10.0, 50.0, 20.0]),
            // A taller word on the same line starts a little higher.
            row("left", [0.0, 6.0, 50.0, 26.0]),
            row("middle", [10.0, 100.0, 50.0, 20.0]),
        ];
        let texts: Vec<String> = reading_order(rows).into_iter().map(|r| r.text).collect();
        assert_eq!(texts, ["left", "right", "middle", "bottom"]);
    }

    #[test]
    fn separate_lines_stay_separate_even_when_close() {
        let rows = vec![
            row("second", [0.0, 22.0, 50.0, 20.0]),
            row("first", [80.0, 0.0, 50.0, 20.0]),
        ];
        let texts: Vec<String> = reading_order(rows).into_iter().map(|r| r.text).collect();
        assert_eq!(texts, ["first", "second"]);
    }

    #[test]
    fn element_rows_use_the_elements_shape_and_say_they_are_ocr() {
        let rows = rows_for_elements(&[
            OcrRow {
                text: "登录".into(),
                confidence: 0.98765,
                rect: [20.0, 100.0, 40.0, 17.0],
            },
            OcrRow {
                text: "Skip".into(),
                confidence: 0.5,
                rect: [3.3, 6.7, 10.0, 5.5],
            },
        ]);
        assert_eq!(
            rows[0],
            json!({"kind": "OCRText", "label": "登录", "rect": [20, 100, 40, 17], "depth": 0,
                   "source": "ocr", "confidence": 0.99})
        );
        assert_eq!(rows[1]["rect"], json!([3.3, 6.7, 10, 5.5]));
        assert!(rows_for_elements(&[]).is_empty());
    }

    #[test]
    fn the_cache_key_follows_the_source() {
        let key = cache_key(SOURCE);
        assert_eq!(key.len(), 16);
        assert!(key.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(key, cache_key(SOURCE));
        assert_ne!(key, cache_key(&format!("{SOURCE}\n// changed")));
    }

    #[test]
    fn a_helper_is_current_only_with_a_matching_stamp() {
        let dir = tempfile::tempdir().unwrap();
        let paths = helper_paths(dir.path());
        assert_eq!(paths.bin, dir.path().join("bin/iphone-use-ocr"));
        let key = cache_key(SOURCE);
        assert!(!is_current(&paths, &key), "nothing compiled yet");
        std::fs::create_dir_all(paths.bin.parent().unwrap()).unwrap();
        std::fs::write(&paths.bin, b"binary").unwrap();
        assert!(
            !is_current(&paths, &key),
            "a binary without a stamp is rebuilt"
        );
        std::fs::write(&paths.stamp, "0123456789abcdef").unwrap();
        assert!(
            !is_current(&paths, &key),
            "a stale stamp (an upgrade) is rebuilt"
        );
        std::fs::write(&paths.stamp, format!("{key}\n")).unwrap();
        assert!(is_current(&paths, &key));
        std::fs::remove_file(&paths.bin).unwrap();
        assert!(
            !is_current(&paths, &key),
            "a stamp without a binary is rebuilt"
        );
    }

    #[test]
    fn the_embedded_source_is_the_vision_helper() {
        assert!(SOURCE.contains("VNRecognizeTextRequest"));
        assert!(SOURCE.contains("zh-Hans"));
        assert!(
            SOURCE.contains(&format!("\"{WARM_ARG}\"")),
            "the helper takes the warm-up argument"
        );
    }

    #[test]
    fn the_hard_cap_outlasts_a_model_compile() {
        // A compile took up to 61 s per run on a loaded Mac; killing it there
        // discards it and the next run compiles again.
        assert!(RUN_TIMEOUT >= Duration::from_secs(150), "{RUN_TIMEOUT:?}");
    }

    #[test]
    fn prewarm_does_nothing_where_ocr_was_never_used() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let warmed = runtime
            .block_on(prewarm_in(dir.path().to_path_buf()))
            .unwrap();
        assert_eq!(warmed, None);
        assert!(
            !dir.path().join("bin").exists(),
            "no helper compiled for a warm-up"
        );
    }

    /// A warm-up in progress leaves the recognition lane free for real reads.
    #[cfg(unix)]
    #[test]
    fn a_running_warm_up_does_not_hold_the_recognition_lane() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let paths = helper_paths(dir.path());
        std::fs::create_dir_all(paths.bin.parent().unwrap()).unwrap();
        let started = dir.path().join("started");
        let release = dir.path().join("release");
        std::fs::write(
            &paths.bin,
            format!(
                "#!/bin/sh\n[ \"$1\" = {WARM_ARG} ] || exit 2\ntouch '{}'\nwhile [ ! -e '{}' ]; do sleep 0.05; done\necho '[]'\n",
                started.display(),
                release.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&paths.bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(&paths.stamp, cache_key(SOURCE)).unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let warm = tokio::spawn(prewarm_in(dir.path().to_path_buf()));
            tokio::time::timeout(Duration::from_secs(10), async {
                while !started.exists() {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("the fake helper started its warm-up");
            let read = reserve_background_within(Duration::from_secs(2))
                .await
                .expect("a real read is admitted while the warm-up runs");
            drop(read);
            std::fs::write(&release, b"").unwrap();
            let took = tokio::time::timeout(Duration::from_secs(10), warm)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert!(took.is_some(), "the warm-up ran");
        });
    }

    /// Compiles the real helper and runs its warm-up (Vision, so macOS only;
    /// the first run on a Mac can spend a minute compiling Vision's models).
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "compiles the Swift helper and runs Vision"]
    fn the_warm_up_recognizes_its_rendered_sample() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let output = runtime.block_on(async {
            let helper = ensure_helper(dir.path()).await.unwrap();
            run_helper(&helper, std::ffi::OsStr::new(WARM_ARG))
                .await
                .unwrap()
        });
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let rows = parse(&String::from_utf8_lossy(&output.stdout), 1.0).unwrap();
        assert!(
            rows.iter().any(|row| row.text.contains("Settings")),
            "{rows:?}"
        );
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn recognition_off_macos_is_a_clear_error() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let error = runtime
            .block_on(recognize(b"png", 3.0))
            .unwrap_err()
            .to_string();
        assert!(error.contains("needs macOS"), "{error}");
    }
}

#[cfg(test)]
mod background_tests {
    fn block_on<F: std::future::Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(future)
    }
    use super::*;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    #[test]
    fn cancelled_caller_keeps_one_worker_without_queuing_retries_or_reusing_its_text() {
        block_on(async {
            let lane = Arc::new(tokio::sync::Semaphore::new(1));
            let started = Arc::new(tokio::sync::Notify::new());
            let finish = Arc::new(tokio::sync::Notify::new());
            let signal = started.clone();
            let release = finish.clone();
            let worker_lane = lane.clone();
            let caller = tokio::spawn(async move {
                bounded_background(&worker_lane, async move {
                    signal.notify_one();
                    release.notified().await;
                    Ok("old screenshot text")
                })
                .await
            });
            tokio::time::timeout(Duration::from_secs(2), started.notified())
                .await
                .unwrap();
            caller.abort();
            assert!(caller.await.unwrap_err().is_cancelled());
            let extra = Arc::new(AtomicUsize::new(0));
            for _ in 0..8 {
                let hits = extra.clone();
                let rejected = bounded_background(&lane, async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    Ok("unexpected screenshot text")
                })
                .await;
                assert!(rejected
                    .unwrap_err()
                    .to_string()
                    .contains("already recognizing"));
            }
            assert_eq!(extra.load(Ordering::SeqCst), 0);
            finish.notify_one();
            tokio::time::timeout(Duration::from_secs(2), async {
                while lane.available_permits() == 0 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            let fresh = bounded_background(&lane, async { Ok("fresh screenshot text") })
                .await
                .unwrap();
            assert_eq!(fresh, "fresh screenshot text");
            assert_eq!(
                extra.load(Ordering::SeqCst),
                0,
                "refused retries must never run later"
            );
        });
    }

    #[test]
    fn a_waiting_reservation_is_admitted_when_the_cold_run_ends_and_refused_after_its_wait() {
        block_on(async {
            let lane = Arc::new(tokio::sync::Semaphore::new(1));
            let held = reserve_on(&lane).unwrap();
            let refused = reserve_on_within(&lane, Duration::from_millis(50)).await;
            assert!(refused
                .err()
                .expect("a held lane refuses after the wait")
                .to_string()
                .contains("already recognizing"));
            let waiter = tokio::spawn({
                let lane = lane.clone();
                async move {
                    reserve_on_within(&lane, Duration::from_secs(5))
                        .await
                        .map(|_| ())
                }
            });
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert!(
                !waiter.is_finished(),
                "the waiter must not jump the running recognition"
            );
            drop(held);
            tokio::time::timeout(Duration::from_secs(2), waiter)
                .await
                .expect("admitted once the lane opens")
                .unwrap()
                .unwrap();
            assert_eq!(
                lane.available_permits(),
                1,
                "the admitted waiter released its permit"
            );
        });
    }

    #[test]
    fn recognition_errors_and_worker_panics_release_the_lane() {
        block_on(async {
            let lane = Arc::new(tokio::sync::Semaphore::new(1));
            let failed: Result<()> =
                bounded_background(&lane, async { anyhow::bail!("synthetic failure") }).await;
            assert!(failed.is_err());
            let panicked: Result<()> =
                bounded_background(&lane, async { panic!("owned worker fault") }).await;
            assert!(panicked
                .unwrap_err()
                .to_string()
                .contains("background task"));
            assert_eq!(bounded_background(&lane, async { Ok(7) }).await.unwrap(), 7);
        });
    }
}
