//! Hardware input: drive an iPhone as a Bluetooth/USB keyboard and mouse,
//! without the device runner.
//!
//! An external device presents itself to the phone as a HID keyboard and
//! relative mouse. With AssistiveTouch on, iOS shows a pointer; a click is a
//! tap and a held button is a drag. Two bridges speak the same line protocol
//! over TCP (`docs/hid-input.md`):
//!
//! * an Android phone running `apps/android-hid` (Bluetooth HID device API),
//!   reached through `adb forward`;
//! * an ESP32-S3 running `firmware/esp32-hid` (USB HID when plugged into the
//!   iPhone, BLE HID otherwise), reached over Wi-Fi.
//!
//! The mouse is relative and iOS accelerates it, so [`pointer`] tracks the
//! position from the top-left corner, calibrates the units per screen, and
//! checks each tap on a screenshot ([`locate`]). Both are ported from ESP32
//! iPhone Agent by Henry Yuan (MIT, `LICENSE-esp32-iphone-agent`). Frames come
//! from the daemon's screenshot route for now.

pub mod backend;
pub mod cli;
pub mod config;
pub mod keys;
pub mod link;
pub mod locate;
pub mod pointer;
