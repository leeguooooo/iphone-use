# Phone Use Remote — Privacy Policy

Last updated: 2026-12-03 · [中文](privacy.zh-CN.md)

This policy covers the **Phone Use Remote** iOS app (bundle `com.leeguoo.iphone-use.remote`) and the
source-available [iphone-use](https://github.com/leeguooooo/iphone-use) software it connects to.

## What the app does

Phone Use Remote is a remote control for a phone that **your own Mac** drives with the iphone-use daemon.
The app shows that phone's screen and sends your taps, swipes and text to it. It can also share this
iPhone's screen with another iPhone that has the app (see "Screen sharing between two phones").

## Data we collect

**Without an account, none.** Signing in is optional; if you never sign in, the developer receives no
data from this app, and the only server the developer runs for it is the screen-sharing relay
described below, which forwards encrypted data it cannot read and keeps no record of it.

If you **sign in** (Settings › Account), see "Signing in" below for exactly what is stored. In all cases:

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

## Signing in (optional)

Signing in lets your own devices find each other, so phone-to-phone viewing and connecting to your
Mac need no QR code. It uses the developer's account service (`account.leeguoo.com`), shared with the
developer's other apps; a self-hosted relay can point at your own identity provider instead.

- **The account service** keeps your email address, the name you give, how you sign in (password,
  Sign in with Apple, Google or GitHub) and your sign-in sessions.
- **The relay's device list** keeps, for each signed-in device: a random device id, the name you give
  it, the device model, iOS or macOS version and app version, the time it was last seen, and for a
  Mac the addresses where its iphone-use answers (local network addresses, its relay address, and a
  public address if you set one). While you offer your screen to your own devices it also holds that
  share's id and a one-time public key. It never holds a key that decrypts anything, and no tokens.
- The app keeps your sign-in tokens in the iOS Keychain on this device.
- **Signing out** removes this device from the list. A device that is not seen for 90 days is removed.
- **Delete Account** (Settings › Account) deletes the account at the account service, in every app
  that uses it, and the whole device list. It cannot be undone.
- Being on the same account is not permission to watch: the sharing phone still approves every
  viewer, the picture stays end-to-end encrypted (the key is agreed between the two phones and never
  stored), and both phones show the same check code.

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

The app is not directed at children. It collects nothing unless you sign in.

## Contact

Questions: open an issue at <https://github.com/leeguooooo/iphone-use/issues>.
