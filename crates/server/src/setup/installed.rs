//! Wi-Fi launches may reuse the exact XCTest bundle from a verified install.
//! The device container UUID changes on reinstall. Never use a floating
//! __TESTHOST__ path for this: the same bundle ID can contain an older Runner.
use super::{ctx::RUNNER_APP_NAME, embed, sys};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

const RECEIPT: &str = "runner-installed-v1";
const PLAN: &str = "IPhoneUseRunner_wifi.xctestrun";
const TEST: &str = "PlugIns/iPhoneUse.xctest";
const PREFIX: &str = "ipu-runner: installation-id=";

fn valid_id(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_digit() || (b'A'..=b'F').contains(&b),
        })
}

fn fingerprint(key: &str, app: &Path) -> Option<String> {
    // The product key covers target, team, sources, SDK and embedded daemon.
    // A re-sign or clean build under the same key must invalidate reuse too.
    let mut hash = Sha256::new();
    hash.update(key.as_bytes());
    for file in [
        "iPhoneUse-Runner",
        "PlugIns/iPhoneUse.xctest/iPhoneUse",
        "embedded.mobileprovision",
    ] {
        hash.update(embed::file_sha256(&app.join(file))?.as_bytes());
    }
    Some(hex::encode(hash.finalize()))
}

fn destination_plan(mut plan: plist::Value, bundle: &str, id: &str) -> Option<plist::Value> {
    if !valid_id(id) || !bundle.ends_with(".xctrunner") {
        return None;
    }
    let root = plan.as_dictionary_mut()?;
    if root
        .keys()
        .any(|k| k != "__xctestrun_metadata__" && k != "IPhoneUseRunnerUITests")
    {
        return None;
    }
    let t = root
        .get_mut("IPhoneUseRunnerUITests")?
        .as_dictionary_mut()?;
    if t.get("TestHostBundleIdentifier")?.as_string()? != bundle
        || t.get("TestHostPath")?.as_string()? != "__TESTROOT__/Debug-iphoneos/iPhoneUse-Runner.app"
        || t.get("TestBundlePath")?.as_string()? != "__TESTHOST__/PlugIns/iPhoneUse.xctest"
        || !t.get("UseUITargetAppProvidedByTests")?.as_boolean()?
        || !t.get("IsUITestBundle")?.as_boolean()?
        || t.contains_key("UITargetAppPath")
    {
        return None;
    }
    for k in ["TestHostPath", "TestBundlePath", "DependentProductPaths"] {
        t.remove(k);
    }
    // Required by Xcode even though this test supplies its own UI targets.
    t.insert(
        "UITargetAppBundleIdentifier".into(),
        "com.apple.springboard".into(),
    );
    t.insert("UseDestinationArtifacts".into(), true.into());
    let path = format!("/private/var/containers/Bundle/Application/{id}/{RUNNER_APP_NAME}/{TEST}");
    t.insert("TestBundleDestinationRelativePath".into(), path.into());
    Some(plan)
}

/// Consume before launch: even a killed launcher cannot keep using a bad plan.
/// A successful, fully supervised run records a new receipt.
pub fn take_plan(state: &Path, app: &Path, key: &str, original: &Path) -> Option<PathBuf> {
    let marker = state.join(RECEIPT);
    if !sys::marker_file_secure(&marker) {
        return None;
    }
    let text = std::fs::read_to_string(&marker).ok()?;
    std::fs::remove_file(marker).ok()?;
    let (expected, id) = text.split_once(' ')?;
    if expected != fingerprint(key, app)? {
        return None;
    }
    let bundle = sys::plist_top(&app.join("Info.plist"), "CFBundleIdentifier");
    let plan = destination_plan(plist::Value::from_file(original).ok()?, &bundle, id)?;
    let mut bytes = Vec::new();
    plan.to_writer_xml(&mut bytes).ok()?;
    let path = state.join(PLAN);
    if path.to_str()?.chars().any(char::is_whitespace) {
        return None;
    }
    sys::write_atomic(&path, &bytes, 0o600).ok()?;
    Some(path)
}

pub fn remember(state: &Path, app: &Path, key: &str, log: &Path) -> Option<()> {
    let text = std::fs::read_to_string(log).ok()?;
    let mut ids = text
        .lines()
        .filter_map(|line| line.split_once(PREFIX).map(|(_, id)| id.trim()));
    let id = ids.next()?;
    if !valid_id(id) || ids.next().is_some() {
        return None;
    }
    let receipt = format!("{} {id}", fingerprint(key, app)?);
    sys::write_atomic(&state.join(RECEIPT), receipt.as_bytes(), 0o600).ok()
}

/// The receipt [`take_plan`] is about to consume. A launch stopped before its
/// test process started (locked or unreachable phone) changed nothing on the
/// phone, so its caller may [`restore`] this.
pub fn receipt(state: &Path) -> Option<String> {
    let marker = state.join(RECEIPT);
    if !sys::marker_file_secure(&marker) {
        return None;
    }
    std::fs::read_to_string(marker).ok()
}

pub fn restore(state: &Path, receipt: &str) {
    let _ = sys::write_atomic(&state.join(RECEIPT), receipt.as_bytes(), 0o600);
}

/// `false` when a receipt is still there: do not launch from its plan.
pub fn consume(state: &Path) -> bool {
    let marker = state.join(RECEIPT);
    let _ = std::fs::remove_file(&marker);
    std::fs::symlink_metadata(marker).is_err()
}

pub fn test_started(log: &Path) -> bool {
    let text = std::fs::read_to_string(log).unwrap_or_default();
    text.contains("Running tests...") || text.contains(PREFIX)
}

pub fn is_plan(path: &Path) -> bool {
    path.file_name().and_then(|n| n.to_str()) == Some(PLAN)
}

pub fn missing(log: &Path) -> bool {
    let text = std::fs::read_to_string(log).unwrap_or_default();
    !text.contains("ServerURLHere->")
        && text.lines().any(|l| {
            (l.contains("Failed to create a bundle instance representing") && l.contains(TEST))
                || l.contains("The application is not installed")
                || l.contains("Application is not installed")
        })
}

/// The Xcode warning about matching destinations is optional. Only
/// report milestones seen in the current invocation's truncated log.
pub fn launch_stage(log: &Path) -> &'static str {
    let text = std::fs::read_to_string(log).unwrap_or_default();
    if text.contains("Running tests...") || text.contains(PREFIX) {
        "XCTest process started; waiting for the command listener."
    } else if text.contains("Using the first of multiple matching destinations") {
        "Xcode selected the device; waiting for the test process."
    } else {
        "Waiting for Xcode to prepare the device, install the runner if needed and start the test. If the iPhone is asking for its passcode to allow automation, enter it on the phone."
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const ID: &str = "9A759341-F33C-4775-8AF2-D37C915CA1AC";
    const HOST: &str = "com.example.test.xctrunner";
    const TARGET: &str = "IPhoneUseRunnerUITests";

    fn original() -> plist::Value {
        let mut target = plist::Dictionary::new();
        for (key, value) in [
            (
                "TestHostPath",
                "__TESTROOT__/Debug-iphoneos/iPhoneUse-Runner.app",
            ),
            ("TestBundlePath", "__TESTHOST__/PlugIns/iPhoneUse.xctest"),
            ("TestHostBundleIdentifier", HOST),
        ] {
            target.insert(key.into(), value.into());
        }
        for key in ["IsUITestBundle", "UseUITargetAppProvidedByTests"] {
            target.insert(key.into(), true.into());
        }
        let mut root = plist::Dictionary::new();
        root.insert(TARGET.into(), target.into());
        plist::Value::Dictionary(root)
    }

    #[test]
    fn requires_exact_runner_and_container() {
        for id in [
            "",
            "../escape",
            "9A759341-F33C-4775-8AF2-D37C915CA1A/",
            "other",
        ] {
            assert!(destination_plan(original(), HOST, id).is_none());
        }
        assert!(destination_plan(original(), "other.xctrunner", ID).is_none());
        let mut plan = original();
        plan.as_dictionary_mut()
            .unwrap()
            .insert("OtherTests".into(), true.into());
        assert!(destination_plan(plan, HOST, ID).is_none());
        let plan = destination_plan(original(), HOST, ID).unwrap();
        let target = plan.as_dictionary().unwrap()[TARGET]
            .as_dictionary()
            .unwrap();
        assert!(target["UseDestinationArtifacts"].as_boolean().unwrap());
        assert!(!target.contains_key("TestHostPath"));
        assert!(!target.contains_key("TestBundlePath"));
        assert_eq!(
            target["TestBundleDestinationRelativePath"]
                .as_string()
                .unwrap(),
            format!("/private/var/containers/Bundle/Application/{ID}/{RUNNER_APP_NAME}/{TEST}")
        );
    }

    #[test]
    fn receipts_are_single_use_and_bound_to_product_and_target() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path();
        let app = state.join(RUNNER_APP_NAME);
        std::fs::create_dir_all(app.join(TEST)).unwrap();
        for item in [
            "iPhoneUse-Runner",
            "PlugIns/iPhoneUse.xctest/iPhoneUse",
            "embedded.mobileprovision",
        ] {
            std::fs::write(app.join(item), b"fixture").unwrap();
        }
        let mut info = plist::Dictionary::new();
        info.insert("CFBundleIdentifier".into(), HOST.into());
        plist::Value::Dictionary(info)
            .to_file_xml(app.join("Info.plist"))
            .unwrap();
        let log = state.join("runner.log");
        let plan = state.join("normal.xctestrun");
        original().to_file_xml(&plan).unwrap();
        let before = std::fs::read(&plan).unwrap();
        let save = || remember(state, &app, "key", &log);
        let use_plan = |k| take_plan(state, &app, k, &plan);
        std::fs::write(&log, format!("{PREFIX}{ID}\n{PREFIX}{ID}")).unwrap();
        assert!(save().is_none());
        std::fs::write(&log, format!("test {PREFIX}{ID}\n")).unwrap();
        save().unwrap();
        assert!(use_plan("different").is_none());
        save().unwrap();
        let dest = use_plan("key").unwrap();
        assert!(is_plan(&dest));
        super::super::runner::disable_test_recording(&dest).unwrap();
        assert!(use_plan("key").is_none());
        // A launch that never started its test keeps the installation, once.
        save().unwrap();
        let kept = receipt(state).unwrap();
        use_plan("key").unwrap();
        assert!(receipt(state).is_none());
        restore(state, &kept);
        assert!(consume(state));
        assert!(use_plan("key").is_none());
        restore(state, &kept);
        assert!(use_plan("key").is_some());
        save().unwrap();
        std::fs::write(app.join(TEST).join("iPhoneUse"), b"new").unwrap();
        assert!(use_plan("key").is_none());
        assert_eq!(std::fs::read(plan).unwrap(), before);
    }

    #[test]
    fn a_started_test_is_read_from_the_launch_log() {
        let file = tempfile::NamedTempFile::new().unwrap();
        for (log, want) in [
            ("Unlock iPhone to Continue".to_string(), false),
            ("Using the first of multiple matching destinations".into(), false),
            ("Running tests...".into(), true),
            (format!("{PREFIX}{ID}"), true),
        ] {
            std::fs::write(file.path(), log).unwrap();
            assert_eq!(test_started(file.path()), want);
        }
    }

    #[test]
    fn only_missing_artifacts_allow_install_retry() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let error =
            format!("Failed to create a bundle instance representing '/private/var/{TEST}'");
        for (message, want) in [
            (error.clone(), true),
            (format!("ServerURLHere->\n{error}"), false),
            ("Unlock iPhone to Continue".into(), false),
            ("Connection invalidated".into(), false),
        ] {
            std::fs::write(file.path(), message).unwrap();
            assert_eq!(missing(file.path()), want);
        }
    }
}
