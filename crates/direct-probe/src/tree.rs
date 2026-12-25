//! The element tree as the phone's accessibility service describes it: a flat
//! list of answers, each about one element, with numbered attributes.
//!
//! The numbers and names are protocol facts, checked against the public notes
//! of HyunSeob/iphone-cli. The code here is written for this repository.

use crate::archive::{Archive, Node};
use std::collections::{BTreeMap, HashMap, HashSet};

mod attribute {
    pub const LABEL: u64 = 3;
    pub const CHILDREN: u64 = 8;
    pub const VISIBLE_CHILDREN: u64 = 9;
    pub const FRAME: u64 = 21;
    pub const ROLE: u64 = 45;
    pub const TRAITS: u64 = 77;
}

/// Answer kinds inside a dump.
const APPLICATION_ANSWER: u64 = 4;
const ATTRIBUTES_ANSWER: u64 = 5;

/// An element: owning process and object number.
type Key = (u64, u64);

#[derive(Default)]
struct Described {
    frame: bool,
    labelled: bool,
    traits: u64,
    role: Option<u64>,
    children: Vec<Key>,
}

/// What a report may say about a tree: counts, never text or positions.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Summary {
    pub elements: usize,
    pub labelled: usize,
    pub with_frame: usize,
    pub depth: usize,
    pub kinds: BTreeMap<&'static str, usize>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Message {
    /// The first pass, which answers a request.
    Tree(Summary),
    /// A first pass without any element, seen while the screen changes.
    Empty,
    /// A later pass, a notification or an answer to something else.
    Other,
    Unreadable,
}

pub fn read_message(bytes: &[u8]) -> Message {
    let Some(archive) = Archive::parse(bytes) else { return Message::Unreadable };
    let Some(result) = archive.root().get("resultData") else { return Message::Unreadable };
    let Some(dump) = result.get("treeDump") else { return Message::Other };
    if result.get("treeDumpType").and_then(Node::text) != Some("AXPTreeDumpTypeInitialDump") {
        return Message::Other;
    }
    let summary = summarize(dump);
    if summary.elements == 0 { Message::Empty } else { Message::Tree(summary) }
}

fn key(node: Node<'_>) -> Option<Key> {
    Some((node.get("pid")?.number()?, node.get("objectID")?.number()?))
}

fn describe(attributes: Node<'_>) -> Described {
    let mut described = Described::default();
    let mut all_children = Vec::new();
    for (number, value) in attributes.entries() {
        let children = || value.items().into_iter().filter_map(key).collect::<Vec<_>>();
        match number.number() {
            Some(attribute::LABEL) => described.labelled = value.text().is_some_and(|text| !text.trim().is_empty()),
            Some(attribute::FRAME) => described.frame = value.get("NS.rectval").and_then(Node::text).is_some_and(is_frame),
            Some(attribute::TRAITS) => described.traits = value.number().unwrap_or(0),
            Some(attribute::ROLE) => described.role = value.number(),
            Some(attribute::VISIBLE_CHILDREN) => described.children = children(),
            Some(attribute::CHILDREN) => all_children = children(),
            _ => {}
        }
    }
    if described.children.is_empty() { described.children = all_children; }
    described
}

/// `{{x, y}, {width, height}}` with a size.
fn is_frame(text: &str) -> bool {
    let numbers: Vec<f64> = text
        .split(|c: char| "{}, ".contains(c))
        .filter(|part| !part.is_empty())
        .filter_map(|part| part.parse().ok())
        .collect();
    matches!(numbers[..], [x, y, w, h] if [x, y, w, h].iter().all(|n| n.is_finite()) && w > 0.0 && h > 0.0)
}

fn summarize(dump: Node<'_>) -> Summary {
    let mut applications = Vec::new();
    let mut elements: HashMap<Key, Described> = HashMap::new();
    for answer in dump.items() {
        let Some(data) = answer.get("resultData") else { continue };
        match answer.get("associatedRequestType").and_then(Node::number) {
            Some(APPLICATION_ANSWER) => applications.extend(key(data)),
            Some(ATTRIBUTES_ANSWER) => {
                if let Some(key) = answer.get("associatedTranslationObject").and_then(key) {
                    elements.insert(key, describe(data));
                }
            }
            _ => {}
        }
    }
    let mut summary = Summary::default();
    let mut seen = HashSet::new();
    let mut pending: Vec<(Key, usize)> = applications.iter().map(|key| (*key, 1)).collect();
    while let Some((key, depth)) = pending.pop() {
        let Some(element) = elements.get(&key).filter(|_| seen.insert(key)) else { continue };
        summary.elements += 1;
        summary.labelled += usize::from(element.labelled);
        summary.with_frame += usize::from(element.frame);
        summary.depth = summary.depth.max(depth);
        let kind = if applications.contains(&key) { "Application" } else { kind(element.traits, element.role) };
        *summary.kinds.entry(kind).or_default() += 1;
        pending.extend(element.children.iter().map(|child| (*child, depth + 1)));
    }
    summary
}

/// The element type name iphone-use already uses, from the trait bits. The
/// most specific trait wins: a search field is also editable text.
fn kind(traits: u64, role: Option<u64>) -> &'static str {
    const BY_TRAIT: [(u32, &str); 12] = [
        (24, "SecureTextField"),
        (10, "SearchField"),
        (18, "TextField"),
        (53, "Switch"),
        (5, "Key"),
        (12, "Slider"),
        (1, "Link"),
        (28, "Button"),
        (27, "Button"),
        (0, "Button"),
        (2, "Image"),
        (6, "StaticText"),
    ];
    BY_TRAIT
        .iter()
        .find(|(bit, _)| traits & (1 << bit) != 0)
        .map(|(_, name)| *name)
        .unwrap_or(match role {
            Some(2) => "Button",
            Some(3) => "Switch",
            _ => "Other",
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::archive::testing::Builder;
    use plist::Value;

    fn element(b: &mut Builder, pid: u64, object: u64) -> Value {
        b.object(vec![("pid", pid.into()), ("objectID", object.into())])
    }

    fn attributes(b: &mut Builder, of: u64, label: &str, traits: u64, children: &[u64]) -> Value {
        let (label, rect) = (b.add(label), b.add("{{0, 10}, {100, 44}}"));
        let frame = b.object(vec![("NS.rectval", rect)]);
        let children = children.iter().map(|id| element(b, 7, *id)).collect();
        let children = b.array(children);
        let data = b.dict(vec![(3.into(), label), (21.into(), frame), (77.into(), traits.into()), (9.into(), children)]);
        let subject = element(b, 7, of);
        b.object(vec![("associatedRequestType", 5.into()), ("associatedTranslationObject", subject), ("resultData", data)])
    }

    fn message(mut b: Builder, kind: &str, answers: Vec<Value>) -> Vec<u8> {
        let (dump_key, type_key, kind) = (b.add("treeDump"), b.add("treeDumpType"), b.add(kind));
        let dump = b.array(answers);
        let result = b.dict(vec![(dump_key, dump), (type_key, kind)]);
        let root = b.object(vec![("resultData", result)]);
        b.finish(root)
    }

    fn screen(kind: &str) -> Vec<u8> {
        let mut b = Builder::default();
        let app = element(&mut b, 7, 1);
        let answers = vec![
            b.object(vec![("associatedRequestType", 4.into()), ("resultData", app)]),
            attributes(&mut b, 1, "App", 0, &[2, 3]),
            // Points back at the application: a loop must not be walked twice.
            attributes(&mut b, 2, "Save", 1, &[1]),
            attributes(&mut b, 3, "", 0, &[4]),
            attributes(&mut b, 4, "secret words", 1 << 24 | 1 << 18, &[]),
            // Described but not reachable from an application.
            attributes(&mut b, 9, "stray", 1, &[]),
        ];
        message(b, kind, answers)
    }

    #[test]
    fn a_first_pass_becomes_counts_without_any_text() {
        let Message::Tree(summary) = read_message(&screen("AXPTreeDumpTypeInitialDump")) else { panic!("not a tree") };
        assert_eq!((summary.elements, summary.labelled, summary.with_frame, summary.depth), (4, 3, 4, 3));
        assert_eq!(summary.kinds, BTreeMap::from([("Application", 1), ("Button", 1), ("Other", 1), ("SecureTextField", 1)]));
        assert!(!format!("{summary:?}").contains("secret"));
    }

    #[test]
    fn only_a_first_pass_with_elements_counts_as_a_tree() {
        assert_eq!(read_message(&screen("AXPTreeDumpTypeAdditionalData")), Message::Other);
        assert_eq!(read_message(&message(Builder::default(), "AXPTreeDumpTypeInitialDump", vec![])), Message::Empty);
        let mut b = Builder::default();
        let root = b.object(vec![("resultData", 1.into())]);
        assert_eq!(read_message(&b.finish(root)), Message::Other);
        assert_eq!(read_message(b"not an archive"), Message::Unreadable);
    }

    #[test]
    fn traits_map_to_existing_type_names() {
        for (traits, role, name) in [
            (1 << 10 | 1 << 18, None, "SearchField"),
            (1 << 53 | 1, None, "Switch"),
            (1 << 12, None, "Slider"),
            (1 << 6, None, "StaticText"),
            (0, Some(2), "Button"),
            (0, None, "Other"),
        ] {
            assert_eq!(kind(traits, role), name);
        }
        assert!(is_frame("{{-3.5, 0}, {10, 20}}"));
        for bad in ["", "{{0, 0}, {0, 20}}", "{{0, 0}, {nan, 1}}", "{{1, 2}, {3}}"] {
            assert!(!is_frame(bad), "{bad}");
        }
    }
}
