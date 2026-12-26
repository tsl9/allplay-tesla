// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/transport/LockdownCarKitClient.kt).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use cars_core::DuplexStream;

use super::pairing::{LOCKDOWN_PORT, PairedRecord};
use super::plist_channel::{LockdownPlistChannel, LockdownPlistDict, LockdownPlistValue};
use crate::{DeviceConnector, LockdownPairRecord, UsbError};

const STEP_TIMEOUT_MILLIS: u64 = 5_000;
pub const CARKIT_SERVICE: &str = "com.apple.carkit.service";

/// Upgrades a stream to TLS with the pair record; `lockdown::tls::connect` in production.
pub type TlsConnect = Arc<
    dyn Fn(Arc<dyn DuplexStream>, &LockdownPairRecord, u64) -> Result<Arc<dyn DuplexStream>, UsbError> + Send + Sync,
>;

pub fn default_tls_connect() -> TlsConnect {
    Arc::new(super::tls::connect)
}

/// Opens `com.apple.carkit.service` through lockdownd: StartSession with TLS, then StartService.
///
/// Connect, plist receive and TLS handshake budgets are five seconds. The returned stream is owned by
/// the caller. This client never closes its caller-owned connector, persists a record, sends iAP2, or
/// performs UI work.
pub struct LockdownCarKitClient {
    connector: Arc<dyn DeviceConnector>,
    tls: TlsConnect,
}

impl LockdownCarKitClient {
    pub fn new(connector: Arc<dyn DeviceConnector>) -> Self {
        Self::with_tls(connector, default_tls_connect())
    }

    pub fn with_tls(connector: Arc<dyn DeviceConnector>, tls: TlsConnect) -> Self {
        Self { connector, tls }
    }

    pub fn open_paired(&self, paired_record: &PairedRecord, label: &str) -> Result<Arc<dyn DuplexStream>, UsbError> {
        self.open(paired_record.pair_record(), label)
    }

    pub fn open(&self, pair_record: &LockdownPairRecord, label: &str) -> Result<Arc<dyn DuplexStream>, UsbError> {
        self.open_service(pair_record, label, CARKIT_SERVICE)
    }

    pub fn open_service(
        &self,
        pair_record: &LockdownPairRecord,
        label: &str,
        service_name: &str,
    ) -> Result<Arc<dyn DuplexStream>, UsbError> {
        if label.trim().is_empty() {
            return Err(UsbError::InvalidArgument("label must not be blank".into()));
        }
        if service_name.trim().is_empty() {
            return Err(UsbError::InvalidArgument("serviceName must not be blank".into()));
        }

        let session_tls = {
            let lockdown_connection = self.connector.connect(LOCKDOWN_PORT, STEP_TIMEOUT_MILLIS)?;
            let plaintext = LockdownPlistChannel::new(lockdown_connection);
            let response = plaintext.request(
                &LockdownPlistDict::new()
                    .with("Label", LockdownPlistValue::text(label))
                    .with("Request", LockdownPlistValue::text("StartSession"))
                    .with("HostID", LockdownPlistValue::text(pair_record.host_id()))
                    .with("SystemBUID", LockdownPlistValue::text(pair_record.system_buid())),
                STEP_TIMEOUT_MILLIS,
            )?;
            reject_error(&response, "StartSession")?;
            let enable_session_ssl = response
                .get("EnableSessionSSL")
                .and_then(LockdownPlistValue::as_boolean)
                .ok_or_else(|| UsbError::Protocol("StartSession response omitted boolean EnableSessionSSL".into()))?;
            if !enable_session_ssl {
                return Err(UsbError::Protocol("StartSession did not enable TLS".into()));
            }
            (self.tls)(plaintext.detach()?, pair_record, STEP_TIMEOUT_MILLIS)?
        };

        let secure_lockdown = LockdownPlistChannel::new(session_tls);
        let response = secure_lockdown.request(
            &LockdownPlistDict::new()
                .with("Request", LockdownPlistValue::text("StartService"))
                .with("Service", LockdownPlistValue::text(service_name)),
            STEP_TIMEOUT_MILLIS,
        )?;
        reject_error(&response, "StartService")?;
        let port = response
            .get("Port")
            .and_then(LockdownPlistValue::as_integer)
            .ok_or_else(|| UsbError::Protocol("StartService response omitted integer Port".into()))?;
        let port = u16::try_from(port)
            .ok()
            .filter(|port| *port != 0)
            .ok_or_else(|| UsbError::Protocol("StartService returned an invalid Port".into()))?;
        let enable_service_ssl = response
            .get("EnableServiceSSL")
            .and_then(LockdownPlistValue::as_boolean)
            .unwrap_or(false);

        let service_connection = self.connector.connect(port, STEP_TIMEOUT_MILLIS)?;
        let ready_stream = if enable_service_ssl {
            (self.tls)(service_connection, pair_record, STEP_TIMEOUT_MILLIS)?
        } else {
            service_connection
        };
        Ok(Arc::new(CarkitServiceStream {
            service: ready_stream,
            lockdown: secure_lockdown,
            closed: AtomicBool::new(false),
        }))
    }
}

/// Keeps the Lockdown session that created carkit alive for the service stream's lifetime.
struct CarkitServiceStream {
    service: Arc<dyn DuplexStream>,
    lockdown: LockdownPlistChannel,
    closed: AtomicBool,
}

impl DuplexStream for CarkitServiceStream {
    fn send(&self, data: &[u8]) -> std::io::Result<()> {
        self.service.send(data)
    }

    fn recv(&self, max_bytes: usize, timeout_millis: u64) -> std::io::Result<Option<Vec<u8>>> {
        self.service.recv(max_bytes, timeout_millis)
    }

    fn close(&self) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        self.service.close();
        self.lockdown.close();
    }
}

fn reject_error(response: &LockdownPlistDict, request: &str) -> Result<(), UsbError> {
    let code = match response.get("Error") {
        None => return Ok(()),
        Some(LockdownPlistValue::Text(code)) => code.clone(),
        Some(LockdownPlistValue::Integer(code)) => response
            .get("ErrorString")
            .and_then(LockdownPlistValue::as_text)
            .map_or_else(|| code.to_string(), str::to_owned),
        Some(_) => {
            return Err(UsbError::Protocol(format!(
                "{request} response Error was not text or integer"
            )));
        }
    };
    Err(UsbError::Protocol(format!("Lockdown {request} failed: {code}")))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use parking_lot::Mutex;

    use super::super::plist_channel::scripted::{ScriptedConnector, dict, pair_record, request_name, text};
    use super::*;

    type Log = Arc<Mutex<Vec<(u16, LockdownPlistDict)>>>;

    fn pass_through() -> (TlsConnect, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&calls);
        let tls: TlsConnect = Arc::new(move |stream, _record, _timeout| {
            counter.fetch_add(1, Ordering::SeqCst);
            Ok(stream)
        });
        (tls, calls)
    }

    struct Lockdownd {
        session_reply: LockdownPlistDict,
        service_reply: LockdownPlistDict,
        service_port: u16,
    }

    fn lockdownd(config: Lockdownd) -> (Arc<ScriptedConnector>, Log) {
        let log: Log = Arc::new(Mutex::new(Vec::new()));
        let script_log = Arc::clone(&log);
        let connector = ScriptedConnector::new(move |port, channel| {
            if port != LOCKDOWN_PORT {
                assert_eq!(port, config.service_port);
                let Some(stream) = channel.detach().ok() else { return };
                while let Ok(Some(bytes)) = stream.recv(1_024, 5_000) {
                    if bytes.is_empty() || stream.send(&bytes).is_err() {
                        return;
                    }
                }
                return;
            }
            loop {
                let Ok(request) = channel.receive(120_000) else { return };
                script_log.lock().push((port, request.clone()));
                let reply = match request_name(&request).as_str() {
                    "StartSession" => config.session_reply.clone(),
                    "StartService" => config.service_reply.clone(),
                    _ => dict(vec![("Error", text("InvalidRequest"))]),
                };
                if channel.send(&reply).is_err() {
                    return;
                }
            }
        });
        (connector, log)
    }

    fn ok_session() -> LockdownPlistDict {
        dict(vec![
            ("Request", text("StartSession")),
            ("SessionID", text("session")),
            ("EnableSessionSSL", LockdownPlistValue::Boolean(true)),
        ])
    }

    fn service(port: i64, ssl: Option<bool>) -> LockdownPlistDict {
        let mut reply = dict(vec![
            ("Request", text("StartService")),
            ("Port", LockdownPlistValue::Integer(port)),
        ]);
        if let Some(ssl) = ssl {
            reply.insert("EnableServiceSSL", LockdownPlistValue::Boolean(ssl));
        }
        reply
    }

    fn client(connector: &Arc<ScriptedConnector>, tls: TlsConnect) -> LockdownCarKitClient {
        let connector: Arc<dyn DeviceConnector> = connector.clone();
        LockdownCarKitClient::with_tls(connector, tls)
    }

    fn error_message(result: Result<Arc<dyn DuplexStream>, UsbError>) -> String {
        match result {
            Err(error) => error.to_string(),
            Ok(_) => panic!("expected an error"),
        }
    }

    #[test]
    fn start_service_returns_a_stream_to_the_given_port() {
        let (connector, log) = lockdownd(Lockdownd {
            session_reply: ok_session(),
            service_reply: service(49_152, None),
            service_port: 49_152,
        });
        let (tls, tls_calls) = pass_through();
        let stream = client(&connector, tls).open(pair_record(), "carplay").unwrap();
        assert_eq!(connector.ports(), vec![LOCKDOWN_PORT, 49_152]);
        assert_eq!(tls_calls.load(Ordering::SeqCst), 1);

        stream.send(b"hello carkit").unwrap();
        assert_eq!(stream.recv(64, 2_000).unwrap(), Some(b"hello carkit".to_vec()));

        let log = log.lock();
        let session = &log[0].1;
        assert_eq!(session.get("Label"), Some(&text("carplay")));
        assert_eq!(session.get("Request"), Some(&text("StartSession")));
        assert_eq!(session.get("HostID"), Some(&text("HOST-ID")));
        assert_eq!(session.get("SystemBUID"), Some(&text("SYSTEM-BUID")));
        let start = &log[1].1;
        assert_eq!(start.get("Request"), Some(&text("StartService")));
        assert_eq!(start.get("Service"), Some(&text("com.apple.carkit.service")));
        assert!(!start.contains_key("Label"));
        drop(log);

        stream.close();
        stream.close();
        connector.join();
    }

    #[test]
    fn open_service_uses_the_given_service_name() {
        let (connector, log) = lockdownd(Lockdownd {
            session_reply: ok_session(),
            service_reply: service(5_000, Some(false)),
            service_port: 5_000,
        });
        let (tls, _calls) = pass_through();
        let stream = client(&connector, tls)
            .open_service(pair_record(), "carplay", "com.apple.example")
            .unwrap();
        assert_eq!(log.lock()[1].1.get("Service"), Some(&text("com.apple.example")));
        stream.close();
        connector.join();
    }

    #[test]
    fn service_level_tls_is_applied_when_the_answer_asks_for_it() {
        let (connector, _log) = lockdownd(Lockdownd {
            session_reply: ok_session(),
            service_reply: service(49_153, Some(true)),
            service_port: 49_153,
        });
        let (tls, tls_calls) = pass_through();
        let stream = client(&connector, tls).open(pair_record(), "carplay").unwrap();
        assert_eq!(tls_calls.load(Ordering::SeqCst), 2);
        stream.send(b"x").unwrap();
        assert_eq!(stream.recv(8, 2_000).unwrap(), Some(b"x".to_vec()));
        stream.close();
        connector.join();
    }

    #[test]
    fn closing_the_service_stream_closes_the_lockdown_session() {
        let (connector, _log) = lockdownd(Lockdownd {
            session_reply: ok_session(),
            service_reply: service(49_154, None),
            service_port: 49_154,
        });
        let (tls, _calls) = pass_through();
        let stream = client(&connector, tls).open(pair_record(), "carplay").unwrap();
        stream.close();
        assert!(stream.send(b"after close").is_err());
        connector.join();
    }

    #[test]
    fn start_session_failures_are_protocol_errors() {
        let cases = [
            (
                dict(vec![("Error", text("InvalidHostID"))]),
                "Lockdown StartSession failed: InvalidHostID",
            ),
            (
                dict(vec![
                    ("Error", LockdownPlistValue::Integer(7)),
                    ("ErrorString", text("Nope")),
                ]),
                "Lockdown StartSession failed: Nope",
            ),
            (
                dict(vec![("Error", LockdownPlistValue::Integer(7))]),
                "Lockdown StartSession failed: 7",
            ),
            (
                dict(vec![("Error", LockdownPlistValue::Boolean(true))]),
                "StartSession response Error was not text or integer",
            ),
            (
                dict(vec![("Request", text("StartSession"))]),
                "StartSession response omitted boolean EnableSessionSSL",
            ),
            (
                dict(vec![("EnableSessionSSL", text("yes"))]),
                "StartSession response omitted boolean EnableSessionSSL",
            ),
            (
                dict(vec![("EnableSessionSSL", LockdownPlistValue::Boolean(false))]),
                "StartSession did not enable TLS",
            ),
        ];
        for (session_reply, message) in cases {
            let (connector, _log) = lockdownd(Lockdownd {
                session_reply,
                service_reply: service(1, None),
                service_port: 1,
            });
            let (tls, tls_calls) = pass_through();
            let result = client(&connector, tls).open(pair_record(), "carplay");
            assert!(matches!(result, Err(UsbError::Protocol(_))), "{message}");
            assert_eq!(error_message(result), message);
            assert_eq!(tls_calls.load(Ordering::SeqCst), 0);
            assert_eq!(connector.ports(), vec![LOCKDOWN_PORT]);
        }
    }

    #[test]
    fn start_service_failures_are_protocol_errors() {
        let cases = [
            (
                dict(vec![("Error", text("InvalidService"))]),
                "Lockdown StartService failed: InvalidService",
            ),
            (dict(vec![]), "StartService response omitted integer Port"),
            (service(0, None), "StartService returned an invalid Port"),
            (service(65_536, None), "StartService returned an invalid Port"),
            (service(-1, None), "StartService returned an invalid Port"),
        ];
        for (service_reply, message) in cases {
            let (connector, _log) = lockdownd(Lockdownd {
                session_reply: ok_session(),
                service_reply,
                service_port: 1,
            });
            let (tls, _calls) = pass_through();
            let result = client(&connector, tls).open(pair_record(), "carplay");
            assert_eq!(error_message(result), message);
            assert_eq!(connector.ports(), vec![LOCKDOWN_PORT]);
        }
    }

    #[test]
    fn a_failed_tls_upgrade_is_reported_and_no_service_is_started() {
        let (connector, log) = lockdownd(Lockdownd {
            session_reply: ok_session(),
            service_reply: service(1, None),
            service_port: 1,
        });
        let tls: TlsConnect = Arc::new(|_stream, _record, _timeout| Err(UsbError::Security("handshake failed".into())));
        let result = client(&connector, tls).open(pair_record(), "carplay");
        assert!(matches!(result, Err(UsbError::Security(_))));
        assert_eq!(log.lock().len(), 1);
    }

    #[test]
    fn arguments_are_validated() {
        let (connector, _log) = lockdownd(Lockdownd {
            session_reply: ok_session(),
            service_reply: service(1, None),
            service_port: 1,
        });
        let (tls, _calls) = pass_through();
        let carkit = client(&connector, tls);
        let blank_label = carkit.open(pair_record(), " ");
        assert!(matches!(blank_label, Err(UsbError::InvalidArgument(_))));
        assert_eq!(error_message(blank_label), "label must not be blank");
        assert_eq!(
            error_message(carkit.open_service(pair_record(), "carplay", "")),
            "serviceName must not be blank"
        );
        assert!(connector.ports().is_empty());
    }
}
