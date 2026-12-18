//! The CoreDevice tunnel to a Wi-Fi iPhone.
//!
//! usbmuxd's network attachment of a Wi-Fi phone only reaches lockdownd
//! (62078); a `Connect` to any other port, such as the runner's 8100, never
//! answers. CoreDevice (what Xcode and `devicectl` use) keeps an encrypted
//! tunnel to the phone instead, and while `tunnelState` is `connected` the
//! phone answers on its `tunnelIPAddress` (an IPv6 address that only this Mac
//! routes) on every port. That is how a runner launched over USB keeps
//! working after the cable is pulled, without exposing it on the LAN the way
//! the old `IPU_RUNNER_ALLOW_LAN` socat relay did.

use std::collections::HashMap;
use std::net::Ipv6Addr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How long a resolved tunnel address is trusted before asking again.
const FOUND_TTL: Duration = Duration::from_secs(30);
/// How long "no tunnel" is remembered, so a missing tunnel does not cost a
/// devicectl run on every connection.
const MISSING_TTL: Duration = Duration::from_secs(5);
/// A Wi-Fi phone whose tunnel is down is asked to bring it up at most this
/// often (`devicectl device info details` opens it).
const WAKE_EVERY: Duration = Duration::from_secs(60);
const LIST_TIMEOUT: Duration = Duration::from_secs(8);
const WAKE_TIMEOUT: Duration = Duration::from_secs(15);

/// CoreDevice's view of one phone's tunnel, from `devicectl list devices -j`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TunnelView {
    /// `tunnelState: connected` with an address: usable now.
    Connected(Ipv6Addr),
    /// A Wi-Fi (`localNetwork`) phone whose tunnel is not up yet.
    WifiDown,
    /// Listed, but not a Wi-Fi phone with a tunnel (wired, unavailable).
    None,
    /// devicectl does not list the phone, or its output is unreadable.
    Unknown,
}

/// The tunnel for `udid` (dash and case do not matter) in `devicectl list
/// devices -j` output.
pub fn tunnel_view(json: &str, udid: &str) -> TunnelView {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(json) else {
        return TunnelView::Unknown;
    };
    let Some(devices) = value
        .pointer("/result/devices")
        .and_then(serde_json::Value::as_array)
    else {
        return TunnelView::Unknown;
    };
    let want = crate::usbmux::normalize_udid(udid);
    let Some(device) = devices.iter().find(|device| {
        device
            .pointer("/hardwareProperties/udid")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|id| crate::usbmux::normalize_udid(id) == want)
    }) else {
        return TunnelView::Unknown;
    };
    let field = |name: &str| {
        device
            .pointer(&format!("/connectionProperties/{name}"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
    };
    let wifi = field("transportType") == "localNetwork";
    if field("tunnelState") == "connected" {
        if let Ok(address) = field("tunnelIPAddress").parse::<Ipv6Addr>() {
            // A wired phone has a tunnel too, but usbmuxd already reaches it
            // and CoreDevice keeps reporting it `connected` for minutes after
            // the cable is pulled; only a Wi-Fi tunnel is worth dialing.
            return if wifi {
                TunnelView::Connected(address)
            } else {
                TunnelView::None
            };
        }
    }
    if wifi {
        TunnelView::WifiDown
    } else {
        TunnelView::None
    }
}

/// Every phone in `devicectl list devices -j` output whose Wi-Fi tunnel is
/// live (`TunnelView::Connected`), by the UDID devicectl spells.
pub fn connected_tunnels(json: &str) -> Vec<String> {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(json) else {
        return Vec::new();
    };
    let Some(devices) = value
        .pointer("/result/devices")
        .and_then(serde_json::Value::as_array)
    else {
        return Vec::new();
    };
    devices
        .iter()
        .filter_map(|device| {
            device
                .pointer("/hardwareProperties/udid")
                .and_then(serde_json::Value::as_str)
        })
        .filter(|udid| matches!(tunnel_view(json, udid), TunnelView::Connected(_)))
        .map(str::to_string)
        .collect()
}

struct Cached {
    at: Instant,
    address: Option<Ipv6Addr>,
}

fn cache() -> &'static Mutex<HashMap<String, Cached>> {
    static CACHE: std::sync::OnceLock<Mutex<HashMap<String, Cached>>> = std::sync::OnceLock::new();
    CACHE.get_or_init(Default::default)
}

fn woken() -> &'static Mutex<HashMap<String, Instant>> {
    static WOKEN: std::sync::OnceLock<Mutex<HashMap<String, Instant>>> = std::sync::OnceLock::new();
    WOKEN.get_or_init(Default::default)
}

/// The tunnel address of a Wi-Fi phone, if CoreDevice has (or can open) one.
/// `refresh` skips the cache, for a connection that just failed.
pub async fn address(udid: &str, refresh: bool) -> Option<Ipv6Addr> {
    let key = crate::usbmux::normalize_udid(udid);
    if !refresh {
        let cache = cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = cache.get(&key) {
            let ttl = if entry.address.is_some() {
                FOUND_TTL
            } else {
                MISSING_TTL
            };
            if entry.at.elapsed() < ttl {
                return entry.address;
            }
        }
    }
    let mut view = list(udid).await;
    if view == TunnelView::WifiDown && should_wake(&key) {
        wake(udid).await;
        view = list(udid).await;
    }
    let address = match view {
        TunnelView::Connected(address) => Some(address),
        _ => None,
    };
    cache().lock().unwrap_or_else(|e| e.into_inner()).insert(
        key,
        Cached {
            at: Instant::now(),
            address,
        },
    );
    address
}

fn should_wake(key: &str) -> bool {
    let mut woken = woken().lock().unwrap_or_else(|e| e.into_inner());
    match woken.get(key) {
        Some(at) if at.elapsed() < WAKE_EVERY => false,
        _ => {
            woken.insert(key.to_string(), Instant::now());
            true
        }
    }
}

async fn list(udid: &str) -> TunnelView {
    match devicectl_json(LIST_TIMEOUT, &["list", "devices"]).await {
        Some(json) => tunnel_view(&json, udid),
        None => TunnelView::Unknown,
    }
}

/// Opening a phone's details makes CoreDevice bring its tunnel up.
async fn wake(udid: &str) {
    let _ = devicectl_json(
        WAKE_TIMEOUT,
        &["device", "info", "details", "--device", udid],
    )
    .await;
}

/// `xcrun devicectl <args> -j <file>`, its JSON, or `None` on any failure.
async fn devicectl_json(timeout: Duration, args: &[&str]) -> Option<String> {
    let file = tempfile::Builder::new()
        .prefix("iphone-use-tunnel.")
        .tempfile()
        .ok()?;
    let path = file.path().to_string_lossy().into_owned();
    let mut command = tokio::process::Command::new("/usr/bin/xcrun");
    command
        .arg("devicectl")
        .args(args)
        .args(["-j", &path])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    let status = tokio::time::timeout(timeout, command.status())
        .await
        .ok()?
        .ok()?;
    if !status.success() {
        return None;
    }
    std::fs::read_to_string(file.path())
        .ok()
        .filter(|text| !text.trim().is_empty())
}

/// A Wi-Fi phone's tunnel closes about ten seconds after its last CoreDevice
/// client (devicectl, Xcode) lets go; the relay's own TCP connections through
/// it do not keep it open. Measured on 2026-12-18 with an iPhone 17 Pro Max:
/// woken by `devicectl device info details`, the tunnel was `connected` at
/// 19 s and gone at 28 s; held by one `devicectl device notification
/// observe`, it stayed up until that command ended. Without a holder the
/// relay lost the runner between requests and setup kept relaunching it.
///
/// So a relay holds one such session open while it runs. Each session is
/// short, so a holder orphaned by a killed relay ends on its own.
const HOLD_SESSION_SECS: u64 = 120;
/// The overall devicectl timeout; it must exceed the session timeout.
const HOLD_TIMEOUT_SECS: u64 = HOLD_SESSION_SECS + 15;
/// A session that ends sooner than this failed (phone gone, devicectl
/// missing); wait before the next one instead of spinning.
const HOLD_MIN_RUN: Duration = Duration::from_secs(20);
const HOLD_RETRY: Duration = Duration::from_secs(10);
/// While the phone is on the cable usbmuxd reaches it; check again this often.
const HOLD_USB_RECHECK: Duration = Duration::from_secs(30);
/// Never posted by anyone: observing it only keeps the session open.
const HOLD_NOTIFICATION: &str = "com.leeguoo.iphone-use.tunnel-hold";

/// The devicectl arguments of one holding session for `udid`.
pub(crate) fn hold_args(udid: &str) -> Vec<String> {
    [
        "devicectl",
        "device",
        "notification",
        "observe",
        "--device",
        udid,
        "--name",
        HOLD_NOTIFICATION,
        "--session-timeout",
        &HOLD_SESSION_SECS.to_string(),
        "--timeout",
        &HOLD_TIMEOUT_SECS.to_string(),
        "--quiet",
    ]
    .iter()
    .map(|arg| arg.to_string())
    .collect()
}

/// Keep the CoreDevice tunnel to the Wi-Fi phone `udid` open for as long as
/// the returned task runs (the life of a relay). Sessions are started one
/// after another; none runs while the phone is on the cable.
pub fn spawn_holder(udid: String) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let want = crate::usbmux::normalize_udid(&udid);
        let mut announced = false;
        loop {
            if matches!(
                crate::usbmux::find_attached(&want).await,
                Ok(Some(found)) if found.usb
            ) {
                tokio::time::sleep(HOLD_USB_RECHECK).await;
                continue;
            }
            if !announced {
                tracing::info!(
                    "holding the CoreDevice Wi-Fi tunnel to {udid} open while the relay runs"
                );
                announced = true;
            }
            let started = Instant::now();
            let status = tokio::process::Command::new("/usr/bin/xcrun")
                .args(hold_args(&udid))
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .kill_on_drop(true)
                .status()
                .await;
            if started.elapsed() < HOLD_MIN_RUN {
                tracing::debug!("tunnel holder for {udid} ended early: {status:?}");
                tokio::time::sleep(HOLD_RETRY).await;
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // Shapes from `devicectl list devices -j` on 2026-10-08: a wired 17 Pro
    // Max, an unplugged iPhone 13 and a Wi-Fi iPhone 14 with a live tunnel.
    const LIST: &str = r#"{"result":{"devices":[
        {"hardwareProperties":{"udid":"00008150-000A60EC1A02401C"},
         "connectionProperties":{"transportType":"wired","tunnelState":"connected","tunnelIPAddress":"fd5a:17ea:6b83::1"}},
        {"hardwareProperties":{"udid":"00008110-0002346211A0401E"},
         "connectionProperties":{"transportType":"localNetwork","tunnelState":"disconnected"}},
        {"hardwareProperties":{"udid":"00008110-001C18203AD2401E"},
         "connectionProperties":{"transportType":"localNetwork","tunnelState":"connected","tunnelIPAddress":"fd89:9bfc:f458::1"}}
    ]}}"#;

    #[test]
    fn a_wifi_phone_with_a_live_tunnel_is_dialable() {
        assert_eq!(
            tunnel_view(LIST, "00008110001c18203ad2401e"),
            TunnelView::Connected("fd89:9bfc:f458::1".parse().unwrap())
        );
    }

    #[test]
    fn a_wired_tunnel_is_left_to_usbmuxd() {
        assert_eq!(
            tunnel_view(LIST, "00008150-000A60EC1A02401C"),
            TunnelView::None
        );
    }

    #[test]
    fn a_wifi_phone_without_a_tunnel_is_down_and_others_unknown() {
        assert_eq!(
            tunnel_view(LIST, "00008110-0002346211A0401E"),
            TunnelView::WifiDown
        );
        assert_eq!(
            tunnel_view(LIST, "00008110-FFFFFFFFFFFFFFFF"),
            TunnelView::Unknown
        );
        assert_eq!(tunnel_view("not json", "x"), TunnelView::Unknown);
    }

    #[test]
    fn a_connected_tunnel_without_a_valid_address_is_not_dialed() {
        let json = r#"{"result":{"devices":[{"hardwareProperties":{"udid":"AA"},
            "connectionProperties":{"transportType":"localNetwork","tunnelState":"connected","tunnelIPAddress":"bogus"}}]}}"#;
        assert_eq!(tunnel_view(json, "AA"), TunnelView::WifiDown);
    }

    #[test]
    fn the_holder_observes_one_session_shorter_than_its_timeout() {
        let args = hold_args("00008150-000A60EC1A02401C");
        assert_eq!(
            &args[..4],
            ["devicectl", "device", "notification", "observe"]
        );
        let value = |flag: &str| {
            let at = args.iter().position(|arg| arg == flag).unwrap();
            args[at + 1].clone()
        };
        assert_eq!(value("--device"), "00008150-000A60EC1A02401C");
        let session: u64 = value("--session-timeout").parse().unwrap();
        let timeout: u64 = value("--timeout").parse().unwrap();
        assert!(
            session < timeout,
            "devicectl rejects a session timeout >= --timeout"
        );
        assert!(Duration::from_secs(session) > HOLD_MIN_RUN);
    }

    #[test]
    fn only_live_wifi_tunnels_are_listed() {
        assert_eq!(
            connected_tunnels(LIST),
            vec!["00008110-001C18203AD2401E".to_string()]
        );
        assert!(connected_tunnels("not json").is_empty());
    }
}
