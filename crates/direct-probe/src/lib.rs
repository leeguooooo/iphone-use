//! Probe of a phone's built-in developer services: how fast and how reliably
//! can the element tree and a screenshot be read, and Settings be driven,
//! without the XCTest runner? It measures; nothing in iphone-use depends on it.

pub mod archive;
pub mod drive;
pub mod input;
pub mod phone;
pub mod stats;
pub mod tree;
