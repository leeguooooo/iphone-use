// rustdoc supplies this package as `--extern core`; generated schema macros
// still need the standard-library `core` namespace during doctest collection.
#[cfg(doctest)]
extern crate std as core;

pub mod auth;
pub mod owner_process;
pub mod clock;
pub mod control;
pub mod drag;
pub mod home_layout;
pub mod pinch;
pub mod env;
pub mod progress;
pub mod runner_auth;
pub mod value_read;
pub mod container_locator;
pub mod element_selector;
pub mod wait_selector;
pub mod match_ordinal;

/// Maximum duration of the single observation selected by a tree wait timeout of zero.
pub const SINGLE_READ_WAIT_BUDGET_MS: u64 = 500;

pub mod image_assertion;

pub mod element_read;
