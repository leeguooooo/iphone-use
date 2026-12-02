# iphone-use device runner

The runner is the iphone-use device service. It replaces WebDriverAgent: `scripts/setup-runner.sh`
builds it, installs it on the phone, keeps it running under the KeepAlive supervisor and points the
daemon at it (see [Managed by setup-runner.sh](#managed-by-setup-runnersh)). It is a lean XCTest
runner that runs as one long-lived XCTest method (`RunnerTests.testServe`) and serves two things
on the phone:

- **port 8100**: an HTTP/1.1 API. It answers every WebDriverAgent route the daemon's `RunnerClient`
  (`crates/server/src/runner.rs`) uses, with the same shapes, so `IPHONE_USE_RUNNER_URL` can point at
  it unchanged. It also has a few native routes.
- **port 9100**: an MJPEG screen stream in runner's wire format, read by the daemon's `MjpegSplitter`.

Both ports are runner's, so existing relays (`iproxy`, socat) and daemon config work as they are.

What makes it faster than runner:

- **Tree reads ask for less.** `/source` and every element find call the private `XCAXClient_iOS
  requestSnapshotForElement:attributes:parameters:error:` with only nine attributes: ElementType,
  Identifier, Label, Value, PlaceholderValue, Frame, Enabled, Selected and Focus. It never computes
  `isVisible`, `isAccessible` or `isHittable`, which cost extra AX round trips per node.
  - When the AX server rejects a deep request, it retries down a depth ladder (64, 56, 40, 24, 12)
    and remembers the depth that worked for each pid.
  - Nodes cut off by the depth cap are fetched again from their own root, up to 8 extra requests.
- **Element lookups need no XCUI queries.** Finds evaluate runner's locator strategies against that
  same tree. Element reads re-snapshot just the one element, through the live accessibility
  element kept for it.
- **No quiescence.** Every XCTest idle wait is turned into a no-op when the runner starts:
  `XCUIApplicationProcess waitForQuiescence…`,
  `XCAXClient_iOS waitForQuiescenceOnAllForegroundApplicationsAsPreEvent:` and
  `XCUIApplication _waitForQuiescence…`. Public-API fallbacks also run inside
  `_performWithInteractionOptions:` with the pre-event and post-event skip bits set.
- **Direct event synthesis.** Taps, W3C actions, element gestures and typing are built as
  `XCSynthesizedEventRecord` + `XCPointerEventPath`. No element query or snapshot happens first.

## Layout

```
runner/
  build.sh                         build-for-testing (generic device, or --device <udid>), prints the .xctestrun
  ci-check.sh                      CI gate: unit check, unsigned build, names setup/uninstall rely on
  unit-check.sh                    Mac-side unit check of the device-independent logic (no device)
  unit-check/                      its test driver and IPURBridge stub
  IPhoneUseRunner/project.yml      XcodeGen spec (the generated .xcodeproj is checked in)
  IPhoneUseRunner/IPhoneUseRunner.xcodeproj
  IPhoneUseRunner/IPhoneUseRunnerUITests/  the UI-test bundle (no host app), product name iPhoneUse
    RunnerTests.swift    testServe, dispatch, native routes
    RunnerRoutes.swift      WebDriverAgent-compatible routes
    RunnerElements.swift element tree, locators (predicate / class chain / …), id registry
    RunnerActions.swift  W3C pointer actions → touch paths
    RunnerMJPEG.swift    MJPEG server
    RunnerHTTP.swift     HTTP/1.1 server (NWListener), envelopes, errors
    IPURBridge.h/.m      private XCTest API (AX snapshot, event synthesis, screenshots, lock state)
    IPURImageCodec.h     screenshot resize + re-encode (ImageIO; also compiled by unit-check.sh)
scripts/runner-compat.py           host-side runner compatibility check (every RunnerClient route + MJPEG)
scripts/runner-smoke.py            host-side smoke test / benchmark of the native routes
scripts/runner-home-check.py       device regression: Home must foreground SpringBoard, preserving the app
```

The phone gets exactly one app, **iPhoneUse-Runner** (bundle id `<PRODUCT_BUNDLE_IDENTIFIER>.xctrunner`;
`com.leeguoo.iphone-use.runner.xctrunner` for `build.sh`, the team-derived `IPU_RUNNER_BUNDLE_ID` for setup).
It is the process that serves both ports. When the ready listener comes up it logs
`ServerURLHere->http://<wifi-ip>:8100<-ServerURLHere`, the marker setup waits for.

## Protocol

- **Every request is signed** (port 8100 and the 9100 video stream alike). Both listen on every
  interface of the phone, so the runner refuses, with 401 and no work done, anything without
  `Authorization: IPU-HMAC-SHA256 ts=<unix secs>, nonce=<hex>, sig=<hex>`, where `sig` is the
  HMAC-SHA256, keyed with this launch's token, of
  `ipu-runner-v1\nMETHOD\nTARGET\nts\nnonce\nhex(sha256(body))` (TARGET = the request target
  as sent, path plus `?query`). A nonce is accepted once, and only within 15 minutes of the
  phone's clock. The token comes from `IPU_RUNNER_TOKEN` in the test environment; setup generates
  a new one at every launch and keeps it in `<state dir>/runner-token` (0600). A runner started
  without one refuses everything. Reference implementations: `RunnerAuth` (RunnerHTTP.swift),
  `crates/core/src/runner_auth.rs`, `scripts/runner_auth.py`.
- HTTP/1.1, one request per connection (`Connection: close`). Request bodies are JSON objects.
- Commands are handled one at a time on the main thread. A serial command queue hands each one to
  main with `main.sync`, so no second command can start while one runs.
- `GET /status` and `GET /wda/locked` (with or without a session) are answered on the transport
  queue instead. The daemon's health probes therefore never wait behind a slow command. `/status`
  reports `busy` / `busyMs` while a command runs.
- Success: `200 {"value": <result>}`, runner's envelope. `/status` and `POST /session` also carry a
  top-level `sessionId`.
- Error: `4xx/5xx {"value": {"error": "<code>", "message": "<text>"}}`, using runner/W3C codes:
  - `invalid argument`, `invalid selector` (400)
  - `no such element`, `stale element reference`, `no such alert`, `unknown command` (404)
  - `unknown error` (500)

  RunnerClient detects missing alerts and elements by the `404 Not Found` status.
- Every response carries `Server-Timing: runner;dur=<ms>` (time spent in the runner).
- Coordinates are screen points, the same space as runner `rect` values.

### WebDriverAgent-compatible routes

Every route works with or without a `/session/:sid` prefix, and any `:sid` is accepted. The runner
has one fixed session id per launch.

| Method | Path | Notes |
|---|---|---|
| GET | `/status` | `{ready, sessionId, message, state, os, build, …, mjpeg: {achievedFps, …}}`, answered off-main |
| POST | `/session` | `{value: {sessionId, capabilities}, sessionId}`. Capabilities are ignored, except `bundleId`, which activates that app. |
| GET, DELETE | `/session/:sid` | session info / no-op |
| GET, POST | `/session/:sid/appium/settings` | Accepted and echoed. `mjpegServerFramerate`, `mjpegScalingFactor` and `mjpegServerScreenshotQuality` drive the MJPEG stream. |
| GET | `/source?format=json[&excluded_attributes=…]` | runner node shape; `excluded_attributes` is ignored, since the expensive attributes are never computed |
| GET | `/screenshot` | base64 PNG. `?max_side=<px>&format=jpeg&quality=0.7` shrinks and encodes on the phone (off main); the `X-IPU-Image-{Width,Height,Source-Width,Source-Height,Scale,Format}` headers describe the result, and their absence means a runner without this support |
| GET | `/session/:sid/window/size`, `/window/rect` | points |
| POST | `/session/:sid/actions` | W3C actions, details below |
| POST | `/session/:sid/elements`, `/element` | `using`: `accessibility id`, `id`, `name`, `class name`, `predicate string`, `class chain`, `link text`, `partial link text` |
| POST | `/session/:sid/element/:id/elements`, `/element/:id/element` | searches the element's freshly re-read subtree |
| POST | `/session/:sid/element/:id/click` | synthesized tap at the centre of the freshly read frame |
| GET | `/session/:sid/element/:id/rect` | fresh frame |
| GET | `/session/:sid/element/:id/attribute/:name` | `value`, `label`, `name`, `type`, `rawIdentifier`, `placeholderValue`, `enabled`, `visible`, `focused`, `accessible`, `selected`, `rect`, plus the `wd*` aliases |
| GET | `/session/:sid/element/:id/{text,displayed,enabled,selected,name}` | |
| POST | `/session/:sid/element/:id/value` | Body is `{text}` or `{value: […]}`. Bare `value` on a PickerWheel or Slider adjusts it, as runner does; otherwise the runner focuses the element and types. |
| POST | `/session/:sid/element/:id/clear` | focuses the element, then deletes its value's length in characters |
| GET | `/session/:sid/element/active` | focused element, or 404 `no such element` |
| POST | `/session/:sid/wda/element/:id/{touchAndHold,doubleTap,twoFingerTap,tap,pinch,rotate,scrollTo,forceTouch,swipe,scroll}` | synthesized; see the notes below |
| POST | `/session/:sid/wda/pickerwheel/:id/select` | `{order: next\|previous, offset}`; taps above or below the centre, then waits for the value to change |
| POST | `/session/:sid/wda/pressButton` | `{name: home\|volumeUp\|volumeDown}` |
| POST | `/session/:sid/wda/homescreen` | Home |
| POST | `/session/:sid/wda/apps/launch`, `/wda/apps/activate` | `{bundleId}` → `XCUIApplication.activate()` |
| GET | `/session/:sid/wda/apps/list` | `[{bundleId, pid}]`, foreground app first; only SpringBoard on the Home Screen |
| GET | `/session/:sid/wda/activeAppInfo` | `{pid, bundleId, …}` |
| POST | `/session/:sid/wda/keys` | `{value: [text]}` into the focused element |
| POST | `/session/:sid/wda/keyboard/dismiss` | `{keyNames}`: taps the first matching key on the keyboard; no keyboard is a no-op |
| POST | `/session/:sid/url` | `{url}`. iOS 16.4+ uses `XCUIDevice.system.open`; older versions type it into Safari. |
| GET | `/wda/locked`, `/session/:sid/wda/locked` | `SBGetScreenLockStatus` (as runner), answered off-main |
| POST | `/session/:sid/wda/lock`, `/wda/unlock` | lock button / Home presses until open; 409 `passcode_required` (nothing pressed) when a passcode is set |
| GET | `/session/:sid/alert/text`, `/wda/alert/buttons` | 404 `no such alert` when no alert is open |
| POST | `/session/:sid/alert/accept`, `/alert/dismiss` | `{name?}`. Without a name, accept presses the last button and dismiss the first. |

#### W3C actions

- **Pointer sources** (touch, mouse and pen are all treated as touch): `pointerMove` (with origin
  `viewport`, `pointer` or an element reference, which is relative to the element's centre),
  `pointerDown`, `pause`, `pointerUp` and `pointerCancel`.
- **Down-to-up paths.** Each `pointerDown…pointerUp` becomes one touch path. Moves while the
  pointer is down keep timed endpoints for XCTest interpolation; pauses pin the finger until their end. A down/up with no time between them
  is held for 50 ms, so iOS sees a tap.
- **Multiple sources** become concurrent fingers in one event record.
- **Key sources:** the `keyDown` values are typed. WebDriver private-use keys map to
  `XCUIKeyboardKey`:
  - `` → delete
  - `` / `` → return
  - `` → escape
  - `` → space
  - `` → tab
  - arrows → arrow keys
  - `` → forward delete

#### Locators

- **Searched tree.** Every locator runs over the foreground app's tree. If nothing matches and
  SpringBoard is also active (a banner, a system sheet), SpringBoard's tree is searched too.
- **`accessibility id` / `id` / `name`** match the identifier or the label, like XCUI identifier
  matching.
- **`predicate string`** is an `NSPredicate` evaluated per node. It accepts runner's attribute names:
  - `type`, `name`, `label`, `value`, `identifier`/`rawIdentifier`, `placeholderValue`
  - `enabled`, `visible`, `accessible`, `focused`, `selected`, `hittable`
  - `rect`/`frame`/`wdRect`
  - the `wd*` and `is*` aliases

  `visible` and `hittable` are geometric: a non-empty frame that intersects the screen.
- **`class chain`** supports:
  - `/`-separated steps
  - `**`, a type or `*`
  - `[n]` and `[-n]`
  - `` [`predicate`] `` and `[$descendant predicate$]`

  An index applies to the whole step's match list, as in the XCUI query runner builds.
- `xpath` is not supported and answers 400 `invalid selector`. The daemon never sends it.

#### Element ids

- **Format.** Element ids are UUIDs, returned as `{"ELEMENT": id, "element-6066-…": id}`.
- **Registry.** The runner remembers the last 4000 ids.
- **Fresh reads.** Reading or acting on an id re-snapshots that element. An element that is gone
  answers 404 `stale element reference`.

### Native routes

| Method | Path | Body / query | `value` |
|---|---|---|---|
| GET | `/source` | `?max_depth=N` `?max_nodes=N` (default 5000) `?extension_calls=N` `?backend=xcui` | foreground tree, runner node shape |
| POST | `/tap` | `{x, y}` | `null` |
| POST | `/swipe` | `{x1, y1, x2, y2, duration_ms?}` (default 300) | `null` |
| POST | `/longpress` | `{x, y, duration_ms?}` (default 1000) | `null` |
| POST | `/type` | `{text, frequency?}` | `null` |
| POST | `/home` | | `null` |
| POST | `/launch` | `{bundle}` | `{bundle, pid}` |
| GET | `/apps/active` | | `{bundleId, pid, activePids}` |
| GET | `/alert` | | `{text, buttons, pid}` or 404 |
| POST | `/alert` | `{button}` | `{tapped}` |
| GET | `/window/size` | | `{width, height}` |
| POST | `/wda/keepawake` | `{secs}` (0 stops, at most 900) | `{active, remainingMs, beats, skippedLocked, locked, passcodeEnabled, autoLockSecs, autoLockNever, …}`, answered off-main; `autoLockSecs` is the Auto-Lock setting from ManagedConfiguration `maxInactivity` (Never is `2147483647`, with `autoLockNever:true`), absent when it cannot be read. `passcodeEnabled` is SpringBoard's "passcode required now": `false` on an unlocked phone even when a passcode is set (seen on iOS 15.4.1), so it means "no passcode" only together with `locked:true` |
| GET | `/wda/keepawake` | | the same, without changing the deadline |
| POST | `/shutdown` | | ends `testServe` |
| POST | `/daemon/pair-code` | | `{code, port}`: a one-time pairing code from the on-phone daemon, answered off-main; 503 when the daemon is not linked or not serving |

### Foreground process proof

The AX active-app list may include a PiP keep-alive or status-strip process
instead of the visible app. Selection uses distributed screen hit tests,
not list order: three agreeing points take the fast path; otherwise a
candidate must own at least five of nine points. SpringBoard is eligible when
the hits prove Home. Unknown PIDs, missed probes, errors and ties never become
evidence for the first candidate. The proven root is cached only within the
current command and is forgotten on mutation/invalidation.

Source and live element-tree reads require a positive proven PID. An AX root
or public-XCTest fallback belonging to another PID is refused with
409 foreground_unproven; no SpringBoard tree is substituted. The daemon
preserves that named refusal and leaves the healthy Runner alone, without
source retries, alert probes or session rebuilding. Bring the intended app
fully forward or close the floating overlay before reading again.

### `/source` node shape

```json
{"type": "XCUIElementTypeButton", "label": "OK", "name": "ok-button", "value": null,
 "rawIdentifier": "ok-button", "placeholderValue": null,
 "rect": {"x": 20, "y": 100, "width": 80, "height": 44},
 "isEnabled": "1", "isFocused": "0", "children": [ ... ]}
```

- `name` is the identifier when there is one, otherwise the label.
- Fields with no value are JSON `null`.
- `children` is left out when a node has none.
- `isVisible`, `isAccessible` and `isHittable` are never emitted. The daemon treats a missing
  `isVisible` as unknown.

These response headers describe the read:

- `X-IPU-Backend`: `private-ax` or `xcui-snapshot`
- `X-IPU-Node-Count`
- `X-IPU-Depth`
- `X-IPU-Truncated`
- `X-IPU-Extension-Calls`
- `X-IPU-Pid`

The foreground app is picked from the AX client's `activeApplications`:

1. If exactly one non-SpringBoard app is active, that app is used.
2. If several are active, the runner hit-tests the screen centre.
3. Otherwise SpringBoard is used.

## MJPEG stream (port 9100)

The format is runner's:

- The server answers any request with `HTTP/1.0 200 OK` and `Content-Type:
  multipart/x-mixed-replace; boundary=--BoundaryString`.
- Each frame follows as `--BoundaryString\r\nContent-type: image/jpg\r\nContent-Length:
  N\r\n\r\n<jpeg>\r\n`.

How it captures:

- **Settings.** The defaults are runner's: 10 fps, 100 % scale, quality 25.
  `POST /appium/settings` changes `mjpegServerFramerate` (1–60), `mjpegScalingFactor` (% of native
  pixels) and `mjpegServerScreenshotQuality` (%). The daemon sets 30 / 50 / 60.
- **Only while watched.** Capture runs only while at least one client is connected. The capture
  thread exits when the last client leaves, so an unwatched stream costs nothing.
- **Off the main thread.** Frames are captured on a dedicated thread and never block command
  handling. A client still sending the previous frame skips the current one, so a slow viewer gets
  fewer frames instead of growing latency.
- **Capture path, fastest first:**
  1. `XCUIDevice.screenDataSource requestScreenshotWithRequest:withReply:` with an
     `XCTScreenshotRequest` that asks testmanagerd for a JPEG at the requested quality. This is the
     path runner's `FBScreenshot` uses. The device has no scaled-capture API, so scaling happens next.
  2. `XCUIScreen screenshotWithEncoding:options:` with the same JPEG encoding.
  3. The public `XCUIScreen.main.screenshot()` PNG, re-encoded.

  The runner scales with an ImageIO thumbnail (`kCGImageSourceThumbnailMaxPixelSize`) and
  re-encodes at the same quality. At 100 % scale the device JPEG passes through untouched.
  A path that fails outright is not retried. A 2 s timeout only skips to the next path for that
  frame.
- **Measured fps.** `/status` reports `mjpeg.achievedFps`, `capturePath`, `lastCaptureMs` and
  `lastFrameBytes`. `scripts/runner-compat.py` also measures fps from the client side.

  **Achieved fps:** 27–28 fps on an iPhone 13 over USB with the daemon's 30 / 50 / 60 settings
  (`runner-compat.py`, first hardware run).

### H.264 (`GET /h264` on the MJPEG port)

`RunnerH264.swift` encodes the screen on the phone with VideoToolbox, so the daemon can pass it
straight to viewers instead of decoding MJPEG and re-encoding it on the Mac. It shares the MJPEG
port (no extra relay): a request for `/h264?mode=performance` (or `quality`) gets the H.264
stream, anything else gets MJPEG. `fps`, `scale`, `kbps`, `gop` (keyframe fallback, seconds)
and `skip=0` override the mode's preset.

| Mode | Scale | fps | Bitrate | Profile | Keyframe fallback |
|---|---|---|---|---|---|
| `performance` (default) | 50 % | 30 | 1.5 Mbit/s | Main | 10 s |
| `quality` | 100 % | 60 (capture-bound, ~50) | 10 Mbit/s | High | 10 s |

- **Capture.** The same testmanagerd paths as MJPEG. A capture thread hands the newest encoded
  capture to a decode+encode thread (latest wins), which decodes it once by ImageIO at the
  requested scale into a pooled BGRA `CVPixelBuffer`; overlapping the two is what lets quality
  mode run at full size near capture speed.
- **Unchanged screens are skipped.** A capture with the same bytes as the previous one is
  neither decoded nor encoded; a heartbeat frame still goes out every second (the daemon closes a
  viewer after 8 s of silence). `/status` reports the skipped share as `h264.skippedRatio`.
- **Encoder.** H.264 (Main or High), real-time, no frame reordering, average bitrate `kbps` with
  bursts capped at 1.5×. Keyframes on demand, with a fallback interval (`gop`). One encoder
  serves every client and runs only while one is connected. VideoToolbox writes no VUI
  bitstream restriction, so decoders would buffer up to a DPB of frames; the daemon rewrites each
  SPS to declare zero reordering (`crates/server/src/h264sps.rs`).
- **Encoder fallback.** Not every encoder takes every size: the iPhone X (A11, iOS 16) accepted a
  full-size 1124×2436 session and never emitted a frame. An encoder that reports an error, or has
  taken 3 frames over 1 s and produced none, is replaced by a cheaper one: long side 1920, then
  Main at 30 fps, then long side 1280. The step a mode needed is kept for the runner's life;
  `/status` reports it as `h264.encodeLevel` with `encodedWidth`/`encodedHeight`. The daemon
  also falls back to the other mode when a stream yields no frame in 3 s.
- **Framing.** An HTTP/1.0 header block with `X-Video-Format: iphone-use-h264-annexb-v1`, then
  `[u32 BE length][u8 flags][u64 BE pts µs][Annex-B access unit]` per frame — the daemon's own
  `/agent/h264` framing. Flags: bit 0 keyframe (SPS + PPS in band), bit 1 the content band is one
  flat colour (an app hiding its screen from capture; the daemon uses it for `capture_redacted`
  and strips it before forwarding).
- **Keyframes on request.** Any byte the client sends asks for a keyframe, so one upstream
  connection serves viewers that join later. A new client waits for the next keyframe; a client
  still writing the previous frame drops the current one and gets a fresh keyframe.
- **`/status`** reports `h264.mode`, `achievedFps`, `achievedKbps`, `captureMs`, `decodeMs`,
  `encodeMs`, `keyframeSeconds`, `skipUnchanged`, `skippedRatio`, `encodeLevel`, `encodedWidth`
  and `encodedHeight`.

Measured on an iPhone 13 over USB (30 fps, 50 % scale), same runner:

| | fps | still screen | scrolling |
|---|---|---|---|
| MJPEG, quality 60 | 28.3–28.7 | 11.8 Mbit/s | 12.7 Mbit/s |
| H.264, 2500 kbps | 28.3 | 0.38 Mbit/s | 1.7 Mbit/s |

Through the daemon, passthrough runs at 28.2 fps and ~1.9 Mbit/s while scrolling with the daemon
at 0.4 % CPU, against 6.7 % for the Mac re-encode of the MJPEG stream.

The two modes on an iPhone 17 Pro Max over USB, Settings list, 12–15 s per row. The first row
is the encoder before modes (2 s keyframes, every frame encoded), from the same runner via
`gop=2&skip=0&kbps=2500`:

| | still screen | scrolling | fps (scrolling) |
|---|---|---|---|
| before modes, 50 % | 0.14 Mbit/s | 2.3 Mbit/s | 27 |
| `performance` | 0.04 Mbit/s (96 % of captures skipped) | 1.5 Mbit/s | 26–27 |
| `quality`, 1320×2868 | 0.10 Mbit/s | 5.7–6.0 Mbit/s | 48–50 |

Quality ran at 39 fps before capture and decode+encode were overlapped. Through the daemon the
daemon used 0.0–0.4 % CPU in every case, and elements, screenshot and tap+delta took the same
time with a quality viewer connected as with none.

## Build

```bash
runner/build.sh                                      # signed when ASC credentials exist, else unsigned
runner/build.sh --unsigned                           # compile check only (CODE_SIGNING_ALLOWED=NO)
runner/build.sh --device 00008110-0002346211A0401E   # signed, and registers that device in the team
runner/unit-check.sh                                 # Mac-side unit check, no device needed
```

`build.sh` runs `xcodebuild build-for-testing` into `runner/build/DerivedData`. The destination is
`generic/platform=iOS`, or `id=<udid>` with `--device`. Its last stdout line is the produced
`.xctestrun`, for example
`runner/build/DerivedData/Build/Products/IPhoneUseRunner_iphoneos27.0-arm64.xctestrun`.

Signing:

- The build signs with team `6ZPXG4KVVS`, automatic signing, through the App Store Connect API key.
- The key comes from `IPU_RUNNER_ASC_KEY_PATH`, `IPU_RUNNER_ASC_KEY_ID` and `IPU_RUNNER_ASC_ISSUER_ID`. If those are
  unset, the script reads them from `~/Library/LaunchAgents/com.leeguoo.iphone-use.runner.plist`.
- Without them it falls back to an unsigned compile check.
- `--device` adds `-allowProvisioningDeviceRegistration`, so the provisioning profile includes
  that phone. It builds only; nothing is installed or launched.
- If the profile was regenerated, a stale profile path in DerivedData can fail the next build.
  Delete `runner/build/DerivedData` and build again.
- The key values are never printed. Build logs go to `runner/build/build-{signed,unsigned}.log`.

After editing `project.yml`, regenerate the project with
`(cd runner/IPhoneUseRunner && xcodegen generate)` and commit the result.

## Managed by setup-runner.sh

This is how every install runs the runner; the manual steps below are for development.

- **Sources.** `install.sh` lays `runner/` down at `~/.iphone-use/runner` (from a local checkout,
  or the release asset `iphone-use-runner.tar.gz`, checked against its `.sha256`). A repo
  checkout's `scripts/setup-runner.sh` builds its own `runner/`; `IPU_RUNNER_SRC` overrides both.
  Sources must be owned by the user and not writable by others.
- **Build.** `xcodebuild -project …/IPhoneUseRunner.xcodeproj -scheme IPhoneUseRunner
  -destination platform=iOS,id=<udid> -derivedDataPath <state>/runner-build
  DEVELOPMENT_TEAM=<team> PRODUCT_BUNDLE_IDENTIFIER=<IPU_RUNNER_BUNDLE_ID> build-for-testing`, signed
  through the Xcode account or the `IPU_RUNNER_ASC_*` API key, exactly as WebDriverAgent was. Each
  instance has its own `runner-build/`.
- **Launch.** `xcodebuild -destination platform=iOS,id=<udid> test-without-building -xctestrun
  <state>/runner-build/Build/Products/IPhoneUseRunner_iphoneos<sdk>-arm64.xctestrun
  -only-testing:IPhoneUseRunnerUITests/RunnerTests/testServe`, from the state directory. That
  argv is the runner's process identity for stop/pause/status and uninstall.
- **Reuse.** The verified product is recorded in `<state>/runner-product.json`, keyed on the
  source hash, signing identity, device and Xcode/SDK; a matching reconnect skips the build.
  `IPU_RUNNER_REBUILD=1` forces one.
- **On-phone daemon.** When a `libipu_embed.a` is found, the build adds
  `OTHER_LDFLAGS=$(inherited) -force_load <lib> -framework Security -framework SystemConfiguration`
  (see [The on-phone daemon](#the-on-phone-daemon)); the library's sha256 is part of the reuse key.
- **Unchanged.** Relays (8100/9100, now `iphone-use relay`), the KeepAlive supervisor and its label, lock wait and
  backoff, trust/DDI/automation blockers, the status file the daemon reads, and every `IPU_RUNNER_*`
  variable keep their names and behaviour.

## The on-phone daemon

The runner can host the whole iphone-use daemon (`crates/ios-embed`, a static library that wraps
`server::boot::serve_embedded`). It serves the agent API on the phone's own `127.0.0.1:8787`,
against this runner, so the iPhone app on the same phone can hand it a goal with no Mac in the
request path. `RunnerDaemon.swift` looks the entry points up with `dlsym`: a runner built without
the library starts and serves exactly as before, with `daemon.linked: false` in `/status`.

- **Library.** Setup links the first of: `IPU_EMBED_LIB` (absolute path);
  `<runner sources>/embed/libipu_embed.a`, which the release ships in `iphone-use-runner.tar.gz`
  and `install.sh` lays down at `~/.iphone-use/runner/embed/`; in a repo checkout, the output of
  `scripts/build-ios-embed.sh` (built by an interactive setup into `<repo>/target`; the KeepAlive
  supervisor never runs cargo and links the last build). `IPU_EMBED=0` opts out. No library is
  not an error: setup logs one line and builds the plain runner. The library's content hash is in
  the product cache key, so a new library rebuilds and an unchanged one reuses the product.
- **Credentials.** Setup generates, once per instance, a daemon token (64 hex) and a password and
  keeps them in `<state dir>/phone-daemon-token` and `phone-daemon-password` (0600). Every launch
  passes them as `TEST_RUNNER_IPU_DAEMON_TOKEN` / `TEST_RUNNER_IPU_DAEMON_PASSWORD` (the iOS 15/16
  launcher forwards `IPU_DAEMON_*`), plus `TEST_RUNNER_IPU_DAEMON_HOST` when `IPU_DAEMON_HOST` is
  set (`0.0.0.0` lets other devices drive this phone; unset is loopback). Nothing logs them.
  `IPU_DAEMON_PORT` (runner environment, default 8787; `0` turns the daemon off) is the port.
- **Status.** `GET /status` carries `daemon: {linked, state, port, error}` (`state`:
  `not_started`, `serving`, `failed`). The Mac daemon reports the last one as `phone_daemon` in
  `/agent/status` (`null` while the runner is down or says nothing).
- **Pairing the app.** `POST /daemon/pair-code` mints a one-time code from the embedded daemon's
  own pairing, in-process (it works although that daemon only listens on loopback: the app on the
  same phone is its client). The Mac exposes it as `POST /agent/phone-daemon/pair` (agent bearer
  or signed-in browser, plus `X-Phone-Control: 1`), answering
  `{link: "iphoneuse://pair?u=http%3A%2F%2F127.0.0.1%3A8787&c=<code>", svg, port, expires_in_secs}`;
  the web page's scan dialog shows it as a QR under 「配对本机 Agent」. The code is valid for five
  minutes and redeems once at the phone's `POST /pair`.
- **By hand.** `IPU_EMBED_LIB="$(scripts/build-ios-embed.sh | tail -1)" runner/build.sh …`, then
  launch with `TEST_RUNNER_IPU_DAEMON_TOKEN` set as above.

## Run on a device

```bash
XCTESTRUN="$(runner/build.sh --device <udid> | tail -1)"
export IPU_RUNNER_TOKEN="$(openssl rand -hex 32)"   # the scripts sign with it
TEST_RUNNER_IPU_RUNNER_TOKEN="$IPU_RUNNER_TOKEN" \
xcodebuild test-without-building -xctestrun "$XCTESTRUN" -destination "id=<udid>" \
  -only-testing:IPhoneUseRunnerUITests/RunnerTests/testServe
iproxy 8100 8100 & iproxy 9100 9100 &      # host → device; or the existing runner relays
python3 scripts/runner-compat.py           # every RunnerClient route + MJPEG; read-only by default
python3 scripts/runner-smoke.py --runs 5   # timing of the native routes
```

- **Pointing the daemon at it.** Set `IPHONE_USE_RUNNER_URL=http://127.0.0.1:8100`. The MJPEG URL
  stays `:9100`.
- **Other ports.** Set `TEST_RUNNER_IPU_RUNNER_PORT=…` and `TEST_RUNNER_IPU_RUNNER_MJPEG_PORT=…` on
  the `xcodebuild` command. xcodebuild strips the `TEST_RUNNER_` prefix. MJPEG port `0` turns the
  stream off.
- **Screen-changing checks are opt-in.** `runner-compat.py` takes `--mutate` (Home, Settings,
  swipes, a cell click), `--tap X Y`, `--keys TEXT`, `--url URL` and `--lock`.
- **Home behavior.** All three Home routes send the Home button event once, preserving dismissal
  of folders and system overlays. If SpringBoard is still absent after 0.8 seconds, they activate
  it once and verify foreground arrival for up to two seconds. Errors are reported, not replayed.
- **Home regression.** Run `python3 scripts/runner-home-check.py` on an unlocked device with
  no other session driving it. It exercises `/home`, `/wda/homescreen` and `/wda/pressButton`
  from Calculator, checks SpringBoard is actually in front, repeats Home while already there,
  and checks Calculator keeps its process. A successful HTTP response alone does not pass.
  Foreground lookup failures during a switch are polled for up to four seconds; actions
  are never retried. Run `python3 scripts/test-runner-home-check.py` for device-free
  regression tests of polling, timeouts and error handling (also included in `ci-check.sh`).
- **Unlock first.** The phone must be unlocked when the runner starts, as with runner.
- **No test timeouts.** Do not pass `-test-timeouts-enabled YES`.
- **One automation session.** iOS gives one XCTest automation session at a time, so a managed
  runner (or WebDriverAgent) and a manual one cannot both run on one phone; pause the managed
  one first (`~/.iphone-use/setup-runner.sh pause`). Both also want ports 8100 and 9100.
- **Stopping.** `POST /shutdown` ends `testServe` cleanly.
- **Logs.** Device log lines are prefixed `ipu-runner:`.

## Approximations (not exact runner behaviour)

- **`scrollTo`** drags the screen toward the element's frame, up to 12 drags, until its centre is
  inside the middle band of the screen. runner scrolls the element's scroll-view ancestor.
- **`pinch` and `rotate`** are two synthesized fingers. Duration is derived from `velocity`:
  |scale−1|/velocity, and rotation/velocity, clamped to 0.25–3 s.
- **`doubleTap`** is two 50 ms taps 150 ms apart. **`twoFingerTap`** is two fingers ±(width/6) at
  the centre.
- **`forceTouch`** answers runner's 400 "Force press is not supported on this device" when
  `XCUIDevice.supportsPressureInteraction` is false, which is every current iPhone. Otherwise it
  calls `forcePress` on an XCUI coordinate.
- **`visible` / `displayed` / `hittable`** are geometric (frame intersects the screen), not runner's
  occlusion check.
- **`selected`** is always false. The attribute is fetched but not yet serialized.
- **Picker wheel and slider adjustment** are the only operations that resolve an `XCUIElement`.
  The runner matches by type plus identifier or label, then picks the closest frame. They use
  XCUI's `adjust(toPickerWheelValue:)` and `adjust(toNormalizedSliderPosition:)`.
- **`/wda/unlock`** presses Home, up to three times: a dark Face ID phone without a passcode
  needs two presses (wake, then open), and it stops as soon as the phone is open. With a passcode
  set it presses nothing and answers 409 `passcode_required`. It cannot enter a passcode, and
  neither can runner.
- **`/wda/keepawake`** holds off Auto-Lock until the deadline by pressing F13 (HID keyboard page
  0x07, usage 0x68, which iOS maps to nothing) every 10 s, on main between commands, skipping a
  beat when an input command ran in the last 10 s. It never presses on a locked phone. Each press
  takes ~0.25 s; if one takes over 2 s, keep-awake turns itself off for the runner's lifetime.
- **`/wda/locked` fallback.** It uses SpringBoardServices `SBGetScreenLockStatus`. If that is
  unavailable, the runner looks for SpringBoard's cover-sheet window instead.
- **`/url` before iOS 16.4** taps Safari's first text field and types the URL.
- **`appium/settings`** values other than the MJPEG ones are stored and echoed but change nothing.
  The runner never waits for idle anyway.

## Gesture delivery failures

Tap, swipe, long press and alert tap choose the public coordinate implementation
only when event synthesis is unavailable before invoking it. Once synthesis was
invoked, an error may follow delivered input: the Runner reports an unknown
outcome and never attempts the coordinate implementation for the same action.
Read the current screen before deciding the next action. Even a setup-looking
error string is treated conservatively after invocation; strings do not prove
that dispatch was absent.

W3C actions retain coordinate fallback only for a single, immediate, stationary
tap. A long hold, delayed start, drag or multiple fingers cannot be converted to
an ordinary tap. Failure after a pointer action stops the remaining key source.
This policy prevents automatic replay; it does not cancel events already in
flight or resolve the separate long-text focus-change limitation.

## Private-API caveats

All private classes, selectors and functions are looked up at runtime and checked before use. When
one is missing, the runner uses the public fallback or returns an error; it never crashes. The
lookups were checked against Xcode 27 (`XCUIAutomation.framework`). These parts still need
hardware verification:

- **Bundle ids.** The bundle id for a pid comes from
  `XCUIDevice.applicationMonitor monitoredApplicationWithProcessIdentifier:`, then
  `applicationProcessWithPID:`. SpringBoard is recognised by `XCAXClient_iOS systemApplication`'s
  pid.
- **Event records** use `initWithName:displayID:interfaceOrientation:` with
  `XCUIScreen.mainScreen.displayID`. Their points are read in the portrait screen's coordinates
  whatever orientation the record names (iPhone 13, iOS 27, Safari in landscape: a landscape
  record still took portrait points), so the record says portrait and the bridge turns each point
  from the interface orientation (`XCUIApplication.interfaceOrientation`, read from testmanagerd;
  `IPURPortraitPoint`). The same orientation sizes `/window/size` and the off-screen checks.
  Their dimensions come from SpringBoard's shallow root frame, shared with the touch conversion:
  the runner host's UIKit viewport (including `nativeBounds`) can be compatibility-sized at
  320×480 on a larger phone (#257). A missing or invalid system frame falls back to UIKit, and
  a valid frame is read once per runner launch (the fallback is retried on the next request). Never the physical `XCUIDevice.orientation`: a
  phone lying on its side reads landscape while its UI stays portrait. No target pid is set, so
  events go to whatever is on screen, as with runner.
- **Screen capture.** The `XCTScreenshotRequest` is built with `CGRectNull` as the full-screen rect.
  If testmanagerd rejects that, the next capture path takes over.
- **Lock state.** `SBGetScreenLockStatus` / `SBSSpringBoardServerPort` are loaded with
  `dlopen`/`dlsym` from SpringBoardServices, as runner does.
- **Quiescence.** The bypass applies to the whole process. `activate()` and `press(.home)` return
  without waiting for the app to settle, so callers poll.
- **Deployment target.** Xcode 27's XCTest is built for iOS 17. The iOS 15.0 deployment target only
  sets the minimum for the host app.
- **Benchmark fairness.** The generated `.xctestrun` includes Xcode's default
  `DYLD_INSERT_LIBRARIES=/usr/lib/libRPAC.dylib`, as runner's does. Remove it from both for a fair
  benchmark, or from neither.

## Attribution

The WebDriverAgent-compatible routes, envelopes and MJPEG framing reproduce
[appium/WebDriverAgent](https://github.com/appium/WebDriverAgent)'s wire behaviour, written fresh
against the daemon's client. The same goes for the lock-state call and the screenshot-request path.
No WebDriverAgent source is copied.

Several parts are adapted from [callstack/agent-device](https://github.com/callstack/agent-device)
(`apple/runner/AgentDeviceRunner`):

- the reduced-attribute private AX snapshot, depth ladder and frontier re-rooting
  (`RunnerAXSnapshotBridge.m`)
- XCSynthesizedEventRecord / XCPointerEventPath gesture and text synthesis
  (`RunnerSynthesizedGesture.m`, `RunnerSynthesizedTextEntry.m`, `RunnerXCTestEventBridge.m`)
- the quiescence-skipping interaction options (`RunnerTests+Lifecycle.swift`)
- the single long-running XCTest method hosting an NWListener (`RunnerTests.swift`,
  `RunnerTests+Transport.swift`)

The derived files carry an attribution header. agent-device's license:

```
MIT License

Copyright (c) 2026 Callstack

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```
