//! `iphone-use` daemon CLI.
//!
//! ```text
//! iphone-use serve   # serve the phone over the device runner → axum
//! iphone-use stop    # best-effort: kill the recorded pid
//! iphone-use upgrade # install the latest release + refresh the skill (--check / --json)
//! iphone-use setup   # build + start the device runner on the connected iPhone
//! iphone-use doctor  # what is missing on the Mac, in Xcode, or on the iPhone
//! iphone-use status  # is the phone ready for agents (exit 0 when it is)
//! iphone-use try     # a harmless first run: open Settings, read it, go Home
//! iphone-use login   # one-time browser sign-in + a QR code for the phone
//! iphone-use login --account [--relay URL] # sign in to an account (no QR for the app)
//! iphone-use logout / account # sign that account out / show it
//! iphone-use hosts   # phones on other computers, for agents (invite / add / list)
//! iphone-use test    # run a test suite (iphone-use-mcp test)
//! iphone-use schedule # scheduled flows and suites (iphone-use-mcp schedule)
//! iphone-use simulators # list iOS simulators (preview)
//! iphone-use simulator start|stop # the device runner on a simulator (preview)
//! ```
//!
//! The device runner on the phone (an XCTest runner with a
//! WebDriverAgent-compatible API) does the input and serves the video, so the
//! daemon needs no iPhone Mirroring, no Mac TCC grant, and never touches the
//! Mac's screen or pointer.

use std::sync::Arc;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};

use server::config::Config;
use server::http::{self, AppState};

mod account_cli;
mod hosts_cli;
mod onboarding;
mod remote_cli;

/// PID file name inside the runtime dir.
const PID_FILE: &str = "iphone-use.pid";
/// Signing-key file name (legacy runtime dir, now the durable auth dir).
const SECRET_FILE: &str = server::runtime_dir::SECRET_FILE;
const PID_RECORD_VERSION: u8 = 1;
const STOP_WAIT_SECS: u64 = 5;
/// Seconds to sleep before exiting on an unattended startup failure, so a
/// launchd `KeepAlive` relaunch loop stays gentle instead of spinning (issue #28).
const STARTUP_BACKOFF_SECS: u64 = 30;

/// Is stderr a terminal? When false we're almost certainly running under launchd
/// (stderr redirected to the log file), where a fast crash-relaunch loop is
/// harmful — see the backoff in [`main`].
fn stderr_is_tty() -> bool {
    // SAFETY: `isatty` is a pure libc query on a fixed fd, no memory effects.
    unsafe { libc::isatty(libc::STDERR_FILENO) == 1 }
}

fn endpoint_is_loopback(value: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(value) else {
        return false;
    };
    if url.scheme() != "http"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_none()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.path() != "/"
    {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    let host = host
        .strip_prefix('[')
        .and_then(|value| value.strip_suffix(']'))
        .unwrap_or(host);
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}

fn optional_env_bool(name: &str) -> Result<Option<bool>> {
    let Ok(value) = std::env::var(name) else {
        return Ok(None);
    };
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(Some(true)),
        "0" | "false" | "no" | "off" | "" => Ok(Some(false)),
        _ => anyhow::bail!("{name} must be true/false or 1/0"),
    }
}

/// Return the host form accepted by `ToSocketAddrs`.
///
/// Operators commonly copy an IPv6 host either as `::1` (socket form) or
/// `[::1]` (URL authority form). Accept both, but never build a socket address
/// with string concatenation: `format!("{host}:{port}")` turns `::` into the
/// invalid `:::44321`.
fn socket_host(host: &str) -> &str {
    host.strip_prefix('[')
        .and_then(|value| value.strip_suffix(']'))
        .unwrap_or(host)
}

/// Where a helper on this Mac reaches the daemon: loopback when it listens on
/// every interface, the configured address otherwise.
fn loopback_authority(host: &str, port: u16) -> String {
    match socket_host(host) {
        "0.0.0.0" | "::" | "" => format!("127.0.0.1:{port}"),
        _ => http_authority(host, port),
    }
}

/// Format a configured host for an HTTP authority.
fn http_authority(host: &str, port: u16) -> String {
    let host = socket_host(host);
    if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

fn resolve_managed_runner(
    endpoints_are_local: bool,
    target_udid: Option<&str>,
    configured: Option<bool>,
) -> Result<bool> {
    // Auto-ownership is safe only when the daemon can restart the exact device
    // it stopped. A hand-run daemon with loopback defaults but no persisted
    // target may use an already-running runner, but must never idle-stop it.
    let requested = configured.unwrap_or(endpoints_are_local && target_udid.is_some());
    if !requested {
        return Ok(false);
    }
    if !endpoints_are_local {
        anyhow::bail!(
            "IPHONE_USE_RUNNER_MANAGED=true requires loopback runner and MJPEG endpoints; \
             remote device services are externally managed"
        );
    }
    // First install is allowed to start offline before a phone has been
    // selected. Treat an explicit managed=true as pending, not as ownership,
    // until setup persists the canonical target.
    Ok(target_udid.is_some())
}

fn runner_management_pending(
    endpoints_are_local: bool,
    target_udid: Option<&str>,
    configured: Option<bool>,
) -> bool {
    endpoints_are_local
        && target_udid.is_none()
        && configured != Some(false)
}

#[derive(Parser)]
// `version` spelled out: clap's bare `version` expands to `core::env!`, and
// this crate's dependency named `core` shadows the std one.
#[command(
    name = "iphone-use",
    about = "Daemon that drives a real iPhone through its device runner",
    version = env!("CARGO_PKG_VERSION")
)]
struct Cli {
    /// With no command (a double-click on the app in Finder or Launchpad),
    /// open the control page in the browser.
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Start the daemon and browser/API server.
    Serve,
    /// Receive an explicitly saved file through the Runner's native Files inbox.
    /// Run after Save to Files completes. Use receive, status, stop or result.
    #[command(disable_help_flag = true)]
    Files {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<std::ffi::OsString>,
    },
    /// Drive the phone as a keyboard and mouse through an Android or ESP32
    /// bridge, without the device runner (`iphone-use hid --help`).
    #[command(disable_help_flag = true)]
    Hid {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<std::ffi::OsString>,
    },
    /// Stop a running daemon (best-effort; kills the recorded pid).
    ///
    /// An installed daemon runs as a launchd KeepAlive job, so launchd starts
    /// it again at once. To give the phone back and stop its device runner
    /// from restarting, use `iphone-use pause` (`iphone-use resume` undoes
    /// it). To keep the daemon itself down,
    /// `launchctl bootout gui/$(id -u)/com.leeguoo.iphone-use` (a named
    /// instance has its own label).
    Stop,
    /// Give the phone back: stop its device runner and keep it stopped.
    ///
    /// The phone leaves UI automation, nothing on this Mac starts the runner
    /// again (no restart, no pre-warm), and agent input is refused until
    /// `iphone-use resume`, or 「交给 agent」 in the web panel. Holding both
    /// volume keys on the phone also ends the session, but leaves the next
    /// agent request free to start it again.
    Pause {
        /// A named instance (a second phone); default: IPHONE_USE_INSTANCE.
        #[arg(long)]
        instance: Option<String>,
    },
    /// Take the phone back for agents after `iphone-use pause` or an end on
    /// the phone, and start its device runner.
    Resume {
        /// A named instance (a second phone); default: IPHONE_USE_INSTANCE.
        #[arg(long)]
        instance: Option<String>,
    },
    /// Back up or replace the phone's Home Screen layout (icon state plist).
    ///
    /// `home-layout backup <file>` saves the current layout; `home-layout
    /// apply <file>` writes a plist in the same shape (also how a backup is
    /// restored). Needs the paired phone's UDID in IPHONE_USE_UDID.
    HomeLayout {
        /// `backup [file]`, `apply <file>` or `restore [file]` (the newest
        /// automatic backup when no file is named). Every write backs up the
        /// layout it replaces first.
        action: String,
        file: Option<std::path::PathBuf>,
        /// With `apply`/`restore`: print the preview and write nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Print which instance this environment would run as, as JSON, and exit.
    ///
    /// Read-only: derives the instance from IPHONE_USE_INSTANCE / HOME /
    /// IPHONE_USE_STATE_DIR (+ IPHONE_USE_UDID) without opening a socket,
    /// touching launchd, or starting runner. Installers run this on a staged
    /// binary before switching services over: a binary that predates
    /// instances rejects the subcommand outright, so it can never be started
    /// against the wrong phone (#67).
    InstanceContext,
    /// Forward a loopback TCP port to a port on a USB-connected iPhone through
    /// macOS's usbmuxd (what libimobiledevice's iproxy did). Setup runs one
    /// for the runner's control port and one for its video port.
    Relay {
        /// The iPhone's UDID (with or without the dash).
        #[arg(long)]
        udid: String,
        /// Loopback address to listen on, e.g. 127.0.0.1:8100.
        #[arg(long)]
        listen: std::net::SocketAddr,
        /// Port on the iPhone to connect each client to.
        #[arg(long)]
        device_port: u16,
        /// The iPhone's LAN address, for a phone off the cable (iOS 15/16
        /// has no CoreDevice tunnel): connections go straight to it there.
        #[arg(long)]
        lan_host: Option<std::net::Ipv4Addr>,
    },
    /// Read device facts from the iPhone's lockdownd over usbmuxd, as one JSON
    /// line: `info` (name, iOS version, model, build) or `ddi` (whether the
    /// Developer Disk Image is mounted). Setup uses these instead of
    /// `devicectl`. Exit 0 on success, 3 when the phone is not attached to
    /// usbmuxd (callers fall back to devicectl), 1 on any other failure.
    Device {
        #[command(subcommand)]
        query: DeviceQuery,
    },
    /// The device-layer setup engine `setup-runner.sh` hands its commands to
    /// (same environment, same files). Not for direct use.
    #[command(hide = true, disable_help_flag = true)]
    SetupNative {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Upgrade to the latest GitHub release (daemon app and agent skill).
    ///
    /// Runs the same install.sh the daemon was installed with, then refreshes
    /// any other copy of the skill (Claude Code plugin, git checkout). Exit 0
    /// on success or when already current, 2 when the check or download fails.
    Upgrade {
        /// Change nothing; print `iphone-use <current> -> <latest>` or
        /// `iphone-use <current> is up to date`.
        #[arg(long)]
        check: bool,
        /// Like --check, as JSON: name, current, latest, update_available, skills.
        #[arg(long)]
        json: bool,
    },
    /// Build, install and start the device runner on the connected iPhone.
    ///
    /// Keep the iPhone unlocked. Extra arguments go to the setup script
    /// (`status`, `stop`, `uninstall`, …).
    ///
    /// Setup refuses while another session holds the phone's owner lease.
    /// `--force` takes the phone over anyway: a person's decision, made
    /// knowing which session loses its runner.
    ///
    /// `--xcode <Xcode.app>` gives this phone its own Xcode (for example a
    /// beta for a beta iOS), remembered for its supervisor and reconnects;
    /// other phones and the Mac's xcode-select choice are untouched.
    /// `--xcode system` goes back to the Mac's choice.
    Setup {
        /// A named instance (a second phone); default: IPHONE_USE_INSTANCE.
        #[arg(long)]
        instance: Option<String>,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Build the iOS app (Phone Use) with your own signing team and install it.
    ///
    /// Run after `iphone-use setup`: it reuses that phone, team and runner. A
    /// paid team gets local control (the phone runs its own device service, no
    /// Mac needed); a free Apple ID gets the remote app. The app is not in the
    /// App Store. `--remote-only` skips local control; `--no-install` only
    /// builds; `--no-pair` skips the first USB pairing for local control.
    /// `--connect-to <instance|udid>` then connects that other phone's app to
    /// this phone's local control over USB, tapping neither phone;
    /// `--connect-only` does just that, without building.
    SetupApp {
        /// A named instance (a second phone); default: IPHONE_USE_INSTANCE.
        #[arg(long)]
        instance: Option<String>,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Check the Mac, Xcode and the iPhone, and say how to fix what is missing.
    Doctor {
        /// A named instance (a second phone); default: IPHONE_USE_INSTANCE.
        #[arg(long)]
        instance: Option<String>,
    },
    /// Per-run task metrics: HTTP calls (not model turns), batches, observed
    /// actions, failures and p50/p95.
    Metrics {
        /// A named instance (a second phone); default: IPHONE_USE_INSTANCE.
        #[arg(long)]
        instance: Option<String>,
        /// Only this owner's runs.
        #[arg(long)]
        owner: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Is the iPhone ready for agents? Exit 0 when it is.
    Status {
        /// A named instance (a second phone); default: IPHONE_USE_INSTANCE.
        #[arg(long)]
        instance: Option<String>,
        /// The daemon's full status as JSON.
        #[arg(long)]
        json: bool,
    },
    /// A harmless first run: open Settings, read the screen, go Home.
    Try {
        /// A named instance (a second phone); default: IPHONE_USE_INSTANCE.
        #[arg(long)]
        instance: Option<String>,
    },
    /// Sign this Mac's browser in with a one-time link and show a QR code
    /// for the iPhone, without typing the password.
    ///
    /// With `--account` (or `--relay <url>`): sign this computer in to your
    /// iphone-use account instead, so the Phone Use Remote app signed in to
    /// the same account lists it and connects without a QR code.
    Login {
        /// A named instance (a second phone); default: IPHONE_USE_INSTANCE.
        #[arg(long)]
        instance: Option<String>,
        /// Print the link instead of opening the browser.
        #[arg(long)]
        no_open: bool,
        /// Sign this computer in to an account (shows a code to confirm in
        /// the browser) instead of making a browser sign-in link.
        #[arg(long)]
        account: bool,
        /// The relay that names the account server (implies --account);
        /// default: IPHONE_USE_RELAY_URL, else the public iphone-use relay.
        #[arg(long, value_name = "URL")]
        relay: Option<String>,
    },
    /// Sign this computer out of its account: remove it from your device
    /// list, revoke the sign-in and delete account.json.
    Logout {
        /// A named instance (a second phone); default: IPHONE_USE_INSTANCE.
        #[arg(long)]
        instance: Option<String>,
    },
    /// Which account this computer is signed in to, and its device id.
    /// Exit 0 when signed in.
    Account {
        /// A named instance (a second phone); default: IPHONE_USE_INSTANCE.
        #[arg(long)]
        instance: Option<String>,
        /// As JSON.
        #[arg(long)]
        json: bool,
    },
    /// Control the phone from any network: Tailscale or Cloudflare Tunnel.
    Remote {
        /// A named instance (a second phone); default: IPHONE_USE_INSTANCE.
        #[arg(long, global = true)]
        instance: Option<String>,
        #[command(subcommand)]
        action: Option<remote_cli::RemoteAction>,
    },
    /// Let agents drive phones on another computer: invite, add, list, check,
    /// remove.
    Hosts {
        #[command(subcommand)]
        action: Option<hosts_cli::HostsAction>,
    },
    /// Sign the app on the phone in from your own password vault
    /// (bitwarden-use), or enter the verification code it asks for.
    Auth {
        #[command(subcommand)]
        action: AuthAction,
    },
    /// Run a test suite on the phone (see `iphone-use test --help` for the
    /// flags; they are `iphone-use-mcp test`'s).
    #[command(disable_help_flag = true)]
    Test {
        /// A named instance (a second phone); default: IPHONE_USE_INSTANCE.
        #[arg(long)]
        instance: Option<String>,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Scheduled flows and test suites: add, list, runs, run, enable,
    /// disable, rm (`iphone-use-mcp schedule`).
    #[command(disable_help_flag = true)]
    Schedule {
        /// A named instance (a second phone); default: IPHONE_USE_INSTANCE.
        #[arg(long)]
        instance: Option<String>,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// List the iOS simulators on this Mac (preview; needs Xcode).
    Simulators {
        /// As JSON.
        #[arg(long)]
        json: bool,
    },
    /// Drive an iOS simulator instead of a phone (preview).
    ///
    /// `start` boots it, builds the device runner for it, starts the runner
    /// and a daemon for it (instance `sim`, so `IPHONE_USE_INSTANCE=sim`
    /// reaches it from MCP); `stop` stops both.
    Simulator {
        #[command(subcommand)]
        action: SimulatorAction,
    },
}

#[derive(Subcommand)]
enum SimulatorAction {
    /// Boot the simulator, start the device runner on it, then a daemon
    /// against it, and wait until both answer on 127.0.0.1.
    Start {
        /// The simulator's name (as `iphone-use simulators` lists it) or UDID.
        simulator: String,
        /// The runner's port on 127.0.0.1 (its video port is this + 1000);
        /// default: the first free one from 8200.
        #[arg(long)]
        port: Option<u16>,
        /// Use this simulator build of the runner instead of building one.
        #[arg(long)]
        xctestrun: Option<std::path::PathBuf>,
        /// The instance (state dir) to use; default: `sim`, or
        /// sim-<first 8 of the UDID> when `sim` belongs to another simulator.
        #[arg(long)]
        instance: Option<String>,
        /// Start only the runner and print the daemon command instead.
        #[arg(long)]
        no_serve: bool,
    },
    /// Stop the daemon and runner `start` started (only the PIDs it recorded).
    Stop {
        /// The simulator's name or UDID.
        simulator: String,
        /// Shut the simulator down too.
        #[arg(long)]
        shutdown: bool,
        /// The instance `start` used, when it was not the default.
        #[arg(long)]
        instance: Option<String>,
    },
}

/// `test` and `schedule` hand everything after the subcommand to
/// iphone-use-mcp, so clap only sees `--instance` when it comes first. Pull it
/// out of the passthrough too, so `iphone-use test suite.yaml --instance i13`
/// works like `iphone-use try --instance i13`.
fn take_instance(instance: Option<String>, args: Vec<String>) -> (Option<String>, Vec<String>) {
    let mut found = instance;
    let mut rest = Vec::with_capacity(args.len());
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        if arg == "--instance" {
            if let Some(value) = iter.next() {
                found = Some(value);
            }
        } else if let Some(value) = arg.strip_prefix("--instance=") {
            found = Some(value.to_string());
        } else {
            rest.push(arg);
        }
    }
    (found, rest)
}

/// Once-a-day "new version available" line on stderr for one-shot commands.
/// Cached in `${XDG_CACHE_HOME:-~/.cache}/iphone-use/update-check.json`;
/// a stale cache costs at most a 2 s lookup. Silent on any failure.
fn update_notice() {
    use server::update;
    let token = server::update::github_token(&server::update::process_env);
    let mut fetch = || {
        update::fetch_latest_tag_blocking(
            &update::Endpoints::github(),
            update::NOTICE_TIMEOUT,
            token.as_deref(),
        )
        .ok()
    };
    update::maybe_notice(
        &update::process_env,
        update::unix_now(),
        env!("CARGO_PKG_VERSION"),
        &mut fetch,
        &mut std::io::stderr(),
    );
}

/// Is `program` an executable somewhere on `$PATH`?
fn on_path(program: &str) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::env::var_os("PATH").is_some_and(|path| {
        std::env::split_paths(&path).any(|dir| {
            std::fs::metadata(dir.join(program))
                .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        })
    })
}

/// Download install.sh into a private temp dir, then run it the way the
/// documented `curl … | sh` does (script on stdin, so it behaves as a piped
/// install rather than a local checkout). Downloading first means a failed
/// fetch is reported, not silently piped into `sh` as an empty script.
fn run_installer() -> std::result::Result<(), String> {
    use server::update;
    let dir = tempfile::tempdir().map_err(|e| format!("could not create a temp dir: {e}"))?;
    let script = dir.path().join("install.sh");
    let fetched = std::process::Command::new("curl")
        .args(["-fsSL", "--proto", "=https", "-o"])
        .arg(&script)
        .arg(update::INSTALL_SCRIPT_URL)
        .status()
        .map_err(|e| format!("could not run curl: {e}"))?;
    if !fetched.success() {
        return Err(format!(
            "downloading {} failed ({fetched}); nothing was changed",
            update::INSTALL_SCRIPT_URL
        ));
    }
    let stdin = std::fs::File::open(&script)
        .map_err(|e| format!("could not open the downloaded installer: {e}"))?;
    let status = std::process::Command::new("/bin/sh")
        .stdin(stdin)
        .status()
        .map_err(|e| format!("could not run install.sh: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!(
            "install.sh failed ({status}); it restores the previous install on failure"
        ))
    }
}

/// `iphone-use upgrade [--check] [--json]`. Returns the process exit code.
fn upgrade(check_only: bool, json: bool) -> i32 {
    use server::update;
    let current = env!("CARGO_PKG_VERSION");
    let token = server::update::github_token(&server::update::process_env);
    let fetched = update::fetch_latest_tag_blocking(
        &update::Endpoints::github(),
        update::CHECK_TIMEOUT,
        token.as_deref(),
    );
    // An explicit check refreshes the notice cache too.
    if let Some(path) = update::cache_path(&update::process_env) {
        update::record_check(&path, update::unix_now(), fetched.as_deref().ok());
    }
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    let skills = home
        .as_deref()
        .map(update::find_skills)
        .unwrap_or_default();
    let mut report = update::UpgradeReport::new(current, &fetched, skills);
    report.auto_update = home.as_deref().map(update::AutoUpdateState::read_in);

    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report).unwrap_or_else(|_| "{}".to_string())
        );
        return report.exit_code();
    }
    if let Some(error) = &report.error {
        eprintln!("iphone-use: could not check for a new release: {error}");
        return 2;
    }
    if check_only {
        let _ = report.write_text(&mut std::io::stdout());
        return 0;
    }

    let mut installer_ran = false;
    if report.update_available {
        let exe = std::env::current_exe()
            .and_then(std::fs::canonicalize)
            .unwrap_or_default();
        if !update::installed_by_installer(&exe) {
            // A cargo build or other copy: never replace ~/Applications behind
            // its back. Say how instead.
            println!("{}", report.summary());
            println!(
                "this binary ({}) was not installed by install.sh; rebuild it from source, \
                 or install the release with:\n  {}",
                exe.display(),
                update::INSTALL_COMMAND
            );
            return 0;
        }
        println!(
            "iphone-use: upgrading {} -> {} with install.sh (the daemon restarts)",
            report.current,
            report.latest.as_deref().unwrap_or("?")
        );
        if let Err(error) = run_installer() {
            eprintln!("iphone-use: {error}");
            return 2;
        }
        installer_ran = true;
        println!(
            "iphone-use upgraded {} -> {}",
            report.current,
            report.latest.as_deref().unwrap_or("?")
        );
    } else {
        println!("{}", report.summary());
    }

    let mut run = |program: &str, args: &[String]| {
        std::process::Command::new(program)
            .args(args)
            .status()
            .map(|status| status.success())
    };
    let _ = update::refresh_skills(
        &report.skills,
        installer_ran,
        on_path("claude"),
        &mut run,
        &mut std::io::stdout(),
    );
    0
}

/// `iphone-use instance-context`: the derived instance as one JSON object.
fn instance_context() -> Result<()> {
    let instance = server::instance::Instance::from_env().map_err(|error| anyhow::anyhow!(error))?;
    let udid = std::env::var("IPHONE_USE_UDID")
        .ok()
        .filter(|value| !value.trim().is_empty());
    let state_dir_ok = instance.verify_on_disk().map_err(|error| error.to_string());
    let daemon_plist = instance.home.join("Library/LaunchAgents").join(format!("{}.plist",instance.daemon_label));
    let xcode = server::setup::ctx::choose_xcode(server::setup::ctx::XcodeInputs {
        flag: std::env::var("IPHONE_USE_XCODE").ok().filter(|v| !v.is_empty()),
        environment: std::env::var("DEVELOPER_DIR").ok().filter(|v| !v.is_empty()),
        keepalive: std::env::var("IPU_RUNNER_KEEPALIVE").is_ok_and(|v| v == "1"),
        remembered: server::setup::ctx::read_xcode_choice(&instance.state_dir),
        supervisor_plist: server::setup::sys::plist_env(&instance.runner_plist(), "DEVELOPER_DIR"),
        daemon_plist: server::setup::sys::plist_env(&daemon_plist, "DEVELOPER_DIR"),
    });
    let (developer_dir, developer_dir_error) = match xcode {
        Ok((directory, _)) => (directory, None),
        Err(error) => (None, Some(error)),
    };
    let body = serde_json::json!({
        "schema_version": 1,
        "developer_dir": developer_dir,
        "developer_dir_error": developer_dir_error,
        "name": instance.name,
        "state_dir": instance.state_dir,
        "daemon_label": instance.daemon_label,
        "runner_label": instance.runner_label,
        "runner_plist": instance.runner_plist(),
        "udid": udid,
        "state_dir_ok": state_dir_ok.is_ok(),
        "state_dir_error": state_dir_ok.err(),
    });
    println!("{body}");
    Ok(())
}

/// The app has no window: a double-click opens the browser control page,
/// first asking launchd to start the service if it is not answering.
fn open_console() -> Result<()> {
    const LABEL: &str = "com.leeguoo.iphone-use";
    let port = std::env::var("IPHONE_USE_PORT")
        .ok()
        .or_else(|| launch_agent_env(LABEL, "IPHONE_USE_PORT"))
        .and_then(|p| p.trim().parse::<u16>().ok())
        .unwrap_or(44321);
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let answering = || {
        std::net::TcpStream::connect_timeout(&addr, std::time::Duration::from_millis(300)).is_ok()
    };
    if !answering() {
        let uid = unsafe { libc::getuid() };
        let _ = std::process::Command::new("/bin/launchctl")
            .args(["kickstart", &format!("gui/{uid}/{LABEL}")])
            .status();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
        while !answering() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
    }
    let url = format!("http://127.0.0.1:{port}/phone");
    if !answering() {
        let install = "curl -fsSL https://raw.githubusercontent.com/leeguooooo/iphone-use/main/install.sh | sh";
        let message = if server::locale::prefers_chinese() {
            format!("iphone-use 服务没有运行（127.0.0.1:{port} 无响应）。请重新运行安装命令：\n{install}")
        } else {
            format!("The iphone-use service is not running (nothing answers on 127.0.0.1:{port}). Run the installer again:\n{install}")
        };
        eprintln!("{message}");
        let script = format!(
            "display alert \"iPhone Use\" message \"{}\" as critical",
            message.replace('\\', "\\\\").replace('"', "\\\"")
        );
        let _ = std::process::Command::new("/usr/bin/osascript")
            .args(["-e", &script])
            .status();
        anyhow::bail!("service not answering on {addr}");
    }
    eprintln!("opening {url}");
    std::process::Command::new("/usr/bin/open")
        .arg(&url)
        .status()
        .context("open the control page")?;
    Ok(())
}

/// One value from the installed LaunchAgent's EnvironmentVariables, which a
/// Finder launch does not inherit.
fn launch_agent_env(label: &str, key: &str) -> Option<String> {
    // A plist written before a rename spells the key the old way.
    launch_agent_env_as(label, key).or_else(|| {
        core::env::legacy_names(key)
            .into_iter()
            .find_map(|old| launch_agent_env_as(label, &old))
    })
}

fn launch_agent_env_as(label: &str, key: &str) -> Option<String> {
    let plist = dirs_home()?.join(format!("Library/LaunchAgents/{label}.plist"));
    let out = std::process::Command::new("/usr/bin/plutil")
        .args([
            "-extract",
            &format!("EnvironmentVariables.{key}"),
            "raw",
            "-o",
            "-",
        ])
        .arg(&plist)
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
        .filter(|v| !v.is_empty())
}

fn dirs_home() -> Option<std::path::PathBuf> {
    std::env::var_os("HOME").map(std::path::PathBuf::from)
}

#[derive(Subcommand)]
enum AuthAction {
    /// Fill and submit the login form on screen from the vault entry for the
    /// app in front. The values go from the vault to the phone inside the
    /// daemon; nothing prints them.
    Login {
        /// Read the credentials from bitwarden-use (the only source today).
        #[arg(long)]
        bwu: bool,
        /// Vault entry name or id, when several match the app.
        #[arg(long)]
        item: Option<String>,
        /// Username, when entries share a name.
        #[arg(long)]
        user: Option<String>,
        /// Fill the fields but do not tap Log in.
        #[arg(long)]
        no_submit: bool,
        /// A named instance (a second phone); default: IPHONE_USE_INSTANCE.
        #[arg(long)]
        instance: Option<String>,
    },
    /// Enter the verification code the app asked for: from an SMS
    /// (message-use), an email (mail-use) or the entry's authenticator.
    Code {
        /// sms, mail, totp or auto (SMS, then email).
        #[arg(long, default_value = "auto")]
        via: String,
        /// Sender, brand or subject fragment of the message.
        #[arg(long)]
        from: Option<String>,
        /// Seconds to wait for the code to arrive (at most 25).
        #[arg(long)]
        wait: Option<u64>,
        /// A named instance (a second phone); default: IPHONE_USE_INSTANCE.
        #[arg(long)]
        instance: Option<String>,
    },
}

#[derive(Subcommand)]
enum DeviceQuery {
    /// Name, iOS version, model and build (no pairing session needed).
    Info {
        /// The iPhone's UDID (with or without the dash).
        #[arg(long)]
        udid: String,
    },
    /// Whether the Developer Disk Image is mounted (paired session).
    Ddi {
        /// The iPhone's UDID (with or without the dash).
        #[arg(long)]
        udid: String,
    },
    /// The device runner's `/status` on its device port, straight through
    /// usbmuxd (session id and state). Exit 1 when nothing answers yet.
    RunnerStatus {
        /// The iPhone's UDID (with or without the dash).
        #[arg(long)]
        udid: String,
        /// The runner's port on the iPhone.
        #[arg(long, default_value_t = 8100)]
        port: u16,
    },
}

/// `iphone-use device …`: one JSON line on stdout, exit 0 / 3 (not attached) / 1.
fn device_query(query: DeviceQuery) -> i32 {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            println!(
                "{}",
                serde_json::json!({"ok": false, "error": error.to_string()})
            );
            return 1;
        }
    };
    let result = runtime.block_on(async {
        match query {
            DeviceQuery::Info { udid } => server::lockdown::device_info(&udid)
                .await
                .and_then(|info| Ok(serde_json::to_value(info)?)),
            DeviceQuery::Ddi { udid } => server::lockdown::ddi_status(&udid)
                .await
                .and_then(|status| Ok(serde_json::to_value(status)?)),
            DeviceQuery::RunnerStatus { udid, port } => server::lockdown::runner_status(
                &udid,
                port,
                server::runner_token::instance_source(),
            )
            .await
            .and_then(|status| Ok(serde_json::to_value(status)?)),
        }
    });
    match result {
        Ok(mut value) => {
            if let Some(object) = value.as_object_mut() {
                object.insert("ok".into(), serde_json::Value::Bool(true));
            }
            println!("{value}");
            0
        }
        Err(error) => {
            let not_attached = error
                .downcast_ref::<server::lockdown::NotAttached>()
                .is_some();
            println!(
                "{}",
                serde_json::json!({
                    "ok": false,
                    "not_attached": not_attached,
                    "error": format!("{error:#}"),
                })
            );
            if not_attached {
                3
            } else {
                1
            }
        }
    }
}

fn main() -> Result<()> {
    // Before anything reads a setting (see `core::env`).
    core::env::adopt_legacy_names();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .with_target(false)
        .init();

    // Older Launch Services hands a Finder launch a `-psn_…` argument.
    let cli = Cli::parse_from(std::env::args().filter(|a| !a.starts_with("-psn_")));
    let Some(command) = cli.command else {
        return open_console();
    };
    // Only the long-running service earns the unattended-relaunch backoff
    // below; a one-shot query must report and exit at once.
    let unattended_service = matches!(command, Command::Serve);
    // Long-running modes cap the log files launchd/the supervisor gave them.
    if matches!(
        command,
        Command::Serve | Command::Relay { .. } | Command::SetupNative { .. }
    ) {
        server::logcap::spawn_own_stdio_cap();
    }
    let result = match command {
        Command::Serve => serve(),
        Command::Files { args } => std::process::exit(server::file_handoff::main(&args)),
        Command::Hid { args } => std::process::exit(server::hid::cli::main(&args)),
        Command::Stop => {
            let result = stop();
            // The daily "new version" line (stderr only). `serve` gets the same
            // line from its own background check; `instance-context` is an
            // installer probe and `upgrade` reports versions itself.
            update_notice();
            result
        }
        Command::InstanceContext => instance_context(),
        Command::HomeLayout {
            action,
            file,
            dry_run,
        } => {
            let udid = std::env::var("IPHONE_USE_UDID").context("IPHONE_USE_UDID is not set")?;
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .context("start the runtime")?;
            use server::home_layout as layout;
            match action.as_str() {
                "backup" => {
                    let state = rt.block_on(layout::raw_state(&udid))?;
                    let path = match file {
                        Some(path) => {
                            plist::to_file_xml(&path, &state)?;
                            path
                        }
                        None => layout::save_backup(&state, "home")?,
                    };
                    println!("saved {} ({})", path.display(), layout::summarize(&state));
                }
                "apply" | "restore" => {
                    let file = match (action.as_str(), file) {
                        (_, Some(file)) => file,
                        ("restore", None) => layout::latest_backup()
                            .context("no earlier layout to restore in ~/.iphone-use-backups")?,
                        _ => anyhow::bail!("apply needs the layout file"),
                    };
                    let state: plist::Value = plist::from_file(&file)?;
                    layout::validate(&state)?;
                    let current = rt.block_on(layout::raw_state(&udid))?;
                    println!("{}", serde_json::to_string_pretty(&layout::preview(&current, &state))?);
                    if dry_run {
                        println!("dry run: nothing written");
                        return Ok(());
                    }
                    // Always keep the layout being replaced, so every write is undoable.
                    let backup = layout::save_backup(&current, "home-before-apply")?;
                    println!("backed up current layout to {} (undo: iphone-use home-layout restore)", backup.display());
                    rt.block_on(layout::set_state(&udid, state))?;
                    println!("applied {}", file.display());
                }
                other => anyhow::bail!("unknown action {other}; use backup, apply or restore"),
            }
            Ok(())
        }
        Command::Relay {
            udid,
            listen,
            device_port,
            lan_host,
        } => tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .context("start the relay runtime")?
            .block_on(server::usbmux::run_relay(
                &udid,
                listen,
                device_port,
                lan_host,
            )),
        Command::Device { query } => std::process::exit(device_query(query)),
        Command::Upgrade { check, json } => std::process::exit(upgrade(check || json, json)),
        Command::Setup { instance, args } => {
            // `setup pause --instance i13`: clap's trailing args swallow a
            // flag written after the subcommand, which silently fell back to
            // the default phone and paused the wrong one.
            let (instance, args) = match split_instance_arg(instance, args) {
                Ok(split) => split,
                Err(message) => {
                    eprintln!("iphone-use: {message}");
                    std::process::exit(2)
                }
            };
            // `setup --simulator <name|udid>`: no phone setup at all, the
            // same as `simulator start` (preview).
            match server::simulator::setup_simulator_arg(&args) {
                Some(Ok(simulator)) => std::process::exit(server::simulator::cli_start(
                    &simulator,
                    None,
                    None,
                    instance.as_deref(),
                    true,
                )),
                Some(Err(message)) => {
                    eprintln!("iphone-use: {message}");
                    std::process::exit(2)
                }
                None => {}
            }
            let target = onboarding::Target::resolve(instance.as_deref())?;
            std::process::exit(onboarding::run_setup(&target, &args))
        }
        Command::Pause { instance } => {
            let target = onboarding::Target::resolve(instance.as_deref())?;
            std::process::exit(onboarding::run_setup(&target, &["pause".to_string()]))
        }
        Command::Resume { instance } => {
            let target = onboarding::Target::resolve(instance.as_deref())?;
            std::process::exit(onboarding::run_setup(&target, &["resume".to_string()]))
        }
        Command::SetupNative { args } => std::process::exit(server::setup::main(&args)),
        Command::SetupApp { instance, args } => {
            if let Some(name) = instance {
                std::env::set_var("IPHONE_USE_INSTANCE", name);
            }
            std::process::exit(server::setup::app::run(&args))
        }
        Command::Doctor { instance } => {
            let target = onboarding::Target::resolve(instance.as_deref())?;
            let code = onboarding::run_doctor(&target);
            if cfg!(target_os = "macos") {
                server::simulator::print_doctor_section();
            }
            std::process::exit(code)
        }
        Command::Metrics {
            instance,
            owner,
            json,
        } => {
            let target = onboarding::Target::resolve(instance.as_deref())?;
            std::process::exit(onboarding::run_metrics(&target, owner.as_deref(), json)?)
        }
        Command::Status { instance, json } => {
            let target = onboarding::Target::resolve(instance.as_deref())?;
            std::process::exit(onboarding::run_status(&target, json)?)
        }
        Command::Auth { action } => match action {
            AuthAction::Login {
                bwu,
                item,
                user,
                no_submit,
                instance,
            } => {
                if !bwu {
                    anyhow::bail!(
                        "say where the credentials come from: iphone-use auth login --bwu"
                    );
                }
                let target = onboarding::Target::resolve(instance.as_deref())?;
                let body = serde_json::json!({ "item": item, "user": user, "submit": !no_submit });
                std::process::exit(onboarding::run_auth(&target, "/agent/login", body)?)
            }
            AuthAction::Code {
                via,
                from,
                wait,
                instance,
            } => {
                let target = onboarding::Target::resolve(instance.as_deref())?;
                let body = serde_json::json!({ "via": via, "from": from, "wait_secs": wait });
                std::process::exit(onboarding::run_auth(&target, "/agent/login/code", body)?)
            }
        },
        Command::Try { instance } => {
            let target = onboarding::Target::resolve(instance.as_deref())?;
            std::process::exit(onboarding::run_try(&target)?)
        }
        Command::Remote { instance, action } => {
            let target = onboarding::Target::resolve(instance.as_deref())?;
            std::process::exit(remote_cli::run(&target, action)?)
        }
        Command::Hosts { action } => std::process::exit(hosts_cli::run(action)?),
        Command::Login {
            instance,
            no_open,
            account,
            relay,
        } => {
            let target = onboarding::Target::resolve(instance.as_deref())?;
            if account || relay.is_some() {
                std::process::exit(account_cli::login(&target, relay, !no_open)?)
            }
            std::process::exit(onboarding::run_login(&target, !no_open)?)
        }
        Command::Logout { instance } => {
            let target = onboarding::Target::resolve(instance.as_deref())?;
            std::process::exit(account_cli::logout(&target)?)
        }
        Command::Account { instance, json } => {
            let target = onboarding::Target::resolve(instance.as_deref())?;
            std::process::exit(account_cli::status(&target, json)?)
        }
        Command::Test { instance, args } => {
            let (instance, args) = take_instance(instance, args);
            let target = onboarding::Target::resolve(instance.as_deref())?;
            let args = [vec!["test".to_string()], args].concat();
            std::process::exit(onboarding::run_mcp(&target, &args))
        }
        Command::Schedule { instance, args } => {
            let (instance, args) = take_instance(instance, args);
            let target = onboarding::Target::resolve(instance.as_deref())?;
            let args = [vec!["schedule".to_string()], args].concat();
            std::process::exit(onboarding::run_mcp(&target, &args))
        }
        Command::Simulators { json } => std::process::exit(server::simulator::cli_list(json)),
        Command::Simulator { action } => std::process::exit(match action {
            SimulatorAction::Start {
                simulator,
                port,
                xctestrun,
                instance,
                no_serve,
            } => server::simulator::cli_start(&simulator, port, xctestrun, instance.as_deref(), !no_serve),
            SimulatorAction::Stop {
                simulator,
                shutdown,
                instance,
            } => server::simulator::cli_stop(&simulator, shutdown, instance.as_deref()),
        }),
    };

    // Issue #28: under launchd `KeepAlive=true`, a startup that fails fast
    // (missing TCC grant, port already in use) is relaunched instantly — tens
    // of thousands of times — pegging `launchservicesd` at ~100% CPU and growing
    // the stderr log to hundreds of MB. When we're running UNATTENDED (stderr is
    // a file launchd redirected, not a TTY), back off before exiting so the
    // relaunch cadence is gentle and self-recovers once the user grants
    // permissions / frees the port. (The plist also carries a ThrottleInterval;
    // this is belt-and-suspenders and protects even a hand-written plist.) A
    // human running `iphone-use serve` in a terminal exits immediately as before.
    if result.is_err() && unattended_service && !stderr_is_tty() {
        if let Err(e) = &result {
            tracing::error!(
                "startup failed: {e:#} — backing off {STARTUP_BACKOFF_SECS}s before exit \
                 (launchd will relaunch; fix the reported prerequisite or free the port \
                 to recover)"
            );
        }
        std::thread::sleep(std::time::Duration::from_secs(STARTUP_BACKOFF_SECS));
    }
    result
}

// ---------------------------------------------------------------------------
// serve
// ---------------------------------------------------------------------------

fn serve() -> Result<()> {
    // 1. Resolve the backend before touching any Mac capture/input API. Direct is
    //    the default and must start without Screen Recording or Accessibility.
    let cfg = Config::from_env();
    // Which daemon this is (#67): pin the instance before anything derives a
    // path or a launchd label from it.
    let instance = server::instance::install(
        server::instance::Instance::from_env().map_err(|error| anyhow::anyhow!(error))?,
    );
    instance
        .verify_on_disk()
        .map_err(|error| anyhow::anyhow!(error))?;
    tracing::info!(
        "instance {} (state_dir={}, runner_label={})",
        instance.name,
        instance.state_dir.display(),
        instance.runner_label
    );

    // The iPhone Mirroring backend was removed in v0.9. An old plist may still
    // ask for it; say so once and serve the phone over runner as usual.
    if std::env::var("IPHONE_USE_BACKEND")
        .is_ok_and(|v| matches!(v.trim(), "mirror" | "legacy-mirror"))
    {
        tracing::warn!(
            "IPHONE_USE_BACKEND=mirror is no longer supported (iPhone Mirroring was removed in v0.9); serving over runner"
        );
    }

    // 3. Runtime dir + signing secret. The pid record is written only after the
    //    listener binds, so a failed second start cannot replace the live
    //    daemon's identity.
    let dir = server::runtime_dir::runtime_dir().context("create runtime dir")?;
    let secret = load_or_make_secret(&dir, &server::instance::current().state_dir, &cfg)?;

    // Direct mode has stable localhost relay defaults. The setup script creates
    // these relays; keeping the client configured while runner is down lets the web
    // UI report setup/recovery state instead of crash-looping the daemon.
    let configured_runner_url = std::env::var("IPHONE_USE_RUNNER_URL")
        .ok()
        .filter(|s| !s.trim().is_empty());
    let runner_url = configured_runner_url.unwrap_or_else(|| "http://127.0.0.1:8100".to_string());
    let mjpeg_url = std::env::var("IPHONE_USE_RUNNER_MJPEG_URL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "http://127.0.0.1:9100".to_string());
    let endpoints_are_local = endpoint_is_loopback(&runner_url) && endpoint_is_loopback(&mjpeg_url);
    // A simulator (IPHONE_USE_SIMULATOR, preview): device services go through
    // simctl, and its runner is started by `iphone-use simulator start`, never
    // by this daemon's launchd supervisor.
    let simulator = server::simulator::Simulator::from_env()?.map(Arc::new);
    let managed_setting = if simulator.is_some() {
        Some(false)
    } else {
        optional_env_bool("IPHONE_USE_RUNNER_MANAGED")?
    };
    let managed_runner_pending = runner_management_pending(
        endpoints_are_local,
        cfg.device_udid.as_deref(),
        managed_setting,
    );
    let managed_runner = resolve_managed_runner(
        endpoints_are_local,
        cfg.device_udid.as_deref(),
        managed_setting,
    )?;

    // Per-request /agent/* timings, independent of RUST_LOG (see `timing`).
    server::timing::set_log_path(
        server::instance::current()
            .state_dir
            .join("agent-timing.jsonl"),
    );
    // One summary per finished agent run (see `metrics`).
    server::metrics::set_runs_log(server::instance::current().state_dir.join("agent-runs.jsonl"));
    let state = server::boot::app_state(server::boot::StateInputs {
        cfg: &cfg,
        secret,
        runner_url: &runner_url,
        mjpeg_url,
        managed_runner,
        managed_runner_pending,
        simulator: simulator.clone(),
    });

    run_server(cfg, state, dir)
}

/// Run the OCR warm-up once, shortly after start, outside the recognition
/// lane: real reads never wait for it or answer busy because of it.
/// Opt out with `IPHONE_USE_OCR_NO_PREWARM=1` (also off under `CI`). Daemons
/// starting together take turns inside the helper, so only the first one
/// compiles Vision's models; the others find them cached.
fn spawn_ocr_prewarm() {
    let disabled = std::env::var("IPHONE_USE_OCR_NO_PREWARM")
        .is_ok_and(|value| !matches!(value.trim(), "" | "0" | "false"));
    if disabled || std::env::var_os("CI").is_some() {
        tracing::info!("OCR warm-up disabled");
        return;
    }
    tokio::spawn(async {
        tokio::time::sleep(std::time::Duration::from_secs(20)).await;
        match server::ocr::prewarm().await {
            Ok(Some(took)) => tracing::info!(ms = took.as_millis() as u64, "OCR warm-up done"),
            Ok(None) => tracing::debug!("OCR warm-up skipped: OCR never used on this instance"),
            Err(error) => tracing::warn!("OCR warm-up failed: {error:#}"),
        }
    });
}

/// First fetch of the flow registry shortly after start, then a refresh
/// whenever the store is older than `flows::AUTO_UPDATE_TTL`. Only the default
/// instance does it (test daemons must not write the user's store); opt out
/// with `IPHONE_USE_FLOWS_NO_AUTO_UPDATE=1` (also off under `CI`).
fn spawn_flow_registry_refresh() {
    use server::flows;
    if flows::auto_update_disabled()
        || std::env::var_os("CI").is_some()
        || !server::instance::current().is_default()
    {
        tracing::info!("flow registry auto-update disabled");
        return;
    }
    let Some(mcp) = flows::mcp_binary() else {
        tracing::info!("flow registry auto-update skipped: iphone-use-mcp not next to the daemon");
        return;
    };
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(30)).await;
        loop {
            if flows::store_is_stale() {
                let run = tokio::process::Command::new(&mcp)
                    .args(["flow", "update"])
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::piped())
                    .kill_on_drop(true)
                    .output();
                match tokio::time::timeout(std::time::Duration::from_secs(120), run).await {
                    Ok(Ok(out)) if out.status.success() => {
                        tracing::info!("flow registry refreshed")
                    }
                    Ok(Ok(out)) => tracing::warn!(
                        "flow registry refresh failed: {}",
                        String::from_utf8_lossy(&out.stderr).trim()
                    ),
                    Ok(Err(error)) => tracing::warn!("flow registry refresh failed: {error}"),
                    Err(_) => tracing::warn!("flow registry refresh timed out"),
                }
            }
            tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
        }
    });
}

/// Background update check: resolve the repo's latest release tag every 24h
/// and stash it in `AppState.latest_release` for `/agent/status` to report.
///
/// Same lookup as `iphone-use upgrade` (`server::update`): the GitHub API
/// (honouring `GH_TOKEN` / `GITHUB_TOKEN`), falling back to the `releases/latest` redirect,
/// which has no anonymous rate limit. Each result also refreshes the CLI's
/// notice cache. Disabled by `IPHONE_USE_NO_UPDATE_CHECK`,
/// `USE_NO_UPDATE_CHECK` or `CI`.
fn spawn_update_check(state: Arc<AppState>) {
    use server::update;
    if update::update_check_disabled(&update::process_env) {
        tracing::info!("update check disabled (opt-out environment variable set)");
        return;
    }
    let token = server::update::github_token(&server::update::process_env);
    tokio::spawn(async move {
        let endpoints = update::Endpoints::github();
        loop {
            match update::fetch_latest_tag(
                &endpoints,
                std::time::Duration::from_secs(15),
                token.as_deref(),
            )
            .await
            {
                Ok(tag) => {
                    let current = env!("CARGO_PKG_VERSION");
                    if let Some(path) = update::cache_path(&update::process_env) {
                        update::record_check(&path, update::unix_now(), Some(&tag));
                    }
                    if update::is_newer(&tag, current) {
                        // The family's notice line, verbatim, on stderr (the
                        // daemon log under launchd).
                        eprintln!("{}", update::notice_line(&tag, current));
                    }
                    *state
                        .latest_release
                        .lock()
                        .unwrap_or_else(|p| p.into_inner()) = Some(tag);
                }
                Err(e) => tracing::debug!("update check failed (will retry): {e:#}"),
            }
            tokio::time::sleep(std::time::Duration::from_secs(24 * 60 * 60)).await;
        }
    });
}

/// Build the tokio runtime and serve.
fn run_server(cfg: Config, state: Arc<AppState>, runtime_dir: std::path::PathBuf) -> Result<()> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("build tokio runtime")?;

    rt.block_on(async move {
        let authority = http_authority(&cfg.host, cfg.port);
        let listener = tokio::net::TcpListener::bind((socket_host(&cfg.host), cfg.port))
            .await
            .with_context(|| format!("bind {authority}"))?;
        let pid_record = write_pid(&runtime_dir)?;

        print_startup_banner(&cfg);

        // Daily release check → /agent/status {version, latest, update_available}.
        spawn_update_check(state.clone());

        // Remote access (Tailscale / Cloudflare Tunnel): keep the helpers
        // `iphone-use remote …` turned on running (see `remote`).
        server::remote::spawn_supervisor(server::remote::SupervisorInputs {
            state_dir: server::instance::current().state_dir.clone(),
            instance: server::instance::current().name.clone(),
            upstream: format!("http://{}", loopback_authority(&cfg.host, cfg.port)),
            port: cfg.port,
            password_set: cfg.password.is_some(),
            base_path: cfg.base_path.clone(),
        });

        // Keep the flow registry on this Mac fresh so `registry` hints have
        // something to name. Runs `iphone-use-mcp flow update`, never a
        // second implementation of fetching and verification.
        spawn_flow_registry_refresh();
        // Pay Vision's model compile for OCR now rather than on an agent's
        // first read (see `ocr::prewarm`); it does not block real reads.
        spawn_ocr_prewarm();
        // Anonymous usage telemetry: a no-op unless a project token is set and
        // the user has not opted out (see `telemetry`, docs/telemetry.md).
        server::telemetry::init_from_env(server::instance::current().state_dir.clone());

        // Scheduled flows and test suites. The scheduler drives the phone
        // through this daemon's own API, as an agent would.
        server::schedules::start(
            &cfg.host,
            cfg.port,
            cfg.agent_token.clone().or_else(|| cfg.password.clone()),
            &server::instance::current().state_dir,
            false,
        );

        // Old runner launch logs in Xcode's DerivedData (#402) and the XCTest
        // screen recordings older versions left on the phone (#415): cleared
        // soon after start — an upgrade restarts the daemon, so what older
        // versions left goes without waiting for a runner launch — then
        // every 6 hours. The phone part needs a locally managed real device.
        let attachments_udid = (state.managed_runner && state.simulator.is_none())
            .then(|| state.device_udid.clone())
            .flatten()
            .filter(|udid| !udid.trim().is_empty());
        if let Err(error) = std::thread::Builder::new()
            .name("launch-log-sweep".into())
            .spawn(move || {
                std::thread::sleep(std::time::Duration::from_secs(90));
                loop {
                    let (removed, freed) = server::setup::runner::sweep_launch_logs_now();
                    if removed > 0 {
                        tracing::info!(
                            "removed {removed} old device runner launch logs from Xcode DerivedData ({} MB)",
                            freed / (1024 * 1024)
                        );
                    }
                    if let Some(udid) = attachments_udid.as_deref() {
                        let (emptied, freed) = server::setup::test_attachments::sweep(udid);
                        if emptied > 0 {
                            tracing::info!(
                                "emptied {emptied} old XCTest attachments on the iPhone ({} MB)",
                                freed / (1024 * 1024)
                            );
                        }
                    }
                    std::thread::sleep(std::time::Duration::from_secs(6 * 3600));
                }
            })
        {
            tracing::warn!("launch-log sweep not started: {error:#}");
        }

        // Idle auto-release owns only the local supervisor. Remote runner
        // endpoints are externally managed and must never trigger local
        // launchctl/setup commands.
        if state.managed_runner {
            http::spawn_idle_release_watchdog(state.clone());
        }
        if let Some(simulator) = state.simulator.clone() {
            // A simulator never locks: no keep-awake lease, no lock readiness
            // probe, and its name/runtime come from simctl.
            tracing::info!("simulator {} (preview): device services via simctl", simulator.udid);
            // Refreshed every 15 s, so `device_state` follows a boot or a
            // shutdown (`booting` / `shutdown`).
            tokio::spawn(async move {
                let mut warned = false;
                loop {
                    match simulator.refresh_info().await {
                        Ok(_) => warned = false,
                        Err(error) if !warned => {
                            tracing::warn!("simulator info: {error:#}");
                            warned = true;
                        }
                        Err(_) => {}
                    }
                    tokio::time::sleep(std::time::Duration::from_secs(15)).await;
                }
            });
        } else {
            // Keep-awake asks the runner for a lease, managed or not.
            server::keep_awake::spawn(state.clone());
            // Passcode + Auto-Lock for `lock_readiness` in /agent/status.
            server::lock_readiness::spawn(state.clone());
            // Name, model and iOS version for `device` in /agent/status.
            server::device_identity::spawn(state.clone());
        }

        // The cloud relay: reach this daemon from anywhere. IPHONE_USE_RELAY_URL,
        // else the relay of the account this Mac is signed in to (`iphone-use
        // login --account`); `off` turns it off either way. Only with a
        // password — the relay puts every route on the internet.
        use server::account::RelayEnv;
        let relay_env = server::account::relay_env();
        let relay_url = {
            let relay_env = relay_env.clone();
            let account = state.account.clone();
            let password_set = cfg.password.is_some();
            move || -> Option<String> {
                let url = match &relay_env {
                    RelayEnv::Off => return None,
                    RelayEnv::Url(url) => Some(url.clone()),
                    RelayEnv::Unset => account.relay(),
                };
                server::remote::relay_allowed(password_set, url.as_deref()).then_some(url).flatten()
            }
        };
        if cfg.password.is_some() && relay_env != RelayEnv::Off {
            server::relay_client::spawn(relay_url.clone(), server::instance::current().state_dir.clone(), cfg.port);
        } else if cfg.password.is_none() && matches!(relay_env, RelayEnv::Url(_)) {
            tracing::warn!("IPHONE_USE_RELAY_URL ignored: {}", server::remote::REQUIRES_PASSWORD);
        } else if cfg.password.is_none() && state.account.file().is_some() {
            tracing::warn!("cloud relay off for the signed-in account: {}", server::remote::REQUIRES_PASSWORD);
        }
        // Signed in: keep this Mac listed in the account's device directory.
        server::account::spawn(state.clone(), server::account::Describe::mac(), relay_url);
        let app = http::router(state);
        let serve_result = axum::serve(listener, app)
            .with_graceful_shutdown(shutdown_signal())
            .await
            .context("axum serve");
        if let Err(error) = remove_pid_record_if_unchanged(&runtime_dir.join(PID_FILE), &pid_record)
        {
            tracing::warn!("could not remove pid record after server exit: {error:#}");
        }
        serve_result?;
        Ok::<(), anyhow::Error>(())
    })
}

/// Print the local URL + password so the operator can open the client.
fn print_startup_banner(cfg: &Config) {
    let url = format!("http://{}/phone", http_authority(&cfg.host, cfg.port));
    eprintln!("──────────────────────────────────────────────");
    eprintln!(" iphone-use serving");
    eprintln!("   url:      {url}");
    match &cfg.password {
        Some(_) => eprintln!("   password: (set via IPHONE_USE_PASSWORD)"),
        None => eprintln!("   password: (none — open LAN mode)"),
    }
    match &cfg.agent_token {
        Some(_) => eprintln!("   agent:    (dedicated token set via IPHONE_USE_AGENT_TOKEN)"),
        None => eprintln!("   agent:    (no dedicated token — uses password for bearer auth)"),
    }
    if cfg.host == "127.0.0.1" {
        eprintln!("   note:     bound to 127.0.0.1; set IPHONE_USE_HOST=0.0.0.0 for LAN access");
    }
    eprintln!("──────────────────────────────────────────────");
}

async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
    tracing::info!("shutdown signal received");
}

// ---------------------------------------------------------------------------
// TCC preflight
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// secret + pid management
// ---------------------------------------------------------------------------

/// Load the signing secret, preferring (in order): the configured
/// `IPHONE_USE_SECRET`, durable state, the legacy runtime key, or a new key.
/// Copy the old key on upgrade so existing cookies and paired phones survive.
fn load_or_make_secret(
    runtime: &std::path::Path,
    state_dir: &std::path::Path,
    cfg: &Config,
) -> Result<Vec<u8>> {
    if let Some(s) = &cfg.secret {
        return Ok(s.clone().into_bytes());
    }

    let dir = server::runtime_dir::persistent_auth_dir(state_dir)
        .context("prepare persistent authentication state")?;
    match server::runtime_dir::read_secret(&dir, SECRET_FILE) {
        Ok(bytes) if bytes.len() == 32 => return Ok(bytes),
        Ok(_) => anyhow::bail!(
            "persisted session secret is incomplete; refusing to rotate paired-device credentials"
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("read persisted session secret"),
    }

    let secret = match server::runtime_dir::read_secret(runtime, SECRET_FILE) {
        Ok(bytes) if bytes.len() == 32 => bytes,
        Ok(_) => anyhow::bail!("legacy session secret is incomplete; refusing to rotate paired-device credentials"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => gen_secret()?,
        Err(error) => return Err(error).context("read legacy session secret for migration"),
    };
    persist_generated_secret(&dir, secret)
}

/// Generate the session-cookie HMAC key directly from the operating system's
/// cryptographically secure random source. There is intentionally no weak
/// fallback: starting without a trustworthy signing key would be worse than
/// refusing to start.
fn gen_secret() -> Result<Vec<u8>> {
    let mut secret = vec![0_u8; 32];
    getrandom::fill(&mut secret)
        .map_err(|error| anyhow::anyhow!("operating-system CSPRNG failed: {error}"))?;
    Ok(secret)
}

/// Persist a freshly generated secret. If another process wins the exclusive
/// create race, use that process's complete secret so both daemons agree.
fn persist_generated_secret(dir: &std::path::Path, secret: Vec<u8>) -> Result<Vec<u8>> {
    // Publish only a complete key. An O_EXCL destination alone exposes an
    // empty/partial file to a simultaneous start between create and write.
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    let nonce = base64::Engine::encode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, gen_secret()?);
    let pending = dir.join(format!(".secret-{nonce}"));
    let mut file = std::fs::OpenOptions::new().write(true).create_new(true)
        .mode(0o600).custom_flags(libc::O_NOFOLLOW).open(&pending)?;
    let published = (|| -> std::io::Result<()> {
        file.write_all(&secret)?;
        file.sync_all()?;
        std::fs::hard_link(&pending, dir.join(SECRET_FILE))
    })();
    let _ = std::fs::remove_file(&pending);
    match published {
        Ok(()) => Ok(secret),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            // `write_secret` uses O_EXCL, so the losing process can observe the
            // winner's file in the tiny interval between create(2) and write(2).
            // Wait briefly for non-empty contents; never fall back to our
            // different key or accept an empty/partial startup state.
            for attempt in 0..50 {
                match server::runtime_dir::read_secret(dir, SECRET_FILE) {
                    Ok(winner) if winner.len() == 32 => return Ok(winner),
                    Ok(winner) if winner.len() < 32 && attempt < 49 => {
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                    Ok(winner) => anyhow::bail!(
                        "concurrent daemon persisted an invalid {}-byte session secret",
                        winner.len()
                    ),
                    Err(read_error)
                        if read_error.kind() == std::io::ErrorKind::NotFound && attempt < 49 =>
                    {
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                    Err(read_error) => {
                        return Err(read_error)
                            .context("read session secret created by concurrent daemon");
                    }
                }
            }
            unreachable!("bounded secret-read loop always returns")
        }
        Err(error) => Err(error).context("persist generated session secret"),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ProcessIdentity {
    euid: u32,
    started_at: String,
    executable: String,
    argv: String,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct PidRecord {
    version: u8,
    pid: i32,
    identity: ProcessIdentity,
}

enum ParsedPidRecord {
    Structured(PidRecord),
    Legacy(i32),
}

struct PidFileContents {
    bytes: Vec<u8>,
    mode: u32,
}

fn current_euid() -> u32 {
    // SAFETY: geteuid has no preconditions and does not dereference pointers.
    unsafe { libc::geteuid() }
}

/// Read one `ps` field. A missing process is represented as `None`; inability
/// to execute or decode `/bin/ps` is an error so callers fail closed.
fn ps_field(pid: i32, field: &str) -> Result<Option<String>> {
    if pid <= 1 {
        anyhow::bail!("refusing unsafe pid {pid}");
    }
    let output = std::process::Command::new("/bin/ps")
        .args(["-p", &pid.to_string(), "-o", &format!("{field}=")])
        .output()
        .with_context(|| format!("query pid {pid} field {field} with /bin/ps"))?;
    let stdout = output.stdout;
    let value = String::from_utf8(stdout)
        .with_context(|| format!("/bin/ps returned non-UTF-8 {field} for pid {pid}"))?
        .trim()
        .to_owned();
    if !output.status.success() {
        if value.is_empty() && output.stderr.is_empty() {
            return Ok(None);
        }
        let detail = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!(
            "/bin/ps could not query {field} for pid {pid}: {}",
            detail.trim()
        );
    }
    if value.is_empty() {
        return Ok(None);
    }
    Ok(Some(value))
}

/// Snapshot the fields used to distinguish the daemon from a reused or
/// attacker-selected pid. Reading `lstart` both before and after the other
/// fields avoids accepting a mixed snapshot if the pid changes mid-query.
fn read_process_identity(pid: i32) -> Result<Option<ProcessIdentity>> {
    let Some(started_at) = ps_field(pid, "lstart")? else {
        return Ok(None);
    };
    let Some(uid) = ps_field(pid, "uid")? else {
        return Ok(None);
    };
    let Some(executable) = ps_field(pid, "comm")? else {
        return Ok(None);
    };
    let Some(argv) = ps_field(pid, "command")? else {
        return Ok(None);
    };
    let Some(started_at_after) = ps_field(pid, "lstart")? else {
        return Ok(None);
    };
    if started_at != started_at_after {
        return Ok(None);
    }
    let euid = uid
        .parse::<u32>()
        .with_context(|| format!("/bin/ps returned invalid uid for pid {pid}"))?;
    Ok(Some(ProcessIdentity {
        euid,
        started_at,
        executable,
        argv,
    }))
}

fn parse_pid_record(bytes: &[u8]) -> Result<ParsedPidRecord> {
    if let Ok(record) = serde_json::from_slice::<PidRecord>(bytes) {
        if record.version != PID_RECORD_VERSION {
            anyhow::bail!("unsupported pid record version {}", record.version);
        }
        if record.pid <= 1 {
            anyhow::bail!("pid record contains unsafe pid {}", record.pid);
        }
        return Ok(ParsedPidRecord::Structured(record));
    }
    let text = std::str::from_utf8(bytes).context("pid record is not UTF-8")?;
    let pid = text
        .trim()
        .parse::<i32>()
        .context("pid record is neither versioned JSON nor a legacy pid")?;
    if pid <= 1 {
        anyhow::bail!("legacy pid record contains unsafe pid {pid}");
    }
    Ok(ParsedPidRecord::Legacy(pid))
}

fn validate_pid_identity(record: &PidRecord, observed: &ProcessIdentity) -> Result<()> {
    let euid = current_euid();
    if record.identity.euid != euid {
        anyhow::bail!(
            "pid record uid {} does not match current uid {euid}",
            record.identity.euid
        );
    }
    if observed.euid != euid {
        anyhow::bail!(
            "pid {} belongs to uid {}, not current uid {euid}",
            record.pid,
            observed.euid
        );
    }
    if &record.identity != observed {
        anyhow::bail!(
            "pid {} identity no longer matches its recorded start time and command",
            record.pid
        );
    }
    Ok(())
}

fn read_pid_file(path: &std::path::Path) -> std::io::Result<PidFileContents> {
    use std::io::Read as _;
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};

    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.file_type().is_file() || metadata.uid() != current_euid() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "pid record must be a regular file owned by the current uid",
        ));
    }
    let mut bytes = Vec::new();
    file.by_ref().take(64 * 1024 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > 64 * 1024 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "pid record exceeds 64 KiB",
        ));
    }
    Ok(PidFileContents {
        bytes,
        mode: metadata.mode() & 0o777,
    })
}

fn atomic_replace_private(path: &std::path::Path, contents: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};

    static NEXT_TEMP: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let parent = path
        .parent()
        .ok_or_else(|| std::io::Error::other("pid record has no parent directory"))?;
    let name = path
        .file_name()
        .and_then(std::ffi::OsStr::to_str)
        .ok_or_else(|| std::io::Error::other("pid record has no UTF-8 file name"))?;

    let mut staged = None;
    for _ in 0..32 {
        let nonce = NEXT_TEMP.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let candidate = parent.join(format!(".{name}.{}.{}.tmp", std::process::id(), nonce));
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&candidate);
        match file {
            Ok(file) => {
                staged = Some((candidate, file));
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    let Some((staged_path, mut file)) = staged else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "could not allocate a unique pid staging file",
        ));
    };

    let result = (|| {
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        file.write_all(contents)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&staged_path, path)?;
        std::fs::File::open(parent)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&staged_path);
    }
    result
}

fn remove_pid_record_if_unchanged(path: &std::path::Path, expected: &[u8]) -> Result<()> {
    match read_pid_file(path) {
        Ok(current) if current.bytes == expected => {
            std::fs::remove_file(path).with_context(|| format!("remove pid record {path:?}"))
        }
        Ok(_) => anyhow::bail!("pid record changed; preserving the newer record"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("re-read pid record {path:?}")),
    }
}

/// Write a versioned, private pid record after refusing to replace a live
/// daemon record. Returns the exact bytes so shutdown can avoid deleting a
/// newer daemon's record.
fn write_pid(dir: &std::path::Path) -> Result<Vec<u8>> {
    let path = dir.join(PID_FILE);
    match read_pid_file(&path) {
        Ok(existing) => match parse_pid_record(&existing.bytes)
            .with_context(|| format!("parse existing pid record {path:?}"))?
        {
            ParsedPidRecord::Structured(record) => {
                if existing.mode != 0o600 {
                    anyhow::bail!(
                        "existing structured pid record has mode {:03o}, expected 600",
                        existing.mode
                    );
                }
                if let Some(observed) = read_process_identity(record.pid)? {
                    if validate_pid_identity(&record, &observed).is_ok() {
                        anyhow::bail!("iphone-use daemon already running as pid {}", record.pid);
                    }
                    tracing::warn!(
                        "replacing stale pid record for reused/mismatched pid {}",
                        record.pid
                    );
                }
            }
            ParsedPidRecord::Legacy(pid) => {
                if read_process_identity(pid)?.is_some() {
                    anyhow::bail!(
                        "legacy pid record points to a live process {pid}; refusing to replace \
                         unverifiable record"
                    );
                }
            }
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error).with_context(|| format!("read existing pid record {path:?}"));
        }
    }

    let pid = i32::try_from(std::process::id()).context("current pid does not fit i32")?;
    let identity = read_process_identity(pid)?
        .ok_or_else(|| anyhow::anyhow!("current process disappeared while recording pid"))?;
    if identity.euid != current_euid() {
        anyhow::bail!("current process uid changed while recording pid");
    }
    let record = PidRecord {
        version: PID_RECORD_VERSION,
        pid,
        identity,
    };
    let mut bytes = serde_json::to_vec(&record).context("serialize pid record")?;
    bytes.push(b'\n');
    atomic_replace_private(&path, &bytes)
        .with_context(|| format!("atomically write pid record {path:?}"))?;
    Ok(bytes)
}

// ---------------------------------------------------------------------------
// stop
// ---------------------------------------------------------------------------

fn stop() -> Result<()> {
    let dir = server::runtime_dir::runtime_dir().context("locate runtime dir")?;
    let mut path = dir.join(PID_FILE);
    // A daemon started before the runtime directory was renamed keeps its pid
    // record in the old one.
    if path.symlink_metadata().is_err() {
        if let Some(legacy) = server::runtime_dir::legacy_runtime_dir() {
            if legacy.join(PID_FILE).symlink_metadata().is_ok() {
                path = legacy.join(PID_FILE);
            }
        }
    }
    let contents = match read_pid_file(&path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            eprintln!("no running daemon (no pid file at {path:?})");
            return Ok(());
        }
        Err(error) => return Err(error).with_context(|| format!("read pid record {path:?}")),
    };
    let record = match parse_pid_record(&contents.bytes)
        .with_context(|| format!("parse pid record {path:?}"))?
    {
        ParsedPidRecord::Legacy(pid) => {
            if read_process_identity(pid)?.is_some() {
                anyhow::bail!(
                    "legacy pid-only record points to live process {pid}; refusing to signal \
                     without start-time and command identity"
                );
            }
            remove_pid_record_if_unchanged(&path, &contents.bytes)?;
            eprintln!("removed stale legacy pid record for dead pid {pid}");
            return Ok(());
        }
        ParsedPidRecord::Structured(record) => record,
    };
    if contents.mode != 0o600 {
        anyhow::bail!(
            "pid record has mode {:03o}, expected 600; preserving it without signaling",
            contents.mode
        );
    }

    let Some(observed) = read_process_identity(record.pid)? else {
        remove_pid_record_if_unchanged(&path, &contents.bytes)?;
        eprintln!("removed stale pid record for dead pid {}", record.pid);
        return Ok(());
    };
    validate_pid_identity(&record, &observed)
        .with_context(|| format!("refusing to signal pid {}", record.pid))?;

    // SAFETY: kill is a simple signal send; we send SIGTERM for a graceful stop.
    let rc = unsafe { libc::kill(record.pid, libc::SIGTERM) };
    if rc != 0 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::ESRCH) {
            return Err(error).with_context(|| format!("send SIGTERM to pid {}", record.pid));
        }
    }
    eprintln!("sent SIGTERM to verified pid {}", record.pid);

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(STOP_WAIT_SECS);
    loop {
        match read_process_identity(record.pid)? {
            None => {
                remove_pid_record_if_unchanged(&path, &contents.bytes)?;
                return Ok(());
            }
            Some(current) if current != record.identity => {
                // The recorded process exited and the kernel reused its pid. Do
                // not touch the replacement; only clear our now-stale record.
                remove_pid_record_if_unchanged(&path, &contents.bytes)?;
                return Ok(());
            }
            Some(_) if std::time::Instant::now() >= deadline => {
                anyhow::bail!(
                    "pid {} did not exit within {STOP_WAIT_SECS}s; preserving pid record",
                    record.pid
                );
            }
            Some(_) => std::thread::sleep(std::time::Duration::from_millis(100)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        atomic_replace_private, current_euid, endpoint_is_loopback, gen_secret, http_authority,
        load_or_make_secret, persist_generated_secret, read_process_identity, resolve_managed_runner,
        socket_host, validate_pid_identity, runner_management_pending, Config, PidRecord,
        ProcessIdentity, SECRET_FILE,
    };

    fn test_config() -> Config {
        Config {
            host: "127.0.0.1".to_owned(),
            port: 44321,
            password: None,
            secret: None,
            session_ttl_secs: 28_800,
            state_dir: None,
            owner_lease_secs: 300,
            agent_token: None,
            device_udid: None,
            base_path: String::new(),
        }
    }

    #[test]
    fn managed_runner_endpoint_must_be_loopback() {
        assert!(endpoint_is_loopback("http://127.0.0.1:8100"));
        assert!(endpoint_is_loopback("http://localhost:9100"));
        assert!(endpoint_is_loopback("http://[::1]:8100"));
        assert!(!endpoint_is_loopback("http://192.168.1.20:8100"));
        assert!(!endpoint_is_loopback("https://runner.example.com"));
        assert!(!endpoint_is_loopback("ftp://127.0.0.1:8100"));
        assert!(!endpoint_is_loopback("http://127.0.0.1"));
        assert!(!endpoint_is_loopback("http://user@127.0.0.1:8100"));
        assert!(!endpoint_is_loopback("http://127.0.0.1:8100/?mode=test"));
        assert!(!endpoint_is_loopback("http://127.0.0.1:8100/#fragment"));
        assert!(!endpoint_is_loopback("not a url"));
    }

    #[test]
    fn ipv6_hosts_use_socket_and_url_forms_consistently() {
        assert_eq!(socket_host("::"), "::");
        assert_eq!(socket_host("[::1]"), "::1");
        assert_eq!(http_authority("::", 44321), "[::]:44321");
        assert_eq!(http_authority("[::1]", 44321), "[::1]:44321");
        assert_eq!(
            http_authority("control.example.test", 44321),
            "control.example.test:44321"
        );
        assert_eq!(http_authority("127.0.0.1", 44321), "127.0.0.1:44321");
    }

    #[test]
    fn managed_runner_requires_both_loopback_relays_and_a_target() {
        let udid = Some("00008110-001234567890001E");
        assert!(resolve_managed_runner(true, udid, None).unwrap());
        assert!(!resolve_managed_runner(true, None, None).unwrap());
        assert!(!resolve_managed_runner(true, udid, Some(false)).unwrap());
        assert!(resolve_managed_runner(false, udid, Some(true)).is_err());
        assert!(!resolve_managed_runner(true, None, Some(true)).unwrap());

        assert!(runner_management_pending(true, None, None));
        assert!(runner_management_pending(true, None, Some(true)));
        assert!(!runner_management_pending(true, None, Some(false)));
        assert!(!runner_management_pending(false, None, Some(true)));
    }

    #[test]
    fn generated_session_secrets_are_csprng_sized_and_not_fixed() {
        let first = gen_secret().unwrap();
        let second = gen_secret().unwrap();
        assert_eq!(first.len(), 32);
        assert_eq!(second.len(), 32);
        assert_ne!(first, second);
    }

    #[test]
    fn generated_session_secret_persists_and_is_reused() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::TempDir::new().unwrap();
        let state = tempfile::TempDir::new().unwrap();
        let cfg = test_config();
        let first = load_or_make_secret(dir.path(), state.path(), &cfg).unwrap();
        let second = load_or_make_secret(dir.path(), state.path(), &cfg).unwrap();

        assert_eq!(first.len(), 32);
        assert_eq!(first, second);
        let mode = std::fs::metadata(state.path().join("auth").join(SECRET_FILE))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn session_secret_migrates_without_unpairing_and_survives_runtime_cleanup() {
        let runtime = tempfile::TempDir::new().unwrap();
        let state = tempfile::TempDir::new().unwrap();
        let original = vec![0x51; 32];
        server::runtime_dir::write_secret(runtime.path(), SECRET_FILE, &original).unwrap();
        let cookie = core::auth::make_token(&original, 28_800, 1_000);
        let device_key = server::pairing::device_key(&original, Some("synthetic-password"));
        let device = core::auth::make_token(&device_key, 180 * 86_400, 1_000);
        let migrated = load_or_make_secret(runtime.path(), state.path(), &test_config()).unwrap();
        assert_eq!(migrated, original);
        runtime.close().unwrap();
        let another_runtime = tempfile::TempDir::new().unwrap();
        server::runtime_dir::write_secret(another_runtime.path(), SECRET_FILE, &[0x71;32]).unwrap();
        let restarted = load_or_make_secret(another_runtime.path(), state.path(), &test_config()).unwrap();
        assert_eq!(restarted, original);
        assert!(core::auth::check_token(&restarted, &cookie, 2_000));
        let renewed_key = server::pairing::device_key(&restarted, Some("synthetic-password"));
        assert!(core::auth::check_token(&renewed_key, &device, 2_000));
    }

    #[test]
    fn session_secret_refuses_corrupt_state_and_honors_explicit_configuration() {
        let runtime = tempfile::TempDir::new().unwrap();
        let state = tempfile::TempDir::new().unwrap();
        let auth = server::runtime_dir::persistent_auth_dir(state.path()).unwrap();
        server::runtime_dir::write_secret(&auth, SECRET_FILE, b"partial").unwrap();
        assert!(load_or_make_secret(runtime.path(), state.path(), &test_config()).is_err());
        assert_eq!(std::fs::read(auth.join(SECRET_FILE)).unwrap(), b"partial");
        let mut cfg = test_config();
        cfg.secret = Some("explicit-synthetic-key".into());
        assert_eq!(load_or_make_secret(runtime.path(), state.path(), &cfg).unwrap(),
                   b"explicit-synthetic-key");
    }

    #[test]
    fn session_secret_is_separate_for_each_instance() {
        let runtime_a = tempfile::TempDir::new().unwrap();
        let runtime_b = tempfile::TempDir::new().unwrap();
        let state_a = tempfile::TempDir::new().unwrap();
        let state_b = tempfile::TempDir::new().unwrap();
        let a = load_or_make_secret(runtime_a.path(), state_a.path(), &test_config()).unwrap();
        let b = load_or_make_secret(runtime_b.path(), state_b.path(), &test_config()).unwrap();
        assert_ne!(a, b);
    }

    #[test]
    fn secret_create_race_reads_the_winner() {
        use std::io::Write as _;
        use std::os::unix::fs::OpenOptionsExt as _;

        let dir = tempfile::TempDir::new().unwrap();
        let winner = vec![0x5a; 32];
        let path = dir.path().join(SECRET_FILE);
        let peer_winner = winner.clone();
        let (created_tx, created_rx) = std::sync::mpsc::sync_channel(0);
        let peer = std::thread::spawn(move || {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path)
                .unwrap();
            file.write_all(&peer_winner[..8]).unwrap();
            file.sync_all().unwrap();
            created_tx.send(()).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(30));
            file.write_all(&peer_winner[8..]).unwrap();
            file.sync_all().unwrap();
        });
        created_rx.recv().unwrap();

        let result = persist_generated_secret(dir.path(), gen_secret().unwrap()).unwrap();
        peer.join().unwrap();
        assert_eq!(result, winner);
    }

    fn sample_pid_record() -> PidRecord {
        PidRecord {
            version: 1,
            pid: 4242,
            identity: ProcessIdentity {
                euid: current_euid(),
                started_at: "Tue Jul 28 12:00:00 2026".to_owned(),
                executable: "/usr/local/bin/iphone-use".to_owned(),
                argv: "/usr/local/bin/iphone-use serve".to_owned(),
            },
        }
    }

    #[test]
    fn pid_reuse_start_time_mismatch_is_rejected() {
        let record = sample_pid_record();
        let mut reused = record.identity.clone();
        reused.started_at = "Tue Jul 28 12:00:01 2026".to_owned();
        assert!(validate_pid_identity(&record, &reused).is_err());
    }

    #[test]
    fn pid_command_mismatch_is_rejected() {
        let record = sample_pid_record();
        let mut other = record.identity.clone();
        other.argv = "/usr/bin/unrelated-process --serve".to_owned();
        assert!(validate_pid_identity(&record, &other).is_err());
    }

    #[test]
    fn ps_identity_snapshot_captures_current_process() {
        let identity = read_process_identity(std::process::id() as i32)
            .unwrap()
            .expect("current process must be visible to /bin/ps");
        assert_eq!(identity.euid, current_euid());
        assert!(!identity.started_at.is_empty());
        assert!(!identity.executable.is_empty());
        assert!(!identity.argv.is_empty());
    }

    #[test]
    fn atomic_pid_record_is_private() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("daemon.pid");
        atomic_replace_private(&path, b"{\"version\":1}\n").unwrap();
        let mode = std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
}

#[cfg(test)]
mod take_instance_tests {
    use super::take_instance;

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn instance_is_found_anywhere_in_the_passthrough() {
        let (instance, rest) =
            take_instance(None, strings(&["suite.yaml", "--instance", "i13", "--json"]));
        assert_eq!(instance.as_deref(), Some("i13"));
        assert_eq!(rest, strings(&["suite.yaml", "--json"]));

        let (instance, rest) = take_instance(None, strings(&["--instance=i13", "suite.yaml"]));
        assert_eq!(instance.as_deref(), Some("i13"));
        assert_eq!(rest, strings(&["suite.yaml"]));

        let (instance, rest) = take_instance(Some("a".into()), strings(&["list"]));
        assert_eq!(instance.as_deref(), Some("a"));
        assert_eq!(rest, strings(&["list"]));
    }
}

/// Lift `--instance <name>` / `--instance=<name>` out of `setup`'s trailing
/// arguments. Two different names are refused rather than guessed.
fn split_instance_arg(
    instance: Option<String>,
    args: Vec<String>,
) -> Result<(Option<String>, Vec<String>), String> {
    let mut found = instance;
    let mut rest = Vec::with_capacity(args.len());
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        let name = if arg == "--instance" {
            iter.next().ok_or("--instance needs a name")?
        } else if let Some(value) = arg.strip_prefix("--instance=") {
            value.to_string()
        } else {
            rest.push(arg);
            continue;
        };
        if found.as_deref().is_some_and(|prev| prev != name) {
            return Err(format!("two different --instance values: {} and {name}", found.unwrap_or_default()));
        }
        found = Some(name);
    }
    Ok((found, rest))
}

#[cfg(test)]
mod split_instance_tests {
    use super::split_instance_arg;

    fn v(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn instance_after_subcommand_is_honoured() {
        let (instance, args) = split_instance_arg(None, v(&["pause", "--instance", "i13"])).unwrap();
        assert_eq!(instance.as_deref(), Some("i13"));
        assert_eq!(args, v(&["pause"]));
        let (instance, args) = split_instance_arg(None, v(&["resume", "--instance=i13"])).unwrap();
        assert_eq!(instance.as_deref(), Some("i13"));
        assert_eq!(args, v(&["resume"]));
    }

    #[test]
    fn conflicting_or_missing_names_are_refused() {
        assert!(split_instance_arg(Some("a".into()), v(&["pause", "--instance", "b"])).is_err());
        assert!(split_instance_arg(None, v(&["pause", "--instance"])).is_err());
        let (instance, _) = split_instance_arg(Some("a".into()), v(&["pause", "--instance", "a"])).unwrap();
        assert_eq!(instance.as_deref(), Some("a"));
    }
}
