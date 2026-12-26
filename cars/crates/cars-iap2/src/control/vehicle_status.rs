// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/transport/Iap2VehicleStatus.kt).

use std::sync::Arc;

use cars_core::Diag;
use cars_core::time::{NanoClock, system_nano_clock};

use crate::body::builder::Iap2BodyBuilder;
use crate::control::identification::Iap2IdentificationConfig;
use crate::message::messages::Iap2Messages;
use crate::{Iap2Error, Iap2Frame};

/// One reading of an electric vehicle's range and charge, as CarPlay's VehicleStatusUpdate carries it.
#[derive(Clone, Debug, PartialEq)]
pub struct VehicleStatusSnapshot {
    pub range_km: i32,
    pub range_warning: bool,
    pub battery_percent: f64,
    pub current_charge_wh: Option<i64>,
    pub max_charge_wh: Option<i64>,
    pub max_range_km: i32,
    pub charging: bool,
}

/// Supplies the vehicle's status for CarPlay; None while no reading is available.
pub trait VehicleStatusProvider: Send + Sync {
    fn snapshot(&self) -> Option<VehicleStatusSnapshot>;
}

impl<F: Fn() -> Option<VehicleStatusSnapshot> + Send + Sync> VehicleStatusProvider for F {
    fn snapshot(&self) -> Option<VehicleStatusSnapshot> {
        self()
    }
}

/// The charging inlets the car declares, as iAP2 SupportedChargingConnectors values.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum EvChargingConnectors {
    /// CCS2 (DC) and Mennekes / Type 2 (AC).
    #[default]
    Ccs2Type2,
    /// GB/T DC and AC.
    GbT,
    /// CCS1 (DC) and J1772 (AC).
    Ccs1J1772,
}

impl EvChargingConnectors {
    pub fn wire_values(self) -> &'static [u8] {
        match self {
            Self::Ccs2Type2 => &[1, 4],
            Self::GbT => &[5, 6],
            Self::Ccs1J1772 => &[0, 2],
        }
    }
}

impl Iap2IdentificationConfig {
    pub fn with_vehicle_status_from(&self, provider: Option<&dyn VehicleStatusProvider>) -> Self {
        let mut config = self.clone();
        if config.vehicle_status_enabled && provider.and_then(VehicleStatusProvider::snapshot).is_none() {
            config.vehicle_status_enabled = false;
        }
        config
    }
}

pub struct Iap2VehicleStatus;

impl Iap2VehicleStatus {
    pub const START_VEHICLE_STATUS_UPDATES: u16 = 0xa100;
    pub const VEHICLE_STATUS_UPDATE: u16 = 0xa101;
    pub const STOP_VEHICLE_STATUS_UPDATES: u16 = 0xa102;
    pub const UPDATE_INTERVAL_MILLIS: u64 = 30_000;

    const ENGINE_TYPE_ELECTRIC: u8 = 2;

    pub(crate) fn electric_vehicle_components(
        body: &mut Iap2BodyBuilder,
        name: &str,
        connectors: EvChargingConnectors,
    ) {
        body.group(20, |group| {
            group
                .u16(0, 3)
                .string(1, name)
                .u8(2, Self::ENGINE_TYPE_ELECTRIC)
                .string(6, name)
                .string(8, name);
            for &connector in connectors.wire_values() {
                group.u8(11, connector);
            }
        });
        body.group(21, |group| {
            group
                .u16(0, 4)
                .string(1, name)
                .void(3)
                .void(6)
                .void(11)
                .void(15)
                .void(21)
                .void(30);
        });
    }

    pub fn update(status: &VehicleStatusSnapshot) -> Result<Iap2Frame, Iap2Error> {
        let charge_wh = |value: i64| {
            u32::try_from(value.max(0))
                .map_err(|_| Iap2Error::InvalidArgument("u32 value must be in 0..4294967295".into()))
        };
        let current_charge = status.current_charge_wh.map(charge_wh).transpose()?;
        let max_charge = status.max_charge_wh.map(charge_wh).transpose()?;
        if status.battery_percent.is_nan() {
            return Err(Iap2Error::InvalidArgument("Cannot round NaN value.".into()));
        }
        let battery_percent = (status.battery_percent.clamp(0.0, 100.0) * 1_000.0).round() as u32;
        let range_km = status.range_km.clamp(0, i32::from(u16::MAX)) as u16;
        let max_range_km = status.max_range_km.clamp(0, i32::from(u16::MAX)) as u16;

        Iap2Messages::build_raw(Self::VEHICLE_STATUS_UPDATE, |body| {
            body.u16(3, range_km)
                .bool(6, status.range_warning)
                .u16(11, range_km)
                .bool(15, status.range_warning);
            // Unknown energy is omitted so it cannot be mistaken for an empty battery.
            if current_charge.is_some() || max_charge.is_some() {
                body.u32(21, 0);
            }
            if let Some(current_charge) = current_charge {
                body.u32(22, current_charge);
            }
            if let Some(max_charge) = max_charge {
                body.u32(23, max_charge);
            }
            body.u32(24, battery_percent)
                .bool(25, status.charging)
                .u16(30, max_range_km);
        })
    }
}

/// Serves the phone's vehicle-status subscription inside an iAP2 control loop.
pub struct Iap2VehicleStatusReporter {
    provider: Option<Arc<dyn VehicleStatusProvider>>,
    on_progress: Diag,
    nano_time: NanoClock,
    active: bool,
    last_sent_nanos: u64,
}

impl Iap2VehicleStatusReporter {
    pub fn new(provider: Option<Arc<dyn VehicleStatusProvider>>, on_progress: Diag) -> Self {
        Self::with_clock(provider, on_progress, system_nano_clock())
    }

    pub fn with_clock(
        provider: Option<Arc<dyn VehicleStatusProvider>>,
        on_progress: Diag,
        nano_time: NanoClock,
    ) -> Self {
        Self {
            provider,
            on_progress,
            nano_time,
            active: false,
            last_sent_nanos: 0,
        }
    }

    pub fn handle(
        &mut self,
        frame: &Iap2Frame,
        send: impl FnOnce(&Iap2Frame) -> Result<(), Iap2Error>,
    ) -> Result<bool, Iap2Error> {
        match frame.message_id() {
            Iap2VehicleStatus::START_VEHICLE_STATUS_UPDATES => {
                self.active = self.provider.is_some();
                (self.on_progress)(&format!("iap2 rx=0xa100 start-vehicle-status provider={}", self.active));
                if self.active {
                    self.send_now(send)?;
                }
                Ok(true)
            }
            Iap2VehicleStatus::STOP_VEHICLE_STATUS_UPDATES => {
                self.active = false;
                (self.on_progress)("iap2 rx=0xa102 stop-vehicle-status");
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    pub fn tick(&mut self, send: impl FnOnce(&Iap2Frame) -> Result<(), Iap2Error>) -> Result<(), Iap2Error> {
        if self.active
            && (self.nano_time)().saturating_sub(self.last_sent_nanos)
                >= Iap2VehicleStatus::UPDATE_INTERVAL_MILLIS * 1_000_000
        {
            self.send_now(send)?;
        }
        Ok(())
    }

    pub fn poll_timeout(&self, remaining_millis: u64) -> u64 {
        if self.active {
            remaining_millis.min(Iap2VehicleStatus::UPDATE_INTERVAL_MILLIS)
        } else {
            remaining_millis
        }
    }

    fn send_now(&mut self, send: impl FnOnce(&Iap2Frame) -> Result<(), Iap2Error>) -> Result<(), Iap2Error> {
        if let Some(status) = self.provider.as_ref().and_then(|provider| provider.snapshot()) {
            send(&Iap2VehicleStatus::update(&status)?)?;
            self.last_sent_nanos = (self.nano_time)();
            (self.on_progress)(&format!(
                "iap2 tx=0xa101 vehicle-status range={}km battery={:?}% warning={}",
                status.range_km, status.battery_percent, status.range_warning,
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::sync::atomic::{AtomicU64, Ordering};

    use cars_core::diag::no_diag;

    use super::*;
    use crate::CsmSession;
    use crate::body::reader::Iap2BodyReader;
    use crate::control::identification::Iap2IdentificationClient;
    use crate::testing::ScriptedSession;

    fn reading() -> VehicleStatusSnapshot {
        VehicleStatusSnapshot {
            range_km: 150,
            range_warning: false,
            battery_percent: 25.0,
            current_charge_wh: Some(25_100),
            max_charge_wh: Some(100_400),
            max_range_km: 600,
            charging: false,
        }
    }

    fn config(vehicle_status_enabled: bool) -> Iap2IdentificationConfig {
        Iap2IdentificationConfig {
            vehicle_status_enabled,
            ..Iap2IdentificationConfig::new("xcertplay", "xcertplay", "xcertplay", "xcertplay", "1.0.0", "1.0", 3)
        }
    }

    fn identification(config: &Iap2IdentificationConfig) -> Iap2BodyReader {
        Iap2BodyReader::of(&Iap2IdentificationClient::identification_information(config, &BTreeSet::new()).unwrap())
            .unwrap()
    }

    #[test]
    fn an_electric_vehicle_is_declared_only_with_a_battery_reading() {
        let enabled = config(true);
        assert!(!enabled.with_vehicle_status_from(None).vehicle_status_enabled);
        assert!(!enabled.with_vehicle_status_from(Some(&|| None)).vehicle_status_enabled);
        assert!(
            enabled
                .with_vehicle_status_from(Some(&|| Some(reading())))
                .vehicle_status_enabled
        );
        assert!(
            !config(false)
                .with_vehicle_status_from(Some(&|| Some(reading())))
                .vehicle_status_enabled
        );
    }

    #[test]
    fn without_a_reading_no_vehicle_components_or_messages_are_sent() {
        let body = identification(&config(true).with_vehicle_status_from(Some(&|| None)));
        assert!(!body.has(20));
        assert!(!body.has(21));
        assert!(
            !body
                .u16_list(6)
                .unwrap()
                .contains(&Iap2VehicleStatus::VEHICLE_STATUS_UPDATE)
        );
        assert!(
            !body
                .u16_list(7)
                .unwrap()
                .contains(&Iap2VehicleStatus::START_VEHICLE_STATUS_UPDATES)
        );
    }

    #[test]
    fn declares_the_chosen_charging_connectors() {
        for (charging_connectors, expected) in [
            (EvChargingConnectors::Ccs2Type2, [1, 4]),
            (EvChargingConnectors::GbT, [5, 6]),
            (EvChargingConnectors::Ccs1J1772, [0, 2]),
        ] {
            let config = Iap2IdentificationConfig {
                charging_connectors,
                ..config(true)
            };
            let vehicle = identification(&config).group(20).unwrap();
            let connectors: Vec<_> = vehicle
                .all(11)
                .into_iter()
                .map(|parameter| parameter.payload()[0])
                .collect();
            assert_eq!(connectors, expected);
        }
    }

    #[test]
    fn unknown_energy_omits_watt_hours_but_preserves_soc_range_and_charging() {
        let status = VehicleStatusSnapshot {
            battery_percent: 51.0,
            range_km: 36,
            current_charge_wh: None,
            max_charge_wh: None,
            charging: true,
            ..reading()
        };
        let frame = Iap2VehicleStatus::update(&status).unwrap();
        let body = Iap2BodyReader::of(&frame).unwrap();
        assert!((21..=23).all(|id| !body.has(id)));
        assert_eq!(body.u32(24).unwrap(), 51_000);
        assert_eq!(body.u16(11).unwrap(), 36);
        assert_eq!(body.u8(25).unwrap(), 1);
    }

    #[test]
    fn known_energy_still_uses_watt_hours() {
        let frame = Iap2VehicleStatus::update(&reading()).unwrap();
        let body = Iap2BodyReader::of(&frame).unwrap();
        assert_eq!(body.u32(21).unwrap(), 0);
        assert_eq!(body.u32(22).unwrap(), 25_100);
        assert_eq!(body.u32(23).unwrap(), 100_400);
        assert_eq!(body.u32(24).unwrap(), 25_000);
    }

    #[test]
    fn a_subscription_reports_immediately_then_every_thirty_seconds_until_stopped() {
        let millis = Arc::new(AtomicU64::new(0));
        let now = millis.clone();
        let clock: NanoClock = Arc::new(move || now.load(Ordering::Relaxed) * 1_000_000);
        let mut reporter = Iap2VehicleStatusReporter::with_clock(Some(Arc::new(|| Some(reading()))), no_diag(), clock);
        let session = ScriptedSession::new();
        let send = |frame: &Iap2Frame| session.send(frame, 1_000);
        reporter.tick(send).unwrap();
        assert!(session.sent().is_empty());
        let start = Iap2Frame::new(Iap2VehicleStatus::START_VEHICLE_STATUS_UPDATES, Vec::new()).unwrap();
        assert!(reporter.handle(&start, send).unwrap());
        assert_eq!(session.sent_ids(), [Iap2VehicleStatus::VEHICLE_STATUS_UPDATE]);
        assert_eq!(reporter.poll_timeout(60_000), 30_000);
        millis.store(29_999, Ordering::Relaxed);
        reporter.tick(send).unwrap();
        assert_eq!(session.sent().len(), 1);
        millis.store(30_000, Ordering::Relaxed);
        reporter.tick(send).unwrap();
        assert_eq!(session.sent_ids(), [Iap2VehicleStatus::VEHICLE_STATUS_UPDATE; 2]);
        let stop = Iap2Frame::new(Iap2VehicleStatus::STOP_VEHICLE_STATUS_UPDATES, Vec::new()).unwrap();
        assert!(reporter.handle(&stop, send).unwrap());
        assert_eq!(reporter.poll_timeout(60_000), 60_000);
        millis.store(60_000, Ordering::Relaxed);
        reporter.tick(send).unwrap();
        assert_eq!(session.sent().len(), 2);
    }
}
