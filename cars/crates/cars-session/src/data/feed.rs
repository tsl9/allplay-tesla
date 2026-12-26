// SPDX-License-Identifier: GPL-3.0-only
// Derived from ChairPlay (io/github/numberonebot/chairplay/carplay/CarPlayDataFeed.kt, io/github/numberonebot/chairplay/carplay/CarPlayDataLog.kt).

use std::sync::Arc;

use cars_iap2::{Iap2ArtworkTransfer, Iap2Frame};

use super::bus::PhoneDataBus;
use super::decoder::Iap2DataDecoder;
use super::messages::CarPlayDataMessages;

/// The iAP2 link a data frame arrived on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DataLink {
    Bluetooth,
    Wifi,
    Usb,
}

impl DataLink {
    pub fn label(self) -> &'static str {
        match self {
            Self::Bluetooth => "bluetooth",
            Self::Wifi => "wifi",
            Self::Usb => "usb",
        }
    }
}

/// What a bring-up hands over from its iAP2 links besides the bring-up itself.
pub trait PhoneDataTap: Send + Sync {
    /// A frame the control loop did not handle itself, on that link's control thread.
    fn on_frame(&self, link: DataLink, frame: &Iap2Frame) {
        let _ = (link, frame);
    }

    /// A completed artwork file transfer; empty bytes clear the artwork.
    fn on_artwork(&self, link: DataLink, transfer: &Iap2ArtworkTransfer) {
        let _ = (link, transfer);
    }

    /// The bring-up that delivered the data is over: its session ended or failed.
    fn on_session_ended(&self) {}
}

/// The tap that ignores everything.
pub struct NoPhoneDataTap;

impl PhoneDataTap for NoPhoneDataTap {}

/// Where `CarPlayDataFeed` writes the raw data with log.carplay.data on; the log itself is not ported here.
pub trait CarPlayDataLog: Send + Sync {
    fn frame(&self, link: DataLink, frame: &Iap2Frame);
    fn artwork(&self, link: DataLink, transfer: &Iap2ArtworkTransfer);
    fn close(&self);
}

/// The data bus and, with log.carplay.data, the data log, fed by the iAP2 links of every CarPlay session.
pub struct CarPlayDataFeed {
    log: Option<Arc<dyn CarPlayDataLog>>,
    pub bus: Arc<PhoneDataBus>,
    decoder: Iap2DataDecoder,
}

impl CarPlayDataFeed {
    pub fn new(log: Option<Arc<dyn CarPlayDataLog>>) -> Self {
        Self::with_bus(log, Arc::new(PhoneDataBus::new()))
    }

    pub fn with_bus(log: Option<Arc<dyn CarPlayDataLog>>, bus: Arc<PhoneDataBus>) -> Self {
        let decoder = Iap2DataDecoder::new(Arc::clone(&bus));
        Self { log, bus, decoder }
    }

    pub fn close(&self) {
        if let Some(log) = &self.log {
            log.close();
        }
    }
}

impl PhoneDataTap for CarPlayDataFeed {
    fn on_frame(&self, link: DataLink, frame: &Iap2Frame) {
        if !CarPlayDataMessages::is_data(frame.message_id()) {
            return;
        }
        if let Some(log) = &self.log {
            log.frame(link, frame);
        }
        self.decoder.accept(frame);
    }

    fn on_artwork(&self, link: DataLink, transfer: &Iap2ArtworkTransfer) {
        if let Some(log) = &self.log {
            log.artwork(link, transfer);
        }
        self.decoder.accept_artwork(transfer);
    }

    fn on_session_ended(&self) {
        self.decoder.clear();
    }
}

#[cfg(test)]
mod tests {
    use cars_iap2::message::messages::Iap2Messages;
    use parking_lot::Mutex;

    use super::*;
    use crate::data::types::{Artwork, PhoneDataSnapshot};

    #[derive(Default)]
    struct RecordingLog {
        lines: Mutex<Vec<String>>,
    }

    impl CarPlayDataLog for RecordingLog {
        fn frame(&self, link: DataLink, frame: &Iap2Frame) {
            self.lines.lock().push(format!(
                "{} {}",
                link.label(),
                CarPlayDataMessages::name(frame.message_id())
            ));
        }

        fn artwork(&self, link: DataLink, _transfer: &Iap2ArtworkTransfer) {
            self.lines.lock().push(format!("{} NowPlayingArtwork", link.label()));
        }

        fn close(&self) {
            self.lines.lock().push("closed".to_string());
        }
    }

    fn power() -> Iap2Frame {
        Iap2Messages::build_raw(0xae01, |body| {
            body.u16(6, 0xffff);
        })
        .unwrap()
    }

    #[test]
    fn frames_and_artwork_reach_the_bus_and_the_log() {
        let log = Arc::new(RecordingLog::default());
        let data = CarPlayDataFeed::new(Some(Arc::clone(&log) as Arc<dyn CarPlayDataLog>));

        data.on_frame(DataLink::Wifi, &power());
        data.on_artwork(DataLink::Wifi, &Iap2ArtworkTransfer { id: 3, bytes: vec![9] });
        data.close();

        assert_eq!(Some(100), data.bus.snapshot().power.unwrap().battery_percent());
        assert_eq!(Some(Artwork::new(3, &[9])), data.bus.snapshot().artwork);
        assert_eq!(
            vec!["wifi PowerUpdate", "wifi NowPlayingArtwork", "closed"],
            *log.lines.lock()
        );
    }

    #[test]
    fn without_a_log_the_bus_still_hears_everything_and_the_end_of_a_session_clears_it() {
        let data = CarPlayDataFeed::new(None);

        data.on_frame(DataLink::Bluetooth, &power());
        assert_eq!(Some(0xffff), data.bus.snapshot().power.unwrap().charge_level);

        data.on_session_ended();
        assert_eq!(PhoneDataSnapshot::default(), data.bus.snapshot());
    }

    #[test]
    fn frames_that_are_not_data_are_ignored() {
        let log = Arc::new(RecordingLog::default());
        let data = CarPlayDataFeed::new(Some(Arc::clone(&log) as Arc<dyn CarPlayDataLog>));
        let identification = Iap2Messages::build_raw(0x1d01, |body| {
            body.string(0, "secret");
        })
        .unwrap();

        data.on_frame(DataLink::Wifi, &identification);

        assert!(log.lines.lock().is_empty());
        assert_eq!(PhoneDataSnapshot::default(), data.bus.snapshot());
    }
}
