// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/airplay/RtspMessage.kt).

use cars_core::bytes::ascii_bytes;

use crate::AirPlayError;

const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_BODY_BYTES: usize = 1024 * 1024;
const HEADER_END: &[u8] = b"\r\n\r\n";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HeaderMap(Vec<(String, String)>);

impl HeaderMap {
    pub fn new() -> Self {
        Self(Vec::new())
    }

    pub fn insert(&mut self, name: impl Into<String>, value: impl Into<String>) {
        let name = name.into();
        let value = value.into();
        for (existing_name, existing_value) in &mut self.0 {
            if existing_name == &name {
                *existing_value = value;
                return;
            }
        }
        self.0.push((name, value));
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|(existing_name, _)| existing_name == name)
            .map(|(_, value)| value.as_str())
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.0.iter().map(|(name, value)| (name.as_str(), value.as_str()))
    }
}

impl FromIterator<(String, String)> for HeaderMap {
    fn from_iter<T: IntoIterator<Item = (String, String)>>(items: T) -> Self {
        let mut output = Self::new();
        for (name, value) in items {
            output.insert(name, value);
        }
        output
    }
}

impl<const N: usize> From<[(&str, &str); N]> for HeaderMap {
    fn from(items: [(&str, &str); N]) -> Self {
        items
            .into_iter()
            .map(|(name, value)| (name.to_owned(), value.to_owned()))
            .collect()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    pub method: String,
    pub path: String,
    pub protocol: String,
    pub headers: HeaderMap,
    pub body: Vec<u8>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Response {
    pub protocol: Option<String>,
    pub status: Option<i32>,
    pub status_text: Option<String>,
    pub headers: HeaderMap,
    pub body: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Parsed {
    pub messages: Vec<Request>,
    pub rest: Vec<u8>,
}

pub struct RtspMessage;

impl RtspMessage {
    pub fn parse_messages(buffer: &[u8]) -> Result<Parsed, AirPlayError> {
        let mut messages = Vec::new();
        let mut offset = 0;
        while offset < buffer.len() {
            let header_end_index = index_of(buffer, HEADER_END, offset);
            if header_end_index.is_none_or(|index| index - offset > MAX_HEADER_BYTES) {
                if buffer.len() - offset > MAX_HEADER_BYTES {
                    return Err(AirPlayError::Protocol(format!(
                        "RTSP header over {MAX_HEADER_BYTES} bytes"
                    )));
                }
                break;
            }
            let Some(header_end_index) = header_end_index else {
                break;
            };
            let header_text = ascii_string(&buffer[offset..header_end_index]);
            let lines: Vec<&str> = header_text.split("\r\n").collect();
            let mut request_line = lines[0].splitn(3, ' ');
            let mut headers = HeaderMap::new();
            for line in lines.iter().skip(1) {
                let Some(separator) = line.find(':') else {
                    continue;
                };
                headers.insert(
                    line[..separator].trim().to_lowercase(),
                    line[separator + 1..].trim().to_owned(),
                );
            }
            let body_start = header_end_index + HEADER_END.len();
            let content_length = headers
                .get("content-length")
                .and_then(|value| value.parse::<i32>().ok())
                .unwrap_or(0)
                .max(0) as usize;
            if content_length > MAX_BODY_BYTES {
                return Err(AirPlayError::Protocol(format!(
                    "RTSP body of {content_length} bytes over {MAX_BODY_BYTES}"
                )));
            }
            let body_end = body_start + content_length;
            if body_end > buffer.len() {
                break;
            }
            messages.push(Request {
                method: request_line.next().unwrap_or("").to_owned(),
                path: request_line.next().unwrap_or("").to_owned(),
                protocol: request_line.next().unwrap_or("RTSP/1.0").to_owned(),
                headers,
                body: buffer[body_start..body_end].to_vec(),
            });
            offset = body_end;
        }
        Ok(Parsed {
            messages,
            rest: buffer[offset..].to_vec(),
        })
    }

    pub fn build_response(request: &Request, response: &Response) -> Vec<u8> {
        let protocol = response.protocol.as_deref().unwrap_or(&request.protocol);
        let status = response.status.unwrap_or(200);
        let status_line = response.status_text.as_deref().unwrap_or(match status {
            200 => "OK",
            400 => "Bad Request",
            404 => "Not Found",
            500 => "Internal Server Error",
            _ => "OK",
        });
        let mut headers = response.headers.clone();
        if let Some(cseq) = request.headers.get("cseq") {
            headers.insert("CSeq", cseq);
        }
        headers.insert("Content-Length", response.body.len().to_string());

        let mut head = format!("{protocol} {status} {status_line}\r\n");
        for (name, value) in headers.iter() {
            head.push_str(name);
            head.push_str(": ");
            head.push_str(value);
            head.push_str("\r\n");
        }
        head.push_str("\r\n");
        let mut output = ascii_bytes(&head);
        output.extend_from_slice(&response.body);
        output
    }
}

fn ascii_string(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|byte| if byte.is_ascii() { char::from(*byte) } else { '?' })
        .collect()
}

fn index_of(source: &[u8], target: &[u8], start: usize) -> Option<usize> {
    if target.is_empty() {
        return Some(start);
    }
    let tail = source.get(start..)?;
    tail.windows(target.len())
        .position(|window| window == target)
        .map(|index| index + start)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vector_json::Json;

    fn headers_of(value: &Json) -> HeaderMap {
        let Json::Object(map) = value else {
            panic!("headers must be an object")
        };
        map.iter()
            .map(|(name, value)| (name.clone(), value.str().to_owned()))
            .collect()
    }

    #[test]
    fn replays_the_golden_vectors() {
        let cases = Json::cases(include_str!("../../../testdata/vectors/rtsp.json"));
        assert!(!cases.is_empty());
        for case in &cases {
            let inputs = case.get("inputs");
            let outputs = case.get("outputs");
            let parsed = RtspMessage::parse_messages(&inputs.get("buffer").hex()).unwrap();

            let expected = outputs.get("messages").array();
            assert_eq!(parsed.messages.len(), expected.len());
            for (message, expected) in parsed.messages.iter().zip(expected) {
                assert_eq!(message.method, expected.get("method").str());
                assert_eq!(message.path, expected.get("path").str());
                assert_eq!(message.protocol, expected.get("protocol").str());
                let mut actual: Vec<_> = message.headers.iter().collect();
                actual.sort();
                let expected_headers = headers_of(expected.get("headers"));
                let mut wanted: Vec<_> = expected_headers.iter().collect();
                wanted.sort();
                assert_eq!(actual, wanted);
                assert_eq!(message.body, expected.get("body").hex());
            }
            assert_eq!(parsed.rest, outputs.get("rest").hex());

            let responses = inputs.get("responses").array();
            let encoded = outputs.get("encoded").array();
            assert_eq!(responses.len(), encoded.len());
            for ((request, response), encoded) in parsed.messages.iter().zip(responses).zip(encoded) {
                let response = Response {
                    status: match response {
                        Json::Object(map) => map.get("status").map(|status| status.int() as i32),
                        _ => None,
                    },
                    headers: headers_of(response.get("headers")),
                    body: response.get("body").hex(),
                    ..Response::default()
                };
                assert_eq!(RtspMessage::build_response(request, &response), encoded.hex());
            }
        }
    }

    #[test]
    fn parses_two_pipelined_requests_and_keeps_a_partial_third() {
        let first = b"POST /info RTSP/1.0\r\nCSeq: 1\r\nContent-Length: 4\r\n\r\nbody";
        let second = b"GET /feedback RTSP/1.0\r\nCSeq: 2\r\nContent-Length: 0\r\n\r\n";
        let partial = b"SETUP /stream RTSP/1.0\r\nCSeq: 3\r\nContent-Le";
        let mut wire = first.to_vec();
        wire.extend_from_slice(second);
        wire.extend_from_slice(partial);

        let parsed = RtspMessage::parse_messages(&wire).unwrap();
        assert_eq!(parsed.messages.len(), 2);
        assert_eq!(parsed.messages[0].method, "POST");
        assert_eq!(parsed.messages[0].path, "/info");
        assert_eq!(parsed.messages[0].headers.get("cseq"), Some("1"));
        assert_eq!(parsed.messages[0].body, b"body");
        assert_eq!(parsed.messages[1].method, "GET");
        assert_eq!(parsed.messages[1].headers.get("cseq"), Some("2"));
        assert!(parsed.messages[1].body.is_empty());
        assert_eq!(parsed.rest, partial);
    }

    #[test]
    fn rejects_a_header_over_16_kib() {
        let mut wire = b"GET / RTSP/1.0\r\nX: ".to_vec();
        wire.resize(wire.len() + MAX_HEADER_BYTES, b'a');
        wire.extend_from_slice(b"\r\n\r\n");

        let error = RtspMessage::parse_messages(&wire).unwrap_err();
        assert_eq!(error.to_string(), "RTSP header over 16384 bytes");
    }

    #[test]
    fn rejects_a_body_over_1_mib() {
        let wire = format!("POST / RTSP/1.0\r\nContent-Length: {}\r\n\r\n", MAX_BODY_BYTES + 1);

        let error = RtspMessage::parse_messages(wire.as_bytes()).unwrap_err();
        assert_eq!(error.to_string(), "RTSP body of 1048577 bytes over 1048576");
    }

    #[test]
    fn build_response_echoes_cseq() {
        let request = Request {
            method: "GET".into(),
            path: "/info".into(),
            protocol: "RTSP/1.0".into(),
            headers: HeaderMap::from([("cseq", "42")]),
            body: Vec::new(),
        };
        let response = Response {
            headers: HeaderMap::from([("Content-Type", "application/octet-stream")]),
            body: b"ok".to_vec(),
            ..Response::default()
        };

        assert_eq!(
            RtspMessage::build_response(&request, &response),
            b"RTSP/1.0 200 OK\r\nContent-Type: application/octet-stream\r\nCSeq: 42\r\nContent-Length: 2\r\n\r\nok"
        );
    }
}
