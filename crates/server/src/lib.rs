pub mod account;
pub mod action_feedback;
pub mod action_trace;
pub mod activity;
pub mod advice;
pub mod afc;
pub mod file_provider;
pub mod app_lookup;
pub mod boot;
pub mod apps;
pub mod collect;
pub mod checkout_guard;
pub mod config;
pub mod crash;
pub mod device_identity;
pub mod flows;
pub mod file_handoff;
pub mod focus;
pub mod guard;
pub mod h264sps;
pub mod hid;
pub mod home_layout;
pub mod host_grants;
pub mod http;
pub mod input_continuation;
pub mod instance;
pub mod jwt;
pub mod keep_awake;
pub mod keep_runner;
pub mod lease_identity;
pub mod locale;
pub mod location;
pub mod lock_readiness;
pub mod lockdown;
pub mod logcap;
pub mod login;
pub mod metrics;
pub mod mp4;
pub mod ocr;
pub mod pairing;
pub mod phone_daemon;
pub mod phone_exit;
pub mod prewarm;
pub mod protocol;
pub mod recording;
pub mod redaction;
pub mod relay_client;
pub mod remote;
pub mod runner_token;
pub mod runtime_dir;
pub mod schedules;
pub mod scope;
pub mod scroll_progress;
pub mod setup;
pub mod simulator;
pub mod syslog;
pub mod telemetry;
pub mod text_input;
pub mod timing;
pub mod tunnel;
pub mod update;
pub mod usbmux;
pub mod video;
pub mod runner;

/// Re-export of the `core` crate under a non-`core` name.
///
/// Downstream integration-test crates that depend on `server` need the core
/// types but must NOT bring a dependency literally named `core` into their
/// extern prelude — doing so shadows the std `core` crate and breaks any
/// `core::`-emitting macro (e.g. `#[tokio::test]`). Reaching the core types
/// through this alias avoids that footgun.
pub use ::core as core_crate;
pub mod observation;

pub mod image_assertion;

mod login_code;

mod login_web;

// Both the phone and desktop builds explicitly select ring in Cargo.toml.
// Keep the same provider until a replacement has passed the iOS cross-build
// and the legacy lockdown handshake tests. Do not change TLS policy in CI.
#[expect(deprecated, reason = "rustls 0.23.48 marks ring as lacking post-quantum support")]
pub(crate) fn transport_provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}
