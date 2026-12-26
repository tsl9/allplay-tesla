// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/transport/VehicleSpeedNmea.kt).

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use cars_core::time::nano_time;
use cars_core::{Diag, no_diag};
use parking_lot::Mutex;

use crate::control::location::Iap2LocationProvider;

/// 0xFFFA selector for `$PASCD`; the matching IdentificationInformation flag is 20.
const VEHICLE_SPEED_DATA: u16 = 4;

const SUMMARY_MILLIS: u64 = 60_000;

pub type NowMillis = Arc<dyn Fn() -> u64 + Send + Sync>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum VehicleGear {
    Park,
    Reverse,
    Neutral,
    Drive,
}

impl VehicleGear {
    pub fn letter(self) -> char {
        match self {
            Self::Park => 'P',
            Self::Reverse => 'R',
            Self::Neutral => 'N',
            Self::Drive => 'D',
        }
    }
}

/// One wheel-speed reading; `elapsed_millis` is on the monotonic clock since boot.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VehicleSpeedSample {
    pub elapsed_millis: u64,
    pub meters_per_second: f64,
}

/// Wheel-speed readings collected since the last sentence, with the gear at the time.
#[derive(Clone, Debug, PartialEq)]
pub struct VehicleSpeedReading {
    pub gear: VehicleGear,
    pub samples: Vec<VehicleSpeedSample>,
}

/// Car wheel speed for dead reckoning; sampled in the background so the iAP2 loop never waits.
pub trait VehicleSpeedSource: Send + Sync {
    fn start(&self);

    fn stop(&self);

    /// Readings since the previous call, or `None` when there are none.
    fn drain(&self) -> Option<VehicleSpeedReading>;

    /// What the reads returned, for a report minute that sent no speed; `None` when there is nothing to say.
    fn status(&self) -> Option<String> {
        None
    }
}

/// Java `String.format(Locale.US, "%.Nf", value)`: HALF_UP rounding applied to the shortest decimal
/// representation of the double, which differs from exact-value rounding on ties such as 0.125.
fn format_fixed(value: f64, precision: usize) -> String {
    if value.is_nan() {
        return "NaN".to_string();
    }
    if value.is_infinite() {
        return if value < 0.0 { "-Infinity" } else { "Infinity" }.to_string();
    }
    let sign = if value.is_sign_negative() { "-" } else { "" };
    let scientific = format!("{:e}", value.abs());
    let (mantissa, exponent) = scientific.split_once('e').unwrap_or((&scientific, "0"));
    let exponent: i32 = exponent.parse().unwrap_or(0);
    let digits: Vec<u8> = mantissa
        .bytes()
        .filter(u8::is_ascii_digit)
        .map(|digit| digit - b'0')
        .collect();
    let keep = exponent
        .saturating_add(1)
        .saturating_add(i32::try_from(precision).unwrap_or(i32::MAX));
    let mut scaled: Vec<u8> = match usize::try_from(keep) {
        Err(_) => vec![0],
        Ok(keep) => {
            let round_up = digits.get(keep).is_some_and(|digit| *digit >= 5);
            let mut kept: Vec<u8> = digits.iter().copied().take(keep).collect();
            kept.resize(keep, 0);
            if round_up {
                let mut index = kept.len();
                loop {
                    if index == 0 {
                        kept.insert(0, 1);
                        break;
                    }
                    index -= 1;
                    if kept[index] == 9 {
                        kept[index] = 0;
                    } else {
                        kept[index] += 1;
                        break;
                    }
                }
            }
            kept
        }
    };
    while scaled.len() < precision + 1 {
        scaled.insert(0, 0);
    }
    let split = scaled.len() - precision;
    let text = |digits: &[u8]| digits.iter().map(|digit| char::from(b'0' + digit)).collect::<String>();
    if precision == 0 {
        format!("{sign}{}", text(&scaled))
    } else {
        format!("{sign}{}.{}", text(&scaled[..split]), text(&scaled[split..]))
    }
}

/// Apple's `$PASCD` vehicle-speed sentence, sent in iAP2 0xFFFB next to GGA/RMC. The layout follows a
/// real head unit's log: `$PASCD,17877.092,C,P,0,2,0.00,0.000,0.16,0.000*54` is the first sample's
/// time in seconds, `C`, the gear, `0`, the sample count, then offset/speed (m/s) pairs. What `C` and
/// the `0` mean is not public, so they are copied as seen.
pub struct PascdEncoder;

impl PascdEncoder {
    pub fn encode(reading: &VehicleSpeedReading) -> Option<String> {
        let start = reading.samples.first()?.elapsed_millis;
        let mut body = format!(
            "PASCD,{},C,{},0,{}",
            format_fixed(start as f64 / 1000.0, 3),
            reading.gear.letter(),
            reading.samples.len()
        );
        for sample in &reading.samples {
            let speed = if sample.meters_per_second < 0.0 {
                0.0
            } else {
                sample.meters_per_second
            };
            body.push(',');
            body.push_str(&format_fixed((sample.elapsed_millis as f64 - start as f64) / 1000.0, 2));
            body.push(',');
            body.push_str(&format_fixed(speed, 3));
        }
        let checksum = body.bytes().fold(0u8, |checksum, byte| checksum ^ byte);
        Some(format!("${body}*{checksum:02X}\r\n"))
    }
}

#[derive(Default)]
struct Window {
    start: Option<u64>,
    updates: u32,
    with_fix: u32,
    with_speed: u32,
    speed_samples: usize,
    last_kmh: Option<f64>,
}

struct Summary {
    seconds: u64,
    updates: u32,
    with_fix: u32,
    with_speed: u32,
    speed_samples: usize,
    last_kmh: Option<f64>,
}

/// Adds `$PASCD` to `position`'s GGA/RMC when the iPhone asked for vehicle speed. Speed is still sent
/// when there is no position fix, as in a tunnel, which is when the iPhone needs it most.
pub struct VehicleSpeedLocationProvider {
    position: Arc<dyn Iap2LocationProvider>,
    speed: Arc<dyn VehicleSpeedSource>,
    log: Diag,
    now_millis: NowMillis,
    speed_requested: AtomicBool,
    window: Mutex<Window>,
}

impl VehicleSpeedLocationProvider {
    pub fn new(position: Arc<dyn Iap2LocationProvider>, speed: Arc<dyn VehicleSpeedSource>) -> Self {
        Self::with_options(position, speed, no_diag(), Arc::new(|| nano_time() / 1_000_000))
    }

    pub fn with_options(
        position: Arc<dyn Iap2LocationProvider>,
        speed: Arc<dyn VehicleSpeedSource>,
        log: Diag,
        now_millis: NowMillis,
    ) -> Self {
        Self {
            position,
            speed,
            log,
            now_millis,
            speed_requested: AtomicBool::new(false),
            window: Mutex::new(Window::default()),
        }
    }

    fn record(&self, has_fix: bool, reading: Option<&VehicleSpeedReading>) {
        let now = (self.now_millis)();
        let summary = {
            let mut window = self.window.lock();
            let start = *window.start.get_or_insert(now);
            window.updates += 1;
            if has_fix {
                window.with_fix += 1;
            }
            if let Some(reading) = reading.filter(|reading| !reading.samples.is_empty()) {
                window.with_speed += 1;
                window.speed_samples += reading.samples.len();
                window.last_kmh = reading.samples.last().map(|sample| sample.meters_per_second * 3.6);
            }
            let elapsed = now.saturating_sub(start);
            if elapsed < SUMMARY_MILLIS {
                return;
            }
            let summary = Summary {
                seconds: elapsed / 1000,
                updates: window.updates,
                with_fix: window.with_fix,
                with_speed: window.with_speed,
                speed_samples: window.speed_samples,
                last_kmh: window.last_kmh,
            };
            window.start = Some(now);
            window.updates = 0;
            window.with_fix = 0;
            window.with_speed = 0;
            window.speed_samples = 0;
            summary
        };
        let speed_requested = self.speed_requested.load(Ordering::Acquire);
        let reads = if speed_requested && summary.with_speed == 0 {
            self.speed
                .status()
                .map(|status| format!(" wheelSpeedReads=[{status}]"))
                .unwrap_or_default()
        } else {
            String::new()
        };
        let last_wheel_speed = summary
            .last_kmh
            .map(|kmh| format!("{} km/h", format_fixed(kmh, 1)))
            .unwrap_or_else(|| "none".to_string());
        (self.log)(&format!(
            "Location: last {} s updates={} withPosition={} withWheelSpeed={} wheelSpeedSamples={} \
             lastWheelSpeed={} speedRequested={}{}",
            summary.seconds,
            summary.updates,
            summary.with_fix,
            summary.with_speed,
            summary.speed_samples,
            last_wheel_speed,
            speed_requested,
            reads
        ));
    }
}

impl Iap2LocationProvider for VehicleSpeedLocationProvider {
    fn on_requested(&self, components: &BTreeSet<u16>) {
        self.speed_requested
            .store(components.contains(&VEHICLE_SPEED_DATA), Ordering::Release);
        self.position.on_requested(components);
    }

    fn start(&self) -> bool {
        let started = self.position.start();
        let speed_requested = self.speed_requested.load(Ordering::Acquire);
        if speed_requested {
            self.speed.start();
        }
        started || speed_requested
    }

    fn stop(&self) {
        self.speed.stop();
        self.position.stop();
    }

    fn latest_nmea(&self) -> Option<String> {
        let fix = self.position.latest_nmea();
        let reading = if self.speed_requested.load(Ordering::Acquire) {
            self.speed.drain()
        } else {
            None
        };
        let pascd = reading.as_ref().and_then(PascdEncoder::encode);
        self.record(fix.is_some(), reading.as_ref());
        match fix {
            None => pascd,
            Some(fix) => Some(fix + pascd.as_deref().unwrap_or("")),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicU64;

    use super::*;

    struct FakePosition(Option<String>);

    impl Iap2LocationProvider for FakePosition {
        fn start(&self) -> bool {
            self.0.is_some()
        }
        fn stop(&self) {}
        fn latest_nmea(&self) -> Option<String> {
            self.0.clone()
        }
    }

    #[derive(Default)]
    struct FakeSpeed {
        started: AtomicBool,
    }

    impl FakeSpeed {
        fn started(&self) -> bool {
            self.started.load(Ordering::SeqCst)
        }
    }

    impl VehicleSpeedSource for FakeSpeed {
        fn start(&self) {
            self.started.store(true, Ordering::SeqCst);
        }
        fn stop(&self) {
            self.started.store(false, Ordering::SeqCst);
        }
        fn drain(&self) -> Option<VehicleSpeedReading> {
            Some(VehicleSpeedReading {
                gear: VehicleGear::Drive,
                samples: vec![VehicleSpeedSample {
                    elapsed_millis: 5_000,
                    meters_per_second: 13.9,
                }],
            })
        }
        fn status(&self) -> Option<String> {
            Some("adb=READY speed=4/4 gear=D".to_string())
        }
    }

    fn checksum(body: &str) -> String {
        format!("{:02X}", body.bytes().fold(0u8, |value, byte| value ^ byte))
    }

    fn components(ids: &[u16]) -> BTreeSet<u16> {
        ids.iter().copied().collect()
    }

    fn sample(elapsed_millis: u64, meters_per_second: f64) -> VehicleSpeedSample {
        VehicleSpeedSample {
            elapsed_millis,
            meters_per_second,
        }
    }

    #[test]
    fn encodes_like_a_real_head_unit() {
        let reading = VehicleSpeedReading {
            gear: VehicleGear::Park,
            samples: vec![sample(17_877_092, 0.0), sample(17_877_252, 0.0)],
        };

        assert_eq!(
            PascdEncoder::encode(&reading).as_deref(),
            Some("$PASCD,17877.092,C,P,0,2,0.00,0.000,0.16,0.000*54\r\n")
        );
    }

    #[test]
    fn encodes_speed_gear_and_checksum() {
        let reading = VehicleSpeedReading {
            gear: VehicleGear::Reverse,
            samples: vec![sample(1_000, 1.5), sample(1_250, 1.25)],
        };

        let encoded = PascdEncoder::encode(&reading).unwrap();
        let sentence = encoded.trim_end();
        assert!(sentence.starts_with("$PASCD,1.000,C,R,0,2,0.00,1.500,0.25,1.250*"));
        let star = sentence.rfind('*').unwrap();
        assert_eq!(checksum(&sentence[1..star]), &sentence[star + 1..]);
        assert_eq!(
            PascdEncoder::encode(&VehicleSpeedReading {
                gear: VehicleGear::Drive,
                samples: Vec::new(),
            }),
            None
        );
    }

    #[test]
    fn formatting_rounds_half_up_like_java() {
        assert_eq!(format_fixed(0.125, 2), "0.13");
        assert_eq!(format_fixed(1.005, 2), "1.01");
        assert_eq!(format_fixed(0.0, 3), "0.000");
        assert_eq!(format_fixed(-0.0, 3), "-0.000");
        assert_eq!(format_fixed(9.9996, 3), "10.000");
        assert_eq!(format_fixed(0.0004, 3), "0.000");
        assert_eq!(format_fixed(0.0005, 3), "0.001");
        assert_eq!(format_fixed(50.04, 1), "50.0");
        assert_eq!(format_fixed(123456.789, 1), "123456.8");
        assert_eq!(format_fixed(f64::NAN, 2), "NaN");
        assert_eq!(format_fixed(f64::INFINITY, 2), "Infinity");
    }

    #[test]
    fn negative_speed_is_clamped_to_zero() {
        let reading = VehicleSpeedReading {
            gear: VehicleGear::Neutral,
            samples: vec![sample(2_000, -3.0)],
        };
        let encoded = PascdEncoder::encode(&reading).unwrap();
        assert!(encoded.starts_with("$PASCD,2.000,C,N,0,1,0.00,0.000*"));
    }

    #[test]
    fn adds_speed_only_when_the_iphone_asks_for_it() {
        let speed = Arc::new(FakeSpeed::default());
        let provider = VehicleSpeedLocationProvider::new(
            Arc::new(FakePosition(Some("$GPGGA\r\n".to_string()))),
            Arc::clone(&speed) as Arc<dyn VehicleSpeedSource>,
        );

        provider.on_requested(&components(&[1, 2]));
        provider.start();
        assert_eq!(provider.latest_nmea().as_deref(), Some("$GPGGA\r\n"));
        assert!(!speed.started());

        provider.on_requested(&components(&[1, 2, VEHICLE_SPEED_DATA]));
        provider.start();
        assert!(speed.started());
        assert!(provider.latest_nmea().unwrap().starts_with("$GPGGA\r\n$PASCD,"));
        provider.stop();
        assert!(!speed.started());
    }

    #[test]
    fn keeps_sending_speed_without_a_position_fix() {
        let provider = VehicleSpeedLocationProvider::new(Arc::new(FakePosition(None)), Arc::new(FakeSpeed::default()));

        provider.on_requested(&components(&[VEHICLE_SPEED_DATA]));
        assert!(provider.start());
        assert!(provider.latest_nmea().unwrap().starts_with("$PASCD,"));
    }

    struct ScriptedPosition(Mutex<Vec<Option<String>>>);

    impl Iap2LocationProvider for ScriptedPosition {
        fn start(&self) -> bool {
            true
        }
        fn stop(&self) {}
        fn latest_nmea(&self) -> Option<String> {
            self.0.lock().remove(0)
        }
    }

    fn collecting_log() -> (Diag, Arc<Mutex<Vec<String>>>) {
        let logs = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&logs);
        (Arc::new(move |line: &str| sink.lock().push(line.to_string())), logs)
    }

    #[test]
    fn summarises_what_reached_the_iphone_once_a_minute() {
        let now = Arc::new(AtomicU64::new(1_000));
        let (log, logs) = collecting_log();
        let position = Arc::new(ScriptedPosition(Mutex::new(vec![
            Some("$GPGGA\r\n".to_string()),
            Some("$GPGGA\r\n".to_string()),
            None,
            None,
        ])));
        let clock = Arc::clone(&now);
        let provider = VehicleSpeedLocationProvider::with_options(
            position,
            Arc::new(FakeSpeed::default()),
            log,
            Arc::new(move || clock.load(Ordering::SeqCst)),
        );
        provider.on_requested(&components(&[VEHICLE_SPEED_DATA]));
        for _ in 0..3 {
            provider.latest_nmea();
            now.fetch_add(20_000, Ordering::SeqCst);
        }
        assert!(logs.lock().is_empty());
        provider.latest_nmea();
        assert_eq!(
            *logs.lock(),
            vec![
                "Location: last 60 s updates=4 withPosition=2 withWheelSpeed=4 wheelSpeedSamples=4 \
                 lastWheelSpeed=50.0 km/h speedRequested=true"
                    .to_string()
            ]
        );
    }

    struct SilentSpeed;

    impl VehicleSpeedSource for SilentSpeed {
        fn start(&self) {}
        fn stop(&self) {}
        fn drain(&self) -> Option<VehicleSpeedReading> {
            None
        }
        fn status(&self) -> Option<String> {
            Some("adb=READY speed=0/240 gear=none".to_string())
        }
    }

    #[test]
    fn a_minute_without_wheel_speed_says_what_the_reads_returned() {
        let now = Arc::new(AtomicU64::new(1_000));
        let (log, logs) = collecting_log();
        let clock = Arc::clone(&now);
        let provider = VehicleSpeedLocationProvider::with_options(
            Arc::new(FakePosition(Some("$GPGGA\r\n".to_string()))),
            Arc::new(SilentSpeed),
            log,
            Arc::new(move || clock.load(Ordering::SeqCst)),
        );
        provider.on_requested(&components(&[VEHICLE_SPEED_DATA]));
        provider.latest_nmea();
        now.fetch_add(60_000, Ordering::SeqCst);
        provider.latest_nmea();
        assert_eq!(
            *logs.lock(),
            vec![
                "Location: last 60 s updates=2 withPosition=2 withWheelSpeed=0 wheelSpeedSamples=0 \
                 lastWheelSpeed=none speedRequested=true wheelSpeedReads=[adb=READY speed=0/240 gear=none]"
                    .to_string()
            ]
        );
    }
}
