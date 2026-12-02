# Phone Use Remote — Privacy Policy

Last updated: 2026-12-01 · [中文](privacy.zh-CN.md)

This policy covers the **Phone Use Remote** iOS app (bundle `com.leeguoo.iphone-use.remote`) and the
source-available [iphone-use](https://github.com/leeguooooo/iphone-use) software it connects to.

## What the app does

Phone Use Remote is a remote control for a phone that **your own Mac** drives with the iphone-use daemon.
The app shows that phone's screen and sends your taps, swipes and text to it. It can also share this
iPhone's screen with another iPhone that has the app (see "Screen sharing between two phones").

## Data we collect

**None.** The developer receives no data from this app. The only server the developer runs for it is
the screen-sharing relay described below, which forwards encrypted data it cannot read and keeps no
record of it:

- no account, sign-up or login with the developer;
- no analytics, crash reporting, advertising or tracking SDKs;
- no data sold or shared with anyone.

## Where your data goes

For remote control, the app talks **only to the Mac address you enter or scan**, which is software you
run yourself:

- the screen picture and your input travel between this app and that Mac over your network;
- the Mac's address is stored in the app's preferences; the control password or the pairing token
  is stored in the iOS Keychain on this device;
- the camera is used only to read a pairing or screen-sharing QR code; no image is stored or sent anywhere;
- local network access is used only to reach that Mac.

Deleting the app removes its stored address; **Forget this Mac** in the app's settings removes the
saved password and pairing token.

## Screen sharing between two phones

**Share my screen** sends this iPhone's screen to one other iPhone, only after you approve that
person's request in the app and start the system's screen broadcast. It stops when you stop the
broadcast (red status-bar indicator, Control Center or the app), or when the viewer leaves.

- The picture and the viewer's guidance go through a relay: by default
  `iphone-use-relay.leeguoo.com`, run by the developer on Cloudflare; you can enter your own relay
  instead (its source is in the repository).
- They are **end-to-end encrypted** with a key that is only in the invite QR code or link, which never
  passes through the relay. The relay sees the random share id, IP addresses, timing and data sizes,
  and stores only a hash of a random per-share key. It cannot see the picture or the text.
- Everything on your screen while sharing is visible to the viewer, including notifications. Apps that
  protect their content (for example password fields or DRM video) may appear black.
- The invite works once, for 15 minutes; when the share ends, the viewer's app drops the picture and the
  invite's keys.

## The Mac daemon's usage counts

The iphone-use daemon on your Mac contains code for anonymous usage counts, and it is **off by
default**: no project token ships with it, so it sends nothing unless you set
`IPHONE_USE_TELEMETRY_TOKEN` yourself. The iOS app has no such
code at all.

If a future release turns it on, it will say so here and in [telemetry.md](telemetry.md). It would
count only which agent API endpoint was called, whether it worked, a failure class from a fixed
list, and how long it took, with the daemon's version, platform and a random install id. It would
never send text, element labels, screenshots, app bundle ids, phone identifiers or names, or file
paths. `IPHONE_USE_TELEMETRY=0` or `DO_NOT_TRACK=1` in the daemon's environment turns it off
completely.

## Demo mode

**Try the demo** shows screens recorded in advance and bundled with the app. It connects to nothing.

## Children

The app is not directed at children and collects no data from anyone.

## Contact

Questions: open an issue at <https://github.com/leeguooooo/iphone-use/issues>.
