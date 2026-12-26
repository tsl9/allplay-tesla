// SPDX-License-Identifier: GPL-3.0-only
// Derived from ChairPlay (io/github/numberonebot/chairplay/session/AirPlayCommands.kt).

use std::sync::Arc;

use cars_airplay::SessionId;
use cars_core::Diag;
use cars_media::ducking::AudioDuckSink;
use cars_plist::{Dict, Value};
use parking_lot::Mutex;

const SECRET_KEY_PARTS: [&str; 7] = [
    "key",
    "secret",
    "token",
    "passw",
    "passphrase",
    "signature",
    "certificate",
];
const MAX_SHOWN_TEXT: usize = 64;
const DUCK: &str = "duckAudio";
const UNDUCK: &str = "unduckAudio";

/// A command's line for the log: its type and its params in key order. Numbers, booleans and short texts are shown;
/// data, long texts, dictionaries and lists only by their size, and anything under a key that sounds secret not at
/// all.
pub fn describe_command(command_type: &str, params: &Dict) -> String {
    if params.is_empty() {
        return format!("airplay command {command_type} (no params)");
    }
    let mut entries: Vec<(&String, &Value)> = params.iter().collect();
    entries.sort_by(|a, b| a.0.cmp(b.0));
    let shown = entries
        .into_iter()
        .map(|(key, value)| format!("{key}={}", describe_value(key, value)))
        .collect::<Vec<_>>()
        .join(", ");
    format!("airplay command {command_type}: {shown}")
}

fn describe_value(key: &str, value: &Value) -> String {
    let lower = key.to_lowercase();
    if SECRET_KEY_PARTS.iter().any(|part| lower.contains(part)) {
        return "<hidden>".to_owned();
    }
    match value {
        Value::Bool(value) => value.to_string(),
        Value::Int(value) => value.to_string(),
        Value::UInt(value) => value.to_string(),
        Value::Real(value) => java_double(*value),
        Value::String(text) => {
            let length = text.encode_utf16().count();
            if length <= MAX_SHOWN_TEXT {
                format!("\"{text}\"")
            } else {
                format!("<{length} chars>")
            }
        }
        Value::Data(bytes) => format!("<{} bytes>", bytes.len()),
        Value::Dict(dict) => format!("<{} entries>", dict.len()),
        Value::Array(items) => format!("<{} items>", items.len()),
        Value::Date(_) => "<Date>".to_owned(),
    }
}

/// Java's Double.toString for the values commands carry: a fraction always shown, scientific outside 1e-3..1e7.
fn java_double(value: f64) -> String {
    if value.is_nan() {
        return "NaN".to_owned();
    }
    if value.is_infinite() {
        return if value > 0.0 { "Infinity" } else { "-Infinity" }.to_owned();
    }
    let magnitude = value.abs();
    if magnitude == 0.0 || (1e-3..1e7).contains(&magnitude) {
        let text = format!("{value}");
        return if text.contains('.') { text } else { format!("{text}.0") };
    }
    let text = format!("{value:e}");
    let (mantissa, exponent) = text.split_once('e').unwrap_or((&text, "0"));
    let mantissa = if mantissa.contains('.') {
        mantissa.to_owned()
    } else {
        format!("{mantissa}.0")
    };
    format!("{mantissa}E{exponent}")
}

/// Unlike DiPlay 0.2.22's Boolean-only callback, this preserves volume and ramp parameters. Commands go to `sink`, and
/// the end of the session that ducked, which then never sends its unduckAudio, unducks. Commands come on each
/// session's RTSP thread.
pub struct AudioDuckCommands {
    sink: Option<Arc<dyn AudioDuckSink>>,
    log: Diag,
    ducking_session: Mutex<Option<SessionId>>,
}

impl AudioDuckCommands {
    pub fn new(sink: Option<Arc<dyn AudioDuckSink>>, log: Diag) -> Self {
        Self {
            sink,
            log,
            ducking_session: Mutex::new(None),
        }
    }

    pub fn on_command(&self, session: SessionId, command_type: &str, params: &Dict) {
        match command_type {
            DUCK => {
                *self.ducking_session.lock() = Some(session);
                if let Some(sink) = &self.sink {
                    sink.on_audio_duck(true, params);
                }
            }
            UNDUCK => {
                {
                    let mut ducking = self.ducking_session.lock();
                    if *ducking == Some(session) {
                        *ducking = None;
                    }
                }
                if let Some(sink) = &self.sink {
                    sink.on_audio_duck(false, params);
                }
            }
            _ => {}
        }
    }

    pub fn on_session_ended(&self, session: SessionId) {
        {
            let mut ducking = self.ducking_session.lock();
            if *ducking != Some(session) {
                return;
            }
            *ducking = None;
        }
        (self.log)("airplay session that sent duckAudio ended without unduckAudio; unducking");
        if let Some(sink) = &self.sink {
            sink.on_audio_duck(false, &Dict::new());
        }
    }
}

#[cfg(test)]
mod tests {
    use cars_plist::dict;

    use super::*;

    #[test]
    fn a_commands_line_names_its_type_and_its_simple_params_in_key_order() {
        let line = describe_command(
            "duckAudio",
            &dict! { "volume" => 0.2, "durationMs" => 500i64, "fade" => true },
        );

        assert_eq!(line, "airplay command duckAudio: durationMs=500, fade=true, volume=0.2");
    }

    #[test]
    fn a_command_without_params_says_so() {
        assert_eq!(
            describe_command("unduckAudio", &Dict::new()),
            "airplay command unduckAudio (no params)"
        );
    }

    #[test]
    fn blobs_long_texts_and_nested_values_are_only_described() {
        let line = describe_command(
            "requestUI",
            &dict! {
                "data" => Value::Data(vec![0; 300]),
                "url" => "maps:",
                "note" => "x".repeat(200),
                "info" => dict! { "a" => 1i64, "b" => 2i64 },
                "items" => Value::Array(vec![Value::Int(1), Value::Int(2), Value::Int(3)]),
            },
        );

        assert_eq!(
            line,
            "airplay command requestUI: data=<300 bytes>, info=<2 entries>, items=<3 items>, note=<200 chars>, \
             url=\"maps:\""
        );
    }

    #[test]
    fn values_under_secret_sounding_keys_are_hidden() {
        let line = describe_command(
            "x",
            &dict! { "pairingKey" => "abcd", "token" => 12345i64, "password" => "hunter2" },
        );

        assert_eq!(
            line,
            "airplay command x: pairingKey=<hidden>, password=<hidden>, token=<hidden>"
        );
    }

    #[test]
    fn reals_print_as_java_does() {
        assert_eq!(java_double(500.0), "500.0");
        assert_eq!(java_double(0.2), "0.2");
        assert_eq!(java_double(1e7), "1.0E7");
        assert_eq!(java_double(0.0005), "5.0E-4");
    }

    #[derive(Default)]
    struct RecordingSink {
        ducks: Mutex<Vec<(bool, Dict)>>,
    }

    impl AudioDuckSink for RecordingSink {
        fn on_audio_duck(&self, ducked: bool, params: &Dict) {
            self.ducks.lock().push((ducked, params.clone()));
        }
    }

    struct Rig {
        sink: Arc<RecordingSink>,
        logs: Arc<Mutex<Vec<String>>>,
        commands: AudioDuckCommands,
    }

    const SESSION: SessionId = SessionId(1);
    const OTHER: SessionId = SessionId(2);

    fn rig() -> Rig {
        let sink = Arc::new(RecordingSink::default());
        let logs = Arc::new(Mutex::new(Vec::new()));
        let recorded = logs.clone();
        let commands = AudioDuckCommands::new(
            Some(sink.clone()),
            Arc::new(move |message: &str| recorded.lock().push(message.to_owned())),
        );
        Rig { sink, logs, commands }
    }

    fn flags(sink: &RecordingSink) -> Vec<bool> {
        sink.ducks.lock().iter().map(|(ducked, _)| *ducked).collect()
    }

    #[test]
    fn duck_audio_and_unduck_audio_reach_the_sink_with_their_params_and_other_commands_do_not() {
        let rig = rig();
        rig.commands
            .on_command(SESSION, "duckAudio", &dict! { "durationMs" => 500i64 });
        rig.commands.on_command(SESSION, "modesChanged", &dict! { "x" => 1i64 });
        rig.commands.on_command(SESSION, "unduckAudio", &Dict::new());

        assert_eq!(
            *rig.sink.ducks.lock(),
            vec![(true, dict! { "durationMs" => 500i64 }), (false, Dict::new())]
        );
    }

    #[test]
    fn the_ducking_sessions_end_unducks_once() {
        let rig = rig();
        rig.commands.on_command(SESSION, "duckAudio", &Dict::new());

        rig.commands.on_session_ended(OTHER);
        assert_eq!(rig.sink.ducks.lock().len(), 1);
        rig.commands.on_session_ended(SESSION);
        rig.commands.on_session_ended(SESSION);

        assert_eq!(flags(&rig.sink), vec![true, false]);
        let logs = rig.logs.lock();
        assert_eq!(logs.len(), 1);
        assert!(logs[0].contains("without unduckAudio"));
    }

    #[test]
    fn a_session_that_unducked_ends_without_another_unduck() {
        let rig = rig();
        rig.commands.on_command(SESSION, "duckAudio", &Dict::new());
        rig.commands.on_command(SESSION, "unduckAudio", &Dict::new());

        rig.commands.on_session_ended(SESSION);

        assert_eq!(flags(&rig.sink), vec![true, false]);
    }

    #[test]
    fn without_a_sink_that_ducks_the_commands_go_nowhere() {
        let none = AudioDuckCommands::new(None, cars_core::no_diag());
        none.on_command(SESSION, "duckAudio", &Dict::new());
        none.on_session_ended(SESSION);
    }
}
