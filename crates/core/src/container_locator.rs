//! The `within` part of a locator: names the one element the target must be inside.
use serde::{Deserialize, Serialize};

/// Literal, case-sensitive conditions combined with AND. Must match exactly one
/// element; several matches are refused, never resolved to the first.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ContainerLocator {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label_contains: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identifier: Option<String>,
    /// Accessibility kind, e.g. Cell, Table or Alert.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
}

impl ContainerLocator {
    /// At least one condition, each 1 to 1000 characters without NUL.
    pub fn is_valid(&self) -> bool {
        let given = [&self.label, &self.label_contains, &self.identifier, &self.kind];
        given.iter().any(|text| text.is_some())
            && given.into_iter().flatten().all(|text| {
                !text.contains('\0') && (1..=1000).contains(&text.chars().count())
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_container_needs_one_literal_condition_and_cannot_nest() {
        let parse = |raw: &str| serde_json::from_str::<ContainerLocator>(raw);
        for good in [r#"{"kind":"Cell"}"#, r#"{"label_contains":"Alice","kind":"Cell"}"#] {
            assert!(parse(good).unwrap().is_valid(), "{good}");
        }
        for empty in [r#"{}"#, r#"{"label":""}"#, r#"{"kind":"Cell","label_contains":""}"#] {
            assert!(!parse(empty).unwrap().is_valid(), "{empty}");
        }
        assert!(!ContainerLocator { label: Some("a\0b".into()), ..Default::default() }.is_valid());
        for refused in [r#"{"kind":"Cell","within":{"kind":"Table"}}"#, r#"{"kind":"Cell","index":0}"#, r#"{"kind":1}"#] {
            assert!(parse(refused).is_err(), "{refused}");
        }
    }
}
