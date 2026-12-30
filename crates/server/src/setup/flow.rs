//! `setup`: bring the device runner up on the phone, relay it to loopback,
//! point the daemon at it, and — under launchd (`IPU_RUNNER_KEEPALIVE=1`) — hold
//! while it stays healthy, exiting so launchd rebuilds it when it does not.
//!
//! Stage for stage, message for message, what `setup-runner.sh` did: the daemon
//! and the web client read the same status phases and blockers, and
//! `runner-agent.log` reads the same.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::checks::{self, Signing};
use super::ctx::{valid_port, Ctx, RUNNER_APP_NAME, XCODE_APP_STORE_URL};
use super::icon;
use super::installed;
use super::launchd;
use super::legacy_ios;
use super::owner;
use super::pid::{self, Legacy, Role};
use super::proc::{self, XcconfigEnv};
use super::retry::{self, Kind};
use super::runner;
use super::runner_files;
use super::status;
use super::sys;
use super::term::{die, info, ok, warn, Exit, Step, BOLD, RST};
use super::usbdiag;

const RUNNER_DEVICE_PORT: u16 = 8100;
const MJPEG_DEVICE_PORT: u16 = 9100;
/// The foreground has already built the product. Allow the supervisor's
/// first device launch and relay/product checks, including a cold Wi-Fi start.
const SUPERVISOR_START_WINDOW: Duration = Duration::from_secs(15 * 60);
pub(crate) const SUPERVISOR_GENERATION_ENV: &str = "IPU_RUNNER_SUPERVISOR_GENERATION";
/// How long a launch keeps retrying, in place, while a previous runner still
/// holds the runner port on the phone (#265) …
const PORT_IN_USE_WINDOW: Duration = Duration::from_secs(60);
/// … and how long it waits between those attempts.
const PORT_IN_USE_RETRY: Duration = Duration::from_secs(3);
/// Published as `not_connected`; the daemon's hint says the same.
const STORAGE_FULL_MESSAGE: &str = "the iPhone is out of storage, so the device runner app cannot be installed on it";
const NOT_CONNECTED_MESSAGE: &str = "the iPhone isn't connected to this Mac — plug it in over USB (or join the same Wi-Fi) and unlock it";
const AUTOMATION_MODE_HINT: &str = "check Settings › Developer › Enable UI Automation on the unlocked iPhone and handle any passcode or Allow prompt if it appears; if already authorized, inspect the CoreDevice connection and runner log";

/// How often [`Setup::wait_for_developer_services`] re-checks the mount.
const DDI_POLL: Duration = Duration::from_secs(1);
/// … whether the phone is still attached at all.
const DDI_PRESENCE_EVERY: Duration = Duration::from_secs(20);
/// … repeats its interactive "still waiting" prompt.
const DDI_REMIND_EVERY: Duration = Duration::from_secs(32);
/// … gives up on a phone that never mounts the disk image.
const DDI_GIVE_UP: Duration = Duration::from_secs(180);

/// The state of one setup run that cleanup needs.
pub struct Setup {
    pub ctx: Ctx,
    run: Option<status::Run>,
    signing: Option<Signing>,
    legacy: Legacy,
    xcconfig: XcconfigEnv,
    failure_kind: Kind,
    keepalive_attempt_active: bool,
    lock_retry: bool,
    build_blocker: String,
    started_runner: bool,
    started_control: bool,
    started_mjpeg: bool,
    daemon: DaemonTx,
    /// Set once the runner/relays are verified and supervision is in place.
    pub handoff_complete: bool,
    repair_attempted: bool,
    build_locked: bool,
    validation_error: String,
    warned_link_drop: bool,
    /// The last launch failed only because a previous runner still holds the
    /// runner port on the phone (#265).
    runner_port_in_use: bool,
    sup: SupervisorTx,
    self_install: SelfInstallTx,
    /// Where the runner serves (for restarting only the relays).
    phone_url: String,
    /// The runner's Home Screen icon source, when one is injected.
    icon_source: Option<PathBuf>,
    runner_files: bool,
    /// Readiness came straight over USB (no LAN address known yet).
    from_probe: bool,
    /// The target is off USB and this run reaches it through CoreDevice's
    /// encrypted Wi-Fi tunnel (`IPU_RUNNER_TRANSPORT=auto`).
    over_tunnel: bool,
    /// Checks running beside a cold Wi-Fi launch (see `wifi_eager`).
    eager: Option<super::wifi_eager::Checks>,
    /// The installation receipt an eager launch consumed.
    receipt: Option<String>,
    /// The eager launch was stopped because the phone is locked.
    locked_before_start: bool,
    interactive_lock: Option<InteractiveLock>,
    /// Set when the phone takes the legacy (iOS 15/16) path.
    legacy_ios: Option<LegacyRun>,
    /// The on-phone daemon library linked into the runner (see `embed`).
    embed: Option<super::embed::EmbedLib>,
    /// `setup-native prebuild`: build and record the product, never touch
    /// the phone, the daemon, the supervisor or the status file.
    prebuild_only: bool,
    /// This run builds only because an upgrade changed the product
    /// ([`runner::upgrade_rebuild`]).
    upgrade_rebuild: bool,
    /// The control relay reaches the phone through CoreDevice's Wi-Fi
    /// tunnel, not usbmuxd (only for what the log calls it).
    relay_over_tunnel: bool,
    supervisor_generation: Option<String>,
    runner_log_mark: u64,
    // Held through commit/rollback cleanup; children do not inherit it.
    _interactive_guard: Option<super::coordination::Guard>,
}

/// A phone on the legacy (iOS 15/16) path: see `legacy_ios`.
#[derive(Debug, Clone, Default)]
struct LegacyRun {
    ios: String,
    /// The `iphone-use-legacy-launch` binary.
    launcher: PathBuf,
    /// The LAN address this run starts the runner over; `None` = USB.
    host: Option<String>,
    lan_ip: Option<String>,
    wifi_mac: Option<String>,
    wifi_ready: bool,
    /// The runner proved it refuses unsigned requests (see
    /// [`runner_enforces_auth`]): its LAN port is then safe to relay to.
    auth_enforced: bool,
}

/// The interactive lock wait's notice schedule.
struct InteractiveLock {
    started: u64,
    notice_at: u64,
    attempt: u32,
}

#[derive(Default)]
struct DaemonTx {
    active: bool,
    touched: bool,
    was_loaded: bool,
    was_disabled: bool,
    rollback: PathBuf,
    staged: Option<PathBuf>,
}

impl Setup {
    pub fn new(ctx: Ctx) -> Setup {
        let legacy = Legacy::new(&ctx, &ctx.team_id, &ctx.bundle_id);
        let rollback = ctx
            .state_dir()
            .join(format!("daemon.rollback.{}.plist", std::process::id()));
        Setup {
            ctx,
            run: None,
            signing: None,
            legacy,
            xcconfig: XcconfigEnv::default(),
            failure_kind: Kind::Generic,
            keepalive_attempt_active: false,
            lock_retry: false,
            build_blocker: String::new(),
            started_runner: false,
            started_control: false,
            started_mjpeg: false,
            daemon: DaemonTx {
                rollback,
                ..DaemonTx::default()
            },
            handoff_complete: false,
            repair_attempted: false,
            build_locked: false,
            validation_error: String::new(),
            warned_link_drop: false,
            runner_port_in_use: false,
            sup: SupervisorTx::default(),
            self_install: SelfInstallTx::default(),
            phone_url: String::new(),
            icon_source: None,
            runner_files: false,
            from_probe: false,
            over_tunnel: false,
            eager: None,
            receipt: None,
            locked_before_start: false,
            interactive_lock: None,
            legacy_ios: None,
            embed: None,
            prebuild_only: false,
            upgrade_rebuild: false,
            relay_over_tunnel: false,
            supervisor_generation: None,
            runner_log_mark: 0,
            _interactive_guard: None,
        }
    }

    /// `_setstatus`.
    pub fn phase(&self, phase: &str, blocked: &str, message: &str) {
        if let Some(run) = &self.run {
            run.phase(phase, blocked, message);
        }
    }

    fn rel(&self, name: &str) -> PathBuf {
        self.ctx.state_dir().join(name)
    }

    // ── entry ───────────────────────────────────────────────────────────────

    /// The whole run, cleanup included. Returns the exit code.
    pub fn run_keepalive(mut self) -> i32 {
        proc::install_signal_handlers();
        // Relaunched by KeepAlive before the daemon released a parked phone.
        if crate::phone_exit::parked(self.ctx.state_dir()) {
            let code = match self.wait_parked::<()>() {
                Ok(()) => 0,
                Err(Exit(code)) => code,
            };
            return self.cleanup(code);
        }
        if let Err(Exit(code)) = self.wait_for_retry() {
            return self.cleanup(code);
        }
        self.keepalive_attempt_active = true;
        if let Err(code) = self.begin_status() {
            return self.cleanup(code);
        }
        let code = match self.body().and_then(|()| self.hold()) {
            Ok(()) => 0,
            Err(Exit(code)) => code,
        };
        self.cleanup(code)
    }

    pub fn begin_status(&mut self) -> Result<(), i32> {
        let _ = std::fs::create_dir_all(self.ctx.state_dir());
        {
            use std::os::unix::fs::PermissionsExt as _;
            let _ = std::fs::set_permissions(
                self.ctx.state_dir(),
                std::fs::Permissions::from_mode(0o700),
            );
        }
        let generation = self
            .ctx
            .keepalive
            .then(|| std::env::var(SUPERVISOR_GENERATION_ENV).ok())
            .flatten();
        match status::Run::begin_for_supervisor(&self.ctx.status_file, generation.as_deref()) {
            Ok(run) => {
                self.run = Some(run);
                Ok(())
            }
            Err(error) => {
                super::term::die_line(&format!(
                    "could not initialize the setup status owner: {error}"
                ));
                Err(1)
            }
        }
    }

    fn wait_for_retry(&mut self) -> Step {
        let state = match retry::read(&self.ctx.retry_state) {
            Ok(state) => state,
            Err(()) => {
                warn(&format!(
                    "ignoring invalid KeepAlive retry state: {}",
                    self.ctx.retry_state.display()
                ));
                return Ok(());
            }
        };
        let Some(state) = state else {
            return Ok(());
        };
        if state.kind == Kind::Locked {
            self.lock_retry = true;
        }
        let now = retry::now();
        if state.next_at > now {
            let wait = state.next_at - now;
            if state.kind != Kind::Locked {
                info(&format!(
                    "KeepAlive retry backoff: waiting {wait}s before the next rebuild"
                ));
            }
            if state.kind == Kind::LegacyUnreachable {
                while retry::now() < state.next_at {
                    if checks::transport(&self.ctx.udid) == checks::Transport::Usb
                        || legacy_reachable_over_wifi(&self.ctx)
                    {
                        info("the iOS 15/16 iPhone is reachable again; retrying");
                        break;
                    }
                    let left = state.next_at.saturating_sub(retry::now()).clamp(1, 5);
                    proc::sleep(Duration::from_secs(left))?;
                }
                return Ok(());
            }
            if state.kind == Kind::WifiAutomation {
                // Only USB clears a Wi-Fi refusal: stop waiting the moment
                // the phone is plugged in, checking usbmuxd every few seconds.
                while retry::now() < state.next_at {
                    if checks::transport(&self.ctx.udid) == checks::Transport::Usb {
                        info("the iPhone is now on USB; retrying the device runner");
                        break;
                    }
                    let left = state.next_at.saturating_sub(retry::now()).clamp(1, 5);
                    proc::sleep(Duration::from_secs(left))?;
                }
                return Ok(());
            }
            proc::sleep(Duration::from_secs(wait))?;
        }
        Ok(())
    }

    // ── cleanup (the script's EXIT trap) ────────────────────────────────────

    pub fn cleanup(mut self, status: i32) -> i32 {
        let mut failed = false;
        if status != 0 {
            if self.started_mjpeg
                && !pid::stop(
                    &self.ctx,
                    &self.ctx.mjpeg_relay_pid_file,
                    &self.legacy.mjpeg,
                    Role::Mjpeg,
                )
            {
                failed = true;
            }
            if self.started_control
                && !pid::stop(
                    &self.ctx,
                    &self.ctx.relay_pid_file,
                    &self.legacy.relay,
                    Role::Relay,
                )
            {
                failed = true;
            }
            if self.started_runner
                && !pid::stop(
                    &self.ctx,
                    &self.ctx.runner_pid_file,
                    &self.legacy.runner,
                    Role::Runner,
                )
            {
                failed = true;
            }
        }
        if !self.rollback_interactive(status) {
            failed = true;
        }
        if status != 0 && self.daemon.active && !self.daemon.touched {
            // Nothing was changed, so nothing is restored. Reloading anyway
            // killed the daemon that had just asked for the stop.
            let _ = std::fs::remove_file(&self.daemon.rollback);
        } else if status != 0 && self.daemon.active && !self.restore_daemon() {
            failed = true;
        }
        if let Some(staged) = self.daemon.staged.take() {
            let _ = std::fs::remove_file(staged);
        }
        if status != 0 && status != 130 && self.ctx.keepalive && self.keepalive_attempt_active {
            self.keepalive_attempt_active = false;
            if !self.record_failure() {
                failed = true;
            }
        }
        let code = if failed { 1 } else { status };
        if let Some(run) = self.run.take() {
            run.finish(code);
        }
        code
    }

    fn record_failure(&self) -> bool {
        match retry::record_failure(&self.ctx.retry_state, self.failure_kind) {
            Ok((attempt, delay, previous)) => {
                if self.failure_kind == Kind::Locked {
                    self.phase(
                        "lock-backoff",
                        "locked",
                        &format!(
                            "lock screen blocked the device runner; next quiet retry in {delay}s"
                        ),
                    );
                    if previous != Some(Kind::Locked) {
                        warn("iPhone lock screen blocked the device runner; retrying quietly every 5s to 1min until it is unlocked");
                    }
                } else if self.failure_kind == Kind::Automation {
                    if previous != Some(Kind::Automation) {
                        warn("the iPhone has not allowed UI automation; retrying quietly every 5s to 1min until it does");
                    }
                } else if self.failure_kind == Kind::WifiAutomation {
                    if previous != Some(Kind::WifiAutomation) {
                        warn("the iPhone refused UI automation over Wi-Fi; waiting 15 min between attempts, or until it is plugged in over USB");
                    }
                } else if self.failure_kind == Kind::NotConnected {
                    self.phase("waiting", "not_connected", NOT_CONNECTED_MESSAGE);
                    if previous != Some(Kind::NotConnected) {
                        warn("the iPhone is not connected to this Mac; waiting for it without rebuilding anything");
                    }
                } else if self.failure_kind == Kind::IosTooOld {
                    if previous != Some(Kind::IosTooOld) {
                        warn("the iPhone's iOS is too old for the selected Xcode; checking again every 15 min (update the iPhone or select an older Xcode with --xcode)");
                    }
                } else if self.failure_kind == Kind::LegacyUnreachable {
                    if previous != Some(Kind::LegacyUnreachable) {
                        warn("the iOS 15/16 iPhone is neither on USB nor reachable over Wi-Fi; retrying as soon as it is");
                    }
                } else if self.failure_kind == Kind::NeedsReboot {
                    if previous != Some(Kind::NeedsReboot) {
                        warn("the iPhone's developer services need a restart of the iPhone; checking again every few minutes");
                    }
                } else if self.failure_kind == Kind::StorageFull {
                    if previous != Some(Kind::StorageFull) {
                        warn("the iPhone has no room to install the device runner; checking again every few minutes (free space on the iPhone)");
                    }
                } else if self.failure_kind == Kind::PortInUse {
                    warn(&format!(
                        "a previous device runner still holds port {RUNNER_DEVICE_PORT} on the phone; next retry in {delay}s (failure {attempt})"
                    ));
                } else if self.failure_kind == Kind::Owned {
                    warn(&format!(
                        "another session holds the phone; checking its lease again in {delay}s"
                    ));
                } else {
                    warn(&format!(
                        "KeepAlive rebuild failed; next retry in {delay}s (failure {attempt})"
                    ));
                }
                true
            }
            Err(_) => false,
        }
    }

    fn restore_daemon(&self) -> bool {
        let ctx = &self.ctx;
        let label = ctx.instance.daemon_label.clone();
        warn("setup failed — restoring the prior daemon configuration and loaded state");
        let mut ok_all = true;
        launchd::bootout(ctx, &label);
        if !launchd::wait_gone(ctx, &label) {
            ok_all = false;
            warn("new daemon job did not fully stop during rollback");
        }
        if !restore_backup(&self.daemon.rollback, &ctx.daemon_plist, 0o600) {
            ok_all = false;
            warn(&format!(
                "could not restore the prior daemon plist; rescue backup retained at:\n   {}",
                self.daemon.rollback.display()
            ));
        }
        if self.daemon.was_loaded {
            if ok_all && plist_lints(&ctx.daemon_plist) {
                launchd::enable(ctx, &label);
                if !launchd::bootstrap(ctx, &ctx.daemon_plist) || !launchd::loaded(ctx, &label) {
                    ok_all = false;
                    warn("prior daemon plist was restored, but its loaded state was not");
                }
            } else {
                ok_all = false;
            }
        }
        if !launchd::restore_policy(ctx, &label, self.daemon.was_disabled) {
            ok_all = false;
        }
        if ok_all {
            let _ = std::fs::remove_file(&self.daemon.rollback);
        } else if self.daemon.rollback.is_file() {
            warn(&format!(
                "daemon rescue backup retained at: {}",
                self.daemon.rollback.display()
            ));
        }
        ok_all
    }

    /// `_prepare_locked_retry` + `exit 1`.
    fn locked_retry<T>(&mut self) -> Step<T> {
        self.failure_kind = Kind::Locked;
        pid::stop(
            &self.ctx,
            &self.ctx.mjpeg_relay_pid_file,
            &self.legacy.mjpeg,
            Role::Mjpeg,
        );
        pid::stop(
            &self.ctx,
            &self.ctx.relay_pid_file,
            &self.legacy.relay,
            Role::Relay,
        );
        pid::stop(
            &self.ctx,
            &self.ctx.runner_pid_file,
            &self.legacy.runner,
            Role::Runner,
        );
        Err(Exit(1))
    }

    /// The person at the phone ended the session (see [`crate::phone_exit`]):
    /// stop everything, disable this label so no login or KeepAlive round
    /// starts it again, and wait for the daemon to release the phone.
    fn park_on_phone<T>(&self, reason: crate::phone_exit::Reason) -> Step<T> {
        let persisted = crate::phone_exit::park(self.ctx.state_dir(), reason);
        launchd::disable(&self.ctx, &self.ctx.instance.runner_label);
        for (file, legacy, role) in [
            (&self.ctx.mjpeg_relay_pid_file, &self.legacy.mjpeg, Role::Mjpeg),
            (&self.ctx.relay_pid_file, &self.legacy.relay, Role::Relay),
            (&self.ctx.runner_pid_file, &self.legacy.runner, Role::Runner),
        ] {
            pid::stop(&self.ctx, file, legacy, role);
        }
        if let Err(error) = retry::reset(&self.ctx.retry_state) {
            warn(&error);
        }
        if let Err(error) = persisted {
            warn(&format!("could not persist phone exit; supervisor disabled and processes stopped: {error}"));
            self.phase("park-fail", "state_write_failed", "could not persist phone exit; run resume explicitly after repairing state storage");
            return Err(Exit(1));
        }
        let message = match reason {
            crate::phone_exit::Reason::Exited => {
                "the device runner was ended on the iPhone; it stays off until the next agent or web request"
            }
            crate::phone_exit::Reason::SessionInvalidated => {
                "the XCTest connection was invalidated; operator intent is unknown, so the runner stays off until an explicit agent or web request"
            }
            crate::phone_exit::Reason::Crashed => {
                "iOS ended the device runner's test process (a crash or watchdog kill), not the person; it stays off until the next agent or web request"
            }
            crate::phone_exit::Reason::PasscodeCanceled => {
                "the passcode prompt was cancelled on the iPhone; the phone stays with its holder until someone takes it back (web 「交给 agent」 or iphone-use resume)"
            }
        };
        warn(message);
        self.phase("parked", "", message);
        self.wait_parked()
    }

    /// Hold without touching the phone while [`crate::phone_exit::PARKED_FILE`]
    /// stands. The daemon boots this job out; if the marker goes first (a
    /// resume), exit so KeepAlive starts a fresh round.
    fn wait_parked<T>(&self) -> Step<T> {
        while crate::phone_exit::parked(self.ctx.state_dir()) {
            proc::sleep(Duration::from_secs(5))?;
        }
        Err(Exit(0))
    }

    // ── the setup body ──────────────────────────────────────────────────────

    pub fn body(&mut self) -> Step {
        if let Some(message) = self.ctx.missing_daemon_recovery() {
            return die(message);
        }
        let begin = Instant::now();
        self.prerequisites()?;
        self.resolve_device()?;
        let resolved = Instant::now();
        let source_hash = self.runner_source()?;
        self.embed = self.embed_library()?;
        let (deployment_override, sdk) = self.xcconfig()?;
        self.destination_fallback()?;
        self.legacy = Legacy::new(&self.ctx, &self.ctx.team_id, &self.ctx.bundle_id);
        // An eager launch runs these checks beside xcodebuild instead.
        if self.eager.is_none() {
            self.device_gates()?;
        }
        self.phase(
            "building",
            &self.build_blocker.clone(),
            "building + launching the device runner",
        );
        info("Building + launching the device runner on the phone (the first build takes a minute or two)");
        // Replacing a live runner takes the phone from whoever drives it.
        // Recovering a dead one is fine: nobody can be using it.
        let replacing = pid::validate(
            &self.ctx,
            &self.ctx.runner_pid_file,
            &self.legacy.runner,
            Role::Runner,
            false,
        )
        .is_some();
        // A last round that failed on the runner port means a runner may
        // still live on the phone; ending it (below) takes the phone too.
        let port_failed_last = self.legacy_ios.is_none()
            && retry::read(&self.ctx.retry_state)
                .ok()
                .flatten()
                .is_some_and(|state| state.kind == Kind::PortInUse);
        if !owner::overridden(&self.ctx) && (replacing || port_failed_last) {
            if let Some(lease) =
                owner::foreign(owner::current(&self.ctx), owner::caller().as_deref())
            {
                self.failure_kind = Kind::Owned;
                self.phase(
                    "building",
                    "",
                    &format!(
                        "the phone is in use by session {}; not replacing its live runner",
                        lease.owner
                    ),
                );
                return die(owner::refusal(&lease, &self.ctx));
            }
        }
        if !pid::stop(
            &self.ctx,
            &self.ctx.runner_pid_file,
            &self.legacy.runner,
            Role::Runner,
        ) {
            return die("the prior runner PID record does not safely identify a process; refusing to kill anything");
        }
        // Stopping xcodebuild does not always end the runner on the phone,
        // and one still there keeps the new runner off its port (#265). End
        // it now when this run replaced a live runner, or when the last round
        // already failed on that port.
        if self.legacy_ios.is_none() && (replacing || port_failed_last) {
            super::commands::end_device_runner(&self.ctx);
        }
        let _ = std::fs::write(&self.ctx.run_log, b"");
        self.runner_log_mark = runner::log_len(&self.ctx.run_log);
        let xcodebuild = PathBuf::from(sys::stdout_of("xcrun", &["--find", "xcodebuild"]));
        if xcodebuild.as_os_str().is_empty() || !sys::is_executable(&xcodebuild) {
            return die("could not resolve the selected Xcode's xcodebuild executable");
        }
        let xcode_version =
            checks::xcode_version_cached(self.ctx.state_dir(), &xcodebuild.to_string_lossy());
        self.icon_source = icon::source(&self.ctx);
        let key = self.product_key(
            &source_hash,
            &xcode_version,
            sdk.as_deref(),
            &deployment_override,
        );
        if self.eager.is_some() && runner::recorded_key(&self.ctx).as_deref() != Some(key.as_str()) {
            self.settle_eager("this run builds the device runner")?;
        }
        let prepared = Instant::now();
        let (products, xctestrun, from_cache) = self.product(&xcodebuild, &key)?;
        if self.over_tunnel {
            info(&format!(
                "Wi-Fi startup ms: prerequisites_and_connection={} device_preparation={} local_product={} cache_hit={from_cache}",
                (resolved - begin).as_millis(), (prepared - resolved).as_millis(), prepared.elapsed().as_millis()
            ));
        }
        if !self.ctx.keepalive {
            // The foreground prepares the exact product; only launchd starts
            // it on the phone. A successful setup must not need a second
            // automation session just to establish supervision.
            let target_url = format!("http://127.0.0.1:{}", self.ctx.runner_port);
            // Install the selected target/settings before configuring the
            // daemon: recovery may start this label as soon as it is loaded.
            if !self.stage_supervisor() {
                return die("could not stage the runner supervisor for the prebuilt product");
            }
            retry::reset(&self.ctx.retry_state).map_err(|error| {
                super::term::die_line(&error);
                Exit(1)
            })?;
            let daemon = self.configure_daemon(&target_url)?;
            self.handoff(&target_url, &key)?;
            self.verify_product(&daemon)?;
            self.commit_setup();
            let address = runner::server_url(&self.ctx.run_log)
                .unwrap_or_else(|| format!("device port {RUNNER_DEVICE_PORT}"));
            self.summary(&address, &target_url, &daemon, &source_hash);
            return Ok(());
        }
        let reuse_wifi = self.over_tunnel && self.legacy_ios.is_none() && wifi_reuse_enabled();
        let app = products.join(RUNNER_APP_NAME);
        let installed_plan = if reuse_wifi && from_cache {
            if self.eager.is_some() {
                self.receipt = installed::receipt(self.ctx.state_dir());
            }
            installed::take_plan(self.ctx.state_dir(), &app, &key, &xctestrun)
        } else {
            None
        };
        if installed_plan.is_none() {
            self.receipt = None;
            self.settle_eager("the device runner has to be installed")?;
        }
        let url = if self.legacy_ios.is_some() {
            self.legacy_launch(&products, &key)?
        } else {
            self.launch_when_port_free(&xcodebuild, &xctestrun, from_cache, installed_plan.as_deref())?
        };
        let serving = Instant::now();
        self.phone_url = url.clone();
        let mut target_url = self.relays(&url)?;
        if self.legacy_ios.is_some() {
            target_url = self.legacy_wifi(&url, &target_url)?;
        }
        let daemon = self.configure_daemon(&target_url)?;
        self.verify_supervision(&target_url)?;
        self.verify_product(&daemon)?;
        if self.over_tunnel {
            info(&format!("Wi-Fi startup ms: relay_and_supervision={} setup_total={}",
                serving.elapsed().as_millis(), begin.elapsed().as_millis()));
        }
        if reuse_wifi && installed::remember(self.ctx.state_dir(), &app, &key, &self.ctx.run_log).is_some() {
            info("Recorded the verified Runner installation for the next Wi-Fi launch");
        }
        if let Err(error) = retry::reset(&self.ctx.retry_state) {
            warn(&error);
            warn("could not clear KeepAlive retry state after a verified recovery");
        }
        self.commit_setup();
        if let Some(run) = &self.run {
            run.product_key(&key);
        }
        self.phase("ready", "", &self.ready_message());
        self.summary(&url, &target_url, &daemon, &source_hash);
        Ok(())
    }

    fn commit_setup(&mut self) {
        self.handoff_complete = true;
        let _ = std::fs::remove_file(&self.daemon.rollback);
        let _ = std::fs::remove_file(&self.sup.rollback);
        let _ = std::fs::remove_file(&self.self_install.rollback);
        self.daemon.active = false;
        self.sup.active = false;
        self.self_install.replaced = false;
    }

    fn prerequisites(&mut self) -> Step {
        self.runner_files = match runner_files::setting(&self.ctx) {
            Ok(enabled) => enabled,
            Err(error) => return die(error),
        };
        let mut previous = status::previous_blocker(&self.ctx.status_file);
        // A USB blocker from a default-mode attempt is incompatible with an
        // explicit LAN run.
        if self.ctx.lan() && previous == "usb" {
            previous.clear();
        }
        // Blockers only an on-phone or Xcode action clears stay visible across
        // the next build pass; `serving` is the first evidence they cleared.
        self.build_blocker = if matches!(
            previous.as_str(),
            "trust"
                | "automation_mode_disabled"
                | "needs_passcode_on_phone"
                | "xcode_too_old"
                | "automation_not_allowed"
                | "wifi_automation_refused"
                | "phone_storage_full"
        ) {
            previous.clone()
        } else {
            String::new()
        };
        self.phase("prereq", &previous, "checking prerequisites");
        info("Checking prerequisites");
        match checks::warp_preflight() {
            Ok(()) => {
                if checks::warp_on() {
                    ok(checks::warp_ready_summary());
                }
            }
            Err(error) => {
                self.phase("prereq", "warp", "WARP is connected and breaks CoreDevice");
                return die(format!(
                    "{error}\n   WARP would otherwise invalidate the just-verified runner session and create a restart loop.\n   See docs/runner-setup.html pitfall (WARP)."
                ));
            }
        }
        if let Err(error) = checks::system_proxy_check() {
            self.phase(
                "prereq",
                "proxy",
                "macOS system proxy is enabled but unusable",
            );
            return die(error);
        }
        if sys::which("lsof").is_none() {
            return die("lsof is required to verify exclusive loopback relay ownership");
        }
        let Some(xcodebuild) = sys::which("xcodebuild") else {
            return die(format!(
                "Xcode is not installed. Get it from the App Store ({XCODE_APP_STORE_URL}), open it once, then rerun"
            ));
        };
        if valid_port(&self.ctx.runner_port).is_none() {
            return die(format!(
                "IPU_RUNNER_PORT must be a decimal TCP port from 1 to 65535 (got '{}')",
                self.ctx.runner_port
            ));
        }
        if valid_port(&self.ctx.mjpeg_port).is_none() {
            return die(format!(
                "MJPEG_PORT must be a decimal TCP port from 1 to 65535 (got '{}')",
                self.ctx.mjpeg_port
            ));
        }
        if self.ctx.runner_port == self.ctx.mjpeg_port {
            return die(format!(
                "IPU_RUNNER_PORT and MJPEG_PORT must be different (both are '{}')",
                self.ctx.runner_port
            ));
        }
        let version =
            checks::xcode_version_cached(self.ctx.state_dir(), &xcodebuild.to_string_lossy());
        if version.is_empty() {
            return die(format!(
                "full Xcode is not selected. Install it from the App Store ({XCODE_APP_STORE_URL}), then run: sudo xcode-select -s /Applications/Xcode.app"
            ));
        }
        ok(&format!("Xcode: {version}"));
        let signing = match checks::resolve_signing(&self.ctx) {
            Ok(signing) => signing,
            Err(error) => {
                if !self.prebuild_only {
                    checks::open_xcode_for_account(&self.ctx);
                }
                return die(error);
            }
        };
        ok(&format!("Team: {}", signing.team));
        if signing.derived {
            ok(&format!(
                "Runner bundle ID: {} (derived for this team)",
                signing.bundle
            ));
        } else {
            ok(&format!(
                "Runner bundle ID: {} (explicit or persisted)",
                signing.bundle
            ));
        }
        self.ctx.team_id = signing.team.clone();
        self.ctx.bundle_id = signing.bundle.clone();
        self.signing = Some(signing);
        Ok(())
    }

    /// A phone set up before v0.20 still has the runner under its old,
    /// WebDriverAgent-era identifier: the renamed one is a second app, and a
    /// free team has three app slots. Remove the old one once per phone,
    /// before the renamed runner is installed; best effort, never fatal.
    fn remove_pre_rename_runner(&self) {
        let Some(old) = checks::pre_rename_bundle(&self.ctx.bundle_id) else {
            return;
        };
        let marker = self
            .ctx
            .state_dir()
            .join(format!("pre-rename-runner-removed.{}", self.ctx.udid));
        if self.ctx.udid.is_empty() || marker.exists() {
            return;
        }
        let app = format!("{old}.xctrunner");
        let out = sys::devicectl(
            30,
            &["device", "uninstall", "app", "--device", &self.ctx.udid, &app],
        );
        // devicectl answers this for an app that was never installed too.
        if out.contains("App uninstalled") {
            info(&format!("Pre-rename runner app is gone from the phone: {app}"));
            let _ = std::fs::write(&marker, b"");
        }
    }

    fn resolve_device(&mut self) -> Step {
        info("Resolving target device");
        let udid_ok = |udid: &str| udid.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-');
        if !self.ctx.udid.is_empty() && !udid_ok(&self.ctx.udid) {
            return die("target UDID contains invalid characters (expected hex and dashes)");
        }
        if !self.ctx.instance.is_default() && self.ctx.udid.is_empty() {
            let name = &self.ctx.instance.name;
            return die(format!(
                "instance {name} has no target iPhone; set IPU_RUNNER_UDID or rerun install.sh --instance {name} --udid <UDID>"
            ));
        }
        if self.ctx.udid.is_empty() {
            let usb = checks::usb_udids();
            if usb.len() == 1 {
                self.ctx.udid = usb[0].clone();
                ok(&format!("using USB-connected iPhone: {}", self.ctx.udid));
            } else if !usb.is_empty() {
                return die(format!(
                    "multiple iPhones are connected over USB ({}). Set IPU_RUNNER_UDID=<one>; refusing to guess.",
                    usb.join(" ")
                ));
            } else if self.ctx.wifi_tunnel_allowed() {
                // No cable: the one phone with a live encrypted Wi-Fi tunnel
                // (IPU_RUNNER_ALLOW_LAN only adds the plain LAN relay, it does not
                // change which phone is picked).
                // Guessing among several could drive the wrong phone.
                let tunneled = checks::wifi_tunnel_udids();
                if tunneled.len() == 1 {
                    self.ctx.udid = tunneled[0].clone();
                    ok(&format!(
                        "using the iPhone on its CoreDevice Wi-Fi tunnel: {}",
                        self.ctx.udid
                    ));
                } else if tunneled.len() > 1 {
                    return die(format!(
                        "no iPhone is on USB and several have a Wi-Fi tunnel ({}). Set IPU_RUNNER_UDID=<one>; refusing to guess.",
                        tunneled.join(" ")
                    ));
                }
            }
        }
        if !self.ctx.udid.is_empty() {
            self.wait_until_connected()?;
        }
        // IPU_RUNNER_TRANSPORT=usb requires the cable even with IPU_RUNNER_ALLOW_LAN=1: that
        // flag only adds the plain LAN relay, it is not a transport choice.
        if !self.ctx.lan() || !self.ctx.wifi_tunnel_allowed() {
            if self.ctx.udid.is_empty() {
                // usbmuxd lists nothing: ask the USB plane why (a cable that
                // only charges, or an iPhone this Mac's device support cannot
                // claim yet, both look like "no device" from here).
                if let Some(diagnosis) = usbdiag::probe(&[], "") {
                    self.phase("prereq", diagnosis.blocker(), &diagnosis.message());
                    return die(format!("{}; no build was started.", diagnosis.message()));
                }
                self.phase("prereq", "usb", "no USB iPhone is connected");
                if self.ctx.wifi_tunnel_allowed() {
                    return die("no iPhone was found over USB or on a CoreDevice Wi-Fi tunnel.\n   Plug in and unlock one iPhone (a Wi-Fi phone needs a tunnel: pair it with this Mac over USB once,\n   keep it on the same network), or set IPU_RUNNER_UDID=<UDID>; no build was started.");
                }
                return die("IPU_RUNNER_TRANSPORT=usb requires USB, but no USB iPhone was found.\n   Plug in and unlock one iPhone, or set IPU_RUNNER_UDID=<USB UDID>; no build was started.");
            }
            let usb = checks::usb_udids();
            if !checks::on_usb(&self.ctx.udid, &usb)
                && self.ctx.wifi_tunnel_allowed()
                && legacy_reachable_over_wifi(&self.ctx)
            {
                // iOS 15/16 has no CoreDevice tunnel; its auto transport is
                // the legacy launcher's lockdown TLS session on the LAN.
                ok("the iOS 15/16 iPhone is off USB but its lockdown answers over Wi-Fi; starting it there");
                self.over_tunnel = true;
            } else if !checks::on_usb(&self.ctx.udid, &usb) {
                // Off the cable, CoreDevice's encrypted Wi-Fi tunnel reaches
                // the phone from this Mac only, so it needs no opt-in; the
                // plain LAN relay stays behind IPU_RUNNER_ALLOW_LAN=1.
                // A supervisor that can reuse the installed Runner lets
                // xcodebuild open the tunnel and checks the phone beside it.
                if self.ctx.keepalive && self.ctx.wifi_tunnel_allowed() && self.may_reuse_install() {
                    self.eager = super::wifi_eager::start(&self.ctx.udid);
                }
                if self.eager.is_some() {
                    ok(&format!(
                        "{} is off USB and its Wi-Fi tunnel is down; launching the installed runner first and checking the phone beside it",
                        self.ctx.udid
                    ));
                    self.over_tunnel = true;
                } else if self.ctx.wifi_tunnel_allowed() && checks::wifi_tunnel_or_wake(&self.ctx.udid) {
                    ok(&format!(
                        "{} is off USB; setting up through its encrypted CoreDevice Wi-Fi tunnel (USB is used whenever it is plugged in)",
                        self.ctx.udid
                    ));
                    self.over_tunnel = true;
                } else {
                    self.phase(
                        "prereq",
                        "usb",
                        if self.ctx.wifi_tunnel_allowed() {
                            "the configured iPhone is neither on USB nor on a CoreDevice Wi-Fi tunnel"
                        } else {
                            "the configured iPhone is not connected over USB (IPU_RUNNER_TRANSPORT=usb)"
                        },
                    );
                    return die(not_reachable_message(
                        &self.ctx.udid,
                        self.ctx.wifi_tunnel_allowed(),
                    ));
                }
            }
            // usbmuxd keys pairing records by its own spelling of the serial.
            // A tunnel target is not on the bus, so there is nothing to
            // diagnose there.
            if !self.over_tunnel {
                let serial: Vec<String> = usb
                    .into_iter()
                    .filter(|serial| checks::on_usb(&self.ctx.udid, std::slice::from_ref(serial)))
                    .collect();
                let untrusted = usbdiag::untrusted(&serial);
                if let Some(diagnosis) = usbdiag::diagnose(&[], &serial, &untrusted, &[]) {
                    self.phase("prereq", diagnosis.blocker(), &diagnosis.message());
                    return die(format!("{}; no build was started.", diagnosis.message()));
                }
            }
        } else if self.ctx.udid.is_empty() {
            warn("IPU_RUNNER_ALLOW_LAN=1: no USB target; paired destinations will be enumerated from the runner project");
        }
        let ports = [self.ctx.runner_port.clone(), self.ctx.mjpeg_port.clone()];
        let refs: Vec<&str> = ports.iter().map(String::as_str).collect();
        if let Err(error) = super::ctx::check_bindings_cached(&self.ctx, &refs) {
            println!("{error}");
            return die(format!(
                "refusing to set up instance {} (see above)",
                self.ctx.instance.name
            ));
        }
        self.phase("prereq", &self.build_blocker.clone(), "prerequisites passed");
        Ok(())
    }

    fn runner_source(&mut self) -> Step<String> {
        info("Device runner source");
        if let Err(error) = checks::runner_source_valid(&self.ctx) {
            self.phase(
                "prereq",
                "runner",
                "device runner sources are missing or unsafe",
            );
            return die(error);
        }
        let Some(hash) = checks::runner_source_hash(&self.ctx.runner_src) else {
            self.phase("prereq", "runner", "device runner sources could not be read");
            return die(format!(
                "could not read the device runner sources in {}",
                self.ctx.runner_src.display()
            ));
        };
        ok(&format!(
            "Device runner source: {} (sha256 {})",
            self.ctx.runner_src.display(),
            &hash[..12]
        ));
        if std::fs::create_dir_all(&self.ctx.runner_derived_data).is_err() {
            return die(format!(
                "could not create {}",
                self.ctx.runner_derived_data.display()
            ));
        }
        Ok(hash)
    }

    /// The on-phone daemon library to link, if any (never fails setup: a
    /// missing one builds the plain runner).
    fn embed_library(&mut self) -> Step<Option<super::embed::EmbedLib>> {
        let inputs = super::embed::Inputs {
            embed: &self.ctx.embed,
            embed_lib: &self.ctx.embed_lib,
            runner_src: &self.ctx.runner_src,
            // The prebuild runs unattended: it links what is there and never
            // runs cargo in a checkout, like the supervisor.
            keepalive: self.ctx.keepalive || self.prebuild_only,
        };
        let log = self.rel("embed-build.log");
        let home = self.ctx.home.clone();
        let mut stopped = None;
        let (lib, line) = super::embed::resolve(&inputs, |repo| {
            info("Building the on-phone daemon library (scripts/build-ios-embed.sh) ...");
            let _ = std::fs::write(&log, b"");
            match proc::run_logged(
                Path::new("/usr/bin/env"),
                &super::embed::build_argv(repo, &home),
                Some(repo),
                &log,
                &XcconfigEnv::default(),
            ) {
                Ok(built) => built,
                Err(exit) => {
                    stopped = Some(exit);
                    false
                }
            }
        });
        if let Some(exit) = stopped {
            return Err(exit);
        }
        match &lib {
            Some(lib) => ok(&format!("{line} (sha256 {})", &lib.sha256[..12])),
            None => info(&line),
        }
        Ok(lib)
    }

    /// Returns (deployment override, SDK version).
    fn xcconfig(&mut self) -> Step<(String, Option<String>)> {
        let sdk = checks::ios_sdk_version();
        match runner::prepare_xcconfig(&self.ctx) {
            Ok((target, env)) => {
                self.xcconfig = XcconfigEnv(env);
                if !target.is_empty() {
                    ok(&format!(
                        "iOS deployment target raised to {target} for this Xcode (via {}; sources untouched)",
                        self.ctx.xcconfig_file.display()
                    ));
                }
                Ok((target, sdk))
            }
            Err(_) => die(format!(
                "could not write the Xcode compatibility xcconfig at {}",
                self.ctx.xcconfig_file.display()
            )),
        }
    }

    /// LAN only, with no target: the one paired destination the runner
    /// project lists. Guessing among several could drive the wrong phone.
    fn destination_fallback(&mut self) -> Step {
        if !self.ctx.udid.is_empty() {
            return Ok(());
        }
        let xcodebuild = sys::which("xcodebuild").unwrap_or_else(|| PathBuf::from("xcodebuild"));
        let args =
            runner::project_argv(&self.ctx, &["-showdestinations".to_string()]).unwrap_or_default();
        let mut command = std::process::Command::new(&xcodebuild);
        command
            .args(&args)
            .current_dir(self.ctx.state_dir())
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        self.xcconfig.apply(&mut command);
        let text = command
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default();
        let mut udids: Vec<String> = text
            .lines()
            .filter(|line| line.contains("platform:iOS, arch:arm64"))
            .filter_map(|line| {
                let start = line.find("id:")? + 3;
                let rest = &line[start..];
                let end = rest.find(',')?;
                let id = &rest[..end];
                (!id.is_empty()
                    && id
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'A'..=b'F').contains(&b) || b == b'-'))
                .then(|| id.to_string())
            })
            .collect();
        udids.sort();
        udids.dedup();
        match udids.len() {
            0 => die("no iOS device found — pair the iPhone, enable Developer Mode, and rerun"),
            1 => {
                self.ctx.udid = udids.remove(0);
                Ok(())
            }
            _ => {
                for udid in &udids {
                    eprintln!("    {udid}");
                }
                die("multiple paired iOS destinations are available; set IPU_RUNNER_UDID=<one exact UDID>")
            }
        }
    }

    fn announce_device(&self) {
        let udid = &self.ctx.udid;
        let info = sys::block_on(async {
            tokio::time::timeout(Duration::from_secs(5), crate::lockdown::device_info(udid))
                .await
                .ok()
                .and_then(Result::ok)
        });
        let (name, over_usb) = match info {
            Some(info) if info.connection == "usb" => {
                let mut name = info.name.unwrap_or_default();
                if let Some(version) = info.product_version.filter(|v| !v.is_empty()) {
                    name.push_str(&format!(", iOS {version}"));
                }
                (name, true)
            }
            // Under KeepAlive nobody reads the name, and each devicectl call
            // here costs 1–8 s of every reconnect.
            _ if self.ctx.keepalive => (String::new(), false),
            _ => {
                let text = sys::devicectl(8, &["device", "info", "details", "--device", udid]);
                let name = text
                    .lines()
                    .find_map(|line| {
                        let lower = line.to_ascii_lowercase();
                        let index = lower
                            .find("marketing name:")
                            .or_else(|| lower.find("marketingname:"))?;
                        let colon = line[index..].find(':')? + index + 1;
                        Some(line[colon..].trim_start().to_string())
                    })
                    .unwrap_or_default();
                (name, false)
            }
        };
        if name.is_empty() {
            ok(&format!("Device UDID: {udid}"));
        } else {
            ok(&format!("Device UDID: {udid}  ({name})"));
        }
        if !over_usb && !self.ctx.keepalive {
            let count = sys::devicectl(8, &["list", "devices"])
                .lines()
                .filter(|line| {
                    let lower = line.to_ascii_lowercase();
                    lower.contains("iphone") || lower.contains("ipad")
                })
                .count();
            if count > 1 {
                warn(&format!(
                    "{count} iOS devices are paired — if the wrong one was picked, re-run with IPU_RUNNER_UDID=<classic-udid> (the 00008…/8-… id)."
                ));
            }
        }
    }

    /// Fails fast when the phone's iOS is below what the selected Xcode can
    /// run the device runner on. Such a phone is on USB and paired, but
    /// CoreDevice never lists it, so waiting for developer services would
    /// only time out minutes later with cable and WARP advice that does not
    /// apply. Reads the version from lockdownd over usbmuxd; when it cannot be
    /// read, nothing is decided here.
    fn ios_supported(&mut self) -> Step {
        // Off the cable usbmuxd may not list an iOS 15/16 phone; its last
        // legacy run recorded the version.
        let Some(device) = checks::lockdown_ios_version(&self.ctx.udid)
            .or_else(|| legacy_record_for(&self.ctx).map(|r| r.ios))
        else {
            return Ok(());
        };
        let Some(xcodebuild) = sys::which("xcodebuild") else {
            return Ok(());
        };
        let xcode =
            checks::xcode_version_cached(self.ctx.state_dir(), &xcodebuild.to_string_lossy());
        let below =
            checks::min_device_ios(&xcode).is_some_and(|floor| checks::version_lt(&device, floor));
        let legacy = below && checks::legacy_device_support(&device);
        if below && !legacy && legacy_ios::applies(&device) {
            if self.ctx.asc_signing_enabled() {
                ok(&format!(
                    "iOS {device}: using the legacy device path ({xcode} cannot drive iOS below 17 itself)"
                ));
                let record = legacy_record_for(&self.ctx);
                self.legacy_ios = Some(LegacyRun {
                    ios: device,
                    lan_ip: record.as_ref().and_then(|r| r.lan_ip.clone()),
                    wifi_mac: record.as_ref().and_then(|r| r.wifi_mac.clone()),
                    wifi_ready: record.as_ref().is_some_and(|r| r.wifi_ready),
                    ..LegacyRun::default()
                });
                return Ok(());
            }
            let message = legacy_needs_asc_message(&device);
            self.phase("prereq", "ios_too_old", &message);
            self.failure_kind = Kind::IosTooOld;
            return die(format!("{message}.\n   No build was started."));
        }
        let Some(message) = ios_too_old_message(&xcode, Some(&device), legacy) else {
            return Ok(());
        };
        self.phase("prereq", "ios_too_old", &message);
        self.failure_kind = Kind::IosTooOld;
        die(format!(
            "{message}.\n   Retrying, reconnecting, or a different cable cannot fix this; no build was started."
        ))
    }

    /// `not_connected` when the phone left this Mac entirely, else `usb`
    /// (it is still reachable, just not over the cable).
    fn disconnected_blocker(&mut self) -> &'static str {
        if checks::presence(&self.ctx.udid) == checks::Presence::Absent {
            self.failure_kind = Kind::NotConnected;
            "not_connected"
        } else {
            "usb"
        }
    }

    /// Holds while the phone is not connected to this Mac at all, without
    /// building or launching anything, and returns once it is back. usbmuxd
    /// is asked every 2 s (it sees a cable at once); CoreDevice, slower but
    /// also aware of a Wi-Fi phone, every 10 s. An unreadable CoreDevice
    /// answer never counts as absent. Interactive setup gives up after 10
    /// minutes; KeepAlive waits as long as it takes.
    fn wait_until_connected(&mut self) -> Step {
        const POLL: Duration = Duration::from_secs(2);
        const INTERACTIVE_LIMIT: u32 = 300;
        let udid = self.ctx.udid.clone();
        let mut tick: u32 = 0;
        loop {
            let present = if tick.is_multiple_of(5) {
                checks::presence(&udid) != checks::Presence::Absent
                    // An iOS 15/16 phone off the cable that starts over Wi-Fi.
                    || legacy_reachable_over_wifi(&self.ctx)
            } else {
                checks::usbmux_lists(&udid)
            };
            if present {
                if tick > 0 {
                    ok("the iPhone is connected to this Mac again");
                }
                return Ok(());
            }
            if tick == 0 {
                // An iPhone on the bus that no driver claimed is not "not
                // connected": it needs newer device support, not a cable.
                // This phone on the bus but unlisted is locked since a
                // restart: a passcode, not an Xcode. Phones usbmuxd does list
                // (another phone on this Mac) are never the diagnosis.
                match usbdiag::probe(&checks::usb_udids(), &udid) {
                    Some(
                        diagnosis @ (usbdiag::Diagnosis::NotClaimed { .. }
                        | usbdiag::Diagnosis::LockedAfterRestart { .. }),
                    ) => {
                        self.phase("prereq", diagnosis.blocker(), &diagnosis.message());
                        warn(&format!(
                            "{}. Waiting for {udid}; nothing is built or launched until usbmuxd lists it.",
                            diagnosis.message()
                        ));
                    }
                    _ => {
                        self.phase("prereq", "not_connected", NOT_CONNECTED_MESSAGE);
                        warn(&format!(
                            "{NOT_CONNECTED_MESSAGE}. Waiting for {udid}; nothing is built or launched until it is back."
                        ));
                    }
                }
            } else if !self.ctx.keepalive && tick.is_multiple_of(30) {
                warn("still waiting for the iPhone — plug it in over USB and unlock it ...");
            }
            if !self.ctx.keepalive && tick >= INTERACTIVE_LIMIT {
                return die(format!(
                    "{NOT_CONNECTED_MESSAGE}; it did not come back within 10 minutes, and no build was started"
                ));
            }
            proc::sleep(POLL)?;
            tick += 1;
        }
    }

    fn ddi_ready(&self) -> bool {
        let udid = &self.ctx.udid;
        let mounted = sys::block_on(async {
            tokio::time::timeout(Duration::from_secs(5), crate::lockdown::ddi_status(udid))
                .await
                .ok()
                .and_then(Result::ok)
        })
        .is_some_and(|status| status.mounted);
        if mounted {
            return true;
        }
        let file = tempfile::NamedTempFile::new().ok();
        let path = file
            .as_ref()
            .map(|f| f.path().to_string_lossy().into_owned())
            .unwrap_or_default();
        let text = sys::devicectl(
            10,
            &["device", "info", "details", "--device", udid, "-j", &path],
        );
        let json = std::fs::read_to_string(&path).unwrap_or_default();
        let json_true = json.lines().any(|line| {
            line.find("\"ddiServicesAvailable\"").is_some_and(|i| {
                line[i + "\"ddiServicesAvailable\"".len()..]
                    .trim_start()
                    .strip_prefix(':')
                    .is_some_and(|rest| rest.trim_start().starts_with("true"))
            })
        });
        json_true || text.contains("ddiServicesAvailable: true")
    }

    fn wait_for_developer_services(&mut self) -> Step {
        let mut blocker = self.build_blocker.clone();
        // Off the cable by choice (the Wi-Fi tunnel, or the LAN opt-in): no
        // USB reminder.
        let off_cable = self.ctx.lan() || self.over_tunnel;
        if off_cable {
            self.phase(
                "ddi-wait",
                &self.build_blocker.clone(),
                "waiting for developer services — unlock and keep the iPhone awake",
            );
            if !self.lock_retry {
                info("Waiting for developer services (UNLOCK the iPhone and keep it awake)");
            }
        } else {
            blocker = "usb".into();
            self.phase(
                "ddi-wait",
                "usb",
                "waiting for developer services — unlock + USB",
            );
            if !self.lock_retry {
                info("Waiting for developer services (UNLOCK the iPhone, keep it awake, and plug it in via USB)");
            }
        }
        // Polled every second (it was every 4 s, so a mount was noticed up to
        // 4 s late on every reconnect). The give-up, presence and reminder
        // intervals are wall-clock, so a slow `ddi_ready` cannot stretch them.
        let mut tries = 0;
        let mut waiting_since = Instant::now();
        let mut presence_checked = Instant::now();
        let mut reminded: Option<Instant> = None;
        while !self.ddi_ready() {
            proc::check()?;
            tries += 1;
            // Developer services never come up for a phone that left: wait
            // for it to come back instead of counting toward a DDI failure.
            if presence_checked.elapsed() >= DDI_PRESENCE_EVERY {
                presence_checked = Instant::now();
                if checks::presence(&self.ctx.udid) == checks::Presence::Absent {
                    self.wait_until_connected()?;
                    tries = 0;
                    waiting_since = Instant::now();
                }
            }
            self.phase(
                "ddi-wait",
                &blocker,
                &format!("waiting for developer services (attempt {tries})"),
            );
            if waiting_since.elapsed() > DDI_GIVE_UP {
                warn(&format!(
                    "developer services never became available for {}.",
                    self.ctx.udid
                ));
                // On the cable but invisible to CoreDevice: the selected
                // Xcode cannot drive this phone, so cable and WARP advice
                // would send the person the wrong way.
                if checks::usbmux_lists(&self.ctx.udid)
                    && checks::coredevice_lists(&self.ctx.udid) == Some(false)
                {
                    let version = checks::lockdown_ios_version(&self.ctx.udid)
                        .map(|v| format!(" (iOS {v})"))
                        .unwrap_or_default();
                    let message = format!(
                        "the iPhone{version} is attached to this Mac (usbmuxd lists it), but the selected Xcode's CoreDevice does not list it at all — this Xcode most likely cannot run tests on that iOS; update the iPhone (Settings → General → Software Update), or select an Xcode that supports it with --xcode"
                    );
                    self.phase("ddi-fail", "ddi", &message);
                    return die(message);
                }
                warn("Most reliable fix: connect this iPhone to the Mac with a USB cable");
                warn("(Wi-Fi-only often sits in 'connecting' and never mounts the disk image),");
                warn("keep it unlocked + awake, then re-run. Devices the Mac currently sees:");
                for line in sys::devicectl(8, &["list", "devices"]).lines() {
                    eprintln!("    {line}");
                }
                warn("If the wrong phone was picked, re-run with IPU_RUNNER_UDID=<classic-udid>.");
                warn("If WARP is connected, verify its effective Excluded routes contain fe80::/10 and fd00::/8.");
                warn("Temporarily disconnect WARP only when those Zero Trust Split Tunnel exclusions cannot be added.");
                self.phase(
                    "ddi-fail",
                    "ddi",
                    "developer services never became available",
                );
                return die("developer services not available (docs/runner-setup.html pitfall ①; check WARP/USB)");
            }
            if self.ctx.keepalive {
                if tries == 1 && !self.lock_retry {
                    warn("developer services are not ready; KeepAlive will not repeat this prompt on every poll");
                }
            } else if reminded.is_none_or(|at| at.elapsed() >= DDI_REMIND_EVERY) {
                reminded = Some(Instant::now());
                if off_cable {
                    warn("still waiting — UNLOCK the phone and keep the screen on ...");
                } else {
                    warn(
                        "still waiting — UNLOCK the phone, keep the screen on, and plug in USB ...",
                    );
                }
            }
            proc::sleep(DDI_POLL)?;
        }
        ok("Developer Disk Image mounted");
        Ok(())
    }

    /// What must hold before a launch in the ordinary order.
    fn device_gates(&mut self) -> Step {
        self.announce_device();
        self.ios_supported()?;
        if self.legacy_ios.is_some() {
            return self.legacy_prepare();
        }
        legacy_ios::clear_record(self.ctx.state_dir());
        self.wait_for_developer_services()?;
        self.wait_for_unlock()?;
        self.remove_pre_rename_runner();
        Ok(())
    }

    /// Give up on launching first: wait for the tunnel, then the usual gates.
    fn settle_eager(&mut self, why: &str) -> Step {
        let Some(checks) = self.eager.take() else {
            return Ok(());
        };
        info(&format!("Checking the phone before launching: {why}"));
        if checks.wait() == super::wifi_eager::Verdict::Unreachable && !self.back_on_usb() {
            return self.report_wifi_unreachable();
        }
        self.device_gates()
    }

    fn may_reuse_install(&self) -> bool {
        wifi_reuse_enabled() && installed::receipt(self.ctx.state_dir()).is_some()
    }

    fn back_on_usb(&self) -> bool {
        checks::on_usb(&self.ctx.udid, &checks::usb_udids())
    }

    fn report_wifi_unreachable<T>(&self) -> Step<T> {
        self.phase(
            "prereq",
            "usb",
            "the configured iPhone is neither on USB nor on a CoreDevice Wi-Fi tunnel",
        );
        die(not_reachable_message(&self.ctx.udid, true))
    }

    /// Nothing ran on the phone: the installation it consumed still stands.
    fn restore_receipt(&mut self) {
        if let Some(receipt) = self.receipt.take() {
            if !installed::test_started(&self.ctx.run_log) {
                installed::restore(self.ctx.state_dir(), &receipt);
            }
        }
    }

    /// Act on the checks beside an eager launch. `true`: the phone is locked
    /// and the launch was stopped.
    fn eager_stops_launch(&mut self) -> Step<bool> {
        use super::wifi_eager::Verdict;
        let Some((verdict, ms)) = self
            .eager
            .as_ref()
            .and_then(|checks| Some((checks.poll()?, checks.elapsed_ms())))
        else {
            return Ok(false);
        };
        self.eager = None;
        info(&format!("Wi-Fi checks beside the launch: {verdict:?} after {ms} ms"));
        // The test process proves the phone was reachable and unlocked.
        if installed::test_started(&self.ctx.run_log)
            || !matches!(verdict, Verdict::Locked | Verdict::Unreachable)
            || (verdict == Verdict::Unreachable && self.back_on_usb())
        {
            return Ok(false);
        }
        if !pid::stop(&self.ctx, &self.ctx.runner_pid_file, &self.legacy.runner, Role::Runner) {
            return die("cannot verify the launch ended; not starting another");
        }
        if verdict == Verdict::Unreachable {
            self.restore_receipt();
            return self.report_wifi_unreachable();
        }
        Ok(true)
    }

    /// `true`, `false`, or `None` when devicectl could not tell.
    fn passcode_required(&self) -> Option<bool> {
        let json = sys::devicectl_json(
            5,
            &["device", "info", "lockState", "--device", &self.ctx.udid],
        )?;
        let value: serde_json::Value = serde_json::from_str(&json).ok()?;
        let result = value.get("result")?;
        Some(result.get("passcodeRequired") == Some(&serde_json::Value::Bool(true)))
    }

    /// Launching onto a locked phone fails only after xcodebuild's ~70 s
    /// automation-mode timeout. Ask CoreDevice first, publish `locked`, and
    /// launch the moment it unlocks (two explicit "unlocked" reads in a row;
    /// an unreadable one proves nothing).
    fn wait_for_unlock(&mut self) -> Step {
        if self.passcode_required() != Some(true) {
            return Ok(());
        }
        self.wait_while_locked()
    }

    /// The phone was just read as locked.
    fn wait_while_locked(&mut self) -> Step {
        let (limit, complaint) =
            lock_wait_limit(std::env::var("IPU_RUNNER_LOCK_WAIT_SECS").ok().as_deref());
        if let Some(complaint) = complaint {
            warn(&complaint);
        }
        info("Waiting for the iPhone to be unlocked");
        self.phase(
            "lock-wait",
            "locked",
            "the iPhone is locked — unlock it and connecting continues on its own",
        );
        let started = Instant::now();
        let mut wait = UnlockWait::default();
        loop {
            proc::check()?;
            let reading = self.passcode_required();
            if wait.observe(reading) {
                break;
            }
            if reading == Some(false) {
                // One unlocked reading: read again at once for the second.
                continue;
            }
            if started.elapsed().as_secs() >= limit {
                if self.ctx.keepalive {
                    return self.locked_retry();
                }
                self.phase(
                    "building-fail",
                    "locked",
                    &format!("the iPhone stayed locked for {limit}s"),
                );
                return die(format!(
                    "the iPhone stayed locked for {limit}s. Unlock it, then rerun setup."
                ));
            }
            proc::sleep(Duration::from_secs(1))?;
        }
        ok(&format!(
            "iPhone unlocked after {}s",
            started.elapsed().as_secs()
        ));
        Ok(())
    }

    // ── the product ─────────────────────────────────────────────────────────

    /// The product-cache key of this run. The icon is part of the product:
    /// a different icon rebuilds. Setup and the post-upgrade prebuild must
    /// compute it the same way, or the prebuilt product is never reused.
    fn product_key(
        &self,
        source_hash: &str,
        xcode_version: &str,
        sdk: Option<&str>,
        deployment_override: &str,
    ) -> String {
        let key = format!(
            "{}|{}",
            runner::cache_key(
                &self.ctx,
                source_hash,
                &self.ctx.bundle_id,
                &self.ctx.team_id,
                &self.ctx.udid,
                xcode_version,
                sdk.unwrap_or(""),
                deployment_override,
                &super::embed::cache_component(self.embed.as_ref()),
            ),
            icon::cache_component(self.icon_source.as_deref()),
        );
        // Off is the default: its key stays what it was before Files sharing
        // existed, so an upgrade reuses every cached runner instead of
        // rebuilding it (and asking for the passcode) on each phone.
        if self.runner_files {
            format!("{key}|{}", runner_files::cache_component(true))
        } else {
            key
        }
    }

    /// Wait for the build lock: a post-upgrade prebuild may be building this
    /// very product, and the product it records is then reused below.
    fn build_lock(&mut self) -> Step<runner::BuildLock> {
        let mut announced = false;
        loop {
            match runner::try_build_lock(&self.ctx) {
                Ok(Some(lock)) => return Ok(lock),
                Ok(None) => {}
                Err(why) => return die(why),
            }
            if !announced {
                announced = true;
                info("Waiting for the background runner build (after an upgrade) to finish");
                self.phase(
                    "building",
                    &self.build_blocker.clone(),
                    runner::UPGRADE_BUILD_MESSAGE,
                );
            }
            proc::sleep(Duration::from_secs(1))?;
        }
    }

    /// (products dir, .xctestrun, reused from the cache).
    fn product(&mut self, xcodebuild: &Path, key: &str) -> Step<(PathBuf, PathBuf, bool)> {
        let _lock = self.build_lock()?;
        let rebuild = std::env::var("IPU_RUNNER_REBUILD").is_ok_and(|v| v == "1");
        if !rebuild {
            if let Some((products, _app, xctestrun)) = runner::cache_read(&self.ctx, key)
                .filter(|(_, app, _)| runner_files::matches(app, self.runner_files))
            {
                ok("Reusing the runner product from the last bring-up (no rebuild; IPU_RUNNER_REBUILD=1 forces one)");
                self.phase(
                    "building",
                    &self.build_blocker.clone(),
                    "reusing the verified runner product from the last bring-up",
                );
                return Ok((products, xctestrun, true));
            }
        }
        self.upgrade_rebuild = !rebuild
            && runner::recorded_key(&self.ctx)
                .is_some_and(|old| runner::upgrade_rebuild(&old, key));
        if self.upgrade_rebuild {
            info("The runner product changed with the iphone-use upgrade; building it once (about 1-2 min)");
        }
        let build_log = self.rel("runner-product-build.log");
        match self.ensure_launchable(xcodebuild, &build_log)? {
            Some((products, xctestrun)) => {
                // Record as soon as it is verified, not after it serves: a
                // round that fails for a reason outside the product must not
                // rebuild every retry (#75).
                if runner::cache_write(&self.ctx, key, &products, &xctestrun) {
                    ok("Recorded the verified runner product; the next reconnect installs it without rebuilding");
                } else {
                    warn("could not record the runner product for reuse; the next reconnect rebuilds");
                }
                Ok((products, xctestrun, false))
            }
            None => {
                if self.build_locked {
                    if self.ctx.keepalive {
                        return self.locked_retry();
                    }
                    return die("the phone is locked and the runner build exited. Unlock it, then rerun setup.");
                }
                if runner::log_shows_no_accounts(&build_log) {
                    return self.report_missing_account();
                }
                if runner::log_shows_profile_failure(&build_log) {
                    self.phase(
                        "signing-fail",
                        "account",
                        "Xcode could not create the runner provisioning profile",
                    );
                    // "could not find or create a development provisioning" is
                    // the phrase the daemon maps to its `account` blocker.
                    return die(format!(
                        "Xcode could not find or create a development provisioning profile for the device runner.\n   In Xcode → Settings → Accounts, refresh the selected team, keep the iPhone\n   registered, then rerun. With IPU_RUNNER_ASC_* API-key signing, check that the key\n   can manage profiles. Build log: {}",
                        build_log.display()
                    ));
                }
                let error = self.validation_error.clone();
                self.phase("building-fail", "runner", &error);
                die(format!("device runner product is not launchable: {error}"))
            }
        }
    }

    fn prebuild(&mut self, xcodebuild: &Path, build_log: &Path) -> Step<bool> {
        self.phase(
            "building",
            &self.build_blocker.clone(),
            if self.upgrade_rebuild {
                runner::UPGRADE_BUILD_MESSAGE
            } else {
                "building the device runner"
            },
        );
        let _ = std::fs::write(build_log, b"");
        let signing = self.signing.clone().unwrap_or(Signing {
            team: self.ctx.team_id.clone(),
            bundle: self.ctx.bundle_id.clone(),
            derived: false,
        });
        // Xcode cannot name an iOS 15/16 phone; the generic product runs there.
        let destination = if self.legacy_ios.is_some() {
            "generic/platform=iOS".to_string()
        } else {
            format!("platform=iOS,id={}", self.ctx.udid)
        };
        let extra = [
            "-destination".to_string(),
            destination,
            "-allowProvisioningUpdates".into(),
            format!("DEVELOPMENT_TEAM={}", signing.team),
            format!("PRODUCT_BUNDLE_IDENTIFIER={}", signing.bundle),
        ];
        let mut extra = extra.to_vec();
        if let Some(lib) = &self.embed {
            extra.push(super::embed::xcodebuild_setting(lib));
        }
        extra.push("build-for-testing".into());
        let Ok(args) = runner::project_argv(&self.ctx, &extra) else {
            self.validation_error =
                format!("build-for-testing failed (log: {})", build_log.display());
            return Ok(false);
        };
        // Xcode reuses a cached profile until it has expired; one that is due
        // goes aside so this build carries a fresh one (7 days on a free
        // Apple ID), and comes back if the build fails.
        let aside = runner::set_aside_due_profiles(
            &signing.team,
            &signing.bundle,
            &self.ctx.state_dir().join("profiles-renewed"),
            super::retry::now(),
        );
        if !aside.is_empty() {
            ok(&format!(
                "Renewing the runner provisioning profile ({} due within {}h)",
                aside.len(),
                runner::PROFILE_RENEW_SECS / 3600
            ));
        }
        let result = proc::run_logged(
            xcodebuild,
            &args,
            Some(self.ctx.state_dir()),
            build_log,
            &self.xcconfig,
        );
        if matches!(result, Ok(true)) {
            for stale in &aside {
                let _ = std::fs::remove_file(stale);
            }
        } else {
            runner::restore_profiles(&aside);
        }
        let built = result?;
        if !built {
            if runner::log_shows_lock(build_log) {
                self.build_locked = true;
            }
            self.validation_error =
                format!("build-for-testing failed (log: {})", build_log.display());
        }
        Ok(built)
    }

    fn ensure_launchable(
        &mut self,
        xcodebuild: &Path,
        build_log: &Path,
    ) -> Step<Option<(PathBuf, PathBuf)>> {
        let products = self.ctx.runner_products_dir.clone();
        let app = products.join(RUNNER_APP_NAME);
        // An injected app is not a valid incremental-build input (#75).
        if let Err(error) = icon::discard_previous_injection(&self.ctx, &app) {
            self.validation_error = error;
            return Ok(None);
        }
        if !self.prebuild(xcodebuild, build_log)? {
            return Ok(None);
        }
        if std::fs::symlink_metadata(&app).is_err() {
            self.validation_error = format!(
                "build-for-testing produced no {RUNNER_APP_NAME} (log: {})",
                build_log.display()
            );
            return Ok(None);
        }
        if !self.repair_if_invalid(xcodebuild, &products, &app, build_log)? {
            return Ok(None);
        }
        let Some(xctestrun) = runner::resolve_xctestrun(&products, None) else {
            self.validation_error = format!(
                "could not resolve a unique .xctestrun next to {} (run doctor)",
                products.display()
            );
            return Ok(None);
        };
        if let Some(source) = self.icon_source.clone() {
            // Failure restores the pristine app; setup continues without it.
            icon::inject(&self.ctx, &app, &source);
        }
        if let Err(error) = runner_files::apply(&self.ctx, &app, self.runner_files) {
            self.validation_error = error;
            return Ok(None);
        }
        Ok(Some((products, xctestrun)))
    }

    fn repair_if_invalid(
        &mut self,
        xcodebuild: &Path,
        products: &Path,
        app: &Path,
        build_log: &Path,
    ) -> Step<bool> {
        let reason = match runner::validate_bundle(app) {
            Ok(()) => return Ok(true),
            Err(reason) => reason,
        };
        self.validation_error = reason.clone();
        warn(&format!("Runner product invalid: {reason}"));
        self.phase(
            "building",
            &self.build_blocker.clone(),
            &format!("runner product invalid: {reason}; rebuilding once"),
        );
        if self.repair_attempted {
            self.phase(
                "building-fail",
                "runner",
                &format!("runner still invalid after one repair: {reason}"),
            );
            return Ok(false);
        }
        // Only this instance's own runner app, at its fixed products path.
        let canonical = products.to_string_lossy().contains("/Build/Products/")
            && products == self.ctx.runner_products_dir
            && app == products.join(RUNNER_APP_NAME)
            && !std::fs::symlink_metadata(app).is_ok_and(|m| m.file_type().is_symlink());
        if !canonical {
            self.validation_error = "refusing to remove an unowned runner product".into();
            return Ok(false);
        }
        let resolved_ok = products.is_absolute()
            && products
                .canonicalize()
                .is_ok_and(|p| p.to_string_lossy().contains("/Build/Products/"))
            && app.parent().and_then(|p| p.canonicalize().ok()) == products.canonicalize().ok();
        if !resolved_ok {
            self.validation_error =
                "refusing to remove a runner outside canonical build products".into();
            return Ok(false);
        }
        self.repair_attempted = true;
        if std::fs::remove_dir_all(app).is_err() {
            return Ok(false);
        }
        let repair_log = PathBuf::from(format!(
            "{}.repair.log",
            build_log.to_string_lossy().trim_end_matches(".log")
        ));
        warn(&format!(
            "Runner repair: keeping the failed build's log at {}; rebuild log at {}",
            build_log.display(),
            repair_log.display()
        ));
        let rebuilt = self.prebuild(xcodebuild, &repair_log)?
            && match runner::validate_bundle(app) {
                Ok(()) => true,
                Err(error) => {
                    self.validation_error = error;
                    false
                }
            };
        if !rebuilt {
            self.phase(
                "building-fail",
                "runner",
                &format!("runner repair failed: {}", self.validation_error),
            );
            return Ok(false);
        }
        self.phase(
            "building",
            &self.build_blocker.clone(),
            "runner product rebuilt and verified",
        );
        Ok(true)
    }

    // ── launch ──────────────────────────────────────────────────────────────

    fn report_missing_account<T>(&self) -> Step<T> {
        let message = format!(
            "Xcode reported No Accounts while signing the device runner. Open Xcode → Settings → Accounts,\n   sign in and select the development team. If Xcode already lists the account,\n   open {} in Xcode, select the IPhoneUseRunner scheme and your iPhone,\n   then choose Product → Build For → Testing once. Allow keychain access if prompted\n   so Xcode can create the signing certificate and provisioning profile, then rerun setup.\n   Alternatively, configure IPU_RUNNER_ASC_KEY_PATH, IPU_RUNNER_ASC_KEY_ID and IPU_RUNNER_ASC_ISSUER_ID\n   for App Store Connect API key signing.",
            self.ctx.runner_project.display()
        );
        self.phase("signing-fail", "account", &message);
        die(message)
    }

    /// The phone has no room for the runner app (#402). Its own blocker:
    /// the product is kept, and a person frees space on the phone.
    fn report_storage_full<T>(&mut self) -> Step<T> {
        self.failure_kind = Kind::StorageFull;
        let need = match runner::storage_full_bytes(&self.ctx.run_log) {
            (Some(required), Some(available)) => format!(
                " (installing it needs {} MB, {} MB is free)",
                required.div_ceil(1_000_000),
                available / 1_000_000
            ),
            (Some(required), None) => {
                format!(" (installing it needs {} MB)", required.div_ceil(1_000_000))
            }
            _ => String::new(),
        };
        let message = format!("{STORAGE_FULL_MESSAGE}{need}");
        self.phase("building-fail", "phone_storage_full", &message);
        die(format!(
            "{message}.\n   Free space on the iPhone (Settings › General › iPhone Storage; restarting the iPhone also gives back System Data), then rerun setup — KeepAlive retries every few minutes on its own. Log: {}",
            self.ctx.run_log.display()
        ))
    }

    fn report_device_unavailable<T>(&mut self) -> Step<T> {
        // Gone from this Mac entirely is its own blocker; the next attempt
        // waits for the phone instead of building again.
        if self.disconnected_blocker() == "not_connected" {
            self.phase("building-fail", "not_connected", NOT_CONNECTED_MESSAGE);
            return die(format!(
                "{NOT_CONNECTED_MESSAGE}; xcodebuild timed out waiting for it. KeepAlive waits for it to come back. Log: {}",
                self.ctx.run_log.display()
            ));
        }
        self.phase(
            "building-fail",
            "usb",
            "this Mac cannot reach the iPhone (xcodebuild timed out waiting for it) — connect it with a cable, unlock it and keep it awake",
        );
        die(format!(
            "this Mac cannot reach the iPhone: xcodebuild timed out waiting for it to become available. Connect it with a USB cable, unlock it and keep it awake; KeepAlive retries on its own. Log: {}",
            self.ctx.run_log.display()
        ))
    }

    /// The phone has a passcode, so a runner start waits for a person to
    /// enter it on the phone: the daemon's saved lock-readiness reading
    /// (`lock-readiness.json`), else whether the phone is locked right now.
    fn passcode_phone(&self) -> bool {
        match crate::lock_readiness::saved_passcode(self.ctx.state_dir()) {
            Some(known) => known,
            None => self.passcode_required() == Some(true),
        }
    }

    /// Keep the conservative idle policy without inferring a failure cause
    /// from the independent fact that the phone has a passcode.
    fn remember_passcode_phone(&self) {
        if self.passcode_phone() {
            crate::keep_runner::write_passcode_marker(self.ctx.state_dir());
        }
    }

    fn report_automation_disabled<T>(&self) -> Step<T> {
        self.remember_passcode_phone();
        // A person at the phone said no. An interactive setup reports it
        // like any refusal; the supervisor must not ask again.
        if self.ctx.keepalive && runner::log_shows_passcode_canceled(&self.ctx.run_log) {
            return self.park_on_phone(crate::phone_exit::Reason::PasscodeCanceled);
        }
        self.phase(
            "building-fail",
            "automation_mode_disabled",
            AUTOMATION_MODE_HINT,
        );
        die(format!(
            "the device runner did not become ready for UI automation — {AUTOMATION_MODE_HINT}, then rerun setup (KeepAlive retries on its own). Log: {}",
            self.ctx.run_log.display()
        ))
    }

    /// The runner refused the IDE channel AND the phone's iOS is newer than
    /// the SDK (#126). The version gap alone never fails setup.
    fn xcode_too_old(&self) -> Option<String> {
        if !runner::log_shows_ide_refusal(&self.ctx.run_log) {
            return None;
        }
        xcode_too_old_message(
            checks::ios_sdk_version().as_deref(),
            checks::device_ios_version(&self.ctx.udid).as_deref(),
        )
    }

    /// The IDE channel was not established. Transport determines retry policy,
    /// but exit code 74 does not establish an authentication or network cause.
    fn report_ide_refusal<T>(&mut self) -> Step<T> {
        let wait = runner::ide_refusal_wait_secs(&self.ctx.run_log);
        let transport = checks::transport(&self.ctx.udid);
        let log = self.ctx.run_log.display().to_string();
        self.remember_passcode_phone();
        match ide_refusal_blocker(transport) {
            "wifi_automation_refused" => {
                let message = wifi_automation_message(wait);
                // Remembered past this run: the daemon keeps a runner that is
                // up over Wi-Fi instead of idle-releasing it (it could not be
                // started again without the cable).
                let _ = std::fs::write(
                    self.rel(WIFI_START_REFUSED_FILE),
                    b"wifi_automation_refused\n",
                );
                self.phase("building-fail", "wifi_automation_refused", &message);
                self.failure_kind = Kind::WifiAutomation;
                die(format!(
                    "{message}. KeepAlive waits 15 minutes between Wi-Fi attempts and retries when the iPhone is plugged in over USB. Log: {log}"
                ))
            }
            _ => {
                self.failure_kind = Kind::Automation;
                let message = automation_message(wait);
                self.phase("building-fail", "automation_not_allowed", &message);
                die(format!(
                    "{message}. KeepAlive retries quietly every 5 s to 1 min. Log: {log}"
                ))
            }
        }
    }

    fn report_xcode_too_old<T>(&mut self, message: &str) -> Step<T> {
        self.phase("building-fail", "xcode_too_old", message);
        self.failure_kind = Kind::XcodeTooOld;
        die(format!(
            "{message}. Retrying or reconnecting cannot fix this; KeepAlive waits 15 minutes between attempts. Log: {}",
            self.ctx.run_log.display()
        ))
    }

    /// The on-phone daemon's credentials and listen address for the runner's
    /// environment (each name behind `prefix`). Generated once per instance
    /// and kept in its state dir; never logged.
    fn phone_daemon_env(&self, prefix: &str) -> Step<Vec<(String, String)>> {
        let Ok(credentials) = crate::phone_daemon::load_or_create(self.ctx.state_dir()) else {
            return die("could not store the on-phone daemon's credentials in the state dir");
        };
        let host = self.ctx.daemon_host.trim();
        let host = if host.is_empty() {
            None
        } else if crate::phone_daemon::valid_host(host) {
            Some(host)
        } else {
            warn(&format!(
                "{} must be an IP address (got '{host}'); the on-phone daemon stays on 127.0.0.1",
                crate::phone_daemon::HOST_ENV
            ));
            None
        };
        Ok(crate::phone_daemon::runner_env(&credentials, host, prefix))
    }

    fn runner_session(&self) -> Option<String> {
        let udid = &self.ctx.udid;
        let auth = crate::runner_token::TokenSource::at(self.ctx.state_dir());
        sys::block_on(async {
            tokio::time::timeout(
                Duration::from_secs(2),
                crate::lockdown::runner_status(udid, RUNNER_DEVICE_PORT, &auth),
            )
            .await
            .ok()
            .and_then(Result::ok)
        })
        .and_then(|status| status.session_id)
        .filter(|id| !id.is_empty())
    }

    /// [`Setup::launch`], retried in place every few seconds for up to a
    /// minute while a previous runner still holds the runner port on the
    /// phone, ending that runner through devicectl before each retry (#265).
    fn launch_when_port_free(
        &mut self,
        xcodebuild: &Path,
        xctestrun: &Path,
        from_cache: bool,
        mut installed_plan: Option<&Path>,
    ) -> Step<String> {
        let started = Instant::now();
        loop {
            // A retry that fails some other way must back off as that.
            self.runner_port_in_use = false;
            if self.failure_kind == Kind::PortInUse {
                self.failure_kind = Kind::Generic;
            }
            let planned = installed_plan.take();
            let plan = planned.unwrap_or(xctestrun);
            match self.launch(xcodebuild, plan, from_cache) {
                Ok(Some(url)) => return Ok(url),
                Ok(None) if std::mem::take(&mut self.locked_before_start) => {
                    // Keep the receipt on disk while waiting: this process
                    // may end before the phone is unlocked.
                    if let Some(receipt) = &self.receipt {
                        installed::restore(self.ctx.state_dir(), receipt);
                    }
                    self.wait_while_locked()?;
                    if !owner::overridden(&self.ctx) {
                        if let Some(lease) =
                            owner::foreign(owner::current(&self.ctx), owner::caller().as_deref())
                        {
                            self.failure_kind = Kind::Owned;
                            return die(owner::refusal(&lease, &self.ctx));
                        }
                    }
                    if installed::consume(self.ctx.state_dir()) {
                        installed_plan = planned;
                    }
                    let _ = std::fs::write(&self.ctx.run_log, b"");
                    continue;
                }
                Err(error) if !self.runner_port_in_use => return Err(error),
                Err(_) => {} // Existing port-in-use handling below.
                Ok(None) if plan == xctestrun => return die("the local Runner launch failed"),
                Ok(None) => {
                    // Only Xcode's explicit missing-installation verdict can
                    // take this branch. No second attempt on lock or timeout.
                    self.receipt = None;
                    proc::check()?;
                    if let Some(lease) =
                        owner::foreign(owner::current(&self.ctx), owner::caller().as_deref())
                    {
                        self.failure_kind = Kind::Owned;
                        return die(owner::refusal(&lease, &self.ctx));
                    }
                    if !pid::stop(&self.ctx, &self.ctx.runner_pid_file, &self.legacy.runner, Role::Runner) {
                        return die("cannot verify the previous launch ended; not reinstalling");
                    }
                    warn("Recorded Wi-Fi installation missing; installing the verified local product once");
                    continue;
                }
            }
            if !owner::overridden(&self.ctx) {
                if let Some(lease) =
                    owner::foreign(owner::current(&self.ctx), owner::caller().as_deref())
                {
                    self.failure_kind = Kind::Owned;
                    self.phase(
                        "building",
                        "",
                        &format!(
                            "the phone is in use by session {}; not ending the runner that holds port {RUNNER_DEVICE_PORT}",
                            lease.owner
                        ),
                    );
                    return die(owner::refusal(&lease, &self.ctx));
                }
            }
            let ended = super::commands::end_device_runner(&self.ctx);
            let waited = started.elapsed().as_secs();
            if started.elapsed() >= PORT_IN_USE_WINDOW {
                let message = format!(
                    "a previous device runner still holds port {RUNNER_DEVICE_PORT} on the phone after {waited}s"
                );
                if self.ctx.keepalive {
                    self.phase("building", &self.build_blocker.clone(), &message);
                } else {
                    self.phase("building-fail", "runner", &message);
                }
                // Keep the kind: KeepAlive retries within seconds, not the
                // build failure's minutes.
                self.failure_kind = Kind::PortInUse;
                return die(format!("{message}. Log: {}", self.ctx.run_log.display()));
            }
            warn(&format!(
                "a previous device runner still holds port {RUNNER_DEVICE_PORT} on the phone{}; launching again in {}s",
                if ended { " (ended it)" } else { "" },
                PORT_IN_USE_RETRY.as_secs()
            ));
            self.phase(
                "building",
                &self.build_blocker.clone(),
                &format!(
                    "waiting for the previous device runner to free port {RUNNER_DEVICE_PORT} on the phone ({waited}s)"
                ),
            );
            proc::sleep(PORT_IN_USE_RETRY)?;
        }
    }

    /// Launch the runner from its product and wait until it serves. Returns
    /// the URL it serves on (its LAN address, or 127.0.0.1:8100 when the
    /// answer came straight over USB).
    fn launch(&mut self, xcodebuild: &Path, xctestrun: &Path, from_cache: bool) -> Step<Option<String>> {
        let probe = checks::on_usb(&self.ctx.udid, &checks::usb_udids());
        let previous_session = if probe { self.runner_session() } else { None };
        let no_diagnostics = !runner::test_diagnostics_wanted() && runner::xcodebuild_has_no_diagnostics(xcodebuild);
        sweep_launch_logs();
        // A launch that keeps diagnostics on for debugging gets Xcode's
        // recording back; every other launch records nothing on the phone.
        if runner::test_diagnostics_wanted() {
            if let Err(error) = runner::set_test_recording(xctestrun, &runner::XCODE_TEST_RECORDING) {
                warn(&format!("device runner test diagnostics may lack the screen recording: {error}"));
            }
        } else {
            match runner::disable_test_recording(xctestrun) {
                Ok(true) => info("device runner test set to record no screen and keep no attachments on the phone"),
                Ok(false) => {}
                Err(error) => warn(&format!("device runner may screen-record on the phone: {error}")),
            }
        }
        let Ok(argv) = runner::runner_argv(&self.ctx, &self.ctx.udid, xctestrun, no_diagnostics, self.over_tunnel) else {
            return die("could not prepare the device runner launch arguments");
        };
        let command = format!("{} {}", xcodebuild.display(), argv.join(" "));
        let expected = format!("runner:{command}");
        // A fresh token for this launch; the runner refuses unsigned requests.
        // xcodebuild hands TEST_RUNNER_<NAME> to the runner as <NAME>.
        let Ok(token) = crate::runner_token::rotate(self.ctx.state_dir()) else {
            return die("could not store the device runner's launch token in the state dir");
        };
        let mut env = vec![(
            crate::runner_token::XCODEBUILD_TOKEN_ENV.to_string(),
            token,
        )];
        env.push(self.ctx.exit_notice_env(crate::phone_daemon::XCODEBUILD_PREFIX));
        env.extend(self.phone_daemon_env(crate::phone_daemon::XCODEBUILD_PREFIX)?);
        let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        let Ok(spawned) = proc::spawn_detached_env(
            xcodebuild,
            &argv,
            Some(self.ctx.state_dir()),
            &self.ctx.run_log,
            Some(&self.xcconfig),
            &env,
        ) else {
            return die(format!(
                "xcodebuild did not become the exact expected runner process; no unverified PID was signalled.\n   Inspect {} and any listener before retrying.",
                self.ctx.run_log.display()
            ));
        };
        let Some(runner_pid) = pid::write(
            &self.ctx,
            &self.ctx.runner_pid_file,
            spawned,
            &expected,
            Role::Runner,
        ) else {
            return die(format!(
                "xcodebuild did not become the exact expected runner process; no unverified PID was signalled.\n   Inspect {} and any listener before retrying.",
                self.ctx.run_log.display()
            ));
        };
        self.started_runner = true;
        ok(&format!(
            "PID-verified runner {runner_pid} (log: {})",
            self.ctx.run_log.display()
        ));
        let launch = if installed::is_plan(xctestrun) { "installed product, skipping install" }
            else if from_cache { "cached product" } else { "new product" };
        let transport = if self.over_tunnel { "Wi-Fi tunnel" } else { "device" };
        let message = format!("launching runner ({launch}, {transport}): waiting for XCTest to report readiness");
        info(&message);
        self.phase("building", &self.build_blocker.clone(), &message);
        let started = Instant::now();
        let mut tick: u64 = 0;
        let mut tries = 0;
        let mut stage = "";
        let mut from_probe_session = None;
        let url = loop {
            proc::check()?;
            if let Some(url) = runner::server_url(&self.ctx.run_log) {
                break url;
            }
            if self.eager_stops_launch()? {
                self.locked_before_start = true;
                return Ok(None);
            }
            if probe {
                if let Some(session) = self.runner_session() {
                    if Some(&session) != previous_session.as_ref() {
                        from_probe_session = Some(session);
                        break format!("http://127.0.0.1:{RUNNER_DEVICE_PORT}");
                    }
                }
            }
            tick += 1;
            if tick % 5 != 1 {
                proc::sleep(Duration::from_millis(200))?;
                continue;
            }
            tries += 1;
            if tries > 360 {
                if runner::log_shows_storage_full(&self.ctx.run_log) {
                    return self.report_storage_full();
                }
                if runner::log_shows_product_failure(&self.ctx.run_log) {
                    runner::cache_drop(&self.ctx);
                    warn("the recorded runner product failed to install or launch; the next round rebuilds it");
                }
                if let Some(message) = self.xcode_too_old() {
                    return self.report_xcode_too_old(&message);
                }
                // The same refusal with an Xcode that supports this iOS: the
                // phone did not authorize the UI-automation session.
                if runner::log_shows_ide_refusal(&self.ctx.run_log) {
                    return self.report_ide_refusal();
                }
                if runner::log_shows_automation_disabled(&self.ctx.run_log) {
                    return self.report_automation_disabled();
                }
                self.phase(
                    "building-fail",
                    "runner",
                    "the device runner did not report its server URL before the startup timeout",
                );
                return die(format!(
                    "timed out waiting for the device runner to start — check {}",
                    self.ctx.run_log.display()
                ));
            }
            // Actionable xcodebuild failures before process liveness: fast
            // failures exit between polls and would read as "runner exited".
            if runner::log_shows_no_accounts(&self.ctx.run_log) {
                return self.report_missing_account();
            }
            if runner::log_shows_profile_failure(&self.ctx.run_log) {
                // The product was recorded before launch; one its launch
                // rejected for signing must not be reused.
                runner::cache_drop(&self.ctx);
                self.phase(
                    "signing-fail",
                    "account",
                    "Xcode could not create the runner provisioning profile",
                );
                return die("Xcode could not find or create a development provisioning profile for the device runner.\n   In Xcode → Settings → Accounts, refresh the selected team, keep the iPhone\n   registered, then rerun. If WARP is connected, its effective Excluded routes\n   must contain fe80::/10 and fd00::/8 (otherwise disconnect it temporarily).");
            }
            if !self.warned_link_drop && runner::log_shows_link_dropped(&self.ctx.run_log) {
                self.warned_link_drop = true;
                warn("the device link dropped while starting the runner (CoreDevice tunnel). Over Wi-Fi this is usually the phone's address changing or the phone sleeping; a USB cable makes it immune.");
            }
            if runner::log_shows_untrusted(&self.ctx.run_log) {
                self.phase(
                    "trust",
                    "trust",
                    super::DEVELOPER_TRUST_EN,
                );
                return die(format!("{}\n{}", super::DEVELOPER_TRUST_EN, super::DEVELOPER_TRUST_ZH));
            }
            if pid::validate(
                &self.ctx,
                &self.ctx.runner_pid_file,
                &self.legacy.runner,
                Role::Runner,
                false,
            )
            .is_none()
            {
                let locked = runner::log_shows_lock(&self.ctx.run_log);
                if self.ctx.keepalive && locked {
                    self.restore_receipt();
                    return self.locked_retry();
                }
                if locked {
                    self.phase(
                        "building-fail",
                        "runner",
                        "phone is locked and the device runner exited",
                    );
                    return die(
                        "the phone is locked and xcodebuild exited. Unlock it, then rerun setup.",
                    );
                }
                // A previous runner still holds the port on the phone: the
                // product is fine, so nothing is evicted and the caller
                // retries in seconds instead of backing off like a failed
                // build (#265).
                if runner::log_shows_port_in_use(&self.ctx.run_log) {
                    self.runner_port_in_use = true;
                    self.failure_kind = Kind::PortInUse;
                    return Err(Exit(1));
                }
                if installed::is_plan(xctestrun) && installed::missing(&self.ctx.run_log) {
                    return Ok(None);
                }
                // A full phone rejects any product: keep this one.
                if runner::log_shows_storage_full(&self.ctx.run_log) {
                    return self.report_storage_full();
                }
                // Only a failure of the product itself evicts it; a dropped
                // device link says nothing about the product.
                if runner::log_shows_product_failure(&self.ctx.run_log) {
                    runner::cache_drop(&self.ctx);
                    warn("the recorded runner product failed to install or launch; the next round rebuilds it");
                }
                if let Some(message) = self.xcode_too_old() {
                    return self.report_xcode_too_old(&message);
                }
                // The same refusal with an Xcode that supports this iOS: the
                // phone did not authorize the UI-automation session.
                if runner::log_shows_ide_refusal(&self.ctx.run_log) {
                    return self.report_ide_refusal();
                }
                if runner::log_shows_automation_disabled(&self.ctx.run_log) {
                    return self.report_automation_disabled();
                }
                // The phone vanished from this Mac before the runner could
                // start: say so, instead of the generic exit that sends the
                // operator to a log (#166).
                if runner::log_shows_device_unavailable(&self.ctx.run_log) {
                    return self.report_device_unavailable();
                }
                self.phase(
                    "building-fail",
                    "runner",
                    "the device runner exited before reporting its server URL",
                );
                return die(format!(
                    "the PID-verified device runner exited before reporting its server URL — check {}",
                    self.ctx.run_log.display()
                ));
            }
            if runner::log_shows_lock(&self.ctx.run_log)
                && runner::server_url(&self.ctx.run_log).is_none()
            {
                if self.ctx.keepalive {
                    self.restore_receipt();
                    return self.locked_retry();
                }
                self.interactive_lock_wait_tick()?;
            } else if tries % 5 == 1 {
                let current = installed::launch_stage(&self.ctx.run_log);
                if current != stage || tries % 10 == 1 {
                    stage = current;
                    let progress = format!("{message} ({}s elapsed). {stage}", started.elapsed().as_secs());
                    info(&progress);
                    self.phase("building", &self.build_blocker.clone(), &progress);
                }
            }
            proc::sleep(Duration::from_millis(200))?;
        };
        info(&format!("Runner launch to listener: {} ms ({launch}, {transport})", started.elapsed().as_millis()));
        if !url.starts_with("http://") {
            return die(format!(
                "the device runner reported an unexpected server URL '{url}' (plain http:// expected)"
            ));
        }
        match &from_probe_session {
            Some(session) => ok(&format!(
                "device runner serving on device port {RUNNER_DEVICE_PORT} (answered over USB, session {}…)",
                session.chars().take(8).collect::<String>()
            )),
            None => ok(&format!("device runner serving at {url}")),
        }
        // A runner that started over Wi-Fi clears an earlier refusal: this
        // phone can be idle-released and brought back without the cable.
        let refused = self.rel(WIFI_START_REFUSED_FILE);
        if refused.exists() && checks::transport(&self.ctx.udid) == checks::Transport::Network {
            let _ = std::fs::remove_file(&refused);
        }
        self.phase("serving", "", "device runner serving — starting relay");
        self.from_probe = from_probe_session.is_some();
        Ok(Some(url))
    }
}

/// The daemon side of a run: where it listens and whether it answered.
pub struct DaemonEndpoint {
    pub port: String,
    pub http_ready: bool,
}

impl Setup {
    /// Interactive runs only: wait up to five minutes for an unlock, with
    /// prompts that back off instead of repeating every poll.
    fn interactive_lock_wait_tick(&mut self) -> Step {
        let now = retry::now();
        let lock = self.interactive_lock.get_or_insert_with(|| {
            warn("phone is locked; waiting up to 5 minutes without repeating this prompt every poll (Ctrl-C to stop)");
            InteractiveLock {
                started: now,
                notice_at: now + retry::exponential_delay(30, 120, 1),
                attempt: 1,
            }
        });
        let elapsed = now.saturating_sub(lock.started);
        if elapsed >= 300 {
            self.phase(
                "building-fail",
                "runner",
                "phone remained locked for 5 minutes",
            );
            return die("the phone remained locked for 5 minutes. Unlock it, then rerun setup.");
        }
        if now >= lock.notice_at {
            warn(&format!(
                "phone is still locked after {elapsed}s; unlock it, or press Ctrl-C and rerun setup later"
            ));
            lock.attempt += 1;
            lock.notice_at = now + retry::exponential_delay(30, 120, lock.attempt);
        }
        self.phase(
            "building",
            "runner",
            "phone is locked; interactive setup is waiting up to 5 minutes",
        );
        Ok(())
    }

    // ── relays ──────────────────────────────────────────────────────────────

    fn wait_tcp_listening(port: u16, limit: Duration) -> Step {
        let deadline = Instant::now() + limit;
        while Instant::now() < deadline {
            if sys::tcp_listening(port) {
                return Ok(());
            }
            proc::sleep(Duration::from_millis(50))?;
        }
        Ok(())
    }

    /// Start one relay (control or video) and prove it owns its port.
    #[allow(clippy::too_many_arguments)]
    fn start_relay(
        &mut self,
        role: Role,
        local: u16,
        device_port: u16,
        phone_ip: &str,
        tool: &RelayTool,
        pid_file: &Path,
        log: &Path,
    ) -> Step<(u32, String)> {
        let udid = self.ctx.udid.clone();
        let (program, args, desc): (PathBuf, Vec<String>, String) = match tool {
            RelayTool::Native(bin) => {
                let mut args = vec![
                    "relay".into(),
                    "--udid".into(),
                    udid.clone(),
                    "--listen".into(),
                    format!("127.0.0.1:{local}"),
                    "--device-port".into(),
                    device_port.to_string(),
                ];
                let mut desc = native_relay_desc(local, self.relay_over_tunnel);
                if let Some(ip) = self.legacy_lan_host() {
                    let why = if self.legacy_ios.as_ref().is_some_and(|l| l.auth_enforced) {
                        "signed requests only"
                    } else {
                        "IPU_RUNNER_ALLOW_LAN=1, unauthenticated runner"
                    };
                    desc.push_str(&format!(", LAN fallback {ip}:{device_port} ({why})"));
                    args.extend(["--lan-host".into(), ip]);
                }
                (bin.clone(), args, desc)
            }
            RelayTool::Iproxy(bin) => (
                bin.clone(),
                vec![
                    "-s".into(),
                    "127.0.0.1".into(),
                    format!("{local}:{device_port}"),
                    "-u".into(),
                    udid.clone(),
                ],
                format!("USB iproxy on 127.0.0.1:{local}"),
            ),
            RelayTool::Socat(bin) => (
                bin.clone(),
                vec![
                    format!("TCP-LISTEN:{local},fork,reuseaddr,bind=127.0.0.1"),
                    format!("TCP:{phone_ip}:{device_port}"),
                ],
                format!("LAN socat on 127.0.0.1:{local} to {phone_ip}:{device_port}"),
            ),
        };
        let expected = format!("{}:{} {}", role.name(), program.display(), args.join(" "));
        let log_name = log.display().to_string();
        let (what, retry_hint) = match role {
            Role::Relay => (
                "control relay",
                format!("Inspect {log_name} and TCP {local} before retrying."),
            ),
            _ => (
                "video relay",
                format!("Inspect {log_name} and TCP {local} before retrying."),
            ),
        };
        let spawned = proc::spawn_detached(&program, &args, None, log, None).ok();
        let recorded =
            spawned.and_then(|spawned| pid::write(&self.ctx, pid_file, spawned, &expected, role));
        let Some(relay_pid) = recorded else {
            return die(format!(
                "{what} did not become the exact expected process; no unverified PID was signalled.\n   {retry_hint}"
            ));
        };
        match role {
            Role::Relay => self.started_control = true,
            _ => self.started_mjpeg = true,
        }
        Self::wait_tcp_listening(local, Duration::from_secs(3))?;
        let legacy = self.legacy.for_role(role).to_string();
        if !pid::verify_loopback_listener(&self.ctx, pid_file, &legacy, role, local) {
            return die(format!(
                "{what} ownership/bind verification failed.\n   Expected only PID {relay_pid} on 127.0.0.1:{local}; inspect {log_name}"
            ));
        }
        Ok((relay_pid, desc))
    }

    /// Relay the runner's control and video ports to loopback. The daemon is
    /// a background LaunchAgent that macOS Local Network privacy keeps off the
    /// LAN: a USB relay is the default, then the encrypted CoreDevice tunnel;
    /// an iOS 15/16 phone falls back to its LAN address once its runner
    /// proved it refuses unsigned requests; a LAN socat relay only behind
    /// IPU_RUNNER_ALLOW_LAN=1. Returns the control URL.
    fn relays(&mut self, url: &str) -> Step<String> {
        let runner_port = valid_port(&self.ctx.runner_port).unwrap_or(8100);
        let mjpeg_port = valid_port(&self.ctx.mjpeg_port).unwrap_or(9100);
        info(&format!("Starting localhost relay on 127.0.0.1:{runner_port}"));
        let (mut phone_ip, mut device_port) = split_host_port(url);
        if valid_port(&device_port).is_none() {
            return die(format!(
                "the device runner reported an invalid device port in '{url}'"
            ));
        }
        if !pid::stop(
            &self.ctx,
            &self.ctx.relay_pid_file,
            &self.legacy.relay,
            Role::Relay,
        ) {
            return die(format!(
                "the prior control-relay PID record is not safe to stop; refusing to reuse TCP {runner_port}"
            ));
        }
        if !pid::assert_port_free(&self.ctx, runner_port) {
            return die(format!(
                "TCP {runner_port} must be free before starting the managed control relay"
            ));
        }
        let relay_log = self.rel("runner-relay.log");
        let _ = std::fs::write(&relay_log, b"");
        let target_is_usb = checks::on_usb(&self.ctx.udid, &checks::usb_udids());
        // Off the cable, CoreDevice's encrypted Wi-Fi tunnel reaches the
        // runner from this Mac only; it beats the LAN socat relay, which needs
        // the phone's LAN address and leaves the runner open to the network.
        // An iOS 15/16 phone has no CoreDevice tunnel; its relay follows it
        // from usbmuxd's USB attachment to its Wi-Fi one (or to its LAN
        // address behind IPU_RUNNER_ALLOW_LAN=1).
        let legacy = self.legacy_ios.is_some();
        let wifi_tunnel = !legacy && !target_is_usb && checks::wifi_tunnel(&self.ctx.udid);
        self.relay_over_tunnel = wifi_tunnel;
        if wifi_tunnel {
            ok("the iPhone is off USB; relaying through its CoreDevice Wi-Fi tunnel");
        }
        // Readiness seen over USB carries no LAN address; only the socat
        // fallback needs one, from the log line once xcodebuild flushes it.
        if self.from_probe && !target_is_usb && !wifi_tunnel && !legacy {
            let mut lan_url = None;
            for _ in 0..50 {
                lan_url = runner::server_url(&self.ctx.run_log);
                if lan_url.is_some() {
                    break;
                }
                proc::sleep(Duration::from_millis(200))?;
            }
            match lan_url.filter(|u| u.starts_with("http://")) {
                Some(lan_url) => {
                    (phone_ip, device_port) = split_host_port(&lan_url);
                }
                None => {
                    let blocker = self.disconnected_blocker();
                    self.phase(
                        "serving",
                        blocker,
                        "the configured iPhone disconnected before the control relay started",
                    );
                    return die("the iPhone left USB after its runner started, and its network address is not known yet; reconnect the cable and retry");
                }
            }
        }
        let device_port: u16 = valid_port(&device_port).unwrap_or(RUNNER_DEVICE_PORT);
        let mut tool = None;
        if legacy {
            tool = checks::relay_binary(&self.ctx).map(RelayTool::Native);
        } else if target_is_usb {
            tool = checks::relay_binary(&self.ctx)
                .map(RelayTool::Native)
                .or_else(|| sys::which("iproxy").map(RelayTool::Iproxy));
        } else if wifi_tunnel {
            // Only the native relay knows the tunnel; iproxy does not.
            tool = checks::relay_binary(&self.ctx).map(RelayTool::Native);
        }
        if tool.is_none() && self.ctx.lan() {
            if let Some(socat) = sys::which("socat") {
                warn("IPU_RUNNER_ALLOW_LAN=1: a plain LAN relay is unencrypted (screen contents cross the network in the clear), and a runner older than request signing accepts anyone; use only on a trusted, isolated LAN");
                if phone_ip.is_empty()
                    || !phone_ip
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"._:%-".contains(&b))
                {
                    return die(format!("the device runner reported a LAN host that is unsafe for socat: '{phone_ip}'"));
                }
                tool = Some(RelayTool::Socat(socat));
            }
        }
        let Some(tool) = tool else {
            if !self.ctx.lan() && !target_is_usb {
                let blocker = self.disconnected_blocker();
                self.phase(
                    "serving",
                    blocker,
                    "the configured iPhone disconnected before the control relay started",
                );
            } else {
                self.phase(
                    "serving",
                    "runner",
                    "no permitted control relay tool is available",
                );
            }
            return die("the device layer relays over USB, or off the cable through the phone's encrypted CoreDevice Wi-Fi tunnel.\n   Neither is available: plug the iPhone in over USB (or keep it on the same network as this Mac so its tunnel\n   comes up); if it is connected, the iPhoneUse app is missing or too old to relay — reinstall it or run:\n   iphone-use upgrade. A plain LAN relay to the phone's address is unencrypted, so it stays disabled\n   unless IPU_RUNNER_ALLOW_LAN=1 is explicitly set for a trusted, isolated network.");
        };
        // Both relays start before either is checked: the control check and
        // the video's first frame used to run one after the other.
        if !pid::stop(
            &self.ctx,
            &self.ctx.mjpeg_relay_pid_file,
            &self.legacy.mjpeg,
            Role::Mjpeg,
        ) {
            return die(format!(
                "the prior video-relay PID record is not safe to stop; refusing to reuse TCP {mjpeg_port}"
            ));
        }
        if !pid::assert_port_free(&self.ctx, mjpeg_port) {
            return die(format!(
                "TCP {mjpeg_port} must be free before starting the managed video relay"
            ));
        }
        let relay_pid_file = self.ctx.relay_pid_file.clone();
        let (relay_pid, desc) = self.start_relay(
            Role::Relay,
            runner_port,
            device_port,
            &phone_ip,
            &tool,
            &relay_pid_file,
            &relay_log,
        )?;
        ok(&format!("PID-verified control relay {relay_pid}: {desc}"));
        // Live video: the runner's MJPEG stream on the device's :9100, in the
        // same XCUITest session as control.
        let mjpeg_log = self.rel("runner-mjpeg-relay.log");
        let _ = std::fs::write(&mjpeg_log, b"");
        let mjpeg_pid_file = self.ctx.mjpeg_relay_pid_file.clone();
        let (mjpeg_pid, mjpeg_desc) = self.start_relay(
            Role::Mjpeg,
            mjpeg_port,
            MJPEG_DEVICE_PORT,
            &phone_ip,
            &tool,
            &mjpeg_pid_file,
            &mjpeg_log,
        )?;
        ok(&format!(
            "PID-verified video relay {mjpeg_pid}: {mjpeg_desc}"
        ));
        // The first video frame is checked off the critical path: control
        // works without video, and the daemon now prefers the runner's H.264
        // stream anyway, so a slow first MJPEG frame is a warning, not a
        // failed round that relaunches the runner.
        spawn_video_first_frame_check(mjpeg_port, mjpeg_log.clone(), self.ctx.runner_auth());
        let target_url = format!("http://127.0.0.1:{runner_port}");
        // The runner already answered on the phone; a relay that cannot reach
        // it yet is usually the tunnel switching paths (usbmuxd <-> network).
        // Probe again and restart the relay once before giving up: failing
        // here relaunches the runner, and on a passcode phone every launch
        // needs a person to type the passcode.
        let status_url = format!("{target_url}/status");
        let auth = self.ctx.runner_auth();
        let mut failures = 0u32;
        let answered = recover_relay(
            || {
                let answered = sys::runner_ok(&status_url, Duration::from_secs(5), &auth);
                if !answered {
                    failures += 1;
                    if failures == 1 {
                        warn("the device runner is serving but did not answer through the relay yet; retrying (the tunnel may be switching between USB and network)");
                    }
                }
                Ok(answered)
            },
            || {
                if !pid::stop(
                    &self.ctx,
                    &self.ctx.relay_pid_file,
                    &self.legacy.relay,
                    Role::Relay,
                ) || !pid::assert_port_free(&self.ctx, runner_port)
                {
                    return Ok(false);
                }
                let (relay_pid, desc) = self.start_relay(
                    Role::Relay,
                    runner_port,
                    device_port,
                    &phone_ip,
                    &tool,
                    &relay_pid_file,
                    &relay_log,
                )?;
                ok(&format!("Restarted the control relay {relay_pid}: {desc}"));
                Ok(true)
            },
            proc::sleep,
        )?;
        if !answered {
            return die(format!(
                "relay up but the device runner is not answering through it — check {}",
                relay_log.display()
            ));
        }
        ok(&format!("device runner reachable at {target_url}"));
        Ok(target_url)
    }

    // ── the daemon ──────────────────────────────────────────────────────────

    /// Configure daemon endpoints; readiness is verified after startup.
    /// Restart only for settings it reads at startup: a restart drops every in-flight request,
    /// hold and owner lease.
    fn configure_daemon(&mut self, target_url: &str) -> Step<DaemonEndpoint> {
        let ctx = self.ctx.clone();
        let label = ctx.instance.daemon_label.clone();
        let mjpeg_url = format!("http://127.0.0.1:{}", ctx.mjpeg_port);
        if !ctx.daemon_plist.is_file() {
            warn("daemon LaunchAgent not found; the runner can be verified, but the product daemon cannot be started");
            println!(
                "    IPHONE_USE_BACKEND=direct IPHONE_USE_RUNNER_URL={target_url} IPHONE_USE_RUNNER_MJPEG_URL={mjpeg_url} iphone-use serve"
            );
            return Ok(DaemonEndpoint {
                port: "44321".into(),
                http_ready: false,
            });
        }
        info("Configuring the iphone-use daemon for the direct backend");
        let Some(was_disabled) = launchd::disabled_state(&ctx, &label) else {
            return die("could not snapshot the daemon's launchd disabled policy");
        };
        self.daemon.was_disabled = was_disabled;
        if !copy_preserving(&ctx.daemon_plist, &self.daemon.rollback) {
            return die("could not back up the daemon plist before changing its backend");
        }
        self.daemon.was_loaded = launchd::loaded(&ctx, &label);
        self.daemon.active = true;
        let staged = PathBuf::from(format!(
            "{}.install.{}",
            ctx.daemon_plist.display(),
            std::process::id()
        ));
        if !copy_preserving(&ctx.daemon_plist, &staged) {
            return die("could not stage the daemon plist for an atomic update");
        }
        self.daemon.staged = Some(staged.clone());
        {
            use std::os::unix::fs::PermissionsExt as _;
            if std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o600)).is_err() {
                return die("could not secure the staged daemon plist");
            }
        }
        if !plist_buddy(&staged, "Print :EnvironmentVariables") {
            plist_buddy(&staged, "Add :EnvironmentVariables dict");
        }
        let current = |key: &str| sys::plist_env(&staged, key);
        let mut changed: Vec<&str> = Vec::new();
        if current("IPHONE_USE_BACKEND") != "direct" {
            changed.push("IPHONE_USE_BACKEND");
        }
        if current("IPHONE_USE_UDID") != ctx.udid {
            changed.push("IPHONE_USE_UDID");
        }
        if current("IPHONE_USE_RUNNER_URL") != target_url {
            changed.push("IPHONE_USE_RUNNER_URL");
        }
        if current("IPHONE_USE_RUNNER_MJPEG_URL") != mjpeg_url {
            changed.push("IPHONE_USE_RUNNER_MJPEG_URL");
        }
        if current("IPHONE_USE_RUNNER_MANAGED") != "true" {
            changed.push("IPHONE_USE_RUNNER_MANAGED");
        }
        // A per-phone Xcode reaches the daemon's own devicectl/xcrun calls
        // through its environment, which it reads at startup.
        let want_dir = ctx
            .developer_dir
            .as_ref()
            .map(|d| d.to_string_lossy().into_owned())
            .unwrap_or_default();
        if current("DEVELOPER_DIR") != want_dir {
            changed.push("DEVELOPER_DIR");
        }
        let needs_restart = !changed.is_empty();
        if current("IPU_RUNNER_ALLOW_LAN") != ctx.allow_lan {
            changed.push("IPU_RUNNER_ALLOW_LAN");
        }
        if current("IPU_RUNNER_TRANSPORT") != ctx.transport {
            changed.push("IPU_RUNNER_TRANSPORT");
        }
        let config_changed = !changed.is_empty();
        if config_changed {
            for (key, value) in [
                ("IPHONE_USE_BACKEND", "direct"),
                ("IPHONE_USE_UDID", ctx.udid.as_str()),
                ("IPHONE_USE_RUNNER_URL", target_url),
                ("IPHONE_USE_RUNNER_MJPEG_URL", mjpeg_url.as_str()),
                ("IPHONE_USE_RUNNER_MANAGED", "true"),
                ("IPU_RUNNER_ALLOW_LAN", ctx.allow_lan.as_str()),
                ("IPU_RUNNER_TRANSPORT", ctx.transport.as_str()),
            ] {
                plist_set_env(&staged, key, value);
            }
            if want_dir.is_empty() {
                plist_buddy(&staged, "Delete :EnvironmentVariables:DEVELOPER_DIR");
            } else {
                plist_set_env(&staged, "DEVELOPER_DIR", &want_dir);
            }
            ok(&format!(
                "daemon plist set to managed direct + fixed device + runner control/video endpoints (changed: {})",
                changed.join(" ")
            ));
        } else {
            ok("daemon plist already has the managed direct + fixed device + runner endpoint configuration");
        }
        if !plist_lints(&staged) {
            return die("staged daemon LaunchAgent plist is invalid after configuration");
        }
        if config_changed {
            self.daemon.touched = true;
            if std::fs::rename(&staged, &ctx.daemon_plist).is_err() {
                return die("could not atomically install the configured daemon plist");
            }
        } else {
            let _ = std::fs::remove_file(&staged);
        }
        self.daemon.staged = None;
        if needs_restart || !launchd::loaded(&ctx, &label) {
            self.daemon.touched = true;
            launchd::bootout(&ctx, &label);
            if !launchd::wait_gone(&ctx, &label) {
                return die("daemon LaunchAgent did not finish stopping");
            }
            launchd::enable(&ctx, &label);
            if !launchd::bootstrap(&ctx, &ctx.daemon_plist) {
                return die("the configured daemon LaunchAgent could not be bootstrapped");
            }
        }
        let loaded = launchd::loaded(&ctx, &label);
        if loaded {
            ok("daemon LaunchAgent job loaded");
        } else {
            warn("daemon LaunchAgent loaded state could not be verified");
        }
        let mut port = sys::plist_env(&ctx.daemon_plist, "IPHONE_USE_PORT");
        if port.is_empty() {
            port = "44321".into();
        }
        let mut http_ready = false;
        if loaded {
            for _ in 0..10 {
                if sys::http_get(&format!("http://127.0.0.1:{port}/"), Duration::from_secs(2))
                    .is_some()
                {
                    http_ready = true;
                    break;
                }
                proc::sleep(Duration::from_millis(500))?;
            }
            if http_ready {
                ok(&format!(
                    "daemon HTTP endpoint verified on 127.0.0.1:{port}"
                ));
            } else {
                warn("daemon job is loaded, but its HTTP endpoint is not verified; check its error log");
            }
        }
        Ok(DaemonEndpoint { port, http_ready })
    }

    /// Under launchd this run IS the supervisor: verify it is loaded and owns
    /// the runner and both relays.
    fn verify_supervision(&mut self, target_url: &str) -> Step {
        let ctx = &self.ctx;
        let runner_port = valid_port(&ctx.runner_port).unwrap_or(8100);
        let mjpeg_port = valid_port(&ctx.mjpeg_port).unwrap_or(9100);
        let verified = launchd::loaded(ctx, &ctx.instance.runner_label)
            && pid::validate(
                ctx,
                &ctx.runner_pid_file,
                &self.legacy.runner,
                Role::Runner,
                false,
            )
            .is_some()
            && pid::verify_loopback_listener(
                ctx,
                &ctx.relay_pid_file,
                &self.legacy.relay,
                Role::Relay,
                runner_port,
            )
            && pid::verify_loopback_listener(
                ctx,
                &ctx.mjpeg_relay_pid_file,
                &self.legacy.mjpeg,
                Role::Mjpeg,
                mjpeg_port,
            )
            && sys::runner_ok(
                &format!("{target_url}/status"),
                Duration::from_secs(4),
                &self.ctx.runner_auth(),
            );
        if !verified {
            self.phase(
                "supervisor-fail",
                "runner",
                "the device runner is reachable but launchd supervision is unverified",
            );
            return die("the device runner endpoint is up, but dedicated launchd supervision could not be verified");
        }
        Ok(())
    }

    /// Poll the daemon's own `/agent/status` until it reaches the runner.
    /// `runner:true` is the setup verdict; `drivable:true` (unlocked, automation
    /// granted) is only waited for briefly — a locked phone is a runtime hint,
    /// never a reason to tear a healthy runner down.
    fn verify_product(&mut self, daemon: &DaemonEndpoint) -> Step {
        if !daemon.http_ready {
            return Ok(());
        }
        let env_number = |key: &str, default: u32| {
            std::env::var(key)
                .ok()
                .and_then(|v| v.parse::<u32>().ok())
                .unwrap_or(default)
        };
        let max_tries = env_number("DAEMON_STATUS_MAX_TRIES", 120);
        let grace = env_number("DAEMON_REACHABLE_GRACE_TRIES", 20);
        let mut token = sys::plist_env(&self.ctx.daemon_plist, "IPHONE_USE_AGENT_TOKEN");
        if token.is_empty() {
            token = sys::plist_env(&self.ctx.daemon_plist, "IPHONE_USE_PASSWORD");
        }
        let handoff_after = env_number("DAEMON_HANDOFF_AFTER_TRIES", 20);
        let url = format!("http://127.0.0.1:{}/agent/status", daemon.port);
        let mut verdict = Verdict::Down;
        let mut status = serde_json::Value::Null;
        let mut reachable_tries = 0;
        let mut down_tries = 0;
        let mut handoff_error: Option<String> = None;
        let mut handed_off = false;
        let mut ready = false;
        for _ in 0..max_tries {
            let body = if token.is_empty() {
                sys::http_get(&url, Duration::from_secs(2))
            } else {
                sys::http_get_auth(&url, Duration::from_secs(2), &token)
            };
            status = body
                .and_then(|(_, body)| serde_json::from_slice(&body).ok())
                .unwrap_or(serde_json::Value::Null);
            verdict = Verdict::of(&status);
            if verdict == Verdict::Drivable {
                ready = true;
                break;
            }
            if verdict == Verdict::Reachable {
                reachable_tries += 1;
                if reachable_tries >= grace {
                    ready = true;
                    break;
                }
            }
            // The runner answered setup's own signed probe through the relay
            // moments ago, so a daemon that still reports it down is holding
            // state from the runner before. Ask it once to drop that state
            // and probe again; its answer names the cause if it still fails.
            if verdict == Verdict::Down {
                down_tries += 1;
                if !handed_off && down_tries >= handoff_after {
                    handed_off = true;
                    handoff_error = self.handoff_to_daemon(&daemon.port, &token);
                }
            }
            proc::sleep(Duration::from_millis(500))?;
        }
        token.clear();
        let locked = status.get("runner_locked") == Some(&serde_json::Value::Bool(true));
        if !ready {
            let cause = handoff_error
                .as_deref()
                .map(|error| format!(": {error}"))
                .unwrap_or_default();
            self.phase(
                "daemon-fail",
                "runner",
                &format!("daemon never reached the device runner after a verified handoff{cause}"),
            );
            return die(format!(
                "the device runner, relays, and launchd supervision are verified, but the daemon did not report runner=true within {}s{cause}.\n   Inspect: ~/Library/Logs/iPhoneUse/iphone-use.log",
                max_tries / 2
            ));
        }
        if verdict == Verdict::Drivable {
            ok("daemon product status verified: drivable=true");
        } else if locked {
            ok("daemon product status verified: device runner reachable through the relays");
            warn("the iPhone is locked — unlock it once; the daemon keeps probing and reports drivable=true as soon as the runner can act");
        } else {
            ok("daemon product status verified: device runner reachable through the relays");
            warn("the device runner answers but cannot act yet (drivable=false) — keep the iPhone unlocked and awake; the daemon keeps probing");
        }
        Ok(())
    }

    /// `POST /agent/runner-handoff`: the daemon drops what it knows about the
    /// previous runner and probes the one setup just verified. Returns why
    /// the daemon still cannot reach it, if it cannot.
    fn handoff_to_daemon(&self, port: &str, token: &str) -> Option<String> {
        let url = format!("http://127.0.0.1:{port}/agent/runner-handoff");
        warn("the daemon still reports the device runner down; asking it to drop its state from the previous runner");
        let Some((code, body)) = sys::http_post_auth(&url, Duration::from_secs(60), token) else {
            let error = "the daemon did not answer the runner handoff".to_string();
            warn(&error);
            return Some(error);
        };
        let answer: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
        if code == 404 {
            // A daemon older than this setup: nothing to ask it.
            return None;
        }
        if answer.get("up") == Some(&serde_json::Value::Bool(true)) {
            ok("the daemon reaches the device runner after dropping its old state");
            return None;
        }
        let error = answer
            .get("error")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| format!("runner handoff answered HTTP {code}"));
        warn(&format!(
            "the daemon cannot reach the device runner: {error}"
        ));
        Some(error)
    }

    fn summary(&self, url: &str, target_url: &str, daemon: &DaemonEndpoint, source_hash: &str) {
        let ctx = &self.ctx;
        println!("\n{BOLD}━━━ Device layer verified ━━━{RST}");
        println!("  Runner    : {url} (on-phone), {target_url} (verified relay)");
        println!(
            "  Supervisor: {} (job, runner, and /status verified)",
            launchd::service(ctx, &ctx.instance.runner_label)
        );
        println!(
            "  Video     : http://127.0.0.1:{} (startup stream + relay ownership verified)",
            ctx.mjpeg_port
        );
        if daemon.http_ready {
            println!("  Daemon    : http://127.0.0.1:{} (verified)", daemon.port);
        } else {
            println!(
                "  Daemon    : not HTTP-verified; inspect ~/Library/Logs/iPhoneUse/iphone-use.err"
            );
        }
        println!(
            "  Try       : curl -H \"Authorization: Bearer $PW\" http://127.0.0.1:{}/agent/elements",
            daemon.port
        );
        println!("  Stop      : {} stop", ctx.self_install.display());
        println!(
            "  Pause     : {} pause  (give the phone back without auto-restart)",
            ctx.self_install.display()
        );
        println!("  Resume    : {} resume", ctx.self_install.display());
        println!(
            "  Source    : {} (sha256 {})",
            ctx.runner_src.display(),
            &source_hash[..12.min(source_hash.len())]
        );
        println!("  Signing   : free Apple ID profiles may expire after 7 days; re-run setup when needed.");
        super::term::flush();
    }

    // ── KeepAlive: hold while healthy ───────────────────────────────────────

    fn endpoint_locked(&self) -> bool {
        sys::runner_get(
            &format!("http://127.0.0.1:{}/wda/locked", self.ctx.runner_port),
            Duration::from_secs(3),
            &self.ctx.runner_auth(),
        )
        .filter(|(status, _)| *status < 400)
        .and_then(|(_, body)| serde_json::from_slice::<serde_json::Value>(&body).ok())
        .is_some_and(|value| value.get("value") == Some(&serde_json::Value::Bool(true)))
    }

    /// The installed runner's profile is a free-account one due for renewal,
    /// no session holds the phone, and the phone is unlocked (a locked phone
    /// cannot launch the rebuilt runner, so it would only trade a working
    /// runner for a wait).
    fn free_profile_renewal_due(&self) -> bool {
        let app = self.ctx.runner_products_dir.join(RUNNER_APP_NAME);
        runner::free_profile_due(&app, retry::now())
            && owner::current(&self.ctx).is_none()
            && !self.endpoint_locked()
    }

    /// Stay alive while the runner and both relays do; launchd sees the exit
    /// and rebuilds. A single unanswered `/status` cannot tell a busy runner
    /// from a dead one, so three failures among the last five probes count
    /// (a window, so a runner answering every other time is still caught). A
    /// probe also reads the screen lightly every third cycle, and every cycle
    /// once something failed: a runner that answers `/status` but cannot read
    /// is replaced even under another session's lease. A dead process or a
    /// vanished listener ends the hold at once.
    pub fn hold(&mut self) -> Step {
        if !self.ctx.keepalive {
            return Ok(());
        }
        info("KeepAlive mode: holding while the PID-verified runner and relays stay healthy");
        const MAX_FAILURES: u32 = ProbeCount::MAX;
        let runner_port = valid_port(&self.ctx.runner_port).unwrap_or(8100);
        let mjpeg_port = valid_port(&self.ctx.mjpeg_port).unwrap_or(9100);
        let status_url = format!("http://127.0.0.1:{runner_port}/status");
        // Only the root element: proof the runner can read at all, at the
        // same small cost on a heavy screen as on a light one.
        let read_url = format!(
            "http://127.0.0.1:{runner_port}/source?{}",
            crate::runner::MINIMAL_READ_QUERY
        );
        let mut cycle: u64 = 0;
        let mut failures = 0;
        let mut probes = ProbeCount::default();
        let mut away = AwayGate::default();
        let mut relay_restarts: Vec<Instant> = Vec::new();
        let mut warned_owner = false;
        // A free Apple ID's runner profile lasts 7 days. Replace the runner
        // while the phone is free and unlocked, before it lapses, instead of
        // leaving the next reconnect to find it expired.
        const RENEW_CHECK: Duration = Duration::from_secs(30 * 60);
        let mut renew_checked = Instant::now();
        // Include this launch’s verification logs: revocation can happen
        // before the hold loop starts. Only this launch can say iOS took UI
        // automation away (see [`runner::log_shows_automation_revoked`]).
        let mut log_mark = self.runner_log_mark;
        let cause = loop {
            // xcodebuild appends to the runner log for as long as the runner
            // lives; it is only truncated at the next launch.
            crate::logcap::cap_file(
                &self.ctx.run_log,
                crate::logcap::CAP_BYTES,
                crate::logcap::KEEP_TAIL,
                crate::logcap::KEEP_ROTATED,
            );
            if renew_checked.elapsed() >= RENEW_CHECK {
                renew_checked = Instant::now();
                if self.free_profile_renewal_due() {
                    break "renew";
                }
            }
            if pid::validate(
                &self.ctx,
                &self.ctx.runner_pid_file,
                &self.legacy.runner,
                Role::Runner,
                false,
            )
            .is_none()
            {
                // An iOS 15/16 runner ends with its launcher (and, started over USB, with
                // the cable): hardware, iPhone 12 mini on iOS 15.4.1.
                break "runner";
            }
            // Both volume keys end UI automation but not the runner: it keeps
            // answering /status and a root-only read, so only its log tells.
            if runner::log_shows_automation_revoked(&self.ctx.run_log, log_mark) {
                if !self.endpoint_locked() {
                    break "revoked";
                }
                // A locked phone refuses the same way; that is the lock
                // path's to handle. Look again only at what comes next.
                log_mark = runner::log_len(&self.ctx.run_log);
            }
            if !pid::verify_loopback_listener(
                &self.ctx,
                &self.ctx.relay_pid_file,
                &self.legacy.relay,
                Role::Relay,
                runner_port,
            ) || !pid::verify_loopback_listener(
                &self.ctx,
                &self.ctx.mjpeg_relay_pid_file,
                &self.legacy.mjpeg,
                Role::Mjpeg,
                mjpeg_port,
            ) {
                // The runner is alive: rebuild only the relays, so whoever is
                // driving the phone keeps its runner and test session. At most
                // three times in ten minutes; past that, a full rebuild.
                relay_restarts.retain(|at| at.elapsed() < Duration::from_secs(600));
                if relay_restarts.len() >= 3 || self.phone_url.is_empty() {
                    break "relay";
                }
                relay_restarts.push(Instant::now());
                warn("a runner relay stopped listening while the runner stayed alive — restarting the relays only");
                let url = self.phone_url.clone();
                self.relays(&url)?;
                ok("relays restored; the runner kept running");
                failures = 0;
                probes = ProbeCount::default();
                continue;
            }
            // `/status` is answered off the runner's main thread and says
            // whether main is still on a request (a heavy screen's tree read
            // can take ~30 s). A read now would only queue behind it.
            let status = runner_status(&status_url, &self.ctx.runner_auth());
            let answered = status.is_some();
            let busy_ms = status.flatten();
            // A pulled cable looks like a dead runner from here. Ask whether
            // the phone is still attached before counting a miss: an absent
            // phone is `not_connected`, never a runner failure to rebuild.
            // An iOS 15/16 phone is only "here" on the cable: CoreDevice never
            // lists it, and the runner cannot be started again over Wi-Fi.
            let legacy = self.legacy_ios.is_some();
            let presence = || {
                if legacy {
                    if self.legacy_on_usb() {
                        checks::Presence::Present
                    } else {
                        checks::Presence::Absent
                    }
                } else {
                    checks::presence(&self.ctx.udid)
                }
            };
            match away.on_probe(answered, presence) {
                AwayStep::Away { first } => {
                    if first {
                        warn("the iPhone left this Mac while its runner was held; waiting for it to come back (nothing is rebuilt)");
                        self.phase("waiting", "not_connected", NOT_CONNECTED_MESSAGE);
                    }
                    failures = 0;
                    probes = ProbeCount::default();
                    proc::sleep(Duration::from_secs(2))?;
                    continue;
                }
                AwayStep::Count { cleared } => {
                    if cleared {
                        ok("the iPhone is connected to this Mac again; holding its runner");
                        self.phase("ready", "", "device runner and launchd supervisor verified");
                        probes = ProbeCount::default();
                    }
                }
            }
            // `/status` alone cannot see a runner that answers it but can no
            // longer read the screen. Read lightly every third cycle (~30 s),
            // and every cycle while anything in the window looks wrong.
            cycle += 1;
            let probe = if !answered {
                Probe::StatusMiss
            } else if crate::runner::busy_working(busy_ms) {
                Probe::Busy
            } else if (cycle.is_multiple_of(3) || probes.suspicious())
                && !runner_reads(&read_url, &self.ctx.runner_auth())
            {
                // A minimal read that failed while the runner is working on
                // something else is still that something being slow.
                let after = runner_status(&status_url, &self.ctx.runner_auth()).flatten();
                if crate::runner::busy_working(after) {
                    Probe::Busy
                } else {
                    Probe::ReadFail
                }
            } else {
                Probe::Ok
            };
            let rebuild = probes.record(probe);
            failures = probes.failures;
            if rebuild && probes.half_dead() {
                // A runner that cannot read the screen is of no use to whoever
                // holds the phone either, so this replaces it even under
                // another session's lease (unlike a slow /status below).
                if let Some(lease) =
                    owner::foreign(owner::current(&self.ctx), owner::caller().as_deref())
                {
                    warn(&format!(
                        "session \"{}\" holds the phone, but its runner cannot read the screen; replacing it",
                        lease.owner
                    ));
                }
                break "half_dead";
            }
            if probe == Probe::Busy {
                info(&format!(
                    "the device runner is busy on a slow request ({} ms; a heavy screen read); not counted as a failure",
                    busy_ms.unwrap_or(0)
                ));
            }
            if probe == Probe::ReadFail {
                info(&format!(
                    "the device runner answered /status but a screen read failed ({failures}/{MAX_FAILURES} of the last {} probes); holding",
                    ProbeCount::WINDOW
                ));
            }
            if !answered {
                if rebuild {
                    // A slow runner under another session's lease is that
                    // session's to wait for, not ours to replace.
                    if let Some(lease) =
                        owner::foreign(owner::current(&self.ctx), owner::caller().as_deref())
                    {
                        if !warned_owner {
                            warn(&format!(
                                "the device runner missed /status {failures} of the last {} probes, but session \"{}\" holds the phone; not replacing the runner it is using",
                                ProbeCount::WINDOW,
                                lease.owner
                            ));
                            warned_owner = true;
                        }
                        failures = 0;
                        probes = ProbeCount::default();
                        proc::sleep(Duration::from_secs(10))?;
                        continue;
                    }
                    break "unreachable";
                }
                info(&format!(
                    "the device runner did not answer /status within 4s ({failures}/{MAX_FAILURES} of the last {} probes); the runner and relays are alive, so holding",
                    ProbeCount::WINDOW
                ));
            }
            proc::sleep(Duration::from_secs(10))?;
        };
        // hold observed revocation without a confirmed lock. A failed lock
        // probe is inconclusive; a later disconnect must not erase the
        // conservative park and permit automatic reconnect.
        if cause == "revoked" {
            return self.park_on_phone(crate::phone_exit::Reason::Exited);
        }
        // An unplugged phone takes its runner down with it. Nothing can be
        // rebuilt until it is back, so say so and wait instead.
        let absent = if self.legacy_ios.is_some() {
            !self.legacy_on_usb() && !legacy_reachable_over_wifi(&self.ctx)
        } else {
            checks::presence(&self.ctx.udid) == checks::Presence::Absent
        };
        if absent {
            warn(&format!(
                "the device runner went away with the iPhone ({cause}); waiting for the phone to come back"
            ));
            self.phase("waiting", "not_connected", NOT_CONNECTED_MESSAGE);
            self.failure_kind = Kind::NotConnected;
            for (file, legacy, role) in [
                (&self.ctx.mjpeg_relay_pid_file, &self.legacy.mjpeg, Role::Mjpeg),
                (&self.ctx.relay_pid_file, &self.legacy.relay, Role::Relay),
                (&self.ctx.runner_pid_file, &self.legacy.runner, Role::Runner),
            ] {
                pid::stop(&self.ctx, file, legacy, role);
            }
            return Err(Exit(1));
        }
        if runner::log_shows_lock(&self.ctx.run_log) || self.endpoint_locked()
            || (cause == "runner" && self.passcode_required() == Some(true))
        {
            return self.locked_retry();
        }
        // An iOS 15/16 runner ends with the connection that launched it, so
        // turning Wi-Fi off (or pulling the cable) ends it while the phone
        // stays here over the other path. That is a network change, not the
        // person ending the session: start again over the path that is up.
        let path_switch = if cause == "runner" {
            self.legacy_ios.as_ref().and_then(|legacy| {
                legacy_path_switch(
                    legacy.host.is_some(),
                    legacy_reachable_over_wifi(&self.ctx),
                    self.legacy_on_usb(),
                )
            })
        } else {
            None
        };
        // The person held both volume keys: iOS revoked UI automation (the
        // runner lives on, refused), or the runner process ended with the
        // phone here and unlocked. Leave the phone to them; the next request
        // brings the runner back.
        if path_switch.is_none() {
            if let Some(reason) = runner_end_reason(
                cause,
                runner::log_shows_automation_revoked(&self.ctx.run_log, log_mark),
                runner::log_shows_connection_invalidated(&self.ctx.run_log, log_mark),
                runner::log_shows_runner_crash(&self.ctx.run_log, log_mark),
            ) {
                return self.park_on_phone(reason);
            }
        }
        match cause {
            _ if path_switch.is_some() => {
                let message = path_switch.unwrap_or_default();
                warn(message);
                self.phase("building", "", message);
            }
            "unreachable" => {
                warn(&format!(
                    "the device runner missed /status {failures} of the last {} probes while the runner and both relays stayed alive — rebuilding",
                    ProbeCount::WINDOW
                ));
                self.phase(
                    "building",
                    "",
                    &format!(
                        "the device runner missed {failures} of the last {} /status probes — rebuilding",
                        ProbeCount::WINDOW
                    ),
                );
            }
            "half_dead" => {
                warn(&format!(
                    "the device runner answers /status but {failures} of the last {} probes failed to read the screen — restarting it",
                    ProbeCount::WINDOW
                ));
                self.phase(
                    "building",
                    "",
                    "the device runner answers /status but cannot read the screen — restarting it",
                );
            }
            "relay" => warn(
                "the runner relay stopped listening — exiting so launchd KeepAlive rebuilds it",
            ),
            "renew" => {
                info(&format!(
                    "the runner's free Apple ID provisioning profile expires within {}h; the phone is free and unlocked, so rebuilding it with a fresh profile",
                    runner::PROFILE_RENEW_SECS / 3600
                ));
                self.phase(
                    "building",
                    "",
                    "renewing the runner's 7-day provisioning profile",
                );
            }
            _ => warn("the device runner exited — exiting so launchd KeepAlive rebuilds it"),
        }
        pid::stop(
            &self.ctx,
            &self.ctx.mjpeg_relay_pid_file,
            &self.legacy.mjpeg,
            Role::Mjpeg,
        );
        pid::stop(
            &self.ctx,
            &self.ctx.relay_pid_file,
            &self.legacy.relay,
            Role::Relay,
        );
        pid::stop(
            &self.ctx,
            &self.ctx.runner_pid_file,
            &self.legacy.runner,
            Role::Runner,
        );
        Err(Exit(1))
    }
}

/// An iOS 15/16 runner lives exactly as long as the connection that launched
/// it. When that path is gone and the other one is up, the runner ended
/// because the network changed: say which way it restarts. `None` leaves the
/// end to [`runner_end_reason`] (both paths up: something else ended it).
fn legacy_path_switch(launched_over_wifi: bool, wifi_up: bool, on_usb: bool) -> Option<&'static str> {
    match (launched_over_wifi, wifi_up, on_usb) {
        (true, false, true) => Some(
            "the Wi-Fi the device runner was started over went away (Wi-Fi off or another network) and the runner ended with it; restarting it over USB",
        ),
        (false, true, false) => Some(
            "the cable the device runner was started over was pulled and the runner ended with it; restarting it over Wi-Fi",
        ),
        _ => None,
    }
}

/// An invalidated connection or a crash does not prove operator intent. All
/// outcomes park; only their reported evidence differs. Explicit revocation
/// wins; a crash (#413) comes before an invalidated connection, which a crash
/// also leaves behind.
fn runner_end_reason(
    cause: &str,
    revoked: bool,
    invalidated: bool,
    crashed: bool,
) -> Option<crate::phone_exit::Reason> {
    use crate::phone_exit::Reason;
    match cause {
        "revoked" => Some(Reason::Exited),
        "runner" if revoked => Some(Reason::Exited),
        "runner" if crashed => Some(Reason::Crashed),
        "runner" if invalidated => Some(Reason::SessionInvalidated),
        "runner" => Some(Reason::Exited),
        _ => None,
    }
}

/// `/status` within 4 s: `None` when it did not answer below 400, else how
/// long the runner's main thread has been busy (see
/// [`crate::runner::status_busy_ms`]).
fn runner_status(url: &str, auth: &crate::runner_token::TokenSource) -> Option<Option<u64>> {
    let (code, body) = sys::runner_get(url, Duration::from_secs(4), auth)?;
    (code < 400).then(|| {
        serde_json::from_slice::<serde_json::Value>(&body)
            .ok()
            .and_then(|v| crate::runner::status_busy_ms(&v))
    })
}

/// A minimal screen read through the runner's relay: 2xx with a tree, not an
/// error envelope. The read is the root element only, but it still queues
/// behind whatever the runner's main thread is doing, hence the budget.
///
/// A 409 `foreground_unproven` also counts as a working read: the runner
/// answered and only could not prove the foreground app (an overlay, a
/// split screen). Restarting it would not change that (#447).
fn runner_reads(url: &str, auth: &crate::runner_token::TokenSource) -> bool {
    let Some((status, body)) = sys::runner_get(url, Duration::from_secs(15), auth) else {
        return false;
    };
    if status < 400 {
        return read_body_ok(&body);
    }
    reqwest::StatusCode::from_u16(status).is_ok_and(|status| {
        crate::runner::RunnerHttpError::from_body(
            "GET /source (minimal)",
            status,
            &String::from_utf8_lossy(&body),
        )
        .foreground_unproven()
    })
}

/// The runner at `status_url` refuses unsigned requests: an unsigned
/// `/status` gets 401, and the signed one reports `auth.required`. Only then
/// is a plain LAN relay to it safe by default. An older runner answers both
/// with 200 and no `auth`.
fn runner_enforces_auth(status_url: &str, auth: &crate::runner_token::TokenSource) -> bool {
    let refused = sys::http_get(status_url, Duration::from_secs(3))
        .is_some_and(|(status, _)| status == 401);
    if !refused {
        return false;
    }
    sys::runner_get(status_url, Duration::from_secs(3), auth)
        .filter(|(status, _)| *status == 200)
        .and_then(|(_, body)| serde_json::from_slice::<serde_json::Value>(&body).ok())
        .is_some_and(|v| v.pointer("/value/auth/required") == Some(&serde_json::Value::Bool(true)))
}

/// The body of a successful `/source` read: a JSON value that is not runner's
/// `{"value":{"error":…}}` envelope.
fn read_body_ok(body: &[u8]) -> bool {
    serde_json::from_slice::<serde_json::Value>(body).is_ok_and(|root| {
        root.get("value")
            .is_some_and(|value| value.get("error").is_none() && !value.is_null())
    })
}

pub enum RelayTool {
    Native(PathBuf),
    Iproxy(PathBuf),
    Socat(PathBuf),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verdict {
    /// The phone can act now.
    Drivable,
    /// The daemon reaches the runner; the phone cannot act yet.
    Reachable,
    Down,
}

impl Verdict {
    fn of(status: &serde_json::Value) -> Verdict {
        if status.get("drivable") == Some(&serde_json::Value::Bool(true)) {
            Verdict::Drivable
        } else if status.get("runner") == Some(&serde_json::Value::Bool(true)) {
            Verdict::Reachable
        } else {
            Verdict::Down
        }
    }
}

/// `http://host:port/` → (host, port text).
pub fn split_host_port(url: &str) -> (String, String) {
    let hostport = url.trim_start_matches("http://").trim_end_matches('/');
    let host = hostport.split(':').next().unwrap_or("").to_string();
    let port = hostport.rsplit(':').next().unwrap_or("").to_string();
    (host, port)
}

fn copy_preserving(from: &Path, to: &Path) -> bool {
    std::process::Command::new("cp")
        .arg("-p")
        .arg(from)
        .arg(to)
        .status()
        .is_ok_and(|status| status.success())
}

fn plist_buddy(plist: &Path, command: &str) -> bool {
    std::process::Command::new("/usr/libexec/PlistBuddy")
        .args(["-c", command])
        .arg(plist)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

pub fn plist_set_env(plist: &Path, key: &str, value: &str) {
    if !plist_buddy(plist, &format!("Set :EnvironmentVariables:{key} {value}")) {
        plist_buddy(
            plist,
            &format!("Add :EnvironmentVariables:{key} string {value}"),
        );
    }
}

pub fn plist_lints(plist: &Path) -> bool {
    std::process::Command::new("plutil")
        .arg("-lint")
        .arg(plist)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// Put a backup back over `target` (copy, mode, rename, compare).
pub fn restore_backup(backup: &Path, target: &Path, mode: u32) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    if !backup.is_file() {
        return false;
    }
    let temporary = PathBuf::from(format!(
        "{}.restore.{}",
        target.display(),
        std::process::id()
    ));
    let restored = copy_preserving(backup, &temporary)
        && std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(mode)).is_ok()
        && std::fs::rename(&temporary, target).is_ok()
        && std::fs::read(backup).ok() == std::fs::read(target).ok();
    if !restored {
        let _ = std::fs::remove_file(&temporary);
    }
    restored
}

// ── pure decisions (unit-tested below) ──────────────────────────────────────

/// `IPU_RUNNER_LOCK_WAIT_SECS`: whole seconds; anything else falls back to 300 with
/// a complaint instead of breaking the comparison.
pub fn lock_wait_limit(raw: Option<&str>) -> (u64, Option<String>) {
    match raw {
        None => (300, None),
        Some(value) if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) => {
            (value.parse().unwrap_or(300), None)
        }
        Some(value) => (
            300,
            Some(format!(
                "IPU_RUNNER_LOCK_WAIT_SECS='{value}' is not a whole number of seconds; using 300"
            )),
        ),
    }
}

/// The pre-launch lock wait: unlocked only after two explicit "no passcode
/// required" readings in a row. A failed read proves neither lock nor unlock
/// (on hardware, failed reads during a lock launched into "Unlock iPhone to
/// Continue").
#[derive(Debug, Default)]
pub struct UnlockWait {
    unlocked_reads: u32,
}

impl UnlockWait {
    /// Feed one reading (`Some(true)` = passcode required); `true` = unlocked.
    pub fn observe(&mut self, passcode_required: Option<bool>) -> bool {
        match passcode_required {
            Some(false) => self.unlocked_reads += 1,
            Some(true) => self.unlocked_reads = 0,
            None => {}
        }
        self.unlocked_reads >= 2
    }
}

/// #126: only when the SDK's major.minor is older than the phone's does a
/// code-74 refusal mean the Xcode is too old.
/// State-dir marker: an IDE-channel session failed over Wi-Fi. This records
/// the observed transport, not a permanent restriction or authentication cause.
/// Cleared when a runner next starts over
/// Wi-Fi. While it exists the daemon does not idle-release a runner that is
/// up over the Wi-Fi tunnel.
pub const WIFI_START_REFUSED_FILE: &str = "wifi-start-refused";

pub fn ide_refusal_blocker(transport: checks::Transport) -> &'static str {
    match transport {
        checks::Transport::Network => "wifi_automation_refused",
        checks::Transport::Usb | checks::Transport::Unknown => "automation_not_allowed",
    }
}

fn waited(wait: Option<u64>) -> String {
    wait.map(|secs| format!(" after waiting {secs} s"))
        .unwrap_or_default()
}

fn wifi_reuse_enabled() -> bool {
    std::env::var("IPU_RUNNER_WIFI_REUSE").as_deref() != Ok("0")
}

/// Why setup stops for a configured phone that is not on USB: with the tunnel
/// allowed, it has no live CoreDevice Wi-Fi tunnel either.
pub fn not_reachable_message(udid: &str, tunnel_allowed: bool) -> String {
    if tunnel_allowed {
        format!(
            "target {udid} is not on USB and has no CoreDevice Wi-Fi tunnel to this Mac.\n   Plug that iPhone in, or keep it unlocked on the same network as this Mac (it must have been paired over USB once);\n   a plain LAN relay to the phone's address is never used unless IPU_RUNNER_ALLOW_LAN=1."
        )
    } else {
        format!(
            "target {udid} is not currently connected over USB, and IPU_RUNNER_TRANSPORT=usb rules out its Wi-Fi tunnel.\n   Plug in that iPhone, or unset IPU_RUNNER_TRANSPORT to allow the encrypted CoreDevice Wi-Fi tunnel."
        )
    }
}

pub fn wifi_automation_message(wait: Option<u64>) -> String {
    format!(
        "the runner's IDE channel was not established over Wi-Fi (exit code 74{}). This does not prove a missing passcode or a permanent Wi-Fi restriction. Keep the phone unlocked and handle a prompt if one appears; if already authorized, inspect the CoreDevice tunnel and runner log. Starting by USB once is a recovery option; verify fresh reads after you unplug before relying on Wi-Fi",
        waited(wait)
    )
}

pub fn automation_message(wait: Option<u64>) -> String {
    format!(
        "the runner's IDE channel was not established (exit code 74{}) although this Xcode supports its iOS. This does not prove an unanswered passcode or Allow prompt. Keep the phone unlocked, check Settings › Developer › Enable UI Automation, and handle a prompt if one appears; if already authorized, inspect the CoreDevice connection and runner log",
        waited(wait)
    )
}

pub fn xcode_too_old_message(sdk: Option<&str>, device: Option<&str>) -> Option<String> {
    let sdk = checks::os_major_minor(sdk?);
    let device = checks::os_major_minor(device?);
    checks::version_lt(&sdk, &device).then(|| {
        format!(
            "iPhone runs iOS {device} but this Xcode's SDK is iOS {sdk} — install an Xcode that supports iOS {device} (a beta Xcode for a beta iOS)"
        )
    })
}

/// The phone's iOS is below the floor of the Xcode named by `xcode` (the
/// first line of `xcodebuild -version`) and that Xcode has no legacy
/// DeviceSupport for it. `None` when the versions are unknown or fine.
pub fn ios_too_old_message(
    xcode: &str,
    device: Option<&str>,
    legacy_support: bool,
) -> Option<String> {
    let device = device.filter(|version| checks::valid_os_version(version))?;
    let floor = checks::min_device_ios(xcode)?;
    if legacy_support || !checks::version_lt(device, floor) {
        return None;
    }
    if checks::version_lt(device, legacy_ios::MIN_IOS) {
        return Some(format!(
            "This iPhone runs iOS {device}; the device runner needs iOS 15 or later (iOS 15 and 16 work without an update). Update the iPhone (Settings → General → Software Update)"
        ));
    }
    let floor_major = floor.split('.').next().unwrap_or(floor);
    Some(format!(
        "This iPhone runs iOS {device}; {xcode} can only run the device runner on iOS {floor_major} or later. Update the iPhone (Settings → General → Software Update), or select an older Xcode with --xcode"
    ))
}

/// The holding loop's patience: three unanswered `/status` probes in a row
/// (~32 s) before a rebuild; one answer resets it.
#[derive(Debug, Default)]
pub struct ProbeCount {
    pub failures: u32,
    recent: std::collections::VecDeque<Probe>,
}

/// One KeepAlive health observation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Probe {
    /// `/status` answered and, when a read was tried, the read worked.
    Ok,
    /// `/status` did not answer in time.
    StatusMiss,
    /// `/status` answered but a minimal screen read failed while the
    /// runner was not busy: the "half dead" runner that answers status
    /// forever while every agent read errors.
    ReadFail,
    /// `/status` answered and reports the runner's main thread busy on a
    /// request (a heavy screen's tree read) for less than
    /// [`crate::runner::RUNNER_WEDGED_MS`]: slow, not broken. Neither a
    /// failure nor proof of health.
    Busy,
}

/// Whether the held phone is still attached, consulted only when `/status`
/// misses. A cable pull stops `/status` as surely as a dead runner does, but
/// the runner and relays come back on their own when the phone does, so an
/// absent phone is published as `not_connected` and kept out of the probe
/// window. Unknown presence counts as attached.
#[derive(Debug, Default)]
pub struct AwayGate {
    away: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum AwayStep {
    /// Count this probe as usual; `cleared` when the phone just came back.
    Count { cleared: bool },
    /// The phone is not attached: skip the probe; `first` on the first miss.
    Away { first: bool },
}

impl AwayGate {
    pub fn on_probe(
        &mut self,
        answered: bool,
        presence: impl FnOnce() -> checks::Presence,
    ) -> AwayStep {
        if !answered && presence() == checks::Presence::Absent {
            let first = !self.away;
            self.away = true;
            return AwayStep::Away { first };
        }
        let cleared = std::mem::take(&mut self.away);
        AwayStep::Count { cleared }
    }
}

impl ProbeCount {
    /// Failures among the last [`Self::WINDOW`] probes that trigger a rebuild.
    pub const MAX: u32 = 3;
    pub const WINDOW: usize = 5;

    /// Record one probe; `true` once [`Self::MAX`] of the last
    /// [`Self::WINDOW`] failed. A window, not a streak: a runner whose
    /// `/status` answers every other time used to reset a consecutive count
    /// forever and was never replaced.
    pub fn record(&mut self, probe: Probe) -> bool {
        if self.recent.len() == Self::WINDOW {
            self.recent.pop_front();
        }
        self.recent.push_back(probe);
        self.failures = self
            .recent
            .iter()
            .filter(|p| matches!(p, Probe::StatusMiss | Probe::ReadFail))
            .count() as u32;
        self.failures >= Self::MAX
    }

    /// `/status`-only form of [`Self::record`].
    pub fn observe(&mut self, answered: bool) -> bool {
        self.record(if answered {
            Probe::Ok
        } else {
            Probe::StatusMiss
        })
    }

    /// Any failure in the window (so reads are checked every cycle).
    pub fn suspicious(&self) -> bool {
        self.failures > 0
    }

    /// At least [`Self::MAX`] of the window are minimal reads that failed
    /// while `/status` answered and the runner was idle. One failed read
    /// among missed `/status` probes is a flaky link, not a runner that
    /// cannot read; a slow screen is [`Probe::Busy`] and never counts.
    pub fn half_dead(&self) -> bool {
        self.recent.iter().filter(|p| **p == Probe::ReadFail).count() as u32 >= Self::MAX
    }
}

/// A plain runner is enough only when this setup did not link the daemon.
/// A supervisor that launched a different product must not pass handoff.
fn handoff_daemon_ready(body: &[u8], expected: bool) -> bool {
    if !expected {
        return true;
    }
    let Ok(status) = serde_json::from_slice::<serde_json::Value>(body) else {
        return false;
    };
    let daemon = &status["value"]["daemon"];
    daemon["linked"] == true && daemon["state"] == "serving"
}

#[cfg(test)]
mod tests {
    #[test]
    fn interactive_missing_daemon_stops_before_preflight_or_state_changes() {
        let root = tempfile::tempdir().unwrap();
        let instance = crate::instance::Instance::derive("i13", root.path(), None).unwrap();
        let mut ctx = Ctx::paths(instance);
        ctx.udid = "00008110-001ABC".into();
        let mut setup = Setup::new(ctx.clone());
        assert!(setup.interactive().is_err());
        assert!(!ctx.state_dir().exists(), "no transition lock, script or setup state created");
        assert!(setup._interactive_guard.is_none());
        std::fs::create_dir_all(&ctx.daemon_plist).unwrap();
        assert!(Setup::new(ctx.clone()).interactive().is_err());
        assert!(!ctx.state_dir().exists(), "non-file daemon also stops before side effects");
    }

    #[test]
    fn a_relay_that_answers_late_is_kept_and_the_runner_is_not_relaunched() {
        use std::cell::Cell;
        // Answers on the third probe: after one relay restart, no failure.
        let (probes, restarts, slept) = (Cell::new(0), Cell::new(0), Cell::new(0u64));
        let answered = super::recover_relay(
            || {
                probes.set(probes.get() + 1);
                Ok(probes.get() >= 3)
            },
            || {
                restarts.set(restarts.get() + 1);
                Ok(true)
            },
            |wait| {
                slept.set(slept.get() + wait.as_secs());
                Ok(())
            },
        );
        assert_eq!(answered.ok(), Some(true));
        assert_eq!((probes.get(), restarts.get(), slept.get()), (3, 1, 5));

        // A first answer needs no wait and no restart.
        let restarts = Cell::new(0);
        let answered = super::recover_relay(
            || Ok(true),
            || {
                restarts.set(restarts.get() + 1);
                Ok(true)
            },
            |_| panic!("no wait"),
        );
        assert_eq!(answered.ok(), Some(true));
        assert_eq!(restarts.get(), 0);
    }

    #[test]
    fn a_relay_that_never_answers_gives_up_within_the_window() {
        use std::cell::Cell;
        let (probes, restarts, slept) = (Cell::new(0), Cell::new(0), Cell::new(0u64));
        let answered = super::recover_relay(
            || {
                probes.set(probes.get() + 1);
                Ok(false)
            },
            || {
                restarts.set(restarts.get() + 1);
                Ok(true)
            },
            |wait| {
                slept.set(slept.get() + wait.as_secs());
                Ok(())
            },
        );
        assert_eq!(answered.ok(), Some(false));
        assert_eq!((probes.get(), restarts.get()), (5, 1), "one restart, bounded probes");
        assert!(slept.get() <= 20, "bounded backoff: {}s", slept.get());

        // A relay that cannot be replaced safely ends the attempt.
        let probes = Cell::new(0);
        let answered = super::recover_relay(
            || {
                probes.set(probes.get() + 1);
                Ok(false)
            },
            || Ok(false),
            |_| Ok(()),
        );
        assert_eq!(answered.ok(), Some(false));
        assert_eq!(probes.get(), 2);
    }

    #[test]
    fn the_relay_says_which_path_it_takes() {
        assert_eq!(
            super::native_relay_desc(8100, false),
            "USB relay (usbmuxd) on 127.0.0.1:8100"
        );
        let tunnel = super::native_relay_desc(8100, true);
        assert!(tunnel.contains("Wi-Fi tunnel") && !tunnel.contains("usbmuxd"), "{tunnel}");
    }

    #[test]
    fn handoff_requires_the_linked_daemon_to_be_serving() {
        use super::handoff_daemon_ready as ready;
        assert!(ready(
            br#"{"value":{"daemon":{"linked":true,"state":"serving"}}}"#,
            true
        ));
        for body in [
            br#"{"value":{"daemon":{"linked":false}}}"#.as_slice(),
            br#"{"value":{"daemon":{"linked":true,"state":"failed"}}}"#,
            br#"{"value":{"daemon":{"linked":true,"state":"not_started"}}}"#,
            br#"{"value":{"ready":true}}"#,
            b"invalid",
        ] {
            assert!(!ready(body, true), "unexpectedly accepted {body:?}");
            assert!(ready(body, false), "plain runner setup stays compatible");
        }
    }

    #[test]
    fn an_ios_below_the_coredevice_floor_is_ios_too_old() {
        // Hardware: iPhone 12 mini, lockdownd ProductVersion 15.4.1, Xcode
        // 27.0 (devicectl shows only a bare ECID row, xctrace omits it).
        let message = super::ios_too_old_message("Xcode 27.0", Some("15.4.1"), false).unwrap();
        assert_eq!(
            message,
            "This iPhone runs iOS 15.4.1; Xcode 27.0 can only run the device runner on iOS 17 or later. Update the iPhone (Settings → General → Software Update), or select an older Xcode with --xcode"
        );
        assert!(!message.contains("USB") && !message.contains("WARP"));
        assert!(super::ios_too_old_message("Xcode 26.1", Some("16.7"), false).is_some());
        // Below the runner's own floor no path helps but an update.
        let ancient = super::ios_too_old_message("Xcode 27.0", Some("14.8"), false).unwrap();
        assert!(ancient.contains("iOS 15 or later"), "{ancient}");
        assert!(super::legacy_needs_asc_message("15.4.1").contains("IPU_RUNNER_ASC_KEY_PATH"));
        // At or above the floor, an Xcode without one, a legacy DeviceSupport
        // image, or an unreadable version never blocks.
        assert!(super::ios_too_old_message("Xcode 27.0", Some("17.0"), false).is_none());
        assert!(super::ios_too_old_message("Xcode 27.0", Some("27.2"), false).is_none());
        assert!(super::ios_too_old_message("Xcode 16.4", Some("15.4.1"), false).is_none());
        assert!(super::ios_too_old_message("Xcode 27.0", Some("15.4.1"), true).is_none());
        assert!(super::ios_too_old_message("Xcode 27.0", None, false).is_none());
        assert!(super::ios_too_old_message("Xcode 27.0", Some("garbage"), false).is_none());
        assert!(super::ios_too_old_message("", Some("15.4.1"), false).is_none());
    }

    use super::*;

    #[test]
    fn session_end_evidence_never_enables_automatic_rebuild() {
        use crate::phone_exit::Reason;
        assert_eq!(runner_end_reason("revoked", false, true, false), Some(Reason::Exited));
        // a lost launch path restarts over the other one instead of parking
        assert!(legacy_path_switch(true, false, true).unwrap().contains("over USB"));
        assert!(legacy_path_switch(false, true, false).unwrap().contains("over Wi-Fi"));
        assert_eq!(legacy_path_switch(true, true, true), None, "Wi-Fi still up: not a network change");
        assert_eq!(legacy_path_switch(false, true, true), None, "cable still in: not a network change");
        assert_eq!(legacy_path_switch(true, false, false), None, "both gone: absent, handled before");
        assert_eq!(runner_end_reason("runner", true, true, false), Some(Reason::Exited));
        assert_eq!(runner_end_reason("runner", false, false, false), Some(Reason::Exited));
        assert_eq!(runner_end_reason("runner", false, true, false), Some(Reason::SessionInvalidated));
        assert_eq!(runner_end_reason("unreachable", false, true, false), None);
        // #413: a watchdog kill is iOS's doing, not the person's; revocation still wins.
        assert_eq!(runner_end_reason("runner", false, false, true), Some(Reason::Crashed));
        assert_eq!(runner_end_reason("runner", false, true, true), Some(Reason::Crashed));
        assert_eq!(runner_end_reason("runner", true, false, true), Some(Reason::Exited));
        assert_eq!(runner_end_reason("unreachable", false, false, true), None);
    }

    #[test]
    fn already_started_supervisor_is_not_bootstrapped_again() {
        let enabled = std::cell::Cell::new(0);
        assert!(ensure_supervisor_started(
            || {
                enabled.set(enabled.get() + 1);
                true
            },
            || true,
            || panic!("recovery already started the staged label"),
        ));
        assert_eq!(enabled.get(), 1);
    }

    #[test]
    fn supervisor_start_accepts_a_bootstrap_race_only_after_readback() {
        let loaded = std::cell::Cell::new(false);
        let attempts = std::cell::Cell::new(0);
        assert!(ensure_supervisor_started(
            || true,
            || loaded.get(),
            || {
                attempts.set(attempts.get() + 1);
                loaded.set(true);
                false
            },
        ));
        assert_eq!(attempts.get(), 1);
        assert!(!ensure_supervisor_started(|| true, || false, || true));
        assert!(!ensure_supervisor_started(
            || false,
            || panic!("enable failed"),
            || panic!("enable failed"),
        ));
    }

    #[test]
    fn readiness_is_bound_to_the_supervisors_generation_and_product() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("status.json");
        let owner = |id: &str| status::Owner {
            path: path.clone(),
            run_id: id.into(),
            pid: 123,
            start: "fixture".into(),
        };
        let old = owner("old");
        let new = owner("new");
        let a = "a".repeat(64);
        let b = "b".repeat(64);
        let ready = status::Op::Phase {
            phase: "ready".into(),
            blocked: "".into(),
            message: "ready".into(),
        };
        status::publish(&old, &status::Op::BeginForSupervisor(a.clone())).unwrap();
        status::publish(&old, &status::Op::ProductKey("product".into())).unwrap();
        status::publish(&old, &ready).unwrap();
        assert_eq!(supervisor_ready(&path, &b, "product"), Ok(false));
        status::publish(&new, &status::Op::BeginForSupervisor(b.clone())).unwrap();
        assert_eq!(supervisor_ready(&path, &b, "product"), Ok(false));
        status::publish(&new, &ready).unwrap();
        assert!(
            supervisor_ready(&path, &b, "product")
                .unwrap_err()
                .contains("without product verification"),
            "old product proof must not survive Begin, and missing proof must fail immediately"
        );
        status::publish(&new, &status::Op::ProductKey("wrong".into())).unwrap();
        assert!(supervisor_ready(&path, &b, "product")
            .unwrap_err()
            .contains("different product"));
        status::publish(&new, &status::Op::ProductKey("product".into())).unwrap();
        assert_eq!(supervisor_ready(&path, &b, "product"), Ok(true));
        assert!(!status::publish(&old, &status::Op::ProductKey("wrong".into())).unwrap());
        assert_eq!(supervisor_ready(&path, &b, "product"), Ok(true));
        status::publish(&owner("generic"), &status::Op::Begin).unwrap();
        status::publish(&owner("generic"), &ready).unwrap();
        assert_eq!(supervisor_ready(&path, &b, "product"), Ok(false));
        std::fs::write(path.clone(), b"not JSON").unwrap();
        assert_eq!(supervisor_ready(&path, &b, "product"), Ok(false));
    }

    #[test]
    fn handoff_stops_only_on_this_attempts_own_storage_failure() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("status.json");
        let write = |generation: &str, phase: &str, blocked: &str| {
            std::fs::write(
                &path,
                serde_json::json!({
                    "supervisor_generation": generation,
                    "phase": phase,
                    "blocked_on": blocked,
                    "message": "the iPhone is out of storage (installing it needs 53 MB, 0 MB is free)",
                })
                .to_string(),
            )
            .unwrap();
        };
        // The sticky blocker from an earlier attempt, or this attempt still
        // building with it kept: not a reason to stop.
        write("old", "building-fail", "phone_storage_full");
        assert_eq!(supervisor_storage_full(&path, "new"), None);
        write("new", "building", "phone_storage_full");
        assert_eq!(supervisor_storage_full(&path, "new"), None);
        write("new", "building-fail", "runner");
        assert_eq!(supervisor_storage_full(&path, "new"), None);
        write("new", "building-fail", "phone_storage_full");
        assert!(supervisor_storage_full(&path, "new").unwrap().contains("53 MB"));
        std::fs::write(&path, b"not JSON").unwrap();
        assert_eq!(supervisor_storage_full(&path, "new"), None);
    }

    #[test]
    fn an_unreachable_target_names_the_tunnel_and_never_offers_the_lan_relay_as_the_fix() {
        let auto = not_reachable_message("00008110-001C18203AD2401E", true);
        assert!(auto.contains("no CoreDevice Wi-Fi tunnel"), "{auto}");
        assert!(auto.contains("unless IPU_RUNNER_ALLOW_LAN=1"), "{auto}");
        assert!(!auto.contains("slow Wi-Fi"), "{auto}");
        let usb = not_reachable_message("00008110-001C18203AD2401E", false);
        assert!(usb.contains("not currently connected over USB"), "{usb}");
        assert!(usb.contains("IPU_RUNNER_TRANSPORT=usb"), "{usb}");
    }

    #[test]
    fn host_and_port_from_the_runner_url() {
        assert_eq!(
            split_host_port("http://192.168.0.51:8100"),
            ("192.168.0.51".into(), "8100".into())
        );
        assert_eq!(
            split_host_port("http://127.0.0.1:8100/"),
            ("127.0.0.1".into(), "8100".into())
        );
    }

    #[test]
    fn supervisor_plist_values_are_escaped() {
        assert_eq!(xml_escape("/a&b/<x>.p8"), "/a&amp;b/&lt;x&gt;.p8");
    }

    #[test]
    fn lock_wait_limits() {
        assert_eq!(lock_wait_limit(None), (300, None));
        assert_eq!(lock_wait_limit(Some("45")), (45, None));
        let (limit, complaint) = lock_wait_limit(Some("five"));
        assert_eq!(limit, 300);
        assert!(complaint.unwrap().contains("not a whole number"));
        assert_eq!(lock_wait_limit(Some("")).0, 300);
    }

    #[test]
    fn unlocking_needs_two_explicit_readings_in_a_row() {
        let mut wait = UnlockWait::default();
        assert!(!wait.observe(Some(false)));
        assert!(wait.observe(Some(false)), "two unlocked readings in a row");
        let mut wait = UnlockWait::default();
        assert!(!wait.observe(Some(false)));
        assert!(!wait.observe(Some(true)), "a locked reading starts over");
        assert!(!wait.observe(Some(false)));
        assert!(!wait.observe(None), "an unreadable state is not an unlock");
        assert!(!wait.observe(None));
        assert!(wait.observe(Some(false)));
        let mut wait = UnlockWait::default();
        for _ in 0..10 {
            assert!(!wait.observe(None), "unreadable never counts as unlocked");
        }
    }

    #[test]
    fn ide_channel_failure_records_transport_without_inventing_a_cause() {
        assert_eq!(
            ide_refusal_blocker(checks::Transport::Network),
            "wifi_automation_refused"
        );
        assert_eq!(
            ide_refusal_blocker(checks::Transport::Usb),
            "automation_not_allowed"
        );
        assert_eq!(
            ide_refusal_blocker(checks::Transport::Unknown),
            "automation_not_allowed",
            "without evidence of Wi-Fi, preserve the generic failure"
        );
        let wifi = wifi_automation_message(Some(30));
        assert!(wifi.contains("over Wi-Fi"), "{wifi}");
        assert!(wifi.contains("by USB once"), "{wifi}");
        assert!(wifi.contains("after you unplug"), "{wifi}");
        assert!(wifi.contains("does not prove"), "{wifi}");
        assert!(wifi.contains("after waiting 30 s"), "{wifi}");
        let usb = automation_message(None);
        assert!(usb.contains("does not prove"), "{usb}");
        assert!(!usb.contains("after waiting"), "{usb}");
        for text in [wifi, usb, automation_message(Some(2))] {
            assert!(!text.contains("--"), "never a bypass flag: {text}");
            assert!(text.contains("if already authorized"), "{text}");
            assert!(text.contains("CoreDevice"), "{text}");
            assert!(!text.contains("nobody entered"), "{text}");
            assert!(!text.contains("about 20 s"), "{text}");
        }
    }

    #[test]
    fn xcode_is_too_old_only_when_the_phone_is_newer() {
        assert!(xcode_too_old_message(Some("27.0"), Some("27.2"))
            .unwrap()
            .contains("iOS 27.2"));
        assert!(xcode_too_old_message(Some("27.0"), Some("28.0")).is_some());
        assert!(
            xcode_too_old_message(Some("27.2"), Some("27.2")).is_none(),
            "matching: automation_not_allowed"
        );
        assert!(
            xcode_too_old_message(Some("27.0"), Some("27.0.1")).is_none(),
            "a patch gap is not too old"
        );
        assert!(xcode_too_old_message(Some("27.2"), Some("27.0")).is_none());
        assert!(
            xcode_too_old_message(None, Some("27.2")).is_none(),
            "unknown versions never fail"
        );
        assert!(xcode_too_old_message(Some("27.0"), None).is_none());
    }

    #[test]
    fn the_hold_rebuilds_after_three_failures_in_the_last_five_probes() {
        let mut probes = ProbeCount::default();
        assert!(!probes.observe(false));
        assert!(!probes.observe(false));
        assert!(!probes.observe(true), "two failures are not enough");
        assert!(
            probes.observe(false),
            "an answer no longer resets the count"
        );
        let mut healthy = ProbeCount::default();
        for _ in 0..10 {
            assert!(!healthy.observe(true), "a healthy runner is never rebuilt");
        }
        assert!(!healthy.suspicious());
    }

    #[test]
    fn a_flapping_status_is_still_caught() {
        // The field failure: answers every other probe. A streak counter never
        // got past 2; three of the last five fail by the fifth probe.
        let mut probes = ProbeCount::default();
        let pattern = [false, true, false, true, false];
        let verdicts: Vec<bool> = pattern.iter().map(|&a| probes.observe(a)).collect();
        assert_eq!(verdicts, [false, false, false, false, true]);
    }

    #[test]
    fn a_runner_that_answers_status_but_cannot_read_is_half_dead() {
        let mut probes = ProbeCount::default();
        assert!(!probes.record(Probe::ReadFail));
        assert!(
            probes.suspicious(),
            "a failed read makes the next cycles read too"
        );
        assert!(!probes.record(Probe::ReadFail));
        assert!(probes.record(Probe::ReadFail));
        assert!(probes.half_dead());
        let mut only_status = ProbeCount::default();
        for _ in 0..3 {
            only_status.observe(false);
        }
        assert!(
            !only_status.half_dead(),
            "status misses alone are not half dead"
        );
    }

    #[test]
    fn a_runner_busy_on_a_heavy_screen_is_never_half_dead() {
        // The field failure (iOS 27 Photos search grid): /status answers,
        // main is busy ~30 s on a tree read, every read behind it times out.
        // Busy probes are neither failures nor health, however many.
        let mut probes = ProbeCount::default();
        for _ in 0..20 {
            assert!(!probes.record(Probe::Busy), "a slow screen never rebuilds");
        }
        assert!(!probes.half_dead());
        assert!(!probes.suspicious(), "busy alone does not even count");
        // Busy probes between real read failures do not hide them.
        let mut probes = ProbeCount::default();
        let pattern = [Probe::ReadFail, Probe::Busy, Probe::ReadFail, Probe::ReadFail];
        let verdicts: Vec<bool> = pattern.iter().map(|p| probes.record(*p)).collect();
        assert_eq!(verdicts, [false, false, false, true]);
        assert!(probes.half_dead());
    }

    #[test]
    fn one_failed_read_among_status_misses_is_not_half_dead() {
        // It used to be: `half_dead` was "any ReadFail in the window", so a
        // flaky link (two /status misses) plus one slow read was restarted as
        // "cannot read the screen" even under another session's lease.
        let mut probes = ProbeCount::default();
        probes.record(Probe::StatusMiss);
        probes.record(Probe::ReadFail);
        assert!(probes.record(Probe::StatusMiss), "three failures still count");
        assert!(!probes.half_dead(), "but they are not three failed reads");
    }

    #[test]
    fn busy_status_bodies_are_read_from_the_runner() {
        use crate::runner::{busy_working, status_busy_ms, RUNNER_WEDGED_MS};
        let busy = serde_json::json!({"value": {"ready": true, "busy": true, "busyMs": 12_000}});
        assert_eq!(status_busy_ms(&busy), Some(12_000));
        assert!(busy_working(status_busy_ms(&busy)));
        let idle = serde_json::json!({"value": {"ready": true, "busy": false}});
        assert_eq!(status_busy_ms(&idle), None);
        let old_runner = serde_json::json!({"value": {"ready": true}});
        assert_eq!(status_busy_ms(&old_runner), None);
        let stuck = serde_json::json!({"value": {"busy": true, "busyMs": RUNNER_WEDGED_MS}});
        assert!(!busy_working(status_busy_ms(&stuck)), "stuck past the cap is not working");
    }

    #[test]
    fn the_hold_reads_only_the_root_element() {
        let query = crate::runner::MINIMAL_READ_QUERY;
        assert!(query.contains("max_depth=1"), "{query}");
        assert!(query.contains("max_nodes=1"), "{query}");
        assert!(query.contains("extension_calls=0"), "{query}");
    }

    /// Drive the hold's per-probe decision the way `hold` does: an away probe
    /// skips the window, a counted one is recorded. Returns (step, rebuild).
    fn hold_step(
        gate: &mut AwayGate,
        probes: &mut ProbeCount,
        answered: bool,
        presence: checks::Presence,
    ) -> (AwayStep, bool) {
        let step = gate.on_probe(answered, || presence);
        let rebuild = match step {
            AwayStep::Away { .. } => {
                *probes = ProbeCount::default();
                false
            }
            AwayStep::Count { cleared } => {
                if cleared {
                    *probes = ProbeCount::default();
                }
                probes.observe(answered)
            }
        };
        (step, rebuild)
    }

    #[test]
    fn a_pulled_cable_during_the_hold_is_not_connected_and_never_rebuilds() {
        use checks::Presence::{Absent, Present};
        let mut gate = AwayGate::default();
        let mut probes = ProbeCount::default();
        // The field run: ~54 s unplugged, a miss every probe.
        let mut steps = Vec::new();
        for _ in 0..10 {
            let (step, rebuild) = hold_step(&mut gate, &mut probes, false, Absent);
            assert!(!rebuild, "an absent phone is never a runner failure");
            steps.push(step);
        }
        assert_eq!(steps[0], AwayStep::Away { first: true }, "published once");
        assert!(steps[1..]
            .iter()
            .all(|s| *s == AwayStep::Away { first: false }));
        assert!(!probes.suspicious(), "absence leaves the window empty");
        // Plugged back in: the runner answers again and the blocker clears.
        let (step, rebuild) = hold_step(&mut gate, &mut probes, true, Present);
        assert_eq!(step, AwayStep::Count { cleared: true });
        assert!(!rebuild);
        let (step, _) = hold_step(&mut gate, &mut probes, true, Present);
        assert_eq!(
            step,
            AwayStep::Count { cleared: false },
            "cleared only once"
        );
    }

    #[test]
    fn a_runner_failure_with_the_phone_attached_still_counts() {
        use checks::Presence::{Present, Unknown};
        let mut gate = AwayGate::default();
        let mut probes = ProbeCount::default();
        assert!(!hold_step(&mut gate, &mut probes, false, Present).1);
        assert!(
            !hold_step(&mut gate, &mut probes, false, Unknown).1,
            "unknown presence counts as attached"
        );
        let (step, rebuild) = hold_step(&mut gate, &mut probes, false, Present);
        assert_eq!(step, AwayStep::Count { cleared: false });
        assert!(rebuild, "three misses with the phone present still rebuild");
    }

    #[test]
    fn an_answered_probe_never_asks_for_presence() {
        let mut gate = AwayGate::default();
        let step = gate.on_probe(true, || panic!("presence is only checked on a miss"));
        assert_eq!(step, AwayStep::Count { cleared: false });
    }

    /// Serve one canned answer per connection on a free loopback port.
    fn canned_runner(status: u16, body: &'static str) -> u16 {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf);
                let reply = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(reply.as_bytes());
            }
        });
        port
    }

    #[test]
    fn a_read_probe_sees_a_runner_that_cannot_read() {
        // The half-dead runner: it answers, but every tree read is an error.
        let broken = canned_runner(
            500,
            r#"{"value":{"error":"unknown error","message":"snapshot failed"}}"#,
        );
        let none = crate::runner_token::TokenSource::none();
        assert!(!runner_reads(
            &format!("http://127.0.0.1:{broken}/source?format=json"),
            &none
        ));
        let healthy = canned_runner(200, r#"{"value":{"type":"XCUIElementTypeApplication"}}"#);
        assert!(runner_reads(
            &format!("http://127.0.0.1:{healthy}/source?format=json"),
            &none
        ));
    }

    #[test]
    fn a_foreground_refusal_is_a_working_read() {
        // #447: the runner answered and only could not prove the app in
        // front. Counting that as a failed read restarted a working runner.
        let none = crate::runner_token::TokenSource::none();
        let reads = |status, body| {
            let port = canned_runner(status, body);
            runner_reads(&format!("http://127.0.0.1:{port}/source?format=json"), &none)
        };
        assert!(reads(
            409,
            r#"{"value":{"error":"foreground_unproven","message":"distributed hits do not prove the foreground app"}}"#
        ));
        assert!(!reads(409, r#"{"value":{"error":"unknown error","message":"x"}}"#));
        assert!(!reads(
            500,
            r#"{"value":{"error":"foreground_unproven","message":"x"}}"#
        ));
        assert!(!reads(409, "<html>"));
    }

    #[test]
    fn read_bodies() {
        assert!(read_body_ok(br#"{"value":{"type":"XCUIElementTypeApplication"}}"#));
        assert!(!read_body_ok(br#"{"value":{"error":"unknown error","message":"x"}}"#));
        assert!(!read_body_ok(br#"{"value":null}"#));
        assert!(!read_body_ok(b"<html>"));
    }

    #[test]
    fn verdicts() {
        assert_eq!(
            Verdict::of(&serde_json::json!({"drivable": true, "runner": true})),
            Verdict::Drivable
        );
        assert_eq!(
            Verdict::of(&serde_json::json!({"drivable": false, "runner": true, "managed_runner": true})),
            Verdict::Reachable
        );
        assert_eq!(
            Verdict::of(&serde_json::json!({"managed_runner": true, "runner_actionable": true})),
            Verdict::Down
        );
        assert_eq!(Verdict::of(&serde_json::Value::Null), Verdict::Down);
    }
}

// ── interactive setup (a person ran `iphone-use setup`) ───────────────────────

/// The runner supervisor as it was before an interactive setup took the
/// lifecycle over, so a failed setup can put it back exactly.
#[derive(Default)]
pub struct SupervisorTx {
    active: bool,
    prev_loaded: bool,
    prev_present: bool,
    prev_disabled: bool,
    rollback: PathBuf,
    staged: Option<PathBuf>,
}

/// The fixed copy of the setup script the supervisor runs, replaced by a
/// setup started from somewhere else (a checkout, a fresh install).
#[derive(Default)]
pub struct SelfInstallTx {
    replaced: bool,
    had_previous: bool,
    rollback: PathBuf,
}

impl Setup {
    /// `setup-native prebuild`, which the auto-update job runs after it
    /// upgraded this instance: build, validate, inject the icon into and
    /// record the runner product the next connect needs, so that connect
    /// reuses it instead of building while a person waits (every release
    /// replaces the on-phone daemon library, which is part of the product).
    ///
    /// It never touches the phone (no device lookup, developer services,
    /// install or launch), the daemon, the supervisor or the setup status
    /// file. It does nothing while the Mac is busy, while a setup attempt is
    /// working, or while another build holds the build lock; a setup that
    /// starts meanwhile waits for it and reuses what it recorded. Exit 0 when
    /// there is nothing to do or the product is recorded.
    pub fn run_prebuild(mut self) -> i32 {
        proc::install_signal_handlers();
        self.prebuild_only = true;
        match self.prebuild_product() {
            Ok(()) => 0,
            Err(Exit(code)) => code,
        }
    }

    fn prebuild_product(&mut self) -> Step {
        let skip = |why: &str| {
            info(&format!("Runner prebuild skipped: {why}"));
            Ok(())
        };
        if self.ctx.udid.is_empty() {
            return skip("this instance has no target iPhone yet");
        }
        if legacy_record_for(&self.ctx).is_some() {
            return skip("an iOS 15/16 phone's runner is built on its own path at connect");
        }
        if owner::current(&self.ctx).is_some() {
            return skip("the device is in use");
        }
        let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
        let limit = runner::prebuild_load_limit(
            cores,
            std::env::var("IPU_PREBUILD_MAX_LOAD").ok().as_deref(),
        );
        if let Some(load) = runner::load_average().filter(|load| *load > limit) {
            return skip(&format!(
                "this Mac is busy (load {load:.1} > {limit:.1}); the next connect builds"
            ));
        }
        if let Some(phase) = status::active_phase(&self.ctx.status_file) {
            return skip(&format!("a setup attempt is working ({phase}); it builds the product itself"));
        }
        // Below whatever a person is doing; xcodebuild and its compilers
        // inherit it. Not background QoS: a connect that starts meanwhile
        // waits for this build, and E-core-only would make that wait longer.
        // SAFETY: setpriority on this process only.
        unsafe {
            libc::setpriority(libc::PRIO_PROCESS, 0, 10);
        }
        self.prerequisites()?;
        let source_hash = self.runner_source()?;
        self.embed = self.embed_library()?;
        let (deployment_override, sdk) = self.xcconfig()?;
        let xcodebuild = PathBuf::from(sys::stdout_of("xcrun", &["--find", "xcodebuild"]));
        if xcodebuild.as_os_str().is_empty() || !sys::is_executable(&xcodebuild) {
            return die("could not resolve the selected Xcode's xcodebuild executable");
        }
        let xcode_version =
            checks::xcode_version_cached(self.ctx.state_dir(), &xcodebuild.to_string_lossy());
        self.icon_source = icon::source(&self.ctx);
        let key = self.product_key(
            &source_hash,
            &xcode_version,
            sdk.as_deref(),
            &deployment_override,
        );
        let _lock = match runner::try_build_lock(&self.ctx) {
            Ok(Some(lock)) => lock,
            Ok(None) => return skip("another runner build is running"),
            Err(why) => return skip(&why),
        };
        if runner::cache_read(&self.ctx, &key)
            .is_some_and(|(_, app, _)| runner_files::matches(&app, self.runner_files))
        {
            ok("Runner product is already current; nothing to prebuild");
            return Ok(());
        }
        // Only a phone that was set up before: its first build belongs to
        // the setup a person runs.
        let Some(old) = runner::recorded_key(&self.ctx) else {
            return skip("this phone has no recorded runner product yet");
        };
        self.upgrade_rebuild = runner::upgrade_rebuild(&old, &key);
        info("Prebuilding the device runner product for the next connect (no phone access)");
        let build_log = self.rel("runner-product-build.log");
        match self.ensure_launchable(&xcodebuild, &build_log)? {
            Some((products, xctestrun)) => {
                if runner::cache_write(&self.ctx, &key, &products, &xctestrun) {
                    ok("Recorded the prebuilt runner product; the next connect installs it without building");
                    Ok(())
                } else {
                    die("could not record the prebuilt runner product; the next connect builds")
                }
            }
            None => die(format!(
                "runner prebuild failed ({}); the next connect builds as before",
                self.validation_error
            )),
        }
    }

    /// Prepare the product, start it under launchd, and verify supervision.
    pub fn run_interactive(mut self) -> i32 {
        proc::install_signal_handlers();
        let code = match self.interactive() {
            Ok(()) => 0,
            Err(Exit(code)) => code,
        };
        self.cleanup(code)
    }

    fn interactive(&mut self) -> Step {
        // Report missing instance configuration before the interactive checklist,
        // lease probes or transition-lock creation can obscure its recovery path.
        if let Some(message) = self.ctx.missing_daemon_recovery() {
            return die(message);
        }
        // Another session's lease: this setup would replace its runner.
        if owner::check(&self.ctx) != 0 {
            return Err(Exit(1));
        }
        self._interactive_guard = match super::coordination::try_acquire(self.ctx.state_dir()) {
            Ok(Some(guard)) => Some(guard),
            Ok(None) => {
                return die(
                    "another setup or reconnect is changing this phone; wait for it to finish",
                )
            }
            Err(error) => {
                return die(format!(
                    "could not acquire the runner transition lock: {error}"
                ))
            }
        };
        // Before anything is paused or built, so stopping here undoes nothing.
        if sys::stdout_is_tty() && !self.first_run_checklist() {
            return die(format!(
                "fix the ✗ items above, then run: {}",
                self.ctx.rerun_command()
            ));
        }
        self.install_self().map_err(Exit)?;
        if let Err(code) = self.begin_status() {
            return Err(Exit(code));
        }
        self.pause_supervisor()?;
        // Someone ran setup on purpose: an earlier end on the phone no
        // longer stands.
        crate::phone_exit::clear_parked(self.ctx.state_dir());
        crate::phone_exit::set_handoff(self.ctx.state_dir(), false).map_err(|error| {
            warn(&format!("could not clear human handoff: {error}"));
            Exit(1)
        })?;
        self.body()
    }

    /// `setup-runner.sh` keeps a copy at a fixed path so the daemon can start and
    /// stop the runner without knowing where the repo lives. Only a setup run
    /// from somewhere else replaces it; the prior copy is kept for rollback.
    fn install_self(&mut self) -> Result<(), i32> {
        let target = self.ctx.self_install.clone();
        self.self_install.rollback = self
            .ctx
            .state_dir()
            .join(format!("setup-runner.rollback.{}.sh", std::process::id()));
        let Some(script) = self.ctx.script.clone() else {
            return Ok(());
        };
        let same = script.canonicalize().ok() == target.canonicalize().ok() && target.exists();
        if same {
            return Ok(());
        }
        let _ = std::fs::create_dir_all(self.ctx.state_dir());
        {
            use std::os::unix::fs::PermissionsExt as _;
            let _ = std::fs::set_permissions(
                self.ctx.state_dir(),
                std::fs::Permissions::from_mode(0o700),
            );
        }
        if target.is_file() {
            if !copy_preserving(&target, &self.self_install.rollback) {
                eprintln!("could not back up existing setup-runner.sh");
                return Err(1);
            }
            self.self_install.had_previous = true;
        }
        match std::fs::read(&script) {
            Ok(bytes) if sys::write_atomic(&target, &bytes, 0o700).is_ok() => {
                self.self_install.replaced = true;
                Ok(())
            }
            _ => {
                eprintln!(
                    "could not atomically install setup-runner.sh at {}",
                    target.display()
                );
                Err(1)
            }
        }
    }

    /// What a person has to do by hand before the first build, one plain fix
    /// per missing item.
    fn first_run_checklist(&self) -> bool {
        use super::term::checklist_line;
        let ctx = &self.ctx;
        let mut missing = false;
        println!("\n{BOLD}Before the first build{RST}");
        if checks::xcode_version().is_empty() {
            checklist_line(
                false,
                "Xcode is installed",
                &format!("get it from the App Store ({XCODE_APP_STORE_URL}) and open it once"),
            );
            missing = true;
        } else {
            checklist_line(true, "Xcode is installed", "");
        }
        // Any source setup itself would sign with counts: an explicit or
        // persisted team, an App Store Connect key, the team last picked in
        // Xcode, or a signed-in account.
        let account = !ctx.team_id.is_empty()
            || ctx.asc_signing_enabled()
            || !sys::plist_env(&ctx.runner_agent_plist, "IPU_RUNNER_TEAM_ID").is_empty()
            || !sys::defaults_read(
                "com.apple.dt.Xcode",
                "IDEProvisioningTeamManagerLastSelectedTeamID",
            )
            .is_empty()
            || !checks::xcode_account_teams().is_empty();
        checklist_line(
            account,
            "Xcode is signed in to an Apple account",
            "Xcode → Settings → Accounts → + → Apple ID (a free one works)",
        );
        missing |= !account;
        if !ctx.lan() {
            let usb = checks::usb_udids();
            let tunneled = usb.is_empty()
                && ctx.wifi_tunnel_allowed()
                && if ctx.udid.is_empty() {
                    checks::wifi_tunnel_udids().len() == 1
                } else {
                    // A configured phone's tunnel may only need waking, and an
                    // iOS 15/16 phone starts over its lockdown on Wi-Fi.
                    checks::wifi_tunnel_or_wake(&ctx.udid) || legacy_reachable_over_wifi(ctx)
                };
            if tunneled {
                checklist_line(
                    true,
                    "iPhone reachable over its encrypted Wi-Fi tunnel (a USB cable is faster)",
                    "",
                );
            } else if usb.is_empty() {
                checklist_line(
                    false,
                    "iPhone connected over USB",
                    "plug it in with a cable, unlock it, and tap Trust",
                );
                missing = true;
            } else {
                checklist_line(true, "iPhone connected over USB", "");
                if usb.len() == 1 {
                    match checks::developer_mode_status(&usb[0]).as_str() {
                        "enabled" => checklist_line(true, "Developer Mode is on", ""),
                        "disabled" => {
                            checklist_line(
                                false,
                                "Developer Mode is on",
                                "on the iPhone: Settings → Privacy & Security → Developer Mode → On, then let it restart",
                            );
                            missing = true;
                        }
                        _ => {}
                    }
                }
            }
        }
        println!("  Keep the iPhone unlocked and awake until setup finishes.\n");
        if missing && !account {
            checks::open_xcode_for_account(ctx);
        }
        !missing
    }

    /// A manual setup owns the lifecycle while it runs, so an already-running
    /// supervisor cannot race its build or relays. Its plist, loaded state and
    /// enable policy are saved first.
    fn pause_supervisor(&mut self) -> Step {
        let ctx = self.ctx.clone();
        let label = ctx.instance.runner_label.clone();
        self.sup.active = true;
        self.sup.rollback = ctx.state_dir().join(format!(
            "runner-supervisor.rollback.{}.plist",
            std::process::id()
        ));
        let Some(disabled) = launchd::disabled_state(&ctx, &label) else {
            return die("could not snapshot the runner supervisor's launchd disabled policy");
        };
        self.sup.prev_disabled = disabled;
        if ctx.runner_agent_plist.is_file() {
            self.sup.prev_present = true;
            if !copy_preserving(&ctx.runner_agent_plist, &self.sup.rollback) {
                return die("could not save the existing runner supervisor plist for rollback");
            }
        }
        if launchd::loaded(&ctx, &label) {
            if !self.sup.prev_present {
                return die("runner supervisor is loaded but its plist is missing; refusing an unrecoverable handoff");
            }
            info("Pausing the existing runner supervisor for interactive setup");
            self.sup.prev_loaded = true;
            launchd::bootout(&ctx, &label);
            if !launchd::wait_gone(&ctx, &label) {
                return die("existing runner supervisor did not stop; refusing to race it");
            }
        }
        Ok(())
    }

    /// Stage the supervisor plist: launchd runs the fixed copy
    /// of the setup script with `IPU_RUNNER_KEEPALIVE=1` and this run's settings.
    fn stage_supervisor(&mut self) -> bool {
        let generation = match core::runner_auth::new_token() {
            Ok(generation) => generation,
            Err(error) => {
                warn(&error);
                return false;
            }
        };
        self.supervisor_generation = Some(generation.clone());
        let ctx = self.ctx.clone();
        // A legacy daemon may have reloaded the old policy during the build.
        // Stop it immediately before publishing this run's new configuration.
        if launchd::loaded(&ctx, &ctx.instance.runner_label) {
            launchd::bootout(&ctx, &ctx.instance.runner_label);
            if !launchd::wait_gone(&ctx, &ctx.instance.runner_label) {
                warn("old runner supervisor did not stop before staging the new configuration");
                return false;
            }
        }
        if !sys::is_executable(&ctx.self_install) {
            warn(&format!(
                "fixed setup script is missing or not executable: {}",
                ctx.self_install.display()
            ));
            return false;
        }
        let mut env: Vec<(&str, String)> = Vec::new();
        if !ctx.instance.is_default() {
            env.push(("IPHONE_USE_INSTANCE", ctx.instance.name.clone()));
        }
        // The key order is the script's, so a plist reads the same either way.
        let mut pairs: Vec<(&str, String)> = vec![
            ("IPU_RUNNER_KEEPALIVE", "1".into()),
            (SUPERVISOR_GENERATION_ENV, generation),
            ("PATH", super::ctx::SUPERVISOR_PATH.into()),
            ("IPU_RUNNER_UDID", ctx.udid.clone()),
            ("IPU_RUNNER_TEAM_ID", ctx.team_id.clone()),
            ("IPU_RUNNER_BUNDLE_ID", ctx.bundle_id.clone()),
        ];
        // A checkout/custom setup must keep using the explicitly selected
        // engine after launchd takes over, rather than an older installed app.
        let binary = std::env::var("IPHONE_USE_SETUP_BIN")
            .ok()
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .or_else(|| std::env::current_exe().ok());
        let Some(binary) = binary else {
            warn("could not identify the setup engine for the supervisor");
            return false;
        };
        let path = std::fs::canonicalize(&binary).unwrap_or(binary);
        pairs.push(("IPHONE_USE_SETUP_BIN", path.to_string_lossy().into_owned()));
        // launchd does not inherit the shell: an opt-in made at setup must
        // reach the supervisor that launches the runner.
        if runner::test_diagnostics_wanted() {
            pairs.push(("IPU_RUNNER_TEST_DIAGNOSTICS", "1".into()));
        }
        if ctx.runner_src != ctx.runner_default_src {
            pairs.push((
                "IPU_RUNNER_SRC",
                ctx.runner_src.to_string_lossy().into_owned(),
            ));
        }
        pairs.push(("IPU_RUNNER_PORT", ctx.runner_port.clone()));
        pairs.push(("MJPEG_PORT", ctx.mjpeg_port.clone()));
        pairs.push(("IPU_RUNNER_ALLOW_LAN", ctx.allow_lan.clone()));
        pairs.push(("IPU_RUNNER_TRANSPORT", ctx.transport.clone()));
        let reuse = std::env::var("IPU_RUNNER_WIFI_REUSE")
            .unwrap_or_else(|_| sys::plist_env(&ctx.runner_agent_plist, "IPU_RUNNER_WIFI_REUSE"));
        if reuse == "0" {
            pairs.push(("IPU_RUNNER_WIFI_REUSE", reuse));
        }
        pairs.push(("IPU_RUNNER_EXIT_NOTICE", ctx.exit_notice_value().into()));
        let files = match runner_files::setting(&ctx) {
            Ok(enabled) => enabled,
            Err(error) => {
                warn(&error);
                return false;
            }
        };
        pairs.push((runner_files::ENV, if files { "1" } else { "0" }.into()));
        // The on-phone daemon: the supervisor's relaunches must build and
        // start the same runner as this run.
        pairs.push(("IPU_EMBED", ctx.embed.clone()));
        pairs.push(("IPU_EMBED_LIB", ctx.embed_lib.clone()));
        pairs.push((crate::phone_daemon::HOST_ENV, ctx.daemon_host.clone()));
        if let Ok(icon) = std::env::var("IPU_RUNNER_ICON") {
            if !icon.is_empty() && icon != "auto" {
                pairs.push(("IPU_RUNNER_ICON", icon));
            }
        }
        if ctx.asc_signing_enabled() {
            pairs.push(("IPU_RUNNER_ASC_KEY_PATH", ctx.asc_key_path.clone()));
            pairs.push(("IPU_RUNNER_ASC_KEY_ID", ctx.asc_key_id.clone()));
            pairs.push(("IPU_RUNNER_ASC_ISSUER_ID", ctx.asc_issuer_id.clone()));
        }
        pairs.extend(env);
        if let Some(dir) = &ctx.developer_dir {
            pairs.push(("DEVELOPER_DIR", dir.to_string_lossy().into_owned()));
        }
        if let Ok(dir) = std::env::var("IPHONE_USE_STATE_DIR") {
            pairs.push(("IPHONE_USE_STATE_DIR", dir));
        }
        let env_block: String = pairs
            .iter()
            .filter(|(_, value)| !value.is_empty())
            .map(|(key, value)| {
                format!(
                    "        <key>{key}</key><string>{}</string>\n",
                    xml_escape(value)
                )
            })
            .collect();
        let plist = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
    <key>Label</key><string>{label}</string>
    <key>ProgramArguments</key>
    <array><string>/bin/bash</string><string>{setup}</string></array>
    <key>EnvironmentVariables</key>
    <dict>
{env_block}    </dict>
    <key>KeepAlive</key><true/>
    <!-- The script persists a 5s→10s→…300s retry schedule. Keep launchd's
         own floor at 5s so it does not flatten the first retry steps. -->
    <key>ThrottleInterval</key><integer>5</integer>
    <key>RunAtLoad</key><true/>
    <key>StandardOutPath</key><string>{log}</string>
    <key>StandardErrorPath</key><string>{log}</string>
</dict></plist>
"#,
            label = ctx.instance.runner_label,
            setup = xml_escape(&ctx.self_install.to_string_lossy()),
            log = xml_escape(&ctx.runner_agent_log.to_string_lossy()),
        );
        let _ = std::fs::create_dir_all(ctx.home.join("Library/LaunchAgents"));
        let staged = PathBuf::from(format!(
            "{}.install.{}",
            ctx.runner_agent_plist.display(),
            std::process::id()
        ));
        self.sup.staged = Some(staged.clone());
        if sys::write_atomic(&staged, plist.as_bytes(), 0o600).is_err() {
            warn("could not stage the runner supervisor plist");
            return false;
        }
        if !plist_lints(&staged) {
            warn("generated runner supervisor plist is invalid");
            return false;
        }
        if std::fs::rename(&staged, &ctx.runner_agent_plist).is_err() {
            warn("could not atomically install the runner supervisor plist");
            return false;
        }
        self.sup.staged = None;
        true
    }

    fn start_supervisor(&self) -> bool {
        let ctx = self.ctx.clone();
        let label = ctx.instance.runner_label.clone();
        // The freshly configured daemon may already have started this
        // exact staged label. Do not boot it out and sever its first session.
        if !ensure_supervisor_started(
            || launchd::enable(&ctx, &label),
            || launchd::loaded(&ctx, &label),
            || launchd::bootstrap(&ctx, &ctx.runner_agent_plist),
        ) {
            warn(&format!(
                "could not bootstrap the runner supervisor: {}",
                ctx.runner_agent_plist.display()
            ));
            return false;
        }
        if launchd::loaded(&ctx, &label) {
            ok(&format!(
                "runner supervisor job loaded: {}",
                launchd::service(&ctx, &label)
            ));
            true
        } else {
            warn("launchctl accepted the runner plist but the job is not visible");
            false
        }
    }

    /// Launch the prebuilt product only under the supervisor, then verify its
    /// exact product key, process identities, both relays and signed /status.
    fn handoff(&mut self, target_url: &str, expected_key: &str) -> Step {
        let ctx = self.ctx.clone();
        self.phase(
            "supervisor",
            "",
            "starting the prebuilt runner under its launchd supervisor",
        );
        info("Starting the prebuilt runner under launchd; keep the iPhone unlocked and handle any authorization prompt on it");
        if !self.start_supervisor() {
            return die(
                "the runner product is built, but its launchd supervisor could not be started",
            );
        }
        let runner_port = valid_port(&ctx.runner_port).unwrap_or(8100);
        let mjpeg_port = valid_port(&ctx.mjpeg_port).unwrap_or(9100);
        let started = Instant::now();
        let mut last_phase = None;
        while started.elapsed() < SUPERVISOR_START_WINDOW {
            proc::check()?;
            let phase = status::active_phase(&ctx.status_file);
            if phase != last_phase {
                if let Some(phase) = &phase {
                    info(&format!(
                        "Runner supervisor: {phase} ({}s elapsed)",
                        started.elapsed().as_secs()
                    ));
                }
                last_phase = phase;
            }
            // A full phone fails every round the same way: say so now, not
            // after the whole start window (#402).
            if let Some(message) = self
                .supervisor_generation
                .as_deref()
                .and_then(|generation| supervisor_storage_full(&ctx.status_file, generation))
            {
                return die(format!(
                    "{}.\n   Free space on the iPhone (Settings › General › iPhone Storage; restarting the iPhone also gives back System Data), then run iphone-use setup again.\n   Log: {}",
                    if message.is_empty() { STORAGE_FULL_MESSAGE } else { &message },
                    ctx.runner_agent_log.display()
                ));
            }
            let new_id = pid::validate(
                &ctx,
                &ctx.runner_pid_file,
                &self.legacy.runner,
                Role::Runner,
                false,
            )
            .and_then(|_| pid::parse(&ctx.runner_pid_file, &self.legacy.runner))
            .map(|record| (record.pid, record.lstart));
            let identified = new_id.as_ref().is_some_and(|id| !id.1.is_empty());
            let ready = match self.supervisor_generation.as_deref() {
                Some(expected) => {
                    match supervisor_ready(&ctx.status_file, expected, expected_key) {
                        Ok(ready) => ready,
                        Err(reason) => return die(reason),
                    }
                }
                None => false,
            };
            if identified
                && ready
                && launchd::loaded(&ctx, &ctx.instance.runner_label)
                && pid::verify_loopback_listener(
                    &ctx,
                    &ctx.relay_pid_file,
                    &self.legacy.relay,
                    Role::Relay,
                    runner_port,
                )
                && pid::verify_loopback_listener(
                    &ctx,
                    &ctx.mjpeg_relay_pid_file,
                    &self.legacy.mjpeg,
                    Role::Mjpeg,
                    mjpeg_port,
                )
                && sys::runner_get(
                    &format!("{target_url}/status"),
                    Duration::from_secs(4),
                    &self.ctx.runner_auth(),
                )
                .is_some_and(|(status, body)| {
                    status < 400 && handoff_daemon_ready(&body, self.embed.is_some())
                })
            {
                ok("launchd first startup verified: exact product, runner identity, both loopback relays, and runner /status");
                return Ok(());
            }
            proc::sleep(Duration::from_secs(2))?;
        }
        self.phase("supervisor-fail", "runner", "launchd handoff not verified");
        die(format!(
            "runner supervisor did not reach verified readiness within {}s.\n   Check: {}\n   Then:  {} status",
            SUPERVISOR_START_WINDOW.as_secs(),
            ctx.runner_agent_log.display(),
            ctx.self_install.display()
        ))
    }

    /// The script's EXIT-trap rollbacks for the two things only an
    /// interactive setup changes: the fixed script copy and the supervisor.
    fn rollback_interactive(&mut self, status: i32) -> bool {
        let mut ok_all = true;
        let mut self_ok = true;
        if status != 0 && self.self_install.replaced {
            if self.self_install.had_previous {
                if restore_backup(&self.self_install.rollback, &self.ctx.self_install, 0o700) {
                    let _ = std::fs::remove_file(&self.self_install.rollback);
                } else {
                    self_ok = false;
                    ok_all = false;
                    warn(&format!(
                        "could not restore the prior setup script; rescue backup retained at:\n   {}",
                        self.self_install.rollback.display()
                    ));
                }
            } else {
                let _ = std::fs::remove_file(&self.ctx.self_install);
                if self.ctx.self_install.exists() {
                    self_ok = false;
                    ok_all = false;
                    warn(&format!(
                        "could not remove the newly installed setup script: {}",
                        self.ctx.self_install.display()
                    ));
                }
            }
        }
        if status != 0 && self.sup.active && !self.handoff_complete {
            let ctx = self.ctx.clone();
            let label = ctx.instance.runner_label.clone();
            let mut sup_ok = true;
            warn("setup failed — restoring the prior runner supervisor file and loaded state");
            launchd::bootout(&ctx, &label);
            if !launchd::wait_gone(&ctx, &label) {
                sup_ok = false;
                warn("new runner supervisor did not fully stop during rollback");
            }
            if self.sup.prev_present {
                if !restore_backup(&self.sup.rollback, &ctx.runner_agent_plist, 0o600) {
                    sup_ok = false;
                    warn(&format!(
                        "could not restore the prior supervisor plist; rescue backup retained at:\n   {}",
                        self.sup.rollback.display()
                    ));
                }
            } else {
                let _ = std::fs::remove_file(&ctx.runner_agent_plist);
                if ctx.runner_agent_plist.exists() {
                    sup_ok = false;
                    warn(&format!(
                        "could not remove the newly created supervisor plist: {}",
                        ctx.runner_agent_plist.display()
                    ));
                }
            }
            if self.sup.prev_loaded {
                if sup_ok && self_ok && plist_lints(&ctx.runner_agent_plist) {
                    launchd::enable(&ctx, &label);
                    if !launchd::bootstrap(&ctx, &ctx.runner_agent_plist)
                        || !launchd::loaded(&ctx, &label)
                    {
                        sup_ok = false;
                        warn("prior runner supervisor plist was restored, but its loaded state was not");
                    }
                } else {
                    sup_ok = false;
                    warn("prior runner supervisor was not restarted because its files were not fully restored");
                }
            }
            if !launchd::restore_policy(&ctx, &label, self.sup.prev_disabled) {
                sup_ok = false;
            }
            if sup_ok {
                let _ = std::fs::remove_file(&self.sup.rollback);
            } else {
                ok_all = false;
                if self.sup.rollback.is_file() {
                    warn(&format!(
                        "supervisor rescue backup retained at: {}",
                        self.sup.rollback.display()
                    ));
                }
            }
        }
        if let Some(staged) = self.sup.staged.take() {
            let _ = std::fs::remove_file(staged);
        }
        ok_all
    }
}

fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Enabling a staged label is idempotent. A competing recovery request may
/// win bootstrap; the authoritative result is whether the label is loaded.
fn ensure_supervisor_started(
    mut enable: impl FnMut() -> bool,
    mut loaded: impl FnMut() -> bool,
    mut bootstrap: impl FnMut() -> bool,
) -> bool {
    if !enable() {
        return false;
    }
    if loaded() {
        return true;
    }
    let _ = bootstrap();
    loaded()
}

/// A fresh ready report with the wrong product cannot become this setup's
/// success by waiting. Fail immediately rather than using the launch deadline.
/// This supervisor attempt's own storage failure (its generation, the
/// failed phase), with its message. The blocker alone is sticky across
/// attempts, so a full phone from an earlier round must not end this one.
fn supervisor_storage_full(path: &Path, expected_generation: &str) -> Option<String> {
    let report = std::fs::read(path)
        .ok()
        .and_then(|s| serde_json::from_slice::<serde_json::Value>(&s).ok())?;
    (report["supervisor_generation"] == expected_generation
        && report["phase"] == "building-fail"
        && report["blocked_on"] == "phone_storage_full")
        .then(|| report["message"].as_str().unwrap_or("").to_string())
}

fn supervisor_ready(
    path: &Path,
    expected_generation: &str,
    expected_product: &str,
) -> Result<bool, &'static str> {
    let Some(report) = std::fs::read(path)
        .ok()
        .and_then(|s| serde_json::from_slice::<serde_json::Value>(&s).ok())
    else {
        return Ok(false);
    };
    if report["supervisor_generation"] != expected_generation || report["phase"] != "ready" {
        return Ok(false);
    }
    match report.get("product_key").and_then(serde_json::Value::as_str) {
        Some(product) if product == expected_product => Ok(true),
        Some(_) => Err("runner supervisor reached ready with a different product; refusing the mismatched configuration and rolling back setup"),
        None => Err("runner supervisor reached ready without product verification; refusing the unverified startup and rolling back setup"),
    }
}

/// Warn, on a background thread, when the video relay has not delivered its
/// first byte within 8 s. Never fails setup: control is what agents need.
/// What the control relay is, for the log: the native relay follows the
/// phone over usbmuxd on the cable, or over CoreDevice's Wi-Fi tunnel off it.
fn native_relay_desc(local: u16, over_tunnel: bool) -> String {
    if over_tunnel {
        format!("Wi-Fi tunnel relay (CoreDevice) on 127.0.0.1:{local}")
    } else {
        format!("USB relay (usbmuxd) on 127.0.0.1:{local}")
    }
}

/// Pauses between control-relay probes after a failure (about 15 s in all,
/// on top of the probes' own 5 s limits) …
const RELAY_RETRY_PAUSES: [Duration; 4] = [
    Duration::from_secs(2),
    Duration::from_secs(3),
    Duration::from_secs(5),
    Duration::from_secs(5),
];
/// … and after how many failed probes the relay is restarted, once.
const RELAY_RESTART_AFTER: usize = 2;

/// Whether the runner answers through the control relay, probing again on
/// the schedule above and restarting the relay once. `restart` returning
/// false (the relay could not be replaced safely) ends the attempt.
fn recover_relay(
    mut probe: impl FnMut() -> Step<bool>,
    mut restart: impl FnMut() -> Step<bool>,
    mut pause: impl FnMut(Duration) -> Step,
) -> Step<bool> {
    if probe()? {
        return Ok(true);
    }
    for (index, wait) in RELAY_RETRY_PAUSES.iter().enumerate() {
        pause(*wait)?;
        if index + 1 == RELAY_RESTART_AFTER && !restart()? {
            return Ok(false);
        }
        if probe()? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn spawn_video_first_frame_check(
    mjpeg_port: u16,
    mjpeg_log: PathBuf,
    auth: crate::runner_token::TokenSource,
) {
    let _ = std::thread::Builder::new()
        .name("video-first-frame".into())
        .spawn(move || {
            let first_byte = sys::runner_get_prefix(
                &format!("http://127.0.0.1:{mjpeg_port}"),
                Duration::from_secs(8),
                1,
                &auth,
            )
            .is_some_and(|(status, body)| status < 400 && !body.is_empty());
            if !first_byte {
                warn(&format!(
                    "video relay owns 127.0.0.1:{mjpeg_port} but no video arrived within 8s; control works without it. Inspect {}",
                    mjpeg_log.display()
                ));
            }
        });
}

// ── the legacy (iOS 15/16) path ─────────────────────────────────────────────

/// iOS 15/16 needs App Store Connect API-key signing (`IPU_RUNNER_ASC_*`): Xcode
/// cannot register such a phone or provision for it, and only the API can.
pub fn legacy_needs_asc_message(device: &str) -> String {
    format!(
        "This iPhone runs iOS {device}. iphone-use drives iOS 15 and 16 without updating the phone, but only with a paid Apple Developer account's App Store Connect API key (IPU_RUNNER_ASC_KEY_PATH, IPU_RUNNER_ASC_KEY_ID, IPU_RUNNER_ASC_ISSUER_ID): this Xcode cannot see the phone, so the key registers it and signs the runner. Configure the key and rerun setup, or update the iPhone to iOS 17 or later"
    )
}

/// Published as `legacy_needs_usb`.
pub fn legacy_needs_usb_message(ios: &str) -> String {
    format!(
        "this iPhone runs iOS {ios} and is neither on USB nor reachable over Wi-Fi from this Mac — plug it in once (unlocked); after that it also starts over Wi-Fi"
    )
}

/// Published as `ddi_needs_reboot`.
pub const DDI_NEEDS_REBOOT_MESSAGE: &str = "the iPhone's developer services do not start even with the right Developer Disk Image mounted (an older image is stuck on the phone) — restart the iPhone once, unlock it and keep it plugged in; setup continues on its own";

/// The phone's legacy record for this run's UDID.
fn legacy_record_for(ctx: &Ctx) -> Option<legacy_ios::Record> {
    legacy_ios::read_record(ctx.state_dir()).filter(|r| {
        crate::usbmux::normalize_udid(&r.udid) == crate::usbmux::normalize_udid(&ctx.udid)
    })
}

/// Clear old runner launch logs out of Xcode's DerivedData (see
/// [`runner::sweep_launch_logs_now`]) before a launch adds one more.
fn sweep_launch_logs() {
    let (removed, freed) = runner::sweep_launch_logs_now();
    if removed > 0 {
        info(&format!(
            "removed {removed} old device runner launch logs from Xcode DerivedData ({} MB)",
            freed / (1024 * 1024)
        ));
    }
}

/// This phone has run on the legacy path and its lockdownd answers on its
/// recorded LAN address: setup can start it over Wi-Fi with no cable.
pub fn legacy_reachable_over_wifi(ctx: &Ctx) -> bool {
    // IPU_RUNNER_TRANSPORT=usb: the cable only, for this path too.
    ctx.wifi_tunnel_allowed()
        && legacy_record_for(ctx)
        .and_then(|r| r.lan_ip)
        .is_some_and(|ip| legacy_ios::lockdown_reachable(&ip))
}

impl Setup {
    /// The LAN address the relays may fall back to off the cable. By default
    /// only when the runner proved it refuses unsigned requests (an iOS 15/16
    /// phone has no CoreDevice tunnel, so this is its only path off the
    /// cable); an older runner with no request signing only behind
    /// IPU_RUNNER_ALLOW_LAN=1.
    fn legacy_lan_host(&self) -> Option<String> {
        let legacy = self.legacy_ios.as_ref()?;
        if !legacy.auth_enforced && !self.ctx.lan() {
            return None;
        }
        legacy.wifi_ready.then(|| legacy.lan_ip.clone()).flatten()
    }

    fn legacy_on_usb(&self) -> bool {
        checks::on_usb(&self.ctx.udid, &checks::usb_udids())
    }

    fn ready_message(&self) -> String {
        match &self.legacy_ios {
            Some(legacy) if legacy.host.is_some() && self.legacy_lan_host().is_some() => format!(
                "device runner ready (iOS {}, started over Wi-Fi at {}): you can unplug the cable — it keeps running over Wi-Fi, and restarts over Wi-Fi too while the iPhone stays on this network",
                legacy.ios,
                legacy.host.as_deref().unwrap_or("?"),
            ),
            Some(legacy) if legacy.host.is_some() => format!(
                "device runner ready (iOS {}, started over Wi-Fi): it would survive the cable being pulled, but this Mac reaches it off the cable only over the LAN, and this runner predates request signing (or does not answer on the LAN) — rerun setup to update it, or opt in with IPU_RUNNER_ALLOW_LAN=1 on a trusted network; keep the cable in meanwhile",
                legacy.ios
            ),
            Some(legacy) => format!(
                "device runner ready (iOS {}, started over USB): Wi-Fi can go off; pulling the cable ends this runner and it restarts over Wi-Fi on its own while the iPhone stays on this network",
                legacy.ios
            ),
            None => "device runner and launchd supervisor verified".to_string(),
        }
    }

    fn write_legacy_record(&self) {
        let Some(legacy) = &self.legacy_ios else {
            return;
        };
        legacy_ios::write_record(
            self.ctx.state_dir(),
            &legacy_ios::Record {
                ios: legacy.ios.clone(),
                udid: self.ctx.udid.clone(),
                bundle: self.ctx.bundle_id.clone(),
                launcher: legacy.launcher.to_string_lossy().into_owned(),
                launch_transport: if legacy.host.is_some() { "wifi" } else { "usb" }.into(),
                lan_ip: legacy.lan_ip.clone(),
                wifi_ready: legacy.wifi_ready,
                wifi_mac: legacy.wifi_mac.clone(),
                lan_relay: self.legacy_lan_host().is_some(),
            },
        );
    }

    /// Where to start the runner from: its LAN address when lockdownd answers
    /// there (a runner started over Wi-Fi survives the cable being pulled),
    /// else USB. The address comes from the last run's record, else Bonjour.
    fn legacy_host(&mut self) -> Option<String> {
        if !self.ctx.wifi_tunnel_allowed() {
            return None;
        }
        let record = legacy_record_for(&self.ctx);
        let mut candidates: Vec<String> = Vec::new();
        if let Some(ip) = self.legacy_ios.as_ref().and_then(|l| l.lan_ip.clone()) {
            candidates.push(ip);
        }
        if let Some(ip) = record.as_ref().and_then(|r| r.lan_ip.clone()) {
            candidates.push(ip);
        }
        for ip in &candidates {
            if legacy_ios::lockdown_reachable(ip) {
                return Some(ip.clone());
            }
        }
        let mac = self
            .legacy_ios
            .as_ref()
            .and_then(|l| l.wifi_mac.clone())
            .or_else(|| record.and_then(|r| r.wifi_mac));
        let ip = legacy_ios::bonjour_ipv4(&mac?)?;
        legacy_ios::lockdown_reachable(&ip).then(|| {
            if let Some(legacy) = self.legacy_ios.as_mut() {
                legacy.lan_ip = Some(ip.clone());
            }
            ip
        })
    }

    /// Launcher, Wi-Fi or USB, Developer Disk Image, mount, and proof the
    /// developer services answer.
    fn legacy_prepare(&mut self) -> Step {
        let ios = self.legacy_ios.as_ref().map(|l| l.ios.clone()).unwrap_or_default();
        let Some(launcher) = legacy_ios::launcher(&self.ctx) else {
            let message = format!(
                "the iOS 15/16 launcher ({}) is missing next to iphone-use; reinstall or upgrade iphone-use",
                legacy_ios::LAUNCHER_NAME
            );
            self.phase("prereq", "runner", &message);
            return die(message);
        };
        let on_usb = self.legacy_on_usb();
        if let Some(legacy) = self.legacy_ios.as_mut() {
            legacy.launcher = launcher.clone();
        }
        if on_usb {
            // Wi-Fi lockdown (Finder's "show this iPhone when on Wi-Fi") is
            // what lets the next start go over the network; it needs one
            // trusted connection and survives reboots.
            let args = ["enable-wifi".to_string(), "--udid".into(), self.ctx.udid.clone()];
            let (out, exit) = legacy_ios::run_launcher(&launcher, &args, Duration::from_secs(20));
            if !exit.success() {
                warn(&format!(
                    "could not turn on Wi-Fi lockdown for this iPhone ({}); it starts over USB",
                    legacy_ios::last_error(&out)
                ));
            }
            let udid = self.ctx.udid.clone();
            let mac = sys::block_on(async {
                tokio::time::timeout(Duration::from_secs(5), crate::lockdown::device_info(&udid))
                    .await
                    .ok()
                    .and_then(Result::ok)
            })
            .and_then(|info| info.wifi_address);
            if let (Some(legacy), Some(mac)) = (self.legacy_ios.as_mut(), mac) {
                legacy.wifi_mac = Some(mac);
            }
        }
        let wifi = self.legacy_host();
        let host = legacy_ios::select_launch_host(&launcher, &self.ctx.udid, wifi, on_usb);
        if host.is_none() && !on_usb {
            let mut message = legacy_needs_usb_message(&ios);
            if !self.ctx.wifi_tunnel_allowed() {
                message.push_str(" (IPU_RUNNER_TRANSPORT=usb: Wi-Fi starts are turned off for this phone)");
            }
            self.phase("prereq", "legacy_needs_usb", &message);
            // Retried at once when the cable comes or the phone answers on
            // its LAN address, else every 5 minutes.
            self.failure_kind = Kind::LegacyUnreachable;
            return die(message);
        }
        if let Some(legacy) = self.legacy_ios.as_mut() {
            legacy.host = host.clone();
        }
        match &host {
            Some(ip) => ok(&format!("iOS {ios}: starting over Wi-Fi ({ip}); the runner keeps running with the cable pulled")),
            None if !self.ctx.wifi_tunnel_allowed() => {
                ok(&format!("iOS {ios}: starting over USB (IPU_RUNNER_TRANSPORT=usb)"))
            }
            None => ok(&format!(
                "iOS {ios}: starting over USB (no usable Wi-Fi connection to the developer image service)"
            )),
        }
        self.phase(
            "ddi-wait",
            &self.build_blocker.clone(),
            &format!("preparing the iOS {ios} Developer Disk Image"),
        );
        let (dmg, signature) = match legacy_ios::ensure_ddi(&ios) {
            Ok(files) => files,
            Err(error) => {
                self.phase("ddi-fail", "ddi", &error);
                return die(format!(
                    "could not get the Developer Disk Image for iOS {ios}: {error}"
                ));
            }
        };
        let started = Instant::now();
        // After a phone restart the image (~20 MB) has to be uploaded again,
        // and that upload dies over a slow Wi-Fi link just like the runner
        // install. The mount belongs to the phone, not to the connection, so
        // with the cable attached mount over USB.
        let mount_host = if on_usb { None } else { host.as_deref() };
        match legacy_ios::mount(&launcher, &self.ctx.udid, mount_host, &dmg, &signature) {
            legacy_ios::Mount::Ready => {
                ok(&format!(
                    "Developer Disk Image mounted over {}; testmanagerd answers ({:.1}s)",
                    if mount_host.is_some() { "Wi-Fi" } else { "USB" },
                    started.elapsed().as_secs_f64()
                ));
                // Mounted over USB: the launch still needs testmanagerd to
                // answer over Wi-Fi. The probe now sees the image and starts it.
                if let (None, Some(ip)) = (mount_host, host.as_deref()) {
                    if !legacy_ios::wifi_services_answer(&launcher, &self.ctx.udid, ip) {
                        warn(&format!(
                            "iOS {ios}: developer services do not answer over Wi-Fi; starting over USB instead (keep the cable in)"
                        ));
                        if let Some(legacy) = self.legacy_ios.as_mut() {
                            legacy.host = None;
                        }
                    }
                }
                Ok(())
            }
            legacy_ios::Mount::NeedsReboot => {
                self.phase("ddi-fail", "ddi_needs_reboot", DDI_NEEDS_REBOOT_MESSAGE);
                self.failure_kind = Kind::NeedsReboot;
                die(DDI_NEEDS_REBOOT_MESSAGE)
            }
            legacy_ios::Mount::Failed(error) if legacy_ios::log_shows_locked(&error) => {
                self.phase(
                    "lock-wait",
                    "locked",
                    "the iPhone is locked — unlock it and connecting continues on its own",
                );
                if self.ctx.keepalive {
                    return self.locked_retry();
                }
                die("the iPhone is locked, so the Developer Disk Image cannot be mounted. Unlock it, then rerun setup.")
            }
            legacy_ios::Mount::Failed(error) => {
                self.phase("ddi-fail", "ddi", &format!("mounting the Developer Disk Image failed: {error}"));
                die(format!("mounting the Developer Disk Image failed: {error}"))
            }
        }
    }

    /// The development profile for this phone and the identity Xcode signed
    /// the build with, from the cache or, when the cache lacks this phone or
    /// that certificate or is close to expiring, from App Store Connect.
    fn legacy_signing(&mut self, built: &Path) -> Step<(Vec<u8>, String)> {
        let Some(cert) = legacy_ios::signing_certificate(&built.join("PlugIns/iPhoneUse.xctest"))
        else {
            self.phase(
                "signing-fail",
                "account",
                "could not read the runner's signing certificate",
            );
            return die("could not read the certificate Xcode signed the runner with (codesign -d --extract-certificates)");
        };
        let identity = legacy_ios::sha1_hex(&cert);
        let team = self.ctx.team_id.clone();
        let bundle = self.ctx.bundle_id.clone();
        let dir = sys::home().join(".iphone-use/legacy-profiles");
        let _ = std::fs::create_dir_all(&dir);
        let cached = dir.join(format!("{team}.{bundle}.mobileprovision"));
        let facts = legacy_ios::profile_facts(&cached, &self.ctx.udid, &cert);
        let fresh = facts
            .expiry
            .is_some_and(|e| e > retry::now() + legacy_ios::PROFILE_MIN_LEFT_SECS);
        if facts.has_device && facts.has_certificate && fresh {
            if let Ok(bytes) = std::fs::read(&cached) {
                ok("Reusing the iOS 15/16 runner profile (it covers this iPhone)");
                return Ok((bytes, identity));
            }
        }
        info("Registering this iPhone and creating the runner's development profile with the App Store Connect API");
        self.phase(
            "building",
            &self.build_blocker.clone(),
            "registering the iPhone and creating the runner profile (App Store Connect)",
        );
        let ctx = self.ctx.clone();
        let name = sys::block_on(async {
            tokio::time::timeout(
                Duration::from_secs(5),
                crate::lockdown::device_info(&ctx.udid),
            )
            .await
            .ok()
            .and_then(Result::ok)
        })
        .and_then(|info| info.name)
        .unwrap_or_else(|| "iPhone".into());
        let ios = self
            .legacy_ios
            .as_ref()
            .map(|l| l.ios.clone())
            .unwrap_or_default();
        let device_name: String = format!("iphone-use {name} (iOS {ios})")
            .chars()
            .filter(|c| !c.is_control())
            .take(50)
            .collect();
        let runner_bundle = legacy_ios::runner_bundle(&bundle);
        let profile_name = format!("iphone-use legacy {bundle}");
        let result: anyhow::Result<(Vec<u8>, bool)> = sys::block_on(async {
            let asc = super::asc::Asc::new(
                Path::new(&ctx.asc_key_path),
                &ctx.asc_key_id,
                &ctx.asc_issuer_id,
            )?;
            let (device_id, registered) = asc.ensure_device(&ctx.udid, &device_name).await?;
            let certificates = asc.development_certificates().await?;
            anyhow::ensure!(
                certificates.iter().any(|(_, der)| *der == cert),
                "the certificate Xcode signed the runner with is not one of team {}'s development certificates",
                ctx.team_id
            );
            let bundle_id = asc.bundle_id_for(&runner_bundle).await?;
            let mut devices = asc.ios_devices().await?;
            if !devices.contains(&device_id) {
                devices.push(device_id);
            }
            let ids: Vec<String> = certificates.into_iter().map(|(id, _)| id).collect();
            let profile = asc
                .recreate_profile(&profile_name, &bundle_id, &ids, &devices)
                .await?;
            Ok((profile, registered))
        });
        match result {
            Ok((profile, registered)) => {
                if registered {
                    ok(&format!("Registered {} with the team", self.ctx.udid));
                }
                if sys::write_atomic(&cached, &profile, 0o600).is_err() {
                    warn("could not cache the runner profile; the next setup creates it again");
                }
                ok("Created the iOS 15/16 runner development profile");
                Ok((profile, identity))
            }
            Err(error) => {
                let message =
                    format!("App Store Connect signing for the iOS {ios} runner failed: {error:#}");
                self.phase("signing-fail", "account", &message);
                die(message)
            }
        }
    }

    /// The signed legacy app, reused while nothing that goes into it changed.
    fn legacy_app(&mut self, built: &Path, key: &str) -> Step<(PathBuf, String)> {
        let (profile, identity) = self.legacy_signing(built)?;
        // The recipe version: a fix to the assembly itself must not be
        // skipped by an app the previous recipe assembled from the same inputs.
        let assembled_key = legacy_ios::sha256_hex(
            format!(
                "r{}|{key}|{identity}|{}|{}",
                legacy_ios::ASSEMBLY_RECIPE,
                legacy_ios::sha256_hex(&profile),
                legacy_ios::sha256_hex(legacy_ios::host_source(&self.ctx).as_bytes())
            )
            .as_bytes(),
        );
        let app = legacy_ios::legacy_app(&self.ctx);
        let key_file = legacy_ios::legacy_dir(&self.ctx).join("assembled.key");
        if app.is_dir()
            && std::fs::read_to_string(&key_file).is_ok_and(|k| k.trim() == assembled_key)
        {
            ok("Reusing the assembled iOS 15/16 runner");
            return Ok((app, assembled_key));
        }
        let (team, bundle) = (self.ctx.team_id.clone(), self.ctx.bundle_id.clone());
        match legacy_ios::assemble(&self.ctx, built, &profile, &identity, &team, &bundle) {
            Ok(app) => {
                let _ = std::fs::write(&key_file, format!("{assembled_key}\n"));
                ok("Assembled the iOS 15/16 runner (legacy host, Info.plist, profile, signature)");
                Ok((app, assembled_key))
            }
            Err(error) => {
                self.phase("building-fail", "runner", &error);
                die(format!("could not assemble the iOS 15/16 runner: {error}"))
            }
        }
    }

    /// Install (when the phone lacks this build), start with the launcher
    /// over Wi-Fi or USB, and wait until the runner answers.
    fn legacy_launch(&mut self, products: &Path, key: &str) -> Step<String> {
        let built = products.join(RUNNER_APP_NAME);
        let (app, assembled_key) = self.legacy_app(&built, key)?;
        let legacy = self.legacy_ios.clone().unwrap_or_default();
        let launcher = legacy.launcher.clone();
        let host = legacy.host.clone();
        let udid = self.ctx.udid.clone();
        let bundle = self.ctx.bundle_id.clone();
        let installed_file = legacy_ios::legacy_dir(&self.ctx).join("installed");
        let installed_key = format!("{udid}|{assembled_key}");
        let on_usb = self.legacy_on_usb();
        if std::fs::read_to_string(&installed_file)
            .map(|k| k.trim().to_string())
            .ok()
            .as_deref()
            != Some(installed_key.as_str())
        {
            info("Installing the runner on the iPhone");
            let started = Instant::now();
            // The upload is ~40 MB of AFC traffic. Over a slow or lossy Wi-Fi
            // link it dies mid-file ("device socket io failed"), so with the
            // cable attached install over USB; the launch below still goes
            // over Wi-Fi and survives the cable being pulled.
            let install_host = if on_usb { None } else { host.as_deref() };
            if let Err(error) = legacy_ios::install(&launcher, &udid, install_host, &app) {
                self.phase(
                    "building-fail",
                    "runner",
                    &format!("installing the runner failed: {error}"),
                );
                return die(format!("installing the runner on the iPhone failed: {error}"));
            }
            let _ = std::fs::write(&installed_file, format!("{installed_key}\n"));
            ok(&format!(
                "Installed the runner over {} ({:.1}s)",
                if install_host.is_some() { "Wi-Fi" } else { "USB" },
                started.elapsed().as_secs_f64()
            ));
        }
        let argv = legacy_ios::launch_argv(&udid, host.as_deref(), &bundle);
        let expected = format!("runner:{} {}", launcher.display(), argv.join(" "));
        let lan_status = host
            .as_deref()
            .map(|ip| format!("http://{ip}:{RUNNER_DEVICE_PORT}/status"));
        // Again: the install can take minutes, and a cable plugged in
        // meanwhile lets the readiness loop below read the session over USB.
        let on_usb = on_usb || self.legacy_on_usb();
        let started = 'launch: {
            'attempts: for attempt in 0..2 {
                let _ = std::fs::write(&self.ctx.run_log, b"");
                self.runner_log_mark = runner::log_len(&self.ctx.run_log);
                // A fresh token per launch; the launcher puts it in the
                // runner's test environment (never on its command line).
                let Ok(token) = crate::runner_token::rotate(self.ctx.state_dir()) else {
                    return die(
                        "could not store the device runner's launch token in the state dir",
                    );
                };
                let mut env = vec![(crate::runner_token::TOKEN_ENV.to_string(), token)];
                env.push(self.ctx.exit_notice_env(""));
                env.extend(self.phone_daemon_env("")?);
                let env: Vec<(&str, &str)> =
                    env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
                let Ok(spawned) = proc::spawn_detached_env(
                    &launcher,
                    &argv,
                    Some(self.ctx.state_dir()),
                    &self.ctx.run_log,
                    None,
                    &env,
                ) else {
                    return die("could not start the iOS 15/16 launcher");
                };
                let Some(runner_pid) = pid::write(
                    &self.ctx,
                    &self.ctx.runner_pid_file,
                    spawned,
                    &expected,
                    Role::Runner,
                ) else {
                    return die(format!(
                        "the launcher did not become the exact expected runner process; inspect {}",
                        self.ctx.run_log.display()
                    ));
                };
                self.started_runner = true;
                ok(&format!(
                    "PID-verified runner launcher {runner_pid} (over {}; log: {})",
                    if host.is_some() { "Wi-Fi" } else { "USB" },
                    self.ctx.run_log.display()
                ));
                let started = Instant::now();
                loop {
                    proc::check()?;
                    if (on_usb && self.runner_session().is_some())
                        || lan_status.as_deref().is_some_and(|url| {
                            sys::runner_ok(url, Duration::from_millis(800), &self.ctx.runner_auth())
                        })
                    {
                        break 'launch started;
                    }
                    let log = std::fs::read_to_string(&self.ctx.run_log).unwrap_or_default();
                    let alive = pid::validate(
                        &self.ctx,
                        &self.ctx.runner_pid_file,
                        &self.legacy.runner,
                        Role::Runner,
                        false,
                    )
                    .is_some();
                    if legacy_ios::log_shows_invalid_service(&log) {
                        self.phase("ddi-fail", "ddi_needs_reboot", DDI_NEEDS_REBOOT_MESSAGE);
                        self.failure_kind = Kind::NeedsReboot;
                        return die(DDI_NEEDS_REBOOT_MESSAGE);
                    }
                    if !alive || started.elapsed() > Duration::from_secs(60) {
                        if legacy_ios::log_shows_locked(&log) {
                            if self.ctx.keepalive {
                                return self.locked_retry();
                            }
                            return die("the iPhone is locked, so the runner cannot start. Unlock it, then rerun setup.");
                        }
                        if legacy_ios::log_shows_not_installed(&log) {
                            let _ = std::fs::remove_file(&installed_file);
                        }
                        if attempt == 0 && !alive {
                            warn(&format!(
                                "the runner did not start ({}); launching once more",
                                legacy_ios::last_error(&log)
                            ));
                            continue 'attempts;
                        }
                        let reason = legacy_ios::last_error(&log);
                        self.remember_passcode_phone();
                        self.phase(
                            "building-fail",
                            "runner",
                            &format!("the iOS 15/16 runner did not start: {reason}"),
                        );
                        return die(format!(
                            "the runner did not start on the iPhone ({reason}); log: {}",
                            self.ctx.run_log.display()
                        ));
                    }
                    proc::sleep(Duration::from_millis(250))?;
                }
            }
            return die("the runner did not start on the iPhone");
        };
        ok(&format!(
            "device runner serving on device port {RUNNER_DEVICE_PORT} ({:.1}s after launch, started over {})",
            started.elapsed().as_secs_f64(),
            if host.is_some() { "Wi-Fi" } else { "USB" }
        ));
        self.phase("serving", "", "device runner serving — starting relay");
        self.from_probe = true;
        if host.is_some() {
            // Readiness seen on the LAN address: iOS already lets it there.
            if let Some(legacy) = self.legacy_ios.as_mut() {
                legacy.wifi_ready = lan_status.as_deref().is_some_and(|url| {
                    sys::runner_ok(url, Duration::from_secs(2), &self.ctx.runner_auth())
                });
                legacy.auth_enforced = lan_status
                    .as_deref()
                    .is_some_and(|url| runner_enforces_auth(url, &self.ctx.runner_auth()));
            }
        }
        self.write_legacy_record();
        Ok(format!("http://127.0.0.1:{RUNNER_DEVICE_PORT}"))
    }

    /// Let the runner onto the phone's network: iOS drops inbound LAN
    /// connections to an app it has not allowed (China's "wireless data"
    /// setting, or local network access) and asks only while the app is in
    /// front. Off the cable every path to the runner (usbmuxd's Wi-Fi
    /// attachment, or the LAN address behind IPU_RUNNER_ALLOW_LAN=1) needs this.
    /// Setup brings the runner's app to the front, answers the prompt and
    /// goes back to the Home Screen. Never fails setup.
    fn legacy_wifi(&mut self, url: &str, target_url: &str) -> Step<String> {
        let ip = sys::runner_get(
            &format!("{target_url}/status"),
            Duration::from_secs(4),
            &self.ctx.runner_auth(),
        )
        .and_then(|(_, body)| legacy_ios::status_ip(&body));
        let Some(ip) = ip else {
            warn("the runner reported no Wi-Fi address (is the iPhone on Wi-Fi?); it works over USB only");
            self.write_legacy_record();
            return Ok(target_url.to_string());
        };
        if let Some(legacy) = self.legacy_ios.as_mut() {
            legacy.lan_ip = Some(ip.clone());
        }
        // The relays already fall back to the LAN address when it was known
        // to answer before they started.
        let relays_have_lan = self.legacy_lan_host().is_some();
        let lan_status = format!("http://{ip}:{RUNNER_DEVICE_PORT}/status");
        let mut ready =
            sys::runner_ok(&lan_status, Duration::from_secs(3), &self.ctx.runner_auth());
        if !ready {
            info("Allowing the runner onto the iPhone's network (answering the iOS prompt)");
            ready = self.grant_network(target_url, &lan_status);
        }
        let auth_enforced = ready && runner_enforces_auth(&lan_status, &self.ctx.runner_auth());
        if let Some(legacy) = self.legacy_ios.as_mut() {
            legacy.wifi_ready = ready;
            legacy.auth_enforced = auth_enforced;
        }
        self.write_legacy_record();
        if !ready {
            warn(&format!(
                "the runner does not answer at {ip} over Wi-Fi; on the iPhone allow iPhoneUse-Runner in Settings › Privacy › Local Network (China models: Settings › Cellular › Apps Using WLAN & Cellular › WLAN & Cellular). USB control works meanwhile"
            ));
            return Ok(target_url.to_string());
        }
        ok(&format!("the runner also answers over Wi-Fi at {ip}:{RUNNER_DEVICE_PORT}"));
        if !relays_have_lan && self.legacy_lan_host().is_some() {
            // Restart the relays with the LAN address as their fallback.
            return self.relays(url);
        }
        Ok(target_url.to_string())
    }

    fn grant_network(&self, target_url: &str, lan_status: &str) -> bool {
        if self.endpoint_locked() {
            warn("the iPhone is locked, so the network prompt cannot be answered; unlock it and rerun setup to allow Wi-Fi");
            return false;
        }
        let runner = legacy_ios::runner_bundle(&self.ctx.bundle_id);
        let _ = legacy_ios::http_post_json(
            &format!("{target_url}/wda/apps/launch"),
            &serde_json::json!({ "bundleId": runner }),
            Duration::from_secs(20),
            &self.ctx.runner_auth(),
        );
        let deadline = Instant::now() + Duration::from_secs(12);
        let mut answered = false;
        while Instant::now() < deadline && !answered {
            if sys::runner_ok(lan_status, Duration::from_secs(1), &self.ctx.runner_auth()) {
                break;
            }
            let text = sys::runner_get(
                &format!("{target_url}/alert/text"),
                Duration::from_secs(5),
                &self.ctx.runner_auth(),
            )
            .and_then(|(_, body)| serde_json::from_slice::<serde_json::Value>(&body).ok())
            .and_then(|v| v.get("value").and_then(|v| v.as_str()).map(str::to_string));
            if text.is_some_and(|t| legacy_ios::is_network_prompt(&t)) {
                let buttons: Vec<String> = sys::runner_get(
                    &format!("{target_url}/wda/alert/buttons"),
                    Duration::from_secs(5),
                    &self.ctx.runner_auth(),
                )
                .and_then(|(_, body)| serde_json::from_slice::<serde_json::Value>(&body).ok())
                .and_then(|v| v.get("value").cloned())
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_default();
                if let Some(button) = legacy_ios::grant_button(&buttons) {
                    let _ = legacy_ios::http_post_json(
                        &format!("{target_url}/alert"),
                        &serde_json::json!({ "name": button }),
                        Duration::from_secs(10),
                        &self.ctx.runner_auth(),
                    );
                    ok(&format!("answered the iPhone's network prompt: {button}"));
                    answered = true;
                }
            }
            std::thread::sleep(Duration::from_millis(500));
        }
        let _ = legacy_ios::http_post_json(
            &format!("{target_url}/wda/homescreen"),
            &serde_json::json!({}),
            Duration::from_secs(10),
            &self.ctx.runner_auth(),
        );
        let deadline = Instant::now() + Duration::from_secs(8);
        while Instant::now() < deadline {
            if sys::runner_ok(lan_status, Duration::from_secs(2), &self.ctx.runner_auth()) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(500));
        }
        false
    }
}
