//! The element searches the daemon sends: an accessibility id, a type, or the
//! part of Apple's predicate language it uses. Anything else is refused
//! rather than guessed at.

use std::{iter::Peekable, vec::IntoIter};

/// What a search can ask an element.
pub trait Fields {
    /// The value of a field in `FIELDS`, if it has one.
    fn field(&self, name: &str) -> Option<String>;
}

#[derive(Debug, Clone, PartialEq)]
pub enum Query {
    All(Vec<Query>),
    Any(Vec<Query>),
    Not(Box<Query>),
    Compare { field: String, how: How, with: Vec<Option<String>>, loose: bool },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum How {
    Is,
    IsNot,
    Contains,
    Begins,
    Ends,
}

impl Query {
    pub fn new(using: &str, value: &str) -> Result<Self, String> {
        let is = |field: &str| Self::Compare { field: field.into(), how: How::Is, with: vec![Some(value.into())], loose: false };
        match using {
            "accessibility id" | "id" | "name" => Ok(Self::Any(vec![is("identifier"), is("label")])),
            "class name" => Ok(is("type")),
            "predicate string" => predicate(value),
            "class chain" => class_chain(value),
            other => Err(format!("unsupported search '{other}'")),
        }
    }

    pub fn accepts(&self, element: &impl Fields) -> bool {
        match self {
            Self::All(parts) => parts.iter().all(|part| part.accepts(element)),
            Self::Any(parts) => parts.iter().any(|part| part.accepts(element)),
            Self::Not(part) => !part.accepts(element),
            Self::Compare { field, how, with, loose } => {
                let fold = |text: String| if *loose { text.to_lowercase() } else { text };
                let have = element.field(field).map(fold);
                let any = |test: fn(&str, &str) -> bool| {
                    have.as_deref().is_some_and(|have| with.iter().flatten().any(|want| test(have, &fold(want.clone()))))
                };
                let same = || with.iter().any(|want| have == want.clone().map(fold));
                match how {
                    How::Is => same(),
                    How::IsNot => !same(),
                    How::Contains => any(|have, want| have.contains(want)),
                    How::Begins => any(|have, want| have.starts_with(want)),
                    How::Ends => any(|have, want| have.ends_with(want)),
                }
            }
        }
    }
}

/// Only a type anywhere, with at most one predicate in brackets.
fn class_chain(chain: &str) -> Result<Query, String> {
    let unsupported = || format!("unsupported class chain '{chain}'");
    let rest = chain.strip_prefix("**/").ok_or_else(unsupported)?;
    let (kind, condition) = match rest.split_once('[') {
        Some((kind, rest)) => {
            let condition = rest.strip_prefix('`').and_then(|rest| rest.strip_suffix("`]")).ok_or_else(unsupported)?;
            (kind, Some(predicate(condition)?))
        }
        None => (rest, None),
    };
    if kind.is_empty() || !kind.chars().all(|c| c.is_ascii_alphanumeric()) {
        return Err(unsupported());
    }
    let mut parts = Vec::from_iter(condition);
    if kind != "XCUIElementTypeAny" {
        parts.push(Query::new("class name", kind)?);
    }
    Ok(Query::All(parts))
}

#[derive(Debug, Clone, PartialEq)]
enum Token {
    Word(String),
    Text(String),
    Sign(&'static str),
}

const SIGNS: [&str; 14] = ["==", "!=", "<>", "&&", "||", "=", "!", "(", ")", "{", "}", ",", "[", "]"];

fn tokens(text: &str) -> Result<Vec<Token>, String> {
    let mut found = Vec::new();
    let mut rest = text.trim_start();
    while let Some(first) = rest.chars().next() {
        if first == '\'' || first == '"' {
            let (literal, after) = literal(&rest[1..], first)?;
            found.push(Token::Text(literal));
            rest = after;
        } else if let Some(sign) = SIGNS.iter().find(|sign| rest.starts_with(**sign)) {
            found.push(Token::Sign(sign));
            rest = &rest[sign.len()..];
        } else {
            let end = rest.find(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '.').unwrap_or(rest.len());
            if end == 0 { return Err(format!("unexpected '{first}' in the predicate")) }
            found.push(Token::Word(rest[..end].into()));
            rest = &rest[end..];
        }
        rest = rest.trim_start();
    }
    Ok(found)
}

/// The text up to the closing quote, and what follows it.
fn literal(text: &str, quote: char) -> Result<(String, &str), String> {
    let mut out = String::new();
    let mut chars = text.char_indices();
    while let Some((at, c)) = chars.next() {
        match c {
            c if c == quote => return Ok((out, &text[at + c.len_utf8()..])),
            '\\' => match chars.next().map(|(_, c)| c) {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('r') => out.push('\r'),
                Some('u') => {
                    let code: String = chars.by_ref().take(4).map(|(_, c)| c).collect();
                    let code = u32::from_str_radix(&code, 16).ok().and_then(char::from_u32);
                    out.push(code.ok_or("a bad character code in the predicate")?);
                }
                Some(c) => out.push(c),
                None => break,
            },
            c => out.push(c),
        }
    }
    Err("a text in the predicate is not closed".into())
}

struct Parser(Peekable<IntoIter<Token>>);

fn predicate(text: &str) -> Result<Query, String> {
    let mut parser = Parser(tokens(text)?.into_iter().peekable());
    let query = parser.any(0)?;
    match parser.0.next() {
        None => Ok(query),
        Some(_) => Err("the predicate goes on where it should end".into()),
    }
}

impl Parser {
    fn sign(&mut self, signs: &[&str]) -> bool {
        self.0.next_if(|token| matches!(token, Token::Sign(sign) if signs.contains(sign))).is_some()
    }

    fn word(&mut self, word: &str) -> bool {
        self.0.next_if(|token| matches!(token, Token::Word(w) if w.eq_ignore_ascii_case(word))).is_some()
    }

    fn need(&mut self, sign: &str) -> Result<(), String> {
        if self.sign(&[sign]) { Ok(()) } else { Err(format!("'{sign}' is missing in the predicate")) }
    }

    fn any(&mut self, depth: usize) -> Result<Query, String> {
        let mut parts = vec![self.all(depth)?];
        while self.word("OR") || self.sign(&["||"]) { parts.push(self.all(depth)?) }
        Ok(if parts.len() == 1 { parts.remove(0) } else { Query::Any(parts) })
    }

    fn all(&mut self, depth: usize) -> Result<Query, String> {
        let mut parts = vec![self.one(depth)?];
        while self.word("AND") || self.sign(&["&&"]) { parts.push(self.one(depth)?) }
        Ok(if parts.len() == 1 { parts.remove(0) } else { Query::All(parts) })
    }

    fn one(&mut self, depth: usize) -> Result<Query, String> {
        if depth > 20 { return Err("the predicate is nested too deeply".into()) }
        if self.word("NOT") || self.sign(&["!"]) { return Ok(Query::Not(Box::new(self.one(depth + 1)?))) }
        if self.sign(&["("]) {
            let inner = self.any(depth + 1)?;
            self.need(")")?;
            return Ok(inner);
        }
        let Some(Token::Word(field)) = self.0.next() else { return Err("a field name is missing in the predicate".into()) };
        if !FIELDS.contains(&field.as_str()) { return Err(format!("unknown field '{field}'")) }
        let (how, list) = if self.sign(&["==", "="]) {
            (How::Is, false)
        } else if self.sign(&["!=", "<>"]) {
            (How::IsNot, false)
        } else if self.word("IN") {
            (How::Is, true)
        } else if self.word("CONTAINS") {
            (How::Contains, false)
        } else if self.word("BEGINSWITH") {
            (How::Begins, false)
        } else if self.word("ENDSWITH") {
            (How::Ends, false)
        } else {
            return Err("unsupported comparison in the predicate".into());
        };
        let mut loose = false;
        if self.sign(&["["]) {
            // Ignoring accents is not done, so a search for it is refused.
            if !self.word("c") { return Err("unsupported comparison option".into()) }
            loose = true;
            self.need("]")?;
        }
        let mut with = Vec::new();
        if list {
            self.need("{")?;
            while !self.sign(&["}"]) {
                if !with.is_empty() { self.need(",")? }
                with.push(self.value()?);
            }
        } else {
            with.push(self.value()?);
        }
        Ok(Query::Compare { field, how, with, loose })
    }

    fn value(&mut self) -> Result<Option<String>, String> {
        match self.0.next() {
            Some(Token::Text(text)) => Ok(Some(text)),
            Some(Token::Word(word)) => match word.to_ascii_lowercase().as_str() {
                "nil" | "null" => Ok(None),
                "true" | "yes" => Ok(Some("1".into())),
                "false" | "no" => Ok(Some("0".into())),
                number if number.starts_with(|c: char| c.is_ascii_digit()) && number.parse::<f64>().is_ok() => Ok(Some(word)),
                _ => Err(format!("'{word}' is not a value")),
            },
            _ => Err("a value is missing in the predicate".into()),
        }
    }
}

const FIELDS: [&str; 13] = [
    "type", "label", "name", "value", "identifier", "rawIdentifier", "placeholderValue", "enabled", "isEnabled", "visible", "isVisible",
    "focused", "selected",
];

#[cfg(test)]
mod tests {
    use super::*;

    struct Fake(Vec<(&'static str, &'static str)>);

    impl Fields for Fake {
        fn field(&self, name: &str) -> Option<String> {
            self.0.iter().find(|(field, _)| *field == name).map(|(_, value)| value.to_string())
        }
    }

    fn row() -> Fake {
        Fake(vec![("type", "XCUIElementTypeButton"), ("label", "It's 通用"), ("name", "row"), ("visible", "1")])
    }

    #[test]
    fn the_daemons_predicates_are_understood() {
        for (predicate, yes) in [
            (r"type == 'XCUIElementTypeButton' AND (label == 'It\'s 通用' OR name == 'x') AND visible == 1", true),
            (r"label == 'It\u0027s 通用'", true),
            ("label CONTAINS '通用'", true),
            ("label CONTAINS 'zz' OR ((label == nil OR label == '') AND name CONTAINS 'row')", false),
            ("value CONTAINS 'a'", false),
            ("value == nil", true),
            ("name IN {'a', 'row'}", true),
            ("NOT (name BEGINSWITH[c] 'RO') || name ENDSWITH \"ow\"", true),
            ("name != 'row'", false),
            ("visible == TRUE && enabled == 0", false),
        ] {
            assert_eq!(Query::new("predicate string", predicate).unwrap().accepts(&row()), yes, "{predicate}");
        }
        assert!(Query::new("accessibility id", "It's 通用").unwrap().accepts(&row()));
        assert!(Query::new("class chain", "**/XCUIElementTypeButton[`label CONTAINS \"通\"`]").unwrap().accepts(&row()));
        assert!(!Query::new("class chain", "**/XCUIElementTypeCell").unwrap().accepts(&row()));
    }

    #[test]
    fn anything_else_is_refused_not_guessed() {
        for bad in [
            "", "label", "label ==", "label == 'a", "label == 'a' b", "(label == 'a'", "label LIKE 'a*'", "colour == 'red'", "label == other",
            "name IN {'a' 'b'}", "label ==[cd] 'a'", r"label == '\uzzzz'", "label > 3",
        ] {
            assert!(Query::new("predicate string", bad).is_err(), "{bad}");
        }
        assert!(Query::new("predicate string", &"(".repeat(5000)).is_err());
        assert!(Query::new("xpath", "//*").is_err());
        assert!(Query::new("class chain", "**/A/B").is_err() && Query::new("class chain", "A[1]").is_err());
    }
}
