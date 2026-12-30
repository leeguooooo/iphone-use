//! Checks that run beside a cold Wi-Fi launch instead of before it.
//!
//! xcodebuild opens the CoreDevice tunnel, waits for developer services and
//! reads the lock state itself. Doing the same first, one after another, only
//! delays it. When the Runner is already installed, setup starts xcodebuild at
//! once and asks CoreDevice here; a locked or unreachable phone still stops
//! the launch and takes the ordinary path.
use super::{checks, sys};
use crate::tunnel::{tunnel_view, TunnelView};
use serde_json::Value;
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, TryRecvError};
use std::time::{Duration, Instant};

/// A cold tunnel took 20-25 s to answer on hardware.
const QUERY_SECS: u64 = 30;
/// Both queries, the listings and the pause between them.
const VERDICT_LIMIT: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Verdict {
    Unlocked,
    Locked,
    /// Two listings in a row still show no tunnel after both queries ended.
    Unreachable,
    /// Proves nothing: the launch decides on its own.
    Unknown,
}

pub(super) struct Checks {
    started: Instant,
    answer: Receiver<Verdict>,
}

impl Checks {
    /// `None` while the checks still run.
    pub(super) fn poll(&self) -> Option<Verdict> {
        match self.answer.try_recv() {
            Ok(verdict) => Some(verdict),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some(Verdict::Unknown),
        }
    }

    pub(super) fn wait(&self) -> Verdict {
        match self.answer.recv_timeout(VERDICT_LIMIT) {
            Ok(verdict) => verdict,
            Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => Verdict::Unknown,
        }
    }

    pub(super) fn elapsed_ms(&self) -> u128 {
        self.started.elapsed().as_millis()
    }
}

fn entry(json: &str, udid: &str) -> Option<Value> {
    let want = crate::usbmux::normalize_udid(udid);
    let mut value: Value = serde_json::from_str(json).ok()?;
    value["result"]["devices"]
        .as_array_mut()?
        .iter_mut()
        .find(|d| {
            d["hardwareProperties"]["udid"]
                .as_str()
                .is_some_and(|id| crate::usbmux::normalize_udid(id) == want)
        })
        .map(Value::take)
}

/// A paired Wi-Fi phone whose tunnel is down, on an iOS CoreDevice drives.
fn eligible(json: &str, udid: &str) -> bool {
    tunnel_view(json, udid) == TunnelView::WifiDown
        && entry(json, udid).is_some_and(|d| {
            d["deviceProperties"]["osVersionNumber"]
                .as_str()
                .is_some_and(|v| checks::valid_os_version(v) && !checks::version_lt(v, "17"))
        })
}

fn verdict(udid: &str, listed: &str, lock: Option<&str>) -> Verdict {
    match tunnel_view(listed, udid) {
        TunnelView::Connected(_) => (),
        TunnelView::WifiDown | TunnelView::None => return Verdict::Unreachable,
        TunnelView::Unknown => return Verdict::Unknown,
    }
    let locked = || {
        let listed = entry(listed, udid)?;
        let reply: Value = serde_json::from_str(lock?).ok()?;
        let state = &reply["result"];
        if reply["info"]["outcome"] != "success"
            || !state["deviceIdentifier"].is_string()
            || state["deviceIdentifier"] != listed["identifier"]
        {
            return None;
        }
        state["passcodeRequired"].as_bool()
    };
    match locked() {
        Some(true) => Verdict::Locked,
        Some(false) => Verdict::Unlocked,
        None => Verdict::Unknown,
    }
}

/// Start the checks for an off-cable target, or `None` when the ordinary
/// order applies (tunnel already up, older iOS, phone not listed).
pub(super) fn start(udid: &str) -> Option<Checks> {
    let list = || sys::devicectl_json(10, &["list", "devices"]);
    if udid.is_empty() || !eligible(&list()?, udid) {
        return None;
    }
    let (tx, answer) = channel();
    let udid = udid.to_owned();
    std::thread::Builder::new()
        .spawn(move || {
            let query = |what: &str| {
                sys::devicectl_json(QUERY_SECS, &["device", "info", what, "--device", &udid])
            };
            let lock = std::thread::scope(|scope| {
                let lock = scope.spawn(|| query("lockState"));
                let _ = query("details");
                lock.join().ok().flatten()
            });
            let read = || {
                list().map_or(Verdict::Unknown, |now| verdict(&udid, &now, lock.as_deref()))
            };
            let mut found = read();
            if found == Verdict::Unreachable {
                std::thread::sleep(Duration::from_secs(3));
                found = read();
            }
            let _ = tx.send(found);
        })
        .ok()?;
    Some(Checks { started: Instant::now(), answer })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const UDID: &str = "00008150-0000000000000001";

    fn listed(transport: Value, state: &str, ios: &str) -> String {
        json!({"info":{"outcome":"success"},"result":{"devices":[{
            "identifier":"target",
            "hardwareProperties":{"udid":UDID},
            "connectionProperties":{"transportType":transport,"tunnelState":state,"tunnelIPAddress":"fd00::2"},
            "deviceProperties":{"osVersionNumber":ios}
        }]}})
        .to_string()
    }
    fn lock(result: Value) -> String {
        json!({"info":{"outcome":"success"},"result":result}).to_string()
    }

    #[test]
    fn only_a_cold_wifi_phone_on_a_supported_ios_launches_first() {
        let wifi = || json!("localNetwork");
        assert!(eligible(&listed(wifi(), "disconnected", "27.2"), UDID));
        assert!(eligible(&listed(wifi(), "disconnected", "17.0"), UDID));
        for (json, why) in [
            (listed(wifi(), "connected", "27.2"), "tunnel already up"),
            (listed(json!("wired"), "disconnected", "27.2"), "on the cable"),
            (listed(Value::Null, "unavailable", "27.2"), "away"),
            (listed(wifi(), "disconnected", "16.7"), "legacy iOS"),
            (listed(wifi(), "disconnected", ""), "unknown iOS"),
            ("{}".into(), "unreadable"),
        ] {
            assert!(!eligible(&json, UDID), "{why}");
        }
        assert!(!eligible(&listed(wifi(), "disconnected", "27.2"), "00008150-0000000000000002"));
    }

    #[test]
    fn only_an_explicit_reading_of_this_phone_counts() {
        let up = listed(json!("localNetwork"), "connected", "27.2");
        let reply = |id: &str, locked: Value| {
            lock(json!({"deviceIdentifier":id,"passcodeRequired":locked}))
        };
        assert_eq!(verdict(UDID, &up, Some(&reply("target", true.into()))), Verdict::Locked);
        assert_eq!(verdict(UDID, &up, Some(&reply("target", false.into()))), Verdict::Unlocked);
        let failed = json!({"info":{"outcome":"failed"},
            "result":{"deviceIdentifier":"target","passcodeRequired":true}})
        .to_string();
        for unreadable in [
            None,
            Some(reply("other", true.into())),
            Some(reply("target", "true".into())),
            Some(lock(json!({"passcodeRequired":true}))),
            Some(failed),
            Some("not json".into()),
        ] {
            assert_eq!(verdict(UDID, &up, unreadable.as_deref()), Verdict::Unknown, "{unreadable:?}");
        }
    }

    #[test]
    fn a_missing_tunnel_is_unreachable_and_a_failed_listing_is_not() {
        let unlocked = lock(json!({"deviceIdentifier":"target","passcodeRequired":false}));
        for down in [
            listed(json!("localNetwork"), "disconnected", "27.2"),
            listed(Value::Null, "unavailable", "27.2"),
        ] {
            assert_eq!(verdict(UDID, &down, Some(&unlocked)), Verdict::Unreachable);
        }
        assert_eq!(verdict(UDID, "", Some(&unlocked)), Verdict::Unknown);
    }
}
