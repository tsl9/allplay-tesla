// SPDX-License-Identifier: GPL-3.0-only

use std::collections::BTreeMap;

#[derive(Debug)]
pub enum Json {
    Null,
    Number(i64),
    Str(String),
    Array(Vec<Json>),
    Object(BTreeMap<String, Json>),
}

impl Json {
    pub fn parse(text: &str) -> Json {
        let mut parser = Parser {
            bytes: text.as_bytes(),
            pos: 0,
        };
        parser.value()
    }

    pub fn get(&self, key: &str) -> &Json {
        match self {
            Json::Object(map) => map.get(key).unwrap_or_else(|| panic!("missing key {key}")),
            other => panic!("not an object: {other:?}"),
        }
    }

    pub fn str(&self) -> &str {
        match self {
            Json::Str(text) => text,
            other => panic!("not a string: {other:?}"),
        }
    }

    pub fn int(&self) -> i64 {
        match self {
            Json::Number(number) => *number,
            other => panic!("not a number: {other:?}"),
        }
    }

    pub fn array(&self) -> &[Json] {
        match self {
            Json::Array(items) => items,
            other => panic!("not an array: {other:?}"),
        }
    }

    pub fn hex(&self) -> Vec<u8> {
        cars_core::bytes::from_hex(self.str()).expect("hex")
    }

    pub fn cases(text: &str) -> Vec<Json> {
        match Json::parse(text) {
            Json::Object(mut map) => match map.remove("cases") {
                Some(Json::Array(cases)) => cases,
                _ => panic!("missing cases"),
            },
            _ => panic!("not an object"),
        }
    }
}

struct Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl Parser<'_> {
    fn skip_ws(&mut self) {
        while self.bytes[self.pos].is_ascii_whitespace() {
            self.pos += 1;
        }
    }

    fn expect(&mut self, byte: u8) {
        self.skip_ws();
        assert_eq!(self.bytes[self.pos], byte, "at {}", self.pos);
        self.pos += 1;
    }

    fn value(&mut self) -> Json {
        self.skip_ws();
        match self.bytes[self.pos] {
            b'{' => {
                self.pos += 1;
                let mut map = BTreeMap::new();
                self.skip_ws();
                if self.bytes[self.pos] == b'}' {
                    self.pos += 1;
                    return Json::Object(map);
                }
                loop {
                    self.skip_ws();
                    let key = self.string();
                    self.expect(b':');
                    map.insert(key, self.value());
                    self.skip_ws();
                    self.pos += 1;
                    if self.bytes[self.pos - 1] == b'}' {
                        return Json::Object(map);
                    }
                }
            }
            b'[' => {
                self.pos += 1;
                let mut items = Vec::new();
                self.skip_ws();
                if self.bytes[self.pos] == b']' {
                    self.pos += 1;
                    return Json::Array(items);
                }
                loop {
                    items.push(self.value());
                    self.skip_ws();
                    self.pos += 1;
                    if self.bytes[self.pos - 1] == b']' {
                        return Json::Array(items);
                    }
                }
            }
            b'"' => Json::Str(self.string()),
            b'n' => {
                self.pos += 4;
                Json::Null
            }
            _ => {
                let start = self.pos;
                while self.bytes[self.pos] == b'-' || self.bytes[self.pos].is_ascii_digit() {
                    self.pos += 1;
                }
                Json::Number(
                    std::str::from_utf8(&self.bytes[start..self.pos])
                        .unwrap()
                        .parse()
                        .unwrap(),
                )
            }
        }
    }

    fn string(&mut self) -> String {
        assert_eq!(self.bytes[self.pos], b'"');
        self.pos += 1;
        let mut output = Vec::new();
        loop {
            let byte = self.bytes[self.pos];
            self.pos += 1;
            match byte {
                b'"' => return String::from_utf8(output).unwrap(),
                b'\\' => {
                    let escaped = self.bytes[self.pos];
                    self.pos += 1;
                    output.push(match escaped {
                        b'n' => b'\n',
                        b'r' => b'\r',
                        b't' => b'\t',
                        b'"' | b'\\' | b'/' => escaped,
                        other => panic!("unsupported escape {}", other as char),
                    });
                }
                other => output.push(other),
            }
        }
    }
}
