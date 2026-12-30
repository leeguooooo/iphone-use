# iphone-use — full guide

The README is the short version; this is everything else.

## How it works

```text
Browser <── GET /agent/mjpeg ── iphone-use daemon ── 127.0.0.1:9100 ──┐
Browser ── POST /control ─────> iphone-use daemon ── 127.0.0.1:8100 ──┤ device runner on iPhone
Agent   ── /agent/* ──────────> iphone-use daemon ── 127.0.0.1:8100 ──┘
```

- `iphone-use setup` (entry point `scripts/setup-runner.sh`, engine `iphone-use setup-native`
  in `crates/server/src/setup`) builds and signs the iphone-use **device runner**
  (`runner/IPhoneUseRunner`, an XCTest UI-test bundle that replaced WebDriverAgent and
  speaks the same HTTP API), starts it on the phone, and pins two loopback relays
  (`iphone-use relay`, over macOS's own usbmuxd): `8100` for control, `9100` for the MJPEG screen.
  The daemon only ever talks to localhost, so a background process never holds the
  phone's changing IP. USB is preferred when the phone is plugged in. Off the cable, setup,
  relaunch and the same relays reach the phone through CoreDevice's encrypted Wi-Fi tunnel
  with no flag (`IPU_RUNNER_TRANSPORT=auto`, the default; `IPU_RUNNER_TRANSPORT=usb` requires the cable;
  see *Wi-Fi* below). An iOS 15/16 phone has no such tunnel: `auto` starts its runner over
  lockdown's TLS session on Wi-Fi instead, and driving it off the cable goes over a LAN
  relay that setup turns on by default once the runner proves it enforces request signing
  (see the iOS 15/16 section). Otherwise a plain LAN `socat` relay to the phone's address
  (`IPU_RUNNER_ALLOW_LAN=1`, also what a runner older than request signing needs) is only an
  explicit last resort: it is unencrypted, so it is unsafe on an untrusted network.
- The browser gets the live picture from `/agent/mjpeg` (PNG stills as fallback) and
  sends input through `POST /control`, which answers success or failure for every
  command instead of accepting it blindly over a possibly dead channel.
- Agents read the accessibility tree as text (`/agent/elements`), screenshots as PNG,
  and act through `/agent/input` or a guarded multi-step batch (`/agent/actions`).
- The daemon owns the runner lifecycle: it releases the phone after idle time, rebuilds
  the runner with backoff, and reports every state in `/agent/status`.
- Before v0.20 the runner's settings, status fields and files were named after
  WebDriverAgent (`WDA_*`, `IPHONE_USE_WDA_*`, `wda`, `wda_actionable`,
  `com.leeguoo.iphone-use.wda`). Those names are still read, and the installer moves an
  existing setup to the current ones (`IPU_RUNNER_*`, `IPHONE_USE_RUNNER_*`, `runner`,
  `runner_actionable`, `com.leeguoo.iphone-use.runner`); the phone gets the runner under
  `com.leeguoo.iphone-use.runner.<team>` and the old app is removed.

Design, lifecycle, failure states, and security boundaries:
**[`docs/direct-device-architecture.html`](direct-device-architecture.html)**.

### Giving the phone back

Hold both volume keys to end iOS UI automation. The managed runner parks until
an explicit agent/web request; background schedules and prewarming do not resume
it. `iphone-use pause` also persists human handoff: use `iphone-use resume` or
the web panel's agent mode to resume. Cancelling the automation passcode prompt
also persists human handoff. A failed resume keeps that refusal active.

An optional notification provides an explicit **End control** action. Startup
uses existing notification authorization without showing a permission prompt.
For an explicit permission setup run set `IPU_RUNNER_EXIT_NOTICE=1`; `0` disables
the notice. A denied permission leaves volume-key and pause exit available.
Tapping the notification body does not end control. Simulator runs omit it.

Notification setup is explicit: `IPU_RUNNER_EXIT_NOTICE=1 iphone-use setup`
requests permission on this instance's Runner. Use `0` to disable the notice or
`auto` to return to using existing permission without a prompt. The managed
supervisor remembers this choice and forwards it through both Xcode and the
iOS 15/16 launcher. Other instances keep their own choice.


## Quick start

### Requirements

- macOS 15 or later, with **full Xcode.app** (Command Line Tools alone are not enough).
  Sign in under Xcode → Settings → Accounts and pick a development team; a free
  Personal Team works, but its runner profile needs periodic renewal. An App Store
  Connect API key (`IPU_RUNNER_ASC_KEY_PATH`, `IPU_RUNNER_ASC_KEY_ID`, `IPU_RUNNER_ASC_ISSUER_ID`) signs
  without an Xcode account.
- An iPhone with **Developer Mode** on, paired with and trusted by the Mac over USB.
- The phone **unlocked and awake** while the runner is built, launched, and used. It
  cannot get past Face ID or the passcode.
- No Homebrew packages: the USB relay is built into the app (`iphone-use relay`). A
  Homebrew `iproxy` is used only if the app binary predates it. Over USB, setup reads
  the phone's name, iOS version, developer-image state and runner readiness straight
  from the phone (`iphone-use device info|ddi|runner-status`, JSON) instead of
  `devicectl`; only the lock check and Wi-Fi-only phones still go through `devicectl`.
- A Rust toolchain only if you build from source.

If setup reports `No Accounts` even though Xcode lists your Apple ID, open the
runner project printed in the error (normally
`~/.iphone-use/runner/IPhoneUseRunner/IPhoneUseRunner.xcodeproj`). Select the
`IPhoneUseRunner` scheme and your iPhone, then choose **Product → Build For →
Testing** once. Allow keychain access if prompted so Xcode can create the signing
certificate and provisioning profile, then rerun setup.

### Install and connect the first phone

```bash
curl -fsSL https://raw.githubusercontent.com/leeguooooo/iphone-use/main/install.sh | sh
```

The installer fetches the latest GitHub Release, registers a per-user LaunchAgent,
writes the loopback runner endpoints, installs the matching agent skill, lays the
device runner sources down at `~/.iphone-use/runner`, and links the `iphone-use`
command into `~/.local/bin`. On a first install in a terminal it then carries on:

- with an iPhone plugged in, it runs `iphone-use setup` (build, sign, install and launch
  the runner, start the relays) and `iphone-use try` (open Settings, read the screen, go
  Home), so you see an agent drive the phone before the installer exits;
- with Claude Code installed, it registers the MCP server (`claude mcp add-json -s user
  iphone-use …`; undo with `claude mcp remove -s user iphone-use`) — the server reads the
  daemon URL and token from the LaunchAgent, so no secret lands in Claude's config;
- it opens the control page in your browser with a one-time sign-in link and prints a
  QR code the iPhone camera can scan, so nobody copies the password.

`--no-setup` (or `IPHONE_USE_NO_SETUP=1`) skips the phone step; upgrades never run it.
Afterwards:

```bash
iphone-use doctor    # what is missing: Xcode, the Apple ID, USB, Developer Mode, WARP …
iphone-use setup     # build, sign, install, launch the runner, start relays
iphone-use status    # ready for agents? (exit 0 when it is)
iphone-use try       # the harmless first run again
iphone-use login     # a new one-time browser sign-in and phone QR code
```

`iphone-use setup` runs `~/.iphone-use/setup-runner.sh`, which also takes `status`, `pause`,
`resume` and `stop` (`iphone-use setup status`). The control page is
**`http://<mac-lan-ip>:44321/phone`**; **`/setup`** translates `/agent/status` into the
current blocker (USB, trust, developer service, runner, external host) without changing
your VPN or running setup for you.

More than one iPhone paired? Pin the same classic UDID in both places:

```bash
export IPHONE_USE_UDID=00008…
curl -fsSL https://raw.githubusercontent.com/leeguooooo/iphone-use/main/install.sh | sh
IPU_RUNNER_UDID="$IPHONE_USE_UDID" ~/.iphone-use/setup-runner.sh
```

### Hand the phone back to yourself

The runner occupies the phone while it runs. To use the phone by hand, pause it and
resume it before the next agent session:

```bash
~/.iphone-use/setup-runner.sh pause     # disables the launchd job, stops only PID-verified processes
~/.iphone-use/setup-runner.sh resume
```

Simpler still is the **交还 (hand back)** button in the web toolbar, or
`POST /agent/mode {"mode":"human"}`: the daemon stops the runner so the phone belongs to whoever
is holding it, and reports `human_handoff:true`; while that holds, agent input gets
409 `phone_handed_to_human` instead of restarting the runner under your fingers. The same
button then reads **交给 agent** (give to agent); press it, or send `{"mode":"agent"}`, to
put the phone back under remote control.

The daemon also does this on its own: after 5 minutes (doubling, up to an hour, when the phone is wanted back soon after a release) without agent activity or a
live viewer it stops the runner and parks its supervisor, and the phone stays parked
across logouts and reboots. A runner kept up around the clock is relaunched every time
iOS kills it, and each launch asks for the passcode to enable UI automation — so the
phone prompted all day while nobody was using it. The next agent request, or
`POST /agent/mode {"mode":"agent"}`, brings the runner back from its cached product (no
rebuild) — unlock the phone if asked. On `/phone` a parked phone shows **连接手机**
(connect phone); press it with the phone unlocked and awake. `IPHONE_USE_IDLE_RELEASE_SECS` changes the
window; `0` keeps the runner up (v0.6.3–v0.7.3 behaviour). While a session holds the
owner lease the phone is never idle-released; the idle window starts when the lease is
released or expires.

**Phones whose next start needs a person keep their runner.** On a phone with a passcode
every runner launch asks for it on the phone; with nobody there the start ends in
`needs_passcode_on_phone`, and a remote user who let the phone idle could not get it back.
So when `lock_readiness.passcode_protected` is `true` (or setup recorded such a start in
the `relaunch-needs-person` marker of the instance's state directory), idle release
leaves a runner that is **up** running, and `/agent/status` reports
`keep_runner_alive: {"reason":"relaunch_needs_person","because":"passcode","hint":…}`
(`because:"wifi_start_refused"` for the Wi-Fi case below). The trade-off: the phone stays
in automation mode ("Automation Running") between uses. Only the runner process is kept —
the screen is not kept awake while idle (keep-awake still follows use), so Auto-Lock locks
the phone as usual; set Auto-Lock to Never if remote users must find it unlocked. A runner
that is already **down** is still released: stopping the supervisor stops the KeepAlive
relaunches that would each ask for the passcode, which is why idle release exists.
`IPHONE_USE_IDLE_RELEASE=force` turns this exception off and releases idle runners
anyway.

Bringing a parked runner back takes ~5 s with the screen on and 10–25 s once iOS has
turned it off. To hide that wait the daemon **pre-warms**: when an MCP server starts,
when a model reads status through MCP, or when a session takes the owner lease, it
starts the bring-up in the background (`warming:true` in status), so the first action
finds the phone ready. Because every runner launch can ask for the passcode, a
pre-warm only happens for a phone an agent drove within the last hour (a lease is
exempt), never on a locked phone or one whose lock state CoreDevice cannot report,
never against a hand-off, a setup blocker or another session, and at most once per
10 minutes per trigger. `IPHONE_USE_PREWARM=0` turns it off;
`IPHONE_USE_MCP_PREWARM=0` stops one MCP server from asking.

### Upgrade

> v0.9 removed the iPhone Mirroring backend; installs that had
> `IPHONE_USE_BACKEND=mirror` are served over runner after upgrading.

```bash
iphone-use upgrade            # install the latest release (daemon + skill), then refresh other skill copies
iphone-use upgrade --check    # change nothing: "iphone-use 0.6.6 -> 0.6.7" or "... is up to date"
iphone-use upgrade --json     # the same as JSON: name, current, latest, update_available, skills
```

The installer links `~/.local/bin/iphone-use` to the app's executable, so the command is on
PATH once `~/.local/bin` is. `upgrade` runs the same `install.sh` one-liner as installing
(which also refreshes the installer-managed skill), then runs
`claude plugin update iphone-use@leeguooooo-plugins` or `git pull --ff-only` for a plugin
or git-checkout copy of the skill; any other copy is reported as not release-matched, to be
replaced by the installer's. Exit code `0` = upgraded / already current / check ran; `2` = the check or download
failed. A `cargo build` binary is never replaced: `upgrade` prints the install command
instead.

The daemon checks GitHub daily and reports `version` / `latest` / `update_available` in
`/agent/status`; the web client shows a banner. One-shot commands (`iphone-use stop`) print
`iphone-use X is available (you have Y). Upgrade: iphone-use upgrade` on stderr at most
once a day (cached in `${XDG_CACHE_HOME:-~/.cache}/iphone-use/update-check.json`, 2 s
timeout). `CI`, `IPHONE_USE_NO_UPDATE_CHECK` or `USE_NO_UPDATE_CHECK` / `USE_NO_AUTOUPDATE`
turn off both the daily check and the notice. Details of
what the installer verifies are under [Operations → Upgrades](#upgrades).

**Automatic upgrades** are on by default and gated on the phone being idle. The installer
registers a daily job (04:30) that upgrades every daemon on the Mac, the default instance and
each `--instance`, when a newer release exists *and* nobody is using that phone: no
`X-Phone-Owner` lease, no hold, the daemon is not releasing/reconnecting, no live viewer, and no
agent request in the last 15 minutes (`idle_secs` on `/agent/status`; override with
`AUTO_UPDATE_IDLE_SECS`). A connected phone with runner up but nobody driving it counts as idle.
A busy phone is skipped until the next day; each decision is one line in
`~/Library/Logs/iPhoneUse/auto-update.log`.

The upgrade is the release's own `install.sh`, with its SHA-256 checks and rollback, and every
setting in the daemon's plist is carried over. It succeeded when the restarted daemon reports
the new version. The result lands in `~/.iphone-use/auto-update-last.json`, shown as
`auto_update` on `/agent/status`, by `iphone-use doctor` and by `iphone-use upgrade --check`.

```bash
~/.iphone-use/auto-update.sh disable    # off, and it stays off across installs
~/.iphone-use/auto-update.sh enable     # on again
~/.iphone-use/auto-update.sh status     # on or off, what it would do now, the last result
~/.iphone-use/auto-update.sh run --dry-run
```

Installing with `--no-auto-update` (or `IPHONE_USE_AUTO_UPDATE=0`) turns it off the same way.
With `CI`, `IPHONE_USE_NO_UPDATE_CHECK` or `USE_NO_UPDATE_CHECK` / `USE_NO_AUTOUPDATE` set the installer leaves the
job as it is. `run --force` skips the idle gate; `run --reinstall` reinstalls the current release.

## Drive the phone from the browser

`/phone` shows the live screen: as H.264 from `/agent/h264` where the browser has
WebCodecs (the device runner encodes it on the phone and the daemon passes it through;
with WebDriverAgent or an older runner the daemon re-encodes the JPEG frames on the Mac
instead), otherwise as `/agent/mjpeg` (12–40 Mbit/s, LAN only).
`IPHONE_USE_H264_PASSTHROUGH=0` forces the Mac re-encode.

The toolbar's **画面** button cycles 自动 → 性能 → 画质, remembered per browser (the
iOS app has a 性能 / 画质 button); `?mode=performance|quality` on `/agent/h264` and
`/agent/mjpeg` does the same for other clients. 自动 (the default) watches in quality
from this Mac or its LAN and in performance from anywhere else, and steps down to
performance once the browser's decoder keeps falling behind:

| Mode | Picture | Still screen | Scrolling |
|---|---|---|---|
| 性能 performance | half size, up to 30 fps | ~0.04 Mbit/s | ~1.5 Mbit/s |
| 画质 quality | native size (1320×2868 on a 17 Pro Max), ~50 fps | ~0.1 Mbit/s | ~6 Mbit/s |

An unchanged screen is not re-encoded: the runner sends a one-second heartbeat instead,
and keyframes only when a viewer joins or asks (`POST /agent/h264/keyframe`, which the
page sends when its decoder falls behind). One upstream serves every viewer, in quality
while any quality viewer watches. It turns your clicks, drags, long-presses,
scrolls, and typing (Unicode included) into acknowledged `POST /control` commands with a
bounded `ttl_ms`. Nothing steals Mac focus. The **Controls** panel shows the accessibility
tree so you can tap by exact label instead of by pixel.

With a mouse: click taps, drag swipes, hold long-presses (hold then drag drags),
right-click long-presses, and the wheel or trackpad scrolls. After a click on the
screen the keyboard types into the phone (input methods compose in the browser as
usual; ⌘V pastes, Esc gives the keyboard back); `?` lists every shortcut. A tab
in the background, or a window covered by another, pauses the picture and input for up
to 45 seconds and resumes on the next frame; after that it disconnects so it cannot
keep the phone from being released.

The **流程** (flow) panel records what you do into a replayable flow file:

- Only acknowledged actions are recorded. Exact accessibility labels are preferred;
  coordinate gestures are marked fragile.
- Typed text becomes a named runtime input; the literal value is discarded and never
  written to the downloaded JSON.
- After each action the recorder diffs the element tree and, when a new unique
  identifier or a foreground-app change is provable, inserts a reviewable `wait_for`
  checkpoint; otherwise a short visible pause remains. It never copies arbitrary labels
  or values into a checkpoint, because they may be private.
- Review, reorder, delete, fill inputs, then download valid flow v1 JSON or run it once.
  A recording with unpersisted actions is labelled an incomplete draft and cannot run.
  Running requires every input filled and an explicit "no irreversible actions" check.
- **打开脚本** reopens a saved flow after strict client-side validation (same limits as
  the CLI; literal typed text is rejected in favour of named inputs).

What you record here is what the [registry](#flows-and-the-official-flow-registry)
distributes.

## Drive the phone from the native iOS app

`apps/ios` is a native SwiftUI app (minimum deployment target iOS 15). Connect by scanning: on the Mac, open the
iphone-use page and press **Scan** in the toolbar, then scan the QR code with the app (or the
iPhone's own camera, which can also open plain browser control). The code works once, within
5 minutes, and the app keeps a device token that renews its session; changing the control
password revokes every paired phone. Typing the address and password still works. It plays the H.264 feed with the system's hardware decoder and sends taps, long
presses, swipes, drags, text and Home to `POST /control`, the same contract as the web
page. The phone being controlled must stay unlocked: iOS does not let automation type the
lock-screen passcode, so when it is locked the app says so within seconds and connects as
soon as it is unlocked. On screens an app hides from capture (payment and banking apps),
the app shows the daemon's wireframe of the accessibility tree instead of a white picture.
### Install the app

The app is not in the App Store. Build and install it with your own signing team, the one
`iphone-use setup` already uses for the device runner:

```bash
iphone-use setup-app            # add --instance <name> for a second phone
```

It downloads this release's app sources (`iphone-use-app.tar.gz`, SHA-256 verified), builds
with your team and installs the result on the phone with `devicectl`. Which app you get
depends on the team:

- **Paid developer team: the full app, with local control.** A packet-tunnel extension in
  the app starts the device runner on the phone itself, so the phone serves taps, typing,
  screen reads and the agent API with no Mac at run time (iOS 17.4 or later). The first
  pairing still needs the USB cable once: `setup-app` makes it and hands it to the app.
  Then, on the phone, open Phone Use › Settings › 本机控制 › 启用本机控制 and allow the VPN
  configuration. While local control runs it holds the phone's automation session, and the
  Mac's runner cannot start (it waits). To drive the phone from the Mac again, stop local
  control in the app (本机控制 › 停止本机控制), then run `iphone-use setup resume`;
  `iphone-use setup pause` stops the Mac's runner so local control can start.
- **Free Apple ID: the remote app.** iOS does not let a free team sign network extensions,
  so the app drives phones that a Mac serves (the QR pairing above). `--remote-only` builds
  this one on a paid team too.

`--no-install` only builds; `--no-pair` skips the USB pairing. From a checkout,
`IPHONE_USE_APP_SRC=$PWD iphone-use setup-app` builds the checkout's sources (it needs
`xcodegen`, `scripts/build-browser-session.sh device`, `scripts/build-tailcat.sh device` (Go) and the launcher library built by
`experiments/phone-self-host/launcher/build.sh`; see `apps/ios/README.md`).

## Control from anywhere (Tailscale / Cloudflare Tunnel)

The daemon listens on this Mac. To control the phone from another network (cellular,
office, a hotel), let the daemon run a tunnel for you. All three ways keep working across
reinstalls and upgrades, and none opens the phone to anyone without the daemon's password
or a pairing.

**Scan and go** (the Phone Use Remote app; no account, no VPN app):

```bash
iphone-use remote tailcat on
```

Then scan the QR code as usual (**Scan** on the web page, or `iphone-use remote pair` for
a phone in another network). The app uses the LAN when the Mac answers there and
the tunnel everywhere else, and changes over by itself. A phone paired before learns the
tunnel the next time it signs in on the Mac's network; no new scan.

It is built on [Tailcat](https://github.com/tailscale/tailcat), Tailscale's encrypted data
plane without the account. The two connect directly where the networks allow it, else
through Tailscale's public relays, which see only encrypted data, are rate-limited and come
with no guarantee. To use a relay of your own, save its DERP region as JSON in
`~/.iphone-use/remote/tailcat-region.json`. The Mac lets in only phones it paired with. A
new phone reaches nothing but the pairing page, and only while a QR code is valid. `off`
keeps the phones for the next `on`; `reset` forgets them and gives the Mac a new address.
Browsers and agents cannot use this way in; for them turn on one of the next two.

**Tailscale** (recommended: private, end-to-end encrypted, full video):

```bash
iphone-use remote tailscale on        # first time: open the sign-in link it prints
```

iphone-use joins your tailnet as its own device, `iphone-use` (`iphone-use-<instance>`
for a second phone), the way Rex does: a bundled helper (`iphone-use-tailnet`, built on
Tailscale's `tsnet`) runs next to the daemon, so the Tailscale app on this Mac is not
needed. From any device signed in to your Tailscale, open
`https://iphone-use.<tailnet>.ts.net` in a browser or the Phone Use Remote app, or
`http://<tailnet IP>:44321`. Only devices of the Tailscale account that owns the node
get through; `--allow-tailnet-members` lets the rest of the tailnet in (they still need
the password). Other options: `--hostname NAME`, `--auth-key-file FILE` (enrol with a
one-time key instead of the link; never on the command line), `--control-url URL`
(Headscale). `off` stops serving and keeps the login, `login` prints a fresh link,
`logout` signs the node out, `rename NAME` renames it.

The HTTPS address needs **HTTPS certificates** turned on for the tailnet (Tailscale admin
console › DNS); without it only the plain address works, and the browser falls back to
MJPEG there because WebCodecs needs a secure page.

**Cloudflare Tunnel** (no Tailscale on the other device; needs `brew install cloudflared`):

```bash
iphone-use remote cloudflare on                     # quick tunnel, no account
iphone-use remote cloudflare on --token-file token.txt --url https://phone.example.com
```

Without a token it opens a quick tunnel: a random `https://….trycloudflare.com`
address that changes whenever the daemon restarts. Cloudflare holds streamed responses
on quick tunnels until they end, so the live view there is a series of stills (about 2
per second) and taps, typing and agents work as usual. For live video use a named tunnel:
create one in Cloudflare Zero Trust › Networks › Tunnels, route a public hostname to
`http://localhost:44321`, save its token in a file and pass both. Put Cloudflare Access in
front of a named tunnel's hostname only for browser use: the app and agents cannot pass
an Access login.

Then:

- `iphone-use remote status` shows what is on and the addresses (`--json` for scripts);
  `/agent/status` carries the same as `remote`.
- `iphone-use remote pair` prints a one-time QR code and link for each way that is on: scan
  it with the phone or computer you will control from. The **Scan** button on the web
  page lists the remote address first as well.
- Agents on another computer: see [below](#let-agents-drive-phones-on-another-computer), or set
  `IPHONE_USE_URL=<address>
  IPHONE_USE_TOKEN=<daemon password or agent token>`.
- Remote access is refused while the daemon has no password. The helpers' logs are in
  `~/.iphone-use/remote/` (`tailcat.log`, `tailnet.log`, `cloudflared.log`); the Tailscale helper
  does not upload logs to Tailscale.

## Let agents drive phones on another computer

An agent on one computer can use the phones connected to another, by name. On the Mac with
the phones:

```bash
iphone-use hosts invite               # prints one command to run on the other computer
```

On the computer with the agent, run what it printed within 10 minutes:

```bash
iphone-use hosts add iuhosts1_… --as macmini
iphone-use hosts check                # which phones answer, and through which address
```

Or do both from the agent's computer when it can ssh there: `iphone-use hosts add --ssh leo@macmini.local`.

`phone_instances` then lists those phones as `macmini/default`, `macmini/i13`, and every
`phone_*` tool takes that name: `phone_status({"instance":"macmini/i13"})`. No MCP
configuration changes and no restart. For `iphone-use-mcp flow` and `test`, set
`IPHONE_USE_INSTANCE=macmini/i13`.

- **Addresses.** The invite carries every address that daemon has: LAN, Tailscale, Cloudflare
  named tunnel, relay. The LAN is used when it answers, the relay last, and another one is
  taken when an address stops answering. For use outside the LAN, turn on one of the options above *before* making the
  invite; an address added later needs a new invite. The other computer must run a daemon that
  listens beyond 127.0.0.1 or has remote access on.
- **Access.** Each computer gets a credential of its own, never the password. It allows
  everything an agent can do with those phones, but cannot create sign-in links or further
  invites. On the Mac with the phones, `iphone-use hosts allowed` lists the computers and
  `iphone-use hosts revoke ID` ends one's access at once; changing the password ends all of
  them. `iphone-use hosts remove macmini` forgets the phones on the agent's side and gives the
  access up; it keeps those it could not tell, for another try (`--force` forgets them anyway).
- **Which phone.** Before the credential is sent, the daemon has to prove it is the one that
  made the invite. A phone that cannot be reached is an error; another one is never used instead.
  Over a plain `http://` LAN address the traffic itself is not encrypted, as with any LAN use of
  the daemon; Tailscale and https addresses are.
- **Older iphone-use there.** One without `hosts invite` can be added by address:
  `iphone-use hosts add --url http://192.168.1.50:44321 --token-file token.txt --as macmini`.

## Sign in to an account (the app finds this Mac without a QR code)

Optional. Sign this Mac in to the same iphone-use account as the Phone Use Remote app, and
the app lists it under your devices and connects without scanning anything. The QR code
pairing keeps working with or without an account.

```bash
iphone-use login --account            # shows a link and a code; confirm them in the browser
iphone-use account                    # who this Mac is signed in as, and its device id
iphone-use logout                     # remove it from your devices and sign out
```

Plain `iphone-use login` still makes the one-time browser link described above; `--account`
(or `--relay <url>`) is what signs in to an account. `--instance NAME` signs in one named
instance. The sign-in is saved in `~/.iphone-use/account.json` (readable only by you) and
the running daemon picks it up within a few seconds. From then on the daemon:

- keeps this Mac in your device list with its name and addresses (LAN, the relay, and
  `IPHONE_USE_PUBLIC_URL` when set), updated every 10 minutes and when they change;
- turns the cloud relay on with the account's relay, unless `IPHONE_USE_RELAY_URL` names
  another one or is `off`. Like every remote access, the relay needs the daemon password;
- lets the app connect with its account sign-in instead of a pairing code, but only an app
  signed in as the same person.

If the account server ends the sign-in (you signed out everywhere, or it expired),
`iphone-use account` says so and the app can no longer connect to this Mac through the
account; run `iphone-use login --account` again.

**Your own server.** The relay tells the daemon which sign-in server to use, so a
self-hosted setup only needs your relay's address:
`iphone-use login --account --relay https://relay.example.com` (or set
`IPHONE_USE_RELAY_URL`). What the relay and the sign-in server need is in
[docs/design/accounts.md](design/accounts.md).

## Agent API

Full reference: **[`docs/agent-api.html`](agent-api.html)**. The bundled skill
([`skills/iphone-use/SKILL.md`](../skills/iphone-use/SKILL.md)) teaches an agent the loop.

### Authentication and headers

| Header | When | Meaning |
|---|---|---|
| `Authorization: Bearer <token>` | every `/agent/*` call | `IPHONE_USE_AGENT_TOKEN` if set; otherwise the daemon password (legacy fallback). |
| `X-Phone-Control: 1` | every state-changing POST | CSRF/intent guard on top of auth, not a replacement. Required by `/control`, `/agent/input`, `/agent/actions`, `/agent/mode`, `/agent/hold`, `/agent/owner`, and the POST forms of `/agent/inbox`. The web and MCP clients add it. |
| `X-Phone-Owner: <session>` | control requests | Claims the phone for this session (issue #72). While the lease is live (refreshed per request, `IPHONE_USE_OWNER_LEASE_SECS` default 300) other sessions — and header-less clients — get `409 phone_owned` with the owner and seconds left. Read-only calls are unaffected. `X-Phone-Owner-Takeover: 1` replaces a live lease and is logged. |

### Endpoints

| Method | Path | Purpose |
|---|---|---|
| `GET` | `/agent/status` | Readiness and lifecycle: `backend`, `device_state`, `drivable`, `runner_actionable`, `recovery_owner`, `setup_blocked_on` / `setup_phase` / `setup_message`, `hint`, viewer counts, `instance`, `udid`, `owner` / `owner_lease_remaining_secs`, `hold_remaining_secs`, `screen_private_secs` (a private hold: the person is signing in and the screen is not read), `idle_secs` (since the last agent request; status polls do not count), `capture_redacted` (the watched picture is blank because the app hides it from capture), `version` / `latest`. |
| `GET` | `/agent/screenshot` | Current screen as PNG, from the phone. On a screen the app hides from capture, the accessibility tree drawn as a labelled wireframe over the blank area, with `X-Capture-Redacted: 1`; `?raw=1` returns the capture untouched. |
| `GET` | `/agent/elements` | Flattened accessibility tree with an ephemeral `snapshot` token, an `ax_stats` usability block, and a sparse `alert` block when a system alert is up. `?since=<snapshot>` returns a `delta` instead of the full tree. runner missing/busy → `503`; failed source → `502`, never a fake empty `200`. |
| `GET` | `/agent/mjpeg` | Authenticated live MJPEG stream. |
| `POST` | `/agent/input` | One action: tap, drag, long-press, scroll, text, key, `home`/`spotlight`, `launch_app`, `set_value`, `perform`, `alert`. `?return=delta` also attempts a post-action tree read and returns the change plus a `settle` block (`settled`, `reason`: `stable` / `budget_exhausted` / `observation_failed`, `waited_ms`, `captures`, `budget_ms`, and `sparse` / `stale` when they apply). Observation is best-effort: a slow or failed read never downgrades an applied action to an unknown outcome. A settled delta with no row added, changed or removed also carries `no_visible_change: true` (a scroll or tap that hit nothing responsive). |
| `POST` | `/agent/actions` | Up to 24 `action` / `wait_for` / `pause` steps validated as a whole, run under one runner lock, stopped at the first failure. Response: `completed`, `applied_actions`, `failed_step`, `outcome` (the failed step), `failed_step_outcome`, `batch_outcome` (`nothing_applied` / `partially_applied` / `unknown`), `retry_safe` (the whole batch, and the only field that authorises a replay). |
| `POST` | `/agent/mode` | `{"mode":"agent"}` brings runner up on the configured target (never changes the UDID). `{"mode":"human"}` stops runner and hands the phone to its holder; agent input then answers `409 phone_handed_to_human` until `agent` takes it back. |
| `POST` | `/agent/hold` | `{"secs":N}` (0 clears, max 14400) keeps the phone from idle release around a human pause. `503 device_release_in_progress` if release already started. |
| `POST` | `/agent/owner` | `{"release":true}` hands the owner lease back early. |
| `POST` | `/agent/login` | Fill and submit the app's login form from the user's own bitwarden-use vault entry (`{"item"?, "user"?, "submit"?}`). The values go from the vault to the phone inside the daemon; the answer names the entry and a masked account only. CLI: `iphone-use auth login --bwu`. |
| `POST` | `/agent/login/code` | Enter the verification code the app asked for, from an SMS (message-use), an email (mail-use) or the entry's authenticator (`{"via":"sms"\|"mail"\|"totp"\|"auto", "from"?, "wait_secs"?}`); at most two per login. CLI: `iphone-use auth code`. |
| `GET` | `/agent/apps` | Installed apps with `version` / `bundle_version` / `system`, plus `device.ios`, from `devicectl` on the daemon's Mac. Cached 10 min; `?bundle=<id>` filters, `?refresh=1` bypasses the cache. `503 apps_unavailable` on failure (never an empty list); `409 target_required` with several phones and no configured UDID. |
| `GET` | `/agent/intents` | The curated semantic-intent registry (see [Semantic intents](#semantic-intents-shortcuts-on-device)). |
| `POST` | `/agent/intent` | Dispatch one registered verb; the result arrives on `/agent/inbox`. |
| `GET` / `POST` | `/agent/inbox`, `/agent/inbox/drain` | Peek / append / atomically drain the Shortcuts result queue. |
| `POST` | `/control` | Cookie-authenticated browser input with a required 1–2500 ms `ttl_ms`. |

### Semantics an agent must respect

- **Gate on `drivable:true`** (and `runner_actionable:true`). With `screen_reads_ok:false` the
  phone takes input but its element tree cannot be read: use OCR and coordinate taps. `device_state` is one of
  `ready`, `locked`, `blocked`, `offline`, `releasing`, `released`, `reconnecting`;
  `mode` is `agent` or `offline`.
- **At-most-once delivery.** Expiry before dispatch → `408 not_sent`, `retry_safe:true`.
  Transport failure after dispatch → `502`, post-dispatch deadline → `504`, both
  `outcome_unknown`, `retry_safe:false`: read the screen before doing anything again.
  A runner that refused an action before touching the screen gives `422 runner_rejected`
  (`not_sent`, `retry_safe:true`); `runner_error` carries the runner's own reason.
- **Snapshot-bound targets.** An element index is valid only with the `snapshot` from the
  same `/agent/elements` response; a changed tree fails with `409 stale_element_snapshot`.
  Exact-label taps fail closed on zero or multiple matches. Persist labels, identifiers,
  and locators in scripts — never indexes or snapshot tokens.
- **Element-scoped actions.** `set_value` writes a field (clear-then-type), `scroll` with
  `element` keeps the gesture inside that element, `perform` invokes a named affordance
  (`increment`, `decrement`, `adjust`, `toggle`, `menu`, `double_tap`, `two_finger_tap`,
  `scroll_to_visible`, `pinch`, `rotate`, `force_press`). `force_press` needs 3D Touch:
  on every iPhone since the XR / 11 runner refuses it before touching the screen, and the
  daemon answers `422 force_press_unsupported` (`not_sent`, `retry_safe:true`); use
  `menu` (long press) instead. `{"type":"scroll","page":true,"dy":N}`
  scrolls the page itself: the daemon finds the page scroller and starts the drag clear
  of inputs, buttons, nested scrollers and bars (`422 no_page_scroller` when there is
  none). Rows of a system layer over the app carry `overlay` (`notification`,
  `dynamic_island`, `cover_sheet`). With
  `IPHONE_USE_ELEMENTS_AFFORDANCES=1` the tree advertises which actions each row
  supports.
- **Taps that would land elsewhere are refused.** An element tap whose centre is covered
  by another control (a fixed header, the keyboard, a floating button) answers
  `409 element_occluded`, `not_sent`: scroll it clear (`perform` `scroll_to_visible`)
  and read again. A target runner reports as `visible:false` (in the tree but not drawn, like
  Chrome's tab grid behind the page) answers `409 element_not_visible`.
  `"allow_occluded":true` overrides both. Label taps take an optional
  `"kind":"Button"`, and rows outside the screen never compete with a visible match.
- **`set_value` is read back.** A field that kept its old contents (web views often
  ignore direct writes) answers `409 value_not_applied`, `outcome:"no_effect"`; tap the
  field and send `text` instead. Formatting the field adds itself still counts as applied.
  A password field cannot be read, only seen to be empty: when it stays empty
  `set_value` taps it and types the value in itself, and answers `409 value_not_applied`
  only when it is still empty after that.
- **Screens hidden from capture** (PayPay, banks, wallets) come back from
  `/agent/screenshot` as a wireframe with `X-Capture-Redacted: 1`. Drive them by
  elements; never run vision on a blank capture.
- **Every `/agent/*` answer is timed**: a `timing` object (`total_ms`, `runner_ms`,
  `daemon_ms`, and each runner call with count, ms and bytes) in JSON bodies, a
  `Server-Timing` header, and one line per request in `~/.iphone-use/agent-timing.jsonl`
  (route, owner and timings only — never request or screen content).
- An unknown action `type` answers `400 invalid_action` with the supported list, and a
  common guess (`scroll_into_view`, `click`, `fill`, …) also gets the exact request to send.
- **System alerts** are a separate surface: taps on their buttons are acknowledged
  without effect. Use `{"type":"alert","button":"…"}` or `{"action":"accept"|"dismiss"}`.
  App Switcher and Control Center are system gestures runner cannot reach.
- **`/agent/actions`** never reports a replay as safe once any action applied.
  `tap_locator` uses the same exact label/identifier/kind/value/state fields as
  `wait_for` and requires one unique match.

```bash
HOST=http://<mac-lan-ip>:44321; AUTH="Authorization: Bearer $TOKEN"
MUTATION="X-Phone-Control: 1"; OWNER="X-Phone-Owner: my-script"
curl -s -H "$AUTH" "$HOST/agent/status"
curl -s -H "$AUTH" "$HOST/agent/screenshot" -o screen.png
curl -s -H "$AUTH" -H "$MUTATION" -H "$OWNER" -X POST "$HOST/agent/input" -d '{"type":"tap","x":0.5,"y":0.3}'
curl -s -H "$AUTH" -H "$MUTATION" -H "$OWNER" -X POST "$HOST/agent/input" -d '{"type":"text","text":"你好"}'
curl -s -H "$AUTH" -H "$MUTATION" -H "$OWNER" -X POST "$HOST/agent/actions" \
  -d '{"steps":[{"kind":"action","action":{"type":"shortcut","name":"home"}},{"kind":"wait_for","expect":{"present":[{"label":"搜索"}]},"timeout_ms":3000}]}'
```

### Semantic intents (Shortcuts, on-device)

For things the UI cannot reach efficiently (battery level, Health samples, sending a
message with a native confirmation), a curated set of **verbs** runs through one bridge
shortcut. The daemon opens `shortcuts://run-shortcut` on the phone via runner — no Spotlight
or clipboard — and the shortcut posts its result back to `/agent/inbox`.

```bash
python3 deploy/make-bridge-shortcut.py --token "$IPHONE_USE_AGENT_TOKEN" \
  --verb ping --verb battery --verb focus_on --verb focus_off
cp "iU Bridge.shortcut" ~/Library/Mobile\ Documents/com~apple~CloudDocs/
```

Then import it on the phone — an agent can do this itself: Files → search
`iU Bridge` → tap the file → **Add Shortcut** (no Mac dialog needed; opening the file
on the Mac and accepting the import works too).

**Do Not Disturb while an agent drives.** With `focus_on` / `focus_off` in the bridge and
the registry, the daemon turns DND on for an agent session — only if no Focus is already
on — and off again when the phone is released, idles out or is handed to a person. The
Shortcuts app shows for a moment while it runs, so it waits for a moment nobody would
notice: never while you drive the phone yourself or a live view is open, and only when the
agent launches an app or the phone is on the Home Screen. The phone shows a notice both
times; the first run asks once to allow the bridge's notifications (the agent is told, as
`agent_focus: needs_permission`: open Shortcuts and tap Always Allow).
Fire-and-forget, so it works with the return path below left closed.
`IPHONE_USE_AUTO_FOCUS=0` turns it off.

Verbs live in `~/.iphone-use/intents-registry.json` (start from
[`deploy/intents-registry.example.json`](../deploy/intents-registry.example.json)); the
shortcut's name must equal the registry's `bridge.name`, and the bearer token lives in
the shortcut's own request headers. `--self-test` checks the plist parts that fail
silently. Each verb needs one interactive permission grant on first use, and Shortcuts
foregrounds during a call.

**The return path needs the phone to reach the daemon** (issue #59). The hardened
default `IPHONE_USE_HOST=127.0.0.1` can dispatch a verb but never hear the answer, so
intents are off until you choose one of:

| Return path | How | Trade-off |
|---|---|---|
| LAN bind | `IPHONE_USE_HOST=0.0.0.0` with the password **and** `IPHONE_USE_AGENT_TOKEN` set | Simplest; exposes the daemon's authenticated surface to your whole LAN. |
| USB reverse tunnel | Forward a phone-side port back to the Mac loopback listener | No LAN exposure; more moving parts. |

Fire-and-forget verbs work on plain loopback. Never bind `0.0.0.0` on an untrusted
network. (The runner's own `8100`/`9100` refuse unsigned requests; see *Security*.)

## MCP server

[`iphone-use-mcp`](../crates/mcp/README.md) ships inside the installed app
(`~/Applications/iPhoneUse.app/Contents/MacOS/iphone-use-mcp`) and as a checksummed
standalone archive on every release. It speaks MCP over stdio and adds
`X-Phone-Control` and `X-Phone-Owner` (`IPHONE_USE_OWNER`, default `mcp-<pid>`) to
its daemon requests automatically.

```json
{
  "mcpServers": {
    "iphone-use": {
      "command": "/Users/YOUR_ACCOUNT/Applications/iPhoneUse.app/Contents/MacOS/iphone-use-mcp",
      "env": {
        "IPHONE_USE_URL": "http://127.0.0.1:44321",
        "IPHONE_USE_TOKEN": "<your-agent-token>"
      }
    }
  }
}
```

| Group | Tools |
|---|---|
| See | `phone_status`, `phone_capabilities` (what this build supports vs what is possible right now; wakes nothing), `phone_screenshot`, `phone_elements` (carries a `registry` block naming installed flows for the app on screen), `phone_read_value` (one element's full AX value without tapping or taking a lease, for `value_truncated` rows), `phone_subtree` (one element's bounded subtree, read only), `phone_scroll_find` (find one exact label, swiping at most `max_swipes` times), `phone_collect_list` (read a scrolling list across pages in one call), `phone_screen` (the live screen panel beside the chat, in hosts that render MCP Apps; `phone_screen_frame` is its hidden frame transport), `phone_instances` (installed local phone instances and their read-only status; pass `instance` on any call to choose one), `phone_apps` (an app's bundle id by name instead of guessing), `phone_home_layout` (every Home Screen page, Dock, folder and widget stack without opening anything; `backup`/`preview`/`apply`/`restore` write it) |
| Act | `phone_tap`, `phone_tap_element` (snapshot-bound), `phone_tap_label` (unique exact label), `phone_scroll`, `phone_type` (CJK-clean), `phone_key`, `phone_shortcut` (`home`/`spotlight`) — each takes an optional `observe` |
| Batch | `phone_run_steps` — up to 24 steps incl. `tap_locator`, `launch_app`, `picker`, `alert`, `perform` (toggle a switch, adjust a slider), long-press/swipe/drag, `wait_for`; `phone_jev_run` — hand a whole goal to the fast on-phone agent |
| Lifecycle | `phone_reconnect` (restart the device runner on the configured phone, never a UDID switch), `phone_hold`, `phone_release_owner`, `phone_login` (sign an app in from the user's vault, inside the daemon) |
| Flows | `phone_flow_list`, `phone_flow_info`, `phone_flow_run`, `phone_flow_draft`, `phone_flow_update`, `phone_flow_publish`, `phone_flow_report` |
| Metrics | `phone_run_start`, `phone_run_end` (count one task's calls exactly), `phone_run_trace` (the redacted action timeline of a run started with `trace=true`), `phone_metrics` (task performance aggregates for this client's owner) |
| Device | `phone_logs` (capture and read the phone's live system log), `phone_crashes` (list crash reports, or read one by `name`), `phone_record` (screen recording to an MP4 on the Mac: start, do the task, stop), `phone_install_app` (install an `.ipa`/`.app` from the Mac or an https `.ipa` link), `phone_set_location` (simulated GPS for location-aware apps), `phone_app_notes` (read or replace the persistent notes for one bundle id about navigation and quirks) |

`phone_elements` normally summarizes off-screen/not-drawn rows with up to five
labels. Set `include_hidden: true` to see those rows individually, with their
original indexes, identifiers, values and a `hidden` marker. The 200-row / 32 KiB
text budget still applies; use `query`/`limit` to narrow a large list. Scroll a
hidden target into view and read again before acting.

For a continuous drag that pauses at an edge, `phone_run_steps` accepts a
`drag` step with `points: [{x, y, dwell_ms}, …]`. Use 2–16 normalized points;
`duration_ms` is travel time per segment, `hold_ms` the initial hold, and total
hold/travel/dwell must fit in 10 seconds. The finger stays down through every
stop. Flow drafts keep the path for replay. The four-coordinate form also works.

Send paths through `/agent/input`, `/agent/actions`, or MCP/Flow; the browser `/control` deadline does not accept paths.
Waypoint paths require 80–2000 ms travel per segment and at most 2000 ms initial hold. The four-coordinate form accepts 1–10000 ms travel and up to 10000 ms hold; the Runner clamps these to 80–2000 ms travel and at most 2000 ms hold. Rebuild the Runner before using paths; older runners return `runner_upgrade_required` without sending a gesture. A failed capability read returns `runner_capability_unavailable` instead; check connectivity before trying again. Flows containing `points` require an updated client and must stay out of the public Flow registry until that release is broadly available.


Each of these 43 tools answers in two parts.

* **The text block** is compact and written for the model. It holds the settled
  change after an act tool, one line per element, or a batch's verdict and end
  screen. For a failed batch it holds the failed step, its error, `retry_safe`
  and the end screen.
* **`structuredContent`** is slim by default. It holds the fields a program
  branches on (`ok`, `outcome`, `retry_safe`, `error`, `failed_step`,
  `snapshot`, …), with the text as `summary`. `IPHONE_USE_MCP_STRUCTURED=full`
  sends the daemon's whole JSON instead, and `off` sends none.

Slim is the default because clients differ in what they show the model. Claude
Code shows it only `structuredContent` on a successful result, and Codex CLI
shows it both parts.

Three tools differ: `phone_status` and `phone_capabilities` return the JSON
itself, and `phone_screenshot` returns an image. `phone_screen` opens a panel rather than
answering the model, and `phone_screen_frame` only feeds that panel.

When a result cannot be confirmed, `outcome: "unknown"` comes with
`retry_safe: false`. Branch on the explicit `retry_safe` boolean, never on
`outcome`. Full table: [`crates/mcp/README.md`](../crates/mcp/README.md).

`observe: true` on a single-step act tool asks the daemon to watch the screen settle and
return what changed (`settle`, `snapshot`, `delta`) with the result. It is off by default
because the wait costs latency an action does not otherwise pay. `settle.reason` is
`stable`, `budget_exhausted` (the observation window ran out — the action still happened)
or `observation_failed` (the read itself broke); `stale: true` means the tree returned is
the previous successful read rather than the current screen, and `sparse: true` marks an
empty or container-only tree, which is never called stable.

Done/Return keyboard dismissal, uninstall, and target configuration stay HTTP-only;
`phone_run_steps` has `keyboard_dismiss_only` (an explicit hide-keyboard control only). Full schemas:
[`crates/mcp/README.md`](../crates/mcp/README.md).

`IPHONE_USE_MCP_TOOLS` in the server's `env` narrows what the model sees: `all` (the
default), `core` (everything except the six developer tools: `phone_logs`,
`phone_crashes`, `phone_record`, `phone_install_app`, `phone_set_location`,
`phone_app_notes`), `readonly` (only the tools annotated read-only, plus `phone_flow_draft`
and `phone_home_layout`), or a comma list of tool names (`phone_screen` brings
`phone_screen_frame` along). A hidden tool is neither listed nor callable; a call to one
is refused with a message that names the setting, and nothing reaches the phone.

### Multi-finger long press and Jev read recovery

`phone_run_steps` and saved flows take `kind:"multi_longpress"`:

```json
{"kind":"multi_longpress","points":[{"x":0.3,"y":0.5},{"x":0.5,"y":0.5},{"x":0.7,"y":0.5}],"duration_ms":1500}
```

`points` holds 2–5 distinct normalized coordinates; the array length is the number of
fingers. Over HTTP (`/agent/input`, `/agent/actions`) the step is `type:"multi_longpress"`.
The duration defaults to 1000 ms (1–10000 ms). Every point is checked before anything is
sent, and a failure never degrades to one finger; a plain `longpress` with `fingers:3` is
refused. The protocol and batching are covered by automated tests; whether a given app
recognises the gesture still needs a check on hardware.

### Pinch to zoom

Photo croppers and maps that only zoom with two fingers take `kind:"pinch"`
(HTTP `type:"pinch"`):

```json
{"kind":"pinch","x":0.5,"y":0.5,"scale":0.7}
```

`scale` below 1 pinches in (zoom out), above 1 spreads out (zoom in); 0.2–5, not
within 0.05 of 1. `x`/`y` is the centre (default the screen centre), `angle` the
finger line in degrees (0 = horizontal), `spread` the wider finger gap as a fraction
of the shorter screen side (default 0.6), `duration_ms` 100–2000 (default 500). The
fingers keep out of the screen-edge bands; a pinch that cannot fit is refused before
anything is sent. Repeat the step for a stronger zoom.

When Jev gets HTTP 504 `runner_source_timeout`, it waits the response's `retry_after_secs`
(1–60 s) and retries the read once, so the server can answer with a bounded tree; it never
replays the previous tap. If the read after an action still fails, Jev answers
`status:"blocked"` with `history` and `last_successful_action` kept, so whoever takes over
can verify where it stopped.

On an `element_occluded` whose action is confirmed unsent, with the keyboard visible in the
current read, Jev tries one `DISMISS_KEYBOARD` and reads again. That action uses its own
`keyboard_dismiss_only` match: only an explicit "hide keyboard" button, never Done, Return
or Search; with no such button it answers blocked. An older daemon refuses the separate
action rather than ignoring the guard and pressing Search. It does not clear the search
text, submit anything or bypass the occlusion check. The keyboard still up, or a second
occlusion, is blocked; an unknown action outcome never enters this recovery path.

## Flows and the official flow registry

A **flow** is a strict JSON file (`version: 1`) with the same guarded steps as
`phone_run_steps` plus named string inputs. The `iphone-use-mcp` binary validates and
runs one without any model in the loop:

```bash
MCP="$HOME/Applications/iPhoneUse.app/Contents/MacOS/iphone-use-mcp"
"$MCP" flow validate examples/flows/search-spotlight.json          # offline
IPHONE_USE_TOKEN=… "$MCP" flow run examples/flows/search-spotlight.json --input 'query=coffee'
```

The **official registry** — [`leeguooooo/iphone-use-flows`](https://github.com/leeguooooo/iphone-use-flows),
the only supported source — turns this into an installable catalogue of reviewed per-app
flows, the way chrome-use ships site packs:

```bash
"$MCP" flow update                        # mirror into ~/.iphone-use/flows: sha256 + strict validation, 0600
"$MCP" flow list --category health        # id · risk · verified · inputs · name
"$MCP" flow info health/export-all-zh-cn  # metadata and step templates
IPHONE_USE_TOKEN=… "$MCP" flow run health/export-all-zh-cn
IPHONE_USE_TOKEN=… "$MCP" flow run health/export-all-zh-cn --artifacts-dir ./runs   # record the run (0700 dir, 0600 files)
"$MCP" flow add my.json --as myapp/daily  # your own flow; survives update
"$MCP" flow publish my.json --as myapp/daily --alias MyApp --note "iPhone 17 Pro Max, iOS 26"   # opens the PR via gh
"$MCP" flow report health/export-all --result @run.json --note "profile button renamed"           # files a flow-broken issue
```

When a run fails, the result grows a **`diagnosis`** block: the daemon's own
0-based `failed_step`, whether the screen could be read at all (`observable`),
a `reason` (`locator_matches_now`, `locator_no_match`, `locator_ambiguous`,
`still_present`, `locator_state_unproven`, `wait_threshold_matches_now`, `invalid_wait_selector`, `no_similar_element`, `no_readable_tree`, `screen_unreadable`,
`diagnosis_timeout`, `step_has_no_locator`), and up to five
`candidates` with the `matched` / `differed` / `unproven` locator fields they were picked
on. The diagnostic read preserves known booleans and empty strings from the
same snapshot. Missing legacy values, unsupported, protected and truncated
value previews remain unproven, as do unknown booleans. They cannot establish
a match, continued presence, or uniqueness. A partial tree also cannot rule
out additional matches; the diagnosis reports `partial:true`. `exact_matches` counts proven
matches only; `unproven_candidates` counts additional possible matches, so
`exact_matches:1` alone does not establish uniqueness. It is one bounded read taken after the run: nothing is re-sent, the flow is
never silently edited, and the run's own `outcome` / `applied_actions` /
`retry_safe` are not touched by it.

A wait locator can also carry a zero-based `index` between0 and199.
`{"label_contains":"Save","kind":"Button","index":2}` waits for at least3
known matches. In `absent`, it requires proving fewer than3 possible matches.
Unknown attributes or a truncated tree prevent a shortage proof. The index is
not a snapshot row number, action target, or business item identifier; action
locators reject it. `present_counts` / `absent_counts` expose the evidence.
`coverage:unknown` means the provider did not acknowledge completeness;
known witnesses still prove presence, but shortage stays unproven. Negative
checks need the new Native completeness marker, including an updated Runner.

When several rows carry the same button, add `within`:
`{"label":"Delete","within":{"kind":"Cell","label":"Alice"}}` matches only inside
that cell. If more than one element matches `within`, nothing is tapped and the
answer is `container_ambiguous`. `value_contains` matches part of the value the
way `label_contains` matches part of the label.

For a changing label, a locator can use `label_contains:"Download"` together
with its other fields. Matching is literal and case-sensitive; the fragment
must have 1–1000 characters, and NUL is refused in locator strings.
A tree wait with `timeout_ms:0` makes one observation attempt within 500 ms,
without polling, optional probes, prewarming or automatic Focus setup.
For a standalone wait this includes runner-lock queueing; in a longer batch
its read budget starts at that step and counts toward the batch limit.
Use `observe:false` with `phone_run_steps` to avoid the separate final
observation. Flow diagnosis reuses a failed zero wait's result. Unknown state
and a failed read remain failures; they do not prove absence. OCR waits need
a positive timeout. `single_read_timeout` means no tree arrived in the observation budget;
it is not proof that the runner disconnected.

`--artifacts-dir DIR` writes a machine-readable record of the run — schema,
flow name and sha256, the versions it ran against (`unavailable` when they
could not be read, never guessed), timings, and the projected result. The
directory is created `0700` and checked for writability *before* anything is
sent; files are `0600`. Structure only: typed input and screen text are never
written. If the write fails after the phone has already acted, the result is
still printed in full with an added `artifact_error` — a failure to record
something cannot rewrite what happened.

Registry metadata on a flow is optional: `app` (bundle id), `category`, `risk`
(`read_only` · `navigation` · `side_effect` — the last refuses to run without
`--confirm` / `confirm=true`), `locale` (labels are language-specific), `tags`, and
`verified_on` (hardware runs that proved the exact file). Files are pure JSON, so
installing the registry never executes code; a checksum or validation failure aborts the
whole update and leaves the store untouched.

Rules baked into the format: `--input KEY=VALUE` resolves only for the current run and is
never written back; a flow stops at the first failed step and never retries; command-line
values can appear in shell history, so inputs must not carry credentials, codes, or
private content, and send/publish/pay/delete actions must be declared `side_effect`.

An app update does not silently break the registry: each flow records the app (or iOS)
version it was proved on, the CLI reads what the phone has installed (`flow apps`), and
every listing shows a `compat` verdict — `verified`, `untested-newer`, `incompatible`,
`broken`, `needs-verification`, `draft`, `unknown`. `flow run` refuses broken or
incompatible flows without `--force`. A nightly canary (`scripts/flow-reverify.py`) re-runs
the verified read-only flows on a real phone and reaches one of three verdicts per flow:
**verified** (refresh `verified_on`), **failed** (tag `needs-verification` and file a
`flow-broken` issue), or **skipped** — the phone was locked, owned by someone else, not
drivable, or the daemon could not determine the outcome. A skipped flow is left exactly as
it was: a night the phone was unavailable says nothing about the flow, so it is neither
marked broken nor credited with a fresh date.

Agents are pushed toward the registry rather than asked to remember it: `phone_elements`
lists the installed flows for the app on screen, a 3+-step `phone_run_steps` success
suggests saving the sequence, and a failed `phone_flow_run` keeps the failure so
`phone_flow_report` needs only a note. The research behind the format is in
[`docs/scripted-flows-research.html`](scripted-flows-research.html).

## Operations

### A second phone (named instances)

One daemon drives one phone. To drive another iPhone at the same time, install a
named instance for it; the default install is left exactly as it is:

```bash
./install.sh --instance lab --udid <UDID>      # UDID from: xcrun devicectl list devices
iphone-use setup --instance lab                # what the installer runs when that phone is plugged in
```

The instance gets its own copy of the app, state directory
(`~/.iphone-use/instances/lab`, including its own runner build products under
`runner-build/`; the sources at `~/.iphone-use/runner` are shared), launchd labels (`com.leeguoo.iphone-use.lab`,
`com.leeguoo.iphone-use.runner.lab`), loopback-only daemon, agent token and ports. Ports
are derived from the name and persisted. The installer prints them, and
`IPHONE_USE_INSTANCE=lab setup-runner.sh instance-context` shows them later. Signing
(team, bundle ID, App Store Connect key) is inherited from the default instance's runner
supervisor unless set explicitly. A phone that another instance already drives, or a port
another instance owns, is refused before anything changes. Agents target the instance
with `IPHONE_USE_URL=http://127.0.0.1:<port>` and that instance's
`IPHONE_USE_AGENT_TOKEN` (in `~/Library/LaunchAgents/com.leeguoo.iphone-use.lab.plist`).
Remove only that instance with `uninstall.sh --instance lab`. The default uninstall
refuses while named instances remain.

**Several phones on one domain.** Give each named instance a path with
`IPHONE_USE_BASE_PATH=/lab` (set it when running `./install.sh --instance lab`; a
reinstall keeps it; a path with a segment named like one of the daemon's own routes, such as
`/agent` or `/ix/phone`, is ignored). The daemon then serves its pages under `/lab` (`/lab/phone`,
`/lab/login`), scopes its session cookie to that path, and sends unprefixed page
requests there. The API also stays at the unprefixed paths, so MCP, the iOS app and
LAN clients that know only the port keep working. Route the paths in the tunnel; the
path is passed through as is:

```yaml
ingress:
  - hostname: phone.example.com
    path: ^/lab(/|$)
    service: http://127.0.0.1:<lab port>
  - hostname: phone.example.com
    service: http://127.0.0.1:44321        # the default instance stays at /
  - service: http_status:404
```

### Simulators (preview)

The device runner also runs on an iOS Simulator, which needs no phone, no Apple ID and
no signing. You need a Mac with Xcode and at least one iOS simulator runtime. The runner
is built from the sources the installer keeps in `~/.iphone-use/runner` (or a checkout's
`runner/` via `IPU_RUNNER_SRC`); `--xctestrun` reuses a ready simulator build.

```bash
iphone-use simulators                       # name, runtime, state, UDID (--json too)
iphone-use simulator start "iPhone 16 Pro"  # or a UDID; --port N picks the runner port
claude mcp add iphone-sim -e IPHONE_USE_INSTANCE=sim -- iphone-use-mcp   # once
```

That is the whole development loop: one command and the agent drives the simulator, and
the live view is at `http://127.0.0.1:<daemon port>/phone`. Any MCP client works the same
way: run `iphone-use-mcp` with `IPHONE_USE_INSTANCE=sim`.

`start` does the following:

1. Boots the simulator and waits for `simctl bootstatus`.
2. Builds the runner for the simulator (unsigned, with its own derived data): with
   `runner/build.sh --simulator` in a checkout, else `xcodebuild build-for-testing` on
   the installed Xcode project.
3. Starts the runner with
   `xcodebuild test-without-building -destination id=<udid>` under a fresh runner token.
4. Waits until the runner answers on `127.0.0.1:<port>`. The default port is the first
   free one from 8200, and the MJPEG video port is that port + 1000.
5. Starts a daemon for the simulator in the background (the first free port from 44331)
   and waits until it listens. Its log is `simulator-daemon.log` in the instance dir.
   With `--no-serve`, it prints the daemon command instead:

```bash
IPHONE_USE_INSTANCE=sim IPHONE_USE_SIMULATOR=<udid> \
  IPHONE_USE_RUNNER_URL=http://127.0.0.1:8200 IPHONE_USE_RUNNER_MJPEG_URL=http://127.0.0.1:9200 \
  IPHONE_USE_PORT=44331 iphone-use serve
```

The first simulator uses the instance `sim` (`~/.iphone-use/instances/sim`), so
`IPHONE_USE_INSTANCE=sim` always reaches the simulator you started: `iphone-use-mcp` reads
the daemon port from that dir's `simulator.json`. A second simulator started while `sim`
is taken gets `sim-<first 8 of the UDID>`, and `--instance NAME` picks any name. The dir
holds the runner token, logs and PID records. Neither process gets a launchd job. With
`IPHONE_USE_SIMULATOR` set, the daemon changes how it handles these services:

- Device logs, crash reports, simulated location, app install and uninstall, and the
  installed-app inventory (`GET /agent/apps`, `launch_app` by name) go through `xcrun
  simctl` instead of lockdown and devicectl.
- Crash reports come from `~/Library/Logs/DiagnosticReports`. Only reports from that
  simulator are included.
- Install takes a simulator `.app` build. It refuses an `.ipa`.
- Recording (`POST /agent/record`, `phone_record`) uses `simctl io recordVideo`, so it
  needs no live H.264 stream. The summary says `"via":"simctl"` and has no frame count.
- `device_state` is `booting` while the simulator boots and `shutdown` when it is off.
- The daemon never manages the runner: `recovery_owner` is `external`.
- Keep-awake and agent Do Not Disturb are off.
- `/agent/status` says `"target":"simulator"`, `lock_readiness.verdict` is `"ready"`, and
  `device` names the simulator and its runtime.

`iphone-use simulator stop <name|udid>` stops the daemon and the runner, and frees the
`sim` instance. It signals only the PIDs it recorded, after it checks the user, the start
time and the exact command line. Add `--shutdown` to shut the simulator down too.

`iphone-use setup --simulator <name|udid>` does the same as `simulator start` and skips
the phone setup. The installer takes `--simulator <name>` too (`curl … install.sh | sh -s --
--simulator "iPhone 16 Pro"`): after installing, it starts that simulator and registers an
`iphone-sim` MCP server with Claude Code, and a failure fails the install. Without a phone
plugged in, the installer's first run points at `simulator start`. `iphone-use doctor` adds one line with the available and booted
simulators.

The preview doesn't cover these yet:

- The simulator instance runs without launchd, so it doesn't come back after a reboot
  (run `simulator start` again).
- Live H.264 video from the runner hasn't been verified on a simulator (MJPEG and
  recordings don't depend on it).
- Simulators have no camera, App Store apps, real push notifications or Face ID (unless
  you use `simctl` enrollment), so tasks that need those only work on a phone.

### Lifecycle and recovery

`/agent/status` is the source of truth. `recovery_owner` is `daemon` for managed
loopback runner, `unconfigured` until a first-run target is persisted, `external` for an
unmanaged endpoint. Before launching runner the daemon asks the phone whether it is locked: a
locked phone shows `setup_blocked_on:"locked"` within seconds of connecting (instead of
after a ~70 s Xcode timeout), and the runner starts once two consecutive readings say it
is unlocked. A lock-screen failure that still slips through retries quietly from 5 s to
1 min; other failures back off from 5 s to 5 min; a verified recovery resets both.
Interactive setup waits at most 5 min for an unlock.

Measured on an iPhone 17 Pro Max (iOS 27): an unlocked cold connect is drivable in
13–22 s; a locked one shows "unlock" in ~4 s and is drivable ~14 s after the unlock; a
snapshot-bound tap with `?return=delta` (tap, then the settled tree) takes ~4 s. `POST /agent/mode {"mode":"agent"}` (or MCP `phone_reconnect`) restarts the
configured target once — do not loop it; read `hint` and `setup_blocked_on`
(`warp|proxy|not_connected|usb|trust|ddi|account|automation_mode_disabled|needs_passcode_on_phone|locked_after_restart|automation_not_allowed|wifi_automation_refused|xcode_too_old|ios_too_old|ddi_needs_reboot|legacy_needs_usb|locked`) first.
`needs_passcode_on_phone` means a runner start on a phone with a passcode waited for the
passcode on the phone and nobody entered it (iOS 17+ reports it as an automation-mode
timeout, the iOS 15/16 path as a runner that never starts): someone has to be at the phone
for this start; after it, idle release keeps the runner up (`keep_runner_alive`) so it does
not ask again. `locked_after_restart` means a phone this Mac knows (the configured target,
or one it holds a pairing record for) is on USB but usbmuxd does not list it: it restarted
and nobody has unlocked it since, so enter the passcode once and it connects on its own.
`xcode_too_old` from the USB check needs positive evidence — an iPhone on the bus that no
driver claimed.
`not_connected` means the iPhone is not connected to this Mac at all: plug it in over USB
(or join the same Wi-Fi) and unlock it. Nothing is rebuilt while it is away, and the
connection comes back on its own when the phone does.
`automation_mode_disabled` means the phone is unlocked but iOS has not enabled UI
automation: turn on Settings › Developer › Enable UI Automation and accept any passcode or
"Allow automation" prompt on the phone.
`xcode_too_old` means the runner exited with code 74 and the phone runs a newer iOS
than the selected Xcode supports: install an Xcode that supports it (a beta Xcode for a
beta iOS) and give this phone that Xcode with `iphone-use setup --xcode <Xcode.app>`
(other phones keep the Mac's `xcode-select` choice; `--xcode system` goes back to it).
The choice is remembered for that phone as soon as setup starts, so a setup that then
fails still leaves every later reconnect on that Xcode.
KeepAlive then retries only every 15 minutes, since each attempt launches the runner on
the phone; `iphone-use doctor` prints the phone's iOS next to the Xcode SDK and which Xcode
the phone uses.
iOS 15 and 16 need no update. From Xcode 26 on, Xcode cannot see such a phone at all
(CoreDevice needs iOS 17), so setup takes its own **legacy path** for it: it builds the
runner for a generic iOS device, gives it a small test host of its own (Xcode's needs
iOS 17), registers the phone and creates the runner's development profile through the
App Store Connect API, downloads the pinned Developer Disk Image for that iOS
(github.com/doronz88/DeveloperDiskImage, sha256-checked, cached in `~/.iphone-use/ddi/`;
Apple's files, only downloaded, never redistributed; `IPHONE_USE_DDI_BASE_URL` points at
another mirror and the pinned sha256 still applies), and mounts it, installs the runner
and starts it with `iphone-use-legacy-launch`, which ships next to `iphone-use` in the
app (crates/legacy-launch, built on the MIT-licensed
[idevice](https://github.com/jkcoxson/idevice) crate).
On iOS 15/16 the runner lives exactly as long as the testmanagerd session that started
it, which the launcher process holds. Setup therefore starts it **over Wi-Fi** whenever
the phone's lockdownd answers on its LAN address (it turns on Wi-Fi lockdown over the
cable the first time, and finds the address from the runner, its last run, or Bonjour's
`_apple-mobdev2._tcp`): such a runner keeps running with the cable pulled, and later
restarts (idle release, a crash) go over Wi-Fi too. Otherwise it starts over USB and ends
when the cable is pulled. Setup also answers the phone's local-network / "wireless data"
prompt so the runner is reachable on the network. Starting over Wi-Fi is the
`IPU_RUNNER_TRANSPORT=auto` default for these phones (`usb` keeps them on the cable). Driving
the runner off the cable goes over the LAN: an iOS 15/16 phone has no CoreDevice
tunnel, and usbmuxd's Wi-Fi attachment does not carry the runner's port (measured: the
runner kept answering on its LAN address while the relay could not reach it). Setup
turns that LAN relay on by default once the runner proves it refuses unsigned requests;
a runner older than request signing still needs `IPU_RUNNER_ALLOW_LAN=1`. The LAN path is
signed, not encrypted: someone watching the Wi-Fi can see the screen, but cannot drive
the phone. `legacy_ios.unplug_ok` in `/agent/status` says whether the cable can be
pulled and `legacy_ios.wifi_off_ok` whether Wi-Fi can go off without a restart. When the
path the runner was started over goes away (Wi-Fi off, or the cable pulled) and the other
one is up, the runner ends with it and the supervisor starts it again over the other path
in about 15 s.
On an iPhone X (iOS 16.5) a setup that rebuilt the runner took 141 s (80 s of it the
build; DDI check 3.7 s, install 12.9 s and launch 7.5 s, all over Wi-Fi); a warm restart
of an iPhone 12 mini (iOS 15.4.1) takes about 12 s.
This needs a paid developer account's App Store Connect API key (`IPU_RUNNER_ASC_KEY_PATH`,
`IPU_RUNNER_ASC_KEY_ID`, `IPU_RUNNER_ASC_ISSUER_ID`); without one setup stops with `ios_too_old` and
says so, and iOS 14 or older stops there too (below the runner's floor).
`ddi_needs_reboot` means a stale Developer Disk Image is stuck on such a phone (every
developer service answers `InvalidService` even after a remount): restart the iPhone
once. `legacy_needs_usb` means it is neither on the cable nor reachable over Wi-Fi: plug
it in once, unlocked.
`automation_not_allowed` is the same code-74 refusal with an Xcode that does support the
phone's iOS, over USB: the phone did not authorize the UI-automation session. A passcode or
Allow prompt appears on the iPhone while the runner starts and times out after about 30 s,
so unlock it, check Settings › Developer › Enable UI Automation, and answer that prompt on the
next attempt; KeepAlive retries quietly every 5 s to 1 min.
`wifi_automation_refused` is that refusal over Wi-Fi: the phone's iOS will not start the
runner's UI-automation session over the network. Seen on an iPhone 14 with an iOS 27.2 beta:
testmanagerd accepts the Mac's test session over the Wi-Fi tunnel but never hands the runner
its IDE channel, and about 30 s after the runner starts it exits with code 74
(`setup_message` records the wait). Enable UI Automation was on, no prompt appeared, a USB
relaunch of the same phone needed no passcode, and Xcode 27.0 and 27.2 beta failed alike,
while the same Mac starts the runner over Wi-Fi on an iOS 27.0 phone. So nothing on the
phone fixes it: plug it in by USB once, unlocked; the runner starts in about 20 s, and after
the unplug it keeps working over Wi-Fi until it has to start again (phone restart, runner
crash). Setup leaves a `wifi-start-refused` marker in the instance's state directory
(removed after the next successful Wi-Fi start); while it exists and the phone is on the
Wi-Fi tunnel, idle release keeps the runner up instead of stopping it, and status reports
`wifi_start_refused: true`. The cost is iOS's "Automation Running" state staying on while
idle; over USB the phone is released as usual. KeepAlive waits 15 minutes between Wi-Fi
attempts (each one launches the runner on the phone) and retries at once when the phone is
plugged in.

**Wi-Fi.** usbmuxd's network attachment of a Wi-Fi phone only reaches lockdownd, never the
runner's port, so `iphone-use relay` dials the phone's CoreDevice tunnel instead (the
`tunnelIPAddress` that `devicectl list devices` reports while `tunnelState` is `connected`).
That tunnel is encrypted and routed by this Mac only, unlike a LAN `socat` relay, so it
needs no opt-in: a paired phone that is off USB but has a live tunnel is set up and
relaunched over it (`IPU_RUNNER_TRANSPORT=auto`, the default; with no `IPU_RUNNER_UDID` and no cable,
setup takes the one phone with a live tunnel and refuses to guess among several). USB
still wins whenever the phone is plugged in; a tap costs about 330–380 ms over the tunnel
against about 280 ms over USB. Status then reports `transport: "wifi-tunnel"`.
`IPU_RUNNER_TRANSPORT=usb` restores the old rule that setup needs the cable. `IPU_RUNNER_ALLOW_LAN=1`
is a separate, unsafe opt-in for the plain (unencrypted) LAN relay (`transport: "wifi"`); upgrading an
install whose plists say `IPU_RUNNER_ALLOW_LAN=0` turns on the tunnel without opening the LAN
relay. Many phones start a new runner over Wi-Fi (an iOS 27.0 iPhone 17 Pro Max does, in
a few seconds; an iOS 27.0 iPhone 13 came up drivable in about 45 s with no cable); a phone
whose iOS refuses that (`wifi_automation_refused`) needs the cable again whenever its
runner has to restart, so idle release leaves its Wi-Fi runner up.

**Who may end a reconnect.** A bring-up is owned by the task that started it, and only
that owner ends it. Every begin mints a generation, so a late task cannot end the round
that replaced it, and `GET /agent/status` never ends one: reading status refreshes the
health cache but does not move the lifecycle. A wait ends for exactly one reason —
the phone became drivable, it is locked, setup published a prerequisite, the budget ran
out, or another round took over — and each is logged. The whole wait is bounded by that
budget: a probe is cut off by the absolute deadline rather than its own ceiling, evidence
that arrives after the deadline is discarded, and a wait that is cancelled (runtime
shutdown, a dropped future) releases its own round rather than leaving `reconnecting`
set. Evidence cached before a bring-up is never treated as proof that the bring-up
finished — that briefly shipped in v0.6.4 and opened input onto a runner that was still
being replaced.

### Upgrades

```bash
iphone-use upgrade    # or: curl -fsSL https://raw.githubusercontent.com/leeguooooo/iphone-use/main/install.sh | sh
```

The installer resolves the release tag to one commit for helpers and the skill, fetches
the daemon app from the matching Release asset, checks its SHA-256, installs and
byte-verifies the skill at `~/.agents/skills/iphone-use` plus its Claude Code discovery
link, and only then replaces the daemon. A skill failure aborts the upgrade; a later
daemon failure restores the previous skill. `IPHONE_USE_SKIP_SKILL=1` leaves the skill
untouched (a degraded install with no compatibility claim). Existing settings
(`IPHONE_USE_RUNNER_URL`, password, token, UDID) carry over.
`IPHONE_USE_NO_UPDATE_CHECK=1` (or `USE_NO_UPDATE_CHECK=1` / `USE_NO_AUTOUPDATE=1`) disables the daily check.

On install the app keeps a valid existing signature and repairs an invalid one with
keychain-free ad-hoc signing; the daemon holds no macOS permission grant that a new
signature could invalidate.

### Command line

Besides `setup`, `doctor`, `status`, `try`, `login`, `upgrade`, `remote` and `setup-app`,
`iphone-use` has:

| Command | What it does |
|---|---|
| `iphone-use files receive\|status\|stop\|result` | Receive a file the person explicitly saved to the runner's Files inbox (Save to Files on the phone); run `receive` after the save completes. Needs Xcode's CoreDevice tools. |
| `iphone-use home-layout backup [file]`, `apply <file>`, `restore [file]` | Back up or replace the Home Screen layout (icon-state plist); `restore` with no file takes the newest automatic backup, every write backs up what it replaces first, `--dry-run` prints the preview only. Needs `IPHONE_USE_UDID`. |
| `iphone-use metrics [--owner <id>] [--json]` | Per-run task metrics: HTTP calls (not model turns), batches, observed actions, failures and p50/p95. |
| `iphone-use test <suite> …` | Run a YAML/JSON test suite on the phone (setup, then cases of steps and asserts); exit 0 passed, 1 a case failed, 2 the suite is invalid or the phone cannot be driven. The flags are `iphone-use-mcp test`'s; see [`testing.md`](testing.md). |
| `iphone-use schedule add\|list\|runs\|run\|enable\|disable\|rm …` | Scheduled flows and test suites, the CLI for `/agent/schedules` ([reference](agent-reference.md#http-api)). |
| `iphone-use device info\|ddi\|runner-status --udid <UDID> [--port 8100]` | Read the phone straight over usbmuxd: name and iOS, developer disk image state, or the runner's `/status` on its device port (exit 1 when nothing answers yet). |

`metrics`, `test` and `schedule` take `--instance <name>` for a second phone (default:
`IPHONE_USE_INSTANCE`).

### Configuration

Earlier releases named these `PHONE_REMOTE_*`. Those names still work, in the
environment and in an existing LaunchAgent plist; when both are set,
`IPHONE_USE_*` wins, and the next `install.sh` run writes the new names.
`IPHONE_USE_INTERNAL_TEST_*` variables are the test suite's and are not listed.

**Daemon** (the LaunchAgent plist's `EnvironmentVariables`, or the environment of
`iphone-use serve`):

| Variable | Default | Purpose |
|---|---|---|
| `IPHONE_USE_HOST` / `IPHONE_USE_PORT` | `127.0.0.1` / `44321` | Listen address and port (`0.0.0.0` for LAN; a password is then mandatory). |
| `IPHONE_USE_BASE_PATH` | *(none)* | Serve the pages under a path prefix (`/lab`) so several daemons share one host; see [A second phone](#a-second-phone-named-instances). The API stays unprefixed. |
| `IPHONE_USE_PASSWORD` | *(none)* | Browser login; doubles as the agent bearer only when no agent token is set. |
| `IPHONE_USE_AGENT_TOKEN` | *(none)* | Dedicated agent bearer. When set, it is the **only** accepted bearer. |
| `IPHONE_USE_SESSION_TTL` | `28800` (8 h) | How long a browser session cookie lives. `0` or an invalid value falls back to the default; there is no "never ends". |
| `IPHONE_USE_UDID` | detected and persisted by the installer | Canonical iPhone for the managed runner and destructive commands. Requests cannot switch it; change the deployment and restart. Pass the same value as `IPU_RUNNER_UDID` to setup. |
| `IPHONE_USE_BACKEND` | `direct` | Written by setup. `direct` drives the phone through the device runner and is the only backend; `mirror` (iPhone Mirroring, removed in v0.9) is refused with a warning and served over the runner. |
| `IPHONE_USE_SIMULATOR` | *(unset)* | The simulator this daemon drives (preview; set by `simulator start`). Device services then go through `simctl`; see [Simulators](#simulators-preview). |
| `IPHONE_USE_RUNNER_URL` / `IPHONE_USE_RUNNER_MJPEG_URL` | `http://127.0.0.1:8100` / `:9100` | Runner control and MJPEG loopbacks (any WebDriverAgent-compatible endpoint works). Control fails closed when unreachable. The installer requires both or neither for an external runner; it never mixes a remote control URL with a loopback video one. |
| `IPHONE_USE_RUNNER_MANAGED` | on for loopback endpoints | Whether this daemon owns the runner supervisor/relay lifecycle. |
| `IPHONE_USE_PREWARM` | on | `0` turns pre-warm off (see Lifecycle). `IPHONE_USE_PREWARM_RECENT_SECS` (default `3600`) is how recently an agent must have driven the phone; `IPHONE_USE_PREWARM_INTERVAL_SECS` (default `600`) limits each trigger. |
| `IPHONE_USE_IDLE_RELEASE_SECS` | `300` | Stop the runner and park its supervisor after this many idle seconds; the next agent request starts it again. `0` keeps the runner up, at the cost of a passcode prompt each time iOS kills it. |
| `IPHONE_USE_IDLE_RELEASE` | *(unset)* | `force` releases idle runners even on a phone whose next start needs a person (a passcode phone, or one that cannot start over Wi-Fi); see `keep_runner_alive` in Lifecycle. |
| `IPHONE_USE_KEEP_AWAKE_SECS` | `120` | Keep the phone from auto-locking while it is driven and for this many seconds after the last request (a hold, a live view or an owner lease also keep it awake). The runner presses F13, a key iOS ignores, every 10 s and never touches a locked phone. `0` turns it off. |
| `IPHONE_USE_OWNER_LEASE_SECS` | `300` | How long an `X-Phone-Owner` lease lives without a refreshing request. |
| `IPHONE_USE_AUTO_FOCUS` | on | `0` turns off the automatic Do Not Disturb: with the `focus_on`/`focus_off` intents installed, an agent session's first control request turns DND on (at a quiet moment, never over a Focus the person chose) and giving the phone back turns it off. |
| `IPHONE_USE_SOURCE_MAX_NODES` | `1000` | Node count above which a tree read is kept "lite" (without `isVisible`). A daemon-side threshold only; the runner itself caps every read at 5000 nodes and 64 levels. |
| `IPHONE_USE_IMAGE_BUDGET_BYTES` | `3500000` | Size cap for an `/agent/elements` answer that attaches a screenshot (the vision fallback for an unusable tree): the image is tried at 1200, 800 and 500 px until the whole JSON fits under a standard client's 4 MB read limit, so text is never pushed out by an image. |
| `IPHONE_USE_H264_PASSTHROUGH` | on | `0` always re-encodes the runner's H.264 on the Mac instead of passing the phone's stream through. |
| `IPHONE_USE_RUNNER_SNAPSHOT_MAX_DEPTH` | runner default 64 | Applies to an external WebDriverAgent only; the device runner bounds its own tree reads (depth ladder, 5000 nodes). |
| `IPHONE_USE_RUNNER_SNAPSHOT_TIMEOUT_S` | — | Same: WebDriverAgent only. |
| `IPHONE_USE_ELEMENTS_AFFORDANCES` | off | `1` adds sparse `actions`, `selected`, `min`/`max` to `/agent/elements` rows. |
| `IPHONE_USE_ELEMENTS_TRAITS` | off | `1` also emits raw accessibility trait names. |
| `IPHONE_USE_FLOWS_DIR` | `~/.iphone-use/flows` | The local flow store (mode 0700) the daemon, `iphone-use-mcp` and schedules share. |
| `IPHONE_USE_FLOWS_REPO` | `leeguooooo/iphone-use-flows` | The registry (`owner/name`) that `flow publish` opens pull requests on and `flow report` files issues in (both through `gh`). |
| `IPHONE_USE_NO_UPDATE_CHECK` | off | Skip the daily release check. |
| `IPHONE_USE_TELEMETRY` | off in this build | Anonymous usage telemetry sends nothing unless a project token is configured (`IPHONE_USE_TELEMETRY_TOKEN`); `0`/`false`/`off`/`no`, or `DO_NOT_TRACK=1`, keeps it off regardless. See [`telemetry.md`](telemetry.md). |
| `IPHONE_USE_TAILNET_BIN` / `IPHONE_USE_CLOUDFLARED` | next to `iphone-use` / PATH, then Homebrew | The remote-access helpers (see Control from anywhere). Their settings are not environment variables but `~/.iphone-use/remote/remote.json`, written by `iphone-use remote`. |

**Setup and the device runner** (`iphone-use setup`, `~/.iphone-use/setup-runner.sh`; the
supervisor plist remembers what it needs for reconnects and upgrades):

| Variable | Default | Purpose |
|---|---|---|
| `IPU_RUNNER_UDID` | the one USB iPhone | Which phone to set up; required when several are plugged in. Same value as `IPHONE_USE_UDID`. |
| `IPU_RUNNER_TEAM_ID` | Xcode's last-selected team | The Apple development team that signs the runner. Named instances inherit the default instance's. |
| `IPU_RUNNER_BUNDLE_ID` | derived from the team id | The runner's bundle id. |
| `IPU_RUNNER_ASC_KEY_PATH` / `IPU_RUNNER_ASC_KEY_ID` / `IPU_RUNNER_ASC_ISSUER_ID` | *(none)* | App Store Connect API key (absolute `.p8` path, key id, issuer id; all three) that signs without an Xcode account. Required for iOS 15/16 phones. |
| `IPU_RUNNER_PORT` / `MJPEG_PORT` | `8100` / `9100` (named instances: derived) | The Mac-side relay ports for runner control and video; they must differ. |
| `IPU_RUNNER_TRANSPORT` | `auto` | `auto`: off USB, reach the phone through CoreDevice's encrypted Wi-Fi tunnel (USB preferred); `usb` requires the cable. |
| `IPU_RUNNER_ALLOW_LAN` | off | `1` adds the plain, unencrypted LAN relay to the phone's address; a trusted, isolated network only. It never changes which phone is picked. |
| `IPU_RUNNER_EXIT_NOTICE` | `auto` | Whether the runner may show the on-phone exit notice: `auto` uses an existing notification permission only, `1` asks for it, `0` never. |
| `IPU_RUNNER_KEEPALIVE` | set by the supervisor plist | `1` marks the launchd-run copy of the setup script that keeps the runner alive. Not meant to be set by hand. |
| `IPU_RUNNER_SRC` | `~/.iphone-use/runner` | Device runner sources setup builds (a repo checkout's `scripts/setup-runner.sh` uses its own `runner/`). Persisted only when not the default. |
| `IPU_RUNNER_REBUILD` | off | `1` makes the next setup ignore the recorded runner product and build again. |
| `IPU_EMBED` | on | `0` builds the device runner without the on-phone daemon. Persisted for the supervisor. |
| `IPU_EMBED_LIB` | `~/.iphone-use/runner/embed/libipu_embed.a` | The on-phone daemon library setup links into the runner (absolute path). A repo checkout builds it with `scripts/build-ios-embed.sh`; none found builds the plain runner. Persisted for the supervisor. |
| `IPU_DAEMON_HOST` | `127.0.0.1` | Where the daemon inside the runner listens on the phone; `0.0.0.0` lets other devices drive this phone through it (its token is still required). Persisted for the supervisor. |
| `IPHONE_USE_XCODE` | the selected Xcode | This phone's own `Xcode.app` (`iphone-use setup --xcode`), for a phone whose iOS needs a different Xcode than the Mac's default. |
| `IPHONE_USE_LEGACY_LAUNCH` | next to the binary, else the installed app | The `iphone-use-legacy-launch` helper that starts the runner on iOS 15/16. |
| `IPHONE_USE_DDI_BASE_URL` | Apple's | An `https://` mirror for the iOS 15/16 developer disk images setup downloads. |
| `IPHONE_USE_APP_SRC` | the release's `iphone-use-app.tar.gz` | A checkout to build the native iOS app from (`iphone-use setup-app`); see [Install the app](#install-the-app). |

**Installer and upgrades** (`install.sh`, the nightly job):

| Variable | Default | Purpose |
|---|---|---|
| `IPHONE_USE_NO_SETUP` | off | `1` (or `--no-setup`) skips the phone step on a first install; upgrades never run it. |
| `IPHONE_USE_SKIP_SKILL` | off | `1` leaves the agent skill untouched (a degraded install with no compatibility claim). |
| `IPHONE_USE_AUTO_UPDATE` | on | `0` (or `--no-auto-update`) turns the nightly auto-update job off, persistently; see [Upgrade](#upgrade). |
| `IPHONE_USE_AUTO_UPDATE_JOB` | set by `auto-update.sh` | `1` tells `install.sh` it runs under the nightly job (quiet, no browser). Not meant to be set by hand. |

**MCP server and CLI** (the client's `env` for `iphone-use-mcp`, or the shell):

| Variable | Default | Purpose |
|---|---|---|
| `IPHONE_USE_URL` | read from the LaunchAgent | The daemon to talk to (`http://127.0.0.1:44321`; a named instance's port). |
| `IPHONE_USE_TOKEN` | read from the LaunchAgent | The agent bearer (`IPHONE_USE_AGENT_TOKEN`'s value). |
| `IPHONE_USE_INSTANCE` | `default` | Which daemon/phone pair the CLI and MCP server address (`--instance` on the CLI). |
| `IPHONE_USE_OWNER` | `mcp-<pid>` | The `X-Phone-Owner` the MCP server and `flow run` send; the owner lease is per value. |
| `IPHONE_USE_MCP_TOOLS` | `all` | Which tools the MCP server lists and accepts: `core` (no developer tools), `readonly`, or a comma list; see [MCP server](#mcp-server). |
| `IPHONE_USE_MCP_STRUCTURED` | `slim` | `full` sends the daemon's whole JSON as `structuredContent`, `off` none. |
| `IPHONE_USE_MCP_PREWARM` | off | `1` lets the MCP server ask the daemon to pre-warm the runner when it starts; off so that discovery and idle conversations never wake a phone. |
| `IPHONE_USE_MCP_TOKEN` | *(none)* | With `iphone-use-mcp --listen`: the bearer HTTP clients must send; required off loopback. |

## Security

The daemon exposes live phone control over the network; treat its URL and password as
credentials.

- The password / cookie / bearer protects port `44321`. The runner's own `8100` and
  `9100` on the phone listen on every interface, but refuse (401, no work done) any
  request not signed with the token setup generates at each runner launch: HMAC-SHA256
  over the method, target, body, a timestamp and a one-time nonce. The token stays on
  the Mac (`<state dir>/runner-token`, 0600) and in the runner's test environment; it is
  never sent, so a captured request can be neither replayed nor altered. A runner
  launched without a token refuses everything.
- What signing does not do: encrypt. USB and the CoreDevice tunnel are private to this
  Mac; the iOS 15/16 LAN relay and `IPU_RUNNER_ALLOW_LAN=1` are plain HTTP, so screenshots,
  element trees and video are readable by anyone who can see that Wi-Fi traffic. Anyone
  who can read your user's files on the Mac can read the token.
- From outside the LAN, use `iphone-use remote` ([Control from anywhere](#control-from-anywhere-tailscale--cloudflare-tunnel))
  or your own authenticated HTTPS reverse proxy or VPN — never expose the runner's ports.
  The daemon serves plain HTTP, honours `X-Forwarded-Proto`, and sets an `HttpOnly` +
  `SameSite=Lax` session cookie (`Secure` behind HTTPS). A quick tunnel's address is
  public: anyone who learns it reaches the login page, so keep the password strong and
  turn the tunnel off when you do not need it (`iphone-use remote cloudflare off`).
- The owner lease (`X-Phone-Owner`) is coordination between cooperating sessions, not a
  security boundary.
- Do not leave payment apps, private chats, or 2FA screens open while exposing access.
  Stop the LaunchAgent when not in use.

### WARP / VPN

WARP and similar VPNs break the CoreDevice tunnel runner needs. `setup-runner.sh doctor`
detects it and `/agent/status` reports `device_state:"blocked"`,
`setup_blocked_on:"warp"`; neither changes your VPN — that is an operator decision, and
managed Macs need an administrator split-tunnel rule.

### CoreDevice proxy diagnostic

A responding SOCKS proxy can still interfere with a **new Wi-Fi tunnel**.
Issue [#313](https://github.com/leeguooooo/iphone-use/issues/313) reports one
macOS 27.0.1 / Xcode 27.0 / iOS 27.0.1 case; the comparison also involved a
current-user device-service refresh and USB bootstrap, so it does not isolate
SOCKS as the cause in every environment. A phone-specific DIRECT bypass did
not recover that case.

If USB works but unplugged fresh reads fail, an operator can make a bounded
comparison in System Settings → Network → each active service → Details →
Proxies: record the original settings, disable **only SOCKS**, keep HTTP/HTTPS
unchanged, and start the existing runner over USB with the phone unlocked.
Unplug and verify a fresh screen read and the expected screen after an action.
Restore every original proxy setting immediately after the comparison, even
if it failed, then repeat those unplugged checks. Do not delete pairing records,
restart root services, or leave proxies disabled as a presumed fix. These tools
do not change proxy/VPN settings automatically.

`drivable` and `transport` are cached observations, not proof that a new action
or unplugged tunnel works. A health refresh that exceeds its 15 s deadline now
revokes actionability without declaring the runner down or restarting it;
a completed probe can restore readiness. Code 74 alone proves neither an
unanswered passcode prompt nor a permanent Wi-Fi restriction. Keep the phone
unlocked, handle a prompt if one appears, and inspect the tunnel and runner log
if it is already authorized. Cold Wi-Fi startup in the reported environment
and an isolated SOCKS-only reproduction remain unverified.

A [v0.23.0 device validation](qa/2026-10-26-wifi-bootstrap.md) followed this diagnostic without a device-service refresh and verified wireless input after restoring SOCKS. It does not establish SOCKS-only causality or cold Wi-Fi startup.


### Recovering an incomplete named instance

If a named instance loses its LaunchAgents, setup can recover its target from
that instance's private `runner-product.json` (schema 1, v3 product key). An
explicit or plist-configured target still wins; other instances and the default
phone are never used as fallbacks. Missing or invalid records require an explicit
UDID. A missing daemon is reported before building or launching the runner, with
an instance-specific official installer command; doctor and resume give the same
recovery direction. The installer remains responsible for daemon credentials,
ports and LaunchAgents. If the phone is unavailable, connect it over USB, unlock
it and accept Trust if prompted; absence alone does not establish lost pairing.

## Development

```bash
cargo build --release --bin iphone-use --bin iphone-use-mcp
./scripts/make-app.sh                  # → ./iPhoneUse.app
./install.sh ./iPhoneUse.app           # sign, install, write the LaunchAgent (uses the worktree skill)

# or run the daemon without installing
IPHONE_USE_RUNNER_URL=http://127.0.0.1:8100 \
IPHONE_USE_RUNNER_MJPEG_URL=http://127.0.0.1:9100 \
IPHONE_USE_HOST=0.0.0.0 IPHONE_USE_PASSWORD=secret ./target/release/iphone-use serve
```

Release: `scripts/release.sh 0.6.8` bumps the crates, runs the release gate's tests, pushes the tag, waits for the release build and syncs the plugin marketplace (`--dry-run` to preview).

| Path | What lives there |
|---|---|
| `crates/server` | daemon: device control (WebDriverAgent protocol), MJPEG proxy, browser `/control`, agent API |
| `crates/server/src/setup` | the device-layer setup engine (`iphone-use setup-native`): doctor, build/sign/launch, relays, the launchd supervisor, status protocol. `scripts/setup-runner.sh` is only its entry point for launchd, the daemon and the installers |
| `runner/` | the device runner: XCTest UI-test bundle serving the control API and MJPEG on the phone |
| `crates/mcp` | `iphone-use-mcp`: MCP server, flow runner, registry client, `flow publish` / `report` |
| `crates/core` | shared auth helpers |
| `web/index.html` | browser client (MJPEG + `/control`) |
| `skills/iphone-use` | the agent skill the installer ships |
| `scripts/`, `deploy/`, `install.sh` | runner setup, packaging, LaunchAgent, bridge-shortcut generator |
| `docs/` | architecture, agent API reference, device setup pitfalls, flows research |

### Roadmap

- [x] Direct/runner element-tree control, Unicode text, label taps, on-device screenshots (component-validated on iPhone 17 / iOS 27; see [`docs/runner-setup.html`](runner-setup.html)).
- [x] MCP server; release binaries in CI with a one-line installer.
- [x] Deterministic flows, the official flow registry, publish/report loop.
- [ ] Record the direct-browser hardware acceptance matrix below.
- [ ] Make first-device setup, signing renewal, sleep/reconnect recovery, and multi-device selection understandable from the product UI.
- [ ] Revalidate every advertised command on real hardware.
- [x] Native iOS companion app with scan-to-connect pairing (`apps/ios`).
- [x] Per-request timing, and the first round of latency work driven by it (snapshot taps and settle read the tree once).
- [ ] Phase 2 authenticated device transport beyond the LAN (a controlled tunnel).
- [ ] A short demo of an agent driving the phone.

### Hardware acceptance boundary

The direct browser default is accepted only after all of these are observed on a real
iPhone:

1. On a Mac with no macOS privacy grants for the app, install, run runner setup, and keep runner up.
2. `/agent/status` reports `backend:"direct"`, `runner:true`, `runner_actionable:true`, `drivable:true` for the intended UDID.
3. `/phone` from another device shows a continuously updating picture; stopping the 9100 relay makes the UI report degraded/offline, not success.
4. Tap, drag, long-press, scroll, ASCII and CJK text through `/control` are each acknowledged and land exactly once.
5. `/agent/elements`, `/agent/screenshot`, `/agent/input` work through bearer auth, including with a failed runner endpoint; no command ever moves the Mac cursor.
6. `releasing → released → reconnecting → ready` is observed, plus lock/unlock, USB reconnect, Mac restart, runner renew/reinstall, and no silent target change on a multi-device Mac.
7. On an isolated network, record whether the phone's IP exposes unauthenticated `8100/9100`.

## Other documents

- [`agent-reference.md`](agent-reference.md) — the agent-facing reference (also served at
  `/agent/reference`): states, HTTP API, actions, flows.
- [`agent-task.md`](agent-task.md) — `/agent/task`: one goal handed to the daemon, on the
  Mac or on the phone itself.
- [`testing.md`](testing.md) — rerunnable test suites (`iphone-use test`).
- [`telemetry.md`](telemetry.md) and [`privacy.md`](privacy.md) — what leaves the Mac, and how
  to turn it off.
- [`security/`](security/centralized-scan-review.md) — the 2026-10-17 plugin-catalog scan
  review and the changes it led to.
- Historical, kept for the record and not maintained:
  [`measurements/`](measurements/agent-loop-ab-2026-10-07/README.md) (single calls vs one
  batch, 2026-10-07), [`promo/`](promo/README.md) (the promo film, recorded with v0.17.14)
  and [`discoverability/`](discoverability/README.md) (search and AI-discovery notes).

## Feedback

Rough edge? [Open an issue](https://github.com/leeguooooo/iphone-use/issues). AI agents
are explicitly invited: the bundled skill tells them to file structured issues (with the
user's consent) when the API misleads them, and to send flow problems to the
[registry](https://github.com/leeguooooo/iphone-use-flows/issues).

## License

[PolyForm Shield 1.0.0](../LICENSE). This project is source-available. Non-competing use, modification and distribution are permitted subject to the license; using the software to provide a competing product or service, including a free one, is prohibited. See [licensing scope and third-party notices](../LICENSING.md).

## Connect back to your Mac over the Internet (experimental)

Use the same signed Runner for ordinary USB/Wi-Fi launches and for manual launches away from the Mac. Build the Runner with the embedded daemon and install matching `iphone-use` and `iphone-use-mcp` executables side by side. Keep the Mac awake. This mode needs no VPS.

1. Use a stable HTTPS hostname you control with WebSocket upgrades. Avoid temporary tunnel names that can be reassigned. Forward only `/t/<32 lowercase hex digits>` to `http://127.0.0.1:44430`. Treat the TLS terminator as a controller. It can read traffic, send actions and forge replies on an established connection. It could even keep its side of the socket open after the Runner exits. Disable sensitive logging and rate-limit upgrades there. Never publish the local agent port 44431.
2. With the unlocked phone paired and reachable via Apple device services, stop the running Runner. Use a dedicated instance and the full installed UI test bundle identifier.

```sh
iphone-use remote --instance remote-mac connect-back pair --url https://phone.example.org --device "$UDID" --bundle-id "$RUNNER_BUNDLE_ID"
iphone-use remote --instance remote-mac connect-back serve
```

3. Leave the receiver running. Open the Runner icon on the unlocked phone, grant network access if prompted, then start the following command as your MCP client's stdio server.

```sh
iphone-use remote --instance remote-mac connect-back mcp
```

Check `phone_status` for `drivable` and read the screen before acting. Inspect the result after a dropped reply. The receiver never replays an action. A truncated response has an unknown outcome and requires a readback. It buffers finite replies up to 32 MiB. Multipart streams and invalid or oversized replies cancel only that request. Operation deadlines come from the caller.

The receiver and the phone both check an explicit method and route list. Use this path for interactive work such as app lookup, reading the screen, input and releasing control. Use a direct connection for login, account or daemon pairing, saved flow and app-note writes, home layout changes and all schedule commands, including enable/disable (PATCH). A paired launch does not start the scheduler. Each new enrollment has a separate state directory and cannot pick up jobs from an earlier pairing. Revoking access cannot undo actions already delivered to apps.

A host launch with a Runner token keeps the existing direct path. Quit the active Runner before switching. Manual sessions expire after five idle minutes unless a daemon hold is in effect. Clearing or expiring a hold restores normal idle checks. Only paired agent requests other than status checks count as activity. Tunnel pings and background daemon polling do not reset the clock. After a locked redial, unlock the phone to let the Runner read the protected enrollment again. A stopped Runner must be opened locally. Signing and renewal still require local setup.

### Pairing and revocation

- Keep the CLI, embedded daemon and Runner on matching builds. Each successful `pair` replaces the enrollment ID, tunnel key and Mac MCP bearer. Restart the receiver and MCP, then reopen the Runner. A fresh challenge verifies the phone on each connection before it can replace the previous socket. The upgrade uses a derived token, so a recorded upgrade alone cannot open a fresh session. Drafts before 037c3d28 sent the key through the TLS endpoint. Treat that key as exposed until re-pairing or revocation. Re-pair when upgrading. The Mac bearer stays on the Mac. The phone accepts only `/agent/` requests on this path and adds its own per-launch loopback credential.
- The `paired_snapshot` list only supports app lookup. Pair again locally to update names. Remote refresh reloads the saved list. Launching by explicit bundle ID on iOS does not consult the list, so a newly installed app can launch before the next pair. Live Apple device services still need a local connection.
- To unpair, stop the receiver, quit the Runner, connect locally and run `iphone-use remote --instance remote-mac connect-back forget`. The phone enrollment is cleared first. A failed transfer preserves the Mac pairing. Pair and forget operations are serialized across instances for the same Mac user. The Mac checks the current enrollment before clearing it. Coordinate handoffs across different Macs or users. The file check and the device write are separate operations. If interrupted after a device write, pair again to restore both copies, or finish revoking the Mac copy with `forget --local`.
- If the phone is lost or unavailable, use `iphone-use remote --instance remote-mac connect-back forget --local`. This revokes the Mac side without contacting the device. The running receiver checks for replacement or removal every second and stops. The device copy remains. Closing a separate compromised TLS endpoint or disabling its route is still necessary. Clear the old enrollment locally when the phone is available again.
