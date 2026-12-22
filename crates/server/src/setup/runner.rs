//! The device runner product: how it is built, validated, cached and
//! launched, and what its logs say when it fails.

use std::path::{Path, PathBuf};

use serde_json::json;

use super::checks;
use super::ctx::{Ctx, RUNNER_APP_NAME, RUNNER_SCHEME, RUNNER_TEST_ID};
use super::pid::safe_expected;
use super::sys;
use super::term::warn;

// ── xcodebuild arguments ────────────────────────────────────────────────────

/// `args` plus the App Store Connect API-key signing flags when all three
/// `IPU_RUNNER_ASC_*` values are set. Only the strings are validated; the key file
/// is never read or echoed.
pub fn xcodebuild_args(ctx: &Ctx, args: &[String]) -> Result<Vec<String>, String> {
    let mut out = args.to_vec();
    if !ctx.asc_signing_enabled() {
        return Ok(out);
    }
    let path = &ctx.asc_key_path;
    let path_ok = path.starts_with('/')
        && path.ends_with(".p8")
        && path.len() > 4
        && !path.chars().any(|c| c == '|' || c.is_control());
    let id_ok =
        !ctx.asc_key_id.is_empty() && ctx.asc_key_id.bytes().all(|b| b.is_ascii_alphanumeric());
    let issuer_ok = !ctx.asc_issuer_id.is_empty()
        && ctx
            .asc_issuer_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-');
    if !path_ok
        || !id_ok
        || !issuer_ok
        || !safe_expected(&format!("{path}{}{}", ctx.asc_key_id, ctx.asc_issuer_id))
    {
        return Err(
            "Invalid IPU_RUNNER_ASC_* configuration: use an absolute .p8 path and valid key/issuer IDs."
                .into(),
        );
    }
    if !out.iter().any(|a| a == "-allowProvisioningUpdates") {
        out.push("-allowProvisioningUpdates".into());
    }
    out.extend([
        "-authenticationKeyPath".to_string(),
        path.clone(),
        "-authenticationKeyID".into(),
        ctx.asc_key_id.clone(),
        "-authenticationKeyIssuerID".into(),
        ctx.asc_issuer_id.clone(),
        "-allowProvisioningDeviceRegistration".into(),
    ]);
    Ok(out)
}

/// Turns off xcodebuild's diagnostics collection for the runner's test (#402).
/// By default a failed test session makes xcodebuild run `devicectl diagnose`:
/// a full sysdiagnose of the iPhone and of the Mac (~0.9 GB together, several
/// minutes), saved into a fresh DerivedData result bundle. The runner's test
/// never passes — it serves until it is stopped — and a supervisor relaunching
/// a failing runner repeats that every round: one Mac here held 583 such
/// bundles (10 GB), 13 of them with an iPhone sysdiagnose.
pub const NO_TEST_DIAGNOSTICS: [&str; 2] = ["-collect-test-diagnostics", "never"];

/// Whether this xcodebuild's `-help` lists `-collect-test-diagnostics`
/// (older Xcodes refuse unknown options, so the flag is only passed when it is).
pub fn supports_no_test_diagnostics(help: &str) -> bool {
    help.contains(NO_TEST_DIAGNOSTICS[0])
}

/// Whether `xcodebuild` takes `-collect-test-diagnostics` (see
/// [`NO_TEST_DIAGNOSTICS`]). Asked once per supervisor run and
/// xcodebuild; an xcodebuild whose `-help` cannot be read is treated as
/// lacking it, so the launch keeps working on any Xcode.
pub(crate) fn xcodebuild_has_no_diagnostics(xcodebuild: &Path) -> bool {
    static CACHE: std::sync::Mutex<Option<(PathBuf, bool)>> = std::sync::Mutex::new(None);
    let mut cache = CACHE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some((path, supported)) = cache.as_ref() {
        if path == xcodebuild {
            return *supported;
        }
    }
    let supported = std::process::Command::new(xcodebuild)
        .arg("-help")
        .stdin(std::process::Stdio::null())
        .output()
        .ok()
        .is_some_and(|out| {
            supports_no_test_diagnostics(&String::from_utf8_lossy(&out.stdout))
                || supports_no_test_diagnostics(&String::from_utf8_lossy(&out.stderr))
        });
    *cache = Some((xcodebuild.to_path_buf(), supported));
    supported
}

/// What the runner's `.xctestrun` must say so XCTest records nothing on the
/// phone (#402). Since Xcode 15 a UI test screen-records the whole session by
/// default (`PreferredScreenCaptureFormat = screenRecording`) and keeps the
/// recording unless the test passes (`deleteOnSuccess`). The runner's test
/// never passes — it serves until it is stopped — and the recording waits on
/// the phone for a transfer that never comes: measured on an iPhone 13,
/// about 2 MB/s of driving gone from free space and not given back when the
/// runner stops, counted under iOS "System Data". A reporter's phone held
/// 94 GB of it.
pub const NO_TEST_RECORDING: [(&str, &str); 3] = [
    ("PreferredScreenCaptureFormat", "screenshots"),
    ("SystemAttachmentLifetime", "keepNever"),
    ("UserAttachmentLifetime", "keepNever"),
];

/// Xcode's own values for the same keys, restored for a launch with
/// `IPU_RUNNER_TEST_DIAGNOSTICS=1` (the cached `.xctestrun` keeps whatever
/// the last launch wrote).
pub const XCODE_TEST_RECORDING: [(&str, &str); 3] = [
    ("PreferredScreenCaptureFormat", "screenRecording"),
    ("SystemAttachmentLifetime", "deleteOnSuccess"),
    ("UserAttachmentLifetime", "deleteOnSuccess"),
];

/// Rewrites `xctestrun` so the runner's test records no screen and keeps no
/// attachments ([`NO_TEST_RECORDING`]). Handles both the format-1 layout
/// (one dict per test target at the top) and format 2
/// (`TestConfigurations[].TestTargets[]`). Writes only when something changes,
/// through a temporary file in the same directory. Returns whether it wrote.
pub fn disable_test_recording(xctestrun: &Path) -> Result<bool, String> {
    set_test_recording(xctestrun, &NO_TEST_RECORDING)
}

/// Writes `values` into every test target of `xctestrun`; see
/// [`disable_test_recording`].
pub fn set_test_recording(xctestrun: &Path, values: &[(&str, &str); 3]) -> Result<bool, String> {
    let mut value = plist::Value::from_file(xctestrun).map_err(|e| format!("could not read {}: {e}", xctestrun.display()))?;
    let Some(root) = value.as_dictionary_mut() else {
        return Err(format!("{} is not a dictionary", xctestrun.display()));
    };
    let mut changed = false;
    let mut found_target = false;
    let mut apply = |target: &mut plist::Dictionary| {
        found_target = true;
        for &(key, want) in values {
            if target.get(key).and_then(plist::Value::as_string) != Some(want) {
                target.insert(key.to_string(), plist::Value::String(want.to_string()));
                changed = true;
            }
        }
    };
    for (key, entry) in root.iter_mut() {
        if key == "__xctestrun_metadata__" {
            continue;
        }
        if key == "TestConfigurations" {
            for config in entry.as_array_mut().into_iter().flatten() {
                let targets = config.as_dictionary_mut().and_then(|c| c.get_mut("TestTargets")).and_then(plist::Value::as_array_mut);
                for target in targets.into_iter().flatten() {
                    if let Some(target) = target.as_dictionary_mut() {
                        apply(target);
                    }
                }
            }
        } else if let Some(target) = entry.as_dictionary_mut() {
            if target.contains_key("TestBundlePath") || target.contains_key("TestHostPath") || target.contains_key("TestBundleDestinationRelativePath") {
                apply(target);
            }
        }
    }
    if !found_target {
        return Err(format!("{} contains no recognizable XCTest targets", xctestrun.display()));
    }
    if !changed {
        return Ok(false);
    }
    let dir = xctestrun.parent().ok_or("the .xctestrun has no directory")?;
    let temp = dir.join(format!(".ipu-xctestrun-{}.tmp", std::process::id()));
    let written = value.to_file_xml(&temp).map_err(|e| e.to_string()).and_then(|()| std::fs::rename(&temp, xctestrun).map_err(|e| e.to_string()));
    if let Err(error) = written {
        let _ = std::fs::remove_file(&temp);
        return Err(format!("could not update {}: {error}", xctestrun.display()));
    }
    Ok(true)
}

/// `IPU_RUNNER_TEST_DIAGNOSTICS=1` keeps xcodebuild's diagnostics collection,
/// for debugging a runner that will not start.
pub fn test_diagnostics_wanted() -> bool {
    std::env::var("IPU_RUNNER_TEST_DIAGNOSTICS").is_ok_and(|v| v.trim() == "1")
}

/// Result-log directories `test-without-building` leaves in Xcode's
/// DerivedData (`IPhoneUseRunner-<hash>/Logs/Test/*.xcresult`), one per
/// launch, never cleaned (#402: 898 of them, 11 GB on one Mac). Removes the
/// ones that hold nothing but such logs and have not changed for `idle`,
/// keeping the newest `keep`. A directory with anything else in it — a build
/// of the runner project opened in Xcode — is never touched.
/// A directory touched at or after `busy_since` (the start of the oldest
/// xcodebuild still running) may belong to a live launch and stays too.
/// Returns (removed, bytes freed).
pub fn sweep_runner_launch_logs(
    derived_data: &Path,
    idle: std::time::Duration,
    keep: usize,
    busy_since: Option<std::time::SystemTime>,
) -> (usize, u64) {
    let Ok(entries) = std::fs::read_dir(derived_data) else { return (0, 0) };
    let now = std::time::SystemTime::now();
    let mut candidates: Vec<(std::time::SystemTime, std::path::PathBuf)> = entries
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("IPhoneUseRunner-"))
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.path())
        .filter(|dir| only_runner_launch_logs(dir))
        .filter_map(|dir| Some((newest_mtime(&dir)?, dir)))
        .collect();
    candidates.sort_by_key(|c| std::cmp::Reverse(c.0));
    let mut removed = 0;
    let mut freed = 0;
    for (modified, dir) in candidates.into_iter().skip(keep) {
        if now.duration_since(modified).unwrap_or_default() < idle || busy_since.is_some_and(|t| modified >= t) {
            continue;
        }
        let bytes = tree_bytes(&dir);
        if std::fs::remove_dir_all(&dir).is_ok() {
            removed += 1;
            freed += bytes;
        }
    }
    (removed, freed)
}

/// Sweeps the current user's DerivedData (see [`sweep_runner_launch_logs`]):
/// before each runner launch, when the daemon starts — so an upgrade clears
/// what older versions left without waiting for a launch — and every few
/// hours while it runs. Launch logs of any xcodebuild still running are left
/// alone. Returns (removed, bytes freed).
pub fn sweep_launch_logs_now() -> (usize, u64) {
    let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) else { return (0, 0) };
    let derived = Path::new(&home).join("Library/Developer/Xcode/DerivedData");
    if !derived.is_dir() {
        return (0, 0);
    }
    // Without the process list a running xcodebuild cannot be ruled out.
    let Some(ps) = ps_elapsed_commands() else { return (0, 0) };
    let busy_since = oldest_xcodebuild_start(&ps);
    sweep_runner_launch_logs(&derived, std::time::Duration::from_secs(600), 3, busy_since)
}

/// `ps -o etime=,command=` for this user's processes: elapsed time and
/// command line. `None` when `ps` cannot run or fails.
fn ps_elapsed_commands() -> Option<String> {
    // SAFETY: getuid has no preconditions and cannot fail.
    let uid = unsafe { libc::getuid() }.to_string();
    let out = std::process::Command::new("ps")
        .env("LC_ALL", "C")
        .args(["-xww", "-U", uid.as_str(), "-o", "etime=,command="])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// When the oldest running xcodebuild started (a minute early, for clock and
/// ps rounding), from `ps -o etime=,command=` output. `None` when none runs.
fn oldest_xcodebuild_start(ps: &str) -> Option<std::time::SystemTime> {
    let oldest = ps
        .lines()
        .filter_map(|line| {
            let (etime, command) = line.trim_start().split_once(char::is_whitespace)?;
            runs_xcodebuild(command.trim_start()).then(|| parse_etime(etime))?
        })
        .max()?;
    std::time::SystemTime::now().checked_sub(std::time::Duration::from_secs(oldest + 60))
}

/// The command's program is `xcodebuild`. The path may hold spaces
/// (`/Applications/Xcode 16.app/…/xcodebuild`), so the program is everything
/// up to the first `xcodebuild` that starts the line or follows a `/` and is
/// followed by a space or the end.
fn runs_xcodebuild(command: &str) -> bool {
    command.match_indices("xcodebuild").any(|(i, word)| {
        let before = &command[..i];
        let after = &command[i + word.len()..];
        (before.is_empty() || (before.ends_with('/') && !before.contains(" -")))
            && (after.is_empty() || after.starts_with(char::is_whitespace))
    })
}

/// `ps` etime, `[[dd-]hh:]mm:ss`, in seconds.
fn parse_etime(etime: &str) -> Option<u64> {
    let (days, clock) = match etime.split_once('-') {
        Some((d, rest)) => (d.parse::<u64>().ok()?, rest),
        None => (0, etime),
    };
    let mut secs = 0u64;
    let parts: Vec<&str> = clock.split(':').collect();
    if parts.len() < 2 || parts.len() > 3 {
        return None;
    }
    for part in parts {
        secs = secs * 60 + part.parse::<u64>().ok()?;
    }
    Some(days * 86_400 + secs)
}

/// `dir` holds only `Logs/` (and older Xcodes' `TestResults/metadata.db`);
/// `Logs` holds `Test` plus the empty `Build`,
/// `Launch`, `Package`… folders xcodebuild creates for every action; and
/// `Logs/Test` only the runner's result bundles
/// (`Test-IPhoneUseRunner-*.xcresult`) and their bookkeeping. A build of the
/// project fills `Logs/Build` (`.xcactivitylog`), so such a directory stays.
fn only_runner_launch_logs(dir: &Path) -> bool {
    let names = |path: &Path| -> Option<Vec<String>> {
        Some(std::fs::read_dir(path).ok()?.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect())
    };
    let Some(top) = names(dir) else { return false };
    let test_results_only_index = || {
        std::fs::read_dir(dir.join("TestResults")).is_ok_and(|entries| {
            entries.flatten().all(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                name == ".DS_Store" || (name.starts_with("metadata.db") && e.file_type().is_ok_and(|t| t.is_file()))
            })
        })
    };
    if top.iter().any(|name| match name.as_str() {
        "Logs" | ".DS_Store" => false,
        "TestResults" => !test_results_only_index(),
        _ => true,
    }) || !top.iter().any(|n| n == "Logs")
    {
        return false;
    }
    let logs = dir.join("Logs");
    let Some(kinds) = names(&logs) else { return false };
    let empty_or_finder = |name: &String| {
        names(&logs.join(name)).is_some_and(|inner| inner.iter().all(|n| n == ".DS_Store"))
    };
    if !kinds.iter().all(|name| name == "Test" || name == ".DS_Store" || empty_or_finder(name)) {
        return false;
    }
    let tests = names(&dir.join("Logs").join("Test")).unwrap_or_default();
    tests.iter().all(|name| {
        name.starts_with("Test-IPhoneUseRunner-") || name == "LogStoreManifest.plist" || name == ".DS_Store"
    })
}

/// Newest modification time in the tree; `DirEntry::metadata` does not follow
/// symlinks, so a link out of the directory is never walked.
fn newest_mtime(dir: &Path) -> Option<std::time::SystemTime> {
    let mut newest = std::fs::symlink_metadata(dir).ok()?.modified().ok()?;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(path) = stack.pop() {
        for entry in std::fs::read_dir(&path).into_iter().flatten().flatten() {
            let Ok(meta) = entry.metadata() else { continue };
            if let Ok(modified) = meta.modified() {
                newest = newest.max(modified);
            }
            if meta.is_dir() {
                stack.push(entry.path());
            }
        }
    }
    Some(newest)
}

fn tree_bytes(dir: &Path) -> u64 {
    let mut total = 0;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(path) = stack.pop() {
        for entry in std::fs::read_dir(&path).into_iter().flatten().flatten() {
            let Ok(meta) = entry.metadata() else { continue };
            if meta.is_dir() {
                stack.push(entry.path());
            } else {
                total += meta.len();
            }
        }
    }
    total
}

/// The launch argv; also the runner's PID identity (see pid.rs).
/// `no_diagnostics` adds [`NO_TEST_DIAGNOSTICS`].
pub fn runner_argv(
    ctx: &Ctx,
    udid: &str,
    xctestrun: &Path,
    no_diagnostics: bool,
    over_tunnel: bool,
) -> Result<Vec<String>, String> {
    let mut args = vec![
        "-destination".into(),
        format!("platform=iOS,id={udid}"),
        "test-without-building".into(),
        "-xctestrun".into(),
        xctestrun.to_string_lossy().into_owned(),
        format!("-only-testing:{RUNNER_TEST_ID}"),
    ];
    // A slow CoreDevice assertion can finish after Xcode's 60s default.
    // Give the current connection a chance rather than starting it over.
    if over_tunnel {
        args.extend(["-destination-timeout".to_owned(), "140".to_owned()]);
    }
    if no_diagnostics {
        args.extend(NO_TEST_DIAGNOSTICS.map(String::from));
    }
    xcodebuild_args(ctx, &args)
}

/// Every build-time xcodebuild of the runner project.
pub fn project_argv(ctx: &Ctx, extra: &[String]) -> Result<Vec<String>, String> {
    let mut args = vec![
        "-project".to_string(),
        ctx.runner_project.to_string_lossy().into_owned(),
        "-scheme".into(),
        RUNNER_SCHEME.into(),
        "-derivedDataPath".into(),
        ctx.runner_derived_data.to_string_lossy().into_owned(),
    ];
    args.extend_from_slice(extra);
    xcodebuild_args(ctx, &args)
}

// ── runner log classifiers ──────────────────────────────────────────────────

fn read_log(path: &Path) -> String {
    std::fs::read(path)
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .unwrap_or_default()
}

fn any_line(text: &str, matches: impl FnMut(&str) -> bool) -> bool {
    text.lines().any(matches)
}

fn ordered(line: &str, first: &str, second: &str) -> bool {
    line.find(first)
        .is_some_and(|i| line[i + first.len()..].contains(second))
}

/// The lock screen blocked the runner (`Unlock iPhone to Continue`, …).
pub fn log_shows_lock(path: &Path) -> bool {
    any_line(&read_log(path).to_lowercase(), |line| {
        line.contains("unlock iphone to continue")
            || line.contains("device is locked")
            || ordered(line, "deviceprep", "code=-3")
            || ordered(line, "code=-3", "deviceprep")
    })
}

/// testmanagerd refused the IDE channel (exit code 74, #126).
pub fn log_shows_ide_refusal(path: &Path) -> bool {
    any_line(&read_log(path), |line| {
        line.contains("XCTestManager_IDEInterface")
            || line.contains("before establishing connection")
            || line
                .match_indices("with code 74")
                .any(|(i, m)| !line[i + m.len()..].starts_with(|c: char| c.is_ascii_digit()))
    })
}

/// Seconds between the runner's last `Running tests...` and testmanagerd's
/// refusal of the IDE channel. About 30 s means the session sat waiting for
/// an authorization that never came; an instant refusal is the phone saying
/// no. `None` when either line or its timestamp is missing.
pub fn ide_refusal_wait_secs(path: &Path) -> Option<u64> {
    refusal_wait_in(&read_log(path))
}

fn refusal_wait_in(text: &str) -> Option<u64> {
    let mut started = None;
    for line in text.lines() {
        if line.contains("Running tests...") {
            started = log_line_time(line);
        } else if line.contains("XCTestManager_IDEInterface") {
            let refused = log_line_time(line)?;
            return started.and_then(|start: i64| u64::try_from(refused - start).ok());
        }
    }
    None
}

/// `2026-10-07 16:35:25.719450+0900 …` → seconds since the epoch.
fn log_line_time(line: &str) -> Option<i64> {
    let stamp = line.get(..19)?;
    let (date, time) = stamp.split_once(' ')?;
    let mut ymd = date.split('-').map(|part| part.parse::<i64>().ok());
    let (year, month, day) = (ymd.next()??, ymd.next()??, ymd.next()??);
    let mut hms = time.split(':').map(|part| part.parse::<i64>().ok());
    let (hour, minute, second) = (hms.next()??, hms.next()??, hms.next()??);
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    let rest = &line[19..];
    let rest = rest.strip_prefix('.').map_or(rest, |frac| {
        frac.trim_start_matches(|c: char| c.is_ascii_digit())
    });
    let offset = match rest.get(..5) {
        Some(zone) if zone.starts_with('+') || zone.starts_with('-') => {
            let hours = zone.get(1..3)?.parse::<i64>().ok()?;
            let minutes = zone.get(3..5)?.parse::<i64>().ok()?;
            let sign = if zone.starts_with('-') { -1 } else { 1 };
            sign * (hours * 3600 + minutes * 60)
        }
        _ => 0,
    };
    // Days from the civil date (Howard Hinnant's algorithm).
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + hour * 3600 + minute * 60 + second - offset)
}

/// xcodebuild could not see the phone at all: unplugged, out of range on
/// Wi-Fi, or CoreDevice lost it (#166). Only this exact timeout — "Unable to
/// find a destination" also fires for a missing iOS platform in Xcode, which
/// no cable fixes.
pub fn log_shows_device_unavailable(path: &Path) -> bool {
    read_log(path).to_lowercase().contains(
        "timed out waiting for all destinations matching the provided destination specifier to become available",
    )
}

/// The runner started but could not listen on its port on the phone: another
/// runner, usually the previous one still exiting, holds it (#265). The
/// product is fine; only the old process is in the way.
pub fn log_shows_port_in_use(path: &Path) -> bool {
    read_log(path).contains("on the phone is already in use")
}

pub fn log_shows_automation_disabled(path: &Path) -> bool {
    let text = read_log(path).to_lowercase();
    text.contains("timed out while enabling automation mode")
        || text.contains("failed to initialize for ui testing")
}

/// The person at the phone cancelled the passcode prompt for UI automation
/// (`Failed to initialize for UI testing: Error Domain=com.apple.LocalAuthentication
/// Code=-2 "Canceled by user."`).
pub fn log_shows_passcode_canceled(path: &Path) -> bool {
    any_line(&read_log(path), |line| {
        line.contains("Canceled by user")
            || ordered(line, "com.apple.LocalAuthentication", "Code=-2 ")
    })
}

/// iOS took UI automation away from a running runner: the person held both
/// volume keys. The runner process lives on and still answers `/status` and a
/// root-only read, but every real query logs this (hardware, iOS 27.2:
/// `xctest issue suppressed: Failed to get system application: Not authorized
/// for performing UI testing actions.`). Only the log after byte `from` is
/// read, so lines from before the runner was ready do not count.
pub fn log_shows_automation_revoked(path: &Path, from: u64) -> bool {
    read_log_since(path, from).contains("Not authorized for performing UI testing actions")
}

/// The test process ended under iOS without the person: xcodebuild's
/// "Restarting after unexpected exit, crash, or test timeout" (#413: a
/// watchdog kill on a heavy accessibility tree), logged after `from`.
/// xcodebuild restarts the test in the same launch, so only the last restart
/// counts, and only when the runner did not serve again after it.
pub fn log_shows_runner_crash(path: &Path, from: u64) -> bool {
    let log = read_log_since(path, from);
    log.rfind("Restarting after unexpected exit, crash, or test timeout")
        .is_some_and(|at| !log[at..].contains("ServerURLHere->"))
}

fn read_log_since(path: &Path, from: u64) -> String {
    use std::io::{Read as _, Seek as _};
    let Ok(mut file) = std::fs::File::open(path) else { return String::new(); };
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let from = if from > len { 0 } else { from };
    if file.seek(std::io::SeekFrom::Start(from)).is_err() { return String::new(); }
    let mut tail = Vec::new();
    if file.read_to_end(&mut tail).is_err() { return String::new(); }
    String::from_utf8_lossy(&tail).into_owned()
}

/// The log's current length, the `from` for [`log_shows_automation_revoked`].
pub fn log_len(path: &Path) -> u64 {
    std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

/// The phone has no room for the runner app: MobileInstallation's
/// `Insufficient storage. Requires N bytes; only M bytes available` (#402,
/// a phone whose System Data filled the disk). The product is fine; only
/// space on the phone fixes it, so this is checked before the product
/// failure that would evict it and rebuild every round.
pub fn log_shows_storage_full(path: &Path) -> bool {
    storage_full_line(&read_log(path)).is_some()
}

fn storage_full_line(text: &str) -> Option<&str> {
    text.lines().find(|line| {
        let lower = line.to_lowercase();
        lower.contains("insufficient storage") || lower.contains("not enough storage")
    })
}

/// (bytes required, bytes available) from that line, when it names them.
pub fn storage_full_bytes(path: &Path) -> (Option<u64>, Option<u64>) {
    let text = read_log(path);
    let Some(line) = storage_full_line(&text) else { return (None, None) };
    let lower = line.to_lowercase();
    let required = lower.find("requires ").and_then(|at| {
        let digits: String = lower[at + "requires ".len()..]
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        digits.parse().ok()
    });
    let available = lower.find(" bytes available").and_then(|at| {
        let head = &lower[..at];
        let start = head.trim_end_matches(|c: char| c.is_ascii_digit()).len();
        head[start..].parse().ok()
    });
    (required, available)
}

/// A failure of the product itself (install/launch/signing), the only kind
/// that evicts a recorded product.
pub fn log_shows_product_failure(path: &Path) -> bool {
    let text = read_log(path).to_lowercase();
    [
        "0xe8008001",
        "failed to install",
        "miinstaller",
        "could not launch",
        "not launchable",
        "code signature",
        "invalid signature",
        "provisioning profile",
    ]
    .iter()
    .any(|needle| text.contains(needle))
}

pub fn log_shows_no_accounts(path: &Path) -> bool {
    read_log(path).contains("No Accounts:")
}

pub fn log_shows_profile_failure(path: &Path) -> bool {
    any_line(&read_log(path), |line| {
        line.contains("requires a provisioning profile")
            || line
                .find("No profiles for ")
                .is_some_and(|i| line[i + "No profiles for".len()..].contains(" were found"))
    })
}

pub fn log_shows_link_dropped(path: &Path) -> bool {
    let text = read_log(path);
    text.contains("Failed to establish communication with the test runner")
        || text.contains("A connection to this device could not be established")
}

/// The test session's link to the phone was invalidated under a live runner:
/// `testServe() encountered an error (… communicating with a remote process.
/// (Underlying Error: The connection was invalidated.))`. Seen on Wi-Fi tunnel
/// drops and WARP/VPN reconnects; a recovery heuristic, not proof that nobody
/// at the phone ended the session.
pub fn log_shows_connection_invalidated(path: &Path, from: u64) -> bool {
    any_line(&read_log_since(path, from), |line| {
        ordered(line, "communicating with a remote process", "The connection was invalidated")
    })
}

pub fn log_shows_untrusted(path: &Path) -> bool {
    read_log(path).contains("not trusted")
}

/// The URL the runner printed as `ServerURLHere->http…<-ServerURLHere`.
pub fn server_url(path: &Path) -> Option<String> {
    read_log(path).lines().find_map(|line| {
        let start = line.find("ServerURLHere->")? + "ServerURLHere->".len();
        let rest = &line[start..];
        let end = rest.find("<-ServerURLHere")?;
        let url = &rest[..end];
        (url.starts_with("http") && !url.contains('<')).then(|| url.to_string())
    })
}

// ── product validation ──────────────────────────────────────────────────────

/// The structural checks before codesign: no interrupted-signing leftovers,
/// a test bundle, and every bundle with a valid Info.plist and executable.
pub fn validate_bundle_structure(app: &Path) -> Result<(), String> {
    let meta =
        std::fs::symlink_metadata(app).map_err(|_| "runner is missing or symlinked".to_string())?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err("runner is missing or symlinked".into());
    }
    let mut bundles = vec![app.to_path_buf()];
    let mut stack = vec![app.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut entries: Vec<_> = entries.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            let relative = path
                .strip_prefix(app)
                .unwrap_or(&path)
                .to_string_lossy()
                .into_owned();
            if name.ends_with(".cstemp") {
                return Err(format!(
                    "signing temporary file found (possible interrupted signing): {relative}"
                ));
            }
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.is_dir() && !meta.file_type().is_symlink() {
                if name.ends_with(".framework") || name.ends_with(".xctest") {
                    bundles.push(path.clone());
                }
                stack.push(path);
            }
        }
    }
    let has_tests = std::fs::read_dir(app.join("PlugIns"))
        .map(|entries| {
            entries
                .flatten()
                .any(|e| e.file_name().to_string_lossy().ends_with(".xctest"))
        })
        .unwrap_or(false);
    if !has_tests {
        return Err("runner contains no PlugIns/*.xctest bundle".into());
    }
    for bundle in bundles {
        let relative = match bundle.strip_prefix(app) {
            Ok(rel) if rel.as_os_str().is_empty() => ".".to_string(),
            Ok(rel) => rel.to_string_lossy().into_owned(),
            Err(_) => bundle.to_string_lossy().into_owned(),
        };
        let info = bundle.join("Info.plist");
        if !info.is_file() {
            return Err(format!("{relative}/Info.plist is missing"));
        }
        let Some(plist) = sys::read_plist(&info) else {
            return Err(format!("{relative}/Info.plist is invalid"));
        };
        let executable = plist
            .get("CFBundleExecutable")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if executable.is_empty()
            || executable.contains('/')
            || executable == "."
            || executable == ".."
        {
            return Err(format!("{relative}: invalid CFBundleExecutable"));
        }
        if !sys::is_executable(&bundle.join(executable)) {
            return Err(format!(
                "{relative}/{executable} is missing or not executable"
            ));
        }
    }
    Ok(())
}

pub fn validate_bundle(app: &Path) -> Result<(), String> {
    validate_bundle_structure(app)?;
    let out = std::process::Command::new("codesign")
        .args(["--verify", "--deep", "--strict"])
        .arg(app)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|error| format!("runner signature verification failed: {error}"))?;
    if !out.status.success() {
        let detail = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        return Err(format!(
            "runner signature verification failed: {}",
            detail.trim_end()
        ));
    }
    Ok(())
}

/// The `.xctestrun` next to the products directory. xcodebuild names it
/// after the SDK and never deletes an older Xcode's, so with several the one
/// for `sdk` (else the selected SDK) wins; anything ambiguous fails.
pub fn resolve_xctestrun(products: &Path, sdk: Option<&str>) -> Option<PathBuf> {
    let parent = products.parent()?;
    if !parent.is_dir() {
        return None;
    }
    let all: Vec<PathBuf> = std::fs::read_dir(parent)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .is_some_and(|n| n.to_string_lossy().ends_with(".xctestrun"))
        })
        .collect();
    let found = match all.len() {
        0 => return None,
        1 => all[0].clone(),
        _ => {
            let sdk = sdk.map(str::to_string).or_else(checks::ios_sdk_version)?;
            if !checks::valid_os_version(&sdk) {
                return None;
            }
            let marker = format!("_iphoneos{sdk}-");
            let matching: Vec<&PathBuf> = all
                .iter()
                .filter(|p| {
                    p.file_name()
                        .is_some_and(|n| n.to_string_lossy().contains(&marker))
                })
                .collect();
            if matching.len() != 1 {
                return None;
            }
            matching[0].clone()
        }
    };
    // The path rides in the space-delimited PID identity.
    (!found.to_string_lossy().chars().any(char::is_whitespace)).then_some(found)
}

// ── product cache ───────────────────────────────────────────────────────────

/// Everything that changes the product: sources, signing identity, target,
/// the Xcode / SDK / deployment target it was built with, and the on-phone
/// daemon library linked into it (`embed::cache_component`: its content hash).
#[allow(clippy::too_many_arguments)]
pub fn cache_key(
    ctx: &Ctx,
    source_hash: &str,
    bundle: &str,
    team: &str,
    udid: &str,
    xcode_version: &str,
    sdk: &str,
    deployment_override: &str,
    embed: &str,
) -> String {
    let signer = if ctx.asc_signing_enabled() {
        format!("asc:{}", ctx.asc_key_id)
    } else {
        "account".to_string()
    };
    format!("v3|{source_hash}|{bundle}|{team}|{signer}|{udid}|{xcode_version}|{sdk}|{deployment_override}|{embed}")
}

/// The runner-source hash inside a [`cache_key`] (`v3|<hash>|…`).
pub fn key_source_hash(key: &str) -> Option<&str> {
    let mut fields = key.split('|');
    (fields.next()? == "v3")
        .then(|| fields.next())
        .flatten()
        .filter(|hash| !hash.is_empty())
}

/// The source hash of the last runner setup built for this instance (the
/// one it launched), from the product-cache record.
pub fn built_source_hash(ctx: &Ctx) -> Option<String> {
    key_source_hash(&recorded_key(ctx)?).map(str::to_string)
}

/// The key of the product-cache record, whatever it is for.
pub fn recorded_key(ctx: &Ctx) -> Option<String> {
    let meta = std::fs::symlink_metadata(&ctx.runner_cache).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return None;
    }
    let record: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&ctx.runner_cache).ok()?).ok()?;
    record.get("key")?.as_str().map(str::to_string)
}

/// The setup status message of a build that only an upgrade caused. The
/// daemon matches it to tell a person the wait is one-time.
pub const UPGRADE_BUILD_MESSAGE: &str =
    "building the device runner once after an upgrade (about 1-2 min)";

/// Whether a product built for `old` is missing only because iphone-use was
/// upgraded: the runner sources, the on-phone daemon library or the icon
/// changed, while the phone, signing, Xcode, SDK and deployment target are
/// the same (`v3|src|bundle|team|signer|udid|xcode|sdk|deploy|embed|icon`).
pub fn upgrade_rebuild(old: &str, new: &str) -> bool {
    let old: Vec<&str> = old.split('|').collect();
    let new: Vec<&str> = new.split('|').collect();
    old != new
        && old.len() == new.len()
        && old.len() >= 10
        && old[0] == "v3"
        && new[0] == "v3"
        && old[2..=8] == new[2..=8]
}

// ── one build at a time ─────────────────────────────────────────────────────

/// Held while a runner product is built, validated and recorded: setup and
/// the post-upgrade prebuild share one DerivedData, and two xcodebuilds in
/// it corrupt each other. Released by its creating process on drop.
pub struct BuildLock {
    file: std::fs::File,
    owner_pid: u32,
}

impl Drop for BuildLock {
    fn drop(&mut self) {
        // fork may keep another reference to the same open-file lock alive.
        // Only the creator owns release; a borrowed child must only close its copy.
        if std::process::id() == self.owner_pid {
            let fd = std::os::unix::io::AsRawFd::as_raw_fd(&self.file);
            // SAFETY: this guard acquired the lock on this owned descriptor.
            let _ = unsafe { libc::flock(fd, libc::LOCK_UN) };
        }
    }
}

/// Take the build lock without waiting: `Ok(None)` while another process
/// holds it, `Err` when the lock file itself is unusable (a symlink, not a
/// regular file, another user's) — waiting would never end then.
pub fn try_build_lock(ctx: &Ctx) -> Result<Option<BuildLock>, String> {
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
    let path = ctx.state_dir().join("runner-build.lock");
    let unusable = |why: &str| Err(format!("the runner build lock {} {why}", path.display()));
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)
    {
        Ok(file) => file,
        Err(e) => return unusable(&format!("cannot be opened ({e}); remove it")),
    };
    let meta = match file.metadata() {
        Ok(meta) => meta,
        Err(e) => return unusable(&format!("cannot be read ({e}); remove it")),
    };
    if !meta.file_type().is_file() || meta.uid() != sys::uid() {
        return unusable("is not a regular file owned by this user; remove it");
    }
    let fd = std::os::unix::io::AsRawFd::as_raw_fd(&file);
    // SAFETY: flock on a descriptor this function owns.
    if unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Ok(None);
    }
    Ok(Some(BuildLock { file, owner_pid: std::process::id() }))
}

// ── the post-upgrade prebuild ───────────────────────────────────────────────

/// The 1-minute load average above which the background prebuild does not
/// start (it would slow whatever is running and take ages itself): the
/// core count, or `IPU_PREBUILD_MAX_LOAD`.
pub fn prebuild_load_limit(cores: usize, configured: Option<&str>) -> f64 {
    configured
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v > 0.0)
        .unwrap_or(cores.max(1) as f64)
}

/// This Mac's 1-minute load average.
pub fn load_average() -> Option<f64> {
    let mut loads = [0f64; 3];
    // SAFETY: getloadavg writes at most `nelem` doubles into the buffer.
    (unsafe { libc::getloadavg(loads.as_mut_ptr(), 3) } >= 1).then_some(loads[0])
}

pub fn cache_drop(ctx: &Ctx) -> bool {
    match std::fs::symlink_metadata(&ctx.runner_cache) {
        Ok(meta) if meta.file_type().is_symlink() => {
            warn(&format!(
                "refusing to remove a symlinked runner cache record: {}",
                ctx.runner_cache.display()
            ));
            false
        }
        Ok(_) => std::fs::remove_file(&ctx.runner_cache).is_ok(),
        Err(_) => true,
    }
}

pub fn cache_write(ctx: &Ctx, key: &str, products: &Path, xctestrun: &Path) -> bool {
    if std::fs::symlink_metadata(&ctx.runner_cache).is_ok_and(|m| m.file_type().is_symlink()) {
        warn(&format!(
            "refusing to write a symlinked runner cache record: {}",
            ctx.runner_cache.display()
        ));
        return false;
    }
    let record = json!({
        "schema_version": 1,
        "key": key,
        "products_dir": products.to_string_lossy(),
        "xctestrun": xctestrun.to_string_lossy(),
        "recorded_at": super::retry::now(),
    });
    sys::write_atomic(&ctx.runner_cache, record.to_string().as_bytes(), 0o600).is_ok()
}

// ── provisioning profile lifetime ───────────────────────────────────────────

/// A runner whose profile expires within this window is rebuilt with a fresh
/// profile. Free Apple ID profiles last 7 days, so a product reused right up
/// to its expiry would stop launching between two reconnects.
pub const PROFILE_RENEW_SECS: u64 = 48 * 3600;

/// Where Xcode keeps the profiles `-allowProvisioningUpdates` downloads.
pub fn xcode_profiles_dir() -> PathBuf {
    sys::home().join("Library/Developer/Xcode/UserData/Provisioning Profiles")
}

/// Expiry (Unix seconds) of a `.mobileprovision`, decoded by `security cms`.
pub fn profile_expiry(profile: &Path) -> Option<u64> {
    let xml = sys::stdout_of("security", &["cms", "-D", "-i", &profile.to_string_lossy()]);
    plist_date(&xml, "ExpirationDate")
}

/// A free Apple ID (Personal Team) profile lasts 7 days; a paid team's lasts
/// a year. The extra hour absorbs clock rounding in the issued dates.
pub const FREE_PROFILE_MAX_SECS: u64 = 7 * 86_400 + 3600;

/// The installed runner app carries a short-lived free-account profile that
/// is due for renewal at `now`. Paid profiles are left to the regular
/// rebuild path; renewing one ahead of time would gain nothing.
pub fn free_profile_due(app: &Path, now: u64) -> bool {
    let profile = app.join("embedded.mobileprovision");
    let xml = sys::stdout_of("security", &["cms", "-D", "-i", &profile.to_string_lossy()]);
    short_lived_and_due(
        plist_date(&xml, "CreationDate"),
        plist_date(&xml, "ExpirationDate"),
        now,
    )
}

/// Whether the profile embedded in a built app is a paid team's (a year)
/// rather than a free Apple ID's (7 days); None when it cannot be read.
pub fn paid_profile(app: &Path) -> Option<bool> {
    let profile = app.join("embedded.mobileprovision");
    let xml = sys::stdout_of("security", &["cms", "-D", "-i", &profile.to_string_lossy()]);
    let created = plist_date(&xml, "CreationDate")?;
    let expiry = plist_date(&xml, "ExpirationDate")?;
    Some(expiry.saturating_sub(created) > FREE_PROFILE_MAX_SECS)
}

fn short_lived_and_due(created: Option<u64>, expiry: Option<u64>, now: u64) -> bool {
    match (created, expiry) {
        (Some(created), Some(expiry)) => {
            expiry.saturating_sub(created) <= FREE_PROFILE_MAX_SECS && profile_due(expiry, now)
        }
        _ => false,
    }
}

/// The application identifier a profile is for (`TEAMID.bundle.id`).
fn profile_app_id(profile: &Path) -> Option<String> {
    let xml = sys::stdout_of("security", &["cms", "-D", "-i", &profile.to_string_lossy()]);
    plist_string(&xml, "application-identifier")
}

/// Expiry of the profile embedded in a built runner app.
pub fn embedded_profile_expiry(app: &Path) -> Option<u64> {
    profile_expiry(&app.join("embedded.mobileprovision"))
}

/// Whether a profile expiring at `expiry` is due for renewal at `now`.
pub fn profile_due(expiry: u64, now: u64) -> bool {
    expiry <= now.saturating_add(PROFILE_RENEW_SECS)
}

/// Move the profiles Xcode cached for this runner that are due for renewal
/// into `aside`, so the next `-allowProvisioningUpdates` build asks for a new
/// one instead of reusing them. Returns what was moved, for `restore_profiles`.
pub fn set_aside_due_profiles(team: &str, bundle: &str, aside: &Path, now: u64) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(xcode_profiles_dir()) else {
        return Vec::new();
    };
    let app_id = format!("{team}.{bundle}");
    let mut moved = Vec::new();
    for path in entries.flatten().map(|e| e.path()) {
        if path.extension().is_none_or(|ext| ext != "mobileprovision") {
            continue;
        }
        let ours = profile_app_id(&path).is_some_and(|id| runner_app_id(&id, &app_id));
        let due = profile_expiry(&path).is_some_and(|expiry| profile_due(expiry, now));
        if !(ours && due) {
            continue;
        }
        let target = aside.join(path.file_name().unwrap_or_default());
        if std::fs::create_dir_all(aside).is_ok() && std::fs::rename(&path, &target).is_ok() {
            moved.push(target);
        }
    }
    moved
}

/// Put back profiles `set_aside_due_profiles` moved (after a failed build).
pub fn restore_profiles(moved: &[PathBuf]) {
    let dir = xcode_profiles_dir();
    for path in moved {
        if let Some(name) = path.file_name() {
            if !dir.join(name).exists() {
                let _ = std::fs::rename(path, dir.join(name));
            }
        }
    }
}

/// The runner app and its UI-test host (`….xctrunner`) share one profile
/// family; both belong to this runner.
fn runner_app_id(id: &str, app_id: &str) -> bool {
    id == app_id
        || id
            .strip_prefix(app_id)
            .is_some_and(|rest| rest.starts_with('.'))
}

/// `<key>name</key><date>…</date>` in a decoded profile, as Unix seconds.
fn plist_date(xml: &str, name: &str) -> Option<u64> {
    epoch_from_utc(&plist_value(xml, name, "date")?)
}

fn plist_string(xml: &str, name: &str) -> Option<String> {
    plist_value(xml, name, "string")
}

fn plist_value(xml: &str, name: &str, tag: &str) -> Option<String> {
    let after = &xml[xml.find(&format!("<key>{name}</key>"))? + name.len() + 11..];
    let rest = after.trim_start().strip_prefix(&format!("<{tag}>"))?;
    Some(rest[..rest.find(&format!("</{tag}>"))?].trim().to_string())
}

/// `2026-10-14T07:11:39Z` as Unix seconds.
fn epoch_from_utc(text: &str) -> Option<u64> {
    let b = text.as_bytes();
    if b.len() != 20 || b[4] != b'-' || b[7] != b'-' || b[10] != b'T' || b[19] != b'Z' {
        return None;
    }
    let num = |r: std::ops::Range<usize>| text.get(r)?.parse::<i64>().ok();
    let (y, m, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (hh, mm, ss) = (num(11..13)?, num(14..16)?, num(17..19)?);
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) || hh > 23 || mm > 59 || ss > 60 {
        return None;
    }
    // Days from civil (Howard Hinnant), proleptic Gregorian.
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * ((m + 9) % 12) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    u64::try_from(days * 86_400 + hh * 3600 + mm * 60 + ss).ok()
}

/// The recorded product, when its key still matches and it still validates.
pub fn cache_read(ctx: &Ctx, key: &str) -> Option<(PathBuf, PathBuf, PathBuf)> {
    let meta = std::fs::symlink_metadata(&ctx.runner_cache).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return None;
    }
    let record: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&ctx.runner_cache).ok()?).ok()?;
    let (products, xctestrun) = cache_record_paths(&record, key, &ctx.runner_products_dir)?;
    let xctestrun_meta = std::fs::symlink_metadata(&xctestrun).ok()?;
    if !products.is_dir() || xctestrun_meta.file_type().is_symlink() || !xctestrun_meta.is_file() {
        return None;
    }
    let app = products.join(RUNNER_APP_NAME);
    let app_meta = std::fs::symlink_metadata(&app).ok()?;
    if app_meta.file_type().is_symlink() || !app_meta.is_dir() {
        return None;
    }
    validate_bundle(&app).ok()?;
    // A product whose profile is about to expire would stop launching; build
    // again, with a fresh profile.
    if embedded_profile_expiry(&app).is_some_and(|expiry| profile_due(expiry, super::retry::now()))
    {
        return None;
    }
    Some((products, app, xctestrun))
}

/// The paths a product-cache record names, when it is a v1 record for `key`
/// that points at this instance's own products directory and the
/// `.xctestrun` beside it. Nothing on disk is consulted here.
pub fn cache_record_paths(
    record: &serde_json::Value,
    key: &str,
    expected_products: &Path,
) -> Option<(PathBuf, PathBuf)> {
    if record.get("schema_version").and_then(|v| v.as_i64()) != Some(1)
        || record.get("key").and_then(|v| v.as_str()) != Some(key)
    {
        return None;
    }
    let products = record.get("products_dir")?.as_str()?;
    let xctestrun = record.get("xctestrun")?.as_str()?;
    let expected = expected_products.to_string_lossy();
    if products.trim_end_matches('/') != expected.trim_end_matches('/') {
        return None;
    }
    if !products.contains("/Build/Products/") || !xctestrun.ends_with(".xctestrun") {
        return None;
    }
    let parent = Path::new(products.trim_end_matches('/')).parent()?;
    if Path::new(xctestrun).parent()? != parent {
        return None;
    }
    Some((PathBuf::from(products), PathBuf::from(xctestrun)))
}

/// The generated xcconfig: an inherited one (kept in effect) first, then the
/// raised deployment target.
pub fn xcconfig_text(target: &str, inherited: Option<&str>) -> String {
    let mut text =
        String::from("// Generated by setup-runner.sh on every run; edits are overwritten.\n");
    text.push_str("// The selected Xcode rejects the runner project's iOS deployment target.\n");
    if let Some(inherited) = inherited {
        text.push_str(&format!("#include? \"{inherited}\"\n"));
    }
    text.push_str(&format!("IPHONEOS_DEPLOYMENT_TARGET = {target}\n"));
    text
}

// ── Xcode compatibility xcconfig ────────────────────────────────────────────

/// Write (or retire) the xcconfig that raises the runner's deployment target
/// when the selected Xcode rejects the project's own. Returns the override
/// (empty when none) and the XCODE_XCCONFIG_FILE every xcodebuild of this run
/// must see (`None` = unset it).
pub fn prepare_xcconfig(ctx: &Ctx) -> Result<(String, Option<PathBuf>), String> {
    let file = &ctx.xcconfig_file;
    if std::fs::symlink_metadata(file).is_ok_and(|m| m.file_type().is_symlink()) {
        warn(&format!(
            "refusing to use a symlinked xcconfig: {}",
            file.display()
        ));
        return Err(String::new());
    }
    let inherited_env = std::env::var("XCODE_XCCONFIG_FILE")
        .ok()
        .filter(|v| !v.is_empty());
    let Some(target) = checks::required_deployment_target(&ctx.runner_project) else {
        let _ = std::fs::remove_file(file);
        // Keep a caller's own xcconfig; drop only ours.
        let keep = inherited_env
            .filter(|v| Path::new(v) != file.as_path())
            .map(PathBuf::from);
        return Ok((String::new(), keep));
    };
    // Keep an xcconfig the caller already exported in effect; ours is applied after it.
    let mut inherited = None;
    if let Some(value) = &inherited_env {
        if Path::new(value) != file.as_path() {
            if value.contains('"') || value.contains('\n') {
                warn("ignoring inherited XCODE_XCCONFIG_FILE with an unsupported path");
            } else if value.starts_with('/') && Path::new(value).is_file() {
                inherited = Some(value.clone());
            }
        }
    }
    let text = xcconfig_text(&target, inherited.as_deref());
    sys::write_atomic(file, text.as_bytes(), 0o600).map_err(|e| e.to_string())?;
    Ok((target, Some(file.clone())))
}

#[cfg(test)]
mod tests {
    #[test]
    fn sweeps_only_runner_launch_logs_and_keeps_the_newest() {
        let root = tempfile::tempdir().unwrap();
        let make = |name: &str, extra: Option<&str>| {
            let test = root.path().join(name).join("Logs/Test");
            let bundle = test.join("Test-IPhoneUseRunner-2026.11.04_15-54-45-+0900.xcresult/Data");
            std::fs::create_dir_all(&bundle).unwrap();
            std::fs::write(bundle.join("blob"), vec![0u8; 1000]).unwrap();
            std::fs::write(test.join("LogStoreManifest.plist"), b"x").unwrap();
            if let Some(extra) = extra {
                std::fs::create_dir_all(root.path().join(name).join(extra)).unwrap();
            }
        };
        for n in 0..5 {
            make(&format!("IPhoneUseRunner-launch{n}"), None);
        }
        make("IPhoneUseRunner-opened-in-xcode", Some("Build"));
        // xcodebuild's empty per-action folders do not make a directory a build…
        make("IPhoneUseRunner-launch-with-empty-logs", Some("Logs/Build"));
        // …but a build log does.
        make("IPhoneUseRunner-built", Some("Logs/Build"));
        std::fs::write(root.path().join("IPhoneUseRunner-built/Logs/Build/x.xcactivitylog"), b"log").unwrap();
        make("SomeOtherApp-abc", None);
        // Nothing idle long enough yet: a launch in progress is never removed.
        assert_eq!(sweep_runner_launch_logs(root.path(), std::time::Duration::from_secs(600), 3, None), (0, 0));
        let (removed, freed) = sweep_runner_launch_logs(root.path(), std::time::Duration::ZERO, 3, None);
        assert_eq!(removed, 3, "six launch dirs, three kept");
        assert!(freed >= 2000);
        let left: Vec<String> = std::fs::read_dir(root.path()).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        assert!(left.contains(&"IPhoneUseRunner-opened-in-xcode".to_string()), "a project build is not ours to clean");
        assert!(left.contains(&"IPhoneUseRunner-built".to_string()), "Logs/Build with a build log is not ours to clean");
        assert!(left.contains(&"SomeOtherApp-abc".to_string()));
        assert_eq!(left.iter().filter(|n| n.starts_with("IPhoneUseRunner-launch")).count(), 3);
        assert_eq!(sweep_runner_launch_logs(&root.path().join("missing"), std::time::Duration::ZERO, 0, None), (0, 0));
    }

    #[test]
    fn sweep_spares_launches_of_a_running_xcodebuild_and_takes_old_test_results() {
        let root = tempfile::tempdir().unwrap();
        for name in ["IPhoneUseRunner-old", "IPhoneUseRunner-live"] {
            let test = root.path().join(name).join("Logs/Test");
            std::fs::create_dir_all(&test).unwrap();
            std::fs::write(test.join("LogStoreManifest.plist"), b"x").unwrap();
        }
        let results = root.path().join("IPhoneUseRunner-old/TestResults");
        std::fs::create_dir_all(&results).unwrap();
        std::fs::write(results.join("metadata.db"), b"x").unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(7200);
        for file in ["IPhoneUseRunner-old/Logs/Test/LogStoreManifest.plist", "IPhoneUseRunner-old/TestResults/metadata.db"] {
            std::fs::File::options().write(true).open(root.path().join(file)).unwrap().set_modified(old).unwrap();
        }
        for dir in ["IPhoneUseRunner-old/Logs/Test", "IPhoneUseRunner-old/Logs", "IPhoneUseRunner-old/TestResults", "IPhoneUseRunner-old"] {
            std::fs::File::open(root.path().join(dir)).unwrap().set_modified(old).unwrap();
        }
        let busy = Some(std::time::SystemTime::now() - std::time::Duration::from_secs(3600));
        let (removed, _) = sweep_runner_launch_logs(root.path(), std::time::Duration::ZERO, 0, busy);
        assert_eq!(removed, 1);
        assert!(!root.path().join("IPhoneUseRunner-old").exists(), "TestResults with only its index is a launch leftover");
        assert!(root.path().join("IPhoneUseRunner-live").exists(), "a running xcodebuild's launch stays");
        // Something else in TestResults is not ours.
        let other = root.path().join("IPhoneUseRunner-other");
        std::fs::create_dir_all(other.join("Logs/Test")).unwrap();
        std::fs::create_dir_all(other.join("TestResults/Attachments")).unwrap();
        assert!(!only_runner_launch_logs(&other));
        // Nor is a directory that merely carries the index's name.
        let named = root.path().join("IPhoneUseRunner-named");
        std::fs::create_dir_all(named.join("Logs/Test")).unwrap();
        std::fs::create_dir_all(named.join("TestResults/metadata.db-dir")).unwrap();
        assert!(!only_runner_launch_logs(&named));
    }

    #[test]
    fn oldest_xcodebuild_start_reads_ps_etime() {
        assert_eq!(parse_etime("05:07"), Some(307));
        assert_eq!(parse_etime("01:00:00"), Some(3600));
        assert_eq!(parse_etime("2-01:00:00"), Some(2 * 86_400 + 3600));
        assert_eq!(parse_etime("garbage"), None);
        let ps = "  10:00 /Applications/Xcode.app/Contents/Developer/usr/bin/xcodebuild -destination x test-without-building\n\
                  1-00:00:00 /usr/bin/xcodebuild-helper\n\
                  20:00 /bin/zsh -c xcodebuild\n\
                  00:30 xcodebuild build\n";
        let since = oldest_xcodebuild_start(ps).unwrap();
        let ago = std::time::SystemTime::now().duration_since(since).unwrap().as_secs();
        assert!((659..=662).contains(&ago), "oldest is the 10-minute xcodebuild plus a minute: {ago}");
        assert_eq!(oldest_xcodebuild_start("  00:01 /bin/sleep 5\n"), None);
        assert!(runs_xcodebuild("/Applications/Xcode 16.app/Contents/Developer/usr/bin/xcodebuild -destination x"));
        assert!(runs_xcodebuild("xcodebuild"));
        assert!(!runs_xcodebuild("/bin/zsh -c xcodebuild"));
        assert!(!runs_xcodebuild("/usr/bin/grep -e /xcodebuild x"));
        assert!(!runs_xcodebuild("/usr/bin/xcodebuild-helper"));
    }

    fn xctestrun_with(body: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("IPhoneUseRunner_iphoneos27.2-arm64.xctestrun");
        std::fs::write(
            &path,
            format!(r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>{body}
<key>__xctestrun_metadata__</key><dict><key>FormatVersion</key><integer>1</integer></dict>
</dict></plist>"#),
        )
        .unwrap();
        (dir, path)
    }

    fn target_keys(value: &plist::Dictionary) -> Vec<(String, String)> {
        super::NO_TEST_RECORDING
            .iter()
            .map(|(k, _)| (k.to_string(), value.get(k).and_then(plist::Value::as_string).unwrap_or("").to_string()))
            .collect()
    }

    #[test]
    fn xctestrun_stops_screen_recording_in_both_formats() {
        let want: Vec<(String, String)> = super::NO_TEST_RECORDING.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        // Format 1: what Xcode 26/27 builds for the runner today.
        let (_d, path) = xctestrun_with(
            "<key>IPhoneUseRunnerUITests</key><dict><key>TestBundlePath</key><string>x</string>\
             <key>PreferredScreenCaptureFormat</key><string>screenRecording</string>\
             <key>SystemAttachmentLifetime</key><string>deleteOnSuccess</string>\
             <key>UserAttachmentLifetime</key><string>deleteOnSuccess</string></dict>",
        );
        assert_eq!(super::disable_test_recording(&path), Ok(true));
        let value = plist::Value::from_file(&path).unwrap();
        let root = value.as_dictionary().unwrap();
        assert_eq!(target_keys(root["IPhoneUseRunnerUITests"].as_dictionary().unwrap()), want);
        assert!(root.contains_key("__xctestrun_metadata__"), "metadata kept");
        assert_eq!(super::disable_test_recording(&path), Ok(false), "already right: no rewrite");
        // Format 2.
        let (_d2, path2) = xctestrun_with(
            "<key>TestConfigurations</key><array><dict><key>TestTargets</key><array><dict>\
             <key>BlueprintName</key><string>IPhoneUseRunnerUITests</string>\
             <key>PreferredScreenCaptureFormat</key><string>screenRecording</string></dict></array></dict></array>",
        );
        assert_eq!(super::disable_test_recording(&path2), Ok(true));
        let value = plist::Value::from_file(&path2).unwrap();
        let target = value.as_dictionary().unwrap()["TestConfigurations"].as_array().unwrap()[0].as_dictionary().unwrap()["TestTargets"]
            .as_array()
            .unwrap()[0]
            .as_dictionary()
            .unwrap()
            .clone();
        assert_eq!(target_keys(&target), want);
        // A diagnostics launch puts Xcode's values back.
        assert_eq!(super::set_test_recording(&path2, &super::XCODE_TEST_RECORDING), Ok(true));
        let value = plist::Value::from_file(&path2).unwrap();
        let format = value.as_dictionary().unwrap()["TestConfigurations"].as_array().unwrap()[0].as_dictionary().unwrap()["TestTargets"]
            .as_array()
            .unwrap()[0]
            .as_dictionary()
            .unwrap()["PreferredScreenCaptureFormat"]
            .as_string()
            .map(str::to_string);
        assert_eq!(format.as_deref(), Some("screenRecording"));
        assert!(super::disable_test_recording(&path2.with_extension("missing")).is_err());
        let leftovers: Vec<_> = std::fs::read_dir(path2.parent().unwrap()).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().ends_with(".tmp")).collect();
        assert!(leftovers.is_empty());
    }

    #[test]
    fn a_full_phone_is_told_apart_from_a_broken_product() {
        let full = log("2026-11-05 11:02:03.1+0800 xcodebuild[1:2] Failed to install the app on the device. (MIInstallerErrorDomain error 4: Insufficient storage. Requires 52887552 bytes; only 756000 bytes available.)\n");
        assert!(log_shows_storage_full(full.path()));
        // Still a product-level failure by the old test, which is why the
        // storage check has to come first.
        assert!(log_shows_product_failure(full.path()));
        assert_eq!(storage_full_bytes(full.path()), (Some(52_887_552), Some(756_000)));
        let bare = log("Error: Not enough storage is available on the device\n");
        assert!(log_shows_storage_full(bare.path()));
        assert_eq!(storage_full_bytes(bare.path()), (None, None));
        let broken = log("Failed to install the app on the device. (0xe8008001)\n");
        assert!(!log_shows_storage_full(broken.path()));
        // A full Mac disk is not the phone's storage.
        assert!(!log_shows_storage_full(log("error: No space left on device\n").path()));
    }

    #[test]
    fn runner_launch_turns_diagnostics_off_only_when_xcodebuild_has_the_flag() {
        assert!(supports_no_test_diagnostics("    -collect-test-diagnostics on-failure|never   Whether or not testing collects"));
        assert!(!supports_no_test_diagnostics("usage: xcodebuild [-project <projectname>]"));
    }

    use super::*;

    #[test]
    fn connection_evidence_uses_the_same_current_log_window_as_revocation() {
        let old = "communicating with a remote process: The connection was invalidated.\n";
        let file = log(old);
        let mark = old.len() as u64;
        assert!(log_shows_connection_invalidated(file.path(), 0));
        assert!(!log_shows_connection_invalidated(file.path(), mark));
        std::fs::write(file.path(), format!("{old}Not authorized for performing UI testing actions\n")).unwrap();
        assert!(log_shows_automation_revoked(file.path(), mark));
        assert!(!log_shows_connection_invalidated(file.path(), mark));
        std::fs::write(file.path(), old).unwrap();
        assert!(log_shows_connection_invalidated(file.path(), mark + 100));
    }

    #[test]
    fn a_watchdog_restart_in_the_current_window_reads_as_a_crash() {
        // #413: the runner vanished between two polls; xcodebuild says why.
        let old = "13:32:21.098  ipu-runner: GET /wda/locked -> 200 (1.2 ms)\n";
        let crash = "Restarting after unexpected exit, crash, or test timeout; summary will include totals from previous launches.\n";
        let file = log(&format!("{crash}{old}"));
        let mark = (crash.len() + old.len()) as u64;
        assert!(log_shows_runner_crash(file.path(), 0));
        assert!(!log_shows_runner_crash(file.path(), mark));
        std::fs::write(file.path(), format!("{crash}{old}{crash}")).unwrap();
        assert!(log_shows_runner_crash(file.path(), mark));
        assert!(!log_shows_automation_revoked(file.path(), mark));
        // A restart the runner came back from is not why it ended later.
        let served = "ServerURLHere->http://10.0.0.2:8100<-ServerURLHere\n";
        std::fs::write(file.path(), format!("{crash}{old}{crash}{served}")).unwrap();
        assert!(!log_shows_runner_crash(file.path(), mark));
        std::fs::write(file.path(), format!("{crash}{old}{crash}{served}{crash}")).unwrap();
        assert!(log_shows_runner_crash(file.path(), mark));
    }

    #[test]
    fn the_cache_key_carries_the_embed_library_hash() {
        let ctx = crate::setup::ctx::tests_support::ctx();
        let key = |embed: &str| cache_key(&ctx, "src", "b", "t", "u", "16", "18.0", "", embed);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(super::super::embed::LIB_NAME);
        let lib = |bytes: &[u8]| {
            std::fs::write(&path, bytes).unwrap();
            super::super::embed::EmbedLib {
                path: path.clone(),
                sha256: hex::encode(<sha2::Sha256 as sha2::Digest>::digest(bytes)),
            }
        };
        let component = super::super::embed::cache_component;
        let one = lib(b"one");
        let plain = key(&component(None));
        let linked = key(&component(Some(&one)));
        assert_ne!(plain, linked, "linking the library must rebuild");
        assert!(linked.ends_with(&format!("|embed:{}", one.sha256)));
        assert_eq!(linked, key(&component(Some(&lib(b"one")))), "same library reuses");
        assert_ne!(linked, key(&component(Some(&lib(b"two")))), "a new library rebuilds");
    }

    #[test]
    fn only_a_change_an_upgrade_makes_counts_as_an_upgrade_rebuild() {
        let ctx = crate::setup::ctx::tests_support::ctx();
        let key = |src: &str, udid: &str, xcode: &str, embed: &str| {
            format!(
                "{}|icon:none",
                cache_key(&ctx, src, "b", "t", udid, xcode, "18.0", "", embed)
            )
        };
        let before = key("src1", "u", "16", "embed:aa");
        // A release replaced the on-phone daemon library, or the sources.
        assert!(upgrade_rebuild(&before, &key("src1", "u", "16", "embed:bb")));
        assert!(upgrade_rebuild(&before, &key("src2", "u", "16", "embed:bb")));
        // Nothing changed, or something an upgrade does not change.
        assert!(!upgrade_rebuild(&before, &before));
        assert!(!upgrade_rebuild(&before, &key("src1", "other", "16", "embed:bb")));
        assert!(!upgrade_rebuild(&before, &key("src1", "u", "17", "embed:aa")));
        assert!(!upgrade_rebuild("", &before));
        assert!(!upgrade_rebuild("v2|x|y", &before));
    }

    struct InheritedLockChild(libc::pid_t);
    impl InheritedLockChild {
        fn alive(&self) -> bool {
            unsafe { libc::waitpid(self.0, std::ptr::null_mut(), libc::WNOHANG) == 0 }
        }
    }
    impl Drop for InheritedLockChild {
        fn drop(&mut self) {
            // Only the child this test forked; an unreaped child PID cannot be reused.
            if self.alive() {
                unsafe {
                    libc::kill(self.0, libc::SIGKILL);
                    while libc::waitpid(self.0, std::ptr::null_mut(), 0) < 0 {
                        if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted { break; }
                    }
                }
            }
        }
    }

    fn fork_with_build_lock(held: BuildLock, drop_in_child: bool) -> (BuildLock, InheritedLockChild) {
        use std::io::Read;
        use std::os::fd::{AsRawFd, FromRawFd};
        let mut pipe = [0; 2];
        assert_eq!(unsafe { libc::pipe(pipe.as_mut_ptr()) }, 0);
        let pid = unsafe { libc::fork() };
        if pid < 0 {
            unsafe { libc::close(pipe[0]); libc::close(pipe[1]); }
            panic!("test fork failed");
        }
        if pid == 0 {
            // After fork use only descriptor cleanup, syscalls and _exit, never
            // allocation, logging, or inherited runtime/allocator locks.
            unsafe { libc::close(pipe[0]); }
            if drop_in_child { drop(held); }
            if unsafe { libc::write(pipe[1], b"R".as_ptr().cast(), 1) } != 1 {
                unsafe { libc::_exit(2) }
            }
            unsafe { libc::close(pipe[1]); }
            loop { unsafe { libc::pause(); } }
        }
        let child = InheritedLockChild(pid);
        unsafe { libc::close(pipe[1]); }
        let mut ready = unsafe { std::fs::File::from_raw_fd(pipe[0]) };
        let mut poll = libc::pollfd { fd: ready.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now()).as_millis().min(5000) as i32;
            let result = unsafe { libc::poll(&mut poll, 1, remaining) };
            if result < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted { continue; }
            assert!(result > 0, "child did not signal within the bounded observation window");
            break;
        }
        let mut byte = [0]; ready.read_exact(&mut byte).unwrap(); assert_eq!(byte, *b"R");
        assert!(child.alive());
        (held, child)
    }

    #[test]
    fn build_lock_owner_drop_releases_even_with_an_inherited_descriptor() {
        let home = tempfile::tempdir().unwrap();
        let instance = crate::instance::Instance::derive("", home.path(), None).unwrap();
        let ctx = Ctx::paths(instance); std::fs::create_dir_all(ctx.state_dir()).unwrap();
        let held = try_build_lock(&ctx).unwrap().unwrap();
        let (held, child) = fork_with_build_lock(held, false);
        drop(held);
        assert!(child.alive());
        assert!(try_build_lock(&ctx).unwrap().is_some(), "owner drop must release while a forked child still holds the descriptor");
    }

    #[test]
    fn build_lock_child_drop_does_not_release_the_parent_lock() {
        let home = tempfile::tempdir().unwrap();
        let instance = crate::instance::Instance::derive("", home.path(), None).unwrap();
        let ctx = Ctx::paths(instance); std::fs::create_dir_all(ctx.state_dir()).unwrap();
        let held = try_build_lock(&ctx).unwrap().unwrap();
        let (_held, _child) = fork_with_build_lock(held, true);
        assert!(try_build_lock(&ctx).unwrap().is_none(), "borrowed child must not unlock its parent's critical section");
    }

    #[test]
    fn the_build_lock_admits_one_holder_at_a_time() {
        let home = tempfile::tempdir().unwrap();
        let instance =
            crate::instance::Instance::derive("", home.path(), None).expect("default instance");
        let ctx = Ctx::paths(instance);
        std::fs::create_dir_all(ctx.state_dir()).unwrap();
        let held = try_build_lock(&ctx).unwrap().expect("a free lock is taken");
        assert!(try_build_lock(&ctx).unwrap().is_none(), "a held lock is refused");
        drop(held);
        assert!(try_build_lock(&ctx).unwrap().is_some(), "released on drop");
    }

    #[test]
    fn an_unusable_build_lock_is_an_error_not_a_wait() {
        let home = tempfile::tempdir().unwrap();
        let instance =
            crate::instance::Instance::derive("", home.path(), None).expect("default instance");
        let ctx = Ctx::paths(instance);
        std::fs::create_dir_all(ctx.state_dir()).unwrap();
        let elsewhere = home.path().join("elsewhere");
        std::fs::write(&elsewhere, b"").unwrap();
        std::os::unix::fs::symlink(&elsewhere, ctx.state_dir().join("runner-build.lock")).unwrap();
        assert!(try_build_lock(&ctx).is_err(), "a symlinked lock is refused, not waited on");
    }

    #[test]
    fn the_prebuild_load_limit_defaults_to_the_core_count() {
        assert_eq!(prebuild_load_limit(10, None), 10.0);
        assert_eq!(prebuild_load_limit(0, None), 1.0);
        assert_eq!(prebuild_load_limit(10, Some("4.5")), 4.5);
        assert_eq!(prebuild_load_limit(10, Some("junk")), 10.0);
        assert_eq!(prebuild_load_limit(10, Some("-1")), 10.0);
    }

    // `security cms -D -i embedded.mobileprovision` of a free Apple ID runner,
    // trimmed to the keys read.
    const PROFILE_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0">
<dict>
	<key>CreationDate</key>
	<date>2026-10-07T07:11:39Z</date>
	<key>Entitlements</key>
	<dict>
		<key>application-identifier</key>
		<string>X547QK48BD.com.leeguoo.iphone-use.runner.x547qk48bd.xctrunner</string>
	</dict>
	<key>ExpirationDate</key>
	<date>2026-10-14T07:11:39Z</date>
</dict>
</plist>"#;

    #[test]
    fn profile_dates_and_app_id_read_from_the_decoded_profile() {
        assert_eq!(
            plist_date(PROFILE_XML, "ExpirationDate"),
            Some(1_791_961_899)
        );
        assert_eq!(
            plist_date(PROFILE_XML, "CreationDate"),
            Some(1_791_961_899 - 7 * 86_400)
        );
        assert_eq!(
            plist_string(PROFILE_XML, "application-identifier").as_deref(),
            Some("X547QK48BD.com.leeguoo.iphone-use.runner.x547qk48bd.xctrunner")
        );
        assert_eq!(plist_date(PROFILE_XML, "Missing"), None);
        assert_eq!(plist_date("", "ExpirationDate"), None);
    }

    #[test]
    fn utc_dates_convert_like_date_dash_j() {
        assert_eq!(epoch_from_utc("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(epoch_from_utc("2000-02-29T12:00:00Z"), Some(951_825_600));
        assert_eq!(epoch_from_utc("2026-10-14T07:11:39Z"), Some(1_791_961_899));
        assert_eq!(epoch_from_utc("2026-13-01T00:00:00Z"), None);
        assert_eq!(epoch_from_utc("2026-10-14 07:11:39"), None);
        assert_eq!(epoch_from_utc("1969-12-31T23:59:59Z"), None);
    }

    #[test]
    fn only_a_short_lived_profile_is_renewed_ahead_of_time() {
        let created = 1_791_961_899 - 7 * 86_400;
        let expiry = 1_791_961_899;
        let early = expiry - PROFILE_RENEW_SECS - 1;
        let due = expiry - 3600;
        assert!(!short_lived_and_due(Some(created), Some(expiry), early));
        assert!(short_lived_and_due(Some(created), Some(expiry), due));
        let paid_created = expiry - 365 * 86_400;
        assert!(
            !short_lived_and_due(Some(paid_created), Some(expiry), due),
            "a paid team's year-long profile is not renewed ahead of time"
        );
        assert!(
            !short_lived_and_due(None, Some(expiry), due),
            "unreadable profile"
        );
    }

    #[test]
    fn a_profile_is_due_within_the_renewal_window() {
        let expiry = 1_791_961_899;
        assert!(!profile_due(expiry, expiry - PROFILE_RENEW_SECS - 1));
        assert!(profile_due(expiry, expiry - PROFILE_RENEW_SECS));
        assert!(profile_due(expiry, expiry + 1), "an expired profile is due");
    }

    #[test]
    fn the_runner_and_its_xctrunner_host_share_the_profile_family() {
        let ours = "X547QK48BD.com.leeguoo.iphone-use.runner.x547qk48bd";
        assert!(runner_app_id(ours, ours));
        assert!(runner_app_id(&format!("{ours}.xctrunner"), ours));
        assert!(
            !runner_app_id(&format!("{ours}2"), ours),
            "a longer bundle id is another app"
        );
        assert!(!runner_app_id("X547QK48BD.com.example.app", ours));
    }

    #[test]
    fn the_refusal_wait_is_measured_from_the_last_running_tests_line() {
        // Hardware (guouli over Wi-Fi): 30 s from "Running tests" to the refusal.
        let text = "\
2026-10-07 16:35:25.719450+0900 iPhoneUse-Runner[3279:926495] [Default] Running tests...
2026-10-07 16:35:55.771658+0900 iPhoneUse-Runner[3279:926528] [DTXConnection] Connection peer refused channel request for \"dtxproxy:XCTestDriverInterface:XCTestManager_IDEInterface\"; channel canceled
";
        assert_eq!(refusal_wait_in(text), Some(30));
        // An instant refusal, across midnight and a timezone offset.
        let instant = "\
2026-10-07 23:59:59.900000-0700 r[1:2] [Default] Running tests...
2026-10-08 00:00:00.100000-0700 r[1:3] refused channel request for \"dtxproxy:XCTestDriverInterface:XCTestManager_IDEInterface\"
";
        assert_eq!(refusal_wait_in(instant), Some(1));
        assert_eq!(refusal_wait_in("Testing failed: exited with code 74"), None);
        assert_eq!(
            refusal_wait_in(
                "garbage Running tests...\n2026-10-07 16:35:55 refused XCTestManager_IDEInterface"
            ),
            None
        );
    }

    fn log(text: &str) -> tempfile::NamedTempFile {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), text).unwrap();
        file
    }

    #[test]
    fn classifiers_follow_the_shell_patterns() {
        assert!(log_shows_lock(log("x Unlock iPhone to Continue").path()));
        assert!(log_shows_lock(log("DevicePrep failed Code=-3 now").path()));
        assert!(
            !log_shows_lock(log("Code=-3\ndeviceprep").path()),
            "the two must share a line"
        );
        assert!(log_shows_ide_refusal(
            log("exited with code 74 before").path()
        ));
        assert!(log_shows_ide_refusal(log("exited with code 74").path()));
        assert!(!log_shows_ide_refusal(log("exited with code 745").path()));
        assert!(log_shows_ide_refusal(
            log("dtxproxy:XCTestDriverInterface:XCTestManager_IDEInterface").path()
        ));
        assert!(log_shows_automation_disabled(
            log("(Underlying Error: Timed out while enabling automation mode.)").path()
        ));
        // Hardware, iOS 27.2: both volume keys held while the runner served.
        let ready = "2026-10-26 00:31:06.268727+0900 iPhoneUse-Runner[20117:3948577] ipu-runner: GET /source -> 200 (14.3 ms)\n";
        let revoked = format!("{ready}2026-10-26 00:31:20.965936+0900 iPhoneUse-Runner[20117:3948528] ipu-runner: xctest issue suppressed: Failed to get system application: Not authorized for performing UI testing actions.\n");
        let file = log(&revoked);
        assert!(log_shows_automation_revoked(file.path(), 0));
        assert!(log_shows_automation_revoked(file.path(), ready.len() as u64));
        assert!(
            !log_shows_automation_revoked(file.path(), log_len(file.path())),
            "only lines after the mark count"
        );
        assert!(!log_shows_automation_revoked(log(ready).path(), 0));
        assert!(
            log_shows_automation_revoked(file.path(), u64::MAX),
            "a capped log is read from its start"
        );
        // Hardware, iOS 27.2 (zh-CN): the passcode prompt cancelled on the phone.
        let canceled = log(r#"2026-10-25 02:15:01.251711+0900 iPhoneUse-Runner[17603:3266718] [Default] Failed to initialize for UI testing: Error Domain=com.apple.LocalAuthentication Code=-2 "Canceled by user." UserInfo={NSDebugDescription=Canceled by user., NSLocalizedDescription=认证已取消。, BiometryType=2}"#);
        assert!(log_shows_passcode_canceled(canceled.path()));
        assert!(log_shows_automation_disabled(canceled.path()));
        assert!(!log_shows_passcode_canceled(
            log("(Underlying Error: Timed out while enabling automation mode.)").path()
        ));
        assert!(log_shows_device_unavailable(
            log("xcodebuild: error: Timed out waiting for all destinations matching the provided destination specifier to become available\n\t\t{ platform:iOS, id:00008150-000A60EC1A02401C, error:Browsing on the local area network for iPhone }").path()
        ));
        assert!(
            !log_shows_device_unavailable(
                log("xcodebuild: error: Unable to find a destination matching the provided destination specifier: { generic:1, platform:iOS }").path()
            ),
            "a missing iOS platform is not an unreachable phone"
        );
        // A Wi-Fi tunnel drop under a live runner (hardware, iOS 27.0.1): the
        // runner ends, but not from the phone.
        let severed = log("Testing failed:\n\tAn error occurred while communicating with a remote process.\n\ttestServe() encountered an error (Encountered a problem with the test runner after launch. (Underlying Error: An error occurred while communicating with a remote process. (Underlying Error: The connection was invalidated.)))\n");
        assert!(log_shows_connection_invalidated(severed.path(), 0));
        assert!(!log_shows_product_failure(severed.path()));
        assert!(!log_shows_connection_invalidated(
            log("Test Case '-[RunnerTests testServe]' failed (2.104 seconds).").path(), 0
        ));
        assert!(!log_shows_connection_invalidated(
            log("Underlying Error: The connection was invalidated.").path(), 0
        ));
        // What a runner that lost the race for port 8100 leaves behind: a
        // failed test, not a failed product (#265).
        let busy = log("2026-10-11 03:07:41.512+0900 IPhoneUseRunnerUITests-Runner[812:40211] ipu-runner: port 8100 on the phone is already in use \u{2014} another runner (or a previous one still exiting) holds it\n\
            /Users/x/runner/IPhoneUseRunnerUITests/RunnerTests.swift:153: error: -[RunnerTests testServe] : failed - ipu-runner: port 8100 on the phone is already in use \u{2014} another runner (or a previous one still exiting) holds it\n\
            Test Case '-[RunnerTests testServe]' failed (2.104 seconds).\n\
            Failing tests:\n\tRunnerTests.testServe()\n** TEST EXECUTE FAILED **\n");
        assert!(log_shows_port_in_use(busy.path()));
        assert!(!log_shows_product_failure(busy.path()));
        assert!(!log_shows_lock(busy.path()));
        assert!(!log_shows_ide_refusal(busy.path()));
        assert!(!log_shows_port_in_use(
            log("ipu-runner: could not listen on port 8100: POSIXErrorCode(rawValue: 13)").path()
        ));
        assert!(log_shows_product_failure(log("Error 0xE8008001").path()));
        assert!(!log_shows_product_failure(
            log("Failed to establish communication with the test runner").path()
        ));
        assert!(log_shows_profile_failure(
            log("error: No profiles for 'com.x' were found").path()
        ));
        assert!(log_shows_profile_failure(
            log("Signing for \"X\" requires a provisioning profile.").path()
        ));
        assert!(!log_shows_profile_failure(log("No profiles here").path()));
        assert!(log_shows_no_accounts(
            log("No Accounts: Add a new account").path()
        ));
        assert_eq!(
            server_url(log("t ServerURLHere->http://192.168.0.51:8100<-ServerURLHere\n").path())
                .as_deref(),
            Some("http://192.168.0.51:8100")
        );
        assert_eq!(server_url(log("nothing").path()), None);
    }

    #[test]
    fn asc_flags_are_appended_in_order() {
        let mut ctx = crate::setup::ctx::tests_support::ctx();
        let base = vec!["-destination".to_string(), "platform=iOS,id=AB".to_string()];
        assert_eq!(xcodebuild_args(&ctx, &base).unwrap(), base);
        ctx.asc_key_path = "/k/My Key.p8".into();
        ctx.asc_key_id = "KEY1".into();
        ctx.asc_issuer_id = "iss-1".into();
        let args = xcodebuild_args(&ctx, &base).unwrap();
        assert_eq!(
            args[2..],
            [
                "-allowProvisioningUpdates",
                "-authenticationKeyPath",
                "/k/My Key.p8",
                "-authenticationKeyID",
                "KEY1",
                "-authenticationKeyIssuerID",
                "iss-1",
                "-allowProvisioningDeviceRegistration"
            ]
        );
        ctx.asc_key_path = "relative.p8".into();
        assert!(xcodebuild_args(&ctx, &base).is_err());
    }

    #[test]
    fn the_source_hash_is_read_back_from_a_cache_key() {
        let ctx = crate::setup::ctx::tests_support::ctx();
        let key = cache_key(&ctx, "abc123", "b", "T", "U", "27.0", "27.0", "", "");
        assert_eq!(key_source_hash(&key), Some("abc123"));
        // The icon component setup appends does not disturb it.
        assert_eq!(key_source_hash(&format!("{key}|icon:xyz")), Some("abc123"));
        assert_eq!(key_source_hash("v2|abc|b"), None, "an older key format");
        assert_eq!(key_source_hash("v3||b"), None);
        assert_eq!(key_source_hash(""), None);
    }

    #[test]
    fn cache_records_must_point_at_this_instances_products() {
        let products = Path::new("/s/runner-build/Build/Products/Debug-iphoneos");
        let good = json!({
            "schema_version": 1, "key": "k",
            "products_dir": "/s/runner-build/Build/Products/Debug-iphoneos",
            "xctestrun": "/s/runner-build/Build/Products/IPhoneUseRunner_iphoneos27.0-arm64.xctestrun",
        });
        assert!(cache_record_paths(&good, "k", products).is_some());
        assert!(
            cache_record_paths(&good, "other-key", products).is_none(),
            "a changed key rebuilds"
        );
        let mut bad = good.clone();
        bad["schema_version"] = json!(2);
        assert!(cache_record_paths(&bad, "k", products).is_none());
        let mut elsewhere = good.clone();
        elsewhere["products_dir"] = json!("/other/Build/Products/Debug-iphoneos");
        assert!(
            cache_record_paths(&elsewhere, "k", products).is_none(),
            "another instance's products are never reused"
        );
        let mut stray = good.clone();
        stray["xctestrun"] = json!("/s/runner-build/Build/IPhoneUseRunner.xctestrun");
        assert!(
            cache_record_paths(&stray, "k", products).is_none(),
            "the .xctestrun must sit beside the products"
        );
        let mut not_run = good;
        not_run["xctestrun"] = json!("/s/runner-build/Build/Products/x.plist");
        assert!(cache_record_paths(&not_run, "k", products).is_none());
    }

    #[test]
    fn the_xcconfig_keeps_an_inherited_one_first() {
        let text = xcconfig_text("15.0", Some("/u/mine.xcconfig"));
        let include = text.find("#include? \"/u/mine.xcconfig\"").unwrap();
        let target = text.find("IPHONEOS_DEPLOYMENT_TARGET = 15.0").unwrap();
        assert!(include < target);
        assert!(!xcconfig_text("15.0", None).contains("#include"));
    }

    #[test]
    fn xctestrun_resolution() {
        let dir = tempfile::tempdir().unwrap();
        let products = dir.path().join("Build/Products/Debug-iphoneos");
        std::fs::create_dir_all(&products).unwrap();
        let parent = products.parent().unwrap();
        assert_eq!(resolve_xctestrun(&products, Some("27.0")), None);
        std::fs::write(
            parent.join("IPhoneUseRunner_iphoneos26.4-arm64.xctestrun"),
            "",
        )
        .unwrap();
        assert!(
            resolve_xctestrun(&products, Some("27.0")).is_some(),
            "one file is used as-is"
        );
        std::fs::write(
            parent.join("IPhoneUseRunner_iphoneos27.0-arm64.xctestrun"),
            "",
        )
        .unwrap();
        assert_eq!(
            resolve_xctestrun(&products, Some("27.0")).unwrap(),
            parent.join("IPhoneUseRunner_iphoneos27.0-arm64.xctestrun")
        );
        assert_eq!(
            resolve_xctestrun(&products, Some("28.0")),
            None,
            "ambiguous"
        );
    }

    #[test]
    fn bundle_structure() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("iPhoneUse-Runner.app");
        std::fs::create_dir_all(&app).unwrap();
        assert_eq!(
            validate_bundle_structure(&app).unwrap_err(),
            "runner contains no PlugIns/*.xctest bundle"
        );
        let test = app.join("PlugIns/IPhoneUseRunnerUITests.xctest");
        std::fs::create_dir_all(&test).unwrap();
        assert_eq!(
            validate_bundle_structure(&app).unwrap_err(),
            "./Info.plist is missing"
        );
        let plist = |exe: &str| {
            format!("<?xml version=\"1.0\"?><plist version=\"1.0\"><dict><key>CFBundleExecutable</key><string>{exe}</string></dict></plist>")
        };
        std::fs::write(app.join("Info.plist"), plist("Runner")).unwrap();
        std::fs::write(test.join("Info.plist"), plist("Tests")).unwrap();
        assert_eq!(
            validate_bundle_structure(&app).unwrap_err(),
            "./Runner is missing or not executable"
        );
        for exe in [app.join("Runner"), test.join("Tests")] {
            std::fs::write(&exe, "").unwrap();
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        validate_bundle_structure(&app).unwrap();
        std::fs::write(app.join("PlugIns/x.cstemp"), "").unwrap();
        assert!(validate_bundle_structure(&app)
            .unwrap_err()
            .starts_with("signing temporary file found"));
    }
}
