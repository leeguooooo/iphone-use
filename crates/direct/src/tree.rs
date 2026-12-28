//! The element tree as the phone's accessibility service describes it: a flat
//! list of answers, each about one element, with numbered attributes.
//!
//! The numbers and names are protocol facts, checked against the public notes
//! of HyunSeob/iphone-cli. The code here is written for this repository.

use crate::archive::{Archive, Node};
use std::collections::{HashMap, HashSet};

mod attribute {
    pub const LABEL: u64 = 3;
    pub const CHILDREN: u64 = 8;
    pub const VISIBLE_CHILDREN: u64 = 9;
    pub const FRAME: u64 = 21;
    pub const IDENTIFIER: u64 = 25;
    pub const PLACEHOLDER: u64 = 42;
    pub const ROLE: u64 = 45;
    pub const VALUE: u64 = 53;
    pub const TRAITS: u64 = 77;
}

mod traits {
    pub const SELECTED: u32 = 3;
    pub const DISABLED: u32 = 8;
    /// The text field that has the keyboard.
    pub const EDITING: u32 = 21;
}

/// Answer kinds inside a dump.
const APPLICATION_ANSWER: u64 = 4;
const ATTRIBUTES_ANSWER: u64 = 5;

/// An element: owning process and object number.
pub type Key = (u64, u64);

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl Rect {
    pub fn center(&self) -> (f64, f64) {
        (self.x + self.w / 2.0, self.y + self.h / 2.0)
    }

    pub fn contains(&self, (x, y): (f64, f64)) -> bool {
        (self.x..self.x + self.w).contains(&x) && (self.y..self.y + self.h).contains(&y)
    }

    /// Whether `other` lies inside, give or take a point.
    pub fn encloses(&self, other: &Rect) -> bool {
        other.x >= self.x - 1.0
            && other.y >= self.y - 1.0
            && other.x + other.w <= self.x + self.w + 1.0
            && other.y + other.h <= self.y + self.h + 1.0
    }
}

/// One element with its text. No `Debug`: a screen holds personal data.
#[derive(Clone, PartialEq)]
pub struct Element {
    pub key: Key,
    /// Place of the parent in the tree's list.
    pub parent: Option<usize>,
    pub kind: &'static str,
    pub label: Option<String>,
    pub value: Option<String>,
    pub placeholder: Option<String>,
    pub identifier: Option<String>,
    pub frame: Option<Rect>,
    pub enabled: bool,
    pub selected: bool,
    pub editing: bool,
}

/// Everything on the screen, parents before their children, in the phone's
/// own order. The applications come first in their own subtrees.
#[derive(Clone, Default)]
pub struct Tree {
    pub elements: Vec<Element>,
    /// False when the phone named an element it did not describe.
    pub whole: bool,
}

pub enum Message {
    /// The first pass, which answers a request.
    Tree(Tree),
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
    let tree = walk(dump);
    if tree.elements.is_empty() { Message::Empty } else { Message::Tree(tree) }
}

fn key(node: Node<'_>) -> Option<Key> {
    Some((node.get("pid")?.number()?, node.get("objectID")?.number()?))
}

/// An element and the keys of its children.
fn describe(of: Key, attributes: Node<'_>) -> (Element, Vec<Key>) {
    let mut element = Element {
        key: of,
        parent: None,
        kind: "Other",
        label: None,
        value: None,
        placeholder: None,
        identifier: None,
        frame: None,
        enabled: true,
        selected: false,
        editing: false,
    };
    let (mut bits, mut role, mut visible, mut all) = (0, None, Vec::new(), Vec::new());
    for (number, value) in attributes.entries() {
        let children = || value.items().into_iter().filter_map(key).collect::<Vec<_>>();
        let text = || value.text().filter(|text| !text.trim().is_empty()).map(String::from);
        match number.number() {
            Some(attribute::LABEL) => element.label = text(),
            Some(attribute::IDENTIFIER) => element.identifier = text(),
            Some(attribute::PLACEHOLDER) => element.placeholder = text(),
            Some(attribute::VALUE) => element.value = value.printed(),
            Some(attribute::FRAME) => element.frame = value.get("NS.rectval").and_then(Node::text).and_then(rect),
            Some(attribute::TRAITS) => bits = value.number().unwrap_or(0),
            Some(attribute::ROLE) => role = value.number(),
            Some(attribute::VISIBLE_CHILDREN) => visible = children(),
            Some(attribute::CHILDREN) => all = children(),
            _ => {}
        }
    }
    let has = |bit: u32| bits & (1 << bit) != 0;
    element.kind = kind(bits, role);
    element.enabled = !has(traits::DISABLED);
    element.selected = has(traits::SELECTED);
    element.editing = has(traits::EDITING);
    (element, if visible.is_empty() { all } else { visible })
}

/// `{{x, y}, {width, height}}` with a size.
fn rect(text: &str) -> Option<Rect> {
    let numbers: Vec<f64> = text
        .split(|c: char| "{}, ".contains(c))
        .filter(|part| !part.is_empty())
        .filter_map(|part| part.parse().ok())
        .collect();
    match numbers[..] {
        [x, y, w, h] if numbers.iter().all(|n| n.is_finite()) && w > 0.0 && h > 0.0 => Some(Rect { x, y, w, h }),
        _ => None,
    }
}

/// Every reachable element once, parents first.
fn walk(dump: Node<'_>) -> Tree {
    let mut applications = Vec::new();
    let mut described = HashMap::new();
    for answer in dump.items() {
        let Some(data) = answer.get("resultData") else { continue };
        match answer.get("associatedRequestType").and_then(Node::number) {
            Some(APPLICATION_ANSWER) => applications.extend(key(data)),
            Some(ATTRIBUTES_ANSWER) => {
                if let Some(key) = answer.get("associatedTranslationObject").and_then(key) {
                    described.insert(key, describe(key, data));
                }
            }
            _ => {}
        }
    }
    let mut tree = Tree { elements: Vec::new(), whole: true };
    let mut seen = HashSet::new();
    let mut pending: Vec<(Key, Option<usize>)> = applications.iter().rev().map(|key| (*key, None)).collect();
    while let Some((key, parent)) = pending.pop() {
        if !seen.insert(key) { continue }
        let Some((mut element, children)) = described.remove(&key) else {
            tree.whole = false;
            continue;
        };
        element.parent = parent;
        if applications.contains(&key) { element.kind = "Application" }
        let place = tree.elements.len();
        tree.elements.push(element);
        pending.extend(children.into_iter().rev().map(|child| (child, Some(place))));
    }
    tree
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
        let data = b.dict(vec![
            (3.into(), label),
            (21.into(), frame),
            (53.into(), 1.into()),
            (77.into(), traits.into()),
            (9.into(), children),
        ]);
        let subject = element(b, 7, of);
        b.object(vec![("associatedRequestType", 5.into()), ("associatedTranslationObject", subject), ("resultData", data)])
    }

    fn message(mut b: Builder, pass: &str, answers: Vec<Value>) -> Vec<u8> {
        let (dump, pass) = (b.array(answers), b.add(pass));
        let result = b.object(vec![("treeDump", dump), ("treeDumpType", pass)]);
        let root = b.object(vec![("resultData", result)]);
        b.finish(root)
    }

    /// An application with a switch and a disabled, selected button; the
    /// button points back at the application and at `extra`.
    fn screen(pass: &str, extra: &[u64]) -> Vec<u8> {
        let mut b = Builder::default();
        let app = element(&mut b, 7, 1);
        let children: Vec<u64> = [1].iter().chain(extra).copied().collect();
        let answers = vec![
            b.object(vec![("associatedRequestType", 4.into()), ("resultData", app)]),
            attributes(&mut b, 1, "App", 0, &[2, 3]),
            attributes(&mut b, 2, "On", 1 << 53 | 1, &[]),
            attributes(&mut b, 3, "Go", 1 | 1 << 3 | 1 << 8, &children),
        ];
        message(b, pass, answers)
    }

    fn tree(bytes: &[u8]) -> Tree {
        match read_message(bytes) {
            Message::Tree(tree) => tree,
            _ => panic!("no tree"),
        }
    }

    #[test]
    fn elements_come_in_the_phones_order_with_their_parents_and_state() {
        let tree = tree(&screen("AXPTreeDumpTypeInitialDump", &[]));
        let seen: Vec<_> = tree.elements.iter().map(|e| (e.kind, e.label.as_deref().unwrap(), e.parent)).collect();
        assert_eq!(seen, [("Application", "App", None), ("Switch", "On", Some(0)), ("Button", "Go", Some(0))]);
        assert!(tree.whole);
        let (switch, button) = (&tree.elements[1], &tree.elements[2]);
        assert_eq!(switch.value.as_deref(), Some("1"), "a number is a value too");
        assert!(switch.enabled && !switch.selected);
        assert!(!button.enabled && button.selected);
    }

    #[test]
    fn a_child_nobody_described_makes_the_tree_incomplete() {
        assert!(!tree(&screen("AXPTreeDumpTypeInitialDump", &[99])).whole);
    }

    #[test]
    fn only_a_first_pass_with_elements_counts_as_a_tree() {
        assert!(matches!(read_message(&screen("AXPTreeDumpTypeAdditionalData", &[])), Message::Other));
        assert!(matches!(read_message(&message(Builder::default(), "AXPTreeDumpTypeInitialDump", vec![])), Message::Empty));
        let mut b = Builder::default();
        let root = b.object(vec![("resultData", 1.into())]);
        assert!(matches!(read_message(&b.finish(root)), Message::Other));
        assert!(matches!(read_message(b"not an archive"), Message::Unreadable));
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
        assert_eq!(rect("{{-3.5, 0}, {10, 20}}"), Some(Rect { x: -3.5, y: 0.0, w: 10.0, h: 20.0 }));
        for bad in ["", "{{0, 0}, {0, 20}}", "{{0, 0}, {nan, 1}}", "{{1, 2}, {3}}"] {
            assert_eq!(rect(bad), None, "{bad}");
        }
    }
}
