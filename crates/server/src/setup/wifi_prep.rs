//! One cold Wi-Fi preparation. The two independent read-only requests
//! share CoreDevice's connection. Never persist an unlock verdict.
use super::{checks, sys};
use crate::tunnel::{tunnel_view, TunnelView};
use serde_json::Value;
use std::time::{Duration, Instant};

const FRESH: Duration = Duration::from_secs(3);

#[derive(Default)]
pub(super) struct Preparation {
    pub(super) ios: Option<String>,
    services: Option<Instant>,
    lock: Option<(bool, Instant)>,
}

impl Preparation {
    pub(super) fn services_ready(&self) -> bool {
        self.services.is_some_and(|at| at.elapsed() <= FRESH)
    }
    pub(super) fn take_lock(&mut self) -> Option<bool> {
        self.lock
            .take()
            .filter(|(_, at)| at.elapsed() <= FRESH)
            .map(|(locked, _)| locked)
    }
}

fn result(json: &str) -> Option<Value> {
    let mut v: Value = serde_json::from_str(json).ok()?;
    (v["info"]["outcome"] == "success").then(|| v["result"].take())
}

fn verified(
    udid: &str,
    details: Option<(String, Instant)>,
    lock: Option<(String, Instant)>,
    current: &str,
    listed_at: Instant,
) -> Option<Preparation> {
    let TunnelView::Connected(address) = tunnel_view(current, udid) else {
        return None;
    };
    let listed: Value = serde_json::from_str(current).ok()?;
    if listed["info"]["outcome"] != "success" {
        return None;
    }
    let entry = listed["result"]["devices"].as_array()?.iter().find(|d| {
        d["hardwareProperties"]["udid"]
            .as_str()
            .is_some_and(|id| id.eq_ignore_ascii_case(udid))
    })?;
    let identifier = entry["identifier"].as_str().filter(|s| !s.is_empty())?;
    let (raw, _) = details?;
    let detail = result(&raw)?;
    let connection = &detail["connectionProperties"];
    if detail["identifier"] != identifier
        || detail["hardwareProperties"]["udid"] != entry["hardwareProperties"]["udid"]
        || connection["transportType"] != "localNetwork"
        || connection["tunnelState"] != "connected"
        || connection["tunnelIPAddress"]
            .as_str()?
            .parse::<std::net::Ipv6Addr>()
            .ok()?
            != address
    {
        return None;
    }
    let properties = &detail["deviceProperties"];
    let ios = properties["osVersionNumber"].as_str()?;
    if !checks::valid_os_version(ios) || checks::version_lt(ios, "17") {
        return None;
    }
    let lock = lock.and_then(|(raw, at)| {
        let state = result(&raw)?;
        if state["deviceIdentifier"] != identifier {
            return None;
        }
        Some((state["passcodeRequired"].as_bool()?, at))
    });
    Some(Preparation {
        ios: Some(ios.to_owned()),
        // The list is a second observation of DDI availability on the
        // very same device and tunnel. It never refreshes the lock time.
        services: (properties["ddiServicesAvailable"] == true
            && entry["deviceProperties"]["ddiServicesAvailable"] == true)
            .then_some(listed_at),
        lock,
    })
}

/// Only used for an elected, off-cable target in the managed supervisor.
/// A failed or stale detail/lock check falls back to the ordinary gates.
pub(super) fn connect(udid: &str, read_local_inputs: impl FnOnce()) -> Option<Preparation> {
    if udid.is_empty() {
        return None;
    }
    let list = || sys::devicectl_json(10, &["list", "devices"]);
    match tunnel_view(&list()?, udid) {
        TunnelView::Connected(_) => return Some(Preparation::default()),
        TunnelView::WifiDown => (),
        _ => return None,
    }
    let started = Instant::now();
    let query = |what: &str| {
        sys::devicectl_json(15, &["device", "info", what, "--device", udid])
            .map(|s| (s, Instant::now()))
    };
    let (details, lock) = std::thread::scope(|scope| {
        let reader = std::thread::Builder::new()
            .spawn_scoped(scope, || query("lockState"))
            .ok();
        let wake = std::thread::Builder::new().spawn_scoped(scope, || query("details"));
        read_local_inputs();
        let details = match wake {
            Ok(job) => job.join().ok().flatten(),
            Err(_) => query("details"),
        };
        (details, reader.and_then(|task| task.join().ok()).flatten())
    });
    let current = list()?;
    let listed_at = Instant::now();
    if !matches!(tunnel_view(&current, udid), TunnelView::Connected(_)) {
        return None;
    }
    let offset = |reply: &Option<(String, Instant)>| {
        reply.as_ref().map_or_else(
            || "unavailable".to_string(),
            |(_, at)| at.duration_since(started).as_millis().to_string(),
        )
    };
    let detail_ms = offset(&details);
    let lock_ms = offset(&lock);
    let prep = verified(udid, details, lock, &current, listed_at).unwrap_or_default();
    super::term::info(&format!(
        "Wi-Fi parallel checks: details_ms={detail_ms} lock_ms={lock_ms} total_ms={} ddi_ready={} lock_valid={}",
        started.elapsed().as_millis(),
        prep.services_ready(),
        prep.lock.is_some_and(|(_,at)| at.elapsed() <= FRESH)
    ));
    Some(prep)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const DEVICE: &str = "00008150-0000000000000001";
    fn linked() -> Value {
        json!({
            "identifier":"target", "hardwareProperties":{"udid":DEVICE},
            "connectionProperties":{"transportType":"localNetwork","tunnelState":"connected","tunnelIPAddress":"fd00::2"},
            "deviceProperties":{"osVersionNumber":"27.2","ddiServicesAvailable":true}
        })
    }
    fn reply(result: Value) -> (String, Instant) {
        (
            json!({"info":{"outcome":"success"},"result":result}).to_string(),
            Instant::now(),
        )
    }
    fn inventory(device: Value) -> String {
        json!({"info":{"outcome":"success"},"result":{"devices":[device]}}).to_string()
    }
    #[test]
    fn locked_and_unlocked_are_distinct_one_shot_results() {
        for locked in [true, false] {
            let lock = reply(json!({"deviceIdentifier":"target","passcodeRequired":locked}));
            let mut p = verified(
                DEVICE,
                Some(reply(linked())),
                Some(lock),
                &inventory(linked()),
                Instant::now(),
            )
            .unwrap();
            assert_eq!(p.ios.as_deref(), Some("27.2"));
            assert!(p.services_ready());
            assert_eq!(p.take_lock(), Some(locked));
            assert_eq!(p.take_lock(), None);
        }
    }
    #[test]
    fn never_reuse_a_different_device_or_tunnel() {
        for (pointer, value) in [
            ("/identifier", "other"),
            ("/hardwareProperties/udid", "other"),
            ("/connectionProperties/tunnelIPAddress", "fd00::3"),
            ("/connectionProperties/transportType", "wired"),
            ("/connectionProperties/tunnelState", "disconnected"),
            ("/deviceProperties/osVersionNumber", "16.7"),
        ] {
            let mut detail = linked();
            *detail.pointer_mut(pointer).unwrap() = value.into();
            assert!(
                verified(
                    DEVICE,
                    Some(reply(detail)),
                    None,
                    &inventory(linked()),
                    Instant::now()
                )
                .is_none(),
                "{pointer}"
            );
        }
    }
    #[test]
    fn missing_failed_malformed_or_foreign_lock_never_means_unlocked() {
        let failed = json!({
            "info":{"outcome":"failed"},
            "result":{"deviceIdentifier":"target","passcodeRequired":false}
        });
        for lock in [
            None,
            Some(reply(
                json!({"deviceIdentifier":"other","passcodeRequired":false}),
            )),
            Some(reply(json!({"deviceIdentifier":"target"}))),
            Some(reply(
                json!({"deviceIdentifier":"target","passcodeRequired":"false"}),
            )),
            Some((failed.to_string(), Instant::now())),
        ] {
            let mut p = verified(
                DEVICE,
                Some(reply(linked())),
                lock,
                &inventory(linked()),
                Instant::now(),
            )
            .unwrap();
            assert_eq!(p.take_lock(), None);
        }
    }

    #[test]
    fn old_checks_and_disagreeing_ddi_require_live_probes() {
        let stale = Instant::now() - FRESH - Duration::from_secs(1);
        let (detail, _) = reply(linked());
        let (lock, _) = reply(json!({"deviceIdentifier":"target","passcodeRequired":false}));
        let mut p = verified(
            DEVICE,
            Some((detail, stale)),
            Some((lock, stale)),
            &inventory(linked()),
            stale,
        )
        .unwrap();
        assert!(!p.services_ready());
        assert_eq!(p.take_lock(), None);
        let (lock, _) = reply(json!({"deviceIdentifier":"target","passcodeRequired":false}));
        let mut refreshed = verified(
            DEVICE,
            Some(reply(linked())),
            Some((lock, stale)),
            &inventory(linked()),
            Instant::now(),
        )
        .unwrap();
        assert!(refreshed.services_ready());
        assert_eq!(refreshed.take_lock(), None);
        let mut current = linked();
        current["deviceProperties"]["ddiServicesAvailable"] = false.into();
        assert!(!verified(
            DEVICE,
            Some(reply(linked())),
            None,
            &inventory(current),
            Instant::now()
        )
        .unwrap()
        .services_ready());
    }
}
