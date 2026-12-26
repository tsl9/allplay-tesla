// SPDX-License-Identifier: GPL-3.0-only
// Derived from ChairPlay (io/github/numberonebot/chairplay/session/WirelessParts.kt).

use std::sync::Arc;

use cars_airplay::{AirPlayConfig, AirPlayIdentity, AirPlayMediaHandler, CarPlayMediaEngine, MediaSink};
use cars_core::net::{NetStack, OsNetStack, ScopedAddress};
use cars_core::{Closeable, Diag, DuplexStream};
use cars_iap2::{
    CsmSession, Iap2MfiAuthenticationClient, Iap2WirelessControlClient, Iap2WirelessControlResult, WirelessControlArgs,
};
use cars_mfi::MfiAuthenticator;
use cars_platform::bluetooth::duplex::to_duplex_stream;
use cars_platform::bluetooth::select::iphone_candidates;
use cars_platform::{Bluetooth, Mdns, PairingObserver, PcNetwork};
use parking_lot::Mutex;
use uuid::Uuid;

use crate::data::subscriptions::DataSubscriptions;
use crate::discovery::bonjour::DesktopBonjour;
use crate::network::desktop_network::DesktopNetwork;
use crate::{SessionConfig, SessionError, WirelessHotspotManager};

pub const IAP2_IPHONE_UUID: Uuid = Uuid::from_u128(0x0000_0000_deca_fade_deca_deaf_deca_cafe);

/// Iap2Session's own default for a send.
const SUBSCRIPTION_SEND_TIMEOUT_MILLIS: u64 = 5_000;

/// What a wireless bring-up takes from the machine; tests substitute fakes.
pub trait WirelessParts: Send + Sync {
    fn mfi(&self) -> Option<Arc<dyn MfiAuthenticator>>;
    /// The network this bring-up's reading of the settings (`now`) names.
    fn network(&self, now: &SessionConfig) -> Result<Box<dyn WirelessHotspotManager>, SessionError>;
    fn radio_address(&self) -> Result<String, SessionError>;
    fn media(&self, sink: Arc<dyn MediaSink>, microphone_enabled: bool) -> Arc<dyn AirPlayMediaHandler>;
    /// Returns the started advertisement.
    fn advertise(
        &self,
        config: &AirPlayConfig,
        identity: &AirPlayIdentity,
        addresses: &[ScopedAddress],
    ) -> Result<Box<dyn Closeable>, SessionError>;
    /// The iPhone this bring-up's reading of the settings (`now`) names, or else the paired one that answers.
    /// `on_pairing` hears what a Bluetooth pairing on the way asks of the user.
    fn connect_iphone(
        &self,
        now: &SessionConfig,
        on_pairing: PairingObserver,
    ) -> Result<Arc<dyn DuplexStream>, SessionError>;
    fn control(
        &self,
        session: Arc<dyn CsmSession>,
        args: WirelessControlArgs,
    ) -> Result<Iap2WirelessControlResult, SessionError>;
}

/// The address of the iPhone that last answered, kept across bring-ups so a reconnect calls it first.
pub type LastIphone = Arc<Mutex<Option<String>>>;

/// The iAP2 stream to the iPhone over RFCOMM: the paired device at `configured_address`, or else the first paired
/// phone to answer, a connected one or `last` first. Closing the stream closes the link.
pub fn open_iphone_link(
    bluetooth: &dyn Bluetooth,
    configured_address: Option<&str>,
    last: &LastIphone,
    log: &Diag,
    on_pairing: &PairingObserver,
) -> Result<Arc<dyn DuplexStream>, SessionError> {
    let mut candidates = iphone_candidates(&bluetooth.paired_devices()?, configured_address)
        .map_err(|error| SessionError::InvalidArgument(error.to_string()))?;
    if let Some(last) = last.lock().as_deref() {
        candidates.sort_by_key(|device| (!device.connected, !device.address.eq_ignore_ascii_case(last)));
    }
    let mut failures = Vec::new();
    for iphone in &candidates {
        log(&format!("RFCOMM connecting to {} {}", iphone.name, iphone.address));
        match bluetooth.connect_rfcomm(&iphone.address, IAP2_IPHONE_UUID, on_pairing.clone()) {
            Ok(link) => {
                *last.lock() = Some(iphone.address.clone());
                return Ok(to_duplex_stream(link, log.clone())?);
            }
            Err(error) if candidates.len() == 1 => return Err(error.into()),
            Err(error) => {
                log(&format!("RFCOMM to {} {} failed: {error}", iphone.name, iphone.address));
                failures.push((format!("{} {}: {error}", iphone.name, iphone.address), error.kind()));
            }
        }
    }
    let kind = failures.last().map_or(std::io::ErrorKind::NotFound, |(_, kind)| *kind);
    let tried: Vec<String> = failures.into_iter().map(|(failure, _)| failure).collect();
    Err(SessionError::Io(std::io::Error::new(
        kind,
        format!(
            "None of the paired phones answered over Bluetooth ({}); bring the iPhone near, or set bluetooth.iphone_address to its address",
            tried.join("; ")
        ),
    )))
}

/// The parts of this PC: its MFi authenticator, network, Bluetooth radio, Bonjour, and the iPhone paired with it.
pub struct DesktopParts {
    channel: u8,
    mfi: Option<Arc<dyn MfiAuthenticator>>,
    bluetooth: Arc<dyn Bluetooth>,
    mdns: Arc<dyn Mdns>,
    pc_network: Arc<dyn PcNetwork>,
    net: Arc<dyn NetStack>,
    last_iphone: LastIphone,
    log: Diag,
}

impl DesktopParts {
    pub fn with_wifi_channel(mut self, channel: u8) -> Self {
        self.channel = channel;
        self
    }

    /// The platform's Bluetooth, mDNS and network interfaces, with the MFi authenticator the app loaded. Loading it
    /// belongs in the bring-up's `new_parts`, so missing MFi files fail the bring-up before it calls the iPhone.
    pub fn new(mfi: Arc<dyn MfiAuthenticator>, last_iphone: LastIphone, log: Diag) -> Result<Self, SessionError> {
        Ok(Self::with_platform(
            Some(mfi),
            cars_platform::bluetooth()?,
            cars_platform::mdns()?,
            cars_platform::pc_network(),
            OsNetStack::shared(),
            last_iphone,
            log,
        ))
    }

    pub fn with_platform(
        mfi: Option<Arc<dyn MfiAuthenticator>>,
        bluetooth: Arc<dyn Bluetooth>,
        mdns: Arc<dyn Mdns>,
        pc_network: Arc<dyn PcNetwork>,
        net: Arc<dyn NetStack>,
        last_iphone: LastIphone,
        log: Diag,
    ) -> Self {
        Self {
            channel: 0,
            mfi,
            bluetooth,
            mdns,
            pc_network,
            net,
            last_iphone,
            log,
        }
    }
}

impl WirelessParts for DesktopParts {
    fn mfi(&self) -> Option<Arc<dyn MfiAuthenticator>> {
        self.mfi.clone()
    }

    /// Read for each bring-up, so a network changed in the settings applies with the next connection.
    fn network(&self, now: &SessionConfig) -> Result<Box<dyn WirelessHotspotManager>, SessionError> {
        let wifi = now.wifi.clone().ok_or_else(|| {
            SessionError::Network("no Wi-Fi network is set: enter it on the start screen (wifi.ssid)".to_owned())
        })?;
        let mut network = DesktopNetwork::new(wifi, self.pc_network.clone());
        network.channel = self.channel;
        Ok(Box::new(network))
    }

    fn radio_address(&self) -> Result<String, SessionError> {
        Ok(self.bluetooth.radio_address()?)
    }

    fn media(&self, sink: Arc<dyn MediaSink>, microphone_enabled: bool) -> Arc<dyn AirPlayMediaHandler> {
        CarPlayMediaEngine::new(sink, microphone_enabled)
    }

    /// DesktopBonjour leaves earlier instances registered when a later address fails.
    fn advertise(
        &self,
        config: &AirPlayConfig,
        identity: &AirPlayIdentity,
        addresses: &[ScopedAddress],
    ) -> Result<Box<dyn Closeable>, SessionError> {
        let bonjour = DesktopBonjour::new(
            config.clone(),
            identity.clone(),
            addresses.to_vec(),
            self.log.clone(),
            self.mdns.clone(),
            self.net.clone(),
        );
        if let Err(error) = bonjour.start() {
            bonjour.close();
            return Err(error.into());
        }
        Ok(Box::new(bonjour))
    }

    fn connect_iphone(
        &self,
        now: &SessionConfig,
        on_pairing: PairingObserver,
    ) -> Result<Arc<dyn DuplexStream>, SessionError> {
        open_iphone_link(
            self.bluetooth.as_ref(),
            now.iphone_bluetooth_address.as_deref(),
            &self.last_iphone,
            &self.log,
            &on_pairing,
        )
    }

    fn control(
        &self,
        session: Arc<dyn CsmSession>,
        args: WirelessControlArgs,
    ) -> Result<Iap2WirelessControlResult, SessionError> {
        let mfi = self
            .mfi
            .clone()
            .ok_or_else(|| SessionError::IllegalState("MFi authenticator is not available".to_owned()))?;
        let on_ready = args.on_ready.clone();
        let sender = session.clone();
        let log = self.log.clone();
        let args = WirelessControlArgs {
            // Upstream's subscriptions have just gone out on this link; ours ask for more of the same.
            on_ready: Arc::new(move || {
                on_ready();
                DataSubscriptions::send(
                    |frame| sender.send(frame, SUBSCRIPTION_SEND_TIMEOUT_MILLIS),
                    |message| log(message),
                );
            }),
            on_progress: self.log.clone(),
            ..args
        };
        Ok(Iap2WirelessControlClient::new(session, Iap2MfiAuthenticationClient::new(mfi)).run(args)?)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::net::Ipv4Addr;

    use cars_airplay::PairingStore;
    use cars_platform::{MdnsEvent, MdnsService, NicSnapshot, PairedDevice, PairingPrompt, RfcommLink};
    use parking_lot::{Condvar, Mutex};

    use super::*;
    use crate::ScreenSpec;
    use crate::phone::{Dock, Insets, TouchMode};

    #[derive(Default)]
    struct FakeRfcommLink {
        output: Mutex<Vec<u8>>,
        input: Mutex<(VecDeque<u8>, bool)>,
        arrived: Condvar,
        closes: Mutex<usize>,
    }

    impl FakeRfcommLink {
        fn receive(&self, data: &[u8]) {
            self.input.lock().0.extend(data);
            self.arrived.notify_all();
        }
    }

    struct LinkHandle(Arc<FakeRfcommLink>);

    impl RfcommLink for LinkHandle {
        fn read(&self, buf: &mut [u8]) -> std::io::Result<usize> {
            let link = &self.0;
            let mut input = link.input.lock();
            loop {
                if !input.0.is_empty() {
                    let count = buf.len().min(input.0.len());
                    for byte in buf.iter_mut().take(count) {
                        *byte = input.0.pop_front().unwrap_or_default();
                    }
                    return Ok(count);
                }
                if input.1 {
                    return Ok(0);
                }
                link.arrived.wait(&mut input);
            }
        }

        fn write_all(&self, data: &[u8]) -> std::io::Result<()> {
            self.0.output.lock().extend_from_slice(data);
            Ok(())
        }

        fn close(&self) {
            *self.0.closes.lock() += 1;
            self.0.input.lock().1 = true;
            self.0.arrived.notify_all();
        }
    }

    struct FakeBluetooth {
        paired: Vec<PairedDevice>,
        radio: String,
        link: Arc<FakeRfcommLink>,
        connected: Mutex<Vec<(String, Uuid)>>,
        out_of_range: Vec<String>,
        prompts: Vec<PairingPrompt>,
    }

    impl Bluetooth for FakeBluetooth {
        fn radio_address(&self) -> std::io::Result<String> {
            Ok(self.radio.clone())
        }

        fn paired_devices(&self) -> std::io::Result<Vec<PairedDevice>> {
            Ok(self.paired.clone())
        }

        fn connect_rfcomm(
            &self,
            address: &str,
            service: Uuid,
            on_pairing: PairingObserver,
        ) -> std::io::Result<Box<dyn RfcommLink>> {
            self.connected.lock().push((address.to_owned(), service));
            for prompt in &self.prompts {
                on_pairing(*prompt);
            }
            if self.out_of_range.iter().any(|away| away == address) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!("baseband connection to {address} timed out"),
                ));
            }
            Ok(Box::new(LinkHandle(self.link.clone())))
        }
    }

    struct NoMdns;
    impl Mdns for NoMdns {
        fn advertise(&self, _service: &MdnsService) -> std::io::Result<Box<dyn Closeable>> {
            Err(std::io::Error::other("no mDNS"))
        }

        fn browse(
            &self,
            _service_type: &str,
            _on_event: Arc<dyn Fn(MdnsEvent) + Send + Sync>,
        ) -> std::io::Result<Box<dyn Closeable>> {
            Err(std::io::Error::other("no mDNS"))
        }
    }

    struct NoNics;
    impl PcNetwork for NoNics {
        fn interfaces(&self) -> std::io::Result<Vec<NicSnapshot>> {
            Ok(Vec::new())
        }
    }

    fn device(name: &str, address: &str, class_of_device: u32) -> PairedDevice {
        PairedDevice {
            name: name.to_owned(),
            address: address.to_owned(),
            class_of_device,
            connected: false,
        }
    }

    fn bluetooth() -> FakeBluetooth {
        FakeBluetooth {
            paired: vec![
                device("AirPods", "AA:BB:CC:DD:EE:02", 0x240418),
                device("iPhone", "AA:BB:CC:DD:EE:01", 0x7A020C),
            ],
            radio: "02:00:00:00:00:01".to_owned(),
            link: Arc::new(FakeRfcommLink::default()),
            connected: Mutex::new(Vec::new()),
            out_of_range: Vec::new(),
            prompts: Vec::new(),
        }
    }

    fn no_prompts() -> PairingObserver {
        Arc::new(|_| {})
    }

    fn config() -> SessionConfig {
        SessionConfig {
            device_name: "cars".to_owned(),
            car_label: "cars".to_owned(),
            car_icons: Vec::new(),
            screen: ScreenSpec {
                width: 1280,
                height: 720,
                fps: 60,
                physical_mm: (0, 0),
                safe: Insets::default(),
                rounded_corners: false,
                dock: Dock::Auto,
                touch: TouchMode::Swipe,
                draw_outside_safe: false,
            },
            cluster: None,
            identity: AirPlayIdentity {
                private_key: [0; 32],
                public_key: [0; 32],
                pairing_id: "test".to_owned(),
            },
            pairings: Arc::new(PairingStore::new(None)),
            wifi: None,
            iphone_bluetooth_address: None,
            hevc: false,
            microphone: true,
            buffered_music: false,
            speech_without_8_and_16_khz: false,
            right_hand_drive: false,
            join_timeout_millis: 30_000,
        }
    }

    #[test]
    fn the_iphone_link_opens_the_iap2_service_on_the_paired_phone() {
        let bluetooth = bluetooth();
        open_iphone_link(
            &bluetooth,
            None,
            &LastIphone::default(),
            &cars_core::no_diag(),
            &no_prompts(),
        )
        .unwrap()
        .close();
        assert_eq!(
            *bluetooth.connected.lock(),
            vec![("AA:BB:CC:DD:EE:01".to_owned(), IAP2_IPHONE_UUID)]
        );
    }

    #[test]
    fn a_configured_address_picks_that_device() {
        let bluetooth = bluetooth();
        open_iphone_link(
            &bluetooth,
            Some("aa:bb:cc:dd:ee:02"),
            &LastIphone::default(),
            &cars_core::no_diag(),
            &no_prompts(),
        )
        .unwrap()
        .close();
        assert_eq!(
            *bluetooth.connected.lock(),
            vec![("AA:BB:CC:DD:EE:02".to_owned(), IAP2_IPHONE_UUID)]
        );
    }

    fn two_iphones_of_one_name(out_of_range: &[&str]) -> FakeBluetooth {
        FakeBluetooth {
            paired: vec![
                device("Jane's iPhone", "AA:BB:CC:DD:EE:02", 0),
                device("AirPods", "AA:BB:CC:DD:EE:02", 0x240418),
                device("Jane's iPhone", "AA:BB:CC:DD:EE:01", 0),
            ],
            out_of_range: out_of_range.iter().map(|address| (*address).to_owned()).collect(),
            ..bluetooth()
        }
    }

    fn called(bluetooth: &FakeBluetooth) -> Vec<String> {
        bluetooth
            .connected
            .lock()
            .drain(..)
            .map(|(address, _)| address)
            .collect()
    }

    #[test]
    fn with_several_paired_iphones_the_one_in_range_is_called_and_remembered() {
        let bluetooth = two_iphones_of_one_name(&["AA:BB:CC:DD:EE:02"]);
        let last = LastIphone::default();
        open_iphone_link(&bluetooth, None, &last, &cars_core::no_diag(), &no_prompts())
            .unwrap()
            .close();
        assert_eq!(called(&bluetooth), ["AA:BB:CC:DD:EE:02", "AA:BB:CC:DD:EE:01"]);
        assert_eq!(last.lock().as_deref(), Some("AA:BB:CC:DD:EE:01"));

        open_iphone_link(&bluetooth, None, &last, &cars_core::no_diag(), &no_prompts())
            .unwrap()
            .close();
        assert_eq!(called(&bluetooth), ["AA:BB:CC:DD:EE:01"]);
    }

    #[test]
    fn when_no_paired_iphone_answers_the_error_lists_them_and_names_the_setting() {
        let bluetooth = two_iphones_of_one_name(&["AA:BB:CC:DD:EE:02", "AA:BB:CC:DD:EE:01"]);
        let error = open_iphone_link(
            &bluetooth,
            None,
            &LastIphone::default(),
            &cars_core::no_diag(),
            &no_prompts(),
        )
        .err()
        .unwrap();
        assert_eq!(
            error.to_string(),
            "None of the paired phones answered over Bluetooth (Jane's iPhone AA:BB:CC:DD:EE:02: baseband connection \
             to AA:BB:CC:DD:EE:02 timed out; Jane's iPhone AA:BB:CC:DD:EE:01: baseband connection to AA:BB:CC:DD:EE:01 \
             timed out); bring the iPhone near, or set bluetooth.iphone_address to its address"
        );
    }

    #[test]
    fn the_iphone_called_is_the_one_this_bring_ups_reading_of_the_settings_names() {
        let parts = DesktopParts::with_platform(
            None,
            Arc::new(two_iphones_of_one_name(&[])),
            Arc::new(NoMdns),
            Arc::new(NoNics),
            OsNetStack::shared(),
            LastIphone::default(),
            cars_core::no_diag(),
        );
        let mut now = config();
        now.iphone_bluetooth_address = Some("aa:bb:cc:dd:ee:01".to_owned());
        parts.connect_iphone(&now, no_prompts()).unwrap().close();
        assert_eq!(parts.last_iphone.lock().as_deref(), Some("AA:BB:CC:DD:EE:01"));
    }

    #[test]
    fn a_pairing_on_the_way_to_the_iphone_reaches_the_bring_up() {
        let parts = DesktopParts::with_platform(
            None,
            Arc::new(FakeBluetooth {
                prompts: vec![PairingPrompt::ConfirmCode(892_734)],
                ..bluetooth()
            }),
            Arc::new(NoMdns),
            Arc::new(NoNics),
            OsNetStack::shared(),
            LastIphone::default(),
            cars_core::no_diag(),
        );
        let heard = Arc::new(Mutex::new(Vec::new()));
        let recorder = heard.clone();
        parts
            .connect_iphone(&config(), Arc::new(move |prompt| recorder.lock().push(prompt)))
            .unwrap()
            .close();
        assert_eq!(*heard.lock(), [PairingPrompt::ConfirmCode(892_734)]);
    }

    #[test]
    fn the_iphone_stream_carries_the_links_bytes_and_closes_it() {
        let bluetooth = bluetooth();
        let link = bluetooth.link.clone();
        let stream = open_iphone_link(
            &bluetooth,
            None,
            &LastIphone::default(),
            &cars_core::no_diag(),
            &no_prompts(),
        )
        .unwrap();
        stream.send(&[1, 2, 3]).unwrap();
        assert_eq!(*link.output.lock(), vec![1, 2, 3]);
        link.receive(&[4, 5]);
        assert_eq!(stream.recv(16, 5_000).unwrap(), Some(vec![4, 5]));
        stream.close();
        stream.close();
        assert_eq!(*link.closes.lock(), 1);
    }

    #[test]
    fn the_radio_address_is_the_platforms() {
        let mut bluetooth = bluetooth();
        bluetooth.radio = "11:22:33:44:55:66".to_owned();
        let parts = DesktopParts::with_platform(
            None,
            Arc::new(bluetooth),
            Arc::new(NoMdns),
            Arc::new(NoNics),
            OsNetStack::shared(),
            LastIphone::default(),
            cars_core::no_diag(),
        );
        assert_eq!(parts.radio_address().unwrap(), "11:22:33:44:55:66");
    }

    #[test]
    fn a_bring_up_without_a_wi_fi_network_says_how_to_set_one() {
        let parts = DesktopParts::with_platform(
            None,
            Arc::new(bluetooth()),
            Arc::new(NoMdns),
            Arc::new(NoNics),
            OsNetStack::shared(),
            LastIphone::default(),
            cars_core::no_diag(),
        );
        let error = parts.network(&config()).err().unwrap();
        assert_eq!(
            error.to_string(),
            "no Wi-Fi network is set: enter it on the start screen (wifi.ssid)"
        );
        let advertised = parts.advertise(
            &AirPlayConfig::new(
                "cars",
                "02:00:00:00:00:01",
                "02:00:00:00:00:01",
                "950.7.1",
                cars_airplay::AirPlayDisplayConfig::new(1280, 720),
            ),
            &config().identity,
            &[ScopedAddress::unscoped(std::net::IpAddr::V4(Ipv4Addr::LOCALHOST))],
        );
        assert!(advertised.is_err());
    }
}
