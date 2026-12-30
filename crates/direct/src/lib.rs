//! The direct channel: the device runner's HTTP protocol, served on this Mac
//! and carried out through the phone's own developer services. No XCTest
//! runner on the phone, so no Xcode, no signing and no reinstalling.
//!
//! It is slower than the runner: the phone takes about a second to describe
//! its screen. See `http` for what is served and what is refused.

pub mod archive;
pub mod clipboard;
pub mod device;
pub mod gesture;
pub mod http;
pub mod image;
pub mod input;
pub mod phone;
pub mod query;
pub mod screen;
pub mod tree;
pub mod typing;
