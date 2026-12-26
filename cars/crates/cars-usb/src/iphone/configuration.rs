// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/transport/IphoneCarPlayConfiguration.kt, com/shilapi/xcertplay/transport/UsbConfigurationSelection.kt).

use crate::{UsbConfigurationDesc, UsbEndpointDesc, UsbError, UsbInterfaceDesc};

pub const TAG: &str = "xcertplay-usb";

const USBMUX_CLASS: u8 = 0xff;
const USBMUX_SUBCLASS: u8 = 0xfe;
const USBMUX_PROTOCOL: u8 = 0x02;
const APPLE_ETHERNET_CLASS: u8 = 0xff;
const APPLE_ETHERNET_SUBCLASS: u8 = 0xfd;
const APPLE_ETHERNET_PROTOCOL: u8 = 0x01;
const NCM_CONTROL_CLASS: u8 = 0x02;
const NCM_CONTROL_SUBCLASS: u8 = 0x0d;
const PREFERRED_USBMUX_OUT: u8 = 0x04;
const PREFERRED_USBMUX_IN: u8 = 0x85;

pub const USB_DIR_OUT: u8 = 0x00;
pub const USB_DIR_IN: u8 = 0x80;
pub const USB_ENDPOINT_XFER_BULK: u8 = 0x02;

pub fn endpoint_direction(endpoint: &UsbEndpointDesc) -> u8 {
    endpoint.address & 0x80
}

pub fn endpoint_type(endpoint: &UsbEndpointDesc) -> u8 {
    endpoint.attributes & 0x03
}

/// Descriptor-based discovery of the iPhone's CarPlay configuration.
///
/// Configuration ids differ between iPhone models, so the configuration is identified by its
/// interfaces: Apple USB Multiplexor (USBMUX) plus the NCM/Ethernet function CarPlay uses.
pub struct IphoneCarPlayConfiguration;

impl IphoneCarPlayConfiguration {
    pub fn find(configurations: &[UsbConfigurationDesc]) -> Option<&UsbConfigurationDesc> {
        let chosen = configurations
            .iter()
            .find(|it| Self::usb_mux_interface(it).is_some() && Self::has_cdc_ncm(it) && Self::has_apple_ethernet(it))
            .or_else(|| {
                configurations
                    .iter()
                    .find(|it| Self::usb_mux_interface(it).is_some() && Self::has_cdc_ncm(it))
            });
        let available: Vec<u8> = configurations.iter().map(|it| it.value).collect();
        tracing::info!(
            target: TAG,
            "carplay config chosen={} available={:?} detail={}",
            chosen.map_or("null".to_string(), |it| it.value.to_string()),
            available,
            chosen.map_or("null".to_string(), Self::describe),
        );
        chosen
    }

    /// Only CarPlay mode adds Apple Ethernet; iOS 17+ offers USBMUX and NCM without it.
    pub fn is_car_play_mode(configuration: &UsbConfigurationDesc) -> bool {
        Self::usb_mux_interface(configuration).is_some()
            && Self::has_cdc_ncm(configuration)
            && Self::has_apple_ethernet(configuration)
    }

    pub fn describe(configuration: &UsbConfigurationDesc) -> String {
        configuration
            .interfaces
            .iter()
            .map(|it| {
                format!(
                    "{}/{}:{:x}.{:x}.{:x}x{}",
                    it.number,
                    it.alternate_setting,
                    it.class,
                    it.subclass,
                    it.protocol,
                    it.endpoints.len()
                )
            })
            .collect::<Vec<_>>()
            .join(",")
    }

    pub fn usb_mux_interface(configuration: &UsbConfigurationDesc) -> Option<&UsbInterfaceDesc> {
        configuration
            .interfaces
            .iter()
            .find(|it| it.class == USBMUX_CLASS && it.subclass == USBMUX_SUBCLASS && it.protocol == USBMUX_PROTOCOL)
    }

    pub fn usb_mux_endpoints(usb_interface: &UsbInterfaceDesc) -> Option<(UsbEndpointDesc, UsbEndpointDesc)> {
        let endpoints = &usb_interface.endpoints;
        let is_bulk_toward = |it: &UsbEndpointDesc, direction: u8| {
            endpoint_direction(it) == direction && endpoint_type(it) == USB_ENDPOINT_XFER_BULK
        };
        let out = endpoints
            .iter()
            .find(|it| it.address == PREFERRED_USBMUX_OUT && is_bulk_toward(it, USB_DIR_OUT))
            .or_else(|| single(endpoints.iter().filter(|it| is_bulk_toward(it, USB_DIR_OUT))));
        let input = endpoints
            .iter()
            .find(|it| it.address == PREFERRED_USBMUX_IN && is_bulk_toward(it, USB_DIR_IN))
            .or_else(|| single(endpoints.iter().filter(|it| is_bulk_toward(it, USB_DIR_IN))));
        match (out, input) {
            (Some(out), Some(input)) => Some((*out, *input)),
            _ => None,
        }
    }

    fn has_cdc_ncm(configuration: &UsbConfigurationDesc) -> bool {
        configuration
            .interfaces
            .iter()
            .any(|it| it.class == NCM_CONTROL_CLASS && it.subclass == NCM_CONTROL_SUBCLASS)
    }

    fn has_apple_ethernet(configuration: &UsbConfigurationDesc) -> bool {
        configuration.interfaces.iter().any(|it| {
            it.class == APPLE_ETHERNET_CLASS
                && it.subclass == APPLE_ETHERNET_SUBCLASS
                && it.protocol == APPLE_ETHERNET_PROTOCOL
        })
    }
}

fn single<T>(mut items: impl Iterator<Item = T>) -> Option<T> {
    let first = items.next()?;
    if items.next().is_some() { None } else { Some(first) }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Outcome {
    pub target: u8,
    pub selected: bool,
    pub before: Option<u8>,
    pub after: Option<u8>,
    pub detached: Vec<u8>,
}

impl Outcome {
    /// The switch was reported as failed and the iPhone still reads another configuration.
    pub fn wrong_configuration(&self) -> bool {
        !self.selected && self.after.is_some_and(|after| after != self.target)
    }

    pub fn diagnostic(&self) -> String {
        let detached = if self.detached.is_empty() {
            "none".to_string()
        } else {
            self.detached.iter().map(u8::to_string).collect::<Vec<_>>().join(",")
        };
        format!(
            "USB configuration select target={} ok={} before={} detached={} after={}",
            self.target,
            self.selected,
            self.before.map_or("unknown".to_string(), |it| it.to_string()),
            detached,
            self.after.map_or("unknown".to_string(), |it| it.to_string()),
        )
    }
}

/// Switches the iPhone to its CarPlay configuration when a head-unit kernel driver holds an
/// interface of the current one.
///
/// Linux refuses SET_CONFIGURATION while any interface of the active configuration is bound to a
/// kernel driver (snd-usb-audio on some head units). Each interface is claimed to detach its
/// driver, and the claims are dropped by closing the connection, not by releasing them: a release
/// asks the kernel to reattach the driver, which undoes the detach before the switch.
pub struct UsbConfigurationSelection;

impl UsbConfigurationSelection {
    /// Returns None when the first `set_configuration` succeeds. Otherwise, unless
    /// `active_configuration` already reads `target`, detaches drivers from `interface_ids` with a
    /// claim that stays held, lets `reopen` close and reopen the connection to drop those claims,
    /// and tries once more on the new connection.
    pub fn select(
        target: u8,
        interface_ids: &[u8],
        mut set_configuration: impl FnMut() -> bool,
        mut active_configuration: impl FnMut() -> Option<u8>,
        mut detach: impl FnMut(u8) -> bool,
        mut reopen: impl FnMut() -> Result<(), UsbError>,
    ) -> Result<Option<Outcome>, UsbError> {
        if set_configuration() {
            return Ok(None);
        }
        let before = active_configuration();
        if before == Some(target) {
            return Ok(Some(Outcome {
                target,
                selected: false,
                before,
                after: before,
                detached: Vec::new(),
            }));
        }
        let mut ids = interface_ids.to_vec();
        ids.sort_unstable();
        ids.dedup();
        let detached: Vec<u8> = ids.into_iter().filter(|id| detach(*id)).collect();
        if !detached.is_empty() {
            reopen()?;
        }
        let selected = set_configuration();
        let after = active_configuration();
        Ok(Some(Outcome {
            target,
            selected,
            before,
            after,
            detached,
        }))
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};

    use super::*;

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

    fn usbmux(number: u8) -> UsbInterfaceDesc {
        interface(
            number,
            0xff,
            0xfe,
            0x02,
            vec![endpoint(0x04, 0x02), endpoint(0x85, 0x02)],
        )
    }

    fn ncm_control(number: u8) -> UsbInterfaceDesc {
        interface(number, 0x02, 0x0d, 0x00, vec![endpoint(0x86, 0x03)])
    }

    fn apple_ethernet(number: u8) -> UsbInterfaceDesc {
        interface(
            number,
            0xff,
            0xfd,
            0x01,
            vec![endpoint(0x07, 0x02), endpoint(0x88, 0x02)],
        )
    }

    fn configuration(value: u8, interfaces: Vec<UsbInterfaceDesc>) -> UsbConfigurationDesc {
        UsbConfigurationDesc {
            value,
            interfaces,
            raw: Vec::new(),
        }
    }

    #[test]
    fn find_prefers_the_configuration_with_apple_ethernet() {
        let configurations = vec![
            configuration(1, vec![interface(0, 0x06, 0x01, 0x01, vec![])]),
            configuration(5, vec![usbmux(1), ncm_control(2)]),
            configuration(6, vec![usbmux(1), ncm_control(2), apple_ethernet(4)]),
        ];
        let chosen = IphoneCarPlayConfiguration::find(&configurations).unwrap();
        assert_eq!(6, chosen.value);
        assert!(IphoneCarPlayConfiguration::is_car_play_mode(chosen));
    }

    #[test]
    fn find_falls_back_to_usbmux_and_ncm_without_apple_ethernet() {
        let configurations = vec![
            configuration(4, vec![usbmux(1)]),
            configuration(5, vec![usbmux(1), ncm_control(2)]),
        ];
        let chosen = IphoneCarPlayConfiguration::find(&configurations).unwrap();
        assert_eq!(5, chosen.value);
        assert!(!IphoneCarPlayConfiguration::is_car_play_mode(chosen));
        assert!(IphoneCarPlayConfiguration::find(&configurations[..1]).is_none());
    }

    #[test]
    fn describe_lists_interfaces_in_hex() {
        let config = configuration(6, vec![usbmux(1), ncm_control(2), apple_ethernet(4)]);
        assert_eq!(
            "1/0:ff.fe.2x2,2/0:2.d.0x1,4/0:ff.fd.1x2",
            IphoneCarPlayConfiguration::describe(&config)
        );
    }

    #[test]
    fn usbmux_endpoints_prefer_the_livi_pair() {
        let mux = interface(
            1,
            0xff,
            0xfe,
            0x02,
            vec![
                endpoint(0x02, 0x02),
                endpoint(0x04, 0x02),
                endpoint(0x83, 0x02),
                endpoint(0x85, 0x02),
            ],
        );
        let (out, input) = IphoneCarPlayConfiguration::usb_mux_endpoints(&mux).unwrap();
        assert_eq!((0x04, 0x85), (out.address, input.address));
    }

    #[test]
    fn usbmux_endpoints_accept_a_single_other_bulk_pair() {
        let mux = interface(
            1,
            0xff,
            0xfe,
            0x02,
            vec![endpoint(0x01, 0x02), endpoint(0x81, 0x02), endpoint(0x82, 0x03)],
        );
        let (out, input) = IphoneCarPlayConfiguration::usb_mux_endpoints(&mux).unwrap();
        assert_eq!((0x01, 0x81), (out.address, input.address));

        let ambiguous = interface(
            1,
            0xff,
            0xfe,
            0x02,
            vec![endpoint(0x01, 0x02), endpoint(0x02, 0x02), endpoint(0x81, 0x02)],
        );
        assert!(IphoneCarPlayConfiguration::usb_mux_endpoints(&ambiguous).is_none());
    }

    #[test]
    fn configuration_switch_detaches_drivers_only_after_android_refuses_it() {
        let detached = RefCell::new(Vec::new());
        let outcome = UsbConfigurationSelection::select(
            6,
            &[0, 1],
            || true,
            || Some(6),
            |it| {
                detached.borrow_mut().push(it);
                true
            },
            || panic!("no reopen"),
        )
        .unwrap();
        assert!(outcome.is_none());
        assert!(detached.borrow().is_empty());

        let active = Cell::new(2u8);
        let attempts = Cell::new(0);
        let reopened = Cell::new(false);
        let outcome = UsbConfigurationSelection::select(
            6,
            &[2, 0, 1, 0, 3],
            || {
                attempts.set(attempts.get() + 1);
                let ok = attempts.get() == 2 && reopened.get();
                if ok {
                    active.set(6);
                }
                ok
            },
            || Some(active.get()),
            |it| {
                assert!(!reopened.get());
                detached.borrow_mut().push(it);
                it != 3
            },
            || {
                reopened.set(true);
                Ok(())
            },
        )
        .unwrap()
        .unwrap();
        assert!(reopened.get());
        assert_eq!(vec![0, 1, 2, 3], *detached.borrow());
        assert_eq!(
            "USB configuration select target=6 ok=true before=2 detached=0,1,2 after=6",
            outcome.diagnostic()
        );
        assert!(!outcome.wrong_configuration());
    }

    #[test]
    fn configuration_switch_reports_a_driver_it_could_not_move() {
        let reopens = Cell::new(0);
        let stuck = UsbConfigurationSelection::select(
            6,
            &[0],
            || false,
            || Some(2),
            |_| false,
            || {
                reopens.set(reopens.get() + 1);
                Ok(())
            },
        )
        .unwrap()
        .unwrap();
        assert!(stuck.wrong_configuration());
        assert_eq!(0, reopens.get(), "nothing detached, nothing to drop");
        assert_eq!(
            "USB configuration select target=6 ok=false before=2 detached=none after=2",
            stuck.diagnostic()
        );

        let detached = RefCell::new(Vec::new());
        let current = UsbConfigurationSelection::select(
            6,
            &[0, 3],
            || false,
            || Some(6),
            |it| {
                detached.borrow_mut().push(it);
                true
            },
            || panic!("no reopen"),
        )
        .unwrap()
        .unwrap();
        assert!(!current.wrong_configuration());
        assert!(detached.borrow().is_empty());

        let unreadable = UsbConfigurationSelection::select(6, &[0], || false, || None, |_| true, || Ok(()))
            .unwrap()
            .unwrap();
        assert!(!unreadable.wrong_configuration());
    }
}
