// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/transport/Iap2LocationClient.kt).

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use cars_core::Diag;
use cars_core::time::{NanoClock, system_nano_clock};

use crate::message::messages::Iap2ControlMessages;
use crate::{Iap2Error, Iap2Frame};

#[derive(Clone, Debug, PartialEq)]
pub struct CarPlayLocationFix {
    pub latitude_degrees: f64,
    pub longitude_degrees: f64,
    pub altitude_meters: Option<f64>,
    pub bearing_degrees: Option<f64>,
    pub speed_meters_per_second: Option<f64>,
    pub accuracy_meters: Option<f64>,
    pub timestamp_millis: Option<u64>,
}

impl CarPlayLocationFix {
    pub fn new(latitude_degrees: f64, longitude_degrees: f64) -> Result<Self, Iap2Error> {
        let fix = Self {
            latitude_degrees,
            longitude_degrees,
            altitude_meters: None,
            bearing_degrees: None,
            speed_meters_per_second: None,
            accuracy_meters: None,
            timestamp_millis: None,
        };
        fix.validate()?;
        Ok(fix)
    }

    fn validate(&self) -> Result<(), Iap2Error> {
        if !(-90.0..=90.0).contains(&self.latitude_degrees) {
            return Err(Iap2Error::InvalidArgument(
                "latitudeDegrees must be between -90 and 90".into(),
            ));
        }
        if !(-180.0..=180.0).contains(&self.longitude_degrees) {
            return Err(Iap2Error::InvalidArgument(
                "longitudeDegrees must be between -180 and 180".into(),
            ));
        }
        Ok(())
    }
}

/// Supplies location data only while the phone has subscribed to iAP2 LocationInformation.
pub trait Iap2LocationProvider: Send + Sync {
    /// The 0xFFFA parameter ids, the sentence types the iPhone asked for; called before `start`.
    fn on_requested(&self, components: &BTreeSet<u16>) {
        let _ = components;
    }

    /// Starts location updates; whether at least one source was subscribed.
    fn start(&self) -> bool;

    fn stop(&self);

    fn latest_nmea(&self) -> Option<String>;

    fn close(&self) {
        self.stop();
    }
}

pub struct NmeaLocationEncoder;

impl NmeaLocationEncoder {
    pub fn encode(fix: &CarPlayLocationFix) -> Result<String, Iap2Error> {
        fix.validate()?;
        let timestamp = fix.timestamp_millis.filter(|&millis| millis > 0).unwrap_or_else(|| {
            let elapsed = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        });
        let seconds = timestamp / 1_000;
        let of_day = seconds % 86_400;
        let time = format!("{:02}{:02}{:02}.00", of_day / 3_600, of_day / 60 % 60, of_day % 60);
        let (year, month, day) = civil_from_days(seconds / 86_400);
        let date = format!("{day:02}{month:02}{:02}", year % 100);

        let latitude = degrees_to_nmea(fix.latitude_degrees, 2, 'N', 'S');
        let longitude = degrees_to_nmea(fix.longitude_degrees, 3, 'E', 'W');
        let hdop = fix
            .accuracy_meters
            .filter(|value| value.is_finite() && *value > 0.0)
            .map_or(1.0, |value| (value / 5.0).clamp(0.5, 50.0));
        let hdop = nmea_decimal(hdop, 1);
        let altitude = nmea_decimal(fix.altitude_meters.filter(|value| value.is_finite()).unwrap_or(0.0), 1);
        let gga = format!("GPGGA,{time},{latitude},{longitude},1,08,{hdop},{altitude},M,0.0,M,,");
        let speed_knots = fix
            .speed_meters_per_second
            .filter(|value| value.is_finite() && *value >= 0.0)
            .map_or(0.0, |value| value * 1.94384449);
        let speed_knots = nmea_decimal(speed_knots, 2);
        // An empty course lets iOS distinguish a missing GPS direction from north.
        let course = fix
            .bearing_degrees
            .filter(|value| value.is_finite())
            .map(|value| nmea_decimal(value, 2))
            .unwrap_or_default();
        let rmc = format!("GPRMC,{time},A,{latitude},{longitude},{speed_knots},{course},{date},,");
        Ok(format!(
            "${gga}*{:02X}\r\n${rmc}*{:02X}\r\n",
            checksum(&gga),
            checksum(&rmc)
        ))
    }
}

fn degrees_to_nmea(value: f64, degree_width: usize, positive: char, negative: char) -> String {
    let absolute = value.abs();
    let mut degrees = absolute as u16;
    let mut minutes = (absolute - f64::from(degrees)) * 60.0;
    if minutes >= 60.0 - 0.00005 {
        degrees += 1;
        minutes = 0.0;
    }
    let minutes = nmea_decimal(minutes, 4);
    let hemisphere = if value >= 0.0 { positive } else { negative };
    format!("{degrees:0degree_width$}{minutes:0>7},{hemisphere}")
}

fn nmea_decimal(value: f64, precision: usize) -> String {
    if value.is_infinite() {
        return "Infinity".into();
    }
    // Java's fixed-point formatter rounds the decimal representation half up.
    let decimal = value.abs().to_string();
    let (integer, fraction) = decimal.split_once('.').unwrap_or((&decimal, ""));
    let mut digits: Vec<_> = integer
        .bytes()
        .chain(fraction.bytes().chain(std::iter::repeat(b'0')).take(precision))
        .collect();
    if fraction.as_bytes().get(precision).is_some_and(|&digit| digit >= b'5') {
        let mut carry = true;
        for digit in digits.iter_mut().rev() {
            if *digit < b'9' {
                *digit += 1;
                carry = false;
                break;
            }
            *digit = b'0';
        }
        if carry {
            digits.insert(0, b'1');
        }
    }
    digits.insert(digits.len() - precision, b'.');
    if value.is_sign_negative() {
        digits.insert(0, b'-');
    }
    digits.into_iter().map(char::from).collect()
}

fn checksum(body: &str) -> u8 {
    body.bytes().fold(0, |checksum, byte| checksum ^ byte)
}

fn civil_from_days(days: u64) -> (u64, u64, u64) {
    // Count Gregorian years within 400-year cycles, with March as the first month.
    let days = days + 719_468;
    let era = days / 146_097;
    let day_of_era = days % 146_097;
    let year_of_era = (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let march_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * march_month + 2) / 5 + 1;
    let month = if march_month < 10 {
        march_month + 3
    } else {
        march_month - 9
    };
    let year = year_of_era + era * 400 + u64::from(month <= 2);
    (year, month, day)
}

/// Supplies fixes only for the link on which the phone requested location updates.
pub struct Iap2LocationReporter {
    provider: Option<Arc<dyn Iap2LocationProvider>>,
    on_progress: Diag,
    nano_time: NanoClock,
    active: bool,
    sent_logged: bool,
    last_attempt_nanos: u64,
}

impl Iap2LocationReporter {
    const POLL_INTERVAL_MILLIS: u64 = 1_000;

    pub fn new(provider: Option<Arc<dyn Iap2LocationProvider>>, on_progress: Diag) -> Self {
        Self::with_clock(provider, on_progress, system_nano_clock())
    }

    pub fn with_clock(
        provider: Option<Arc<dyn Iap2LocationProvider>>,
        on_progress: Diag,
        nano_time: NanoClock,
    ) -> Self {
        Self {
            provider,
            on_progress,
            nano_time,
            active: false,
            sent_logged: false,
            last_attempt_nanos: 0,
        }
    }

    pub fn handle(
        &mut self,
        frame: &Iap2Frame,
        send: impl FnOnce(&Iap2Frame) -> Result<(), Iap2Error>,
    ) -> Result<bool, Iap2Error> {
        match frame.message_id() {
            Iap2LocationMessages::START_LOCATION_INFORMATION => {
                let components = Iap2LocationMessages::requested_components(frame);
                let ids: Vec<_> = components.iter().copied().collect();
                (self.on_progress)(&format!("iap2 rx=0xfffa start-location-information components={ids:?}"));
                self.active = false;
                self.sent_logged = false;
                if let Some(provider) = &self.provider {
                    provider.on_requested(&components);
                    self.active = provider.start();
                    if self.active {
                        self.send_latest(send)?;
                    } else {
                        (self.on_progress)("iap2 location provider did not start");
                    }
                }
                Ok(true)
            }
            Iap2LocationMessages::STOP_LOCATION_INFORMATION => {
                (self.on_progress)("iap2 rx=0xfffc stop-location-information");
                self.active = false;
                self.sent_logged = false;
                if let Some(provider) = &self.provider {
                    provider.stop();
                }
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    pub fn tick(&mut self, send: impl FnOnce(&Iap2Frame) -> Result<(), Iap2Error>) -> Result<(), Iap2Error> {
        if self.active && self.since_attempt_millis() >= Self::POLL_INTERVAL_MILLIS {
            self.send_latest(send)?;
        }
        Ok(())
    }

    pub fn poll_timeout(&self, remaining_millis: u64) -> u64 {
        if self.active {
            remaining_millis.min(
                Self::POLL_INTERVAL_MILLIS
                    .saturating_sub(self.since_attempt_millis())
                    .max(1),
            )
        } else {
            remaining_millis
        }
    }

    fn since_attempt_millis(&self) -> u64 {
        (self.nano_time)().saturating_sub(self.last_attempt_nanos) / 1_000_000
    }

    fn send_latest(&mut self, send: impl FnOnce(&Iap2Frame) -> Result<(), Iap2Error>) -> Result<(), Iap2Error> {
        self.last_attempt_nanos = (self.nano_time)();
        if let Some(sentence) = self.provider.as_ref().and_then(|provider| provider.latest_nmea()) {
            send(&Iap2LocationMessages::location_information(&sentence)?)?;
            if !self.sent_logged {
                self.sent_logged = true;
                (self.on_progress)("iap2 tx=0xfffb location-information");
            }
        }
        Ok(())
    }
}

pub struct Iap2LocationMessages;

impl Iap2LocationMessages {
    pub const START_LOCATION_INFORMATION: u16 = 0xfffa;
    pub const LOCATION_INFORMATION: u16 = 0xfffb;
    pub const STOP_LOCATION_INFORMATION: u16 = 0xfffc;

    /// The 0xfffa selector for `$PASCD`. Identification advertises it with flag 20.
    pub const VEHICLE_SPEED_DATA: u16 = 4;

    pub fn requested_components(frame: &Iap2Frame) -> BTreeSet<u16> {
        frame
            .body()
            .map(|body| body.as_slice().iter().map(|parameter| parameter.id()).collect())
            .unwrap_or_default()
    }

    pub fn location_information(nmea_sentence: &str) -> Result<Iap2Frame, Iap2Error> {
        Iap2ControlMessages::location_information(nmea_sentence)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    use cars_core::diag::no_diag;
    use parking_lot::Mutex;

    use super::*;
    use crate::CsmSession;
    use crate::body::reader::Iap2BodyReader;
    use crate::control::identification::{
        Iap2IdentificationClient, Iap2IdentificationConfig, Iap2WirelessIdentification,
    };
    use crate::message::messages::Iap2Messages;
    use crate::testing::ScriptedSession;

    use Iap2LocationMessages as Messages;

    #[test]
    fn location_information_encodes_nul_terminated_nmea_sentence() {
        let frame = Messages::location_information("$GPGGA").unwrap();
        assert_eq!(frame.message_id(), Messages::LOCATION_INFORMATION);
        assert_eq!(frame.payload(), b"\x00\x0b\x00\x00$GPGGA\x00");
        let body = Iap2BodyReader::of(&frame).unwrap();
        assert_eq!(body.size(), 1);
        assert_eq!(body.bytes(0).unwrap(), b"$GPGGA\0");
    }

    fn location_fix() -> CarPlayLocationFix {
        CarPlayLocationFix {
            timestamp_millis: Some(1_774_269_319_000),
            ..CarPlayLocationFix::new(48.1173, 11.5166667).unwrap()
        }
    }

    #[test]
    fn nmea_encoder_builds_gga_and_rmc_pair_with_valid_checksums() {
        let fix = CarPlayLocationFix {
            altitude_meters: Some(545.4),
            bearing_degrees: Some(84.4),
            speed_meters_per_second: Some(11.524),
            accuracy_meters: Some(4.5),
            ..location_fix()
        };
        let encoded = NmeaLocationEncoder::encode(&fix).unwrap();
        assert_eq!(
            encoded,
            concat!(
                "$GPGGA,123519.00,4807.0380,N,01131.0000,E,1,08,0.9,545.4,M,0.0,M,,*52\r\n",
                "$GPRMC,123519.00,A,4807.0380,N,01131.0000,E,22.40,84.40,230326,,*36\r\n"
            )
        );
        let sentences: Vec<_> = encoded.split_terminator("\r\n").collect();
        assert_eq!(sentences.len(), 2);
        for sentence in sentences {
            let (body, actual) = sentence.strip_prefix('$').unwrap().rsplit_once('*').unwrap();
            let expected = body.bytes().reduce(|a, b| a ^ b).unwrap();
            assert_eq!(actual, format!("{expected:02X}"));
        }
    }

    #[test]
    fn rmc_course_is_empty_without_a_gps_direction() {
        for (bearing_degrees, expected) in [(None, ""), (Some(f64::NAN), ""), (Some(84.4), "84.40")] {
            let fix = CarPlayLocationFix {
                bearing_degrees,
                speed_meters_per_second: Some(0.0),
                ..location_fix()
            };
            let encoded = NmeaLocationEncoder::encode(&fix).unwrap();
            let rmc = encoded
                .split_terminator("\r\n")
                .find(|sentence| sentence.starts_with("$GPRMC"))
                .unwrap();
            let fields: Vec<_> = rmc.split_once('*').unwrap().0.split(',').collect();
            assert_eq!(fields[8], expected);
            assert_eq!(fields[9], "230326");
        }
    }

    fn wired_identification(location_information_enabled: bool) -> Iap2IdentificationConfig {
        Iap2IdentificationConfig {
            location_information_enabled,
            ..Iap2IdentificationConfig::new("xcertplay", "xcertplay", "xcertplay", "xcertplay", "1.0.0", "1.0", 3)
        }
    }

    fn identification(config: &Iap2IdentificationConfig) -> Iap2BodyReader {
        Iap2BodyReader::of(&Iap2IdentificationClient::identification_information(config, &BTreeSet::new()).unwrap())
            .unwrap()
    }

    #[test]
    fn identification_advertises_location_messages_and_component_only_when_enabled() {
        let base = identification(&wired_identification(false));
        let enabled = identification(&wired_identification(true));
        assert!(!base.has(22));
        assert!(!base.u16_list(6).unwrap().contains(&0xfffb));
        assert!(!base.u16_list(7).unwrap().contains(&0xfffa));
        let component = enabled.group(22).unwrap();
        assert_eq!(component.bytes(0).unwrap(), [0, 0]);
        assert_eq!(component.bytes(1).unwrap(), b"xcertplay\0");
        assert!(component.void(17).unwrap());
        assert!(component.void(18).unwrap());
        assert!(enabled.u16_list(6).unwrap().contains(&0xfffb));
        let received = enabled.u16_list(7).unwrap();
        assert!(received.contains(&0xfffa));
        assert!(received.contains(&0xfffc));
    }

    #[test]
    fn wireless_identification_keeps_location_messages_and_omits_wired_power_source() {
        let config = Iap2IdentificationConfig {
            wireless: Some(Iap2WirelessIdentification::new("AA:BB:CC:DD:EE:FF", "LIVI").unwrap()),
            ..wired_identification(true)
        };
        let body = identification(&config);
        let sent = body.u16_list(6).unwrap();
        let received = body.u16_list(7).unwrap();
        assert!(sent.contains(&0xfffb));
        assert!(sent.contains(&0x5703));
        assert!(!sent.contains(&0xae03));
        assert!(received.contains(&0xfffa));
        assert!(received.contains(&0xfffc));
    }

    #[test]
    fn reads_the_requested_sentence_types() {
        let request = Iap2Messages::build_raw(Messages::START_LOCATION_INFORMATION, |body| {
            body.void(1).void(2).void(Messages::VEHICLE_SPEED_DATA).u32(0x8004, 100);
        })
        .unwrap();
        assert_eq!(
            Messages::requested_components(&request),
            BTreeSet::from([1, 2, 4, 0x8004])
        );
    }

    struct FakeProvider {
        started: AtomicBool,
        requested: Mutex<Option<BTreeSet<u16>>>,
        nmea: Option<String>,
    }

    impl Default for FakeProvider {
        fn default() -> Self {
            Self {
                started: AtomicBool::new(false),
                requested: Mutex::new(None),
                nmea: Some("$GPGGA,123519.00,4807.0380,N,01131.0000,E,1,08,1.0,545.4,M,0.0,M,,*00\r\n".into()),
            }
        }
    }

    impl Iap2LocationProvider for FakeProvider {
        fn on_requested(&self, components: &BTreeSet<u16>) {
            *self.requested.lock() = Some(components.clone());
        }

        fn start(&self) -> bool {
            self.started.store(true, Ordering::Relaxed);
            true
        }

        fn stop(&self) {
            self.started.store(false, Ordering::Relaxed);
        }

        fn latest_nmea(&self) -> Option<String> {
            self.nmea.clone()
        }
    }

    fn start() -> Iap2Frame {
        Iap2Messages::build_raw(Messages::START_LOCATION_INFORMATION, |body| {
            body.u16(0, 0).void(1).void(2).void(4).u32(0x8001, 1_000);
        })
        .unwrap()
    }

    fn link(provider: &Arc<FakeProvider>, now_millis: &Arc<AtomicU64>) -> Iap2LocationReporter {
        let now_millis = now_millis.clone();
        Iap2LocationReporter::with_clock(
            Some(provider.clone()),
            no_diag(),
            Arc::new(move || now_millis.load(Ordering::Relaxed) * 1_000_000),
        )
    }

    #[test]
    fn a_link_sends_only_between_its_own_start_and_stop() {
        let provider = Arc::new(FakeProvider::default());
        let now = Arc::new(AtomicU64::new(0));
        let mut link = link(&provider, &now);
        let session = ScriptedSession::new();
        let send = |frame: &Iap2Frame| session.send(frame, 1_000);
        assert!(link.handle(&start(), send).unwrap());
        assert_eq!(*provider.requested.lock(), Some(BTreeSet::from([0, 1, 2, 4, 0x8001])));
        assert!(provider.started.load(Ordering::Relaxed));
        now.store(1_000, Ordering::Relaxed);
        link.tick(send).unwrap();
        assert_eq!(session.sent_ids(), [Messages::LOCATION_INFORMATION; 2]);

        let stop = Iap2Frame::new(Messages::STOP_LOCATION_INFORMATION, Vec::new()).unwrap();
        assert!(link.handle(&stop, send).unwrap());
        assert!(!provider.started.load(Ordering::Relaxed));
        link.tick(send).unwrap();
        assert_eq!(session.sent().len(), 2);
        assert_eq!(link.poll_timeout(60_000), 60_000);
    }

    #[test]
    fn a_separate_link_does_not_inherit_another_links_request() {
        let now = Arc::new(AtomicU64::new(0));
        let bluetooth = Arc::new(FakeProvider::default());
        assert!(link(&bluetooth, &now).handle(&start(), |_| Ok(())).unwrap());
        bluetooth.stop();

        let provider = Arc::new(FakeProvider::default());
        let mut wifi = link(&provider, &now);
        let session = ScriptedSession::new();
        let send = |frame: &Iap2Frame| session.send(frame, 1_000);
        wifi.tick(send).unwrap();
        now.store(1_000, Ordering::Relaxed);
        wifi.tick(send).unwrap();
        assert!(!provider.started.load(Ordering::Relaxed));
        assert!(session.sent().is_empty());
        assert_eq!(wifi.poll_timeout(60_000), 60_000);
    }

    #[test]
    fn an_inactive_link_sends_nothing_and_does_not_poll() {
        let provider = Arc::new(FakeProvider::default());
        let now = Arc::new(AtomicU64::new(0));
        let mut link = link(&provider, &now);
        let session = ScriptedSession::new();
        link.tick(|frame| session.send(frame, 1_000)).unwrap();
        assert!(!provider.started.load(Ordering::Relaxed));
        assert!(session.sent().is_empty());
        assert_eq!(link.poll_timeout(60_000), 60_000);
        assert_eq!(Iap2LocationReporter::new(None, no_diag()).poll_timeout(60_000), 60_000);
    }

    #[test]
    fn a_burst_of_incoming_messages_still_sends_one_fix_a_second() {
        let provider = Arc::new(FakeProvider::default());
        let now = Arc::new(AtomicU64::new(0));
        let mut link = link(&provider, &now);
        let session = ScriptedSession::new();
        let send = |frame: &Iap2Frame| session.send(frame, 1_000);
        link.handle(&start(), send).unwrap();
        for _ in 0..12 {
            link.tick(send).unwrap();
        }
        assert_eq!(session.sent().len(), 1);
        now.store(400, Ordering::Relaxed);
        for _ in 0..5 {
            link.tick(send).unwrap();
        }
        assert_eq!(session.sent().len(), 1);
        assert_eq!(link.poll_timeout(60_000), 600);
        now.store(1_000, Ordering::Relaxed);
        link.tick(send).unwrap();
        assert_eq!(session.sent().len(), 2);
        assert_eq!(link.poll_timeout(60_000), 1_000);
    }

    #[test]
    fn no_fix_means_nothing_is_sent() {
        let provider = Arc::new(FakeProvider {
            nmea: None,
            ..FakeProvider::default()
        });
        let now = Arc::new(AtomicU64::new(0));
        let mut link = link(&provider, &now);
        let session = ScriptedSession::new();
        let send = |frame: &Iap2Frame| session.send(frame, 1_000);
        link.handle(&start(), send).unwrap();
        link.tick(send).unwrap();
        assert!(provider.started.load(Ordering::Relaxed));
        assert!(session.sent().is_empty());
    }
}
