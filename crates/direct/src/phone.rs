//! What the HTTP side needs from a phone. Tests put a made-up one here.

use crate::{gesture::Stroke, tree::Tree, typing::Typed};
use std::future::Future;

/// Why something did not work, by what the caller may do next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Trouble {
    /// A read failed, or the phone cannot be reached. Asking again is safe.
    Unread(String),
    /// Input that was refused before anything went out.
    NotSent(String),
    /// Input that may have reached the phone. It must not be sent again.
    MaybeSent(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Button {
    Home,
    Lock,
}

pub trait Phone: Send + 'static {
    fn locked(&mut self) -> impl Future<Output = Result<bool, Trouble>> + Send;
    fn tree(&mut self) -> impl Future<Output = Result<Tree, Trouble>> + Send;
    /// A PNG.
    fn screenshot(&mut self) -> impl Future<Output = Result<Vec<u8>, Trouble>> + Send;
    /// Bundle ids of processes, `None` for one that is no installed app.
    fn bundles(&mut self, pids: Vec<u64>) -> impl Future<Output = Result<Vec<Option<String>>, Trouble>> + Send;
    /// Touches in points, on a screen of `size` points.
    fn touch(&mut self, strokes: Vec<Stroke>, size: (f64, f64)) -> impl Future<Output = Result<(), Trouble>> + Send;
    fn enter(&mut self, typed: Vec<Typed>) -> impl Future<Output = Result<(), Trouble>> + Send;
    fn press(&mut self, button: Button) -> impl Future<Output = Result<(), Trouble>> + Send;
    fn launch(&mut self, bundle: String) -> impl Future<Output = Result<(), Trouble>> + Send;
    /// Whether the app was running.
    fn quit(&mut self, bundle: String) -> impl Future<Output = Result<bool, Trouble>> + Send;
    /// Ends the input session: at once, or only when it has been idle.
    fn rest(&mut self, at_once: bool) -> impl Future<Output = ()> + Send;
}
