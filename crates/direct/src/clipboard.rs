//! The phone's clipboard, borrowed for typing: looked at, used, put back.
//!
//! What an app copied (rich text, its own formats) is only promised to the
//! clipboard service. Asking for it from here never returned and blocked the
//! service for about a minute, by the public notes of HyunSeob/iphone-cli.
//! Such content is not asked for, and so cannot be put back.

use crate::device::{connect, limited};
use idevice::{
    IdeviceError, ReadWrite,
    core_device::{DataInclusionPolicy, GENERAL_PASTEBOARD, PasteboardPayload, PasteboardServiceClient},
    rsd::RsdHandshake,
    tcp::handle::AdapterHandle,
};
use std::time::Duration;

const LIMIT: Duration = Duration::from_secs(8);
const FETCH_LIMIT: Duration = Duration::from_secs(2);
const TEXTS: [&str; 3] = ["public.utf8-plain-text", "public.plain-text", "public.text"];
const PICTURES: [&str; 3] = ["public.png", "public.jpeg", "public.tiff"];

#[derive(Debug, PartialEq, Eq)]
pub enum Content {
    Empty,
    Text(String),
    Picture(&'static str, Vec<u8>),
    /// Something that cannot be read from here.
    Foreign,
}

/// Each call has its own connection: a late answer must not be taken for the
/// next one.
async fn open(tunnel: &mut AdapterHandle, services: &RsdHandshake) -> Result<PasteboardServiceClient<Box<dyn ReadWrite>>, IdeviceError> {
    connect(tunnel, services).await
}

/// Whether the service itself holds everything in an item of these types.
fn readable(types: &[String]) -> bool {
    types.iter().all(|kind| TEXTS.contains(&kind.as_str()) || PICTURES.contains(&kind.as_str()))
}

pub async fn look(tunnel: &mut AdapterHandle, services: &RsdHandshake) -> Result<Content, IdeviceError> {
    let mut client = open(tunnel, services).await?;
    let now = limited(LIMIT, client.get_with_policy(GENERAL_PASTEBOARD, DataInclusionPolicy::AllPromised)).await?;
    let item = match &now.items[..] {
        [] => return Ok(Content::Empty),
        [item] if readable(&item.types) => item,
        _ => return Ok(Content::Foreign),
    };
    for kind in TEXTS.into_iter().chain(PICTURES) {
        let Some(entry) = item.data.iter().find(|entry| entry.uti == kind) else { continue };
        let bytes = match &entry.payload {
            PasteboardPayload::Inline(bytes) => bytes.clone(),
            PasteboardPayload::Promised { .. } => {
                match limited(FETCH_LIMIT, client.resolve(GENERAL_PASTEBOARD, item.index as i64, kind)).await? {
                    Some(bytes) => bytes,
                    None => continue,
                }
            }
            PasteboardPayload::Error(_) => continue,
        };
        if PICTURES.contains(&kind) { return Ok(Content::Picture(kind, bytes)) }
        if let Ok(text) = String::from_utf8(bytes) { return Ok(Content::Text(text)) }
    }
    Ok(Content::Foreign)
}

pub async fn put_text(tunnel: &mut AdapterHandle, services: &RsdHandshake, text: &str) -> Result<(), IdeviceError> {
    let mut client = open(tunnel, services).await?;
    limited(LIMIT, client.set_text(text, GENERAL_PASTEBOARD)).await
}

/// A failed write may have reached the phone before the reply was lost.
/// Keep only the last confirmed value and the one uncertain write.
#[derive(Default)]
pub struct Writes<'a> {
    confirmed: Option<&'a str>,
    uncertain: Option<&'a str>,
}

impl<'a> Writes<'a> {
    pub fn record(&mut self, text: &'a str, success: bool) {
        if success {
            self.confirmed = Some(text);
            self.uncertain = None;
        } else {
            self.uncertain = Some(text);
        }
    }

    fn matches(&self, current: &Content) -> bool {
        let Content::Text(text) = current else { return false };
        self.confirmed == Some(text.as_str()) || self.uncertain == Some(text.as_str())
    }
}

/// Return false when the clipboard changed and was left alone.
pub async fn restore(tunnel: &mut AdapterHandle, services: &RsdHandshake, before: &Content, writes: &Writes<'_>) -> Result<bool, IdeviceError> {
    if writes.confirmed.is_none() && writes.uncertain.is_none() { return Ok(false) }
    if !writes.matches(&look(tunnel, services).await?) { return Ok(false) }
    match before {
        Content::Text(text) => put_text(tunnel, services, text).await,
        Content::Picture(kind, bytes) => {
            let mut client = open(tunnel, services).await?;
            limited(LIMIT, client.set_image(bytes, kind, GENERAL_PASTEBOARD)).await
        }
        Content::Empty | Content::Foreign => put_text(tunnel, services, "").await,
    }?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uncertain_second_write_may_leave_either_segment_on_the_phone() {
        let mut writes = Writes::default();
        writes.record("first", true);
        writes.record("second", false);
        assert!(writes.matches(&Content::Text("first".into())));
        assert!(writes.matches(&Content::Text("second".into())));
        assert!(!writes.matches(&Content::Text("copied elsewhere".into())));
        assert!(!writes.matches(&Content::Foreign));
        assert!(!writes.matches(&Content::Empty));
    }

    #[test]
    fn a_confirmed_write_retires_earlier_segments() {
        let mut writes = Writes::default();
        writes.record("first", true);
        writes.record("second", true);
        assert!(!writes.matches(&Content::Text("first".into())));
        assert!(writes.matches(&Content::Text("second".into())));
    }

    #[test]
    fn what_an_app_promised_is_left_alone() {
        let types = |names: &[&str]| names.iter().map(|name| name.to_string()).collect::<Vec<_>>();
        assert!(readable(&types(&["public.utf8-plain-text", "public.text"])));
        assert!(readable(&types(&["public.png"])));
        assert!(!readable(&types(&["public.rtf", "public.utf8-plain-text"])));
    }
}
