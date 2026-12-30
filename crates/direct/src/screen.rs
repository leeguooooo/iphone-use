//! One reading of the screen: the JSON the daemon expects, searches, and
//! where an element may be tapped.

use crate::{
    query::{Fields, Query},
    tree::{Rect, Tree},
};
use serde_json::{Value, json};
use std::hash::{DefaultHasher, Hash, Hasher};

pub struct Screen {
    pub tree: Tree,
    /// In points, of the application in front.
    pub size: (f64, f64),
}

/// An element as searches see it.
struct Row<'a> {
    screen: &'a Screen,
    place: usize,
}

impl Fields for Row<'_> {
    fn field(&self, name: &str) -> Option<String> {
        let element = &self.screen.tree.elements[self.place];
        let flag = |on: bool| Some(u8::from(on).to_string());
        match name {
            "type" => Some(format!("XCUIElementType{}", element.kind)),
            "label" => element.label.clone(),
            "name" => element.identifier.clone().or_else(|| element.label.clone()),
            "identifier" | "rawIdentifier" => element.identifier.clone(),
            "value" => element.value.clone(),
            "placeholderValue" => element.placeholder.clone(),
            "enabled" | "isEnabled" => flag(element.enabled),
            "visible" | "isVisible" => flag(self.screen.tap_point(self.place).is_ok()),
            "focused" => flag(element.editing),
            "selected" => flag(element.selected),
            _ => None,
        }
    }
}

impl Screen {
    /// `None` when no application with a size is in front.
    pub fn new(tree: Tree) -> Option<Self> {
        let front = tree.elements.first().filter(|element| element.kind == "Application")?;
        let size = front.frame.map(|frame| (frame.w, frame.h))?;
        Some(Self { tree, size })
    }

    /// The applications on the screen, the front one first.
    pub fn applications(&self) -> Vec<u64> {
        self.tree.elements.iter().filter(|element| element.kind == "Application").map(|element| element.key.0).collect()
    }

    /// Whether `above` is `of` or one of its ancestors.
    fn holds(&self, above: usize, of: usize) -> bool {
        let mut at = Some(of);
        while let Some(place) = at {
            if place == above { return true }
            at = self.tree.elements[place].parent;
        }
        false
    }

    /// A point of the element that is on the screen and belongs to no other
    /// element. The phone also lists rows hidden behind search results and
    /// does not say what lies on top, so where two unrelated elements overlap
    /// in part, neither point is used. Keys and search fields do lie on top.
    pub fn tap_point(&self, place: usize) -> Result<(f64, f64), &'static str> {
        let element = &self.tree.elements[place];
        let frame = element.frame.ok_or("the element has no place on the screen")?;
        let (left, top) = (frame.x.max(0.0), frame.y.max(0.0));
        let (w, h) = ((frame.x + frame.w).min(self.size.0) - left, (frame.y + frame.h).min(self.size.1) - top);
        if w < 1.0 || h < 1.0 { return Err("the element is off the screen") }
        let on_top = matches!(element.kind, "Key" | "SearchField");
        let blocked = |point: (f64, f64)| {
            self.tree.elements.iter().enumerate().any(|(other, e)| {
                e.frame.is_some_and(|theirs| {
                    theirs.contains(point) && !frame.encloses(&theirs) && !theirs.encloses(&frame)
                        && !self.holds(other, place) && !self.holds(place, other)
                })
            })
        };
        [(0.5, 0.5), (0.5, 0.25), (0.5, 0.75), (0.25, 0.5), (0.75, 0.5)]
            .map(|(x, y)| (left + w * x, top + h * y))
            .into_iter()
            .find(|point| on_top || !blocked(*point))
            .ok_or("another element may cover it")
    }

    /// The elements `query` accepts, below `within` when given.
    pub fn find(&self, query: &Query, within: Option<usize>) -> Vec<usize> {
        (0..self.tree.elements.len())
            .filter(|place| within.is_none_or(|within| within != *place && self.holds(within, *place)))
            .filter(|place| query.accepts(&Row { screen: self, place: *place }))
            .collect()
    }

    pub fn attribute(&self, place: usize, name: &str) -> Option<String> {
        Row { screen: self, place }.field(name)
    }

    /// A name for the element that a later reading can check. A list reuses
    /// its rows for other content, so the number alone would not do.
    pub fn id(&self, place: usize) -> String {
        let element = &self.tree.elements[place];
        let mut hasher = DefaultHasher::new();
        (element.kind, &element.label, &element.identifier).hash(&mut hasher);
        format!("{}-{}-{:016x}", element.key.0, element.key.1, hasher.finish())
    }

    pub fn by_id(&self, id: &str) -> Option<usize> {
        (0..self.tree.elements.len()).find(|place| self.id(*place) == id)
    }

    /// The field that has the keyboard.
    pub fn focused(&self) -> Option<usize> {
        self.tree.elements.iter().position(|element| element.editing)
    }

    pub fn has_keyboard(&self) -> bool {
        self.tree.elements.iter().any(|element| element.kind == "Key")
    }

    /// The tree in the runner's shape. Other applications, such as the one
    /// that shows a system alert, hang below the front one.
    pub fn json(&self) -> Value {
        let elements = &self.tree.elements;
        let mut children = vec![Vec::new(); elements.len()];
        for (place, element) in elements.iter().enumerate().skip(1) {
            children[element.parent.unwrap_or(0)].push(place);
        }
        // Children come after their parents, so going backwards each node is
        // finished before its parent asks for it.
        let mut nodes: Vec<Value> = (0..elements.len()).map(|place| self.node(place)).collect();
        for place in (0..nodes.len()).rev() {
            let (keys, others): (Vec<usize>, Vec<usize>) = children[place].iter().partition(|child| elements[**child].kind == "Key");
            let mut below: Vec<Value> = others.iter().map(|child| nodes[*child].take()).collect();
            if let Some(frame) = self.around(&keys) {
                let keys: Vec<Value> = keys.iter().map(|child| nodes[*child].take()).collect();
                below.push(json!({
                    "type": "XCUIElementTypeKeyboard", "rect": points(Some(frame)), "isEnabled": true, "isVisible": true, "children": keys,
                }));
            }
            nodes[place]["children"] = below.into();
        }
        nodes.swap_remove(0)
    }

    /// The daemon looks for a keyboard, the phone lists loose keys.
    fn around(&self, keys: &[usize]) -> Option<Rect> {
        keys.iter().filter_map(|key| self.tree.elements[*key].frame).reduce(|a, b| {
            let (x, y) = (a.x.min(b.x), a.y.min(b.y));
            Rect { x, y, w: (a.x + a.w).max(b.x + b.w) - x, h: (a.y + a.h).max(b.y + b.h) - y }
        })
    }

    fn node(&self, place: usize) -> Value {
        let element = &self.tree.elements[place];
        json!({
            "type": format!("XCUIElementType{}", element.kind),
            "label": element.label,
            "name": element.identifier.as_ref().or(element.label.as_ref()),
            "rawIdentifier": element.identifier,
            "value": element.value,
            "placeholderValue": element.placeholder,
            "rect": points(element.frame),
            "isEnabled": element.enabled,
            "isVisible": place == 0 || self.tap_point(place).is_ok(),
            "isFocused": element.editing,
            "isSelected": element.selected,
        })
    }
}

pub fn points(frame: Option<Rect>) -> Value {
    let Rect { x, y, w, h } = frame.unwrap_or(Rect { x: 0.0, y: 0.0, w: 0.0, h: 0.0 });
    json!({"x": x, "y": y, "width": w, "height": h})
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::Element;

    fn element(object: u64, parent: Option<usize>, kind: &'static str, label: &str, frame: [f64; 4]) -> Element {
        let [x, y, w, h] = frame;
        Element {
            key: (7, object),
            parent,
            kind,
            label: Some(label.into()),
            value: None,
            placeholder: None,
            identifier: None,
            frame: Some(Rect { x, y, w, h }),
            enabled: true,
            selected: false,
            editing: false,
        }
    }

    fn screen(rows: Vec<(&'static str, &str, [f64; 4])>) -> Screen {
        let mut elements = vec![element(1, None, "Application", "Settings", [0.0, 0.0, 390.0, 844.0])];
        elements.extend((2u64..).zip(rows).map(|(object, (kind, label, frame))| element(object, Some(0), kind, label, frame)));
        Screen::new(Tree { elements, whole: true }).unwrap()
    }

    #[test]
    fn where_results_lie_over_hidden_rows_neither_is_tapped() {
        let screen = screen(vec![
            ("Button", "result", [0.0, 106.0, 390.0, 58.0]),
            ("Button", "hidden", [16.0, 90.0, 358.0, 50.0]),
            ("Button", "hidden too", [16.0, 140.0, 358.0, 85.0]),
            ("Button", "clear", [0.0, 300.0, 390.0, 58.0]),
        ]);
        assert!(screen.tap_point(1).is_err());
        assert_eq!(screen.tap_point(4), Ok((195.0, 329.0)));
    }

    #[test]
    fn a_point_is_looked_for_where_nothing_else_is() {
        let screen = screen(vec![
            ("Button", "row", [0.0, 700.0, 390.0, 100.0]),
            ("Button", "bar", [100.0, 740.0, 190.0, 100.0]),
            ("Button", "gone", [0.0, 900.0, 390.0, 40.0]),
            ("Button", "half", [0.0, 824.0, 90.0, 40.0]),
        ]);
        assert_eq!(screen.tap_point(1), Ok((195.0, 725.0)), "above the bar");
        assert!(screen.tap_point(3).is_err());
        assert_eq!(screen.tap_point(4), Ok((45.0, 834.0)), "in its visible half");
    }

    #[test]
    fn a_label_inside_a_row_and_a_search_field_over_a_list_do_not_get_in_the_way() {
        let screen = screen(vec![
            ("Button", "row", [0.0, 300.0, 390.0, 44.0]),
            ("StaticText", "text", [60.0, 310.0, 270.0, 20.0]),
            ("SearchField", "search", [28.0, 330.0, 330.0, 28.0]),
        ]);
        assert!(screen.tap_point(1).is_ok() && screen.tap_point(2).is_ok());
        assert_eq!(screen.tap_point(3), Ok((193.0, 344.0)));
    }

    #[test]
    fn an_id_does_not_fit_a_row_that_now_shows_something_else() {
        let row = [0.0, 300.0, 390.0, 44.0];
        let id = screen(vec![("Button", "Alice", row)]).id(1);
        assert_eq!(screen(vec![("Button", "Alice", row)]).by_id(&id), Some(1));
        assert_eq!(screen(vec![("Button", "Bob", row)]).by_id(&id), None);
        assert_eq!(screen(vec![]).by_id("nonsense"), None);
    }

    #[test]
    fn the_json_nests_and_gathers_the_keys() {
        let mut screen = screen(vec![
            ("Cell", "row", [0.0, 100.0, 390.0, 44.0]),
            ("Key", "q", [0.0, 600.0, 40.0, 50.0]),
            ("Key", "w", [40.0, 600.0, 40.0, 50.0]),
        ]);
        screen.tree.elements.push(element(9, Some(1), "StaticText", "text", [10.0, 110.0, 50.0, 20.0]));
        screen.tree.elements.push(element(10, None, "Application", "SpringBoard", [0.0, 0.0, 390.0, 844.0]));
        let json = screen.json();
        assert_eq!(json["type"], "XCUIElementTypeApplication");
        let kinds: Vec<_> = json["children"].as_array().unwrap().iter().map(|child| child["type"].as_str().unwrap()).collect();
        assert_eq!(kinds, ["XCUIElementTypeCell", "XCUIElementTypeApplication", "XCUIElementTypeKeyboard"]);
        assert_eq!(json["children"][0]["children"][0]["label"], "text");
        assert_eq!(json["children"][2]["rect"], json!({"x": 0.0, "y": 600.0, "width": 80.0, "height": 50.0}));
        assert_eq!(json["children"][2]["children"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn searches_can_be_limited_to_one_container() {
        let mut screen = screen(vec![("Cell", "row", [0.0, 100.0, 390.0, 44.0]), ("Button", "Go", [0.0, 200.0, 90.0, 44.0])]);
        screen.tree.elements.push(element(9, Some(1), "Button", "Go", [10.0, 110.0, 50.0, 20.0]));
        let go = Query::new("predicate string", "label == 'Go' AND visible == 1").unwrap();
        assert_eq!(screen.find(&go, None), [2, 3]);
        assert_eq!(screen.find(&go, Some(1)), [3]);
    }

    #[test]
    fn without_an_application_in_front_there_is_no_screen() {
        assert!(Screen::new(Tree::default()).is_none());
    }
}
