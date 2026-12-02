//! What the daemon sends through a hardware bridge: keys that need no
//! aiming, so they work without AssistiveTouch.
//!
//! The runner does every tap and read. The bridge adds the App Switcher (two
//! Home presses close together; the runner cannot open it) and stands in for
//! the runner's Home when that fails.

use super::config::{self, HidConfig};
use super::link::{BridgeStatus, Link};
use anyhow::{bail, Context, Result};
use std::time::Duration;

/// Everything for one press: open, check, send, close. The browser's controls
/// have a short deadline, so a bridge that is slow to answer is a failure.
const PRESS_TIMEOUT: Duration = Duration::from_secs(4);

/// Between the two Home presses that open the App Switcher. Hardware-checked
/// on an iPhone 13 (iOS 27): 150 ms opens it, a second apart is two Homes.
const DOUBLE_HOME_GAP: Duration = Duration::from_millis(110);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Press {
    Home,
    AppSwitcher,
    Spotlight,
}

/// Why the press did not produce a confirmed receipt.
#[derive(Debug)]
pub enum Refusal {
    /// No `~/.iphone-use/hid/<instance>.json`.
    NotConfigured,
    /// The bridge has no phone, or a different one.
    NotLinked(String),
    /// The bridge could not be reached; nothing was sent.
    Unavailable(anyhow::Error),
    /// The bridge stopped answering during the press: it may have happened.
    SendFailed(anyhow::Error),
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Refusal::NotConfigured => write!(f, "no hardware bridge is set up for this phone"),
            Refusal::NotLinked(why) => f.write_str(why),
            Refusal::Unavailable(e) | Refusal::SendFailed(e) => write!(f, "{e:#}"),
        }
    }
}

/// The configured bridge kind, for status: `android`, `esp32-serial`,
/// `esp32-wifi`, or `None` without a config. Reads only the config file.
pub fn configured(instance: &str) -> Option<&'static str> {
    let cfg = config::load(instance).ok().flatten()?;
    Some(match cfg.bridge {
        config::Bridge::Android { .. } => "android",
        config::Bridge::Serial { .. } => "esp32-serial",
        config::Bridge::Tcp { .. } => "esp32-wifi",
    })
}

/// Send `what` to this instance's phone through its bridge.
pub async fn press(instance: &str, what: Press) -> Result<(), Refusal> {
    press_tracked(instance, what, || {}).await
}

pub(crate) async fn press_tracked(
    instance: &str,
    what: Press,
    on_dispatch: impl FnMut(),
) -> Result<(), Refusal> {
    let cfg = match config::load(instance) {
        Ok(Some(cfg)) => cfg,
        Ok(None) => return Err(Refusal::NotConfigured),
        Err(e) => return Err(Refusal::Unavailable(e)),
    };
    press_with(&cfg, what, on_dispatch).await
}

async fn press_with(
    cfg: &HidConfig,
    what: Press,
    mut on_dispatch: impl FnMut(),
) -> Result<(), Refusal> {
    let mut dispatched = false;
    let work = async {
        let mut link = super::cli::open_link(&cfg.bridge)
            .await
            .map_err(Refusal::Unavailable)?;
        let status = link.status().await.map_err(Refusal::Unavailable)?;
        check_target(&status, cfg.iphone_bluetooth.as_deref()).map_err(Refusal::NotLinked)?;
        send(&mut link, what, || {
            dispatched = true;
            on_dispatch();
        })
        .await
        .map_err(Refusal::SendFailed)
    };
    tokio::time::timeout(PRESS_TIMEOUT, work)
        .await
        .unwrap_or_else(|_| {
            let error =
                anyhow::anyhow!("the hardware bridge did not answer within {PRESS_TIMEOUT:?}");
            Err(if dispatched {
                Refusal::SendFailed(error)
            } else {
                Refusal::Unavailable(error)
            })
        })
}

/// The bridge must be connected to this phone. One board can be paired with
/// several iPhones, so over Bluetooth the connected phone's address has to
/// match the one saved for this instance. Over USB the board is plugged into
/// the phone itself.
fn check_target(status: &BridgeStatus, expected: Option<&str>) -> Result<(), String> {
    if !status.linked() {
        return Err("the hardware bridge is not connected to the iPhone".into());
    }
    if status.usb == Some(true) {
        return Ok(());
    }
    let same = |a: &str, b: &str| a.eq_ignore_ascii_case(b);
    match (status.peer(), expected) {
        (Some(peer), Some(want)) if same(peer, want) => Ok(()),
        (Some(peer), Some(want)) => Err(format!(
            "the hardware bridge is connected to another iPhone ({peer}, this one is {want})"
        )),
        (_, None) => Err(
            "this phone's Bluetooth address is not saved in its hardware bridge config, so the \
             bridge cannot tell it from another iPhone: run `iphone-use hid connect`"
                .into(),
        ),
        (None, Some(_)) => Err(
            "the hardware bridge does not say which iPhone it is connected to; update its firmware"
                .into(),
        ),
    }
}

async fn send(link: &mut Link, what: Press, mut on_dispatch: impl FnMut()) -> Result<()> {
    crate::timing::admit_hardware_mutation().await;
    on_dispatch();
    match what {
        Press::Home => link.cmd("homescreen").await.map(drop),
        Press::AppSwitcher => {
            link.cmd("homescreen").await?;
            tokio::time::sleep(DOUBLE_HOME_GAP).await;
            crate::timing::admit_hardware_mutation().await;
            on_dispatch();
            link.cmd("homescreen")
                .await
                .map(drop)
                .context("second Home press")
        }
        Press::Spotlight => {
            let (mods, usage) = super::keys::named("spotlight").context("spotlight key")?;
            link.key(mods, usage, 40).await
        }
    }
}

/// Parse a press name from a control message's `name`.
pub fn parse(name: &str) -> Result<Press> {
    Ok(match name {
        "home" => Press::Home,
        "switcher" | "app_switcher" => Press::AppSwitcher,
        "spotlight" => Press::Spotlight,
        other => bail!("not a hardware press: {other}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(raw: &str) -> BridgeStatus {
        let field = |key: &str| {
            raw.split_whitespace()
                .find_map(|kv| kv.strip_prefix(key).and_then(|v| v.strip_prefix('=')))
                .map(str::to_owned)
        };
        BridgeStatus {
            registered: true,
            host: field("host").filter(|h| h != "-"),
            usb: field("usb").map(|v| v == "1"),
            ble: field("ble").map(|v| v == "1"),
            peer_id: field("id").filter(|h| h != "-"),
            raw: raw.into(),
        }
    }

    #[test]
    fn a_board_paired_with_two_phones_only_presses_for_the_right_one() {
        let s = status("registered=1 host=7a:1c:f3:ae:4a:0c usb=0 ble=1 id=64:6d:2f:cc:be:e4");
        assert!(check_target(&s, Some("64:6D:2F:CC:BE:E4")).is_ok());
        let other = check_target(&s, Some("aa:bb:cc:dd:ee:ff")).unwrap_err();
        assert!(other.contains("another iPhone"), "{other}");
        // The private address in `host` changes per connection: never trusted.
        assert!(check_target(&s, Some("7a:1c:f3:ae:4a:0c")).is_err());
        assert!(check_target(&s, None).is_err());
    }

    #[test]
    fn usb_needs_no_address_and_no_link_is_refused() {
        let usb = status("registered=1 host=usb usb=1 ble=0 id=-");
        assert!(check_target(&usb, None).is_ok());
        let idle = status("registered=1 host=- usb=0 ble=0 id=-");
        assert!(check_target(&idle, Some("64:6d:2f:cc:be:e4")).is_err());
    }

    #[test]
    fn the_android_bridge_names_its_host() {
        let s = status("registered=1 host=64:6D:2F:CC:BE:E4 bonded=1");
        assert!(check_target(&s, Some("64:6d:2f:cc:be:e4")).is_ok());
        assert!(check_target(&s, Some("aa:bb:cc:dd:ee:ff")).is_err());
    }

    /// A bridge on TCP that answers like the ESP32 firmware and records each
    /// line it got with when it got it. `drop_after` closes the connection
    /// after that many `homescreen` lines, as a board unplugged mid-press.
    async fn fake_bridge(
        status: &'static str,
        drop_after: Option<usize>,
    ) -> (
        HidConfig,
        tokio::task::JoinHandle<Vec<(String, std::time::Instant)>>,
    ) {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let mut lines = BufReader::new(read).lines();
            let mut got = Vec::new();
            let mut homes = 0;
            while let Ok(Some(line)) = lines.next_line().await {
                got.push((line.clone(), std::time::Instant::now()));
                if line == "homescreen" {
                    homes += 1;
                    if drop_after == Some(homes) {
                        break;
                    }
                }
                let reply = match line.as_str() {
                    "hello" => "ok iphone-use-hid 3 esp32".to_string(),
                    "status" => format!("ok {status}"),
                    _ => "ok".to_string(),
                };
                write
                    .write_all(format!("{reply}\n").as_bytes())
                    .await
                    .unwrap();
            }
            got
        });
        let cfg = HidConfig {
            bridge: config::Bridge::Tcp { addr, token: None },
            iphone_bluetooth: Some("64:6d:2f:cc:be:e4".into()),
            calibration: None,
        };
        (cfg, task)
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    const LINKED: &str = "registered=1 host=52:ce:00:11:22:33 usb=0 ble=1 id=64:6D:2F:CC:BE:E4";

    #[test]
    fn the_app_switcher_is_two_home_presses_close_together() {
        runtime().block_on(async {
            let (cfg, bridge) = fake_bridge(LINKED, None).await;
            press_with(&cfg, Press::AppSwitcher, || {}).await.unwrap();
            let got = bridge.await.unwrap();
            let homes: Vec<_> = got.iter().filter(|(l, _)| l == "homescreen").collect();
            assert_eq!(homes.len(), 2, "{got:?}");
            let gap = homes[1].1 - homes[0].1;
            // Close enough to open the App Switcher (150 ms works, 1 s does not).
            assert!(
                gap >= DOUBLE_HOME_GAP && gap < Duration::from_millis(400),
                "{gap:?}"
            );
        });
    }

    #[test]
    fn nothing_is_pressed_on_a_board_linked_to_another_phone() {
        runtime().block_on(async {
            let other = "registered=1 host=52:ce:00:11:22:33 usb=0 ble=1 id=aa:bb:cc:dd:ee:ff";
            let (cfg, bridge) = fake_bridge(other, None).await;
            let refusal = press_with(&cfg, Press::Home, || {
                panic!("wrong phone must not receive a press")
            })
            .await
            .unwrap_err();
            assert!(matches!(refusal, Refusal::NotLinked(_)), "{refusal}");
            let got = bridge.await.unwrap();
            assert!(got.iter().all(|(l, _)| l != "homescreen"), "{got:?}");
        });
    }

    #[test]
    fn a_board_lost_between_the_presses_is_a_send_failure() {
        runtime().block_on(async {
            let (cfg, bridge) = fake_bridge(LINKED, Some(1)).await;
            let mut admitted = 0;
            let refusal = press_with(&cfg, Press::AppSwitcher, || admitted += 1)
                .await
                .unwrap_err();
            assert_eq!(admitted, 1);
            // The first Home may have happened: not "nothing was sent".
            assert!(matches!(refusal, Refusal::SendFailed(_)), "{refusal}");
            bridge.await.unwrap();
        });
    }

    #[test]
    fn a_cancelled_switcher_request_records_the_first_press_and_stops_before_the_second() {
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };

        runtime().block_on(async {
            let (cfg, bridge) = fake_bridge(LINKED, None).await;
            let allowed = Arc::new(AtomicBool::new(true));
            let scope = Arc::clone(&allowed);
            let mut runner = crate::runner::RunnerClient::new("http://127.0.0.1:1").unwrap();
            let mark = runner.last_post();
            let result = crate::timing::with_control_permit(
                Arc::new(move || scope.load(Ordering::Acquire)),
                press_with(&cfg, Press::AppSwitcher, || {
                    runner.mark_screen_mutation(true);
                    allowed.store(false, Ordering::Release);
                }),
            )
            .await;
            assert!(result.unwrap_err().mutations_admitted);
            assert_ne!(runner.last_post(), mark);
            let commands = bridge.await.unwrap();
            assert_eq!(
                commands
                    .iter()
                    .filter(|(cmd, _)| cmd == "homescreen")
                    .count(),
                1
            );
        });
    }

    #[test]
    fn old_firmware_without_an_identity_is_refused() {
        let s = status("registered=1 host=7a:1c:f3:ae:4a:0c usb=0 ble=1 usbbus=off");
        assert!(check_target(&s, Some("64:6d:2f:cc:be:e4")).is_err());
    }
}
