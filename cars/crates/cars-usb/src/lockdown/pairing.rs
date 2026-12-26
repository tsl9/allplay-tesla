// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/transport/LockdownPairingClient.kt).

use std::sync::Arc;
use std::time::Duration;

use cars_core::time::{deadline_after_millis, nano_time, remaining_millis};

use super::pair_record::LockdownPairRecordGenerator;
use super::plist_channel::{LockdownPlistChannel, LockdownPlistDict, LockdownPlistValue};
use crate::{DeviceConnector, LockdownPairRecord, UsbError};

pub(crate) const LOCKDOWN_PORT: u16 = 62078;
const RETRY_INTERVAL_MILLIS: u64 = 1_000;
const RETRY_CHECK_MILLIS: u64 = 100;
const MAXIMUM_STEP_TIMEOUT_MILLIS: u64 = 5_000;
const MAXIMUM_TOTAL_TIMEOUT_MILLIS: u64 = 5 * 60_000;

/// Typed pairing failures; their messages never include pairing keys, certificates or escrow data.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum LockdownPairingError {
    #[error("Lockdown pairing was cancelled")]
    Cancelled,
    #[error("Lockdown pairing timed out")]
    TimedOut,
    #[error("The user denied Lockdown pairing")]
    UserDeniedPairing,
    #[error("The iPhone is password protected")]
    PasswordProtected,
    #[error("Lockdown pairing failed: {code}")]
    RemoteError { code: String },
    #[error("Invalid Lockdown pairing response: {0}")]
    InvalidResponse(String),
}

/// Successful pairing material kept in memory only.
pub struct PairedRecord {
    pair_record: LockdownPairRecord,
    escrow_bag: Option<Vec<u8>>,
}

impl PairedRecord {
    pub fn pair_record(&self) -> &LockdownPairRecord {
        &self.pair_record
    }

    pub fn escrow_bag(&self) -> Option<&[u8]> {
        self.escrow_bag.as_deref()
    }
}

impl std::fmt::Debug for PairedRecord {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("PairedRecord(redacted)")
    }
}

/// Blocking, plaintext Lockdown pairing over an already-open device connector.
///
/// This client owns only the connection it creates: it closes the plist channel (and therefore that
/// connection) after every outcome, but leaves the connector open for its caller. It neither
/// persists material nor starts a session, negotiates TLS, starts a service, or establishes any
/// CarPlay/iAP2 session.
pub struct LockdownPairingClient {
    connector: Arc<dyn DeviceConnector>,
}

impl LockdownPairingClient {
    pub fn new(connector: Arc<dyn DeviceConnector>) -> Self {
        Self { connector }
    }

    /// Fetches the two pairing inputs, generates the local record, and sends plaintext Pair.
    ///
    /// `total_timeout_millis` covers the entire operation, including a pending pairing dialog.
    /// `is_cancelled` is checked between blocking protocol operations and while waiting to retry a
    /// pending dialog; it cannot interrupt an already-blocking plist read, which is bounded to five
    /// seconds.
    pub fn pair(
        &self,
        label: &str,
        host_id: &str,
        system_buid: &str,
        total_timeout_millis: u64,
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<PairedRecord, UsbError> {
        require(!label.trim().is_empty(), "label must not be blank")?;
        require(!host_id.trim().is_empty(), "hostId must not be blank")?;
        require(!system_buid.trim().is_empty(), "systemBuid must not be blank")?;
        require(
            (1..=MAXIMUM_TOTAL_TIMEOUT_MILLIS).contains(&total_timeout_millis),
            &format!("totalTimeoutMillis must be between 1 and {MAXIMUM_TOTAL_TIMEOUT_MILLIS}"),
        )?;

        let deadline = Deadline::new(total_timeout_millis);
        let mut pair_record: Option<LockdownPairRecord> = None;
        let mut attempt = 0u32;
        loop {
            check_cancelled(is_cancelled)?;
            attempt += 1;
            let connection = self.connector.connect(LOCKDOWN_PORT, step_timeout_millis(&deadline)?)?;
            let channel = LockdownPlistChannel::new(connection);
            set_untrusted_host_buid(&channel, label, system_buid, &deadline, is_cancelled)?;
            let record = match &pair_record {
                Some(record) => record.clone(),
                None => {
                    let record = generate_pair_record(&channel, label, host_id, system_buid, &deadline, is_cancelled)?;
                    tracing::info!(
                        "lockdown pair prepared hostId=uuid systemBuid=uuid deviceKey={} deviceCert={} hostCert={} rootCert={}",
                        record.device_public_key_pem().len(),
                        record.device_certificate_pem().len(),
                        record.host_certificate_pem().len(),
                        record.root_certificate_pem().len()
                    );
                    pair_record = Some(record.clone());
                    record
                }
            };
            tracing::info!("lockdown pair attempt={attempt}");
            let response = channel.request(&pair_request(label, &record)?, step_timeout_millis(&deadline)?)?;
            check_cancelled(is_cancelled)?;
            match error_code_or_none(&response)? {
                None => {
                    return Ok(PairedRecord {
                        pair_record: record,
                        escrow_bag: optional_data(response.get("EscrowBag"))?,
                    });
                }
                Some(code) => match code.as_str() {
                    "PairingDialogResponsePending" => {}
                    "UserDeniedPairing" => return Err(LockdownPairingError::UserDeniedPairing.into()),
                    "PasswordProtected" => return Err(LockdownPairingError::PasswordProtected.into()),
                    _ => return Err(LockdownPairingError::RemoteError { code }.into()),
                },
            }
            drop(channel);
            tracing::info!("lockdown trust pending; reconnecting before retry");
            wait_for_retry(&deadline, is_cancelled)?;
        }
    }
}

fn require(condition: bool, message: &str) -> Result<(), UsbError> {
    if condition {
        Ok(())
    } else {
        Err(UsbError::InvalidArgument(message.into()))
    }
}

fn generate_pair_record(
    channel: &LockdownPlistChannel,
    label: &str,
    host_id: &str,
    system_buid: &str,
    deadline: &Deadline,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<LockdownPairRecord, UsbError> {
    let device_public_key = match get_value(channel, label, "DevicePublicKey", deadline, is_cancelled)? {
        LockdownPlistValue::Data(bytes) => bytes,
        _ => return Err(invalid_response("DevicePublicKey was not data")),
    };
    let wifi_address = match get_value(channel, label, "WiFiAddress", deadline, is_cancelled)? {
        LockdownPlistValue::Text(text) => text,
        _ => return Err(invalid_response("WiFiAddress was not text")),
    };
    LockdownPairRecordGenerator::generate(&device_public_key, &wifi_address, host_id, system_buid)
}

fn pair_request(label: &str, pair_record: &LockdownPairRecord) -> Result<LockdownPlistDict, UsbError> {
    Ok(LockdownPlistDict::new()
        .with("Label", LockdownPlistValue::text(label))
        .with(
            "PairRecord",
            LockdownPlistValue::Dictionary(LockdownPlistDict::from_plist(
                &pair_record.to_pair_request_dictionary(),
            )?),
        )
        .with("Request", LockdownPlistValue::text("Pair"))
        .with("ProtocolVersion", LockdownPlistValue::text("2"))
        .with(
            "PairingOptions",
            LockdownPlistValue::Dictionary(
                LockdownPlistDict::new().with("ExtendedPairingErrors", LockdownPlistValue::Boolean(true)),
            ),
        ))
}

fn set_untrusted_host_buid(
    channel: &LockdownPlistChannel,
    label: &str,
    system_buid: &str,
    deadline: &Deadline,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<(), UsbError> {
    check_cancelled(is_cancelled)?;
    let response = channel.request(
        &LockdownPlistDict::new()
            .with("Label", LockdownPlistValue::text(label))
            .with("Request", LockdownPlistValue::text("SetValue"))
            .with("Key", LockdownPlistValue::text("UntrustedHostBUID"))
            .with("Value", LockdownPlistValue::text(system_buid)),
        step_timeout_millis(deadline)?,
    )?;
    check_cancelled(is_cancelled)?;
    if let Some(code) = error_code_or_none(&response)? {
        return Err(LockdownPairingError::RemoteError { code }.into());
    }
    tracing::info!("lockdown UntrustedHostBUID set");
    Ok(())
}

fn get_value(
    channel: &LockdownPlistChannel,
    label: &str,
    key: &str,
    deadline: &Deadline,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<LockdownPlistValue, UsbError> {
    check_cancelled(is_cancelled)?;
    let response = channel.request(
        &LockdownPlistDict::new()
            .with("Label", LockdownPlistValue::text(label))
            .with("Request", LockdownPlistValue::text("GetValue"))
            .with("Key", LockdownPlistValue::text(key)),
        step_timeout_millis(deadline)?,
    )?;
    check_cancelled(is_cancelled)?;
    if let Some(code) = error_code_or_none(&response)? {
        return Err(LockdownPairingError::RemoteError { code }.into());
    }
    response
        .get("Value")
        .cloned()
        .ok_or_else(|| invalid_response("GetValue response omitted Value"))
}

fn optional_data(value: Option<&LockdownPlistValue>) -> Result<Option<Vec<u8>>, UsbError> {
    match value {
        None => Ok(None),
        Some(LockdownPlistValue::Data(bytes)) => Ok(Some(bytes.clone())),
        Some(_) => Err(invalid_response("EscrowBag was not data")),
    }
}

fn error_code_or_none(response: &LockdownPlistDict) -> Result<Option<String>, UsbError> {
    match response.get("Error") {
        None => Ok(None),
        Some(LockdownPlistValue::Text(code)) => Ok(Some(code.clone())),
        Some(LockdownPlistValue::Integer(code)) => Ok(Some(
            response
                .get("ErrorString")
                .and_then(LockdownPlistValue::as_text)
                .map_or_else(|| code.to_string(), str::to_owned),
        )),
        Some(_) => Err(invalid_response("Error was not text or integer")),
    }
}

fn invalid_response(message: &str) -> UsbError {
    LockdownPairingError::InvalidResponse(message.into()).into()
}

fn check_cancelled(is_cancelled: &dyn Fn() -> bool) -> Result<(), UsbError> {
    if is_cancelled() {
        return Err(LockdownPairingError::Cancelled.into());
    }
    Ok(())
}

fn step_timeout_millis(deadline: &Deadline) -> Result<u64, UsbError> {
    Ok(MAXIMUM_STEP_TIMEOUT_MILLIS.min(deadline.remaining_millis()?))
}

fn wait_for_retry(deadline: &Deadline, is_cancelled: &dyn Fn() -> bool) -> Result<(), UsbError> {
    let mut remaining = RETRY_INTERVAL_MILLIS;
    while remaining > 0 {
        check_cancelled(is_cancelled)?;
        let sleep_millis = RETRY_CHECK_MILLIS.min(remaining).min(deadline.remaining_millis()?);
        std::thread::sleep(Duration::from_millis(sleep_millis));
        remaining -= sleep_millis;
    }
    Ok(())
}

struct Deadline {
    deadline_nanos: u64,
}

impl Deadline {
    fn new(timeout_millis: u64) -> Self {
        Self {
            deadline_nanos: deadline_after_millis(timeout_millis),
        }
    }

    fn remaining_millis(&self) -> Result<u64, UsbError> {
        if nano_time() >= self.deadline_nanos {
            return Err(LockdownPairingError::TimedOut.into());
        }
        Ok(remaining_millis(self.deadline_nanos).max(1))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use parking_lot::Mutex;

    use super::super::plist_channel::scripted::{ScriptedConnector, device_public_key_pem, dict, request_name, text};
    use super::*;

    type Handler = Arc<dyn Fn(usize, &LockdownPlistDict) -> LockdownPlistDict + Send + Sync>;

    fn never() -> bool {
        false
    }

    fn pairing_connector(handler: Handler) -> (Arc<ScriptedConnector>, Arc<Mutex<Vec<(usize, LockdownPlistDict)>>>) {
        let log: Arc<Mutex<Vec<(usize, LockdownPlistDict)>>> = Arc::new(Mutex::new(Vec::new()));
        let attempts = Arc::new(AtomicUsize::new(0));
        let script_log = Arc::clone(&log);
        let connector = ScriptedConnector::new(move |_port, channel| {
            let attempt = attempts.fetch_add(1, Ordering::SeqCst) + 1;
            loop {
                let Ok(request) = channel.receive(120_000) else { return };
                script_log.lock().push((attempt, request.clone()));
                if channel.send(&handler(attempt, &request)).is_err() {
                    return;
                }
            }
        });
        (connector, log)
    }

    fn standard_reply(request: &LockdownPlistDict, pair_reply: LockdownPlistDict) -> LockdownPlistDict {
        match request_name(request).as_str() {
            "SetValue" => dict(vec![("Request", text("SetValue"))]),
            "GetValue" => {
                let value = match request.get("Key").and_then(LockdownPlistValue::as_text) {
                    Some("DevicePublicKey") => LockdownPlistValue::Data(device_public_key_pem().to_vec()),
                    Some("WiFiAddress") => text("aa:bb:cc:dd:ee:ff"),
                    _ => return dict(vec![("Error", text("MissingValue"))]),
                };
                dict(vec![("Request", text("GetValue")), ("Value", value)])
            }
            "Pair" => pair_reply,
            _ => dict(vec![("Error", text("InvalidRequest"))]),
        }
    }

    fn pair_handler(pair_reply: impl Fn(usize) -> LockdownPlistDict + Send + Sync + 'static) -> Handler {
        Arc::new(move |attempt, request| standard_reply(request, pair_reply(attempt)))
    }

    fn error_reply(code: &str) -> LockdownPlistDict {
        dict(vec![("Error", text(code))])
    }

    fn pair_with(connector: &Arc<ScriptedConnector>, total_timeout_millis: u64) -> Result<PairedRecord, UsbError> {
        let connector: Arc<dyn DeviceConnector> = connector.clone();
        LockdownPairingClient::new(connector).pair("carplay", "HOST-ID", "SYSTEM-BUID", total_timeout_millis, &never)
    }

    fn pairing_error(result: Result<PairedRecord, UsbError>) -> LockdownPairingError {
        match result.unwrap_err() {
            UsbError::Pairing(error) => error,
            other => panic!("expected a pairing error, got {other:?}"),
        }
    }

    fn names(log: &[(usize, LockdownPlistDict)], attempt: usize) -> Vec<String> {
        log.iter()
            .filter(|(entry_attempt, _)| *entry_attempt == attempt)
            .map(|(_, request)| match request_name(request).as_str() {
                "GetValue" => format!(
                    "GetValue:{}",
                    request.get("Key").and_then(LockdownPlistValue::as_text).unwrap()
                ),
                other => other.to_owned(),
            })
            .collect()
    }

    #[test]
    fn pairing_succeeds_after_one_pending_dialog() {
        let escrow = vec![9u8, 8, 7];
        let reply_escrow = escrow.clone();
        let (connector, log) = pairing_connector(pair_handler(move |attempt| {
            if attempt == 1 {
                error_reply("PairingDialogResponsePending")
            } else {
                dict(vec![("EscrowBag", LockdownPlistValue::Data(reply_escrow.clone()))])
            }
        }));
        let started = Instant::now();
        let paired = pair_with(&connector, 30_000).unwrap();
        assert!(started.elapsed() >= Duration::from_millis(900));
        assert_eq!(paired.escrow_bag(), Some(escrow.as_slice()));
        assert_eq!(paired.pair_record().host_id(), "HOST-ID");
        assert_eq!(paired.pair_record().system_buid(), "SYSTEM-BUID");
        assert_eq!(paired.pair_record().device_public_key_pem(), device_public_key_pem());
        assert_eq!(format!("{paired:?}"), "PairedRecord(redacted)");
        assert_eq!(connector.ports(), vec![LOCKDOWN_PORT, LOCKDOWN_PORT]);
        connector.join();

        let log = log.lock();
        assert_eq!(
            names(&log, 1),
            ["SetValue", "GetValue:DevicePublicKey", "GetValue:WiFiAddress", "Pair"]
        );
        assert_eq!(names(&log, 2), ["SetValue", "Pair"]);

        let set_value = &log[0].1;
        assert_eq!(set_value.get("Label"), Some(&text("carplay")));
        assert_eq!(set_value.get("Key"), Some(&text("UntrustedHostBUID")));
        assert_eq!(set_value.get("Value"), Some(&text("SYSTEM-BUID")));

        let pair = &log[3].1;
        assert_eq!(pair.get("Label"), Some(&text("carplay")));
        assert_eq!(pair.get("Request"), Some(&text("Pair")));
        assert_eq!(pair.get("ProtocolVersion"), Some(&text("2")));
        let options = pair
            .get("PairingOptions")
            .and_then(LockdownPlistValue::as_dictionary)
            .unwrap();
        assert_eq!(
            options.get("ExtendedPairingErrors"),
            Some(&LockdownPlistValue::Boolean(true))
        );
        let record = pair
            .get("PairRecord")
            .and_then(LockdownPlistValue::as_dictionary)
            .unwrap();
        assert_eq!(record.get("HostID"), Some(&text("HOST-ID")));
        assert_eq!(record.get("SystemBUID"), Some(&text("SYSTEM-BUID")));
        for key in ["DeviceCertificate", "HostCertificate", "RootCertificate"] {
            assert!(
                record
                    .get(key)
                    .and_then(LockdownPlistValue::as_data)
                    .is_some_and(|d| !d.is_empty())
            );
        }
        let first_pair_record = pair.get("PairRecord").cloned();
        let second_pair_record = log
            .iter()
            .filter(|(attempt, request)| *attempt == 2 && request_name(request) == "Pair")
            .map(|(_, request)| request.get("PairRecord").cloned())
            .next()
            .unwrap();
        assert_eq!(first_pair_record, second_pair_record);
    }

    #[test]
    fn pairing_without_an_escrow_bag_returns_none() {
        let (connector, _log) = pairing_connector(pair_handler(|_| dict(vec![("Request", text("Pair"))])));
        let paired = pair_with(&connector, 30_000).unwrap();
        assert_eq!(paired.escrow_bag(), None);
        assert_eq!(connector.ports().len(), 1);
    }

    #[test]
    fn password_protected_is_a_typed_error() {
        let (connector, _log) = pairing_connector(pair_handler(|_| error_reply("PasswordProtected")));
        assert_eq!(
            pairing_error(pair_with(&connector, 30_000)),
            LockdownPairingError::PasswordProtected
        );
        assert_eq!(connector.ports().len(), 1);
    }

    #[test]
    fn a_dialog_that_stays_pending_until_the_timeout_gives_timed_out() {
        let (connector, _log) = pairing_connector(pair_handler(|_| error_reply("PairingDialogResponsePending")));
        let started = Instant::now();
        let error = pairing_error(pair_with(&connector, 2_500));
        assert_eq!(error, LockdownPairingError::TimedOut);
        assert_eq!(error.to_string(), "Lockdown pairing timed out");
        assert!(started.elapsed() >= Duration::from_millis(2_400));
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn user_denied_pairing_maps_to_its_error() {
        let (connector, _log) = pairing_connector(pair_handler(|_| error_reply("UserDeniedPairing")));
        let error = pairing_error(pair_with(&connector, 30_000));
        assert_eq!(error, LockdownPairingError::UserDeniedPairing);
        assert_eq!(error.to_string(), "The user denied Lockdown pairing");
    }

    #[test]
    fn other_remote_errors_carry_their_code() {
        let (connector, _log) = pairing_connector(pair_handler(|_| error_reply("InvalidHostID")));
        let error = pairing_error(pair_with(&connector, 30_000));
        assert_eq!(
            error,
            LockdownPairingError::RemoteError {
                code: "InvalidHostID".into()
            }
        );
        assert_eq!(error.to_string(), "Lockdown pairing failed: InvalidHostID");
    }

    #[test]
    fn integer_errors_use_the_error_string_or_the_number() {
        let (connector, _log) = pairing_connector(pair_handler(|_| {
            dict(vec![
                ("Error", LockdownPlistValue::Integer(-5)),
                ("ErrorString", text("PairingRejected")),
            ])
        }));
        assert_eq!(
            pairing_error(pair_with(&connector, 30_000)),
            LockdownPairingError::RemoteError {
                code: "PairingRejected".into()
            }
        );
        let (connector, _log) =
            pairing_connector(pair_handler(|_| dict(vec![("Error", LockdownPlistValue::Integer(-5))])));
        assert_eq!(
            pairing_error(pair_with(&connector, 30_000)),
            LockdownPairingError::RemoteError { code: "-5".into() }
        );
        let (connector, _log) = pairing_connector(pair_handler(|_| {
            dict(vec![("Error", LockdownPlistValue::Boolean(true))])
        }));
        assert_eq!(
            pairing_error(pair_with(&connector, 30_000)),
            LockdownPairingError::InvalidResponse("Error was not text or integer".into())
        );
    }

    #[test]
    fn a_non_data_escrow_bag_is_an_invalid_response() {
        let (connector, _log) = pairing_connector(pair_handler(|_| dict(vec![("EscrowBag", text("nope"))])));
        assert_eq!(
            pairing_error(pair_with(&connector, 30_000)),
            LockdownPairingError::InvalidResponse("EscrowBag was not data".into())
        );
    }

    #[test]
    fn setup_failures_are_reported_before_pairing() {
        let (connector, log) = pairing_connector(Arc::new(|_, request| match request_name(request).as_str() {
            "SetValue" => error_reply("InvalidService"),
            _ => dict(Vec::new()),
        }));
        assert_eq!(
            pairing_error(pair_with(&connector, 30_000)),
            LockdownPairingError::RemoteError {
                code: "InvalidService".into()
            }
        );
        assert_eq!(names(&log.lock(), 1), ["SetValue"]);

        let (connector, _log) = pairing_connector(Arc::new(|_, request| match request_name(request).as_str() {
            "SetValue" => dict(Vec::new()),
            _ => dict(vec![("Value", text("not data"))]),
        }));
        assert_eq!(
            pairing_error(pair_with(&connector, 30_000)),
            LockdownPairingError::InvalidResponse("DevicePublicKey was not data".into())
        );

        let (connector, _log) = pairing_connector(Arc::new(|_, request| {
            match (
                request_name(request).as_str(),
                request.get("Key").and_then(LockdownPlistValue::as_text),
            ) {
                ("GetValue", Some("DevicePublicKey")) => dict(vec![(
                    "Value",
                    LockdownPlistValue::Data(device_public_key_pem().to_vec()),
                )]),
                ("GetValue", _) => dict(vec![("Value", LockdownPlistValue::Integer(1))]),
                _ => dict(Vec::new()),
            }
        }));
        assert_eq!(
            pairing_error(pair_with(&connector, 30_000)),
            LockdownPairingError::InvalidResponse("WiFiAddress was not text".into())
        );

        let (connector, _log) = pairing_connector(Arc::new(|_, request| match request_name(request).as_str() {
            "GetValue" => dict(Vec::new()),
            _ => dict(Vec::new()),
        }));
        assert_eq!(
            pairing_error(pair_with(&connector, 30_000)),
            LockdownPairingError::InvalidResponse("GetValue response omitted Value".into())
        );
    }

    #[test]
    fn cancelling_while_the_dialog_is_pending_stops_the_retry_loop() {
        let (connector, _log) = pairing_connector(pair_handler(|_| error_reply("PairingDialogResponsePending")));
        let cancelled = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&cancelled);
        let canceller = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(1_500));
            flag.store(true, Ordering::SeqCst);
        });
        let started = Instant::now();
        let connector_dyn: Arc<dyn DeviceConnector> = connector.clone();
        let result =
            LockdownPairingClient::new(connector_dyn).pair("carplay", "HOST-ID", "SYSTEM-BUID", 60_000, &|| {
                cancelled.load(Ordering::SeqCst)
            });
        assert_eq!(pairing_error(result), LockdownPairingError::Cancelled);
        assert!(started.elapsed() < Duration::from_secs(10));
        canceller.join().unwrap();
    }

    #[test]
    fn already_cancelled_never_connects() {
        let (connector, _log) = pairing_connector(pair_handler(|_| dict(Vec::new())));
        let connector_dyn: Arc<dyn DeviceConnector> = connector.clone();
        let result =
            LockdownPairingClient::new(connector_dyn).pair("carplay", "HOST-ID", "SYSTEM-BUID", 30_000, &|| true);
        assert_eq!(pairing_error(result), LockdownPairingError::Cancelled);
        assert!(connector.ports().is_empty());
    }

    #[test]
    fn arguments_are_validated() {
        let (connector, _log) = pairing_connector(pair_handler(|_| dict(Vec::new())));
        let connector_dyn: Arc<dyn DeviceConnector> = connector.clone();
        let client = LockdownPairingClient::new(connector_dyn);
        let cases = [
            (("  ", "h", "s", 1_000u64), "label must not be blank"),
            (("l", "", "s", 1_000), "hostId must not be blank"),
            (("l", "h", " ", 1_000), "systemBuid must not be blank"),
            (("l", "h", "s", 0), "totalTimeoutMillis must be between 1 and 300000"),
            (
                ("l", "h", "s", 300_001),
                "totalTimeoutMillis must be between 1 and 300000",
            ),
        ];
        for ((label, host_id, system_buid, timeout), message) in cases {
            match client.pair(label, host_id, system_buid, timeout, &never) {
                Err(UsbError::InvalidArgument(actual)) => assert_eq!(actual, message),
                other => panic!("expected InvalidArgument({message}), got {other:?}"),
            }
        }
        assert!(connector.ports().is_empty());
    }
}
