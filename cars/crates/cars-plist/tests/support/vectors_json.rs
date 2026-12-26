// SPDX-License-Identifier: GPL-3.0-only

#![allow(clippy::unwrap_used)]

// Reader for the checked-in vector files. Object keys retain their order for bplist.
#[derive(Debug)]
pub enum Json<'a> {
    Bool(bool),
    Number(&'a str),
    String(&'a str),
    Array(Vec<Json<'a>>),
    Object(Vec<(&'a str, Json<'a>)>),
}

impl<'a> Json<'a> {
    pub fn cases(text: &'a str) -> Vec<Self> {
        let mut reader = Reader(text);
        let Self::Object(root) = reader.value() else {
            panic!("expected a vector file");
        };
        assert!(reader.0.trim().is_empty());
        let (_, Self::Array(cases)) = root.into_iter().find(|(key, _)| *key == "cases").unwrap() else {
            panic!("expected vector cases");
        };
        assert!(!cases.is_empty());
        cases
    }

    pub fn field(&self, key: &str) -> &Self {
        self.get(key).unwrap_or_else(|| panic!("missing vector field {key:?}"))
    }

    pub fn get(&self, key: &str) -> Option<&Self> {
        self.object()
            .iter()
            .find(|(name, _)| *name == key)
            .map(|(_, value)| value)
    }

    pub fn object(&self) -> &[(&'a str, Self)] {
        let Self::Object(fields) = self else {
            panic!("expected an object")
        };
        fields
    }

    pub fn array(&self) -> &[Self] {
        let Self::Array(items) = self else {
            panic!("expected an array")
        };
        items
    }

    pub fn text(&self) -> &'a str {
        let Self::String(value) = self else {
            panic!("expected a string")
        };
        assert!(!value.contains('\\'), "escaped strings need unescaped()");
        value
    }

    pub fn unescaped(&self) -> String {
        let Self::String(raw) = self else {
            panic!("expected a string")
        };
        let mut characters = raw.chars();
        let mut text = String::with_capacity(raw.len());
        while let Some(character) = characters.next() {
            text.push(match character {
                '\\' => match characters.next().unwrap() {
                    escaped @ ('"' | '\\' | '/') => escaped,
                    other => panic!("unsupported escape \\{other}"),
                },
                other => other,
            });
        }
        text
    }

    pub fn int<T: std::str::FromStr>(&self) -> T
    where
        T::Err: std::fmt::Debug,
    {
        let Self::Number(value) = self else {
            panic!("expected a number")
        };
        value.parse().unwrap()
    }

    pub fn bool(&self) -> bool {
        let Self::Bool(value) = self else {
            panic!("expected a boolean")
        };
        *value
    }

    pub fn hex(&self) -> Vec<u8> {
        decode_hex(self.text())
    }

    pub fn assert_bytes(&self, field: &str, actual: &[u8]) {
        let expected = self.field("outputs").field(field).hex();
        let first_difference = actual.iter().zip(&expected).position(|(a, b)| a != b);
        assert!(
            actual.len() == expected.len() && first_difference.is_none(),
            "{} {field}: lengths {} and {}, first differing byte {first_difference:?}",
            self.field("name").text(),
            actual.len(),
            expected.len(),
        );
    }
}

pub fn decode_hex(text: &str) -> Vec<u8> {
    let (pairs, remainder) = text.as_bytes().as_chunks::<2>();
    assert!(remainder.is_empty());
    pairs
        .iter()
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
        .collect()
}

struct Reader<'a>(&'a str);

impl<'a> Reader<'a> {
    fn eat(&mut self, token: &str) -> bool {
        self.0 = self.0.trim_start();
        if let Some(rest) = self.0.strip_prefix(token) {
            self.0 = rest;
            return true;
        }
        false
    }

    fn expect(&mut self, token: &str) {
        assert!(self.eat(token), "expected {token:?}");
    }

    fn list<T>(&mut self, end: &str, mut item: impl FnMut(&mut Self) -> T) -> Vec<T> {
        let mut items = Vec::new();
        if !self.eat(end) {
            loop {
                items.push(item(self));
                if self.eat(end) {
                    break;
                }
                self.expect(",");
            }
        }
        items
    }

    fn string(&mut self) -> &'a str {
        self.expect("\"");
        let mut escaped = false;
        let end = self
            .0
            .find(|character| {
                let closes = character == '"' && !escaped;
                escaped = character == '\\' && !escaped;
                closes
            })
            .unwrap();
        let text = &self.0[..end];
        self.0 = &self.0[end + 1..];
        text
    }

    fn value(&mut self) -> Json<'a> {
        self.0 = self.0.trim_start();
        match self.0.as_bytes().first().unwrap() {
            b'{' => {
                self.expect("{");
                Json::Object(self.list("}", |reader| {
                    let key = reader.string();
                    reader.expect(":");
                    (key, reader.value())
                }))
            }
            b'[' => {
                self.expect("[");
                Json::Array(self.list("]", Self::value))
            }
            b'"' => Json::String(self.string()),
            b't' => {
                self.expect("true");
                Json::Bool(true)
            }
            b'f' => {
                self.expect("false");
                Json::Bool(false)
            }
            b'-' | b'0'..=b'9' => {
                let end = self
                    .0
                    .find(|c: char| !matches!(c, '0'..='9' | '-' | '+' | '.' | 'e' | 'E'))
                    .unwrap_or(self.0.len());
                let (number, rest) = self.0.split_at(end);
                self.0 = rest;
                Json::Number(number)
            }
            _ => panic!("unsupported vector JSON value"),
        }
    }
}
