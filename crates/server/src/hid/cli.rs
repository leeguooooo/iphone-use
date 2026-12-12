//! `iphone-use hid …`: set up a bridge, pair it, calibrate, and act.

use super::config::{self, Bridge, HidConfig};
use super::link::Link;
use super::locate::Point;
use super::pointer::Pointer;
use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use std::ffi::OsString;
use std::process::Command;
use std::time::Duration;

const ANDROID_PACKAGE: &str = "com.leeguoo.iphoneuse.hid";
const ANDROID_PORT: u16 = 7777;

#[derive(Parser)]
#[command(
    name = "iphone-use hid",
    about = "Drive the phone as a Bluetooth/USB keyboard and mouse through a bridge \
             (an Android phone or an ESP32), without the device runner. Needs \
             AssistiveTouch on the iPhone. See docs/hid-input.md."
)]
struct Args {
    /// Installed instance (default: IPHONE_USE_INSTANCE, else `default`).
    #[arg(long, global = true)]
    instance: Option<String>,
    /// Print each locate and correction step.
    #[arg(short, long, global = true)]
    verbose: bool,
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Use an Android phone (adb attached) as the bridge: install the app,
    /// grant its permissions, start it and forward its port.
    Android {
        /// adb serial when several devices are attached.
        #[arg(long)]
        serial: Option<String>,
        /// The bridge APK (default: apps/android-hid/build/iphone-use-hid.apk
        /// or ~/.iphone-use/hid/iphone-use-hid.apk). Skip installing with --no-install.
        #[arg(long)]
        apk: Option<std::path::PathBuf>,
        #[arg(long)]
        no_install: bool,
        /// Local port forwarded to the app.
        #[arg(long, default_value_t = ANDROID_PORT)]
        port: u16,
    },
    /// Use an ESP32 running firmware/esp32-hid: at HOST[:PORT] on Wi-Fi, or
    /// on a serial port of this Mac (`--serial /dev/cu.usbmodem…`).
    Esp32 {
        #[arg(required_unless_present = "serial")]
        addr: Option<String>,
        /// The board's token (serial command `info`); Wi-Fi only.
        #[arg(long, required_unless_present = "serial")]
        token: Option<String>,
        /// The board's USB-to-serial port on this Mac.
        #[arg(long, conflicts_with = "addr")]
        serial: Option<String>,
    },
    /// Bridge and pointer state.
    Status,
    /// Ask the bridge to pair with the iPhone over Bluetooth (both sides then
    /// show the same code; accept on both).
    Pair {
        /// The iPhone's Bluetooth address (default: read from the phone).
        #[arg(long)]
        bluetooth: Option<String>,
    },
    /// Connect the paired bridge to the iPhone as keyboard and mouse.
    Connect {
        #[arg(long)]
        bluetooth: Option<String>,
        /// The ESP32 is connected to another iPhone: let go of it so this
        /// one can connect.
        #[arg(long)]
        take: bool,
    },
    /// Measure the mouse units per screen and save them.
    Calibrate,
    /// Move to a point and report the miss (fraction of the screen).
    Verify {
        #[arg(default_value_t = 0.5)]
        x: f64,
        #[arg(default_value_t = 0.5)]
        y: f64,
    },
    /// Find the pointer and print its position (fractions of the screen).
    Locate,
    /// Tap at X Y (fractions of the screen, 0..1).
    Tap {
        x: f64,
        y: f64,
        /// Skip the on-screen check before pressing (faster, less exact).
        #[arg(long)]
        no_aim: bool,
        /// 2 for a double tap.
        #[arg(long, default_value_t = 1)]
        count: u32,
    },
    /// Press and hold at X Y.
    LongPress {
        x: f64,
        y: f64,
        #[arg(long, default_value_t = 800)]
        ms: u64,
    },
    /// Drag from X1 Y1 to X2 Y2 (a swipe).
    Drag {
        x1: f64,
        y1: f64,
        x2: f64,
        y2: f64,
        /// Flick instead of resting at the end (system gestures need the flick).
        #[arg(long)]
        flick: bool,
    },
    /// Go to the Home Screen (Home key, then ⌘H, then the swipe up; checked on screen).
    Home,
    /// Type US-ASCII text on the hardware keyboard.
    Type { text: String },
    /// Press a key or chord: return, escape, backspace, tab, arrows, spotlight
    /// (⌘Space), app-switcher (⌘Tab), cmd+<key>, …
    Key { name: String },
    /// Raw relative move in mouse units.
    Move {
        #[arg(allow_hyphen_values = true)]
        dx: i64,
        #[arg(allow_hyphen_values = true)]
        dy: i64,
    },
    /// Scroll wheel (negative: up).
    Scroll {
        #[arg(allow_hyphen_values = true)]
        amount: i32,
    },
    /// Let go of the button and push the pointer into the corner.
    Reset,
}

pub fn main(args: &[OsString]) -> i32 {
    let mut argv = vec![OsString::from("iphone-use hid")];
    argv.extend_from_slice(args);
    let args = match Args::try_parse_from(argv) {
        Ok(a) => a,
        Err(e) => {
            let _ = e.print();
            return if e.use_stderr() { 2 } else { 0 };
        }
    };
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("iphone-use hid: {e}");
            return 1;
        }
    };
    match rt.block_on(run(args)) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("iphone-use hid: {e:#}");
            1
        }
    }
}

fn instance_name(arg: Option<String>) -> String {
    arg.or_else(|| {
        std::env::var("IPHONE_USE_INSTANCE")
            .ok()
            .filter(|s| !s.is_empty())
    })
    .unwrap_or_else(|| "default".into())
}

fn adb(serial: Option<&str>) -> Command {
    let mut c = Command::new("adb");
    if let Some(s) = serial {
        c.args(["-s", s]);
    }
    c
}

fn run_ok(mut c: Command, what: &str) -> Result<String> {
    let out = c
        .output()
        .with_context(|| format!("{what}: run adb (is it installed?)"))?;
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    if !out.status.success() {
        bail!("{what} failed: {}", text.trim());
    }
    Ok(text)
}

fn default_apk() -> Option<std::path::PathBuf> {
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    [
        Some(std::path::PathBuf::from(
            "apps/android-hid/build/iphone-use-hid.apk",
        )),
        home.map(|h| h.join(".iphone-use/hid/iphone-use-hid.apk")),
    ]
    .into_iter()
    .flatten()
    .find(|p| p.is_file())
}

async fn setup_android(
    serial: Option<String>,
    apk: Option<std::path::PathBuf>,
    no_install: bool,
    port: u16,
) -> Result<Bridge> {
    let s = serial.as_deref();
    if !no_install {
        let apk = apk.or_else(default_apk).context(
            "no bridge APK: build it with apps/android-hid/build.sh, or pass --apk (or --no-install)",
        )?;
        let mut c = adb(s);
        c.args(["install", "-r"]).arg(&apk);
        run_ok(c, "adb install")?;
        println!("installed {}", apk.display());
    }
    for perm in [
        "BLUETOOTH_CONNECT",
        "BLUETOOTH_SCAN",
        "BLUETOOTH_ADVERTISE",
        "POST_NOTIFICATIONS",
    ] {
        // POST_NOTIFICATIONS does not exist before Android 13; ignore failures.
        let _ = adb(s)
            .args([
                "shell",
                "pm",
                "grant",
                ANDROID_PACKAGE,
                &format!("android.permission.{perm}"),
            ])
            .output();
    }
    let mut c = adb(s);
    c.args(["shell", "input", "keyevent", "KEYCODE_WAKEUP"]);
    let _ = c.output();
    let mut c = adb(s);
    c.args([
        "shell",
        "am",
        "start",
        "-n",
        &format!("{ANDROID_PACKAGE}/.MainActivity"),
    ]);
    run_ok(c, "start the bridge app")?;
    let mut c = adb(s);
    c.args([
        "forward",
        &format!("tcp:{port}"),
        &format!("tcp:{ANDROID_PORT}"),
    ]);
    run_ok(c, "adb forward")?;
    Ok(Bridge::Android {
        serial,
        local_port: port,
    })
}

/// Connect to the configured bridge; for Android, re-create the forward first
/// (adb drops it when the phone reconnects).
/// How long `hid connect` waits for the phone, and how long a handed-off
/// phone is kept away from the board.
const HANDOFF: Duration = Duration::from_secs(90);

pub(crate) async fn open_link(bridge: &Bridge) -> Result<Link> {
    match bridge {
        Bridge::Android { serial, local_port } => {
            let mut c = adb(serial.as_deref());
            c.args([
                "forward",
                &format!("tcp:{local_port}"),
                &format!("tcp:{ANDROID_PORT}"),
            ]);
            run_ok(c, "adb forward (is the Android phone attached?)")?;
            Link::connect(&format!("127.0.0.1:{local_port}"), None).await
        }
        Bridge::Tcp { addr, token } => Link::connect(addr, token.as_deref()).await,
        Bridge::Serial { path } => Link::serial(path).await,
    }
}

async fn phone_bluetooth(
    client: &iphone_use_mcp::client::DaemonClient,
    given: Option<String>,
    saved: Option<String>,
) -> Result<String> {
    if let Some(addr) = given.or(saved) {
        return Ok(addr);
    }
    let status: serde_json::Value = serde_json::from_str(&client.get_text("/agent/status").await?)?;
    let udid = status["udid"]
        .as_str()
        .context("the daemon has no phone configured; pass --bluetooth")?;
    crate::lockdown::bluetooth_address(udid)
        .await
        .context("read the iPhone's Bluetooth address (attach it, or pass --bluetooth)")
}

async fn run(args: Args) -> Result<()> {
    let instance = instance_name(args.instance);
    let owner = std::env::var("IPHONE_USE_OWNER")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "iphone-use-hid".into());
    let client = iphone_use_mcp::instance_client(&instance, &owner)
        .with_context(|| format!("instance {instance}"))?;
    let saved = config::load(&instance)?;

    let command = args.command;
    let bridge_setup = match &command {
        Cmd::Android {
            serial,
            apk,
            no_install,
            port,
        } => Some(setup_android(serial.clone(), apk.clone(), *no_install, *port).await?),
        Cmd::Esp32 {
            serial: Some(path), ..
        } => Some(Bridge::Serial { path: path.clone() }),
        Cmd::Esp32 { addr, token, .. } => {
            let addr = addr.clone().context("pass HOST or --serial")?;
            let addr = if addr.contains(':') {
                addr
            } else {
                format!("{addr}:{ANDROID_PORT}")
            };
            Some(Bridge::Tcp {
                addr,
                token: token.clone(),
            })
        }
        _ => None,
    };
    if let Some(bridge) = bridge_setup {
        // The app may still be starting; give it a few seconds.
        let mut link = None;
        for _ in 0..10 {
            match open_link(&bridge).await {
                Ok(l) => {
                    link = Some(l);
                    break;
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(700)).await,
            }
        }
        let mut link = match link {
            Some(l) => l,
            None => open_link(&bridge).await?,
        };
        let status = link.status().await?;
        let mut cfg = saved.unwrap_or(HidConfig {
            bridge: bridge.clone(),
            iphone_bluetooth: None,
            calibration: None,
        });
        cfg.bridge = bridge;
        config::save(&instance, &cfg)?;
        println!("bridge ready for instance {instance}: {}", status.raw);
        if !status.registered {
            println!("not registered as keyboard/mouse yet: keep the bridge app open on the Android screen");
        }
        return Ok(());
    }

    let mut cfg = saved.with_context(|| format!("no bridge for instance {instance}: run `iphone-use hid android` or `iphone-use hid esp32 HOST` first"))?;
    let mut link = open_link(&cfg.bridge).await?;

    match &command {
        Cmd::Status => {
            let status = link.status().await?;
            println!("instance: {instance}");
            match &cfg.bridge {
                Bridge::Android { serial, local_port } => println!(
                    "bridge: android (adb {}, local port {local_port})",
                    serial.as_deref().unwrap_or("default device")
                ),
                Bridge::Tcp { addr, .. } => println!("bridge: network {addr}"),
                Bridge::Serial { path } => println!("bridge: serial {path}"),
            }
            println!("bridge status: {}", status.raw);
            println!(
                "iphone bluetooth: {}",
                cfg.iphone_bluetooth.as_deref().unwrap_or("-")
            );
            match &cfg.calibration {
                Some(c) => println!(
                    "calibrated: {} x {} units per screen, {} landings learned{}",
                    c.w,
                    c.h,
                    c.seen_x.len(),
                    c.quality
                        .map(|q| format!(", last miss {q:.3}"))
                        .unwrap_or_default()
                ),
                None => println!("calibrated: no (run `iphone-use hid calibrate`)"),
            }
            return Ok(());
        }
        Cmd::Pair { bluetooth } => {
            let addr = phone_bluetooth(&client, bluetooth.clone(), None).await?;
            link.cmd(&format!("pair {addr}")).await?;
            cfg.iphone_bluetooth = Some(addr.clone());
            config::save(&instance, &cfg)?;
            println!("pairing with {addr}: confirm the same code on the iPhone and on the bridge, then run `iphone-use hid connect`");
            return Ok(());
        }
        Cmd::Connect { bluetooth, take } => {
            let addr =
                phone_bluetooth(&client, bluetooth.clone(), cfg.iphone_bluetooth.clone()).await?;
            const TAP: &str = "on this iPhone open Settings › Accessibility › Touch › AssistiveTouch › Devices › Bluetooth Devices and tap IU HID";
            let status = link.status().await?;
            // One ESP32 can be paired with several iPhones: never save this
            // phone's address for a board connected to another.
            if let Some(peer) = status.peer().filter(|p| !p.eq_ignore_ascii_case(&addr)) {
                if !*take {
                    bail!("the bridge is connected to another iPhone ({peer}, this one is {addr}): run again with --take to move it to this iPhone");
                }
                // It turns the other phone away for a while: a bonded
                // iPhone reconnects within a second.
                link.cmd(&format!("handoff {}", HANDOFF.as_secs()))
                    .await
                    .context(
                        "the bridge cannot let go of the other iPhone (update its firmware)",
                    )?;
                println!("the bridge let go of {peer}; a paired iPhone connects by itself within seconds (if not, {TAP})");
            } else if status.host.is_none() && link.cmd(&format!("connect {addr}")).await.is_err() {
                // The ESP32 does not connect out: the phone connects to it.
                println!("waiting for this iPhone: {TAP}");
            }
            let deadline = tokio::time::Instant::now() + HANDOFF;
            while tokio::time::Instant::now() < deadline {
                let status = link.status().await?;
                match status.peer() {
                    Some(peer) if !peer.eq_ignore_ascii_case(&addr) && !*take => bail!(
                        "the bridge is connected to another iPhone ({peer}, this one is {addr}): run again with --take to move it to this iPhone"
                    ),
                    Some(peer) if !peer.eq_ignore_ascii_case(&addr) => {}
                    _ if status.linked() => {
                        cfg.iphone_bluetooth = Some(addr);
                        config::save(&instance, &cfg)?;
                        println!("connected to {}", status.host.as_deref().unwrap_or("usb"));
                        return Ok(());
                    }
                    _ => {}
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            bail!("this iPhone did not connect within {} s: pair it first (`iphone-use hid pair`, or {TAP}), and keep Bluetooth on", HANDOFF.as_secs());
        }
        Cmd::Move { dx, dy } => return link.move_by(*dx, *dy).await,
        Cmd::Scroll { amount } => return link.scroll(*amount).await,
        _ => {}
    }

    if link.status().await?.host.is_none() {
        bail!("the bridge is not connected to the iPhone: run `iphone-use hid connect`");
    }
    // Pointer work reads screenshots and acts on the phone: take the lease so
    // another session is refused rather than interleaved.
    client
        .hold(120, false)
        .await
        .context("take the phone (another session may own it)")?;
    let mut pointer = Pointer::new(link, client, cfg.calibration.clone());
    pointer.verbose = args.verbose;
    let result = match command {
        Cmd::Calibrate => pointer
            .calibrate()
            .await
            .map(|c| println!("calibrated: {} x {} units per screen", c.w, c.h)),
        Cmd::Verify { x, y } => pointer
            .verify(Point::new(x, y))
            .await
            .map(|miss| match miss {
                Some(e) => println!("miss {e:.3} of the screen"),
                None => println!("pointer not found"),
            }),
        Cmd::Locate => pointer
            .locate()
            .await
            .map(|p| println!("{:.3} {:.3}", p.x, p.y)),
        Cmd::Tap {
            x,
            y,
            no_aim,
            count,
        } => pointer.tap(Point::new(x, y), !no_aim, count).await,
        Cmd::LongPress { x, y, ms } => {
            pointer
                .long_press(Point::new(x, y), Duration::from_millis(ms))
                .await
        }
        Cmd::Drag {
            x1,
            y1,
            x2,
            y2,
            flick,
        } => {
            pointer
                .drag(&[Point::new(x1, y1), Point::new(x2, y2)], !flick)
                .await
        }
        Cmd::Home => pointer.go_home().await,
        Cmd::Type { text } => pointer.type_text(&text).await,
        Cmd::Key { name } => pointer.key(&name).await,
        Cmd::Reset => pointer.reset().await,
        _ => unreachable!("handled above"),
    };
    // Keep what was learned (calibration, landings) even when the gesture failed.
    if pointer.cal != cfg.calibration {
        cfg.calibration = pointer.cal.clone();
        config::save(&instance, &cfg)?;
    }
    result
}
