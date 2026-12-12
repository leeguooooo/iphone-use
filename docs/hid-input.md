# Hardware input: an Android phone or an ESP32 as the iPhone's mouse

`iphone-use hid` drives the iPhone as a keyboard and mouse through a small
bridge device instead of the device runner. The phone needs no developer
setup for this, only **AssistiveTouch** (Settings › Accessibility › Touch ›
AssistiveTouch): with a mouse connected, iOS shows a round pointer, a click is
a tap and a held button is a drag.

Two bridges speak the same protocol:

| Bridge | Reaches the iPhone over | The Mac reaches it over | Status |
|---|---|---|---|
| Android phone (Android 9+) with `apps/android-hid` | Bluetooth (HID device profile) | adb (USB or Wi-Fi debugging) | verified on an iPhone 13, iOS 27 |
| ESP32-S3 with `firmware/esp32-hid` | USB when plugged into the iPhone, else Bluetooth LE | its serial port, or Wi-Fi with a token | Bluetooth LE verified on an iPhone 14 (iOS 27.2) and an iPhone 13 (iOS 27); USB needs a USB-C iPhone or the camera adapter |

An Android emulator cannot be a bridge (its Bluetooth is simulated), and a Mac
cannot either: macOS does not let an app present itself as a Bluetooth
keyboard or mouse.

For now the pointer is aimed with the daemon's screenshots, so the device
runner must be serving while `hid` gestures run. Keys and typing need no
screenshots.

## With the device runner: no AssistiveTouch needed

When the runner is serving, the daemon uses the bridge only as a keyboard,
for what the runner cannot do, so the phone needs no setting changed:

- `{"type":"shortcut","name":"switcher"}` (MCP `phone_shortcut switcher`)
  opens the App Switcher with two Home key presses about 150 ms apart; the
  runner then reads the cards and taps one. Without a bridge it is refused
  with `needs_hardware_bridge`.
- When the runner fails before sending Home, the bridge can press it instead.
  A missing reply after dispatch never triggers a second press
  (the reply says `"via":"hardware"`).

`/agent/status` names the configured bridge in `hardware` (`android`,
`esp32-serial`, `esp32-wifi`, or null). One ESP32 can be paired with several
iPhones, so before each press the daemon checks that the board is connected
to this phone's Bluetooth address (saved by `hid connect`), and refuses with
`hardware_bridge_not_linked` otherwise. `hid connect --take` moves the board
from the iPhone it is connected to over to this one. Pointer gestures (`hid tap`, `drag`)
still need AssistiveTouch.

## Android bridge

```bash
apps/android-hid/build.sh                          # needs the Android SDK build-tools and a JDK 17+
iphone-use hid android --instance i13              # install, grant permissions, start, forward the port
iphone-use hid pair --instance i13                 # both phones show a code: accept on both
iphone-use hid connect --instance i13
iphone-use hid calibrate --instance i13
```

`pair` reads the iPhone's Bluetooth address over USB (or pass
`--bluetooth aa:bb:…`). The pairing must start from the Android side: iOS's own
Bluetooth list does not offer an Android phone as a pointer device. If the
iPhone remembers an earlier pairing with the same Android phone, forget it
there first (Settings › Bluetooth › ⓘ › Forget This Device).

Android only lets an app register as a keyboard/mouse while it is on screen, so
keep the bridge app open for `android`; afterwards its foreground service holds
the registration.

## ESP32-S3 bridge

See `firmware/esp32-hid/README.md` to build and flash it. With the board's
serial port on the Mac nothing else is needed:

```bash
iphone-use hid esp32 --serial /dev/cu.usbmodem5C843556271 --instance i14
iphone-use hid calibrate --instance i14
```

Or put it on Wi-Fi (`wifi`/`info` on its serial console) and use the address
and token:

```bash
iphone-use hid esp32 192.168.1.50 --token <token> --instance i14
```

Over Bluetooth LE the iPhone pairs it as "IU HID" from Settings ›
Accessibility › Touch › AssistiveTouch › Devices › Bluetooth Devices (the main
Bluetooth list does not show it). Over USB a Lightning iPhone needs the
Lightning to USB Camera Adapter; a plain cable connects two devices and
nothing enumerates.

## Gestures

Coordinates are fractions of the screen (0..1, origin top-left).

```bash
iphone-use hid tap 0.5 0.83 --instance i13         # aims, checks on a screenshot, corrects, clicks
iphone-use hid tap 0.5 0.83 --no-aim               # faster, less exact
iphone-use hid long-press 0.3 0.4 --ms 1000
iphone-use hid drag 0.15 0.6 0.85 0.6              # rests at the end; --flick for system gestures
iphone-use hid home                                # Home key, then ⌘H, then the home-bar swipe, checked
iphone-use hid type "hello"                        # US-ASCII only
iphone-use hid key return                          # escape, tab, arrows, spotlight, cmd+<key>, …
iphone-use hid verify 0.3 0.6                      # how far a move lands from its target
iphone-use hid status
```

Each gesture takes the phone's owner lease like any other control request.
On an iPhone 13 over the Android bridge a tap takes 3–4 s and lands within
0.02 of the screen; on an iPhone 14 over the ESP32's Bluetooth LE, 5–7 s and
about 0.03 off (0.02–0.04 measured). The time is mostly screenshots.

Typing goes through the phone's hardware-keyboard layout: with a Chinese or
Japanese input method active, letters become candidates first.

## How the pointer is aimed

The mouse is relative and iOS accelerates it, so the position is never
assumed:

- The pointer is pushed into the top-left corner (`home`, left first, then up
  along the left edge: riding the top edge can open Control Center), then
  stepped 8 units out of it (pressed into the corner it is half off screen
  and its first move out is unlike the others), and tracked in mouse units
  from there; every 10 gestures it is homed again.
- Calibration walks out from the corner (15, 30, 60, … units) and finds the
  pointer on screen at several stops; the units per screen come from the
  first and last stop still well inside the screen.
- The pointer is found by a nudge: a screenshot, a short move right, another
  screenshot; the changed pixels are the pointer at both spots. Before the
  first screenshot a one-unit wiggle shows a pointer that iOS auto-hid. The
  nudge is a tenth of the width (12 units at most): longer than the pointer
  is wide, so the two spots are apart and the left one is where it was.
- After each aimed move the miss is measured and corrected, up to three
  times, each correction using what the last one really did per unit (short
  moves go less far per unit); the first landing is kept, and a line through
  recent landings corrects later moves.
- Moves go one axis at a time, and every report of a move is the same vector,
  because iOS accelerates by report speed.

Bluetooth needs two more things the USB link does not. Reports are paced at
20 units per 40 ms instead of 10 per 8 ms: Bluetooth delivers them per
connection event, and at the USB pace they arrive in bursts that iOS
accelerates, so the same move went 0.11 or 0.185 of the screen at random. And
for 30 s after each command the bridge sends an empty report every 30 ms, so
an idle link does not slow its connection events and burst the next move.

Bluetooth LE from the ESP32 is different again: iOS scales each report by
its distance, not by the timing (on an iPhone 14, 4-unit reports move 3.7 pt
per unit, 8-unit 4.2, 15-unit 7, 20-unit 5–7 and erratic; the same at 20 ms
and 40 ms), so the firmware sends 8 units per report, 20 ms apart. That keeps
the mapping linear but coarse (86 × 177 units on an iPhone 14, one unit
4.5 pt), which is what the repeated measure-and-correct before a press is for.

The pointer model and the on-screen locator are ported from
[ESP32 iPhone Agent](https://github.com/onehumanbeing/esp32-iphone-agent) by
Henry Yuan (MIT License; `crates/server/src/hid/LICENSE-esp32-iphone-agent`).

## Protocol

Text over TCP or a serial port, one command per line, one reply per line
starting with `ok` or `err`. The Android app listens on 127.0.0.1:7777
(reached through `adb forward`); the ESP32 answers on its serial console
(115200 baud) and on its Wi-Fi address, port 7777, where it answers anything
but `hello` only after `auth <token>`.

| Command | Meaning |
|---|---|
| `hello` | `ok iphone-use-hid <version> <android\|esp32>[ auth]` (`auth`: send the token first) |
| `auth <token>` | network bridges only |
| `status` | `ok registered=0\|1 host=<bluetooth address\|usb\|->` …; the ESP32 adds `usb=0\|1 ble=0\|1 id=<phone identity address\|-> links=<n> bonds=<identity addresses> overflows=<n> usbbus=off\|connected\|asleep\|mounted` |
| `ping`, `pace` | liveness; pacing version (3) |
| `home` | push the pointer into the top-left corner |
| `move <dx> <dy> [speed [interval-ms]]` | relative move, every report one vector of at most `speed` units |
| `press`, `release`, `click` | left button |
| `scroll <amount>` | wheel |
| `key <modifiers> <usage> [hold-ms]` | one keyboard key (USB HID usage ids) |
| `homescreen` | the consumer-control Home key |
| `consumer <usage> [hold-ms]` | any consumer-control usage (`0x223` Home); hold `-1` keeps it down until `consumer 0` |
| `reboot` | ESP32: restart the board (after the reply) |
| `handoff [secs]` | ESP32: drop the connected iPhone and turn it away for `secs` (default 60) so another paired iPhone can connect (it does within seconds); replies with the dropped phone's identity address |
| `pair <addr>`, `connect <addr>`, `disconnect` | Android: Bluetooth pairing and connection to the iPhone |
| `interval <ms>` | Android: report interval for this session |
