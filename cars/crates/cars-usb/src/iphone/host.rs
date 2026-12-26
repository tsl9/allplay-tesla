// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/transport/IphoneUsbHost.kt, com/shilapi/xcertplay/orchestration/CarPlayController.kt).

use std::cell::RefCell;
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use cars_core::Diag;
use cars_core::time::{deadline_after_millis, nano_time, remaining_millis};

use crate::{UsbConfigurationDesc, UsbDeviceHandle, UsbDeviceInfo, UsbError, UsbHost, UsbInterfaceHandle, UsbPipe};

use super::configuration::{IphoneCarPlayConfiguration, TAG, UsbConfigurationSelection};
use super::configuration_action::{WiredConfigurationAction, WiredSessionMemory};
use super::pipe::{IphoneUsbPipe, describe_usb_endpoint};

/// An iPhone switched to its CarPlay configuration, with the USBMUX bulk pipe open.
pub struct IphoneCarPlayDevice {
    /// The enumeration this device was opened on (`UsbDeviceInfo::key`).
    pub key: String,
    pub device: Arc<dyn UsbDeviceHandle>,
    pub configuration: UsbConfigurationDesc,
    pub pipe: Arc<dyn UsbPipe>,
    pub serial: Option<String>,
}

pub const APPLE_VENDOR_ID: u16 = 0x05ac;

const USB_VENDOR_DEVICE_IN: u8 = 0xc0;
const GET_USB_MODE_REQUEST: u8 = 0x45;
const USB_MODE_RESPONSE_LENGTH: usize = 4;
const CARPLAY_CONFIGURATION_REQUEST: u8 = 0x52;
const CARPLAY_CONFIGURATION_INDEX: u16 = 0x0004;
const VENDOR_RESPONSE_LENGTH: usize = 1;
const CONTROL_TRANSFER_TIMEOUT_MILLIS: u64 = 1_000;

pub const MAXIMUM_REENUMERATION_ATTEMPTS: u32 = 2;
pub const REENUMERATION_WAIT_MILLIS: u64 = 10_000;
pub const DEVICE_POLL_INTERVAL_MILLIS: u64 = 100;

const USB_CLASS_HUB: u8 = 0x09;

/// The limits [`IphoneUsbHost::open_carplay_within`] waits under, one per phase.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CarPlayOpenTimeouts {
    /// For an iPhone to be listed at all.
    pub appear_millis: u64,
    /// For each CarPlay mode request to bring the iPhone back, counted from that request, so an
    /// iPhone plugged in late still gets the whole budget.
    pub reenumeration_millis: u64,
}

impl CarPlayOpenTimeouts {
    pub fn uniform(timeout_millis: u64) -> Self {
        Self {
            appear_millis: timeout_millis,
            reenumeration_millis: timeout_millis,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct UsbDeviceId {
    pub vendor_id: u16,
    pub product_id: u16,
}

/// Exact Apple USB identities allowed by the deployment configuration.
#[derive(Clone, Debug)]
pub struct IphoneUsbMatcher {
    allowed_devices: Option<HashSet<UsbDeviceId>>,
}

impl IphoneUsbMatcher {
    pub fn new(allowed_devices: impl IntoIterator<Item = UsbDeviceId>) -> Result<Self, UsbError> {
        let allowed: HashSet<UsbDeviceId> = allowed_devices.into_iter().collect();
        if allowed.is_empty() {
            return Err(UsbError::InvalidArgument(
                "At least one iPhone USB identity is required when not using Apple-vendor discovery".to_string(),
            ));
        }
        if allowed.iter().any(|it| it.vendor_id != APPLE_VENDOR_ID) {
            return Err(UsbError::InvalidArgument(format!(
                "iPhone USB identities must use Apple vendor ID 0x{APPLE_VENDOR_ID:x}"
            )));
        }
        Ok(Self {
            allowed_devices: Some(allowed),
        })
    }

    /// Discovers every Apple device, matching only the vendor ID.
    pub fn apple_vendor() -> Self {
        Self { allowed_devices: None }
    }

    pub fn matches(&self, vendor_id: u16, product_id: u16) -> bool {
        match &self.allowed_devices {
            None => vendor_id == APPLE_VENDOR_ID,
            Some(allowed) => allowed.contains(&UsbDeviceId { vendor_id, product_id }),
        }
    }
}

/// Device-side bring-up of a wired iPhone over a `UsbHost`.
///
/// The Apple vendor request 0x52 (value 0, index 4) asks the iPhone for its CarPlay mode, after
/// which it re-enumerates with the CarPlay configuration (USBMUX, CDC NCM and Apple Ethernet).
pub struct IphoneUsbHost {
    host: Arc<dyn UsbHost>,
    matcher: IphoneUsbMatcher,
    session_memory: Arc<WiredSessionMemory>,
    on_diagnostic: Diag,
    reenumeration_wait_millis: u64,
}

impl IphoneUsbHost {
    pub fn new(host: Arc<dyn UsbHost>, matcher: IphoneUsbMatcher, on_diagnostic: Diag) -> Self {
        Self {
            host,
            matcher,
            session_memory: Arc::new(WiredSessionMemory::new()),
            on_diagnostic,
            reenumeration_wait_millis: REENUMERATION_WAIT_MILLIS,
        }
    }

    pub fn with_session_memory(mut self, session_memory: Arc<WiredSessionMemory>) -> Self {
        self.session_memory = session_memory;
        self
    }

    /// Record `started(device.key)` here once a wired CarPlay session is up on a device.
    pub fn session_memory(&self) -> &Arc<WiredSessionMemory> {
        &self.session_memory
    }

    pub fn discover(&self) -> Result<Vec<UsbDeviceInfo>, UsbError> {
        Ok(self
            .host
            .devices()?
            .into_iter()
            .filter(|it| self.matcher.matches(it.vendor_id, it.product_id))
            .collect())
    }

    /// Every USB device the host lists, as `vid:pid key`, sorted. When no iPhone is listed, this
    /// shows whether the host sees anything on its ports at all.
    pub fn listed_devices(&self) -> Result<Vec<String>, UsbError> {
        let mut listed: Vec<String> = self
            .host
            .devices()?
            .iter()
            .map(|it| format!("{:04x}:{:04x} {}", it.vendor_id, it.product_id, it.key))
            .collect();
        listed.sort();
        Ok(listed)
    }

    /// Finds an attached iPhone, switches it to its CarPlay configuration (requesting CarPlay mode
    /// and waiting for re-enumeration when needed) and claims the USBMUX interface.
    pub fn open_carplay(&self, timeout_millis: u64) -> Result<IphoneCarPlayDevice, UsbError> {
        self.open_carplay_within(CarPlayOpenTimeouts::uniform(timeout_millis), &|| false)
    }

    /// [`Self::open_carplay`] with a limit per phase and a way out: `is_cancelled` is polled while
    /// waiting for the iPhone (at least every [`DEVICE_POLL_INTERVAL_MILLIS`]) and between USB
    /// operations. A control transfer or claim already under way finishes first; the backends
    /// cannot abort one. A cancelled open returns [`UsbError::Cancelled`] with every handle closed.
    pub fn open_carplay_within(
        &self,
        timeouts: CarPlayOpenTimeouts,
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<IphoneCarPlayDevice, UsbError> {
        let mut info = self.wait_for_iphone(timeouts.appear_millis, is_cancelled)?;
        let mut reenumeration_attempts: u32 = 0;
        loop {
            check_cancelled(is_cancelled)?;
            let handle = self.host.open(&info)?;
            let configurations = match handle.configurations() {
                Ok(configurations) => configurations,
                Err(error) => {
                    handle.close();
                    return Err(error);
                }
            };
            let configuration = IphoneCarPlayConfiguration::find(&configurations).cloned();
            let car_play_mode = configuration
                .as_ref()
                .is_some_and(IphoneCarPlayConfiguration::is_car_play_mode);
            let session_already_started = self.session_memory.started_on(&info.key);
            let action = WiredConfigurationAction::choose(
                configuration.is_some(),
                car_play_mode,
                reenumeration_attempts,
                MAXIMUM_REENUMERATION_ATTEMPTS,
                session_already_started,
            );
            self.diagnostic(&format!(
                "USB configuration ready={} configurationId={} reenumerationAttempts={} {}action={}",
                configuration.is_some(),
                configuration
                    .as_ref()
                    .map_or("none".to_string(), |it| it.value.to_string()),
                reenumeration_attempts,
                if session_already_started && car_play_mode {
                    "previousSessionOnThisEnumeration=true "
                } else {
                    ""
                },
                action.diagnostic(),
            ));
            if let Err(error) = check_cancelled(is_cancelled) {
                handle.close();
                return Err(error);
            }
            match (action, configuration) {
                (WiredConfigurationAction::Use | WiredConfigurationAction::UseWithoutAppleEthernet, Some(chosen)) => {
                    return self.open_iap2_usb_session(&info, handle, &configurations, chosen);
                }
                (WiredConfigurationAction::RequestTransition, configuration) => {
                    let fallback = WiredConfigurationAction::fallback_after_rejection(
                        configuration.is_some(),
                        car_play_mode,
                        session_already_started,
                    );
                    reenumeration_attempts += 1;
                    self.diagnostic(&format!("USB transition requested count={reenumeration_attempts}"));
                    let requested_at = nano_time();
                    match self.request_car_play_reenumeration(handle.as_ref(), &configurations) {
                        Ok(()) => {
                            handle.close();
                            info = self.wait_for_reenumeration(
                                &info,
                                requested_at,
                                reenumeration_attempts,
                                timeouts.reenumeration_millis,
                                is_cancelled,
                            )?;
                        }
                        Err(error) => match configuration {
                            Some(chosen) if fallback => {
                                self.diagnostic(&format!(
                                    "USB transition rejected; using the configuration the iPhone offers error={error}"
                                ));
                                return self.open_iap2_usb_session(&info, handle, &configurations, chosen);
                            }
                            _ => {
                                handle.close();
                                return Err(error);
                            }
                        },
                    }
                }
                _ => {
                    handle.close();
                    return Err(UsbError::Protocol(
                        "iPhone did not expose a complete CarPlay USB configuration".to_string(),
                    ));
                }
            }
        }
    }

    fn diagnostic(&self, message: &str) {
        (self.on_diagnostic)(message);
    }

    fn wait_for_iphone(&self, timeout_millis: u64, is_cancelled: &dyn Fn() -> bool) -> Result<UsbDeviceInfo, UsbError> {
        let deadline = deadline_after_millis(timeout_millis);
        loop {
            check_cancelled(is_cancelled)?;
            if let Some(found) = self.discover()?.into_iter().next() {
                return Ok(found);
            }
            if remaining_millis(deadline) == 0 {
                return Err(UsbError::TimedOut(format!(
                    "No iPhone appeared within {timeout_millis} ms"
                )));
            }
            sleep_until_next_poll(deadline);
        }
    }

    /// Waits for the iPhone with the same serial to come back under a new enumeration. An iPhone
    /// that ignores the request never re-enumerates: once it is still listed after
    /// `reenumeration_wait_millis`, it is looked at again, which uses the mode it already offers.
    fn wait_for_reenumeration(
        &self,
        previous: &UsbDeviceInfo,
        requested_at: u64,
        attempt: u32,
        timeout_millis: u64,
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<UsbDeviceInfo, UsbError> {
        let unanswered_after = requested_at.saturating_add(self.reenumeration_wait_millis.saturating_mul(1_000_000));
        let deadline = requested_at.saturating_add(timeout_millis.saturating_mul(1_000_000));
        loop {
            check_cancelled(is_cancelled)?;
            let devices = self.discover()?;
            if let Some(found) = devices
                .iter()
                .find(|it| it.serial == previous.serial && it.key != previous.key)
            {
                return Ok(found.clone());
            }
            if nano_time() >= unanswered_after
                && let Some(listed) = devices.iter().find(|it| it.key == previous.key)
            {
                self.diagnostic(&format!(
                    "USB transition unanswered after {}ms count={attempt}; checking the iPhone again",
                    self.reenumeration_wait_millis
                ));
                return Ok(listed.clone());
            }
            if remaining_millis(deadline) == 0 {
                return Err(UsbError::TimedOut(format!(
                    "iPhone did not re-enumerate after the CarPlay configuration request within {timeout_millis} ms"
                )));
            }
            sleep_until_next_poll(deadline);
        }
    }

    fn request_car_play_reenumeration(
        &self,
        handle: &dyn UsbDeviceHandle,
        configurations: &[UsbConfigurationDesc],
    ) -> Result<(), UsbError> {
        let transferred = transferred_length(handle.control_in(
            USB_VENDOR_DEVICE_IN,
            CARPLAY_CONFIGURATION_REQUEST,
            0,
            CARPLAY_CONFIGURATION_INDEX,
            VENDOR_RESPONSE_LENGTH,
            CONTROL_TRANSFER_TIMEOUT_MILLIS,
        ));
        if transferred != VENDOR_RESPONSE_LENGTH as i32 {
            // iOS 12 and 15 reject this request even while unlocked, and a locked iPhone rejects it
            // too. Record what the iPhone exposes to tell them apart.
            let diagnostic = Self::mode_rejection_diagnostic(handle, configurations);
            self.diagnostic(&diagnostic);
            return Err(UsbError::Protocol(format!(
                "CarPlay configuration request transferred {transferred} of {VENDOR_RESPONSE_LENGTH} bytes"
            )));
        }
        Ok(())
    }

    fn open_iap2_usb_session(
        &self,
        info: &UsbDeviceInfo,
        handle: Arc<dyn UsbDeviceHandle>,
        configurations: &[UsbConfigurationDesc],
        configuration: UsbConfigurationDesc,
    ) -> Result<IphoneCarPlayDevice, UsbError> {
        let current = RefCell::new(handle);
        let result = self.open_on(info, &current, configurations, &configuration);
        let device = current.into_inner();
        match result {
            Ok(pipe) => Ok(IphoneCarPlayDevice {
                key: info.key.clone(),
                device,
                configuration,
                pipe,
                serial: info.serial.clone(),
            }),
            Err(error) => {
                device.close();
                Err(error)
            }
        }
    }

    fn open_on(
        &self,
        info: &UsbDeviceInfo,
        current: &RefCell<Arc<dyn UsbDeviceHandle>>,
        configurations: &[UsbConfigurationDesc],
        configuration: &UsbConfigurationDesc,
    ) -> Result<Arc<dyn UsbPipe>, UsbError> {
        self.select_configuration(info, current, configurations, configuration)?;
        let usb_mux = IphoneCarPlayConfiguration::usb_mux_interface(configuration)
            .ok_or_else(|| UsbError::Protocol("CarPlay configuration exposes no USBMUX interface".to_string()))?;
        let (out_endpoint, in_endpoint) = IphoneCarPlayConfiguration::usb_mux_endpoints(usb_mux)
            .ok_or_else(|| UsbError::Protocol("USBMUX interface exposes no bulk endpoint pair".to_string()))?;
        tracing::info!(
            target: TAG,
            "usbmux config={} iface={} alt={} class={}/{}/{} endpoints={} out={} in={}",
            configuration.value,
            usb_mux.number,
            usb_mux.alternate_setting,
            usb_mux.class,
            usb_mux.subclass,
            usb_mux.protocol,
            usb_mux.endpoints.len(),
            describe_usb_endpoint(&out_endpoint),
            describe_usb_endpoint(&in_endpoint),
        );
        let device = current.borrow().clone();
        let interface = device.claim_interface(usb_mux.number).map_err(|error| {
            UsbError::DeviceUnavailable(format!("Could not claim USBMUX interface {}: {error}", usb_mux.number))
        })?;
        Ok(Arc::new(IphoneUsbPipe::new(interface, out_endpoint, in_endpoint)))
    }

    /// Selects `configuration`, detaching head-unit drivers that block the switch. The detach
    /// replaces the handle in `current` with a new one.
    fn select_configuration(
        &self,
        info: &UsbDeviceInfo,
        current: &RefCell<Arc<dyn UsbDeviceHandle>>,
        configurations: &[UsbConfigurationDesc],
        configuration: &UsbConfigurationDesc,
    ) -> Result<(), UsbError> {
        let target = configuration.value;
        let interface_ids: Vec<u8> = configurations
            .iter()
            .flat_map(|config| config.interfaces.iter().map(|it| it.number))
            .collect();
        let claims: RefCell<Vec<Arc<dyn UsbInterfaceHandle>>> = RefCell::new(Vec::new());
        let outcome = UsbConfigurationSelection::select(
            target,
            &interface_ids,
            || current.borrow().set_configuration(target).is_ok(),
            || current.borrow().active_configuration().ok(),
            // A claim detaches the kernel driver. It stays claimed until the reopen.
            |id| match current.borrow().claim_interface(id) {
                Ok(claim) => {
                    claims.borrow_mut().push(claim);
                    true
                }
                Err(_) => false,
            },
            // Closing drops the claims without the driver reattach that a release requests.
            || {
                let previous = current.borrow().clone();
                previous.close();
                claims.borrow_mut().clear();
                let reopened = self.host.open(info)?;
                *current.borrow_mut() = reopened;
                Ok(())
            },
        )?;
        let Some(outcome) = outcome else {
            return Ok(());
        };
        self.diagnostic(&outcome.diagnostic());
        if outcome.wrong_configuration() {
            return Err(UsbError::DeviceUnavailable(format!(
                "Could not switch the iPhone to USB configuration {target} (still {}); a head-unit driver may hold it",
                outcome.after.map_or("unknown".to_string(), |it| it.to_string()),
            )));
        }
        if !outcome.selected {
            tracing::warn!(target: TAG, "setConfiguration {target} reported failure; claiming anyway");
        }
        Ok(())
    }

    /// The iPhone's current USB mode (usbmuxd's 0x45 request) and every configuration it exposes.
    fn mode_rejection_diagnostic(handle: &dyn UsbDeviceHandle, configurations: &[UsbConfigurationDesc]) -> String {
        let response = handle.control_in(
            USB_VENDOR_DEVICE_IN,
            GET_USB_MODE_REQUEST,
            0,
            0,
            USB_MODE_RESPONSE_LENGTH,
            CONTROL_TRANSFER_TIMEOUT_MILLIS,
        );
        let mut mode = [0u8; USB_MODE_RESPONSE_LENGTH];
        if let Ok(bytes) = &response {
            for (slot, byte) in mode.iter_mut().zip(bytes.iter()) {
                *slot = *byte;
            }
        }
        let read = transferred_length(response);
        let described: Vec<String> = configurations
            .iter()
            .map(|it| format!("{}[{}]", it.value, IphoneCarPlayConfiguration::describe(it)))
            .collect();
        usb_mode_diagnostic(read, &mode, None, &described)
    }
}

fn transferred_length(result: Result<Vec<u8>, UsbError>) -> i32 {
    match result {
        Ok(bytes) => i32::try_from(bytes.len()).unwrap_or(i32::MAX),
        Err(_) => -1,
    }
}

fn check_cancelled(is_cancelled: &dyn Fn() -> bool) -> Result<(), UsbError> {
    if is_cancelled() {
        return Err(UsbError::Cancelled("Opening the iPhone was cancelled".to_string()));
    }
    Ok(())
}

fn sleep_until_next_poll(deadline: u64) {
    let millis = remaining_millis(deadline).min(DEVICE_POLL_INTERVAL_MILLIS);
    std::thread::sleep(Duration::from_millis(millis));
}

/// usbmuxd reads 3:3:3:0 in the initial mode and 5:3:3:0 once a mode is set. iOS 12 and 15
/// answer the mode request with 3 bytes instead of 4; keep them.
pub fn usb_mode_diagnostic(read: i32, mode: &[u8], device_version: Option<&str>, configurations: &[String]) -> String {
    let kept = usize::try_from(read).unwrap_or(0).min(mode.len());
    let bytes = mode.iter().take(kept).map(u8::to_string).collect::<Vec<_>>().join(":");
    let current = match usize::try_from(read) {
        Ok(length) if length == mode.len() => bytes,
        Ok(length) if length >= 1 && length < mode.len() => format!("{bytes} (short:{read})"),
        _ => format!("unreadable({read})"),
    };
    format!(
        "CarPlay USB mode request rejected; current mode={current} usbVersion={} configurations=[{}]",
        device_version.unwrap_or("unknown"),
        configurations.join(", "),
    )
}

pub fn is_hub(device_class: u8, interface_classes: &[u8]) -> bool {
    device_class == USB_CLASS_HUB
        || (!interface_classes.is_empty() && interface_classes.iter().all(|it| *it == USB_CLASS_HUB))
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use parking_lot::Mutex;

    use super::*;
    use crate::{UsbEndpointDesc, UsbInterfaceDesc};

    const USB_CLASS_PER_INTERFACE: u8 = 0x00;
    const USB_CLASS_MASS_STORAGE: u8 = 0x08;
    const USB_CLASS_STILL_IMAGE: u8 = 0x06;
    const USB_CLASS_VENDOR_SPEC: u8 = 0xff;

    #[test]
    fn rejected_mode_request_records_the_iphones_mode_and_configurations() {
        assert_eq!(
            "CarPlay USB mode request rejected; current mode=3:3:3:0 usbVersion=15.04 configurations=[1[0/0:6.1.1x3]]",
            usb_mode_diagnostic(4, &[3, 3, 3, 0], Some("15.04"), &["1[0/0:6.1.1x3]".to_string()]),
        );
        assert!(usb_mode_diagnostic(-1, &[0; 4], None, &[]).contains("current mode=unreadable(-1) usbVersion=unknown"));
        assert!(
            usb_mode_diagnostic(3, &[1, 2, 3, 0], Some("7.01"), &[])
                .contains("current mode=1:2:3 (short:3) usbVersion=7.01")
        );
    }

    #[test]
    fn only_a_hub_counts_as_no_device_in_the_port() {
        assert!(is_hub(USB_CLASS_HUB, &[]));
        assert!(is_hub(USB_CLASS_PER_INTERFACE, &[USB_CLASS_HUB]));
        assert!(!is_hub(
            USB_CLASS_PER_INTERFACE,
            &[USB_CLASS_HUB, USB_CLASS_MASS_STORAGE]
        ));
        assert!(!is_hub(
            USB_CLASS_PER_INTERFACE,
            &[USB_CLASS_STILL_IMAGE, USB_CLASS_VENDOR_SPEC]
        ));
    }

    #[test]
    fn matcher_requires_apple_identities() {
        assert!(matches!(IphoneUsbMatcher::new([]), Err(UsbError::InvalidArgument(_))));
        assert!(matches!(
            IphoneUsbMatcher::new([UsbDeviceId { vendor_id: 0x1a86, product_id: 0x5512 }]),
            Err(UsbError::InvalidArgument(message)) if message == "iPhone USB identities must use Apple vendor ID 0x5ac"
        ));
        let exact = IphoneUsbMatcher::new([UsbDeviceId {
            vendor_id: APPLE_VENDOR_ID,
            product_id: 0x12a8,
        }])
        .unwrap();
        assert!(exact.matches(APPLE_VENDOR_ID, 0x12a8));
        assert!(!exact.matches(APPLE_VENDOR_ID, 0x12a9));
        let vendor = IphoneUsbMatcher::apple_vendor();
        assert!(vendor.matches(APPLE_VENDOR_ID, 0x12a9));
        assert!(!vendor.matches(0x1a86, 0x5512));
    }

    fn endpoint(address: u8, attributes: u8) -> UsbEndpointDesc {
        UsbEndpointDesc {
            address,
            attributes,
            max_packet_size: 512,
        }
    }

    fn interface(
        number: u8,
        class: u8,
        subclass: u8,
        protocol: u8,
        endpoints: Vec<UsbEndpointDesc>,
    ) -> UsbInterfaceDesc {
        UsbInterfaceDesc {
            number,
            alternate_setting: 0,
            class,
            subclass,
            protocol,
            endpoints,
        }
    }

    fn configuration(value: u8, interfaces: Vec<UsbInterfaceDesc>) -> UsbConfigurationDesc {
        UsbConfigurationDesc {
            value,
            interfaces,
            raw: Vec::new(),
        }
    }

    fn ptp() -> UsbConfigurationDesc {
        configuration(
            1,
            vec![interface(
                0,
                0x06,
                0x01,
                0x01,
                vec![endpoint(0x02, 0x02), endpoint(0x81, 0x02), endpoint(0x83, 0x03)],
            )],
        )
    }

    fn usbmux() -> UsbInterfaceDesc {
        interface(1, 0xff, 0xfe, 0x02, vec![endpoint(0x04, 0x02), endpoint(0x85, 0x02)])
    }

    fn ncm() -> Vec<UsbInterfaceDesc> {
        vec![
            interface(2, 0x02, 0x0d, 0x00, vec![endpoint(0x86, 0x03)]),
            interface(3, 0x0a, 0x00, 0x01, vec![]),
        ]
    }

    fn usbmux_and_ncm(value: u8) -> UsbConfigurationDesc {
        let mut interfaces = vec![usbmux()];
        interfaces.extend(ncm());
        configuration(value, interfaces)
    }

    fn car_play(value: u8) -> UsbConfigurationDesc {
        let mut desc = usbmux_and_ncm(value);
        desc.interfaces.push(interface(
            4,
            0xff,
            0xfd,
            0x01,
            vec![endpoint(0x07, 0x02), endpoint(0x88, 0x02)],
        ));
        desc
    }

    #[derive(Clone)]
    struct Enumeration {
        key: &'static str,
        configurations: Vec<UsbConfigurationDesc>,
        active: u8,
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Request {
        Accept,
        Reject,
        Ignore,
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Listing {
        Before,
        Gone(u32),
        After,
    }

    struct FakeState {
        before: Enumeration,
        after: Option<Enumeration>,
        request: Request,
        listing: Listing,
        active: u8,
        set_configuration_refusals: u32,
        events: Vec<String>,
        reads: VecDeque<Vec<u8>>,
        writes: Vec<(u8, Vec<u8>)>,
    }

    /// An iPhone that answers the CarPlay mode request by leaving the bus and coming back under a
    /// new key with the `after` configurations.
    #[derive(Clone)]
    struct FakeUsbHost {
        state: Arc<Mutex<FakeState>>,
    }

    impl FakeUsbHost {
        fn new(before: Enumeration, after: Option<Enumeration>, request: Request) -> Self {
            let active = before.active;
            Self {
                state: Arc::new(Mutex::new(FakeState {
                    before,
                    after,
                    request,
                    listing: Listing::Before,
                    active,
                    set_configuration_refusals: 0,
                    events: Vec::new(),
                    reads: VecDeque::new(),
                    writes: Vec::new(),
                })),
            }
        }

        fn events(&self) -> Vec<String> {
            self.state.lock().events.clone()
        }

        fn info(key: &str) -> UsbDeviceInfo {
            UsbDeviceInfo {
                key: key.to_string(),
                vendor_id: APPLE_VENDOR_ID,
                product_id: 0x12a8,
                serial: Some("00008110000A1B2C3D4E5F60".to_string()),
                device_class: 0,
            }
        }
    }

    impl UsbHost for FakeUsbHost {
        fn devices(&self) -> Result<Vec<UsbDeviceInfo>, UsbError> {
            let mut state = self.state.lock();
            let mut listed = vec![UsbDeviceInfo {
                key: "1-2".to_string(),
                vendor_id: 0x1a86,
                product_id: 0x5512,
                serial: None,
                device_class: 0xff,
            }];
            match state.listing {
                Listing::Before => listed.push(Self::info(state.before.key)),
                Listing::After => {
                    if let Some(after) = &state.after {
                        listed.push(Self::info(after.key));
                    }
                }
                Listing::Gone(polls) => {
                    if let Some(after) = state.after.clone() {
                        if polls <= 1 {
                            state.listing = Listing::After;
                            state.active = after.active;
                        } else {
                            state.listing = Listing::Gone(polls - 1);
                        }
                    }
                }
            }
            Ok(listed)
        }

        fn open(&self, device: &UsbDeviceInfo) -> Result<Arc<dyn UsbDeviceHandle>, UsbError> {
            let mut state = self.state.lock();
            let enumeration = match state.listing {
                Listing::Before if device.key == state.before.key => state.before.clone(),
                Listing::After if state.after.as_ref().is_some_and(|it| it.key == device.key) => {
                    state.after.clone().unwrap()
                }
                _ => return Err(UsbError::DeviceUnavailable(format!("{} is not attached", device.key))),
            };
            state.events.push(format!("open {}", device.key));
            Ok(Arc::new(FakeDevice {
                state: self.state.clone(),
                info: device.clone(),
                enumeration,
            }))
        }
    }

    struct FakeDevice {
        state: Arc<Mutex<FakeState>>,
        info: UsbDeviceInfo,
        enumeration: Enumeration,
    }

    impl UsbDeviceHandle for FakeDevice {
        fn info(&self) -> UsbDeviceInfo {
            self.info.clone()
        }

        fn configurations(&self) -> Result<Vec<UsbConfigurationDesc>, UsbError> {
            Ok(self.enumeration.configurations.clone())
        }

        fn active_configuration(&self) -> Result<u8, UsbError> {
            Ok(self.state.lock().active)
        }

        fn set_configuration(&self, value: u8) -> Result<(), UsbError> {
            let mut state = self.state.lock();
            if state.set_configuration_refusals > 0 {
                state.set_configuration_refusals -= 1;
                state.events.push(format!("set_configuration {value} refused"));
                return Err(UsbError::DeviceUnavailable(
                    "interface 0 claimed by snd-usb-audio".to_string(),
                ));
            }
            state.events.push(format!("set_configuration {value}"));
            state.active = value;
            Ok(())
        }

        fn control_in(
            &self,
            request_type: u8,
            request: u8,
            value: u16,
            index: u16,
            length: usize,
            _timeout_millis: u64,
        ) -> Result<Vec<u8>, UsbError> {
            let mut state = self.state.lock();
            state.events.push(format!(
                "control_in {request_type:#04x} {request:#04x} {value} {index} {length}"
            ));
            match request {
                CARPLAY_CONFIGURATION_REQUEST => match state.request {
                    Request::Accept => {
                        state.listing = Listing::Gone(2);
                        Ok(vec![1])
                    }
                    Request::Ignore => Ok(vec![1]),
                    Request::Reject => Err(UsbError::Protocol("pipe stalled".to_string())),
                },
                GET_USB_MODE_REQUEST => Ok(vec![3, 3, 3, 0]),
                _ => Err(UsbError::Protocol("pipe stalled".to_string())),
            }
        }

        fn control_out(
            &self,
            _request_type: u8,
            _request: u8,
            _value: u16,
            _index: u16,
            _data: &[u8],
            _timeout_millis: u64,
        ) -> Result<(), UsbError> {
            Err(UsbError::Unsupported("control_out".to_string()))
        }

        fn claim_interface(&self, number: u8) -> Result<Arc<dyn UsbInterfaceHandle>, UsbError> {
            self.state.lock().events.push(format!("claim {number}"));
            Ok(Arc::new(FakeInterface {
                state: self.state.clone(),
                number,
            }))
        }

        fn close(&self) {
            self.state.lock().events.push(format!("close {}", self.info.key));
        }
    }

    struct FakeInterface {
        state: Arc<Mutex<FakeState>>,
        number: u8,
    }

    impl UsbInterfaceHandle for FakeInterface {
        fn set_alt_setting(&self, _alternate_setting: u8) -> Result<(), UsbError> {
            Ok(())
        }

        fn bulk_out(&self, endpoint: u8, data: &[u8], _timeout_millis: u64) -> Result<(), UsbError> {
            self.state.lock().writes.push((endpoint, data.to_vec()));
            Ok(())
        }

        fn bulk_in(&self, endpoint: u8, _max_len: usize, _timeout_millis: u64) -> Result<Option<Vec<u8>>, UsbError> {
            assert_eq!(0x85, endpoint);
            Ok(self.state.lock().reads.pop_front())
        }

        fn interrupt_in(
            &self,
            _endpoint: u8,
            _max_len: usize,
            _timeout_millis: u64,
        ) -> Result<Option<Vec<u8>>, UsbError> {
            Ok(None)
        }

        fn release(&self) {
            self.state.lock().events.push(format!("release {}", self.number));
        }
    }

    fn iphone_host(fake: &FakeUsbHost) -> (IphoneUsbHost, Arc<Mutex<Vec<String>>>) {
        let diagnostics = Arc::new(Mutex::new(Vec::new()));
        let sink = diagnostics.clone();
        let host = IphoneUsbHost::new(
            Arc::new(fake.clone()),
            IphoneUsbMatcher::apple_vendor(),
            Arc::new(move |message: &str| sink.lock().push(message.to_string())),
        );
        (host, diagnostics)
    }

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|it| it.to_string()).collect()
    }

    #[test]
    fn normal_path_requests_the_mode_waits_for_reenumeration_selects_and_claims() {
        let fake = FakeUsbHost::new(
            Enumeration {
                key: "1-1.4",
                configurations: vec![ptp(), usbmux_and_ncm(5)],
                active: 4,
            },
            Some(Enumeration {
                key: "1-1.5",
                configurations: vec![ptp(), usbmux_and_ncm(5), car_play(6)],
                active: 1,
            }),
            Request::Accept,
        );
        fake.state.lock().reads.push_back(vec![0, 0, 0, 1]);
        let (host, diagnostics) = iphone_host(&fake);

        let device = host.open_carplay(5_000).unwrap();

        assert_eq!(6, device.configuration.value);
        assert_eq!(Some("00008110000A1B2C3D4E5F60".to_string()), device.serial);
        assert_eq!("1-1.5", device.device.info().key);
        assert_eq!(
            strings(&[
                "open 1-1.4",
                "control_in 0xc0 0x52 0 4 1",
                "close 1-1.4",
                "open 1-1.5",
                "set_configuration 6",
                "claim 1"
            ]),
            fake.events()
        );
        assert_eq!(
            strings(&[
                "USB configuration ready=true configurationId=5 reenumerationAttempts=0 action=request-transition",
                "USB transition requested count=1",
                "USB configuration ready=true configurationId=6 reenumerationAttempts=1 action=reuse-descriptors",
            ]),
            *diagnostics.lock()
        );
        device.pipe.write(&[1, 2, 3], 1_000).unwrap();
        assert_eq!(vec![(0x04, vec![1, 2, 3])], fake.state.lock().writes);
        assert_eq!(Some(vec![0, 0, 0, 1]), device.pipe.read(1_000).unwrap());
        assert_eq!(None, device.pipe.read(1_000).unwrap());
        device.pipe.close();
        assert_eq!(Some("release 1".to_string()), fake.events().last().cloned());
    }

    #[test]
    fn a_device_already_in_car_play_configuration_takes_no_request() {
        let fake = FakeUsbHost::new(
            Enumeration {
                key: "1-1.5",
                configurations: vec![ptp(), usbmux_and_ncm(5), car_play(6)],
                active: 6,
            },
            None,
            Request::Reject,
        );
        let (host, _) = iphone_host(&fake);

        let device = host.open_carplay(5_000).unwrap();

        assert_eq!(6, device.configuration.value);
        assert_eq!(
            strings(&["open 1-1.5", "set_configuration 6", "claim 1"]),
            fake.events()
        );
    }

    #[test]
    fn a_rejected_request_gives_a_protocol_error_with_the_diagnostic() {
        let fake = FakeUsbHost::new(
            Enumeration {
                key: "1-1.4",
                configurations: vec![ptp()],
                active: 1,
            },
            None,
            Request::Reject,
        );
        let (host, diagnostics) = iphone_host(&fake);

        let error = host.open_carplay(5_000).err().unwrap();

        assert!(
            matches!(&error, UsbError::Protocol(message) if message == "CarPlay configuration request transferred -1 of 1 bytes"),
            "{error:?}"
        );
        assert!(diagnostics.lock().contains(
            &"CarPlay USB mode request rejected; current mode=3:3:3:0 usbVersion=unknown configurations=[1[0/0:6.1.1x3]]"
                .to_string()
        ));
        assert_eq!(
            strings(&[
                "open 1-1.4",
                "control_in 0xc0 0x52 0 4 1",
                "control_in 0xc0 0x45 0 0 4",
                "close 1-1.4"
            ]),
            fake.events()
        );
    }

    #[test]
    fn a_rejected_request_falls_back_to_the_offered_usbmux_and_ncm_configuration() {
        let fake = FakeUsbHost::new(
            Enumeration {
                key: "1-1.4",
                configurations: vec![ptp(), usbmux_and_ncm(5)],
                active: 1,
            },
            None,
            Request::Reject,
        );
        let (host, diagnostics) = iphone_host(&fake);

        let device = host.open_carplay(5_000).unwrap();

        assert_eq!(5, device.configuration.value);
        assert!(diagnostics.lock().iter().any(|it| it.starts_with(
            "USB transition rejected; using the configuration the iPhone offers error=CarPlay configuration request transferred -1 of 1 bytes"
        )));
    }

    #[test]
    fn a_device_that_never_returns_gives_timed_out() {
        let fake = FakeUsbHost::new(
            Enumeration {
                key: "1-1.4",
                configurations: vec![ptp(), usbmux_and_ncm(5)],
                active: 4,
            },
            None,
            Request::Accept,
        );
        let (host, _) = iphone_host(&fake);

        let error = host.open_carplay(400).err().unwrap();

        assert!(matches!(error, UsbError::TimedOut(_)), "{error:?}");
        assert_eq!(
            strings(&["open 1-1.4", "control_in 0xc0 0x52 0 4 1", "close 1-1.4"]),
            fake.events()
        );
    }

    #[test]
    fn no_iphone_gives_timed_out() {
        let fake = FakeUsbHost::new(
            Enumeration {
                key: "1-1.4",
                configurations: vec![ptp()],
                active: 1,
            },
            None,
            Request::Accept,
        );
        fake.state.lock().listing = Listing::Gone(0);
        let (host, _) = iphone_host(&fake);

        assert!(matches!(host.open_carplay(150), Err(UsbError::TimedOut(_))));
    }

    #[test]
    fn an_ios_17_configuration_without_apple_ethernet_is_used_after_the_mode_request() {
        let fake = FakeUsbHost::new(
            Enumeration {
                key: "1-1.4",
                configurations: vec![ptp(), usbmux_and_ncm(5)],
                active: 4,
            },
            Some(Enumeration {
                key: "1-1.6",
                configurations: vec![ptp(), usbmux_and_ncm(5)],
                active: 4,
            }),
            Request::Accept,
        );
        let (host, diagnostics) = iphone_host(&fake);

        let device = host.open_carplay(5_000).unwrap();

        assert_eq!(5, device.configuration.value);
        assert_eq!("1-1.6", device.device.info().key);
        assert_eq!(
            Some(
                "USB configuration ready=true configurationId=5 reenumerationAttempts=1 action=reuse-without-apple-ethernet"
                    .to_string()
            ),
            diagnostics.lock().last().cloned()
        );
        assert_eq!(
            strings(&[
                "open 1-1.4",
                "control_in 0xc0 0x52 0 4 1",
                "close 1-1.4",
                "open 1-1.6",
                "set_configuration 5",
                "claim 1"
            ]),
            fake.events()
        );
    }

    #[test]
    fn a_missing_configuration_is_rejected_after_the_transition_limit() {
        let fake = FakeUsbHost::new(
            Enumeration {
                key: "1-1.4",
                configurations: vec![ptp()],
                active: 1,
            },
            None,
            Request::Ignore,
        );
        let (mut host, diagnostics) = iphone_host(&fake);
        host.reenumeration_wait_millis = 0;

        let error = host.open_carplay(5_000).err().unwrap();

        assert!(
            matches!(&error, UsbError::Protocol(message) if message == "iPhone did not expose a complete CarPlay USB configuration"),
            "{error:?}"
        );
        assert_eq!(
            Some("USB configuration ready=false configurationId=none reenumerationAttempts=2 action=reject-missing-configuration".to_string()),
            diagnostics.lock().last().cloned()
        );
    }

    #[test]
    fn the_mode_a_previous_session_left_behind_is_requested_again_and_then_used() {
        let fake = FakeUsbHost::new(
            Enumeration {
                key: "1-1.5",
                configurations: vec![ptp(), car_play(6)],
                active: 6,
            },
            None,
            Request::Ignore,
        );
        let (mut host, diagnostics) = iphone_host(&fake);
        host.reenumeration_wait_millis = 50;
        host.session_memory().started("1-1.5");

        let device = host.open_carplay(5_000).unwrap();

        assert_eq!(6, device.configuration.value);
        assert_eq!(
            strings(&[
                "USB configuration ready=true configurationId=6 reenumerationAttempts=0 previousSessionOnThisEnumeration=true action=request-transition",
                "USB transition requested count=1",
                "USB transition unanswered after 50ms count=1; checking the iPhone again",
                "USB configuration ready=true configurationId=6 reenumerationAttempts=1 previousSessionOnThisEnumeration=true action=reuse-descriptors",
            ]),
            *diagnostics.lock()
        );
    }

    #[test]
    fn a_refused_switch_detaches_drivers_and_retries_on_a_new_handle() {
        let fake = FakeUsbHost::new(
            Enumeration {
                key: "1-1.5",
                configurations: vec![ptp(), car_play(6)],
                active: 1,
            },
            None,
            Request::Reject,
        );
        fake.state.lock().set_configuration_refusals = 1;
        let (host, diagnostics) = iphone_host(&fake);

        let device = host.open_carplay(5_000).unwrap();

        assert_eq!(6, device.configuration.value);
        assert_eq!(
            strings(&[
                "open 1-1.5",
                "set_configuration 6 refused",
                "claim 0",
                "claim 1",
                "claim 2",
                "claim 3",
                "claim 4",
                "close 1-1.5",
                "open 1-1.5",
                "set_configuration 6",
                "claim 1",
            ]),
            fake.events()
        );
        assert!(
            diagnostics
                .lock()
                .contains(&"USB configuration select target=6 ok=true before=1 detached=0,1,2,3,4 after=6".to_string())
        );
    }

    #[test]
    fn listed_devices_show_every_device_sorted() {
        let fake = FakeUsbHost::new(
            Enumeration {
                key: "1-1.4",
                configurations: vec![ptp()],
                active: 1,
            },
            None,
            Request::Reject,
        );
        let (host, _) = iphone_host(&fake);
        assert_eq!(
            strings(&["05ac:12a8 1-1.4", "1a86:5512 1-2"]),
            host.listed_devices().unwrap()
        );
        assert_eq!(1, host.discover().unwrap().len());
    }
}
