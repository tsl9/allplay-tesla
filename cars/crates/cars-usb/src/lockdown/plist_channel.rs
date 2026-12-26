// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/transport/LockdownPlistChannel.kt).

use std::sync::Arc;

use base64::Engine;
use base64::alphabet;
use base64::engine::DecodePaddingMode;
use base64::engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig, STANDARD};
use cars_core::DuplexStream;
use cars_core::time::{deadline_after_millis, nano_time, remaining_millis};
use parking_lot::Mutex;

use crate::UsbError;

const LENGTH_BYTES: usize = 4;
pub const DEFAULT_MAXIMUM_MESSAGE_BYTES: usize = 1024 * 1024;
pub const ABSOLUTE_MAXIMUM_MESSAGE_BYTES: usize = 4 * 1024 * 1024;
pub const DEFAULT_TIMEOUT_MILLIS: u64 = 5_000;
pub const MAXIMUM_TIMEOUT_MILLIS: u64 = 5 * 60_000;
const MAXIMUM_NESTING: usize = 64;
const MAXIMUM_DICTIONARY_ENTRIES: usize = 1_024;

/// The small plist value set needed by Lockdown messages.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LockdownPlistValue {
    Dictionary(LockdownPlistDict),
    Text(String),
    Integer(i64),
    Boolean(bool),
    Data(Vec<u8>),
}

impl LockdownPlistValue {
    pub fn text(value: &str) -> Self {
        Self::Text(value.to_owned())
    }

    pub fn as_text(&self) -> Option<&str> {
        match self {
            Self::Text(value) => Some(value),
            _ => None,
        }
    }

    pub fn as_integer(&self) -> Option<i64> {
        match self {
            Self::Integer(value) => Some(*value),
            _ => None,
        }
    }

    pub fn as_boolean(&self) -> Option<bool> {
        match self {
            Self::Boolean(value) => Some(*value),
            _ => None,
        }
    }

    pub fn as_data(&self) -> Option<&[u8]> {
        match self {
            Self::Data(value) => Some(value),
            _ => None,
        }
    }

    pub fn as_dictionary(&self) -> Option<&LockdownPlistDict> {
        match self {
            Self::Dictionary(value) => Some(value),
            _ => None,
        }
    }

    fn from_plist(value: &cars_plist::Value) -> Result<Self, UsbError> {
        match value {
            cars_plist::Value::Bool(value) => Ok(Self::Boolean(*value)),
            cars_plist::Value::Int(value) => Ok(Self::Integer(*value)),
            cars_plist::Value::UInt(value) => i64::try_from(*value)
                .map(Self::Integer)
                .map_err(|_| UsbError::Protocol("Lockdown plist integer is out of range".into())),
            cars_plist::Value::Data(value) => Ok(Self::Data(value.clone())),
            cars_plist::Value::String(value) => Ok(Self::Text(value.clone())),
            cars_plist::Value::Dict(value) => Ok(Self::Dictionary(LockdownPlistDict::from_plist(value)?)),
            _ => Err(UsbError::Protocol("Unsupported Lockdown plist value".into())),
        }
    }
}

/// Insertion-ordered string-keyed dictionary, like Kotlin's `LinkedHashMap`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LockdownPlistDict {
    entries: Vec<(String, LockdownPlistValue)>,
}

impl LockdownPlistDict {
    pub fn new() -> Self {
        Self::default()
    }

    /// Replaces the value of an existing key in place, otherwise appends.
    pub fn insert(&mut self, key: &str, value: LockdownPlistValue) {
        match self.entries.iter_mut().find(|(existing, _)| existing == key) {
            Some(entry) => entry.1 = value,
            None => self.entries.push((key.to_owned(), value)),
        }
    }

    pub fn with(mut self, key: &str, value: LockdownPlistValue) -> Self {
        self.insert(key, value);
        self
    }

    pub fn get(&self, key: &str) -> Option<&LockdownPlistValue> {
        self.entries
            .iter()
            .find(|(existing, _)| existing == key)
            .map(|(_, value)| value)
    }

    pub fn contains_key(&self, key: &str) -> bool {
        self.get(key).is_some()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &LockdownPlistValue)> {
        self.entries.iter().map(|(key, value)| (key.as_str(), value))
    }

    pub fn from_plist(dict: &cars_plist::Dict) -> Result<Self, UsbError> {
        let mut result = Self::new();
        for (key, value) in dict {
            result.insert(key, LockdownPlistValue::from_plist(value)?);
        }
        Ok(result)
    }
}

struct State {
    closed: bool,
    detached: bool,
}

/// Blocking Lockdown plist framing over one already-connected USBMUX TCP byte stream.
///
/// A frame is a four-byte big-endian XML plist byte length followed by UTF-8 XML. This type does
/// not pair, start a session or service, negotiate TLS, or establish any CarPlay/carkit session.
pub struct LockdownPlistChannel {
    connection: Arc<dyn DuplexStream>,
    maximum_message_bytes: usize,
    default_timeout_millis: u64,
    state: Mutex<State>,
    io_lock: Mutex<()>,
}

impl LockdownPlistChannel {
    pub fn new(connection: Arc<dyn DuplexStream>) -> Self {
        Self {
            connection,
            maximum_message_bytes: DEFAULT_MAXIMUM_MESSAGE_BYTES,
            default_timeout_millis: DEFAULT_TIMEOUT_MILLIS,
            state: Mutex::new(State {
                closed: false,
                detached: false,
            }),
            io_lock: Mutex::new(()),
        }
    }

    pub fn with_limits(
        connection: Arc<dyn DuplexStream>,
        maximum_message_bytes: usize,
        default_timeout_millis: u64,
    ) -> Result<Self, UsbError> {
        if !(1..=ABSOLUTE_MAXIMUM_MESSAGE_BYTES).contains(&maximum_message_bytes) {
            return Err(UsbError::InvalidArgument(format!(
                "maximumMessageBytes must be between 1 and {ABSOLUTE_MAXIMUM_MESSAGE_BYTES}"
            )));
        }
        if !(1..=MAXIMUM_TIMEOUT_MILLIS).contains(&default_timeout_millis) {
            return Err(UsbError::InvalidArgument(format!(
                "defaultTimeoutMillis must be between 1 and {MAXIMUM_TIMEOUT_MILLIS}"
            )));
        }
        let mut channel = Self::new(connection);
        channel.maximum_message_bytes = maximum_message_bytes;
        channel.default_timeout_millis = default_timeout_millis;
        Ok(channel)
    }

    /// Sends one root dictionary as a length-prefixed XML plist.
    pub fn send(&self, message: &LockdownPlistDict) -> Result<(), UsbError> {
        let _io = self.io_lock.lock();
        self.check_open()?;
        self.send_locked(message)
    }

    /// Receives one root dictionary, consuming exactly one framed XML plist.
    pub fn receive(&self, timeout_millis: u64) -> Result<LockdownPlistDict, UsbError> {
        let _io = self.io_lock.lock();
        self.check_open()?;
        self.receive_locked(timeout_millis)
    }

    pub fn receive_default(&self) -> Result<LockdownPlistDict, UsbError> {
        self.receive(self.default_timeout_millis)
    }

    /// Sends `message` and receives its corresponding response without interleaving another request.
    pub fn request(&self, message: &LockdownPlistDict, timeout_millis: u64) -> Result<LockdownPlistDict, UsbError> {
        let _io = self.io_lock.lock();
        validate_timeout(timeout_millis)?;
        self.check_open()?;
        self.send_locked(message)?;
        self.receive_locked(timeout_millis)
    }

    pub fn request_default(&self, message: &LockdownPlistDict) -> Result<LockdownPlistDict, UsbError> {
        self.request(message, self.default_timeout_millis)
    }

    /// Permanently closes this channel without closing its stream and transfers stream ownership.
    ///
    /// Detach is serialized after any active request and may succeed exactly once. Later channel
    /// operations fail as closed; later `close` calls are no-ops for the detached stream.
    pub fn detach(&self) -> Result<Arc<dyn DuplexStream>, UsbError> {
        let _io = self.io_lock.lock();
        let mut state = self.state.lock();
        if state.closed {
            let description = if state.detached { "already detached" } else { "closed" };
            return Err(UsbError::DeviceUnavailable(format!(
                "Lockdown plist channel is {description}"
            )));
        }
        state.detached = true;
        state.closed = true;
        Ok(Arc::clone(&self.connection))
    }

    pub fn close(&self) {
        let should_close = {
            let mut state = self.state.lock();
            if state.closed {
                false
            } else {
                state.closed = true;
                true
            }
        };
        if should_close {
            self.connection.close();
        }
    }

    fn send_locked(&self, message: &LockdownPlistDict) -> Result<(), UsbError> {
        let xml = encode_xml(message)?.into_bytes();
        if xml.is_empty() || xml.len() > self.maximum_message_bytes {
            return Err(UsbError::Protocol(format!(
                "Lockdown plist message length {} is outside 1..{}",
                xml.len(),
                self.maximum_message_bytes
            )));
        }
        let length = u32::try_from(xml.len())
            .map_err(|_| UsbError::Protocol("Lockdown plist message length does not fit in 32 bits".into()))?;
        let mut frame = Vec::with_capacity(LENGTH_BYTES + xml.len());
        frame.extend_from_slice(&length.to_be_bytes());
        frame.extend_from_slice(&xml);
        self.connection.send(&frame)?;
        Ok(())
    }

    fn receive_locked(&self, timeout_millis: u64) -> Result<LockdownPlistDict, UsbError> {
        validate_timeout(timeout_millis)?;
        let deadline_nanos = deadline_after_millis(timeout_millis);
        let header = self.read_fully(LENGTH_BYTES, deadline_nanos)?;
        let length = header.iter().fold(0u64, |value, byte| (value << 8) | u64::from(*byte));
        if length < 1 || length > self.maximum_message_bytes as u64 {
            return Err(UsbError::Protocol(format!(
                "Invalid Lockdown plist message length {length} (maximum {})",
                self.maximum_message_bytes
            )));
        }
        let length = usize::try_from(length)
            .map_err(|_| UsbError::Protocol("Lockdown plist message length does not fit in memory".into()))?;
        let xml = self.read_fully(length, deadline_nanos)?;
        parse_xml(&xml)
    }

    fn read_fully(&self, byte_count: usize, deadline_nanos: u64) -> Result<Vec<u8>, UsbError> {
        let mut result = Vec::with_capacity(byte_count);
        while result.len() < byte_count {
            if nano_time() >= deadline_nanos {
                return Err(frame_timed_out());
            }
            let timeout_millis = remaining_millis(deadline_nanos).max(1);
            let chunk = self
                .connection
                .recv(byte_count - result.len(), timeout_millis)?
                .ok_or_else(frame_timed_out)?;
            if chunk.is_empty() {
                return Err(UsbError::Protocol(
                    "USBMUX TCP stream ended inside a Lockdown plist frame".into(),
                ));
            }
            if chunk.len() > byte_count - result.len() {
                return Err(UsbError::Protocol(
                    "USBMUX TCP stream returned more bytes than requested".into(),
                ));
            }
            result.extend_from_slice(&chunk);
        }
        Ok(result)
    }

    fn check_open(&self) -> Result<(), UsbError> {
        if self.state.lock().closed {
            return Err(UsbError::DeviceUnavailable("Lockdown plist channel is closed".into()));
        }
        Ok(())
    }
}

impl Drop for LockdownPlistChannel {
    fn drop(&mut self) {
        self.close();
    }
}

fn frame_timed_out() -> UsbError {
    UsbError::TimedOut("Timed out while reading Lockdown plist frame".into())
}

fn validate_timeout(timeout_millis: u64) -> Result<(), UsbError> {
    if !(1..=MAXIMUM_TIMEOUT_MILLIS).contains(&timeout_millis) {
        return Err(UsbError::InvalidArgument(format!(
            "timeoutMillis must be between 1 and {MAXIMUM_TIMEOUT_MILLIS}"
        )));
    }
    Ok(())
}

fn protocol(message: impl Into<String>) -> UsbError {
    UsbError::Protocol(message.into())
}

/// Encodes one root dictionary as the XML plist document Lockdown expects.
pub fn encode_xml(message: &LockdownPlistDict) -> Result<String, UsbError> {
    let mut out = String::new();
    out.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>");
    out.push_str(
        "<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">",
    );
    out.push_str("<plist version=\"1.0\">");
    append_dictionary(&mut out, message, 0)?;
    out.push_str("</plist>");
    Ok(out)
}

fn append_dictionary(out: &mut String, dictionary: &LockdownPlistDict, depth: usize) -> Result<(), UsbError> {
    if depth > MAXIMUM_NESTING {
        return Err(protocol(format!("Lockdown plist nesting exceeds {MAXIMUM_NESTING}")));
    }
    if dictionary.len() > MAXIMUM_DICTIONARY_ENTRIES {
        return Err(protocol(format!(
            "Lockdown plist dictionary exceeds {MAXIMUM_DICTIONARY_ENTRIES} entries"
        )));
    }
    out.push_str("<dict>");
    for (key, value) in dictionary.iter() {
        out.push_str("<key>");
        append_escaped(out, key);
        out.push_str("</key>");
        append_value(out, value, depth + 1)?;
    }
    out.push_str("</dict>");
    Ok(())
}

fn append_value(out: &mut String, value: &LockdownPlistValue, depth: usize) -> Result<(), UsbError> {
    if depth > MAXIMUM_NESTING {
        return Err(protocol(format!("Lockdown plist nesting exceeds {MAXIMUM_NESTING}")));
    }
    match value {
        LockdownPlistValue::Dictionary(dictionary) => append_dictionary(out, dictionary, depth)?,
        LockdownPlistValue::Text(text) => {
            out.push_str("<string>");
            append_escaped(out, text);
            out.push_str("</string>");
        }
        LockdownPlistValue::Integer(value) => {
            out.push_str("<integer>");
            out.push_str(&value.to_string());
            out.push_str("</integer>");
        }
        LockdownPlistValue::Boolean(value) => out.push_str(if *value { "<true/>" } else { "<false/>" }),
        LockdownPlistValue::Data(bytes) => {
            out.push_str("<data>");
            out.push_str(&STANDARD.encode(bytes));
            out.push_str("</data>");
        }
    }
    Ok(())
}

fn append_escaped(out: &mut String, value: &str) {
    for character in value.chars() {
        match character {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            other => out.push(other),
        }
    }
}

/// Parses one framed XML plist body into its root dictionary.
pub fn parse_xml(xml: &[u8]) -> Result<LockdownPlistDict, UsbError> {
    let text = String::from_utf8_lossy(xml);
    let mut parser = XmlParser::new(&text);
    match parser.next_tag()? {
        Tag::Start(name) if name == "plist" => {}
        _ => return Err(protocol("Lockdown plist root must be <plist>")),
    }
    let root_name = match parser.next_tag()? {
        Tag::Start(name) => name,
        Tag::End(_) => return Err(protocol("Lockdown plist must contain exactly one root value")),
    };
    let value = parse_value(&mut parser, &root_name, 0)?;
    match parser.next_tag()? {
        Tag::End(name) if name == "plist" => {}
        _ => return Err(protocol("Lockdown plist must contain exactly one root value")),
    }
    loop {
        match parser.next_token()? {
            Token::Eof => break,
            Token::Text(text) if text.chars().all(char::is_whitespace) => {}
            _ => return Err(protocol("Unexpected content after Lockdown plist")),
        }
    }
    match value {
        LockdownPlistValue::Dictionary(dictionary) => Ok(dictionary),
        _ => Err(protocol("Lockdown plist root value must be <dict>")),
    }
}

fn parse_value(parser: &mut XmlParser<'_>, name: &str, depth: usize) -> Result<LockdownPlistValue, UsbError> {
    if depth > MAXIMUM_NESTING {
        return Err(protocol(format!("Lockdown plist nesting exceeds {MAXIMUM_NESTING}")));
    }
    match name {
        "dict" => {
            let mut entries = LockdownPlistDict::new();
            loop {
                match parser.next_tag()? {
                    Tag::Start(entry_name) => {
                        if entry_name != "key" || entries.len() == MAXIMUM_DICTIONARY_ENTRIES {
                            return Err(protocol("Invalid Lockdown plist dictionary"));
                        }
                        let key = parser.simple_text("key")?;
                        if entries.contains_key(&key) {
                            return Err(protocol(format!("Duplicate Lockdown plist key '{key}'")));
                        }
                        let value_name = match parser.next_tag()? {
                            Tag::Start(value_name) => value_name,
                            Tag::End(_) => return Err(protocol("Lockdown plist dictionary value is missing")),
                        };
                        let value = parse_value(parser, &value_name, depth + 1)?;
                        entries.insert(&key, value);
                    }
                    Tag::End(end_name) => {
                        if end_name != "dict" {
                            return Err(protocol("Invalid Lockdown plist dictionary"));
                        }
                        return Ok(LockdownPlistValue::Dictionary(entries));
                    }
                }
            }
        }
        "string" => Ok(LockdownPlistValue::Text(parser.simple_text("string")?)),
        "integer" => parser
            .simple_text("integer")?
            .trim()
            .parse::<i64>()
            .map(LockdownPlistValue::Integer)
            .map_err(|_| protocol("Invalid Lockdown plist integer")),
        "true" => {
            parser.require_empty("true")?;
            Ok(LockdownPlistValue::Boolean(true))
        }
        "false" => {
            parser.require_empty("false")?;
            Ok(LockdownPlistValue::Boolean(false))
        }
        "data" => {
            let encoded: String = parser
                .simple_text("data")?
                .chars()
                .filter(|character| !character.is_whitespace())
                .collect();
            decode_base64(&encoded)
                .map(LockdownPlistValue::Data)
                .map_err(|_| protocol("Invalid base64 Lockdown plist data"))
        }
        other => Err(protocol(format!("Unsupported Lockdown plist value <{other}>"))),
    }
}

fn decode_base64(encoded: &str) -> Result<Vec<u8>, base64::DecodeError> {
    let lenient = GeneralPurpose::new(
        &alphabet::STANDARD,
        GeneralPurposeConfig::new()
            .with_decode_padding_mode(DecodePaddingMode::Indifferent)
            .with_decode_allow_trailing_bits(true),
    );
    lenient.decode(encoded)
}

enum Token {
    Start(String),
    End(String),
    Text(String),
    BadEntity,
    Other,
    Eof,
}

enum Tag {
    Start(String),
    End(String),
}

fn invalid_xml(message: &str) -> UsbError {
    protocol(format!("Invalid Lockdown plist XML: {message}"))
}

struct XmlParser<'a> {
    source: &'a str,
    position: usize,
    open: Vec<String>,
    pending_end: Option<String>,
}

impl<'a> XmlParser<'a> {
    fn new(source: &'a str) -> Self {
        Self {
            source,
            position: 0,
            open: Vec::new(),
            pending_end: None,
        }
    }

    fn rest(&self) -> &'a str {
        self.source.get(self.position..).unwrap_or("")
    }

    fn next_tag(&mut self) -> Result<Tag, UsbError> {
        loop {
            match self.next_token()? {
                Token::Start(name) => return Ok(Tag::Start(name)),
                Token::End(name) => return Ok(Tag::End(name)),
                Token::Text(text) if text.chars().all(char::is_whitespace) => {}
                Token::Text(_) | Token::BadEntity => return Err(invalid_xml("unexpected text")),
                Token::Other => {}
                Token::Eof => return Err(invalid_xml("unexpected end of document")),
            }
        }
    }

    fn simple_text(&mut self, name: &str) -> Result<String, UsbError> {
        let mut text = String::new();
        loop {
            match self.next_token()? {
                Token::Text(chunk) => text.push_str(&chunk),
                Token::BadEntity => return Err(protocol(format!("Unknown entity in Lockdown plist <{name}>"))),
                Token::Other => {}
                Token::End(end_name) => {
                    if end_name != name {
                        return Err(protocol(format!("Invalid Lockdown plist <{name}>")));
                    }
                    return Ok(text);
                }
                Token::Start(_) => {
                    return Err(protocol(format!("Lockdown plist <{name}> must not contain elements")));
                }
                Token::Eof => return Err(protocol(format!("Lockdown plist ended inside <{name}>"))),
            }
        }
    }

    fn require_empty(&mut self, name: &str) -> Result<(), UsbError> {
        match self.next_tag()? {
            Tag::End(end_name) if end_name == name => Ok(()),
            _ => Err(protocol(format!("Lockdown plist <{name}> must be empty"))),
        }
    }

    fn next_token(&mut self) -> Result<Token, UsbError> {
        if let Some(name) = self.pending_end.take() {
            self.open.pop();
            return Ok(Token::End(name));
        }
        let rest = self.rest();
        if rest.is_empty() {
            return Ok(Token::Eof);
        }
        if !rest.starts_with('<') {
            let end = rest.find('<').unwrap_or(rest.len());
            self.position += end;
            return Ok(match decode_entities(&rest[..end]) {
                Some(text) => Token::Text(text),
                None => Token::BadEntity,
            });
        }
        if rest.starts_with("<?") {
            self.skip_until("?>", 2)?;
            return Ok(Token::Other);
        }
        if rest.starts_with("<!--") {
            self.skip_until("-->", 4)?;
            return Ok(Token::Other);
        }
        if let Some(body) = rest.strip_prefix("<![CDATA[") {
            let end = body
                .find("]]>")
                .ok_or_else(|| invalid_xml("unterminated CDATA section"))?;
            self.position += "<![CDATA[".len() + end + "]]>".len();
            return Ok(Token::Text(body[..end].to_owned()));
        }
        if rest.starts_with("<!") {
            self.skip_declaration()?;
            return Ok(Token::Other);
        }
        if rest.starts_with("</") {
            return self.end_tag();
        }
        self.start_tag()
    }

    fn skip_until(&mut self, terminator: &str, prefix: usize) -> Result<(), UsbError> {
        let body = self.rest().get(prefix..).unwrap_or("");
        let end = body
            .find(terminator)
            .ok_or_else(|| invalid_xml("unterminated markup"))?;
        self.position += prefix + end + terminator.len();
        Ok(())
    }

    fn skip_declaration(&mut self) -> Result<(), UsbError> {
        let mut bracket_depth = 0usize;
        let mut quote: Option<char> = None;
        for (index, character) in self.rest().char_indices() {
            match (quote, character) {
                (Some(open), c) if c == open => quote = None,
                (Some(_), _) => {}
                (None, '"' | '\'') => quote = Some(character),
                (None, '[') => bracket_depth += 1,
                (None, ']') => bracket_depth = bracket_depth.saturating_sub(1),
                (None, '>') if bracket_depth == 0 => {
                    self.position += index + 1;
                    return Ok(());
                }
                _ => {}
            }
        }
        Err(invalid_xml("unterminated declaration"))
    }

    fn end_tag(&mut self) -> Result<Token, UsbError> {
        let rest = self.rest();
        let end = rest.find('>').ok_or_else(|| invalid_xml("unterminated end tag"))?;
        let name = rest[2..end].trim();
        match self.open.last() {
            Some(open) if open == name => {}
            _ => return Err(invalid_xml("mismatched end tag")),
        }
        let name = name.to_owned();
        self.open.pop();
        self.position += end + 1;
        Ok(Token::End(name))
    }

    fn start_tag(&mut self) -> Result<Token, UsbError> {
        let rest = self.rest();
        let name_end = rest[1..]
            .find(|c: char| c.is_whitespace() || matches!(c, '>' | '/' | '='))
            .map(|index| index + 1)
            .ok_or_else(|| invalid_xml("unterminated start tag"))?;
        let name = &rest[1..name_end];
        if name.is_empty() {
            return Err(invalid_xml("empty tag name"));
        }
        let mut cursor = name_end;
        loop {
            cursor += rest[cursor..].len() - rest[cursor..].trim_start().len();
            let tail = &rest[cursor..];
            if tail.starts_with("/>") {
                self.position += cursor + 2;
                self.open.push(name.to_owned());
                self.pending_end = Some(name.to_owned());
                return Ok(Token::Start(name.to_owned()));
            }
            if tail.starts_with('>') {
                self.position += cursor + 1;
                self.open.push(name.to_owned());
                return Ok(Token::Start(name.to_owned()));
            }
            let attribute_end = tail
                .find(|c: char| c.is_whitespace() || matches!(c, '>' | '/' | '='))
                .ok_or_else(|| invalid_xml("unterminated start tag"))?;
            if attribute_end == 0 {
                return Err(invalid_xml("malformed attribute"));
            }
            cursor += attribute_end;
            cursor += rest[cursor..].len() - rest[cursor..].trim_start().len();
            if !rest[cursor..].starts_with('=') {
                return Err(invalid_xml("attribute without value"));
            }
            cursor += 1;
            cursor += rest[cursor..].len() - rest[cursor..].trim_start().len();
            let quote = rest[cursor..]
                .chars()
                .next()
                .filter(|c| matches!(c, '"' | '\''))
                .ok_or_else(|| invalid_xml("unquoted attribute value"))?;
            let value_start = cursor + 1;
            let value_length = rest[value_start..]
                .find(quote)
                .ok_or_else(|| invalid_xml("unterminated attribute value"))?;
            cursor = value_start + value_length + 1;
        }
    }
}

fn decode_entities(raw: &str) -> Option<String> {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(index) = rest.find('&') {
        out.push_str(&rest[..index]);
        let after = &rest[index + 1..];
        let end = after.find(';')?;
        let entity = &after[..end];
        match entity {
            "amp" => out.push('&'),
            "lt" => out.push('<'),
            "gt" => out.push('>'),
            "quot" => out.push('"'),
            "apos" => out.push('\''),
            _ => {
                let digits = entity.strip_prefix('#')?;
                let code = match digits.strip_prefix(['x', 'X']) {
                    Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                    None => digits.parse::<u32>().ok()?,
                };
                out.push(char::from_u32(code)?);
            }
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    Some(out)
}

#[cfg(test)]
pub(crate) mod scripted {
    use std::sync::Arc;
    use std::thread::JoinHandle;

    use cars_core::DuplexStream;
    use cars_core::testing::duplex_pair;
    use parking_lot::Mutex;

    use super::{LockdownPlistChannel, LockdownPlistDict, LockdownPlistValue};
    use crate::{DeviceConnector, UsbError};

    pub(crate) type Script = Arc<dyn Fn(u16, LockdownPlistChannel) + Send + Sync>;

    /// A connector whose every connection is served by a scripted lockdownd thread.
    pub(crate) struct ScriptedConnector {
        script: Script,
        connects: Mutex<Vec<u16>>,
        threads: Mutex<Vec<JoinHandle<()>>>,
    }

    impl ScriptedConnector {
        pub(crate) fn new(script: impl Fn(u16, LockdownPlistChannel) + Send + Sync + 'static) -> Arc<Self> {
            Arc::new(Self {
                script: Arc::new(script),
                connects: Mutex::new(Vec::new()),
                threads: Mutex::new(Vec::new()),
            })
        }

        pub(crate) fn ports(&self) -> Vec<u16> {
            self.connects.lock().clone()
        }

        pub(crate) fn join(&self) {
            let threads: Vec<_> = self.threads.lock().drain(..).collect();
            for thread in threads {
                thread.join().unwrap();
            }
        }
    }

    impl DeviceConnector for ScriptedConnector {
        fn connect(&self, port: u16, _timeout_millis: u64) -> Result<Arc<dyn DuplexStream>, UsbError> {
            self.connects.lock().push(port);
            let (client, server) = duplex_pair();
            let script = Arc::clone(&self.script);
            let thread = std::thread::Builder::new()
                .name(format!("scripted-lockdownd-{port}"))
                .spawn(move || script(port, LockdownPlistChannel::new(server)))
                .unwrap();
            self.threads.lock().push(thread);
            Ok(client)
        }

        fn close(&self) {}
    }

    pub(crate) fn dict(pairs: Vec<(&str, LockdownPlistValue)>) -> LockdownPlistDict {
        pairs
            .into_iter()
            .fold(LockdownPlistDict::new(), |dict, (key, value)| dict.with(key, value))
    }

    pub(crate) fn text(value: &str) -> LockdownPlistValue {
        LockdownPlistValue::text(value)
    }

    pub(crate) fn device_public_key_pem() -> &'static [u8] {
        use rsa::pkcs1::{EncodeRsaPublicKey, LineEnding};
        static PEM: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();
        PEM.get_or_init(|| {
            let key = rsa::PrivateKey::new(&mut rand::rngs::SysRng, 2048).unwrap();
            key.to_public_key().to_pkcs1_pem(LineEnding::LF).unwrap().into_bytes()
        })
    }

    pub(crate) fn pair_record() -> &'static crate::LockdownPairRecord {
        static RECORD: std::sync::OnceLock<crate::LockdownPairRecord> = std::sync::OnceLock::new();
        RECORD.get_or_init(|| {
            crate::lockdown::pair_record::LockdownPairRecordGenerator::generate(
                device_public_key_pem(),
                "aa:bb:cc:dd:ee:ff",
                "HOST-ID",
                "SYSTEM-BUID",
            )
            .unwrap()
        })
    }

    pub(crate) fn request_name(request: &LockdownPlistDict) -> String {
        request
            .get("Request")
            .and_then(LockdownPlistValue::as_text)
            .unwrap_or_default()
            .to_owned()
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use cars_core::testing::duplex_pair;

    use super::scripted::{dict, text};
    use super::*;

    fn kind(error: &UsbError) -> &'static str {
        match error {
            UsbError::Protocol(_) => "protocol",
            UsbError::TimedOut(_) => "timed_out",
            UsbError::DeviceUnavailable(_) => "device_unavailable",
            UsbError::InvalidArgument(_) => "invalid_argument",
            _ => "other",
        }
    }

    fn frame(xml: &str) -> Vec<u8> {
        let mut bytes = (xml.len() as u32).to_be_bytes().to_vec();
        bytes.extend_from_slice(xml.as_bytes());
        bytes
    }

    #[test]
    fn xml_round_trip_covers_every_value_kind() {
        let message = dict(vec![
            ("Label", text("carplay")),
            ("Count", LockdownPlistValue::Integer(-42)),
            ("Max", LockdownPlistValue::Integer(i64::MAX)),
            ("Min", LockdownPlistValue::Integer(i64::MIN)),
            ("Yes", LockdownPlistValue::Boolean(true)),
            ("No", LockdownPlistValue::Boolean(false)),
            ("Blob", LockdownPlistValue::Data(vec![0, 1, 2, 253, 254, 255])),
            ("Empty", LockdownPlistValue::Data(Vec::new())),
            ("Blank", text("")),
            (
                "Nested",
                LockdownPlistValue::Dictionary(dict(vec![("Inner", text("value"))])),
            ),
            ("Escaped", text("a&b<c>d\"e'f &amp; <tag>")),
            ("Unicode", text("caf\u{e9} \u{1f697}")),
        ]);
        let xml = encode_xml(&message).unwrap();
        assert_eq!(parse_xml(xml.as_bytes()).unwrap(), message);
        let parsed = parse_xml(xml.as_bytes()).unwrap();
        let keys: Vec<&str> = parsed.iter().map(|(key, _)| key).collect();
        assert_eq!(keys[0], "Label");
        assert_eq!(keys[11], "Unicode");
    }

    #[test]
    fn xml_encoding_is_the_exact_document_lockdownd_expects() {
        let message = dict(vec![
            ("Request", text("a&b<c>\"d'")),
            ("Port", LockdownPlistValue::Integer(7)),
            ("SSL", LockdownPlistValue::Boolean(true)),
            ("Off", LockdownPlistValue::Boolean(false)),
            ("Bytes", LockdownPlistValue::Data(b"hello".to_vec())),
        ]);
        assert_eq!(
            encode_xml(&message).unwrap(),
            concat!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>",
                "<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" ",
                "\"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">",
                "<plist version=\"1.0\"><dict>",
                "<key>Request</key><string>a&amp;b&lt;c&gt;&quot;d&apos;</string>",
                "<key>Port</key><integer>7</integer>",
                "<key>SSL</key><true/>",
                "<key>Off</key><false/>",
                "<key>Bytes</key><data>aGVsbG8=</data>",
                "</dict></plist>"
            )
        );
    }

    #[test]
    fn xml_parser_reads_a_pretty_printed_apple_document() {
        let xml = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
            <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
            <plist version=\"1.0\">\n<!-- note -->\n<dict>\n\t<key>Request</key>\n\t<string>Pair &amp; &#65;&#x42;&lt;</string>\n\
            \t<key>Cdata</key>\n\t<string><![CDATA[<raw & text>]]></string>\n\
            \t<key>Port</key>\n\t<integer> 62078 </integer>\n\
            \t<key>Flag</key>\n\t<true/>\n\t<key>Other</key>\n\t<false></false>\n\
            \t<key>Data</key>\n\t<data>\n\taGVs\n\tbG8=\n\t</data>\n\
            \t<key>Self</key>\n\t<string/>\n\t<key>Sub</key>\n\t<dict/>\n</dict>\n</plist>\n";
        let parsed = parse_xml(xml.as_bytes()).unwrap();
        assert_eq!(
            parsed.get("Request").and_then(LockdownPlistValue::as_text),
            Some("Pair & AB<")
        );
        assert_eq!(
            parsed.get("Cdata").and_then(LockdownPlistValue::as_text),
            Some("<raw & text>")
        );
        assert_eq!(parsed.get("Port").and_then(LockdownPlistValue::as_integer), Some(62078));
        assert_eq!(parsed.get("Flag").and_then(LockdownPlistValue::as_boolean), Some(true));
        assert_eq!(
            parsed.get("Other").and_then(LockdownPlistValue::as_boolean),
            Some(false)
        );
        assert_eq!(
            parsed.get("Data").and_then(LockdownPlistValue::as_data),
            Some(&b"hello"[..])
        );
        assert_eq!(parsed.get("Self").and_then(LockdownPlistValue::as_text), Some(""));
        assert_eq!(
            parsed.get("Sub").and_then(LockdownPlistValue::as_dictionary),
            Some(&LockdownPlistDict::new())
        );
    }

    #[test]
    fn xml_parser_accepts_unpadded_base64() {
        let xml = "<plist><dict><key>A</key><data>aGVsbG8</data></dict></plist>";
        let parsed = parse_xml(xml.as_bytes()).unwrap();
        assert_eq!(
            parsed.get("A").and_then(LockdownPlistValue::as_data),
            Some(&b"hello"[..])
        );
    }

    #[test]
    fn xml_parser_rejects_malformed_documents() {
        let cases: Vec<(&str, &str)> = vec![
            ("<dict></dict>", "Lockdown plist root must be <plist>"),
            ("", "Invalid Lockdown plist XML: unexpected end of document"),
            ("<plist></plist>", "Lockdown plist must contain exactly one root value"),
            (
                "<plist><dict></dict><dict></dict></plist>",
                "Lockdown plist must contain exactly one root value",
            ),
            (
                "<plist><dict></dict></plist><x/>",
                "Unexpected content after Lockdown plist",
            ),
            (
                "<plist><dict></dict></plist>junk",
                "Unexpected content after Lockdown plist",
            ),
            (
                "<plist><string>x</string></plist>",
                "Lockdown plist root value must be <dict>",
            ),
            (
                "<plist><dict><key>A</key><string>1</string><key>A</key><string>2</string></dict></plist>",
                "Duplicate Lockdown plist key 'A'",
            ),
            (
                "<plist><dict><key>A</key></dict></plist>",
                "Lockdown plist dictionary value is missing",
            ),
            (
                "<plist><dict><string>A</string></dict></plist>",
                "Invalid Lockdown plist dictionary",
            ),
            (
                "<plist><dict><key>A</key><real>1.5</real></dict></plist>",
                "Unsupported Lockdown plist value <real>",
            ),
            (
                "<plist><dict><key>A</key><array/></dict></plist>",
                "Unsupported Lockdown plist value <array>",
            ),
            (
                "<plist><dict><key>A</key><integer>abc</integer></dict></plist>",
                "Invalid Lockdown plist integer",
            ),
            (
                "<plist><dict><key>A</key><integer>99999999999999999999</integer></dict></plist>",
                "Invalid Lockdown plist integer",
            ),
            (
                "<plist><dict><key>A</key><data>@@@@</data></dict></plist>",
                "Invalid base64 Lockdown plist data",
            ),
            (
                "<plist><dict><key>A</key><string>&bogus;</string></dict></plist>",
                "Unknown entity in Lockdown plist <string>",
            ),
            (
                "<plist><dict><key>A</key><true>x</true></dict></plist>",
                "Invalid Lockdown plist XML: unexpected text",
            ),
            (
                "<plist><dict><key>A</key><true><x/></true></dict></plist>",
                "Lockdown plist <true> must be empty",
            ),
            (
                "<plist><dict><key>A</key><string><b/></string></dict></plist>",
                "Lockdown plist <string> must not contain elements",
            ),
            (
                "<plist><dict><key>A</key><string>x</dict></plist>",
                "Invalid Lockdown plist XML: mismatched end tag",
            ),
            (
                "<plist><dict><key>A</key><string>x",
                "Lockdown plist ended inside <string>",
            ),
            (
                "<plist><dict>text</dict></plist>",
                "Invalid Lockdown plist XML: unexpected text",
            ),
            (
                "<plist><dict a=b></dict></plist>",
                "Invalid Lockdown plist XML: unquoted attribute value",
            ),
        ];
        for (xml, expected) in cases {
            let error = parse_xml(xml.as_bytes()).unwrap_err();
            assert_eq!(kind(&error), "protocol", "{xml}");
            assert_eq!(error.to_string(), expected, "{xml}");
        }
    }

    #[test]
    fn xml_nesting_beyond_the_limit_is_rejected_both_ways() {
        let mut deep = LockdownPlistDict::new();
        for _ in 0..70 {
            deep = dict(vec![("K", LockdownPlistValue::Dictionary(deep))]);
        }
        assert_eq!(
            encode_xml(&deep).unwrap_err().to_string(),
            "Lockdown plist nesting exceeds 64"
        );

        let mut xml = String::from("<plist>");
        for _ in 0..70 {
            xml.push_str("<dict><key>K</key>");
        }
        xml.push_str("<string>x</string>");
        for _ in 0..70 {
            xml.push_str("</dict>");
        }
        xml.push_str("</plist>");
        assert_eq!(
            parse_xml(xml.as_bytes()).unwrap_err().to_string(),
            "Lockdown plist nesting exceeds 64"
        );
    }

    #[test]
    fn xml_dictionary_entry_limit_is_enforced() {
        let mut message = LockdownPlistDict::new();
        for index in 0..=1_024 {
            message.insert(&format!("K{index}"), LockdownPlistValue::Integer(index));
        }
        assert_eq!(
            encode_xml(&message).unwrap_err().to_string(),
            "Lockdown plist dictionary exceeds 1024 entries"
        );
        let mut xml = String::from("<plist><dict>");
        for index in 0..=1_024 {
            xml.push_str(&format!("<key>K{index}</key><integer>{index}</integer>"));
        }
        xml.push_str("</dict></plist>");
        assert_eq!(
            parse_xml(xml.as_bytes()).unwrap_err().to_string(),
            "Invalid Lockdown plist dictionary"
        );
    }

    #[test]
    fn dictionary_insert_replaces_in_place() {
        let mut dictionary = dict(vec![("A", text("1")), ("B", text("2"))]);
        dictionary.insert("A", text("3"));
        let entries: Vec<_> = dictionary
            .iter()
            .map(|(key, value)| (key.to_owned(), value.as_text().unwrap().to_owned()))
            .collect();
        assert_eq!(
            entries,
            vec![("A".to_owned(), "3".to_owned()), ("B".to_owned(), "2".to_owned())]
        );
    }

    #[test]
    fn plist_values_convert_from_cars_plist() {
        let mut inner = cars_plist::Dict::new();
        inner.insert("Flag".into(), cars_plist::Value::Bool(true));
        let mut outer = cars_plist::Dict::new();
        outer.insert("Name".into(), cars_plist::Value::String("x".into()));
        outer.insert("Bytes".into(), cars_plist::Value::Data(vec![1, 2]));
        outer.insert("Number".into(), cars_plist::Value::Int(5));
        outer.insert("Inner".into(), cars_plist::Value::Dict(inner));
        let converted = LockdownPlistDict::from_plist(&outer).unwrap();
        assert_eq!(converted.get("Name"), Some(&text("x")));
        assert_eq!(converted.get("Bytes"), Some(&LockdownPlistValue::Data(vec![1, 2])));
        assert_eq!(converted.get("Number"), Some(&LockdownPlistValue::Integer(5)));
        assert_eq!(
            converted.get("Inner"),
            Some(&LockdownPlistValue::Dictionary(dict(vec![(
                "Flag",
                LockdownPlistValue::Boolean(true)
            )])))
        );
        outer.insert("Real".into(), cars_plist::Value::Real(1.5));
        assert!(LockdownPlistDict::from_plist(&outer).is_err());
    }

    #[test]
    fn send_writes_a_big_endian_length_then_the_xml() {
        let (client, server) = duplex_pair();
        let channel = LockdownPlistChannel::new(client);
        let message = dict(vec![("Request", text("QueryType"))]);
        channel.send(&message).unwrap();
        let wire = server.recv(65_536, 1_000).unwrap().unwrap();
        let xml = encode_xml(&message).unwrap();
        assert_eq!(wire, frame(&xml));
        assert_eq!(u32::from_be_bytes(wire[..4].try_into().unwrap()) as usize, xml.len());
    }

    #[test]
    fn receive_reassembles_a_message_split_across_recv_calls() {
        let (client, server) = duplex_pair();
        let channel = LockdownPlistChannel::new(client);
        let message = dict(vec![
            ("Request", text("Split")),
            ("Port", LockdownPlistValue::Integer(9)),
        ]);
        let wire = frame(&encode_xml(&message).unwrap());
        let writer = std::thread::spawn(move || {
            for piece in [&wire[..1], &wire[1..3], &wire[3..9], &wire[9..40], &wire[40..]] {
                server.send(piece).unwrap();
                std::thread::sleep(Duration::from_millis(30));
            }
            server
        });
        assert_eq!(channel.receive(5_000).unwrap(), message);
        let _server = writer.join().unwrap();
    }

    #[test]
    fn receive_consumes_exactly_one_frame_at_a_time() {
        let (client, server) = duplex_pair();
        let channel = LockdownPlistChannel::new(client);
        let first = dict(vec![("N", LockdownPlistValue::Integer(1))]);
        let second = dict(vec![("N", LockdownPlistValue::Integer(2))]);
        let mut wire = frame(&encode_xml(&first).unwrap());
        wire.extend(frame(&encode_xml(&second).unwrap()));
        server.send(&wire).unwrap();
        assert_eq!(channel.receive(1_000).unwrap(), first);
        assert_eq!(channel.receive(1_000).unwrap(), second);
    }

    #[test]
    fn oversized_and_zero_lengths_are_rejected_before_reading_a_body() {
        let (client, server) = duplex_pair();
        let channel = LockdownPlistChannel::new(client);
        server.send(&(2 * 1024 * 1024u32).to_be_bytes()).unwrap();
        let error = channel.receive(1_000).unwrap_err();
        assert_eq!(kind(&error), "protocol");
        assert_eq!(
            error.to_string(),
            "Invalid Lockdown plist message length 2097152 (maximum 1048576)"
        );

        server.send(&0u32.to_be_bytes()).unwrap();
        assert_eq!(
            channel.receive(1_000).unwrap_err().to_string(),
            "Invalid Lockdown plist message length 0 (maximum 1048576)"
        );

        server.send(&u32::MAX.to_be_bytes()).unwrap();
        assert_eq!(
            channel.receive(1_000).unwrap_err().to_string(),
            "Invalid Lockdown plist message length 4294967295 (maximum 1048576)"
        );
    }

    #[test]
    fn a_lower_maximum_applies_to_both_directions() {
        let (client, server) = duplex_pair();
        let channel = LockdownPlistChannel::with_limits(client, 64, 1_000).unwrap();
        let big = dict(vec![("Request", text(&"x".repeat(200)))]);
        let error = channel.send(&big).unwrap_err();
        assert_eq!(kind(&error), "protocol");
        assert!(error.to_string().starts_with("Lockdown plist message length "));
        assert!(error.to_string().ends_with(" is outside 1..64"));
        server.send(&65u32.to_be_bytes()).unwrap();
        assert_eq!(
            channel.receive_default().unwrap_err().to_string(),
            "Invalid Lockdown plist message length 65 (maximum 64)"
        );
    }

    #[test]
    fn limits_are_validated() {
        let (client, _server) = duplex_pair();
        for (max, timeout) in [(0usize, 1_000u64), (4 * 1024 * 1024 + 1, 1_000), (1, 0), (1, 300_001)] {
            let error = LockdownPlistChannel::with_limits(Arc::clone(&client), max, timeout)
                .err()
                .unwrap();
            assert_eq!(kind(&error), "invalid_argument");
        }
        assert!(LockdownPlistChannel::with_limits(Arc::clone(&client), 4 * 1024 * 1024, 300_000).is_ok());
        let channel = LockdownPlistChannel::new(client);
        let message = dict(vec![("A", text("b"))]);
        assert_eq!(kind(&channel.request(&message, 0).unwrap_err()), "invalid_argument");
        assert_eq!(kind(&channel.receive(300_001).unwrap_err()), "invalid_argument");
    }

    #[test]
    fn receive_times_out_when_the_peer_is_silent() {
        let (client, _server) = duplex_pair();
        let channel = LockdownPlistChannel::new(client);
        let started = Instant::now();
        let error = channel.receive(120).unwrap_err();
        assert_eq!(kind(&error), "timed_out");
        assert_eq!(error.to_string(), "Timed out while reading Lockdown plist frame");
        assert!(started.elapsed() >= Duration::from_millis(100));
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn receive_times_out_inside_a_partial_frame() {
        let (client, server) = duplex_pair();
        let channel = LockdownPlistChannel::new(client);
        server.send(&[0, 0, 1, 0, b'<']).unwrap();
        assert_eq!(kind(&channel.receive(150).unwrap_err()), "timed_out");
    }

    #[test]
    fn receive_fails_when_the_stream_ends_inside_a_frame() {
        let (client, server) = duplex_pair();
        let channel = LockdownPlistChannel::new(client);
        server.send(&[0, 0, 1, 0, b'<']).unwrap();
        server.close();
        let error = channel.receive(1_000).unwrap_err();
        assert_eq!(kind(&error), "protocol");
        assert_eq!(
            error.to_string(),
            "USBMUX TCP stream ended inside a Lockdown plist frame"
        );
    }

    #[test]
    fn receive_rejects_a_frame_that_is_not_a_plist() {
        let (client, server) = duplex_pair();
        let channel = LockdownPlistChannel::new(client);
        server.send(&frame("not xml at all")).unwrap();
        assert_eq!(kind(&channel.receive(1_000).unwrap_err()), "protocol");
    }

    #[test]
    fn request_sends_then_returns_the_response() {
        let (client, server) = duplex_pair();
        let channel = LockdownPlistChannel::new(client);
        let reply = dict(vec![("Type", text("com.apple.mobile.lockdown"))]);
        let peer = std::thread::spawn(move || {
            let server_channel = LockdownPlistChannel::new(server);
            let request = server_channel.receive(2_000).unwrap();
            server_channel.send(&reply).unwrap();
            request
        });
        let response = channel
            .request(&dict(vec![("Request", text("QueryType"))]), 2_000)
            .unwrap();
        assert_eq!(
            response.get("Type").and_then(LockdownPlistValue::as_text),
            Some("com.apple.mobile.lockdown")
        );
        let request = peer.join().unwrap();
        assert_eq!(
            request.get("Request").and_then(LockdownPlistValue::as_text),
            Some("QueryType")
        );
    }

    #[test]
    fn close_is_idempotent_and_later_operations_fail() {
        let (client, server) = duplex_pair();
        let channel = LockdownPlistChannel::new(client);
        channel.close();
        channel.close();
        let message = dict(vec![("A", text("b"))]);
        for error in [
            channel.send(&message).unwrap_err(),
            channel.receive(100).unwrap_err(),
            channel.request(&message, 100).unwrap_err(),
            channel.detach().err().unwrap(),
        ] {
            assert_eq!(kind(&error), "device_unavailable");
            assert_eq!(error.to_string(), "Lockdown plist channel is closed");
        }
        assert_eq!(server.recv(16, 500).unwrap(), Some(Vec::new()));
    }

    #[test]
    fn detach_hands_the_stream_on_exactly_once() {
        let (client, server) = duplex_pair();
        let channel = LockdownPlistChannel::new(client);
        let stream = channel.detach().unwrap();
        let again = channel.detach().err().unwrap();
        assert_eq!(kind(&again), "device_unavailable");
        assert_eq!(again.to_string(), "Lockdown plist channel is already detached");
        let message = dict(vec![("A", text("b"))]);
        assert_eq!(
            channel.send(&message).unwrap_err().to_string(),
            "Lockdown plist channel is closed"
        );
        channel.close();
        drop(channel);
        stream.send(b"still open").unwrap();
        assert_eq!(server.recv(64, 500).unwrap(), Some(b"still open".to_vec()));
    }

    #[test]
    fn dropping_the_channel_closes_its_stream() {
        let (client, server) = duplex_pair();
        drop(LockdownPlistChannel::new(client));
        assert_eq!(server.recv(16, 500).unwrap(), Some(Vec::new()));
    }
}
