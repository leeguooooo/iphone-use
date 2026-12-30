---
name: iphone-use
description: Use when a task needs a real iPhone — operating iOS apps that have no API (Apple Health, banking, IM apps), exporting on-phone data, tapping/typing/scrolling on the phone, or taking phone screenshots. Replays saved per-app flows from the iphone-use-flows registry in one call and offers to save new ones after multi-step tasks. Drives the iphone-use daemon through its custom XCTest device runner, HTTP agent API or MCP server.
---

# iphone-use — drive a real iPhone

## Calling MCP tools

Use the exact tool name exposed by your client. In Claude Code's JavaScript
REPL, look up the entire name with brackets. A hyphen in `iphone-use` is
parsed as subtraction in dot notation, even with optional chaining.

```js
await tools["mcp__iphone-use__phone_instances"]({})
```

If your client lists a different prefix, use that exact key. In a native MCP
tool picker, call the listed tool directly. For
`ReferenceError: use__phone_instances is not defined`, correct the lookup and repeat only the inventory read. No
phone reconnect or reinstall is needed for this JavaScript error.

The [iphone-use](https://github.com/leeguooooo/iphone-use) daemon drives a
physical iPhone through its own XCTest device runner. This runner replaced
WebDriverAgent in v0.14.0; it does not use iPhone Mirroring. The HTTP interface
is WebDriverAgent-compatible (its `/wda/...` routes). It never touches the Mac's screen or
cursor. Use the HTTP API below or the bundled MCP server (`phone_*` tools); the
loop is the same. Details live in the reference: `curl -s -H "$AUTH"
"$HOST/agent/reference"` serves the copy that matches the running daemon
(sections below are named by heading; also
[docs/agent-reference.md](https://github.com/leeguooooo/iphone-use/blob/main/docs/agent-reference.md)).

```bash
HOST="${IPHONE_USE_URL:-http://127.0.0.1:44321}"
AUTH="Authorization: Bearer $IPHONE_USE_TOKEN"   # daemon password or IPHONE_USE_AGENT_TOKEN
MUTATION="X-Phone-Control: 1"                      # required on every state-changing POST
OWNER="X-Phone-Owner: <your-session-name>"          # MCP sends this for you
curl -s -H "$AUTH" "$HOST/agent/status"             # probe first; on failure follow recovery below
```

## The loop

1. **Probe.** If the user names a phone or multiple phones are installed, first
   use `phone_instances`, then pass that `instance` on every MCP read/action.
   For an explicit multi-phone preview, use `phone_thumbnails {"instances":["default","macmini/i13"]}`.
   It only reads cached frames. Clear missing images and check the target's current UI
   separately before acting. Do not reconnect to fill a blank tile.
   Omitted instance reports only the configured daemon, never all phones.
   A name like `macmini/i13` is a phone on another computer; run its recovery
   commands there, not here.
   `GET /agent/status` / `phone_status`. Screen reads and UI input
   require `drivable:true`; otherwise pause those operations and follow the recovery steps below.
   Paired metadata reads (`phone_home_layout`, `phone_apps`) and cached capability
   discovery do not require a running Runner. Use them without reconnecting or
   opening Home, and respect any private-hold refusal. A phone `released`
   after the last task comes back by itself: the next MCP phone tool
   (`phone_elements`, `phone_tap`, `phone_run_steps`, …) reconnects, waits, and
   answers `phone_not_ready` with what to do when a person must act (enter the
   passcode on the phone). Reconnect by hand once (`phone_reconnect`, with
   `wait_secs` to block until drivable or a blocker / `POST /agent/mode
   {"mode":"agent"}`) only when the user's current task needs the phone and no
   tool brought it back, never for a health check: each runner launch can make
   the operator type the passcode. If `owner` is another
   session, do not drive. → reference: *Phone states and recovery*

2. **Look for a saved flow first.** Entering an app — a `launch_app` response,
   or the first `/agent/elements` read in a newly entered app — carries a
   `registry` block listing the saved flows for it. If one does the task, run
   it with `phone_flow_run`: one call instead of dozens, no screenshots.
   `phone_flow_list` / `iphone-use-mcp flow list --app <bundle>` shows them
   all. Check `risk` and `compat` before running. → reference: *Flows*

   ```bash
   "$HOME/Applications/iPhoneUse.app/Contents/MacOS/iphone-use-mcp" flow run system/spotlight-search --input query=Health
   ```

3. **No flow? Hand a clear goal to Jev.** `phone_jev_run` /
   `iphone-use-mcp jev run --goal "…" [--app <bundle>]` runs a fast on-phone
   agent (TypeSafe's Jev picks each step, ~1–2 s/step, no model turns) and
   returns `done` / `blocked` with its step history. Confirm goals that send,
   pay or delete with the user first; check the end screen yourself.

4. **Otherwise act in batches, not taps.** Every call costs you a full turn;
   the phone takes ~0.5 s. Open the app with `launch_app`, read
   `GET /agent/elements` once, then send everything you can already see how to
   do as ONE batch (`POST /agent/actions` / `phone_run_steps`, up to 24 steps,
   `wait_for` after each screen change) with `observe:true` (MCP default): the
   reply carries the screen the batch ended on, so you decide the next batch
   without another read. If you will think between batches for more than a
   minute, `phone_hold` keeps the runner from being released. Single taps (element + snapshot, unique label,
   locator) are for exploring a screen you have not read yet; after three in a
   row the daemon says so (`batch_hint`).

5. **Verify** each step against your postcondition: MCP act tools observe by
   default (HTTP: `?return=delta`) and return the settled change in the same
   call; the settled screen is captured too, and `phone_screenshot` returns it
   instantly — look only when the text is not enough. `ok:true` means
   the action was sent, not that it achieved anything.
   → reference: *Reading results*

6. **Offer to save it.** When a response carries `flow_suggestion`, or you
   finish a multi-step task that no flow covered, **ask the user** whether to
   keep it as a flow. Only if they agree: get the draft
   (`phone_flow_draft(save_as=…)` / `flow draft --out …` /
   `GET /agent/flow/draft`), fix its `todo` list, validate it, and run the file
   once. Publishing opens a public PR, so ask again before
   `phone_flow_publish(confirm=true)`. → reference: *Saving a flow*

When the task is done, release the phone: `phone_release_owner` /
`POST /agent/owner {"release":true}`. That also stops the device runner right
away, so the phone leaves automation mode until the next task needs it. If a response carried `agent_focus`, the
phone is on Do Not Disturb for your session: tell the user, and releasing turns
it off again.

## First-failure recovery

Only recover a phone for an unfinished task that authorizes its use. For a
health check, report status and stop. Run host commands on the daemon's Mac,
not an unrelated remote MCP client.

1. `target_configured:false` with `recovery_owner:unconfigured` is an unselected
   target, not proof that connected
   phones are offline. `phone_instances` lists installed daemon instances,
   not paired phones. Inspect `xcrun devicectl list devices` and run
   `iphone-use doctor` yourself. Match the user's named phone; if several
   targets are plausible, ask which one. Never select by list order.
2. For a confirmed target, run `IPU_RUNNER_UDID=<UDID> iphone-use setup` (add
   `--instance NAME` for a named instance). Do not change another instance,
   use `--force`, clear a private hold, or take over another owner.
   `recovery_owner:external` means recovery belongs on the owning host; do not
   configure or restart a local runner for it. With an
   already configured phone, follow `setup_blocked_on`, `next_step` and
   `recovery`; reconnect once only when the task needs it, recovery_owner is
   `daemon`, and no blocker, handoff, or reconnect is in progress.
3. While setup is active, inspect progress/status without repeatedly restarting
   setup. For `trust`, distinguish computer pairing from certificate approval:
   the person confirms **Trust This Computer** on the phone if that prompt
   appears. For an untrusted Apple Development certificate in `setup_message`,
   the person uses **iPhone Settings > General > VPN &
   Device Management > the matching Apple Development certificate > Trust**.
   This is separate from **Trust This Computer**. If there is no certificate
   or prompt, inspect doctor output and runner logs; do not assume a popup
   exists or retry trust by restarting the runner.
4. Certificate trust may be followed later by a separate passcode or UI
   automation authorization. The person handles it only on the phone. Never
   ask for or type their passcode. Pause screenshots, elements, the live panel
   and other screen reads during sensitive input. A historical
   `needs_passcode_on_phone` blocker does not confirm a currently visible
   prompt. Wait for the person, then check `phone_status`; `drivable:true`
   is current readiness, not a guarantee that iOS will never ask again.
5. Once ready, re-read the current app/screen and resume the original task.
   Do not replay a prior mutation with an unknown outcome. If still blocked,
   retain the setup phase, blocker, message and relevant redacted logs.
   An iOS/SDK version warning alone does not establish incompatibility.

## Choose the shortest safe read

- For ordinary work use `phone_elements`. Narrow large trees with `query` and
  `limit`. A displayed #N is the full-tree index. Pair it with its own snapshot.
  Partial, hidden or bounded results cannot prove absence. Use
  `read_mode="bounded"` on a slow screen for diagnostics only.
- On a canvas or heavy web page, when screen capture is allowed, request
  `phone_elements(ocr="auto")` without filters. On an eligible AX failure it
  tries Vision once. `source="vision"` has normalized coordinates, no native
  references. Verify the app before acting. For a named target use
  `phone_tap_text`, which checks two frames. For a file use
  `phone_screenshot(inline=false)`.
- For repeated field redraws, `phone_type(text="…", paste=true)` replaces the
  phone clipboard. The new item expires after 30 seconds. The Runner
  briefly comes to the foreground, then returns to the original app. Get permission to overwrite it, use only
  non-sensitive single-line text and verify an empty, focused search field.
  Inspect the result before continuing. Never paste into an unknown target.
- For expiring tasks, confirm readiness before generating the time-limited
  item. `phone_reconnect(wait_secs=180)` returns observed phase offsets and
  elapsed time. An unconfirmed transition requires a status check, never a
  second automatic reconnect. Use `phone_status(wait_secs=60)` to watch
  without requesting a new connection.
- Serialize actions per device. In batches, use `wait_for` instead of fixed
  sleeps. No more than 24 steps or 60 seconds of waits. Scroll requires
  `x,y,dx,dy`. When a label fails, inspect suggestions before another tap.
- On restricted tool sets, use only the listed tools. `IPHONE_USE_MCP_TOOLS=drive`
  exposes a smaller interactive set. The full reference under *Examples for
  interactive sessions* covers gestures, flows, filtered reads, file handoff,
  metrics, owner handoff and HTTP examples.

## Hard rules

1. **`retry_safe:false` or `outcome_unknown` means do not replay.** The phone may
   already have acted. Read the screen first; never resend text, send, pay or
   delete blindly. The same applies to a failed flow. A fresh launch can return
   `app_launch_interrupted` after the terminate request was acknowledged; inspect
   `app_lifecycle` and current status before continuing, never replay the whole
   fresh launch. `launch_attempted` records an attempt, not verified delivery;
   a missing field does not mean false.
2. **`risk: side_effect` and destructive taps need the user's explicit OK** on
   the exact target and inputs (`confirm=true` / `--confirm`). Never operate
   payment or 2FA screens unattended.
3. **Text goes to whatever field has focus.** If a person is mid-chat, your words
   land in their message. Confirm the foreground app and the focused field first.
   In chat apps Return sends, and a `\n` in typed text is Return: send one line
   unless the user wants breaks. → reference: *Chat apps: multi-line messages*
4. **System alerts need the `alert` action.** Taps on alert buttons ACK but often
   do nothing. **Switches** need `perform toggle`. Verify the new
   `value` either way.
5. **One session per phone.** Send `X-Phone-Owner`. On `409 phone_owned`, wait;
   never take over unless the user says the other session is abandoned. Release
   your lease when done. `409 human_active` means a person is driving through a
   remote viewer: nothing was sent; wait `retry_after_ms`, re-read, continue.
   Reads never take the lease.
6. **Log in only through `phone_login` / `iphone-use auth login --bwu`.** It
   fills the user's own vault entry inside the daemon. Never ask for, type or
   repeat a password or code yourself; never sign up, change a password or pay.
   Face ID, a PIN, a code or a login `phone_login` cannot finish: stop, take
   `phone_hold(secs, private=true)` so nothing reads the screen meanwhile, ask the
   user with the host's question tool (plain text if there is none or it is
   unavailable right now) and wait, then clear the hold and re-read the screen. → reference:
   *When the person has to sign in*
7. **Saving and publishing are the user's call.** Ask before saving a flow, and
   ask again before publishing it or filing an issue. Both use their GitHub
   account.

A file the task needs on the Mac comes over by AirDrop and lands in
`~/Downloads` (reference: *Getting files from the phone to the Mac*).

If the screen changes under you (`app_changed`, a banner, a person using the
phone), stop and re-read before continuing the old plan. If the skill
disagrees with the live API, it is probably stale; see
reference: *Upgrade*. If something in iphone-use itself is broken or
confusing, offer to file an issue (reference: *Filing issues*).
