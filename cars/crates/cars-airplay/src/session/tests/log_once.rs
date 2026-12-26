// SPDX-License-Identifier: GPL-3.0-only
// Original to cars: each session log line reaches exactly one log.

use std::io;

use super::*;

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl io::Write for Captured {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn traced_lines(level: tracing::Level, run: impl FnOnce()) -> Vec<String> {
    let captured = Captured::default();
    let writer = captured.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(level)
        .with_writer(move || writer.clone())
        .with_ansi(false)
        .without_time()
        .with_level(false)
        .with_target(false)
        .finish();
    tracing::subscriber::with_default(subscriber, run);
    let text = String::from_utf8(captured.0.lock().clone()).unwrap();
    text.lines().map(|line| line.trim().to_owned()).collect()
}

#[test]
fn each_control_line_is_logged_once_by_the_session_or_its_listener() {
    let recorder = Arc::new(Recorder::default());
    let session = detached(config(), recorder.clone(), Arc::new(Media::default()));
    let traced = traced_lines(tracing::Level::DEBUG, || {
        session.answer(&request("GET", "/info", HeaderMap::new(), Vec::new()));
        session.answer(&request("POST", "/feedback", HeaderMap::new(), Vec::new()));
    });

    let heard = recorder.logs.lock().clone();
    let occurrences = |line: &str| {
        traced.iter().filter(|traced| *traced == line).count() + heard.iter().filter(|heard| *heard == line).count()
    };
    for line in [
        "airplay rx GET /info cseq=- body=0".to_owned(),
        AirPlayControlDiagnostics::request("GET", "/info", 0),
        "airplay rx POST /feedback cseq=- body=0".to_owned(),
    ] {
        assert_eq!(occurrences(&line), 1, "{line:?}");
    }
}

#[test]
fn feedback_and_overlay_hidden_lines_stay_out_of_the_info_log() {
    let recorder = Arc::new(Recorder::default());
    let session = detached(config(), recorder.clone(), Arc::new(Media::default()));
    let traced = traced_lines(tracing::Level::INFO, || {
        session.answer(&request("POST", "/feedback", HeaderMap::new(), Vec::new()));
        session.answer(&request("GET", "/info", HeaderMap::new(), Vec::new()));
    });
    assert!(!traced.iter().any(|line| line.contains("/feedback")), "{traced:#?}");
    assert!(
        !traced.contains(&AirPlayControlDiagnostics::request("GET", "/info", 0)),
        "{traced:#?}"
    );
    assert!(
        !traced.iter().any(|line| line.starts_with("airplay tx status=")),
        "{traced:#?}"
    );
    assert!(
        recorder
            .logs
            .lock()
            .contains(&"airplay rx GET /info cseq=- body=0".to_owned())
    );
}
