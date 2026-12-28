//! A lazy view of an NSKeyedArchiver property list: values are looked up as
//! they are asked for, so shared or circular references cost nothing.

use plist::{Dictionary, Value};

pub struct Archive {
    objects: Vec<Value>,
    root: Value,
}

impl Archive {
    /// The archive in `bytes`, or the innermost one when archives are wrapped
    /// in archived NSData. `None` when the bytes are not a keyed archive.
    pub fn parse(bytes: &[u8]) -> Option<Self> {
        let mut archive = Self::parse_layer(bytes)?;
        for _ in 0..4 {
            let Some(inner) = archive.root().bytes().and_then(Self::parse_layer) else { break };
            archive = inner;
        }
        Some(archive)
    }

    fn parse_layer(bytes: &[u8]) -> Option<Self> {
        let mut top = Value::from_reader(std::io::Cursor::new(bytes)).ok()?.into_dictionary()?;
        let entry = top.get("$top")?.as_dictionary()?;
        let root = entry.get("root").or_else(|| entry.values().next())?.clone();
        let objects = top.remove("$objects")?.into_array()?;
        Some(Self { objects, root })
    }

    pub fn root(&self) -> Node<'_> {
        Node { archive: self, value: &self.root }.resolved()
    }
}

#[derive(Clone, Copy)]
pub struct Node<'a> {
    archive: &'a Archive,
    value: &'a Value,
}

impl<'a> Node<'a> {
    fn resolved(self) -> Self {
        match self.value {
            Value::Uid(uid) => match self.archive.objects.get(uid.get() as usize) {
                Some(value) => Node { value, ..self },
                None => self,
            },
            _ => self,
        }
    }

    fn at(self, value: &'a Value) -> Self {
        Node { value, ..self }.resolved()
    }

    fn fields(self) -> Option<&'a Dictionary> {
        self.value.as_dictionary()
    }

    /// Entries of an archived dictionary.
    pub fn entries(self) -> Vec<(Node<'a>, Node<'a>)> {
        let list = |name| self.fields().and_then(|f| f.get(name)).and_then(Value::as_array);
        match (list("NS.keys"), list("NS.objects")) {
            (Some(keys), Some(values)) => {
                keys.iter().zip(values).map(|(k, v)| (self.at(k), self.at(v))).collect()
            }
            _ => Vec::new(),
        }
    }

    /// A field of an archived object, or the value under a string key of an
    /// archived dictionary.
    pub fn get(self, name: &str) -> Option<Node<'a>> {
        let fields = self.fields()?;
        if fields.contains_key("NS.keys") {
            return self.entries().into_iter()
                .find(|(key, _)| key.value.as_string() == Some(name))
                .map(|(_, value)| value);
        }
        fields.get(name).map(|value| self.at(value))
    }

    /// Items of an archived array or set; empty for anything else.
    pub fn items(self) -> Vec<Node<'a>> {
        let array = match self.value {
            Value::Array(array) => Some(array),
            Value::Dictionary(fields) if !fields.contains_key("NS.keys") => {
                fields.get("NS.objects").and_then(Value::as_array)
            }
            _ => None,
        };
        array.into_iter().flatten().map(|value| self.at(value)).collect()
    }

    pub fn bytes(self) -> Option<&'a [u8]> {
        self.value.as_data().or_else(|| self.fields()?.get("NS.data")?.as_data())
    }

    /// Bits of a whole number, signed or not.
    pub fn number(self) -> Option<u64> {
        match self.value {
            Value::Integer(n) => n.as_unsigned().or_else(|| n.as_signed().map(|n| n as u64)),
            Value::Boolean(b) => Some(u64::from(*b)),
            _ => None,
        }
    }

    /// Text or a plain number, as an element's value may be either.
    pub fn printed(self) -> Option<String> {
        match self.value {
            Value::Integer(n) => Some(n.to_string()),
            Value::Real(n) => Some(n.to_string()),
            Value::Boolean(b) => Some(u64::from(*b).to_string()),
            _ => self.text().map(String::from),
        }
    }

    /// Text of a string or an attributed string.
    pub fn text(self) -> Option<&'a str> {
        if let Some(text) = self.value.as_string() {
            return (text != "$null").then_some(text);
        }
        let fields = self.fields()?;
        let inner = ["NS.string", "NSString"].iter().find_map(|name| fields.get(name))?;
        let inner = self.at(inner);
        inner.value.as_string().or_else(|| inner.fields()?.get("NS.string")?.as_string())
    }
}

#[cfg(test)]
pub(crate) mod testing {
    //! Builds made-up archives; no recorded device data is kept here.
    use plist::{Dictionary, Uid, Value};

    pub struct Builder(Vec<Value>);

    impl Default for Builder {
        fn default() -> Self {
            Self(vec![Value::String("$null".into())])
        }
    }

    impl Builder {
        pub fn add(&mut self, value: impl Into<Value>) -> Value {
            self.0.push(value.into());
            Value::Uid(Uid::new(self.0.len() as u64 - 1))
        }

        pub fn object(&mut self, fields: Vec<(&str, Value)>) -> Value {
            let class = self.add(Dictionary::new());
            let mut object: Dictionary = fields.into_iter().map(|(k, v)| (k.to_string(), v)).collect();
            object.insert("$class".into(), class);
            self.add(object)
        }

        pub fn array(&mut self, items: Vec<Value>) -> Value {
            self.object(vec![("NS.objects", Value::Array(items))])
        }

        pub fn dict(&mut self, entries: Vec<(Value, Value)>) -> Value {
            let (keys, values) = entries.into_iter().unzip();
            self.object(vec![("NS.keys", Value::Array(keys)), ("NS.objects", Value::Array(values))])
        }

        pub fn finish(self, root: Value) -> Vec<u8> {
            let mut top = Dictionary::new();
            top.insert("root".into(), root);
            let mut archive = Dictionary::new();
            archive.insert("$archiver".into(), "NSKeyedArchiver".into());
            archive.insert("$top".into(), Value::Dictionary(top));
            archive.insert("$objects".into(), Value::Array(self.0));
            let mut bytes = Vec::new();
            Value::Dictionary(archive).to_writer_binary(&mut bytes).unwrap();
            bytes
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{testing::Builder, *};

    #[test]
    fn wrapped_archives_open_to_the_inner_one() {
        let mut inner = Builder::default();
        let (key, text) = (inner.add("name"), inner.add("hello"));
        let root = inner.dict(vec![(key, text)]);
        let mut bytes = inner.finish(root);
        for _ in 0..2 {
            let mut outer = Builder::default();
            let root = outer.object(vec![("NS.data", Value::Data(bytes))]);
            bytes = outer.finish(root);
        }
        let archive = Archive::parse(&bytes).unwrap();
        assert_eq!(archive.root().get("name").and_then(Node::text), Some("hello"));
        assert!(archive.root().get("other").is_none());
    }

    #[test]
    fn broken_input_is_none_not_a_panic() {
        assert!(Archive::parse(b"").is_none());
        assert!(Archive::parse(b"bplist00garbage").is_none());
        // A reference to an object that is not there.
        let archive = Archive::parse(&Builder::default().finish(Value::Uid(plist::Uid::new(99)))).unwrap();
        assert!(archive.root().text().is_none());
        assert!(archive.root().items().is_empty());
    }
}
