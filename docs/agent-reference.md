# iphone-use reference

Details behind [SKILL.md](SKILL.md). Read the section you need, when you need it.

- [Phone states and recovery](#phone-states-and-recovery)
- [Setup blockers](#setup-blockers)
- [HTTP API](#http-api)
- [Actions catalogue](#actions-catalogue)
- [Reading results: settle, delta, wait_for](#reading-results-settle-delta-wait_for)
- [Long lists: collect and scroll_find](#long-lists-collect-and-scroll_find)
- [Bounded element reads for heavy screens](#bounded-element-reads-for-heavy-screens)
- [Canvas image preconditions](#canvas-image-preconditions)
- [Gestures and controls](#gestures-and-controls)
- [When the person has to sign in](#when-the-person-has-to-sign-in)
- [Chat apps: multi-line messages](#chat-apps-multi-line-messages)
- [Getting files from the phone to the Mac](#getting-files-from-the-phone-to-the-mac)
- [MCP specifics](#mcp-specifics)
- [Task metrics, runs and advice](#task-metrics-runs-and-advice)
- [Flows: format, compat, saving, fixing](#flows-format-compat-saving-fixing)
- [Screens hidden from capture](#screens-hidden-from-capture)
- [Vision fallback](#vision-fallback)
- [Semantic intents](#semantic-intents)
- [Worked example: Apple Health export](#worked-example-apple-health-export)
- [Upgrade](#upgrade)
- [Filing issues](#filing-issues)

## Phone states and recovery

Status checks never take control. For initialization, health checks, or when no
unfinished user task needs the phone: report the state and stop. Do not
reconnect, hold, or poll screenshots/elements to keep it ready — idle release
is intentional, and every runner launch can make the operator type the
passcode.

`GET /agent/status` (MCP `phone_status`; MCP renames `runner_locked` → `locked`):

| `device_state` | Meaning | What to do |
|---|---|---|
| `ready` + `drivable:true` | Drivable | Proceed with the task. |
| `locked` | Phone is locked | Without a passcode the next `/agent/input` unlocks it first; with one, ask the operator to unlock it — only if the task needs the phone. While a session drives the phone it is kept from auto-locking (`IPHONE_USE_KEEP_AWAKE_SECS`). |
| `released` / `released:true` | Normal idle | Leave it unless the task needs the phone; then see *Reconnect* below. |
| `releasing` | Release in progress | Do not reconnect or hold. Wait, then reassess, only if the task still needs it. |
| reconnecting (`reconnecting:true`) | Bring-up running | If `setup_blocked_on` is set, follow `hint`; else report `setup_phase`/`setup_message` and poll. A first build after an Xcode update can take minutes. |
| `blocked` / `offline` | Something stands in the way | Read `hint` and `setup_blocked_on` (see [Setup blockers](#setup-blockers)); resolve it first. When the person has to act, relay `next_step` (`{zh,en}`, the same line the web page and iOS app show) instead of paraphrasing `hint`. |
| `degraded` | runner answers but the last read/action did not complete (heavy page, stalled app) | **Not** a blocker; `setup_blocked_on` is empty. Wait `retry_after_secs` (3s) and read again; do not restart anything. |
| `released` + `human_handoff:true` | The operator handed the phone to a person | Input answers `409 phone_handed_to_human`. Ask the operator before sending `{"mode":"agent"}`. Also set by `iphone-use pause` and by a passcode prompt cancelled on the phone; it survives daemon restarts. `iphone-use resume` clears it. |
| `released` + `ended_on_phone:true` | The person ended the session on the phone (both volume keys) | Nothing restarts the runner on its own and pre-warm skips it. Ask before acting; the next action or `{"mode":"agent"}` starts it again. |
| `released` + `runner_parked:true` + `ended_on_phone:false` | The test connection was invalidated or the parked evidence is unknown | Automatic schedules and prewarming stay off. A new explicit request may reconnect. `runner_parked_reason` describes the recorded evidence; it does not assert a human exit or a Wi-Fi cause. |

**First setup and selection.** `target_configured:false` with `recovery_owner:unconfigured`
means no target was selected; it does not inventory paired phones. `phone_instances`
returns installed daemon instances (`scope:installed_daemon_instances`), with each
available row's `target_configured` and `recovery_owner`. On the daemon's Mac,
inspect `xcrun devicectl list devices` and run `iphone-use doctor`. If multiple
phones plausibly match the task, ask which one. For an authorized, confirmed
target, use `IPU_RUNNER_UDID=<UDID> iphone-use setup` (add `--instance NAME`
for a named instance). Preserve ownership, private holds and human handoffs;
never use `--force` as routine recovery. `recovery_owner:external` must recover
on the owning host, not through local setup/restart. Do not loop setup or reconnect while
setup is active. After recovery, check status, re-read the screen and resume
the original task without replaying an uncertain mutation.

Status adds nullable `recovery` metadata for unconfigured targets and known
trust/authorization blockers: `cause`, `actor`, `action`, `pause_screen_reads`
and `verify`. Unconfigured recovery includes host discovery/doctor/setup command
templates and requires an unambiguous authorized target. Authorization handoffs
set `actor:person_on_phone`, `disclose_passcode:false`, `retry_reconnect:false`
and `prompt_detection:not_confirmed`: historical setup evidence is not a live
prompt detector. During sensitive input, pause screenshots, elements, the live
panel and other screen reads; the person enters any passcode only on the phone.
After they finish, check `phone_status`. `drivable:true` describes current
readiness, not a guarantee against a later iOS authorization prompt.

**Lock readiness.** `lock_readiness` says whether the phone will lock on its
own while nobody drives it, so an owner with many phones sees which ones get
stuck at the lock screen:

```json
"lock_readiness": {"passcode_protected": true, "auto_lock_secs": 30,
  "keep_awake": {"enabled": true, "supported": true, "active": false},
  "verdict": "will_lock_needs_person",
  "hint": {"zh": "这台手机设了锁屏密码，自动锁定 30 秒：…", "en": "This phone has a passcode and Auto-Lock 30 seconds: …"},
  "checked_at": 1791538375}
```

- `passcode_protected`: whether a passcode is set (lockdown `PasswordProtected`
  over USB or a Wi-Fi attachment, or the runner while it is up). Both sources
  only say "required right now", so `false` is recorded only from a locked
  phone; `null` until then (a phone that never locks may stay `null`).
- `auto_lock_secs`: the Auto-Lock setting in seconds, `"never"`, or `null`. The
  device runner reads it (no lockdown value carries it), so it is known once a
  runner from this release ran on the phone.
- `keep_awake`: whether keep-awake is configured (`enabled`), whether the runner
  has it (`supported`, `null` until asked) and whether it is holding the phone
  awake now (`active`).
- `verdict`: `ready` (Auto-Lock is Never), `will_lock_needs_person` (passcode
  set: after a pause a person must unlock it), `will_lock_auto_unlocks` (no
  passcode: the next `/agent/input` unlocks it) or `unknown`.
- `hint`: one line for a person, `{zh, en}`, naming the fix (Auto-Lock → Never).

The values are cached (refreshed when the runner comes up and every 5 minutes,
kept across daemon restarts), so a released phone shows its last reading.
Report a `will_lock_needs_person` hint to the owner; never ask for, store or
type a passcode.

**Which phone.** `device` names the phone this daemon drives, read from
lockdown (USB or a Wi-Fi attachment) and cached in the instance state dir, so
an unplugged phone keeps its last reading; `null` until a first read:

```json
"device": {"name": "Leo's iPhone", "model": "iPhone X", "product_type": "iPhone10,3", "ios": "16.5"}
```

`model` is the marketing name for `product_type`, or `product_type` itself
when the daemon does not know that identifier. Refreshed when the runner
comes up and every 30 minutes.

**Simulator (preview).** A daemon driving an iOS Simulator adds
`"target":"simulator"` to `/agent/status`; a phone's status has no `target`. In that
case, `device` holds the simulator's `name`, `model`, `runtime` (`"iOS 18.2"`), `ios`,
`udid` and `"simulator":true`. `lock_readiness.verdict` is always `"ready"` (`applicable:
false`). Logs, crashes, location, install and `GET /agent/apps` work the same way, but
install takes a simulator `.app`, not an `.ipa`. Recording goes through `simctl io
recordVideo`: its status and summary carry `"via":"simctl"` and no `frames`, `width` or
`height`. While the runner is not actionable, `device_state` is `booting` when the
simulator is still booting and `shutdown` when it is off; wait, or run `iphone-use
simulator start` again.

**Task end and reconnect on use.** On a daemon-managed runner
(`recovery_owner:"daemon"`), `POST /agent/owner {"release":true}`
(`phone_release_owner`) ends the task and the daemon stops the device runner
right away — on a passcode phone too — so the phone leaves automation mode
between tasks; a lease that lapses without a release counts as a task end as
well. A live viewer, an active `phone_hold` or a running recording keeps the
runner until they end. `IPHONE_USE_TASK_END_RELEASE=0` keeps the runner until
the idle window. An external runner is never stopped by this daemon. Nothing
brings the phone back on its own: no status read, session start or health
check does (unless `IPHONE_USE_MCP_PREWARM=1` opts into pre-warming on those). The next MCP tool that needs the phone (reads, taps,
batches, flows, a recording start) reconnects, waits up to 150 s and then
runs (not during a private hold); when a
person has to act it answers `phone_not_ready` (`outcome:"not_sent"`) with the
wait and the next step — for `needs_passcode_on_phone`, if the phone shows
the passcode prompt, ask the person to enter it there and call the tool again.
`IPHONE_USE_MCP_RECONNECT_ON_USE=0` turns that off. HTTP clients keep the
behaviour below.

**Reconnect** only when the current task needs the phone, `recovery_owner` is
`daemon`, blockers are resolved, and no release/reconnect is in progress. Send
it once, then poll status until `drivable:true` (MCP: `phone_reconnect` with
`wait_secs`, e.g. 180, does the polling and returns `wait.outcome`
`drivable` / `blocked` / `retrying` / `stopped` / `timeout` with the compact
final status). After a failed setup round, status carries `setup_retry`
(`{kind, attempt, next_in_secs}`) while the supervisor has its own retry
scheduled; a blocker it is about to retry (a Wi-Fi tunnel that was briefly
not found) often clears with no one touching the phone. The wait keeps going
across such a retry, and returns `retrying` when the retry is due within a
minute but after the wait would end: check status after `next_in_secs` before
asking a person to plug in or unlock the phone. A retry further out than a
minute (a slow backoff), or a blocker that held for 20 s across one retry,
returns `blocked`:

```bash
curl -s -H "$AUTH" -H "$MUTATION" -H 'Content-Type: application/json' \
  -X POST "$HOST/agent/mode" -d '{"mode":"agent"}'      # MCP: phone_reconnect
```

`503 setup_in_progress` means an interactive setup or another supervisor
bootstrap already owns the transition. That request did not start a second
reconnect; poll status and let the current setup finish. If the response is
`setup_coordination_unavailable`, check the daemon log before trying again.

The target is canonical: to switch devices, change `IPHONE_USE_UDID`, rerun
setup, and restart the daemon. Never pass a one-off UDID. `503
device_release_in_progress` (with `Retry-After`) means release already started.

**Owner lease.** Name yourself on every state-changing request with
`X-Phone-Owner: <session-name>` (MCP does it from `IPHONE_USE_OWNER`, else
`mcp-<pid>`). Status shows `owner` and `owner_lease_remaining_secs`. If `owner`
is someone else, do not drive: control calls answer `409 phone_owned`. Never
send `X-Phone-Owner-Takeover: 1` unless the user confirms the other session is
abandoned. Release yours when done: `POST /agent/owner {"release":true}` / MCP
`phone_release_owner`.

MCP also sends a public process-correlation header for its default owner name
(and numeric HTTP-session suffix). On macOS/Linux it binds the boot/PID
namespace, PID and process start stamp. The daemon verifies local identities
against the OS and the MCP executable before registering them. When that
process exits, becomes a zombie or its PID is reused, a control claim, status
check, or idle/keep-awake sweep can reclaim the lease and revoke its old epoch.
It does not restart the Runner. An active private user handoff defers reclamation
until the handoff ends; hold/privacy state is never cleared by the reaper.

A foreign, custom or legacy owner without verified local process metadata is
not reclaimed from a coincident local PID. Those leases retain normal expiry
and explicit release/takeover rules. Upgrade/restart both MCP and daemon for
new leases to carry the correlation; an unidentified live lease is not upgraded
on a same-name refresh. Permission-denied or unsupported process inspection
is not evidence of process exit.

409 phone_owned diagnostics include owner_pid, owner_pid_alive_locally,
owner_process_verified_local, owner_idle_secs, owner_lease_remaining_secs and
screen_private_secs. Local liveness is just this host's PID observation;
it never establishes that an unidentified/foreign owner has stopped.
Idle time uses actual admitted activity, separate from a hold-extended expiry.
A different supplied process identity cannot refresh or release a same-named
lease. Release also checks the captured owner epoch before clearing it, so an
old request cannot erase a successor's lease.

**A person driving too.** A person's remote viewer (the iOS app, owner
`ios-remote`; a `/phone` browser, owner `web-` plus 12 hex) never takes or
renews the lease, and your lease never blocks it. For a short window after
each of their gestures (`IPHONE_USE_HUMAN_ACTIVE_MS`, default 3000) your
control calls answer `409 human_active` with `outcome:"not_sent"`,
`retry_safe:true`, `retry_after_ms` and `Retry-After`: nothing was sent and
your lease is unchanged. MCP waits these out (up to about 15 s) and resends; a
plain HTTP client sleeps `retry_after_ms` and resends. A batch that is running
when the person starts stops before its next step with the same error and the
usual `failed_step`/`applied_actions`/`retry_safe`: never replay applied steps.
The gesture also makes every element snapshot read before it stale: a
snapshot-bound tap answers `stale_element_snapshot`; read `/agent/elements`
again. Status shows `human_active`, `human_active_ms_left` and
`last_human_input_ms_ago`. Between two agents nothing changes: one lease,
`phone_owned` for the other.

**Watching is read-only.** Status, `/agent/elements`, screenshots and the
live view never take the lease, so a second session can watch while another
drives. Its reads do not renew, revoke or change the owner's lease or element
snapshots; only control calls are refused `phone_owned`.

**Hold.** For a human-in-the-loop pause inside a task (operator types a PIN,
approves a prompt, fetches a code): `POST /agent/hold {"secs":600}` / MCP
`phone_hold(secs)` (max 14400; 0 clears). Clear it when the pause ends. A hold
prevents idle release and does not prove readiness. Taking a new owner lease
can also trigger policy-gated pre-warm on a released phone; check status before
sending input. Never use it
to keep the phone ready without a task. Taking a hold extends your owner
lease to cover it, so no other session can drive the phone during the pause.
A live owner lease also prevents idle release; the idle window starts when you
release it. `"private":true` (MCP `phone_hold(secs, private=true)`) is for the
person signing in: until the hold ends or is cleared nobody reads the screen —
screenshots, `/agent/elements` and live video answer `423 screen_private`, open
streams end, and status shows `screen_private_secs`. A later hold without
`private` lifts it.

Standalone `/agent/screenshot` and `/agent/elements` reads carry the privacy
generation from their start through response-body publication. A private hold
invalidates in-flight reads, queued bodies and settled-frame caches even if the
hold is lifted before they finish. MJPEG/H.264 subscriptions from that earlier
generation end; a new permitted viewer can start a fresh producer. Cleaning up
an already expired deadline preserves work begun after expiry. The live panel
clears its previous image on failed captures, including a body interrupted after
HTTP headers. Bytes already committed to the connection cannot be recalled.
Action-attached observations have a separate action receipt contract.


**Pre-warm.** A released phone may already be coming back when you look:
`warming:true` means the daemon started the bring-up ahead of time. MCP startup
and status only request pre-warming with `IPHONE_USE_MCP_PREWARM=1` (off by
default); initialize and discovery otherwise make no daemon requests.
Poll status until `drivable:true`
instead of calling reconnect. `POST /agent/prewarm {"reason":"status"}` asks
for it explicitly; the answer is `started` or `skipped` with a reason
(`no_recent_activity`, `locked`, `rate_limited`, …) and never takes the lease.

### Wi-Fi cold starts

On a paired CoreDevice Wi-Fi connection the managed supervisor can reuse a
previously verified Runner installation. The first launch after a product
change still installs it. Subsequent launches require the same device,
build key, signed executables and provisioning profile, and target the
specific installation directory. A missing directory permits one normal
install attempt. An uncertain launch, lock or trust prompt does not trigger
that fallback. Set `IPU_RUNNER_WIFI_REUSE=0` in the supervisor environment
to use normal installation on every launch. Interactive setup also forwards
this setting. Set it to `1` during setup to restore the default. Before
downgrading, pause the managed Runner with the current version. Older
supervisors may not recognize the new Wi-Fi launch arguments.

When that installation is recorded and the phone's tunnel is down (iOS 17 or
later), the supervisor starts Xcode at once. Xcode opens the tunnel itself,
while setup asks CoreDevice for the tunnel and lock state beside it. If the
phone turns out to be locked, the launch stops, setup reports `locked`, and it
launches again after the unlock. If the phone cannot be reached, the launch
stops with the usual `usb` blocker. An unreadable answer decides nothing.
Every other start checks the phone first. `runner-agent.log` reports the
answer as `Wi-Fi checks beside the launch`.

Check `runner-agent.log` for connection, device preparation, local product,
launch-to-listener and relay timing. `setup_total` ends at supervisor
verification. Check `phone_status.drivable` separately before sending input.
An elapsed timer is not evidence of a passcode prompt.

## Setup blockers

`setup_blocked_on` is one of `warp | proxy | not_connected | usb | trust | ddi | account |
automation_mode_disabled | needs_passcode_on_phone | locked_after_restart | automation_not_allowed |
wifi_automation_refused | xcode_too_old | ios_too_old |
ddi_needs_reboot | legacy_needs_usb | locked | runner` (empty = known prerequisites passed;
KeepAlive keeps the last concrete blocker while it re-checks).

- **`warp`** (the #1 blocker): Cloudflare WARP or another VPN wedges the
  CoreDevice tunnel when its Split Tunnel exclusions omit `fe80::/10` or the
  device RSD range `fd00::/8`. If WARP is only needed for some destinations,
  prefer **Traffic only** mode with Split Tunnels **Include** limited to those
  IPs (avoids the Local proxy timeout that breaks long Git uploads). For
  full-tunnel WARP, add both IPv6 exclusions to the Zero Trust device profile.
  `warp-cli disconnect` is only a temporary workaround. `iphone-use doctor`
  tells the states apart.
- **`not_connected`**: the iPhone is not connected to this Mac at all (usbmuxd
  does not list it and CoreDevice reports it unavailable). Ask the operator to plug
  it in over USB (or join the same Wi-Fi) and unlock it. Nothing is rebuilt while it
  is away; the managed service reconnects on its own when it comes back. The relays
  are not the problem; do not reconnect or run doctor for this.
- **`proxy`**: an enabled macOS HTTP/HTTPS/SOCKS entry is malformed or points at
  a loopback port with no listener; start that proxy app or disable the stale entry.
- **`trust`**: can mean computer pairing or developer-certificate approval.
  For **Trust This Computer**, the person unlocks and confirms on the iPhone.
  If `setup_message` reports an untrusted **Apple Development** certificate,
  on the iPhone open **Settings > General > VPN & Device Management**,
  select the matching **Apple Development** certificate and trust it. This is
  separate from **Trust This Computer** pairing. If no certificate or prompt
  appears, run doctor and inspect the runner log instead of looping reconnect.
  A separate passcode/UI automation authorization may appear later; the person
  handles it on the phone while screen reads are paused.
- **`automation_mode_disabled`**: the runner did not become ready for UI
  automation (for example, "Timed out while enabling automation mode"). Check
  **Settings › Developer › Enable UI Automation** and handle a prompt if one
  appears. If already enabled and authorized, inspect the CoreDevice connection
  and runner log. KeepAlive retries; do not loop reconnect.
- **`needs_passcode_on_phone`**: setup recorded a possible requirement for
  on-phone authorization. Handle a passcode or Allow prompt only if one appears.
  If the operator already authorized it, inspect the CoreDevice connection and
  runner log; an old blocker is not proof that a prompt was ignored. Cached
  passcode presence no longer converts generic automation failures into this
  blocker. Idle policy remains conservative (`keep_runner_alive`).
- **`locked_after_restart`**: a phone this Mac knows is on USB but usbmuxd does
  not list it — it restarted and nobody has unlocked it since. A person enters
  the passcode once; it connects on its own. Not an Xcode problem.
- **`xcode_too_old`**: the runner exited with code 74 (testmanagerd refused the
  IDE channel) and the phone runs a newer iOS than the selected Xcode SDK;
  `setup_message` names both versions. Only installing an Xcode that supports
  that iOS (a beta Xcode for a beta iOS) fixes it; a person can give just this
  phone that Xcode with `iphone-use setup --xcode <Xcode.app>`. KeepAlive waits
  15 minutes between attempts; do not reconnect.
- **`ios_too_old`**: this Mac cannot drive the phone's iOS yet. iOS 15 and 16
  are driven without an iOS update through the legacy path (below), which
  needs App Store Connect API-key signing (`IPU_RUNNER_ASC_KEY_PATH`, `IPU_RUNNER_ASC_KEY_ID`,
  `IPU_RUNNER_ASC_ISSUER_ID` of a paid developer account): the selected Xcode cannot
  see the phone, so only the API can register it and provision the runner.
  iOS 14 and older are below the runner's floor and need an iOS update.
  `setup_message` says which case it is. A cable, WARP or a retry does not
  help; KeepAlive waits 15 minutes between attempts; do not reconnect.
- **`ddi_needs_reboot`** (iOS 15/16): a stale Developer Disk Image is mounted;
  lockdownd answers every developer service with `InvalidService` even after
  setup remounted the right image. Ask a person to restart the iPhone once and
  keep it plugged in and unlocked; KeepAlive re-checks every few minutes.
- **`legacy_needs_usb`** (iOS 15/16): the runner of such a phone runs over USB
  only (see the legacy path below); ask a person to plug it in, unlocked. The
  managed service starts it as soon as usbmuxd lists the phone on USB.
- **`automation_not_allowed`**: the runner's IDE channel was not established
  (exit code 74), although the selected Xcode supports the phone's iOS. The
  cause is unconfirmed. Keep the phone unlocked, check **Settings › Developer ›
  Enable UI Automation**, and handle a prompt if one appears. If already
  authorized, inspect the CoreDevice connection and runner log. KeepAlive retries
  with backoff; do not loop reconnect.
- **`wifi_automation_refused`**: the same session failure observed over Wi-Fi.
  This does not establish a permanent Wi-Fi restriction or an unanswered prompt.
  Inspect the CoreDevice tunnel. Starting over USB is a recovery option; verify
  fresh screen reads after unplugging before relying on Wi-Fi. Existing retry
  and idle policies are retained: a previously failed Wi-Fi start keeps a working
  runner alive, retries use a 15-minute backoff, and USB arrival prompts a retry.
  Proxy or VPN settings are never changed automatically.

**`keep_runner_alive`** (in `/agent/status`): `null`, or
`{"reason":"relaunch_needs_person","because":"passcode"|"wifi_start_refused","hint":{zh,en}}`
when idle release keeps a runner that is up because starting it again may need a
person (a passcode phone, or the Wi-Fi case above). The screen still auto-locks; only
the runner process stays. `IPHONE_USE_IDLE_RELEASE=force` on the daemon turns it off.
- **`usb`**: the configured iPhone is neither on USB nor on its encrypted
  CoreDevice Wi-Fi tunnel (or `IPU_RUNNER_TRANSPORT=usb` requires the cable). Off the
  cable, setup and relaunch go through that tunnel on their own, with no flag;
  ask the operator to plug the phone in or keep it unlocked on the Mac's network.
- **`locked`**: unlock the phone. **`ddi` / `account` / `runner`**: follow `hint`.

### iOS 15 and 16 (the legacy path)

Xcode 26 and later cannot see an iOS 15/16 phone at all, so setup drives it
without Xcode's device support: it builds the runner for `generic/platform=iOS`,
swaps Xcode's iOS 17-only test host for a small host of its own
(`runner/IPhoneUseRunner/LegacyHost/main.m`), registers the phone and creates a
development profile through the App Store Connect API, downloads the pinned
Developer Disk Image for that iOS (doronz88/DeveloperDiskImage, sha256-checked,
cached in `~/.iphone-use/ddi/`), and mounts it (proving testmanagerd starts),
installs and launches the runner with `iphone-use-legacy-launch` (crates/legacy-launch,
on the MIT `idevice` crate). From there it is the usual runner on the usual ports
and relays. `GET /agent/status` adds `legacy_ios`: `{ios, wifi_ready, lan_ip,
launch_transport, unplug_ok, wifi_off_ok}` (else `null`).

The runner lives as long as the launcher's testmanagerd session. Setup launches
over Wi-Fi (lockdown at the phone's LAN address, heartbeat held) whenever that
answers, so `unplug_ok: true` means the cable can be pulled and restarts also go
over Wi-Fi; `launch_transport: "usb"` means pulling the cable ends the runner, and
`wifi_off_ok: true` that Wi-Fi can go off. Losing the path the runner was started over
(Wi-Fi off after a Wi-Fi start, the cable pulled after a USB start) ends it while the
phone stays reachable the other way; the supervisor then starts it again over that
path on its own (about 15 s, `device_state: reconnecting`; requests in between are
refused `not_sent`) instead of treating it as the person ending the session. Check
`unplug_ok` / `wifi_off_ok` before a step that drops one of them on purpose.
This Wi-Fi start is what `IPU_RUNNER_TRANSPORT=auto` (the default) means for iOS 15/16,
which has no CoreDevice tunnel: lockdown's TLS session with this Mac's pair record,
not a plain LAN relay. `IPU_RUNNER_TRANSPORT=usb` turns it off (cable only). Controlling
the runner off the cable is a separate question: usbmuxd's Wi-Fi attachment does not
carry the runner's port (measured on an iPhone X, iOS 16.5: runner alive on its LAN
address, relay dead), so only a LAN relay reaches it. The runner refuses requests
not signed with its per-launch token, so setup enables that relay by default once the
runner has proved it (an unsigned `/status` gets 401); a runner older than request
signing still needs `IPU_RUNNER_ALLOW_LAN=1`. The LAN path is signed but not encrypted:
screen contents cross the Wi-Fi in the clear. `unplug_ok` is true for a Wi-Fi start
with that relay; otherwise keep the cable in. Idle release
works as usual; the next request starts the runner again in ~8–12 s.

Repeated bootstrap requests hide the real blocker — fix it, then reconnect once.

The native runner's 8100/9100 listeners refuse any request not signed with the
token setup generates at each runner launch (`<state dir>/runner-token`, 0600;
HMAC-SHA256 over method, target, body, timestamp and a one-time nonce, so a captured
request cannot be replayed or altered). Daemon bearer auth protects `/agent/*`.
The Mac's relays listen on loopback only
and reach the phone over USB or, off the cable, through CoreDevice's encrypted
Wi-Fi tunnel (`transport: "wifi-tunnel"`, the default `IPU_RUNNER_TRANSPORT=auto`;
`IPU_RUNNER_TRANSPORT=usb` requires the cable). A LAN relay to the phone's address
(`transport: "wifi"`) is used by default only for an iOS 15/16 runner that enforces
request signing; anything else (the socat relay, a runner older than request
signing) needs the explicit `IPU_RUNNER_ALLOW_LAN=1`. The LAN path is unencrypted: use it
only on a trusted network.

## HTTP API

| Call | Purpose |
|---|---|
| `GET /agent/status` | `{ok, backend, device_state, screen_state, runner, runner_actionable, runner_locked, drivable, screen_reads_ok, released, owner, hint, setup_blocked_on, setup_phase, setup_message, version, latest, update_available, lock_readiness, keep_runner_alive, device, …}` — gate on `drivable`. `screen_reads_ok:false` with `drivable:true` means the element tree cannot be read right now but input works: use OCR and coordinates |
| `GET /agent/capabilities` | What this build supports + whether the phone is drivable now (`blocked_by`); touches nothing |
| `GET /agent/elements` | UI as text: `{snapshot, elements:[{kind,label,identifier?,rect,depth,value?,enabled?,visible?,accessible?,focused?,placeholder?}], ax_stats, alert?, registry?}`. `?since=<snapshot>` returns a `delta` `{added,changed,removed,unchanged}` (+ `app_changed`) instead of the full tree. With `IPHONE_USE_ELEMENTS_AFFORDANCES=1` rows also carry `actions`, `selected`, `min`/`max`. `?scope=`, `?query=` and `?limit=` filter the same read ([below](#scoped-and-searched-reads)). `?ocr=auto` adds `ocr:{rows,source}` text rows when the tree is unusable, `?ocr=force` always ([below](#vision-fallback)) |
| `GET /agent/screenshot` | Device PNG. `?max_side=1200` shrinks it (~0.9k image tokens instead of ~1.5k; MCP's default) and lets a current live frame answer while someone watches. `X-Capture-Redacted: 1` = wireframe of a protected screen ([below](#screens-hidden-from-capture)); `?raw=1` untouched. A sized request is shrunk and JPEG-encoded on the phone, so a slow link carries ~50–100 KB instead of a multi-MB PNG. A capture the link cuts or times out is retried once smaller (`X-Screenshot-Degraded: max_side=N`); a failure is JSON with `cause` (`timeout`, `body_truncated`, `connection_lost`, `connect`, `runner_error`), `transport` and `attempts` (504 on timeout, else 502). `?overlay=elements` numbers each interactive element on the picture ([below](#vision-fallback)) |
| `POST /agent/input` | One action; `?return=delta` adds the settled change |
| `POST /agent/actions` | `{"steps":[…]}`: up to 24 `action` / `wait_for` / `pause` steps, validated first, stops at the first failure |
| `POST /agent/collect` | Read a list across pages: rows of `row_kind`, one swipe per page, deduplicated ([below](#long-lists-collect-and-scroll_find)) |
| `POST /agent/scroll_find` | Is this label on screen and tappable? Swipe at most `max_swipes` (default 1) to find it ([below](#long-lists-collect-and-scroll_find)) |
| `GET /agent/flow/draft` | The daemon's recorded trail as a flow v1 draft ([below](#saving-a-flow)) |
| `GET /agent/activity` | What agents did, in plain words, for people watching: `{items:[{seq,at_ms,text,text_zh,owner?}], next, budget?}`; `?since=<next>` for newer lines only ([below](#owner-limits-and-the-activity-feed)) |
| `GET /agent/logs`, `POST /agent/logs` | The phone's system log: `POST {"action":"start"\|"stop"\|"clear"}` → `{ok, capturing}`; `GET ?since=&process=&contains=&level=&limit=` → `{items:[{seq,ts,process,subsystem?,pid,level,message}], next, capturing, missed?, stopped?}` ([below](#device-logs-crash-reports-location-and-recording)) |
| `GET /agent/crashes`, `GET /agent/crashes/<name>` | Crash reports: `?process=&since=&limit=` → `{items:[{name,folder?,process,time,stamp?,size}]}`; one report → `{name, text, size, truncated}` (first 2 MB) |
| `POST /agent/location` | `{"lat":…,"lon":…}` or `{"clear":true}`: simulated GPS position; one action |
| `POST /agent/record`, `GET /agent/record` | Screen recording to MP4: `{"action":"start"}` → `{recording}`, `{"action":"stop"}` → `{summary:{path,seconds,frames,bytes,width,height,ended?}}` |
| `GET /agent/app-notes?bundle=`, `PUT …` | Per-app notes (markdown, ≤16 KB): `{bundle, text, updated_at?}` ([below](#app-notes)) |
| `GET /agent/reference` | This document, as compiled into the running daemon (`text/markdown`) |
| `GET /agent/apps` | Installed apps `{device, apps:[{bundle,name,version,bundle_version,system,…}]}`; `?bundle=`; cached 10 min (`?refresh=1`). `503 apps_unavailable` = unknown, not "not installed" |
| `GET /agent/apps?query=<name>` | App lookup by name: `{candidates:[{name,bundle_id,source,installed_verified,match,publisher?}], installation_checked, warnings}`. `source=auto` (phone's app list → bundled catalog → App Store, searched unless a local match is exact), `installed`, `catalog` (offline), `apple` (`country` defaults to `IPHONE_USE_STORE_COUNTRY`, else the store the phone's apps came from, else its Region setting, else `cn` with a warning; `country_source` says which; rate limited). Exact matches hide partial ones. MCP `phone_apps` |
| `GET /agent/intents`, `POST /agent/intent` | Semantic intents ([below](#semantic-intents)) |
| `POST /agent/mode`, `/agent/hold`, `/agent/owner`, `/agent/prewarm` | Reconnect / hold / release lease / pre-warm ([above](#phone-states-and-recovery)) |
| `POST /agent/runner-handoff` | Setup's: after it verifies a new runner the daemon still reports down, the daemon drops its state from the previous runner and probes again; answers `{up, actionable, locked, retried, error}`. Agents never need it |
| `GET /agent/mjpeg` | The live screen as MJPEG (`multipart/x-mixed-replace`, ~28 fps; the cap is the runner's capture rate, not USB vs Wi-Fi). Browser cookie or agent bearer; `?stream_id=` names the viewer, `?mode=performance` (default) or `quality`. A browser renders it in `<img src="/agent/mjpeg">`; models use `/agent/screenshot` |
| `GET /agent/h264`, `POST /agent/h264/keyframe` | The same feed as H.264 (~10× less bandwidth; wire format in `crates/server/src/video.rs`), same auth, query and viewer accounting. `keyframe` (needs `X-Phone-Control: 1`) asks for a fresh entry point when a viewer's decoder dropped frames → `{ok}`; keyframes otherwise go only to new viewers and every ~10 s |
| `GET /agent/flows` | The flows this daemon can run, registry and local: `?app=<bundle or name>`, `?category=` → the JSON `iphone-use-mcp flow list --json` prints. A store error answers `{ok:true, flows:[], note}` |
| `POST /agent/flow/run` | `{"id":"app/flow", "inputs"?:{"k":"v"}, "confirm"?:bool}` → `{ok, result}`: runs the flow in this process as the caller's `X-Phone-Owner` (else `flow-run`). `confirm` is required for a flow that sends, pays or deletes. 400 `id_required`, 503 `not_ready` before the scheduler is up |
| `GET /agent/flow/record`, `POST /agent/flow/record` | Record a flow from what is done on the phone. GET → `{ok, recording, steps, draft}`. `POST {"action":"start"\|"stop"}` → `{ok, recording}` (+ `draft` on stop): every step applied through `/control`, `/agent/input` or `/agent/actions` lands in the recording, a person's coordinate taps as the element under the finger |
| `POST /agent/flow/save` | `{"id":"app/name", "name"?, "description"?, "flow"?:{…}}` → `{ok, saved}`: installs the flow into this daemon's local store, where schedules and tasks find it. Without `flow`, the running or last recording, else the current trail's draft, is saved (404 `no_trail`); 422 `invalid_flow`. Never publishes anywhere |
| `POST /agent/task`, `GET /agent/task/<id>`, `POST /agent/task/<id>/<verb>`, `GET /agent/tasks` | A goal in plain words the daemon carries out by itself: `{"goal", "app"?, "app_fresh"?, "max_steps"?, "models"?, "confirm"?}` → 202 `{id, status}` (409 `task_running` while another runs). `GET` (`current` for the running or last task; `?since=n` for the steps after `n`) → `{id, goal, status, phase, planned_action, flow, steps, confirm, summary, error, …}`. Verbs: `confirm {"approve":bool}`, `cancel`, `pause`, `resume`. `tasks` → the last 20, newest first, without steps. Full shapes: [`agent-task.md`](agent-task.md) |
| `GET /agent/schedules`, `POST /agent/schedules` | Scheduled flows and test suites. GET → `{ok, schedules:[{id, name?, cron, kind:"flow"\|"test", target, inputs, confirm_side_effects, webhook (host only), enabled, window_mins, jitter_mins, created_at, next_run_at?, next_cron_at?, last_run}], mcp_available}`. POST (`X-Phone-Control: 1`) `{cron, kind, target, inputs?, confirm_side_effects?, webhook?, name?, window_mins?, jitter_mins?, enabled?}` → 201 `{ok, schedule}`; `target` is a registry id or an absolute flow file, a test target an absolute suite path. `jitter_mins` (0–60, default 0) starts each occurrence at its cron minute (`next_cron_at`) plus a random offset in `[0, jitter_mins)` minutes, drawn once and persisted as `next_run_at`; `window_mins` counts from that time. It must be shorter than the gap between two fire times of the cron line. 400 `invalid_cron`/`invalid_target`/`invalid_jitter`, 503 `mcp_unavailable` |
| `PATCH /agent/schedules/<id>`, `DELETE /agent/schedules/<id>` | `PATCH {"enabled"?: bool, "jitter_mins"?: 0..60}` → `{ok, schedule}` (a jitter change re-draws the offset of the planned occurrence from the same cron minute; resuming a running schedule keeps its plan); 400 `invalid_jitter`; `DELETE` → `{ok, deleted}`. 404 `no_such_schedule` |
| `POST /agent/schedules/<id>/run` | Queue a run now → 202 `{ok, run}`; 409 while a run of that schedule is still open |
| `GET /agent/schedules/<id>/runs`, `GET /agent/schedules/runs` | `{ok, runs:[{id, schedule_id, scheduled_for, deadline, state, manual, attempts, next_attempt_at?, reason?, started_at?, finished_at?, duration_ms?, exit_code?, summary?, error?, artifacts?}]}`, newest first; `state` is `pending`, `postponed`, `waiting_unlock`, `running`, `passed`, `failed`, `missed` or `skipped`. 404 `no_such_schedule` |
| `POST /agent/login-link` | → `{ok, url, lan_url, remote_url, expires_in_secs}`: one-time sign-in links for the installer and `iphone-use login`. `url` signs this Mac's browser in (loopback), `lan_url` is the scan-to-connect page a phone on the LAN reaches (`null` on a loopback-only daemon), `remote_url` the same through the tunnel. Each carries its own single-use code; the password is never part of a URL |
| `POST /agent/phone-daemon/pair` | → `{ok, link, port, expires_in_secs, svg}`: a one-time link and QR code that pair the iPhone app with the daemon running inside this phone's runner ([`agent-task.md`](agent-task.md#the-phones-own-daemon-credentials)). 503 `no_runner`/`runner_unreachable`/`runner_busy`, 409 `runner_too_old` |

Every state-changing POST needs `X-Phone-Control: 1`; a 403 names the missing
header — fix the request once, do not repeat it. Give your client **at least
40s** on `/agent/elements`: the daemon retries a failed source read until its
own 35s deadline, so a shorter client timeout hands you an empty body that is
your timeout, not an empty screen. Five consecutive auth failures lock you out
for 30s.

## Actions catalogue

Coordinates are normalized `[0,1]` (`0,0` top-left).

```jsonc
{"type":"launch_app","bundle":"com.apple.Health"}       // or "name":"健康" for built-in apps
{"type":"launch_app","app":"微信"}                       // any app's exact name, or a loose name that starts a word of exactly ONE installed app ("idol ludo" → Idol Ludo Board); the step result's `resolved` {app,name,bundle_id,match} says which; 422 ambiguous_app|app_not_found|app_not_installed (+candidates), nothing sent
{"type":"open_url","url":"https://example.com/page"}    // http/https always; other schemes only if the owner allows them (403 url_scheme_not_allowed)
{"type":"tap","element":3,"snapshot":"…"}               // from the SAME elements read
// A token from an older read of the SAME screen still works when the screen only changed a little
// (clock, badge, a switch you just flipped, keyboard): the row is found again by kind + identifier +
// label + enclosing rows, never by value or frame. Another app, another page (navigation bar differs),
// a new alert/sheet, most rows replaced, or a row with no label/identifier → 409 stale_element_snapshot;
// two look-alikes nothing tells apart → ambiguous. Either way nothing is sent: read again.
// When it does act on a changed screen, the result carries "rebound":{"from":3,"to":4} (old index → live index).
{"type":"tap","label":"新备忘录"}                         // exact, unique; add "kind":"Button" if a StaticText shares it
{"type":"tap_locator","locator":{"identifier":"save"}}  // label/identifier/kind/value/focused/enabled/visible, label_contains/value_contains, within
{"type":"tap","x":0.5,"y":0.3}                          // last resort
{"type":"text","text":"Health"}                         // into the FOCUSED field; up to 20000 chars (see long text below)
{"type":"text","text":"Health","submit":true}           // then Return, once, only if the focused field reads back as the text (see type and submit below)
{"type":"set_value","element":5,"snapshot":"…","value":"你好"}  // write a field directly; 409 value_not_applied → tap + text instead (web views); password fields fall back to typing by themselves
{"type":"key","name":"return"}                          // return|enter|send|go|search fire Return; escape, space, tab, delete/backspace, arrows
{"type":"keyboard"}                                     // dismiss the keyboard
{"type":"shortcut","name":"home"}                       // home | spotlight | lock | switcher | save_screenshot | volume_up | volume_down (switcher: App Switcher through a hardware bridge, see `hardware` in status; refused with needs_hardware_bridge without one)
{"type":"scroll","x":0.5,"y":0.5,"dx":0,"dy":80}        // ≈15% of a screen; ≈400 → 75%
{"type":"scroll","element":7,"snapshot":"…","dy":120}   // inside that element only
{"type":"scroll","page":true,"dy":300}                  // the page scroller (long web forms); 422 no_page_scroller if none
{"type":"swipe","x1":0.5,"y1":0.8,"x2":0.5,"y2":0.2}    // also drag (+hold_ms), longpress (+duration_ms)
{"type":"drag","points":[{"x":0.3,"y":0.4},{"x":0.13,"y":0.5,"dwell_ms":900},{"x":0.5,"y":0.4}],"hold_ms":400,"duration_ms":300}
{"type":"multi_longpress","points":[{"x":0.3,"y":0.5},{"x":0.5,"y":0.5},{"x":0.7,"y":0.5}],"duration_ms":1500}
{"type":"pinch","x":0.5,"y":0.5,"scale":0.7}            // two-finger pinch: <1 zooms out, >1 zooms in
{"type":"back"}                                         // left-edge swipe, not a Back button
{"type":"alert","button":"允许"}                        // or "action":"accept"|"dismiss"
{"type":"picker","column":0,"value":"2026"}
{"type":"perform","element":9,"snapshot":"…","action":"toggle"}  // increment|decrement|adjust(+value)|toggle|menu|double_tap|two_finger_tap|scroll_to_visible|pinch|rotate
```

On a Runner advertising `ipu:guardedInput`, agent `text` captures one live focused
editable field before clearing or typing. Each chunk and guarded clear checks that
same retained AX handle and foreground process; another mutation invalidates the
binding. A refused later chunk is not reselected or replayed. Secure fields,
ambiguous/incomplete focus evidence and unavailable state refuse guarded input.
Older Runners retain their legacy behavior and do not provide this binding.
Checks occur before and after a chunk, not between individual characters: an
in-flight focus change can still make that chunk's outcome uncertain. Partial
receipts never authorize automatic continuation into a newly selected field.

`text` with `clear:true` and `set_value` stop if the clear request fails;
replacement text is not appended afterward. A clear may already have deleted
some content before an error, so inspect the field and the returned outcome
before retrying. An acknowledged clear is not independent proof that the field
is empty or that its focus stayed unchanged.

On a runner with the selected input target, a `set_value` replacement returns
a `replacement` block — on success and on failure: `phase`
(`clear`/`type`/`verify`/`done`), `clear.status` (`cleared`, `recovered`,
`failed`, `not_sent`), `segments_total`/`segments_delivered`,
`characters_confirmed`/`characters_uncertain`/`characters_total` and
`stopped_at_segment` (1-based), plus `segments[]` with each segment's
`characters` and `status` (`delivered`, `uncertain`, `not_sent`). When the
field loses focus or selection during the clear, the daemon reads it back: a
field still holding its old value, or one already empty, is bound again once
(at most one guarded focus tap) and the replacement continues
(`clear.status:"recovered"`); a field left partly cleared or unreadable stops
before any text is typed. A clear that keeps failing on an unchanged field
answers `replacement_not_applied`. Older runners keep the plain clear/type
path without this block.

`volume_up` and `volume_down` require a physical device and a Runner advertising `ipu:volumeButtons=true`. Missing capability refuses before the button request. An acknowledgement does not verify the volume level; do not replay an uncertain press.

`phone_shortcut {"name":"save_screenshot"}` requests one iOS system screenshot
for the phone's Photos library. The HTTP form is
`POST /agent/input {"type":"shortcut","name":"save_screenshot"}`. It requires
a native Runner declaring `ipu:systemCaptureRequest`; an older Runner is
refused before the capture event. The action receipt reports
`system_capture.requested:true` and `saved_verified:false`: the OS acknowledged
the request, while the saved image still needs checking in Photos or a picker.
On newer iOS, the capture can open a full-screen preview. Inspect that system
UI and choose Done/Save to Photos for the existing image, then verify Photos;
do not request another screenshot to complete its save. An unknown outcome
must never be repeated. `phone_screenshot` continues to
return an observation image to the caller without adding a Photos asset.


**Multi-finger hold.** `multi_longpress` holds 2–5 distinct normalized
`{x,y}` points simultaneously in one runner request; the array length is the
finger count. `duration_ms` defaults to 1000 and accepts 1–10000. All points
are validated before sending; no single-finger fallback is used. In MCP
`phone_run_steps` or saved flows use `kind:"multi_longpress"` with the same
`points` and `duration_ms`. Ordinary `longpress` is one finger and rejects
`fingers` other than 1; use explicit points for multiple fingers. This release
has automated protocol tests; recognition by a particular real iPhone app
still requires device acceptance.

**Pinch.** `pinch` puts two fingers on a line through normalized `x`/`y`
(default 0.5/0.5) and moves them together (`scale` below 1, zoom out) or apart
(`scale` above 1, zoom in), in one runner request. `scale` is the end gap over
the start gap, 0.2–5 and not within 0.05 of 1. Optional: `angle` (degrees,
0 = horizontal fingers), `spread` (the wider gap as a fraction of the shorter
screen side, 0.1–0.9, default 0.6), `duration_ms` (100–2000, default 500). The
fingers stay out of the 44pt screen-edge bands; near an edge the gap shrinks
symmetrically so the centre and scale are kept, and a pinch that cannot fit
(fingers closer than 40pt) is refused with nothing sent. For a stronger zoom
repeat the step. MCP `phone_run_steps` and saved flows use `kind:"pinch"`.

**Continuous drag.** `drag` accepts either the existing `x1/y1/x2/y2` form or
`points` (2–16 normalized stops), never both. Each point's `dwell_ms` (default 0)
keeps the same finger down there. For `points`, `duration_ms` is travel time
**per segment** (default 300), and `hold_ms` is the initial hold (default 500);
the first point's dwell is additional to that hold. Total hold, travel and dwell
must be at most 10000 ms. Only one finger press/release is sent, including when
hovering at an edge to flip a folder page. Use coordinates observed on the
current screen, then verify the end screen. Flow drafts preserve all points and
dwells. `supported.drag_path` in `/agent/capabilities` advertises this format.

**Type and submit.** `{"type":"text","text":"hello","submit":true}` types one
line and then presses Return once. Return is pressed only after the field that has
focus at that moment reads back as the text. It needs a Runner advertising
`ipu:guardedInput` and `ipu:valueRead`; `supported.text_submit` in
`/agent/capabilities` says the daemon knows the option. Without `submit`, typing
behaves as before. In a multi-line field Return may add a line instead of sending.

| Answer | What happened | What to do |
|---|---|---|
| `ok:true`, `submit.status:"acknowledged"` | Text verified, Return acknowledged. The app's own result is not checked | Verify the end screen |
| `409 submit_withheld`, `outcome:"partial"` | Text typed, Return not pressed. `submit.reason`: `readback_unavailable`, `focused_field_unverified`, `deadline` or `return_not_sent` | Look at the screen. If the field holds exactly the text, send `{"type":"key","name":"return"}` |
| `502 submit_withheld`, `outcome:"unknown"` | The app does not let the field be read back, or typing failed midway. Return not pressed | The same, after checking that the whole text is there |
| `502 submit_uncertain` | Text verified, Return sent without an acknowledgement | Look at the screen; press Return only if the text is clearly still unsent |
| `502 text_partially_typed` | Long text stopped part-way; `submit.status:"withheld"` | Finish the text as below. A `continue_token` does not carry `submit`; send Return separately |
| `409 secure_field_use_set_value`, `outcome:"not_sent"` | Password field: nothing typed, Return not pressed | Follow its hint. After the password is in, send Return separately |

None of these answers permits typing the text again without looking.

**Long text.** Text over 200 Unicode scalars is sent in complete grapheme
chunks. If typing stops, `502 text_partially_typed` reports acknowledged
`characters_confirmed`, `characters_uncertain`, and `remaining_text`, with
`retry_safe:false`. An uncertain prefix must not be replayed.

A named owner can set `budget_ms` from 6000 to 15000 on a Runner advertising
`ipu:inputContinuation`. When time runs out between acknowledged chunks, the
response can include `continuation_safe:true` and an opaque `continue_token`.
Continue with only that token; the daemon retains the original field and unsent
suffix. Do not send text, clear or a new budget with a continuation.

```jsonc
{"type":"text","text":"…","budget_ms":6000}
{"type":"text","continue_token":"<the returned token>"}
```

For a field that redraws after each character, `phone_type` accepts
`{"paste":true,"text":"山东路"}` as a single action (HTTP `POST /agent/input`
with `{"type":"paste","text":"山东路"}`). Use only with permission to replace
the device clipboard. The new clipboard item is local to the phone and expires
after 30 seconds. Previous contents are lost. Never use for secrets.
Requires a focused, empty, readable, non-secure field and a rebuilt Runner.
Use 1–1000 characters without controls. The Runner briefly comes to the
foreground to write the clipboard, returns to the original application,
rechecks the field and opens the native Paste menu. In a hosted editor,
a temporary native layer may disappear over the web field. The Runner can
restore focus once only when the original web element was identified before
the switch and matches by live AX handle, geometry and placeholder with
no competing focus. No coordinates guessed from screenshots are used.
The Runner then verifies the unique native Paste item and clipboard generation.
A change of focus or
an unavailable menu can stop the action after the clipboard changed.
No clear, continuation, batch or fallback typing. Verification checks the
original field for an exact match. When a web view replaces its input node,
`verification.redrawn=true` indicates a complete fresh tree with one matching
visible field in the same app and AX process, same identity attributes and
frame, and identical text on a second read. This does not verify submission.
If uncertain, inspect
the screen for a paste prompt or changed field before doing anything else.

MCP uses `phone_type {"continue_token":"…"}` or the `type_continue` step in
`phone_run_steps`. A token can be used once and expires within 60 seconds;
another action, ownership/privacy change, Runner restart, session replacement
or original-field expiry can invalidate it sooner. No token is issued after
uncertain delivery or a scope interruption. If continuation is refused, inspect
the original field before explicitly planning more input. Ordinary text without
a budget retains the existing behavior on older Runners.

Snapshot values may be shortened. Use a complete `phone_read_value` response
when available, or inspect the original field on screen; an incomplete value
preview cannot prove which text is missing. Explicit bound text preserves
private-use Unicode scalars as data; use `phone_key` for Return or editing keys.

**Links.** `open_url` hands the URL to iOS, which opens it in Safari or in the
app that owns its scheme. The `url` needs a scheme and at most 2048 bytes
(a malformed one is `400 invalid_value`, nothing sent); percent-encode spaces.
`http` and `https` always open. Every other scheme (`tel:`, `sms:`,
`facetime:`, `mailto:`, `itms-services:`, and app schemes such as
`weixin://` or `prefs:`) is refused with `403 url_scheme_not_allowed`
unless the phone owner lists it in `IPHONE_USE_ALLOW_URL_SCHEMES`
([below](#owner-limits-and-the-activity-feed)). It counts as one action and
leaves the app in front, so it is allowed while a blocked app is in front.
Flows cannot record it yet: a saved draft lists it under `todo`.

`force_press` answers `422 force_press_unsupported` (retry-safe, nothing sent)
on every iPhone since XR/11; use `menu`. App uninstall: `{"type":"uninstall","bundle":…}`
(destructive; HTTP only).

**Installing an app.** `{"type":"install","path":"/abs/App.ipa"}` (an `.ipa`
or a built `.app` folder on the Mac running the daemon) or
`{"type":"install","url":"https://…/App.ipa"}` (https only, downloaded to a
temporary folder that is removed afterwards; at most 2 GB). Add
`"fresh":true` to uninstall it first, so it starts with no data. It goes
through Xcode's `devicectl` on macOS (other hosts answer
`501 install_needs_macos`) and can take minutes for a large app; the app must
be signed for this phone. The bundle id is read from the app's `Info.plist`
(inside `Payload/` for an `.ipa`): a blocked app is refused (`403
blocked_app`), and while the owner blocks any app an unreadable one is too
(`403 install_unverified`). Answers `{ok, bundle, installed:true}`; a bad
request is `400 invalid_install` with a `hint`, nothing run. Destructive, one
action, never in a batch.

## Jev: hand over a whole goal

`iphone-use-mcp jev run --goal "<goal>" [--app <bundle>] [--max-steps 30]`
(MCP `phone_jev_run`) is a phone agent: each step reads `/agent/elements`,
builds an indexed table of the visible controls (buttons, cells, keys, tabs,
switches, fields), and asks TypeSafe's Jev for the operation — CLICK,
TYPE_TEXT, SCROLL_DOWN/UP, BACK, PRESS_RETURN (only with a keyboard up), WAIT,
DONE, BLOCKED — and its target in one request. A small OpenAI-compatible model
writes a field's text only for TYPE_TEXT (entered with `set_value`, so a
Chinese keyboard cannot swallow it). Every step is an ordinary daemon action
with your owner lease, so the daemon's trail — and `phone_flow_draft` — works
on a Jev run too.

Keys: `TYPESAFE_API_KEY` or `~/.config/typesafe/key`. `TYPESAFE_MODEL` defaults
to `jev-latest`. Set `TYPESAFE_BASE_URL` to use a Jev-compatible gateway or
reverse proxy; the default is `https://api.typesafe.ai/v1`. Supply the full
versioned base (for example `https://gateway.example/team/v1`); the client
appends `/systemone` without guessing or adding `/v1`. Surrounding whitespace
and trailing slashes are removed; an unset or empty value uses the default.
Use the selected gateway's key and model name. Set these variables in the CLI
or MCP server process environment. `jev --help` and `jev run --help` list them.

For typing,
`TEXT_MODEL_API_KEY` or `~/.config/openrouter/key` (`TEXT_MODEL`, default
`inception/mercury-2.5`; `TEXT_MODEL_BASE_URL`). The report has `status`
(`done`, `blocked`, `max_steps`, `error`), `history` and a timing split
(`jev_ms`, `act_ms`, `observe_ms`, `text_ms`). Jev answers BLOCKED rather than
send, pay, delete or share what the goal did not ask for; still confirm such
goals with the user, and verify the end screen. A run that stops with Spotlight
search still open reports `left_in: "spotlight"` (null otherwise): tap the
result there or go home before starting something else. The policy is adapted from
browser-use/jev-ultrafast (MIT) via chrome-use's `jev run`.

On HTTP 504 `runner_source_timeout`, Jev waits the supplied integer
`retry_after_secs` (1–60 seconds) and retries **only the screen read once**,
allowing the daemon's bounded-tree fallback to run. A second failure after an
action returns `status:"blocked"`, preserves the action in `history`, and
reports `last_successful_action`; it never repeats the preceding click. Other
HTTP failures, missing/invalid backoff, and action failures are not retried by
this recovery path.

For a confirmed `not_sent` / `element_occluded` refusal with a visible keyboard,
Jev attempts one `DISMISS_KEYBOARD` action (`type:"keyboard_dismiss_only"`)
and observes again. This mode permits only explicit Hide Keyboard affordances,
never Done/Return/Search; a keyboard without a safe dismiss affordance blocks.
This uses a distinct action name so an older daemon rejects it instead of
silently ignoring a protection flag. Ordinary `keyboard` retains its manual
behavior and may press Done/Return/Search. It does not clear
the search, submit it, or bypass the occlusion guard. If the keyboard remains
or covered targets fail again after dismissal, it returns a precise blocked
result. Unknown action outcomes do not trigger this automatic dismissal.

## Batches first

A task should take a few turns, not one per tap. `POST /agent/actions`
(`phone_run_steps`) runs up to 24 steps under one control lock and stops at the
first failure; `{"steps":[…], "observe":true}` (MCP: on by default) also
returns `snapshot`, `elements`, `settle` and `alert` for the screen the batch
ended on. Pattern: read once → batch what you can see → read the batch's own
observation → next batch. Three single `/agent/input` actions in a row earn a
one-shot `batch_hint`; a batch, or a pause over a minute, resets the count.

## When a read is blocked by an alert

A system alert over the app (paste permission, location, notifications) can
make every element-tree read fail. `/agent/elements` then answers `409
{"error":"alert_blocking","alert":{"text","buttons"}}` within about a second
instead of retrying for its 35 s budget, and a read that still times out or
fails carries the same `alert` block when one is up. Answer it with
`{"type":"alert","button":"<exact text>"}` — a permission is the user's call —
then read again.

Optional alerts: an alert step with `"if_present": true` (MCP/flow:
`{"kind":"alert","button":"允许粘贴","if_present":true}`) answers the alert when
one is up and passes as `skipped: "no_alert"` when none is — for prompts that
appear only sometimes. Flows that use it need a client that knows the field.
The same field on a `tap_locator` step (`{"kind":"tap_locator","locator":{"label":
"以后再说","kind":"Button"},"if_present":true}`) taps an in-app sheet or banner
when it is there and passes as `skipped: "not_present"` when nothing matches;
nothing is sent then. Use it for "Not now" / "Skip" screens that show up only
sometimes, so one batch or flow covers both cases.

Controls that ignore element taps: some custom buttons acknowledge
XCUIElement's click and do nothing (hardware: Xiaohongshu's back button). Add
`"via":"point"` to `tap_locator` (`{"kind":"tap_locator","locator":{…},"via":"point"}`):
the locator is still proven unique, then the centre of the element's live
frame is tapped. Keep the default (`element`) otherwise — coordinate taps on
`/source` frames miss in system sheets.

## Reading results: settle, delta, wait_for

**`?return=delta`** (MCP act tools: on by default, `observe:false` to skip) settles after an applied action and
returns `{ok, snapshot, baseline, delta}` (full `elements` when the baseline
is no longer cached). The action result and the observation are separate facts:
`ok:true` stands even when the observation fails. When rows disappeared and no
added or changed row can be tapped (a menu, sheet or keyboard closed), the delta
also carries `remaining_controls`: up to 20 usable controls still on screen, with
current indexes, plus `remaining_controls_omitted` when there are more.

A failed batch carries a `hint` for the step that stopped it. In the MCP text it
is the `next:` line. When the failed step changed nothing but earlier steps ran,
the text names the step to go on from; an unknown step says to read the screen
and is never offered for a resend.

| `settle.reason` | Meaning | Do |
|---|---|---|
| `stable` | Two consecutive reads matched over a non-empty tree | Check your postcondition — stable is not "it worked" |
| `budget_exhausted` | Stability not confirmed in time (or `settle_ms` too short / 0) | Re-read with `GET /agent/elements` |
| `observation_failed` | The read broke (also legacy `delta_error`) | Action still applied; verify with a read |

- `sparse:true`: tree was empty or containers only — evidence you cannot see, not
  that nothing changed. `stale:true`: the tree is the last good read, not fresh.
- `no_scroll_progress:true`: after a scroll, swipe or drag, a readable, fresh
  tree shows that nothing moved: every row (any kind, labelled or not,
  duplicates included) kept its origin within 2 pt, and the only other changes
  are `value`s or labels that differ only in their digits redrawn at the same
  place (a clock, a counter), no more of them than rows that stayed. Size
  changes are ignored. It needs at least 1 labelled row that stayed when the
  screen settled, or 3 when it never settled. Any row that moved (in any
  direction), appeared or disappeared, any label replaced by different text
  (a feed or carousel paging), or a scroll bar or page indicator value change
  means no flag. The gesture may be at a boundary, in another region, or
  blocked by an overlay. Check a screenshot before scrolling again; this does
  not mean the list is fully read. Also absent when observation failed or the
  app changed.
- `no_visible_change:true`: a readable, settled tree with no row changed — the
  gesture hit nothing (touch landed on an input or nested scroller, target
  moved). Re-read and retarget; its absence does not prove success.
- `settle_ms` default 15000, max 20000; it is a ceiling, reading stops when two
  reads match. One large-tree read was measured at 6–7s.
- `app_changed:{from,to}`: the frontmost app changed — usually a banner swallowed
  your tap. Stop, `{"type":"home"}`, re-enter the intended app.
- Rows with `overlay` (`notification`, `dynamic_island`, `cover_sheet`) belong to
  a system layer: never tap them; wait and re-read.
- A `wait_for` containing only `present` locators with `kind:"Alert"` and
  optional exact `label` reads the system alert directly, even when the app's
  tree is blocked. Its observation says `source:"alert"` and includes the alert
  text. It does not accept/dismiss the alert or establish app identity, absence,
  identifiers or element state. Combined conditions still need the full tree.
- Locators also accept `label_contains`: a case-sensitive literal substring,
  ANDed with label, identifier, kind, value and state fields. The fragment must
  have 1–1000 characters. NUL is refused in locator strings before execution.
- `value_contains` does the same for the value. A password field, a truncated
  value or an unreadable one never proves a match.
- `within` limits a locator to the inside of one element:
  `{"label":"Delete","within":{"kind":"Cell","label":"Alice"}}`. It takes
  `label`, `label_contains`, `identifier` and `kind`, cannot be nested, and
  needs another condition beside it. If several elements match `within`, a tap
  answers `409 container_ambiguous` and sends nothing; the first is never
  chosen. A container that is not on the screen counts as target not found, so
  `if_present` skips the tap and an `absent` wait is met. Wait observations add
  `within` (`found`, `not_found`, `ambiguous`, `unproven`) to the counts; an
  ambiguous or unproven container meets neither `present` nor `absent`. Proving
  the container unique needs a complete tree (`coverage:"complete"`).
- Wait locators additionally accept `index:0..199` (default0), selecting an
  ordinal among matching rows, not a snapshot element index. `index:2` means
  presence requires at least3 known matching rows; absence requires proving
  fewer than3 possible matches. Unknown attributes and partial trees remain
  unproven unless the known witnesses already meet the threshold. Wait
  observations return `present_counts` / `absent_counts` with required, known
  and unproven counts and a completeness flag. `coverage` is `complete`,
  `partial`, or `unknown`; proving shortage requires a new Native
  `X-IPU-Tree-Complete:1` acknowledgement. Old or unacknowledged providers can
  prove presence from enough known rows, but cannot prove shortage. Update
  the selected instance's Runner source when negative checks need that proof.
  Index-only locators, null/bool/
  fractional/out-of-range indexes and indexed action locators are rejected.
  Actions keep their existing unique-target contract. Counts describe the
  current provider snapshot, not business completion or durable item identity.
- For a tree `wait_for`, `timeout_ms:0` selects one observation attempt bounded
  to 500 ms, with no predicate pre-probe, snapshot probe, read retry or polling.
  A standalone request includes runner-lock queueing in that budget and does
  not prewarm or engage Focus. A zero wait inside a longer batch starts its
  read window when reached and counts 500 ms against the declared-wait cap.
  Set `phone_run_steps`'s `observe:false` to omit its separate final batch
  observation. Flow failure diagnosis reuses this observation rather than
  issuing another read. `single_read:true`, `attempts` and `reads` distinguish
  a known unmet condition from unavailable state. OCR waits still require a
  positive timeout; a timeout or empty/unknown tree cannot prove absence.
  `single_read_timeout` means the observation budget expired without a tree;
  it does not establish a disconnected runner or discard its existing session.
- Keep `pause` for short animation gaps (maximum 3000 ms). For a slow page such
  as iPhone Storage, use a semantic `wait_for` with `timeout_ms:30000` on the
  expected result instead of chaining pauses.
- Limits, all refused before anything is sent: `wait_for` `timeout_ms` at most
  30000 (60000 for an OCR wait), `poll_ms` 50–1000, `pause` and `after_ms` at
  most 3000, and every wait and pause in one batch together at most 60000 ms.
  A longer wait is several batches.
- Password fields (`SecureTextField`) refuse free typing with
  `secure_field_use_set_value`. In MCP, use `phone_login` for an existing-account
  login from the user's vault. For signup, change-password or other non-login
  password entry, call `phone_hold` with `secs=120, private=true`, let the user enter it,
  and resume after the private hold ends. The MCP `phone_run_steps` `set_value`
  step sends `refuse_secure:true`, so a password field answers
  `secure_field_use_phone_login` (`not_sent`) before anything is written; MCP
  sends that step only when `GET /agent/capabilities` reports
  `supported.set_value_refuse_secure`. HTTP clients can send `POST /agent/input`
  with `type: "set_value"`, the field's element and snapshot. When a web view ignores the direct write and the field stays empty,
  `set_value` taps the field and types the value in itself; a field still empty
  after that answers `409 value_not_applied`. A password's text never reads back
  (a web field shows eight dots for any length), so `ok:true` means "not empty":
  check the screen or the page's own feedback. `phone_login`
  (`POST /agent/login`) signs in from the password vault.
  Do not tap a password out on the on-screen keyboard: keys can lack labels
  (the period on the Japanese number layout read with an empty label on an
  iPhone 17 Pro Max, iOS 27.2, so `{label:"."}` found nothing), and the keyboard
  is blank in screenshots while a password field has focus. If a key must be
  tapped, tap its element by index from a fresh snapshot.
- Bound plain-field typing re-reads the original field up to four times,
  separated by 100 ms, after sending keys exactly once. A complete value equal
  to or ending with the requested text verifies the field, including replacing
  selected text without length growth. Focus may advance after typing, but
  readback must still resolve the same bound field in the same foreground app.
  Wrong or unavailable values remain an unknown outcome; no text is replayed.
  Length growth alone does not verify autocorrected or otherwise changed text.
  An updated Runner reports `verification.status: "verified"` and
  `verification.verified: true` when every chunk matched; multi-chunk input also
  checks the whole requested suffix on the original field after the final
  chunk. An older Runner's
  acknowledgement is explicitly `unverified`; rebuild the Runner for readback
  proof. Verification covers the field value, not form submission or saving.
- Typing waits for an arriving on-screen keyboard to settle before the first key
  (keys sent while it slides in can reach the field and insert nothing). One that
  never settles within 2.5 s answers `keyboard_not_ready` with nothing sent: send
  it again. Text typed into a plain field is checked against the field afterwards;
  a field that gained fewer characters than were typed fails as outcome unknown
  (`text_short` in the runner error): read the field before typing again.
- Web content and remote views (the system document picker, a web sign-in sheet)
  are served by a process other than the app. Element taps reach them. The
  document picker's search field takes keyboard focus in another process, so
  typing there is refused with `no_focused_field`; open folders with element
  taps instead.
- When the runner cannot prove which app is in front while it looks for the
  focused field (a floating assistant or other overlay), typing answers
  `409 foreground_unproven` with `outcome: "not_sent"`, `retry_safe: true` and
  the runner's reason in `runner_error`: no key was sent. Close the overlay or
  bring the app fully to the foreground, read the screen, focus the field and
  type again.
- Send one action at a time to a phone. Parallel calls (several tool calls in one
  turn) queue on the same device runner in no fixed order, and each one's
  `observe` result can include the others' changes. Put several actions in one
  batch instead.
- Canvas screens (games, Flutter/Unity) have no labels to wait on. Wait for
  their text by OCR instead: `{"kind":"wait_for","expect":{"ocr_present":["长按自动"]},"timeout_ms":60000}`
  (`ocr_absent` for a caption that must disappear, e.g. `Loading`). Each entry
  matches a recognized line containing it, ignoring case and spaces; each poll
  is a screenshot plus Vision OCR (about 1 s). An OCR wait may run up to
  60000 ms, cannot be mixed with `application`/`present`/`absent` in the same
  step, and on timeout its `observation` lists the `lines` it did read.
- Boolean wait conditions (`enabled`, `visible`, `focused`) require a known
  provider state. Missing or malformed flags satisfy neither a positive condition
  nor absence of that condition. `present_unproven` and `absent_unproven` identify
  affected expectation indexes; polling continues within the existing timeout.
  Truncated, unsupported or protected secure values likewise cannot establish
  exact value presence or absence. A known mismatch in another requested field
  still rules out that row.
- A failed `wait_for` carries `observation`: `read:false` proves nothing;
  `read:true, stale:true` is the last valid view; plain `read:true` means a
  current tree was returned. Check the unproven indexes before drawing a conclusion. Locators an empty tree would have "satisfied" are
  listed in `absent_unproven` and do not pass. Never conclude something is gone
  from a tree with nothing in it — screenshot instead.
- A 502/504 after dispatch (`outcome_unknown`, `retry_safe:false`) may have
  acted. Read elements or a screenshot before deciding; never replay text,
  scroll, back, pay, send or delete blindly. When the runner answered with an
  error, `runner_error` (`call`, `status`, `code`, `message`) says why.
- From v0.27.20, direct action dispatch checks the original owner/privacy scope, Runner generation and deadline
  before each Runner transport request, including compound input subrequests.
  `409 control_scope_changed` stops the remainder after authorization or request
  lifetime changes. With zero mutating requests admitted it reports `not_sent`,
  `retry_safe:true`; otherwise it reports `unknown`, `retry_safe:false`. A request
  already admitted may have acted; there is no rollback. Retry safety is a delivery
  fact, not permission to reclaim control or replay uncertain work.
  Long-text completion only renews its original, still-live owner lease; it never
  reuses a takeover header to reclaim the phone. An unlock acknowledgement cannot
  cancel a concurrent release.
- A fresh app launch checks authorization before terminating and again before
  launching, including after session setup. A terminate error stops the sequence.
  `409 app_launch_interrupted` (`outcome:partial`, `retry_safe:false`) means the
  terminate request was acknowledged but launch was refused. Do not replay the
  whole fresh launch. `app_lifecycle.terminate_acknowledged` confirms only the
  request acknowledgement, not an independently verified restart.
  `launch_attempted:true` means launch was admitted for a transport attempt; it
  may have reached the Runner. `false` means it was not admitted. A missing field
  is unknown, including cancellation during the wait after termination. These
  receipts survive failed single actions, batches and MCP Full/Slim/Off modes.
- `422 runner_rejected` (`not_sent`, `retry_safe:true`): the runner refused the
  action before touching the screen (for example a point outside the screen it
  measures); `runner_error.message` names the reason.
- A non-2xx read or an empty tree with `error` is a failed checkpoint even if
  the last status said `drivable:true`.

## Resuming an interrupted task

A dropped connection, a client timeout, a daemon restart or a crashed agent
session can cut a task off mid-step. Before you continue, decide what each
cut-off call did, and only then go on:

- **Reads** (`/agent/elements`, screenshots, status, `wait_for` on its own) can
  simply be repeated.
- **An action whose answer you never got** counts as `outcome:"unknown"`: it
  may have reached the phone. Read the screen first. If what you see shows it
  applied, carry on from there; if it shows it did not, send it again. Never
  resend text, a scroll, back, send, pay or delete before you have looked.
- **A batch** answers `completed` / `applied_actions`: steps before
  `failed_step` ran, later ones never did. Continue from `failed_step`, not
  from the start, after reading the screen. `failed_step_outcome:"not_sent"`
  only means *that* step can be sent again.
- **A flow** that stopped is a batch that stopped: never run it again from the
  top when its first steps may have acted (see [Fixing a flow](#fixing-a-flow)).
- **After a daemon restart**, take a fresh `/agent/elements` before tapping by
  `element`: snapshot tokens live in memory and do not survive the restart.
  An open `/agent/run` does not either; start a new one.

What the agent did last is on the [activity feed](#owner-limits-and-the-activity-feed),
which helps a person (or you, after losing context) see where the task stopped.

## Long lists: collect and scroll_find

`POST /agent/collect` (MCP `phone_collect_list`) reads a scrolling list in one
call: the rows of one kind on screen, a swipe of about 60% of the list (the
rest stays as overlap, so no row is skipped), the next read, and so on.

```jsonc
{"row_kind":"Cell",            // default; StaticText, Button, Link, …
 "region":[0,0.15,1,0.75],     // optional: rows centred here, swipes here
 "max_pages":6,                // 1–10
 "end_label":"没有更多了",       // optional, exact
 "direction":"down"}           // or "up"
```

Optional `snapshot` must be a non-empty string. After reading the first page,
before any swipe, its foreground app is compared with the cached snapshot's
app. A known mismatch returns HTTP 409 with `ok:false`, `error:"app_changed"`,
`outcome:"not_sent"`, `retry_safe:true`, `expected_app`, `app`, the current
`snapshot`, and `swipes:0`. Missing cached snapshots or unknown apps never
refuse. Responses include `app` when known. Nothing fills `snapshot` in for
you (the MCP tool included): pass one only from a read of the app you mean to
swipe.

A row without a label (most Cells) is named by its texts, joined with ` · `.
`children` lists the drawn descendants whose label or value the row's `label`
does not contain (`[{"kind":"Button","label":"…"}]`, at most 8;
`children_omitted` counts the rest), and `rows_with_children` counts the rows
that have any. Child text never takes part in deduplication. The app decides
the order of fields inside a label, and it can differ between rows and
screens: match fields by their form, not their position.
Rows are deduplicated on `(kind, identifier, label, value)`. Different exposed
identifiers keep identical-looking rows distinct; absent or reused identifiers
with identical content may collapse. A changed page that adds no distinct rows
still continues within the page/time budget: later pages may expose new rows. `stop_reason`:

| `stop_reason` | Meaning |
|---|---|
| `end_label` | The end label was on screen — the only case with `complete:true` |
| `duplicate_page` | After a swipe the exposed row identities, labels and frames repeated: further progress cannot be confirmed (identical-looking pages may also repeat) |
| `max_pages` | Page budget used up; more rows may follow |
| `deadline` | Too little of the 80 s call budget was left to swipe and read another page |
| `read_failed` / `swipe_failed` | Stopped early; rows so far are returned, no snapshot |
| `no_rows` | No row of that kind on the first page: check `row_kind` or `region` |

`complete` retains its end-marker meaning (`complete_scope:"end_label_visibility"`).
`business_complete` is always false: even reaching the marker does not verify
row counts or business totals. `complete` is false in every case but `end_label`; `duplicate_page` is not proof the list ended. `snapshot` is the last page's
tree; rows from earlier pages are off screen and carry no index.

`POST /agent/scroll_find` (MCP `phone_scroll_find`) looks for one exact label:
`{"label":"…","kind":"Button","max_swipes":1,"direction":"down","region":[…]}`.
On screen and tappable: `found:true`, `target` (index, kind, frame) and a
`snapshot` to tap it by. A label in the tree but below or above the screen is
swiped toward. It stops AT ONCE, without swiping, when the label is ambiguous
(`candidates`), covered (`element_occluded`, `covered_by`) or not drawn
(`element_not_visible`). Not found after the budget: `element_not_found` with
on-screen labels containing the text as `candidates`. No screenshot is taken;
look at the screen before swiping further.

Optional `snapshot` must be a non-empty string. After reading the first page,
before any swipe, its foreground app is compared with the cached snapshot's
app. A known mismatch returns HTTP 409 with `ok:false`, `error:"app_changed"`,
`outcome:"not_sent"`, `retry_safe:true`, `expected_app`, `app`, the current
`snapshot`, and `swipes:0`. Missing cached snapshots or unknown apps never
refuse. Responses include `app` when known. Nothing fills `snapshot` in for
you (the MCP tool included): pass one only from a read of the app you mean to
swipe.

Both need `X-Phone-Control: 1`, take the owner lease, and leave the screen
where they stopped.

## Bounded element reads for heavy screens

`phone_elements` now accepts `scope` (`app`, `interactive`, `focused`, `changed`)
and `since`, matching HTTP `/agent/elements`. Scopes filter the returned view;
they do not reduce the native tree walk. `changed` requires a remembered complete
baseline; selectors still require a fresh read without `since`.

For heavy feeds/maps, use `phone_elements(read_mode="bounded", scope="interactive",
max_depth=8, max_nodes=500)` or `/agent/elements?read_mode=bounded&scope=interactive`.
The first native request carries explicit depth/node caps, excludes costly
visibility/accessibility probes, sets `extension_calls=0`, and disables frontier
re-rooting. Defaults are depth 8 / 500 nodes; allowed ranges are 1–16 / 1–1500.
The read has a three-second total budget including runner-lock acquisition and
makes one source request. It uses root-frame dimensions already returned, with
no session creation, window-size/alert probe, full-tree fallback or source retry.
Bounded mode is text-only; automatic images are skipped and OCR is rejected.

The result includes `read_mode`, `read_limits`, `partial:true`, partial coverage,
and `action_refs:false`. Scoped rows retain their index within that bounded
snapshot. Missing rows do not prove absence, uniqueness or list completion.
These views are not cached as complete delta baselines or reusable action
proofs; obtain complete live target evidence before indexed input. MCP compact
output retains the limits and partial-view notice.

`bounded_read_timeout` and `bounded_read_failed` report this one read's failure
without queuing probes/retries or marking the entire Runner degraded.

On a supporting XCTest runtime, Runner startup requests a 5-second AX IPC
timeout and verifies the remote setter acknowledgement plus the local client
value. Native `/status.capabilities.axTimeout` reports those checks. An
unavailable API or ABI mismatch is not treated as a configured limit; exceptions
or unproven values remain explicit. This bounds the AX request path,
not the total command duration (queueing, foreground checks and framework
transport overhead still count), and does not interrupt the app's own code.

Native source reads also share a cooperative work budget across depth retries
and frontier expansion (2 s with explicit caps, 8 s otherwise). AX IPC timeouts
stop the depth ladder immediately and never fall back to XCUI. An exhausted
work budget also stops further requests. Explicit caps never fall back to an
unbounded XCUI snapshot, even after a fast AX failure. A usable prefix remains
partial when expansion stops. A recognized native AX/work deadline returns
`runner_source_timeout` with `native_timeout:true` and `source_attempts:1`;
the daemon queues no retry, alert/health probe or restart and does not mark the
whole Runner degraded. Use bounded mode or bring a lighter screen forward.

When a read times out or keeps failing without an HTTP reply, the daemon asks
the runner's `GET /status` once. `/status` is answered off the runner's main
thread, so a runner busy with a heavy page still answers it. If it stays
silent, the read returns HTTP 504 `runner_unreachable` with `cause:"link"` and
`transport`: the connection is the problem, so check `/agent/status` and
reconnect the phone instead of changing pages.

A Simulator fixture that blocks its main thread for 15 seconds verifies the IPC
timeout and a subsequent SpringBoard read while that thread remains blocked;
reported real feed/map recovery still needs physical-device acceptance. Lower
caps before retrying a settled screen; check status rather than queueing reads
behind a busy Runner. Default `read_mode="auto"` starts with the ordinary tree read.

## Canvas image preconditions

Use `assert_image` immediately before a coordinate action in `phone_run_steps`
or a saved flow when the canvas has no usable AX/OCR target:

```json
{"steps":[
  {"kind":"tap","x":0.1,"y":0.2},
  {"kind":"assert_image","expect":{
    "reference_png":"<base64 of the expected menu crop>",
    "region":[0.05,0.15,0.4,0.5],"min_similarity":0.98}},
  {"kind":"tap","x":0.2,"y":0.4}
],"observe":false}
```

HTTP `/agent/actions` uses the same `assert_image` step alongside its usual
`kind:"action"` wrapper for taps. `region` is fixed normalized `[x,y,w,h]`
from the top-left of the current screenshot; it defaults to the whole frame.
This checks that exact region, rather than searching other locations and then
reusing old coordinates. Prepare an opaque, detailed PNG crop of the expected
region from a good screen at the same orientation/aspect ratio. Captures are
fresh PNGs requested at max side 1600; use the same capture size for reference
preparation. Templates are base64 PNG, at most 48 KiB encoded / 1 megapixel;
the existing whole-flow and whole-batch size limits still apply.

Every reference is validated before any input in the batch. A check captures
once, with a five-second read budget and no AX tree serialization or polling.
Batches starting with a visual guard skip Focus-helper setup before that guard.
It compares at most a 128×128 sample grid, using the smaller of normalized
luminance correlation and RGB absolute-difference similarity. `min_similarity`
is 0.5–1, default 0.98. Flat/transparent templates are rejected before input.
A flat current region is a readable mismatch, not proof of an unreadable image.

`image_mismatch` means a readable region failed the threshold;
`image_unreadable` means capture/decoding was unavailable. Both stop the batch
before the next input, returning `failed_step`, prior `applied_actions`, and
an observation with `read`, `similarity` when measurable, `checked_region`,
`matched_region` on success, and a reason. No frame or template pixels are
returned. Previous delivered actions retain their receipts and must not be
replayed wholesale. Compact MCP output retains the score/region/reason.
Owner/privacy changes withhold visual evidence, including matched bits and
assertion completion counts, while retaining input delivery receipts.

The reference and region must discriminate the normal menu from any visitor
or alternate layout. A visual match proves the sampled image condition at
capture time; verify the following action's result separately.

## Gestures and controls

A locator refused with `target_state_unproven` includes `target_diagnostics`:
at most 12 candidate rows, their current full-tree `index` and point `rect`,
and each unavailable predicate (`value`, `focused`, `enabled`, `visible`).
Boolean predicates include the requested state. Value predicates say
`equals_requested` with `value_truncated`, `value_unavailable` or `secure_value`;
neither requested nor observed value contents are echoed. `candidate_count`
and `omitted` report the full candidate count and any diagnostic limit.
Known mismatches are excluded; proven matches remain alongside uncertain
candidates because uniqueness is unproven. These indexes are diagnostics,
not action references: get a fresh `phone_elements` snapshot before an indexed
action. No additional tree read or input is sent to build this diagnostic.
Ownership/privacy changes withhold it, retaining earlier batch action receipts.
Compact MCP summaries retain the predicates and positions in every output mode.

- **Optional checkout coordinate guard**: start the daemon with
  `IPHONE_USE_CHECKOUT_TAP_GUARD=1` (default off; exposed in `guard`). Before
  each raw `tap` in `/agent/input` or `/agent/actions`, a fresh tree checks
  visible purchase/payment labels and currency plus subscription periods.
  HTTP 409 `checkout_confirmation_required` means billing cues were found;
  `checkout_screen_unproven` means a complete current tree was unavailable.
  Both send no tap. A batch retains earlier applied-action receipts and must
  not be replayed wholesale. Use `element` + `snapshot` for Close; add
  `"confirm_checkout":true` only when the user explicitly authorized the
  actual coordinate action. Non-boolean flags are rejected before a batch
  starts. This heuristic does not cover unlabeled payment UI, other gesture
  types, or manual viewer controls.
- **System alerts** show up as `alert:{text,buttons}` on elements. A coordinate or
  element tap on an alert button is acknowledged but often does nothing — use the
  `alert` action (MCP: an `alert` step in `phone_run_steps`).
- **Switches & sliders** (hardware-verified): a coordinate tap on a Switch ACKs
  but does not flip it. Use `{"type":"perform","action":"toggle",…}`; sliders take
  `increment`/`decrement` (~10%) or `adjust` with `"value"` 0..1. MCP: a
  `phone_run_steps` step `{"kind":"perform","element":N,"snapshot":"…","action":"toggle"}`.
  Verify the new `value` from a fresh read.
- **Native edit callouts**: `MenuItem` targets (Cut/Copy/Paste and localized
  equivalents) are evaluated above the edited field and background page controls.
  Controls in another AX modal layer, the keyboard and SpringBoard overlays
  remain possible covers. Same-menu overlaps, hidden or disabled items still
  refuse. No `allow_occluded` flag or alternate tap is added automatically.
- **Element taps** answer `409 element_occluded` (not sent) when something covers
  the centre — scroll it clear (`perform scroll_to_visible`) and re-read;
  `"allow_occluded":true` taps whatever is on top. Rows with `visible:false` are
  not drawn: `409 element_not_visible`; ignore them.
- **Gesture alert refusal**: agent `scroll` (coordinate, element or page),
  `swipe` and `drag` answer `409 alert_present` before dispatch when a system
  alert has text or buttons. The response includes `ok:false`, `outcome:"not_sent"`,
  `retry_safe:true`, `alert:{text,buttons}` and a hint. Answer the alert first
  with `{"type":"alert","button":"<exact button>"}` (or an alert step in
  `phone_run_steps`), ask the user before granting a permission, then retry
  the scroll or gesture. The probe runs after validation and gesture
  preparation, uses the short-lived no-alert cache, and is capped at 800 ms.
  An alert whose text was read refuses the gesture even if its button list
  could not be read. Other probe errors, timeouts and empty alerts allow
  dispatch. Browser `/control`
  is unaffected. A batch keeps prior step results; prior applied actions make
  the whole batch unsafe to replay even when the refused step was not sent.
- **Scroll**: positive `dy` reveals content below. Travel is 1.5×|dy| points,
  clamped to 15–75% of the screen. Coordinate scrolls keep 44pt clear of the
  edges (an anchor at `x=0.06` got taken by the back-swipe). A gesture that must
  start at an edge belongs in `swipe`/`drag`. On long web forms prefer
  `"page":true` (travel capped at 60% of the page; repeat and verify).
- **Text** lands in whatever field has focus. Focus and verify first. Unicode
  (incl. CJK) is sent on-device; the Mac clipboard is untouched. After typing in
  a web form, send `{"type":"keyboard"}` before tapping buttons it covers. Submit
  chats/searches with `key return`: tapping a third-party keyboard's 发送/前往
  key ACKs without sending.
- **`back`** is a left-edge swipe; on a screen with no back target it can switch
  apps. Prefer tapping the on-screen back control.
- **Explicit bundle preflight**: `launch_app` with `bundle` first checks this
  daemon's selected target's installed-app list (cached up to five minutes).
  An absent bundle returns `422 app_not_installed`, `outcome: "not_sent"`,
  `retry_safe: true`, and up to five nearby installed bundle suggestions.
  No earlier step in that batch runs, and `fresh:true` does not terminate an
  app before preflight passes. Suggestions never launch automatically.
  Inventory unavailable, no canonical target, or a preflight taking over three
  seconds returns `503 app_inventory_unavailable` with nothing sent. Refresh
  using `GET /agent/apps?refresh=1` after installing an app or after a cold
  inventory timeout. An external runner needs its own target configured;
  another locally attached phone is never used to validate its bundles.
- **App launch**: `launch_app` by bundle (or built-in name, or any app's exact
  name as `app`). Never guess a bundle id: look it up with `phone_apps` /
  `GET /agent/apps?query=`. Spotlight + typing is
  the slow path and breaks under the Chinese IME.
- **Do Not Disturb is automatic** when the intents registry lists the bridge's
  `focus_on` / `focus_off` verbs. Running the bridge brings the Shortcuts app
  to the front for ~2 s, so the daemon runs `focus_on` only at a quiet moment
  of your session, before your action and never in the middle of it:
  - never while a person drives (owner `ios-remote`, or the phone handed to a
    person) and never while a live view is open (`viewer_count` > 0: the web
    panel, the iPhone Use app, a recording) — it waits until nobody watches;
  - only when your action is `launch_app` (single or the first step of a batch:
    your launch replaces Shortcuts, nothing else flashes) or the phone is on the
    Home Screen (looked at no more than every 15 s). Inside an app it waits.

  Releasing the phone (`phone_release_owner`), idling out or handing it to a
  person runs `focus_off`. The response that turned it on carries
  `agent_focus` — tell the user:
  - `requested_on` / `requested_off`: DND on for your session / off again; the
    phone shows a notice each time.
  - `left_as_is`: a Focus was already on; it is left alone, also on release.
  - `needs_permission`: the bridge is held by a one-time iOS prompt (allow
    notifications). Your action was still sent, on the phone as it was (the
    prompt is not left in front of it), and this session does not try again.
    Ask the user to open Shortcuts and answer the prompt with **Always Allow /
    始终允许**; the next session gets DND without it.

  `GET /agent/status` → `agent_focus: {engaged, attempted, last}`, where `last`
  is the gate's latest `outcome` (`waiting` with `reason`
  `live_viewer` / `human_owner` / `in_app`, `turned_on`, `left_as_is`,
  `needs_permission`), `at_ms` (Unix ms) and `elapsed_ms`. The request it
  happened in also carries it in `agent-timing.jsonl` as `notes.agent_focus`.
  Banners otherwise hijack taps (hardware-seen: a chat banner opened WeChat; a
  recurring alert banner broke flow runs). Opt out with `IPHONE_USE_AUTO_FOCUS=0`.

## Logging in from the password vault

When an app shows its login page during a task the user asked for, call
`phone_login` (HTTP `POST /agent/login`, CLI `iphone-use auth login --bwu`). The
daemon matches the app to an entry in the user's own vault (bitwarden-use on the
Mac: an `iosapp://<bundle>` URI, then a web host the bundle id implies, then the
app's name), reads it, types the account and password into the fields and taps
Log in. Nothing in the answer, the logs or later element reads carries a value:
the entry is named, the account masked (`le***@qq.com`), and password fields
always read `••••••••`.

| Answer | Meaning / what to do |
|---|---|
| `ok:true`, `filled`, `submitted` | Read the screen to confirm. `login_form_still_visible:true` → an error on screen (wrong password, captcha): tell the user. |
| `needs_code: {via}` | The app sent a code: call `phone_login` with `code_via` `sms`/`mail` and `code_from` (the sender) once it arrived (`POST /agent/login/code`). At most two code requests per login. An authenticator code from the entry is entered automatically. |
| `ambiguous_vault_entry` + `candidates` | Ask the user which entry; pass its name as `item` (and `user` when names repeat). |
| `no_vault_entry` | Ask the user which entry to use. Never guess. |
| `web_origin_unproven` | The browser address is missing, editing, conflicting or incompletely read. Expose the current address and finish navigation before retrying; no app-name fallback is used. |
| `vault_locked` | The vault is locked: an unlock prompt was opened on the Mac and the login waited about 15 s for it. Ask the user to enter the master password there (or run `bwu unlock`), then call again. |
| `vault_not_configured` | bitwarden-use has no account on this Mac: ask the user to run `bwu login`, or sign in by hand. Answered at once. |
| `not_a_login_form` | More than one password field on the page (ones scrolled off screen count), or a field labelled as a new password: sign-up, a password change or a reset. Nothing was typed into a password field. Not done automatically. |
| `value_not_applied` | The account field rejected the typed text (a composing keyboard): ask the user to switch the phone's keyboard to English. |
| `value_landed_elsewhere` | Typing went into another field; that field was cleared at once. Finish this login by hand with the user. |

Safari, Chrome, Firefox, Edge and system Safari/authentication sheets use the
current website address exposed in native browser chrome, including bottom
address bars. WebView content cannot supply that address. The selected entry
must have a permitted website URI; neither the browser vendor nor the app
presenting an SSO sheet substitutes for the identity provider's website.
Default URI matching uses the registrable base domain (including private
suffix boundaries); per-URI Host, Exact and Never restrictions are retained.
Exact requires a full address; prefix, regex and unknown match policies are
unsupported and refuse rather than widen access. HTTPS entries do not match
explicit HTTP pages. Multiple matching entries still require a choice.
The browser address is rechecked before password/code placement; a redirect
outside the selected entry's website scope stops further credential input.
`matched_app.web_context` identifies this path; `web_sheet` distinguishes a
system sheet from a standalone browser and `sheet_host` reports only the host,
never the full URL or its query. This is native accessibility evidence, not a
browser security-origin API, and requires a complete native tree.

Two-step logins submit the account once, then wait up to eight seconds for a
usable password/code field rather than treating a settled loading screen as
the next page. A matching, untruncated account already present on a password
page is retained and reported as `account_already_present:true`; only the
password is listed as newly filled. `account_context_changed` means the
matching account changed or became unproven on the refreshed page, so no
password was typed. The selected entry is rechecked against
the current app/page before password placement. `credential_step_not_ready`
returns `account_submitted:true`, `password_submitted:false` and
`retry_safe:false`: inspect the current page before another full login attempt.
An account transition to an OTP page returns `needs_code` for `code_via`.

OTP entry supports one explicitly identified field or one unambiguous horizontal
row of 4–8 digit-sized TextFields under an OTP-specific prompt/field description.
AX order may run left-to-right or right-to-left. Password/passcode lookalikes,
postal/promotional codes, CAPTCHA and ambiguous grids are not used as OTP or
fallback username fields. A complete current source and complete live lookup
are required before placement. A multi-box code must have one ASCII digit per
box, otherwise `code_length_mismatch` returns before input.

All original boxes are cleared before a new prefix is entered. Each digit is
written to its original live reference and verified; previous digits and the
current layout are checked before proceeding. An acknowledged empty web write
may use one selected-field guarded keyboard binding. Uncertain writes never
trigger unbound keyboard fallback or another method. A capable Runner's complete
value contract is used for verification; truncated/unavailable values cannot
be promoted to proof. Multi-box work has a 30-second budget.

`code_entry_unverified` returns `verified_digits` and `retry_safe:false` and stops
before more digits or submit. `auto_advanced:true` means the original code form
left after the final acknowledged write; it is not a claim that authentication
succeeded. The last digit may lack readback proof, so `verified_digits` can be
less than the number of boxes. Code submission hides the keyboard only through
non-submitting affordances, then rechecks the code form and binds the exact
button/frame. `code_submit_unproven` stops with entered-digit metadata instead
of trying another button. No extra Continue is tapped after a known automatic
transition. `code_field_still_visible` reports actual field presence even when
no explicit submit was sent. Automatic TOTP replies use `verified_code_digits`
and `code_auto_advanced` for the corresponding delivery evidence.

The code session retains the selected entry's public metadata; app/page binding
is checked before retrieval and again afterward. SMS/mail code completion does
not reopen the vault just to recover metadata. The session clock starts before
a submit can cause an incoming code, and invalid/unproven code forms do not
consume the two permitted retrieval attempts. No code or seed is returned in
responses, logs or process arguments. Current Native Runner capabilities are
needed when legacy setters cannot establish the original field's state.



Existing-account login only: never sign-up, password changes or payment, and a
push approval on another device needs the user.

## When the person has to sign in

Face ID / Touch ID, an app passcode or PIN, a one-time code with no source
`phone_login` can read, a login `phone_login` could not finish, or a payment
confirmation: these belong to the person.

1. Stop sending input. Take `phone_hold(secs, private=true)` (HTTP
   `{"secs":N,"private":true}`): the phone stays ready while they act, and
   nothing reads or streams its screen until you clear the hold.
2. Ask with the host's question tool (for example `AskUserQuestion` in Claude
   Code, `request_user_input` in Codex), not a line in your reply. Name the app, what the screen
   asks for and what you will do next; offer "Done, continue" and "Can't right
   now". Fall back to plain text when the host has no such tool, or has one
   that is unavailable or refused right now (Codex allows `request_user_input`
   only in some modes); then wait for the person's reply.
3. Never ask for the password, PIN or code, and never type one with
   `phone_type` or a batch, even when the field is not marked secure.
4. After "Done": clear the hold (`phone_hold(0)`), read the screen again (`phone_elements`) and
   plan from what is there. The person may have moved on; old snapshots,
   element ids and coordinates are stale. If something was submitted during
   the hand-off, read the result before resending anything.

## Chat apps: multi-line messages

In WeChat and most chat apps Return sends. A `\n` inside `type` text is typed
as Return, so each line goes out as its own message. Default to one line: join
the lines with spaces or ` / `. When the user really wants line breaks, type
the first line, tap inside the input box to bring up the edit menu and pick
换行 / New Line where the app offers it, type the next line, repeat; read the
whole draft back, then send once. No such menu item: stop and ask whether one
line is acceptable. Never press Return to get a line break.

## Device logs, crash reports, location and recording

These talk to the daemon's configured phone directly (its lockdown services),
not through the runner, so they work while the screen is locked or the app
under test has crashed. Without a configured phone they answer
`503 device_not_configured`; a phone that cannot be reached is
`502 device_service_failed` (or `504 device_timeout`) with `detail` and a
`hint`. The POSTs need `X-Phone-Control: 1` and take the owner lease like
`/agent/input`.

- **Logs.** `POST /agent/logs {"action":"start"}` starts capturing the
  system log into a ring of the last 5,000 lines; reproduce the problem, then
  `GET /agent/logs?process=MyApp&level=error` (`level` returns that level and
  more severe: `debug`, `info`, `notice`, `warning`, `error`, `fault`;
  `contains` is a case-insensitive substring; `limit` up to 5,000, default
  the newest 200). Pass the answer's `next` as `since` to get only newer
  lines; `missed` counts lines the ring dropped in between. A capture stops by
  itself 15 minutes after the last read (`stopped` says why); `stop` ends it,
  `clear` empties the ring. Lines stay in memory and never reach the daemon's
  own log.
- **Crash reports.** `GET /agent/crashes?process=MyApp&since=<unix>` lists
  reports newest first (a crash from seconds ago is included: the phone is
  asked to move pending reports first); `GET /agent/crashes/<name>` returns
  one report's text, cut at 2 MB (`truncated`). A name is a bare file name as
  listed (`400 invalid_name` otherwise; `404 not_found` when it is gone).
- **Location.** `POST /agent/location {"lat":35.6812,"lon":139.7671}` moves
  the phone's reported GPS position for every app; `{"clear":true}` gives
  the real one back. It needs Developer Mode and the Developer Disk Image
  (connect the phone to Xcode once). One action against the run budget; the
  activity feed says "Set a simulated location", never the coordinates.
- **Recording.** `POST /agent/record {"action":"start"}` records the live
  view to `<state dir>/runs/recordings/<time>.mp4`; `{"action":"stop"}`
  answers `{summary:{path,seconds,frames,bytes,width,height,ended?}}`
  (`summary:null` when nothing was recording). One recording at a time
  (`409 already_recording`); it stops by itself after 10 minutes or 200 MB
  (`ended`), and `stop` still returns the file. It needs the macOS live
  view (`503 video_unavailable` otherwise); `502 recording_empty` means no
  frame arrived, so there is no file. `GET /agent/record` shows a running
  recording's progress.

## Getting files from the phone to the Mac

AirDrop is the shortest path for a photo, video or document the task needs
on the Mac: in the app, Share → AirDrop → this Mac (its name:
`scutil --get ComputerName`). Accept the prompt on the Mac if one appears
(that is the person's screen; ask them). The file lands in `~/Downloads`; pick
the newest match (`ls -t ~/Downloads | head`) and use its absolute path. For
large exports (Health), Save to Files → iCloud Drive also works; see the
worked example below.

## MCP specifics

43 tools (one, `phone_screen_frame`, is hidden from the model and used only by the live screen panel): `phone_status`, `phone_screen`, `phone_capabilities`, `phone_read_value`, `phone_reconnect`, `phone_hold`,
`phone_release_owner`, `phone_login`, `phone_apps`, `phone_screenshot`, `phone_elements`, `phone_home_layout`, `phone_instances`, `phone_tap`,
`phone_tap_element`, `phone_tap_label`, `phone_scroll`, `phone_scroll_find`, `phone_collect_list`, `phone_type`,
`phone_key`, `phone_shortcut`, `phone_run_steps`, `phone_jev_run`,
`phone_run_start`, `phone_run_end`, `phone_run_trace`, `phone_metrics`, `phone_subtree`, `phone_flow_list / info / run / draft /
update / publish / report`, and the device tools `phone_logs`, `phone_crashes`,
`phone_set_location`, `phone_record`, `phone_install_app`, `phone_app_notes`.

- The text block is compact and meant for the model. It carries the settled
  change, one line per element, or a batch's verdict and end screen; for a
  failed batch, the failed step, its error, `retry_safe` and the end screen.
  `phone_flow_list` gives one row per flow (`detail=true` for every field).
  Screen rows have a text budget of 200 rows and 32 KiB, after decoration
  filtering, for full screens and deltas. Omission counts, scope/filter
  coverage and alerts remain in the text. A partial view cannot prove absence
  or list completion; narrow `phone_elements` with `query`/`limit` to read the
  relevant rows. Displayed indexes always refer to the original full snapshot.
  This is a presentation budget; it does not reduce native snapshot work or
  truncate the daemon's JSON (`IPHONE_USE_MCP_STRUCTURED=full` keeps that JSON).
- `structuredContent` is slim by default: the top-level verdict fields plus
  `summary`. `IPHONE_USE_MCP_STRUCTURED=full` sends the whole JSON; `off`
  sends none. Claude Code shows the model only `structuredContent` on success;
  Codex shows only non-null `structuredContent` when present.
- On `phone_tap`, `phone_type`, `phone_tap_text` and `phone_run_steps`, set
  `detail:true` to keep the full structured error for that call when available.
  Successful responses stay slim. Explicit `off` still suppresses structured data.
  Never repeat an uncertain action just to collect diagnostics.
- Codex clients receive screenshots because `structuredContent` is left out
  when a result carries an image; its verdict fields (`ok`, `error`,
  `outcome`, `retry_safe`, `hint`) are appended as one text line instead.
- `phone_status` and `phone_capabilities` return the JSON itself;
  `phone_screenshot` returns an image.
- Single-step act tools observe by default (= `?return=delta`, baseline = the
  last snapshot this client saw, so only the change comes back); `observe:false`
  skips it. The settled screen is captured in memory, not sent: the next
  `phone_screenshot` / `GET /agent/screenshot` returns it without a capture
  (`X-Screenshot-Source: settled-after-action`; `?fresh=1` forces one). It is
  dropped by the next action and never written to disk.
- Decide by `retry_safe`, not `outcome`: `outcome:"unknown"` with
  `retry_safe:false` may have reached the phone. `not_sent` on one step never
  makes a whole batch replayable.
- `phone_elements` takes `query` (keep rows whose label, identifier, value or
  placeholder contain the text) and `limit` (cap the rows). Each kept row keeps
  its index and the snapshot is the full read's, so `phone_tap_element` works
  on a narrowed read. `ocr` (`auto` | `force` | `off`, default off) maps to
  `?ocr=1` / `?ocr=force`; OCR rows are printed under the tree with their
  centre as `phone_tap` x/y, and an `ocr_error` never fails the read.
  `include_hidden:true` expands off-screen/not-drawn rows within the normal
  row/byte budgets, preserving indexes and their hidden status; it does not
  make a hidden row safe to tap. `phone_screenshot overlay=true` is `?overlay=elements`.
- Device tools map one-to-one onto the daemon routes: `phone_logs` →
  `POST/GET /agent/logs`, `phone_crashes` → `GET /agent/crashes[/:name]`,
  `phone_set_location` → `POST /agent/location`, `phone_record` →
  `POST/GET /agent/record`, `phone_install_app` → `/agent/input`
  `{"type":"install"}` (15-minute deadline), `phone_app_notes` →
  `GET/PUT /agent/app-notes`. Malformed arguments (a filter on
  `action=start`, an out-of-range coordinate, an `http:` install URL, a
  relative path, a non-bundle id, notes over 16 KB) are refused before
  anything is sent.
- Every tool declares MCP annotations (`readOnlyHint`, `openWorldHint`; acting
  tools also `destructiveHint`, `idempotentHint`). Read-only: `phone_status`,
  `phone_capabilities`, `phone_apps`, `phone_screen`, `phone_screen_frame`,
  `phone_screenshot`, `phone_elements`, `phone_crashes`, `phone_flow_list`,
  `phone_flow_info`, `phone_flow_draft`, `phone_instances`. `phone_logs` is not read-only (its
  start/stop change the capture); `phone_install_app` is destructive. `phone_home_layout` reads
  without `action` and writes with it (destructive); the `readonly` profile keeps the read and
  hides the write actions, as it does `phone_flow_draft`'s `save_as`.
- `IPHONE_USE_MCP_TOOLS` picks the exposed tools: `all` (default), `readonly`
  (only the read-only set), or a comma list of tool names (unknown names are
  warned about on stderr and ignored). A hidden tool is not listed, and a call
  to it is refused with an error naming the setting; nothing is sent.
- `iphone-use-mcp --listen ADDR` serves the same tools over streamable HTTP at
  `http://ADDR/mcp`. With `IPHONE_USE_MCP_TOKEN` set every request needs
  `Authorization: Bearer <token>` (else 401); without it only a loopback
  address is accepted. Each HTTP session presents its own owner
  (`<owner>-<n>`).
- Not in MCP: `keyboard` (Done/Return dismissal), element/page `scroll`, uninstall
  (except `phone_install_app fresh=true`), intents. `launch_app`, `open_url`, `alert`, `picker`, `perform`, `swipe`,
  `drag`, `longpress`, `multi_longpress`, `pinch`, `back`, `set_value` (password fields refused),
  `keyboard_dismiss_only` exist only as `phone_run_steps` step kinds.

## Task metrics, runs and advice

**Metrics.** `GET /agent/metrics[?owner=NAME]` (CLI `iphone-use metrics
[--owner NAME] [--json]`) reports open runs, recent closed runs and loss
counters. Live summaries in `open` carry `closed:"open"`; `recent` and the
JSONL log retain the actual close reason (`ended`, `idle`, `expired`,
`lifetime_exceeded`, or `evicted`). The CLI prints that state on each run.
A run counts HTTP calls to the daemon — **not model turns** —
plus batches, observed actions, flow calls, stale and unknown outcomes,
failure classes, and p50/p95 call time over `stored_calls`.
`runner_busy_union_ms` counts overlapping runner time once;
`runner_summed_ms` is the plain sum. Only authenticated calls count;
`/agent/status`, `/agent/metrics` and `/agent/run` never do. A call that was
cancelled, dropped or rejected makes the run `incomplete`. Closed runs are
appended to `agent-runs.jsonl` in the state directory.

**Runs.** Without an explicit run, runs are inferred per `X-Phone-Owner` from
idle gaps of more than 2 minutes. To count one task exactly, use
`POST /agent/run {"action":"start","run_id":"…"}` (MCP `phone_run_start`), send
`X-Agent-Run: <id>` on its calls (the MCP client does this for you), and end
with `{"action":"end","run_id":"…"}` (`phone_run_end`). `model_round_trips` is
reported only if the start declared `"complete_trace":true` and the end hands
over every model turn id, including turns that made no tool call; `[]` means
the task used no model turns. Otherwise it is `null`.

**`no_progress` advice.** When the same observed tap or scroll, on the same
screen, settles twice in a row with an identical accessibility tree and no
app switch, the answer carries `no_progress`. It is advice: nothing was resent.
Re-read and change approach. It never fires while a spinner is on screen,
across overlapping calls, or for targets it cannot name: relative scrolls and
locators.

### Scoped and searched reads

**Diagnostic state.** `GET /agent/elements?locator_state=1` preserves known
`enabled`, `visible`, `focused` and empty `value` strings from that same fresh
snapshot, with a per-row `value_known` boolean. `value_known:false` means the
value is unsupported, protected or truncated. With `value_known:true`, an
omitted `value` is known absence; `value:""` is a known empty string. Unknown
booleans remain omitted. The response echoes `locator_state:1`. This projection
requires a full read without `since`, preserves original indices and the full
snapshot cache, and does not change default compact reads. Flow diagnosis uses
it once after a failure. Older daemons may omit the metadata; the MCP treats
missing value information as unproven without issuing a fallback read.

**Scoped reads.** `GET /agent/elements?scope=…` filters the same fresh read.
The `snapshot` and every row's original `index` stay valid for taps.
- `app`: the active app's subtree, plus the keyboard. The top-level `alert`
  block is kept.
- `interactive`: controls only.
- `focused`: the focused field's container.
- `changed`: needs `since=<snapshot>`. A baseline the daemon no longer holds
  answers 400 `baseline_unavailable`; it never falls back to a full tree.

**Searched reads.** `?query=<text>` keeps the rows whose `label`,
`identifier`, `value` or `placeholder` contains the text, ignoring case
(Chinese and other scripts match as written). `?limit=<n>` (1–500) returns at
most that many rows, in screen order, after `scope` and `query`. Both work
with any `scope`. Rows keep their original `index`, and `snapshot` is still the full read's
token, so `{"type":"tap","element":N,"snapshot":"…"}` works on them. The answer
adds `filter: {query?, limit?, matched, returned, omitted, of}`. When rows were
left out, `omitted` says how many, and a `hint` suggests narrowing the query
or raising `limit`. A `query` that is empty or over 200 characters is 400
`invalid_query`; a bad `limit` is 400 `invalid_limit`. A `delta` answer
(`since` without `scope=changed`) is not filtered. Search when you know the words on screen.
Read the whole screen when you do not.

**Field selectors.** MCP `phone_elements` also accepts a `selector` object,
for example `{"kind":"Button","identifier":"save.primary","enabled":true}`.
HTTP callers pass the same object as URL-encoded JSON in `?selector=`.
Fields combine with AND: exact `kind`, `identifier`, `label`, `value`, boolean
`enabled`, case-sensitive `label_contains` and `value_contains`, and `within`
(see the locator notes above). If several elements match `within`, the read answers
`409 container_ambiguous`; an incomplete read answers `409 container_unproven`.
Neither returns rows. `filter.within` is `found` or `not_found`. Exact values preserve whitespace
and newlines; an empty `value` matches a present empty value, not a missing one.
Known truncated value previews cannot match an exact value filter; use
`phone_read_value` to inspect bounded full values.
From v0.27.22, `value_present:true` matches exposed snapshot strings, including
empty strings and truncated previews. `false` matches an unprovided snapshot
value (omitted or null on non-secure rows), not proof that an App's full AX value
is null. Protected `SecureTextField` rows match neither boolean; their redaction
must not be classified as either a real value or an empty field.
This predicate uses the provider snapshot; ordinary compact output can omit an
empty string. Filtering restores that known empty metadata. A malformed non-string
snapshot value matches neither boolean. Provider numbers and booleans retain the
existing normalization to strings; object/array normalization failures remain
unknown rather than becoming absent. A truncated-value marker without any value
also stays unknown and matches neither boolean. Combining `value_present:false` with an
exact `value` is invalid. For example, `{"kind":"Button","value_present":false}`
finds buttons without an exposed snapshot value in one read.
Known enabled state and explicit empty values are included when those fields
are filtered; redacted secure values are never treated as empty. Ordinary reads
keep the compact representation. Unknown enabled state matches neither true nor false. The optional
`XCUIElementType` prefix is accepted for `kind`. Selectors need at least one
field; strings are limited to 1000 characters. No predicates are evaluated.

Selector filtering combines with `scope`, `query` and `limit`, preserving the
full tree's snapshot and original indexes. The `filter` summary includes the
selector and match/omission counts. It applies to accessibility rows; separate
OCR rows are unchanged. A match is not proof of visibility or hittability.
Selectors require a full read: combining one with `since` (including
`scope=changed`) is refused before the device read. Malformed/unsupported
selectors return 400 `invalid_selector`.

The MCP checks that `filter.selector` confirms the requested selector before
returning or caching the read. Missing or different confirmation fails instead
of silently returning a broader view; ordinary reads still work with older
daemons. Update the selected instance when its daemon lacks selector support.

**Images only when needed.** `?image=auto` attaches a screenshot only when the
tree is unusable (no interactive rows, containers only). The screenshot is
always a fresh capture taken after the read. It is labelled with
`requested_at_ms`, `received_at_ms`, its `source` and its own
`capture_redacted`, never presented as the same instant as the tree. It is
sized to keep the whole answer under about 3.5 MB; otherwise the answer says
`image_omitted` and the text stays. MCP `phone_elements` reads with
`image=auto` and returns that same image once as image content, with its
labels in the text and no base64 in the text or the structured copy.

## Owner limits and the activity feed

**Limits.** The phone's owner can set limits the daemon enforces whatever an
agent's prompt says. The first two are off by default:

| Setting | Effect |
|---|---|
| `IPHONE_USE_BLOCKED_APPS` | Comma-separated bundle ids or app names (`Wallet, com.example.bank, 微信`). An agent cannot open, install or uninstall them, and while one is in front only leaving is allowed: `{"type":"home"}` or `launch_app` of another app (`collect` and `scroll_find` are refused there too). |
| `IPHONE_USE_MAX_ACTIONS` | Actions per run and `X-Phone-Owner`: a batch counts each `action` step; `collect`, `scroll_find`, an intent, a simulated location and an app install count one each. A run starts with `POST /agent/run {"action":"start"}`, or after 2 minutes without an action. |
| `IPHONE_USE_ALLOW_URL_SCHEMES` | URL schemes `open_url` may open besides `http`/`https`, comma-separated (`tel, weixin`), or `*` for any. Unset, every other scheme is refused: `tel:` dials, `sms:`/`mailto:` compose, and an app scheme drives that app. |

A refusal is `403` with `outcome:"not_sent"` and a `hint`: nothing reached the
phone. `error` is `blocked_app` (with `app`), `foreground_unverified` (the app
in front could not be read; `retry_safe:true`, read the screen and retry) or
`action_budget_exhausted` (with `budget:{max,used}`) or `url_scheme_not_allowed`
(with `scheme`; a batch with such a step runs no step). On a blocked app, tell
the user; do not try to reach it another way. On an exhausted budget, stop
and report progress. `GET /agent/capabilities` lists the limits under
`limits`. The web control page and people driving the phone are never limited.

The daemon runs as a LaunchAgent, so a limit goes into its plist and the
daemon is restarted:

```sh
plist=~/Library/LaunchAgents/com.leeguoo.iphone-use.plist
/usr/libexec/PlistBuddy -c "Add :EnvironmentVariables:IPHONE_USE_BLOCKED_APPS string 'Wallet, Passwords'" "$plist"
/usr/libexec/PlistBuddy -c "Add :EnvironmentVariables:IPHONE_USE_MAX_ACTIONS string 80" "$plist"
launchctl bootout gui/$(id -u) "$plist"; launchctl bootstrap gui/$(id -u) "$plist"
```

**Activity feed.** Every action an agent applied is kept as one line in plain
words, resolved from the screen the action named: `Tapped “Wi-Fi”`,
`Opened Settings`, `Typed 12 characters`, `Opened a link to example.com`
(typed text and set values are never kept, only their length; a link shows its
host only, or for other schemes only the scheme, such as `Opened a tel: link`).
Recordings, locations and installs show too: `Started recording`,
`Saved a recording (12 s)`, `Set a simulated location` (never the
coordinates), `Installed Notes`. `GET /agent/activity` returns the last lines
(`text` in English, `text_zh` in Chinese, `owner` when the caller named
itself) and `next`; pass `?since=<next>` to get only newer ones. The web
control page shows each new line over the phone screen for a few seconds. The
feed is in memory (the last 50 lines) and starts empty after a restart.

## Flows: format, compat, saving, fixing

The [official registry](https://github.com/leeguooooo/iphone-use-flows) is
mirrored to `~/.iphone-use/flows`. The daemon fetches it when it is missing or
over 24h old (opt out: `IPHONE_USE_FLOWS_NO_AUTO_UPDATE=1`); `flow update` /
`phone_flow_update` forces it.

```bash
MCP="$HOME/Applications/iPhoneUse.app/Contents/MacOS/iphone-use-mcp"
"$MCP" flow list [--app com.apple.Health] [--category health]
"$MCP" flow info health/export-all
"$MCP" flow run health/export-all            # or a file: flow run ./draft.json --input text1=…
"$MCP" flow draft --out ./draft.json         # the daemon's recorded trail, validated
"$MCP" flow validate ./draft.json            # offline
"$MCP" flow add ./draft.json --as notes/new  # keep a private flow; survives update
"$MCP" flow publish ./draft.json --as notes/new --alias 备忘录 --note "iPhone 17 Pro Max, iOS 26"
"$MCP" flow report health/export-all --note "profile button is now '资料'"
"$MCP" flow apps                             # installed app versions used for compat
```

### The `registry` and `flow_suggestion` blocks

- `registry` `{key, app?, bundle?, flows:[{id,name,risk,verified,inputs?,locale?,compat?}], next}`
  rides on `launch_app` responses (single or batch) and on the first
  `/agent/elements` read in a newly entered app — not on every read. Flows are
  sorted read-only first. `installed:0` means the store is not on this Mac yet.
  MCP adds `compat` per flow. When the app has [notes](#app-notes), the block
  also carries `app_notes` (their first 2 KB; `app_notes_truncated` when
  longer) — read them before driving.
- `flow_suggestion` `{key, steps, message}` appears once per task after ≥5
  applied steps in one app that has no flow, at most once per app per 14 days
  (opt out: `IPHONE_USE_FLOWS_NO_SUGGEST=1`). Flow runs never count.

### App notes

Plain markdown kept per app, for what the next agent should know before
driving it: obstacles (a pop-up after login, a slow first screen), where
things are, what not to do. `GET /agent/app-notes?bundle=com.example.app`
returns `{bundle, text, updated_at?}` (`text` is empty when there are none);
`PUT /agent/app-notes?bundle=…` with the markdown as the body replaces them
(at most 16 KB, `413 too_large` past it; an empty body deletes them; needs
`X-Phone-Control: 1`). The person can write them too; they are stored as
`~/.iphone-use/app-notes/<bundle>.md`, beside the flow store (which updates
replace), so they survive updates. Their first 2 KB ride along in the
`registry` block whenever an agent enters the app. When you learn something
an earlier run would have wanted, add it: read the notes, append, put the
whole text back. Task mode also passes them to the assist model
([agent-task.md](agent-task.md)). Never write passwords, codes or personal data into them.

### Compat

| compat | Do |
|---|---|
| `verified` | Run it. |
| `untested-newer` | App updated since verification: run, take one checkpoint screenshot, and if it worked offer to publish the new `verified_on`. |
| `incompatible` / `broken` | `flow run` refuses without `--force`/`force=true`: do it by hand, then offer to publish the fix. |
| `needs-verification` | Nightly re-verification failed: treat as broken. |
| `draft` | No hardware record: run with a checkpoint, then offer to publish `verified_on`. |
| `unknown` | No version data: behave as `untested-newer`. |

Labels are locale-specific (`locale`): an `en` flow fails closed on a Chinese
phone. Pick the matching variant or record one (`health/export-all-zh-cn`).
`risk: side_effect` (send / publish / pay / delete) refuses without
`--confirm` / `confirm=true`; confirm only after the user approved the exact
target and inputs.


### Finding a target: `locate_image`, `tap_at`, drag `at`

`assert_image` checks one fixed region. When the camera moves, a target is
somewhere else; search for it on the current frame instead of reusing old
coordinates:

```json
{"steps":[
  {"kind":"locate_image","bind":"hive","expect":{
    "reference_png":"<base64 crop of one beehive>","frame_width":1600,
    "region":[0.0,0.3,0.6,0.7],"min_similarity":0.9}},
  {"kind":"tap_at","at":"hive"},
  {"kind":"assert_image","expect":{"reference_png":"<crop of the green selection>","region":[0.1,0.3,0.5,0.6]}},
  {"kind":"drag","points":[{"at":"hive"},{"x":0.72,"y":0.41}],"hold_ms":500,"duration_ms":400}
]}
```

`frame_width` is the pixel width of the full screenshot the reference was cut
from; the reference is scaled to the live frame. Exactly one candidate in the
region binds its centre to `bind`; later `tap_at` steps and drag
`points[].at` in the same batch use it. No candidate stops with
`locate_not_found`, several with `locate_ambiguous`. Either way the next input
is not sent and the observation lists up to 8 normalized candidates
(`x`, `y`, `similarity`), the frame size and its `orientation`. Narrow the
region until the target is unique. A name is valid only inside its batch.

With `count` instead of `bind` the step checks that exactly that many copies
are in the region (`locate_count_mismatch` otherwise). Use it to verify a
saved layout after reopening (`"count":6` in the target area).

Saved flows need `"allow_vision": true` to contain `locate_image`: set it only
when the task allows reading the screen's pixels.

## Guarded gestures: target app, orientation, preconditions

`/agent/actions` takes two optional batch fields:

- `expect_app` (bundle id): before every touch or text action (tap, drag,
  swipe, longpress, pinch, scroll, type, key, back, ...) the foreground app is
  read. If another app is in front (the game fell back to the home screen, a
  call took over), that step and every later one are not sent; the failure is
  `app_changed` with `expected_app`, `app`, `failed_step`, `completed` and
  `applied_actions` (how far the batch got). `launch_app`, `home`, `open_url`,
  shortcuts and system alerts are exempt. A foreground that cannot be read
  fails as `foreground_unverified`.
- `expect_orientation` (`portrait`/`landscape`): checked once before the first
  step; a mismatch sends nothing (`orientation_changed`).

A saved flow sends `expect_app` = its `app` when it sets `"guard_app": true`.
It sends `expect_orientation` when a point input says how it was measured.

In a flow, a gesture can carry its precondition: `"require"` on `tap`,
`tap_at`, `tap_locator`, `longpress`, `swipe` or `drag` is a `wait_for`,
`assert_image` or `locate_image` step that runs right before it. A `wait_for`
there defaults to `timeout_ms: 0` (one read). If it fails the gesture is not
sent. Example: drag only while the green selection marker shows:

```json
{"kind":"drag","points":[{"at":"hive"},{"input":"spot"}],
 "require":{"kind":"assert_image","expect":{"reference_png":"<marker>","region":[0.1,0.3,0.5,0.6]}}}
```

The batch then has more steps than the flow; the run result adds
`flow_step_of` (flow step of every batch step) and `failed_flow_step`.

## Save, reopen and verify as separate runs

A delivered gesture only means the phone received the touch. For a change that
has to persist (a game layout):

1. One flow moves things (`locate_image` → `tap_at` → `require` → `drag`).
2. A separate flow saves (`tap_locator`/`tap` the save button, then `wait_for`
   or `assert_image` for the saved state).
3. A separate flow reopens the screen and checks the result (`locate_image`
   with `count` in the source and target regions, `assert_image` for the
   shape).

If a save's outcome is unknown (`outcome_unknown`, a timeout, the app was
closed), run the verify flow first and act on what it finds; never replay the
moves blindly, or the same objects are moved twice. Game rules (which object,
which wall, the ring, the radius) belong in the task's flows, not in the tool.
See `examples/flows/layout-*.json`.

### Flow v1 format

```json
{
  "version": 1,
  "name": "New note",
  "description": "Open Notes and start a note with the given text.",
  "app": "com.apple.mobilenotes",
  "category": "productivity",
  "risk": "navigation",
  "locale": "zh-CN",
  "inputs": { "body": { "type": "string", "description": "note text" } },
  "verified_on": [{ "device": "iPhone 17 Pro Max", "ios": "26", "app_version": "26.0", "date": "2026-10-06" }],
  "steps": [
    { "kind": "launch_app", "bundle": "com.apple.mobilenotes" },
    { "kind": "wait_for", "expect": { "application": "备忘录" }, "timeout_ms": 15000 },
    { "kind": "tap_locator", "locator": { "label": "新建备忘录", "kind": "Button" } },
    { "kind": "wait_for", "expect": { "present": [{ "kind": "TextView" }] } },
    { "kind": "type", "input": "body" }
  ]
}
```

Top-level fields are closed (unknown fields are rejected): `version, name,
description, inputs, steps, app, category, risk, locale, tags, verified_on,
app_version_min, example_inputs, outputs, guard_app, allow_vision`. Step kinds:
`tap, tap_at, longpress, multi_longpress, pinch, swipe, drag, tap_label,
tap_locator, type, key, shortcut, scroll, launch_app, back, alert, picker,
wait_for, assert_image, locate_image, pause`. `wait_for.expect` takes
`application`, `present[]`, `absent[]`.

Inputs are `"type":"string"` or `"type":"point"`. A `type` step references a
string input (`"input":"name"`); a `tap` or `longpress` step, or a drag
point, references a point input the same way instead of `x`/`y`. A point value
is `x,y` or `{"x":0.31,"y":0.62,"orientation":"landscape","source":"shot-17",
"captured_at_ms":1764650000000}` (normalized, top-left origin). A point input
may set `max_age_ms`; older values (or values without `captured_at_ms`) are
refused before anything is sent. `source` is echoed under `points` in the run
result. Every declared input must be used. New fields wait for a client release before
they can enter the registry.

### Outputs: flows that return data

A flow can return what it read: `outputs` names values taken off the final
screen once every step passed. `flow run` / `phone_flow_run` put them in
`outputs` (top level in MCP); a value that could not be read is `null` and is
listed in `missing_outputs`.

```json
"outputs": {
  "steps":  {"locator": {"identifier": "StepCount"}, "type": "number"},
  "title":  {"locator": {"kind": "NavigationBar"}, "field": "label"},
  "chats":  {"locator": {"kind": "Cell"}, "field": "label", "all": true},
  "km":     {"label_contains": "公里", "type": "number"}
}
```

`locator` matches like `tap_locator`, without `value_contains` and `within`;
`label_contains` narrows by substring;
`field` is `value` or `label` (default: value when present); `type: number`
takes the first number in the text (`8,532 步` → 8532); `all` returns every
match. End the flow with a `wait_for` on the screen the outputs live on.

**Verify.** `iphone-use-mcp flow verify <flow> --write-fixture` records the
SHAPE of a good result (types only, under `~/.iphone-use/flow-fixtures/`);
later `flow verify <flow>` (or `phone_flow_run verify=true`) fails when an
output went missing, changed type, or came back an empty list — the app
changed and the flow reads the wrong thing even though every step passed.

**Locale fallback.** A `read_only` / `navigation` registry flow that fails on
a missing element runs its other-language variant once (`health/export-all`
↔ `health/export-all-zh-cn`), inputs carried over by name; the result says
`fallback_from`. Flows that send, pay or delete never re-run.

### Saving a flow

When a response carries `flow_suggestion`, or you finish a multi-step task no
flow covers, **ask the user** whether to keep it. Only if they agree:

1. `phone_flow_draft(save_as="./x.json")` / `flow draft --out ./x.json` /
   `GET /agent/flow/draft`. Snapshot taps became locators; typed text became
   `text1`, `text2`… inputs (the text itself is never recorded). The response
   says `source: current|previous` and lists `todo`.
2. Work the `todo`: real name, description, input names; a `wait_for` after
   every screen change; `risk` / `category` / `locale`; replace coordinate taps
   with locators; strip personal data (contact names, amounts) from labels.
3. `flow validate`, then run the file once (`phone_flow_run(id="./x.json")` /
   `flow run ./x.json`) and add `verified_on`.
4. Ask again before publishing — it opens a public PR with the user's GitHub
   login: `phone_flow_publish(source, id, aliases, confirm=true)`. `aliases` =
   the app's foreground label in each language (`Health`, `健康`) so the
   `registry` block finds it. Unverified files open as draft PRs. Private
   tasks: `flow add` instead.

Authoring rules: prefer an accessibility identifier, then unique kind + label,
over coordinates; never persist snapshot indexes, runner element ids or snapshot
tokens; wait for states, not fixed sleeps (`pause`/`after_ms` cap at 3s); never
make passwords, codes, private content, or payment/send/publish/delete targets
into inputs. The browser's **流程** panel can also record v1 JSON.

### Fixing a flow

A flow that stops (`failed_step`, `element_not_found`, `missing_present`) is a
registry bug until proven otherwise; `result.diagnosis` shows candidates.
Never replay it blindly — the first tap may have acted. Read elements to see
where it stopped. If the flow is wrong (label changed, app updated, locale),
tell the user and, with their OK, `phone_flow_report(id, note, confirm=true)`
(the last failure is already captured, redacted). If you can fix it, publish
the corrected file. Do not report a phone that was merely locked, offline, or
on the wrong app.

## Screens hidden from capture

Payment and bank apps (PayPay, wallets) mark content as protected; every
capture path gets a blank area. `GET /agent/screenshot` detects it and returns
`X-Capture-Redacted: 1` with a **wireframe** of the accessibility tree (blue
buttons/cells, green inputs, purple images, gray text) under a yellow banner.
Drive these screens by elements, never by coordinates guessed from a white
image, and never take the vision fallback on them. Blank in `?raw=1` with no
labelled elements = genuinely empty or loading: wait and read again.

## Vision fallback

AX first; vision only when the tree is unusable.

- **Mode A — tree too sparse** (games, canvas). Judge `ax_stats`
  `{n, n_interactive, labeled_frac, coverage, container_only, max_depth, visibility?}`:
  `n_interactive == 0 && container_only` → vision; `n_interactive < 3` or
  `labeled_frac < 0.3` or (`coverage < 0.3` and not `container_only`) → hybrid;
  otherwise stay AX.
- **Mode B — reading the tree kills the runner** (KakaoTalk, #44): elements
  returns 502 `runner_source_failed` / 504 `runner_source_timeout` twice in the same app
  while screenshots work. Remember that per app for the session. Huge trees
  (WeChat's chat list: 3,400 nodes) no longer cause this: above 1,000 nodes the
  daemon reads without runner's per-node `isVisible` (~5 s instead of a runner
  kill) and says so with `ax_stats.visibility: "geometric"`. On such a tree
  `visible:false` only marks rows outside the screen; a row hidden inside it is
  not flagged, so read rects with care before tapping by element.

For an unreadable accessibility tree use `GET /agent/ocr` or `phone_ocr`. Vision reads a fresh, non-redacted capture on the Mac. A private screen or a capture hidden by the app returns an error. Each row has text, confidence, normalized center x/y and rect [left, top, width, height] from the top left. Check truncated before concluding that text is absent. OCR alone does not prove tappability. This endpoint returns neither image data nor actionable element references.

Two helpers for Mode A:

- **OCR rows.** `GET /agent/elements?ocr=auto` (or `ocr=1`) adds
  `ocr:{rows:[…], source:"vision"}` when the tree is unusable
  (`n_interactive == 0 && container_only`); `ocr=force` adds it on every full
  read. Each row looks like an element (`kind:"OCRText"`, `label`, `rect` in
  points, `source:"ocr"`, `confidence`) but has no element behind it: tap the
  centre of its `rect` by coordinates (divide by `screen` for the 0–1
  fractions), never by `element`. It runs Apple's Vision on a fresh
  screenshot (macOS; the first use compiles a small helper and can take
  longer). A failure is `ocr_error` beside a normal answer, never a failed read,
  with `ocr_status`: `warming` (Vision was cold after idle; the read stopped
  waiting after 10 s but the recognition keeps going, so retry after
  `ocr_retry_after_ms`), `busy` (an earlier run is still going; retry soon) or
  `failed`. `ocr_ms` is the time OCR added to the read.
- **Numbered screenshot.** `GET /agent/screenshot?overlay=elements` outlines
  each interactive element and draws its index in a magenta badge, so you can
  say "tap 12" from the picture: `{"type":"tap","element":12,"snapshot":…}`
  with the `X-Elements-Snapshot` header's value. It works with `max_side`;
  `X-Overlay: unavailable` means the tree could not be read and the picture
  is plain.

AX-free loop: screenshot → pick a target yourself → coordinate `tap` /
`longpress` / `swipe` / `scroll` → verify with a screenshot after ~300–800 ms.
Below ~0.5 confidence send nothing (re-screenshot, crop, scroll, then report).
In Mode B: **no `?return=delta`, no element/label taps, no element `wait_for`** —
each one reads the tree and takes the runner down. An applied action is
dispatched, not achieved; one adjusted retry, then stop. Destructive targets
keep their explicit-verification rules. Once a vision sequence works, save it
as a flow.

## Semantic intents

When `GET /agent/intents` (check once per session) lists a verb for the task,
`POST /agent/intent {"name":"battery","args":{}}` runs the bridge shortcut and
returns an `id`; the result lands on `/agent/inbox` (GET to peek,
`POST /agent/inbox/drain` to consume). An empty list is normal. The Shortcuts
app foregrounds during the run — never interleave with a UI flow. The first
run of each verb needs a one-time permission tap on the phone. `not_sent` is
retry-safe; `unknown` (`intent_timeout` / `intent_dispatch_failed`) means check
the inbox before re-sending anything with side effects.

## Worked example: Apple Health export

Look for it first: `phone_flow_list(app="com.apple.Health")` /
`flow run health/export-all` (or the `-zh-cn` variant on a Chinese phone). By
hand it is: `launch_app com.apple.Health` → avatar (top right) → scroll to the
bottom → "Export All Health Data" → "Export" → wait ~60s for the share sheet →
Save to Files → iCloud Drive → Save. On the Mac the zip appears at
`~/Library/Mobile Documents/com~apple~CloudDocs/导出.zip` or `Export.zip`
(`brctl download <path>` forces it); stream-parse
`apple_health_export/export.xml` (it can be hundreds of MB).

## Upgrade

`/agent/status` reports `version`, `latest`, `update_available`. When an update
exists (or a command prints `iphone-use X is available`), tell the user once per
session and offer `iphone-use upgrade` (`--check` / `--json` to look only). Only
upgrade when asked: it restarts the daemon and ends any phone session. If the
skill and the live API disagree (404, missing field), the skill is probably
stale — `iphone-use upgrade` or the installer
(`curl -fsSL https://raw.githubusercontent.com/leeguooooo/iphone-use/main/install.sh | sh`)
installs daemon and skill from the same release. Plugin installs:
`claude plugin update iphone-use@leeguooooo-plugins`.

`auto_update` on `/agent/status` is the daily automatic upgrade: `enabled`, and
`last` (`latest`, `ok`, per-instance `from`/`to`/`error`). It upgrades only an
idle phone, so it never interrupts your session. When `last.ok` is false, tell
the user the automatic upgrade failed and offer `iphone-use upgrade`.

## Filing issues

- A registry flow failed → [Fixing a flow](#fixing-a-flow). A flow you wish
  existed: `gh issue create -R leeguooooo/iphone-use-flows -l new-flow -t "flow request: <app> — <task>"`.
- iphone-use itself is broken, misleading or needlessly slow → tell the user and,
  with their OK:

```bash
gh issue create -R leeguooooo/iphone-use -t "agent feedback: <one-line symptom>" -b "$(cat <<'EOF'
**What I was doing**: <task, 1-2 lines>
**What happened**: <exact error/output>
**Expected**: <what would have been better>
**Env**: daemon <version>, device_state <state>, <macOS/iOS if known>
**Repro**: <exact calls>

*filed by an AI agent via the iphone-use skill, with user consent*
EOF
)"
```

## Home-screen layout

`GET /agent/home-layout` / MCP `phone_home_layout` reads the configured physical
phone through its paired usbmuxd connection, without XCTest UI input. It works
while the Runner is stopped and `drivable:false`; do not reconnect or navigate
Home just for this metadata read. It returns
Dock, every home page, folder pages, widget sizes and stack members. It requires
an explicit target UDID and obeys private holds. `?page=0` selects one zero-based
home page and retains its original index, Dock and total page count.

Page indexes refer to persisted icon state, including pages hidden by Focus or
Home Screen settings; their indexes are not the visible page-control numbers.
The service does not report page visibility. Rows and columns are derived from serialized icon order, known widget spans and
the phone's reported grid metrics. `positions_complete:false` and null positions
mean the geometry is unknown; unknown items remain in the inventory. These are
not pixel coordinates or a restore format. Read again after moving an icon and
resolve live UI elements before sending a gesture. An unavailable service returns
`503 home_layout_unavailable`, never a successful empty layout. Simulator targets
are explicitly unsupported.

### Writing a layout

`POST /agent/home-layout {"action","file"?,"confirm"?}` / MCP `phone_home_layout`
with `action` (CLI: `iphone-use home-layout backup|apply|restore [file] [--dry-run]`)
replaces the whole icon state through SpringBoard's `setIconState`. It needs
`X-Phone-Control` and the owner lease. Files are plists on the Mac, saved in
`~/.iphone-use-backups` unless a path is given.

- `backup` saves the current layout. Dates are cut to whole seconds so `plutil`
  and Python's `plistlib` can read the file (SpringBoard's carry nanoseconds).
- `preview` compares `file` with the phone **by app identifier**
  (`bundleIdentifier`, `displayIdentifier`, `webClipIdentifier`), never by name:
  two apps called "Authenticator" stay two apps. It lists `added`, `removed`,
  `moved` (pages, 0 is the Dock) and the count of widgets/stacks, which have no
  identifier, before and after.
- `apply` writes `file`; `restore` writes the newest automatic backup, or `file`.
  Without `confirm:true` both answer the preview and write nothing: show it to
  the person and send again only after they agree. A write first saves the
  layout it replaces as `home-before-apply-<time>.plist`, so `restore` undoes it.

After writing, read the layout again. Apps left out of the new layout go to the
App Library, and SpringBoard can bring hidden App Library apps back onto Home
pages over several passes, so a second read can differ from the first; repeat
the write only after reading. Widgets and stacks are easy to lose in a
rearrangement: the preview warns when the new layout has fewer of them.

When `runner_parked=true` (or legacy `ended_on_phone=true`), automatic schedules remain postponed. An explicitly
requested manual schedule run may reconnect, but it still respects human handoff,
other owners, live viewers and lock state. A parked helper reports
`runner_build.state="parked"`, including after five minutes; it is neither
building nor stalled.

The runner uses an already authorized notification permission for its optional
“End control” notice. Startup never requests permission by default. For an
explicit notification setup run, `IPU_RUNNER_EXIT_NOTICE=1` requests permission;
`0` disables the notice. Simulator runs never post it. If permission is denied,
use both volume keys or `iphone-use pause`. Only the notification's explicit
End control button ends the session; tapping its body does not. Pending
notification callbacks cannot end a later runner session.

Notification setup is explicit: `IPU_RUNNER_EXIT_NOTICE=1 iphone-use setup`
requests permission on this instance's Runner. Use `0` to disable the notice or
`auto` to return to using existing permission without a prompt. The managed
supervisor remembers this choice and forwards it through both Xcode and the
iOS 15/16 launcher. Other instances keep their own choice.

## Choosing among installed phones in MCP

`phone_instances` lists local installed LaunchAgents and bounded read-only
status without reconnecting. All other `phone_*` tools accept optional
`instance:"i13"` or `instance:"default"`. Use it consistently through reads and
actions; omitted instance refers only to the server's configured daemon.
An unavailable/unsafe selection fails without another-phone fallback or reused
ambient credentials. Each instance keeps its own snapshots, runs and progress.
The live panel waits for its opening tool's selection and uses it for frames
and Home; a host that does not deliver tool input/result leaves the panel
waiting, rather than guessing another target. This selects an installed daemon;
it never changes a daemon's phone configuration or bypasses handoff/privacy/owner gates.

A name with a slash, `instance:"macmini/i13"`, is a phone on another computer the
user added with `iphone-use hosts add`; `phone_instances` lists these too.
`host_unreachable` means nothing was sent: that computer is asleep, off, or not
reachable from this network. `host_not_paired` or a 401 needs a new invite from
the user (`iphone-use hosts invite` there). Recovery commands (`doctor`,
`setup`, `upgrade`) for such a phone run on that computer, never here, and a
path a tool returns from its daemon is a path there.


All observing batches retain the privacy generation from request entry. A private
on/off transition cancels that observation and later steps; queued response
bodies withhold screen observations and wait verdicts while preserving known action delivery receipts.
`phone_reconnect(wait_secs=N)` bounds each status read by the remaining wait
budget and returns `stopped` for recorded phone exit, parking or human handoff.
Only the initial reconnect request can start recovery; waiting never sends a
second reconnect.

### Complete selected AX values

`POST /agent/value` (MCP `phone_read_value`) reads one current AX value selected
by `element` + `snapshot` from `phone_elements`, or exactly one `identifier` or
exact `label`, optionally `kind`. Do not combine the two target modes. Indexed
reads require a remembered token, an unchanged complete current tree, and one
live candidate at the selected row’s bounds. This also selects duplicate or
unlabeled fields without a unique identifier. Missing/stale tokens, incomplete
queries, ambiguous bounds or secure fields refuse without reading a value.
Refresh `phone_elements` after a stale result. It never taps,
focuses, unlocks, or takes a control lease. Ambiguous selectors refuse. Secure
fields require a person; an older Runner without `ipu:valueRead` refuses rather
than passing off a snapshot preview as full text.

`max_utf16` is 1–65536 (default 8192). The reply carries `source`, `complete`,
`truncated`, `utf16_length`, `returned_utf16_length` and `limit_utf16`. Clipping
preserves surrogate pairs. Complete means this API did not clip the AX attribute;
it does not prove that an app exposes its entire document. Owner changes, lease
expiry, privacy changes or a control transition withhold an in-flight or queued
value. Same-owner renewal and cleanup of an already expired owner preserve fresh
permitted reads. Plan a fresh read only after checking current status.

The Native complete-value route is explicitly opted into with `complete=1`;
existing attribute/value snapshot reads and POST value writes keep their contracts.


From v0.27.21, `full_value_unavailable` retains its existing 501 status and adds
`reason` so a selected-element failure does not imply that the Runner needs an
upgrade. It never carries a value or promotes a snapshot preview.

| Reason | What this read established |
| --- | --- |
| `runner_capability_missing` | The selected Runner did not advertise `ipu:valueRead`. |
| `ax_attribute_unavailable` | This request did not return the selected full AX attribute. Its value remains unknown. |
| `ax_value_not_scalar` | The returned AX attribute is outside this API's scalar contract. |
| `ax_bridge_unavailable` | The Native AX bridge could not service this request. |
| `ax_read_failed` | The Native AX read failed for this request. |
| `runner_endpoint_unavailable` | The Runner refused the complete-value endpoint without a recognized Native diagnosis. |
| `invalid_contract` | The returned payload failed completeness validation. |

Only a successful, validated complete-value contract can report a complete null
or empty value. An unavailable attribute is evidence of neither.

## Action evidence and recovery

Input and batch responses add `action_evidence` without changing `ok`, `outcome`,
`batch_outcome` or `retry_safe`. `delivery.status` is `not_sent`, `delivered`,
`partial`, `uncertain` or `unavailable`. `postcondition.status` separately says
`verified`, `unverified` or `unavailable`. A native acknowledgement is delivery
only. A readable `set_value` match verifies the element value; it does not prove
that the application saved or submitted it. Secure fields stay unverified. A
successful terminal `wait_for` verifies its UI expectation only. The existing
`alert` block accompanies observed actions; no alert block does not prove that
no alert exists.

Errors also carry `recovery.action`: `next_step` is a fixed strategy,
`retry_allowed` is permission to reassess a retry only when the whole request was certainly
not delivered. Partial batches and uncertain writes require reading the live
state and deciding where to resume. Never branch on `hint` wording.

### Waiting for a delayed loader

Add `absent_after_present:true` inside a `wait_for` expectation when a negative
target must first appear before its absence can count:

```json
{"kind":"wait_for","expect":{"absent":[{"label":"Loading"}],"absent_after_present":true},"timeout_ms":10000}
```

Every absent selector needs its own positive observation in this wait; this
also works with `ocr_absent`. Unknown/partial reads never prove disappearance.
A loader that never appears times out. Omit the option for an ordinary absence
check. This option requires a nonzero timeout and at least one negative target.

### Reading one element's subtree

`POST /agent/subtree` (`phone_subtree`) accepts `snapshot`, `element`,
`max_depth` (default 8, range 1–64) and `max_nodes` (default 500, range 1–5000).
The daemon resolves a unique semantic target, then requests only that native
AX element's subtree. Locator resolution may still read the application tree.
The reply includes `rows`, `coverage`, `complete` and `partial`; a capped read
must not be used as proof of absence. Older runners return
`subtree_not_supported`; no global source read is silently substituted.

These rows have **local, read-only positions**, not action refs. The reply
carries no actionable snapshot token. Use a unique locator or get new full
`phone_elements` refs before input. Other regions' snapshot refs are unchanged.

### Native action checks

The updated runner samples only the target element's frame before element
clicks, text edits and adjustments. Disabled targets, positively noneditable
editors, unavailable frames and frames that keep moving refuse before input.
Missing enabled/editable metadata stays unknown, not false. The bounded frame
samples run on the phone, not as repeated whole-screen network reads. These
checks require updating the runner; a daemon-only update cannot add them to an
older runner. Coordinate-only actions cannot prove a semantic target's enabled
or editable state.

### Watching and inspecting a run

The control panel shows nonsensitive named element targets in green: a ripple and, when available,
an outline. Element geometry is a snapshot's rectangle centre, not proof of the
actual dispatched hit point. Runner-point targets are drawn only with a known
runner viewport. Unresolved, stale and historical targets are not animated. Activity history never contains point/rect geometry. The panel explicitly requests live=true; only the latest eligible target is exposed as live_target, bound to the active owner/privacy/lifecycle scope and erased after 1.5 seconds. Private mode and ownership changes clear it; live responses use no-store and a publication scope fence. Each live target carries ttl_ms remaining at response construction; the panel subtracts the request duration using its own monotonic clock and never compares sender/browser wall clocks. Arbitrary coordinate taps, keypad keys and input fields have no geometry even in live feedback.

`POST /agent/run {"action":"start","run_id":"task-1","trace":true}`
(or `phone_run_start(trace=true)`) opts into a redacted action timeline. This
`trace` option is independent of `complete_trace`, which counts model turns.
End with the usual run end. Lease release, expiry/reclaim or takeover ends the prior owner's active trace while preserving export; start a fresh run ID to trace again. Read it with
`GET /agent/trace?run_id=task-1` (`phone_run_trace`), or add `format=jsonl` for
newline-delimited JSON export. Export requires the same authenticated owner.

The timeline stores action kinds, bounded numerical target metadata, delivery,
verification and counts. It does not store typed values, labels, URLs,
screenshots or arbitrary runner messages. Private/revoked requests add no event.
It is bounded memory (16 runs, 200 events/run), reports dropped events and is
lost on restart or eviction. It supports reviewing what happened, not automatic
replay of mutations. Tracing is off by default.

Automatic vault selection keeps all entries matching the app by iOS URI,
web host or display name. Ranking and the presence of a username affect only
candidate order. Without an explicit item or a username that leaves exactly
one candidate, multiple matches return `ambiguous_vault_entry` before retrieving
or filling credentials. An explicit item must still match the app on screen.

`not_a_login_form` includes `reason`, `secure_fields`, and up to sixteen
`password_fields` records (row index, kind, bounds, visibility, new-password
marker). These diagnostics identify what blocked autofill without returning
field labels or values. Off-screen password fields still count, so a password
change cannot be mistaken for an existing-account login.

### External WDA on iOS 15 and 16

If CoreDevice cannot list apps on an older phone, set `IPHONE_USE_LAUNCH_PREFLIGHT=0` (or `off`) **on the daemon** and restart that daemon. Only an explicitly targeted physical phone with an unmanaged runner accepts this setting. For an explicit `launch_app` bundle on that target, installation is unchecked and the runner decides the result. Use only bundle IDs you have verified. Name lookup, simulator checks, managed runners and `GET /agent/apps` are unchanged. Unset the variable to restore preflight.

### Launch recovery for managed physical devices

A cold launch lookup reads the app inventory without requesting device details. A completed transient lookup failure gets one refresh inside the original six-second limit. No launch is sent on unresolved inventory. The preflight does not use Spotlight.

For an authorized launch on a configured managed physical phone, if the runner is reachable but its action probe failed, the daemon can use CoreDevice after a fresh unlocked-state check. It selects a single route before dispatch, never automatically resends an uncertain launch and does not infer foreground success from process creation. Verify the foreground separately. If a full-screen app also blocks the lock-state check, leave it manually before retrying.

### Reading slow screens and overlays in 0.32.1

After a source deadline the next 30 seconds of automatic, non-delta reads check whether the runner is busy. A busy runner receives no further tree request. Otherwise a single bounded read uses depth 8 and at most 500 nodes. A response with `read_reason=recent_source_timeout` is partial and has no actionable indexes. Wait for a complete read before sending indexed input. For a canvas, use `phone_ocr` when permitted.

A 409 `foreground_unproven` includes `foreground_check` and `runner_error`. The check distinguishes missing screen geometry, insufficient votes, incomplete hosted-view proof and process mismatch. Dismiss the overlay before retrying input. No action is inferred from a read refusal.

Rebuild the device runner to pick up the landscape fix. When the application frame exactly transposes the landscape viewport, the runner adjusts only the root bounds. A small incomplete tree may receive one independent snapshot in the proven foreground app. Only a complete snapshot can establish uniqueness.

### Observation and handoff

Start a separate MCP process with `IPHONE_USE_OBSERVER=1` for status, screen, elements, screenshot and OCR reads without automatic reconnect or prewarm. Other tool calls return `observer_not_controller`. Normal authentication and screen privacy still apply.

From a regular session, call `phone_request_control(action="request")` when another session owns the phone. The current owner can read `phone_status.control_request` and call the same tool with `action="yield"` or `"decline"` and the exact `request_id`. The requester can cancel with that ID. Requests expire after 60 seconds. Confirm ownership and read a fresh snapshot before driving.

For slow screens try `phone_elements(read_mode="bounded")`. The `phone_reconnect(wait_secs=...)` budget includes the transition request. On an unconfirmed transition poll `phone_status` and wait for `drivable=true` before input. Do not repeat the transition blindly.


## Examples for interactive sessions

Set `IPHONE_USE_MCP_TOOLS=drive` for 20 interactive tools. The default still
publishes every tool. Clients that send an MCP progress token receive stage
notifications during a reconnect. To watch an existing startup without
requesting one, use `phone_status(wait_secs=60, fields=["drivable","setup_phase"])`.
It returns the selected fields and a separate `wait` summary. The wait never
triggers prewarming, even when prewarming is enabled. A 401, 403 or 429 stops
the wait with outcome `refused` instead of polling a rejected request. `wait.observed_phases[].at_ms` is the first
poll that observed each stage, measured from the start of the transition, and
`ms` is how long it lasted until the next observed stage. A tool that brings a
released phone back by itself names the same stages in its note.
Short stages can fall between samples. `elapsed_ms` includes the mode request.

A full unfiltered `phone_elements(ocr="auto")` or `ocr="force"` may use one
independent Vision read after an AX timeout, source failure or unproven
hit majority. A fallback reports `source="vision"`, `ax_error`, `complete=false`,
an empty `elements` list and `ocr.rows`. It grants no AX targeting privileges.
If capture is unavailable, retain the original error. Filtered reads,
authentication prompts, privacy holds and handoff do not opt into fallback.

Manual upgrades of a parked, previously configured runner queue a cache
check using the existing prebuild command. Set `AUTO_UPDATE_PREBUILD=0` or use
`--no-setup` to skip this manual check. No device is launched. Busy hosts and
active setup sessions defer building to the next connect.

## Core actions

| What | HTTP `/agent/input` `type` | MCP | Flow / batch step `kind` |
|---|---|---|---|
| Find an app's bundle id | `GET /agent/apps?query=微信` | `phone_apps` | — |
| Open an app | `launch_app` `bundle` (or `name` for built-ins, or `app`: any app's exact name, or a loose name matching exactly one installed app — `resolved` says which; refused with candidates if ambiguous) | `phone_run_steps` step | `launch_app` (`bundle` or `app`) |
| Read home pages, Dock and folders | `GET /agent/home-layout?page=0` (omit page for all) | `phone_home_layout` (`page?`) | — |
| Read this client's task timing | `GET /agent/metrics?owner=<current-owner>` | `phone_metrics` (`limit?`) | — |
| Read the screen | `GET /agent/elements` | `phone_elements` | `wait_for` (`application`, `present`, `absent`; on canvas/game screens `ocr_present` / `ocr_absent`, up to 60 s) |
| Tap an element | `tap` + `element` + `snapshot` | `phone_tap_element` | `tap_locator` (durable) |
| Tap a unique label | `tap` + `label` | `phone_tap_label` | `tap_label` |
| Tap by locator | `tap_locator` + `locator` | `phone_run_steps` step | `tap_locator` |
| Tap a point | `tap` + `x`,`y` | `phone_tap` | `tap` |
| Type | `text` (up to 20000 scalars; optional `submit` presses Return only after a verified readback; optional `budget_ms` 6000..15000 requires `inputContinuation`; use a returned `continue_token` alone, once; uncertain delivery requires inspecting the original field, never replaying the whole text) | `phone_type` | `type` (`input` names a runtime value) |
| Key | `key` `return`… | `phone_key` | `key` |
| Home / Spotlight / Lock / Photos capture / physical volume | `shortcut` (`home`, `spotlight`, `lock`, `save_screenshot`, `volume_up`, `volume_down`) | `phone_shortcut` | `shortcut` |
| Scroll | `scroll` `dy` (80 ≈ 15% of a screen, 400 ≈ 75%) | `phone_scroll` (`x`, `y`, `dx`, `dy` required) | `scroll` (`x`, `y`, `dx`, `dy` required in MCP batches) |
| System alert | `alert` `button` / `action` | `phone_run_steps` step | `alert` |
| App asks you to log in | `POST /agent/login` (`iphone-use auth login --bwu`) | `phone_login` | — |
| Switch / slider | `perform` `toggle` / `adjust` | `phone_run_steps` `perform` step (element + snapshot) | — |

`save_screenshot` requests a new image in Photos; its acknowledgement is not independent save verification. Complete an existing system preview without taking another capture.

Volume shortcuts require a physical device and an explicitly capable Runner. Acknowledgement confirms a button request, not the audible volume level. Never repeat an uncertain volume action.

For a drag that needs an edge hover, a `drag` step can use
`points: [{x, y, dwell_ms}, …]` instead of `x1/y1/x2/y2`. Use 2–16 points from
the current screen. The same finger stays down through each dwell;
`duration_ms` is travel time per segment and total hold/travel/dwell <= 10s.
Flow drafts retain the full path. Verify the end screen before the next action.

All actions, including swipe, drag, picker, set_value and the scroll variants,
are listed in the reference: *Actions catalogue*.

HTTP `/agent/input` supplies defaults for omitted scroll anchors and `dx`.
MCP `phone_scroll` and `phone_run_steps` scroll steps require all four fields.
Choose normalized `x`/`y` inside the intended scroll area on the current screen.
For a center anchor verified from that screen, the MCP batch shape is:

```json
{"steps":[{"kind":"scroll","x":0.5,"y":0.5,"dx":0.0,"dy":80.0}]}
```

```bash
curl -s -H "$AUTH" -H "$MUTATION" -H "$OWNER" -X POST "$HOST/agent/input" \
  -d '{"type":"launch_app","bundle":"com.apple.Health"}'        # response may carry `registry`
curl -s -m 40 -H "$AUTH" "$HOST/agent/elements"                  # give it ≥40s
curl -s -H "$AUTH" -H "$MUTATION" -H "$OWNER" -X POST "$HOST/agent/input?return=delta" \
  -d '{"type":"tap","element":3,"snapshot":"<from that read>"}'
curl -s -H "$AUTH" -H "$MUTATION" -H "$OWNER" -X POST "$HOST/agent/actions" -d '{"steps":[
  {"kind":"action","action":{"type":"tap_locator","locator":{"label":"资料","kind":"Button"}}},
  {"kind":"wait_for","expect":{"present":[{"label":"导出所有健康数据"}]},"timeout_ms":8000}]}'
```

### Don't → do instead

| Don't | Do instead |
|---|---|
| Tap coordinates guessed from a screenshot | Read `phone_elements`, tap by element + snapshot or by label |
| Take a screenshot after every step | `observe:true` / `?return=delta` returns the change |
| One tap per call when the next steps are visible | One `phone_run_steps` / `/agent/actions` batch with `wait_for` |
| `sleep` a fixed number of seconds | `wait_for` with `present` / `absent` / `application` (`ocr_present` when the screen is a canvas) |
| Type a password with `phone_type` | It is refused (`secure_field_use_set_value`). MCP: use `phone_login` for an existing account; for signup/change-password, use `phone_hold(secs=120, private=true)` and let the user enter it. Wait for explicit user confirmation, then clear the hold with `phone_hold(secs=0)` before resuming screen reads. Timer expiry is not confirmation; renew the private hold without reading if entry is still in progress. The `phone_run_steps` `set_value` step refuses password fields (`secure_field_use_phone_login`). Do not tap passwords out on the keyboard |
| Search in the system file picker (Files / document picker) | Its search field takes focus in another process, so typing is refused (`no_focused_field`); open folders with element taps instead |
| Several phone tools in parallel in one turn | One action at a time per phone: parallel calls run in no fixed order and their `observe` results overlap; put several actions in one batch |
| A `wait_for` longer than 30 s or a `pause` longer than 3 s | Both are refused before anything is sent. `wait_for` `timeout_ms` is at most 30000 (60000 for `ocr_*`); `pause` / `after_ms` at most 3000; all waits in one batch add up to at most 60000. Split a longer wait into several batches |
| Tap a system alert's button | The `alert` action (`button` or `action`) |
| Tap a switch or slider | `perform` `toggle` / `adjust` |
| Resend after `outcome_unknown` or `retry_safe:false` | Read the screen first; the phone may already have acted |
| Repeat an action that came back `no_progress` | Re-read the screen, then a different control or a `wait_for` |
| Reconnect to check health | `phone_status`; reconnect only when the task needs the phone |
| Type without checking focus | Confirm the foreground app and focused field, then type |
| Repeat a label that was not found | Use the `did you mean` label the error offers, or re-read |

Task metrics: `iphone-use metrics` / `GET /agent/metrics` count HTTP calls, not
model turns. To count one task exactly, wrap it in `phone_run_start` /
`phone_run_end` (HTTP: `POST /agent/run`). `GET /agent/elements?scope=app`
(or `interactive`, `focused`, `changed&since=…`) returns a smaller view of the
same read; `?image=auto` adds a screenshot only when the tree is unusable.
MCP screen text includes at most 200 rows and 32 KiB of row text. When it
reports omitted rows, narrow `phone_elements` with `query`/`limit`; an omitted
target is not proven absent and a truncated list is not proven complete.
Use the displayed `#N` with its snapshot: it is the original full-tree index.
To inspect off-screen/not-drawn rows beyond the five-label summary, call
`phone_elements` with `include_hidden: true` (combine with `query`/`limit`
to stay within the text budget). These rows are marked `hidden`; scroll them
into view and read again before acting.
→ reference: *Task metrics, runs and advice*

Home-screen organization: use `phone_home_layout` before opening folders or
swiping through pages. It reads persisted pages, Dock, folder contents and widget
stacks without moving any icon. Page/row/col indexes are zero-based. Pages include hidden/Focus-filtered pages,
so page indexes are not the visible page-control numbers. Positions
are derived from icon order and grid metrics; unknown sizes make positions null
and `positions_complete:false`. They are not pixel coordinates or permission to
restore a layout. Re-read after a drop, then use live elements for gestures.

## A flow is just these steps saved

```json
{
  "version": 1,
  "name": "New note",
  "app": "com.apple.mobilenotes",
  "risk": "navigation",
  "locale": "zh-CN",
  "inputs": { "body": { "type": "string", "description": "note text" } },
  "steps": [
    { "kind": "launch_app", "bundle": "com.apple.mobilenotes" },
    { "kind": "wait_for", "expect": { "application": "备忘录" }, "timeout_ms": 15000 },
    { "kind": "tap_locator", "locator": { "label": "新建备忘录", "kind": "Button" } },
    { "kind": "type", "input": "body" }
  ]
}
```

The full field list, compat values, and publish and report steps are in
reference: *Flows*.

### Multi-finger hold and recoverable observations

For a simultaneous hold use `phone_run_steps` with
`{"kind":"multi_longpress","points":[{"x":0.3,"y":0.5},{"x":0.5,"y":0.5},{"x":0.7,"y":0.5}],"duration_ms":1500}`.
The 2–5 distinct normalized points determine the finger count. Duration is
1–10000 ms (default 1000). HTTP action bodies use `type:"multi_longpress"`;
saved flows use `kind`. Never send `fingers:3` with ordinary `longpress`.
App-specific gesture recognition requires real-device verification.

To zoom a photo cropper or map, pinch: `{"kind":"pinch","x":0.5,"y":0.5,"scale":0.7}`
(scale <1 zooms out, >1 zooms in; 0.2–5; optional `angle`, `spread`, `duration_ms`
100–2000). Repeat the step for more zoom. HTTP uses `type:"pinch"`.

Jev retries only one observation on HTTP 504 `runner_source_timeout`, after
the server's 1–60 second `retry_after_secs`. It never replays the preceding
action. If post-action observation recovery fails, inspect `status:"blocked"`,
`history`, and `last_successful_action`, then read before acting again.
