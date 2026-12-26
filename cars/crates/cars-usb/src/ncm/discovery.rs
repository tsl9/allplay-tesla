// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/transport/NcmFunctionDiscovery.kt).

use crate::iphone::configuration::{
    USB_DIR_IN, USB_DIR_OUT, USB_ENDPOINT_XFER_BULK, endpoint_direction, endpoint_type,
};
use crate::{UsbConfigurationDesc, UsbEndpointDesc, UsbInterfaceDesc};

pub const CONTROL_CLASS: u8 = 0x02;
pub const CONTROL_SUBCLASS: u8 = 0x0d;
pub const DATA_CLASS: u8 = 0x0a;
pub const APPLE_ETHERNET_CLASS: u8 = 0xff;
pub const APPLE_ETHERNET_SUBCLASS: u8 = 0xfd;
pub const APPLE_ETHERNET_PROTOCOL: u8 = 0x01;
pub const DATA_ALTERNATE_SETTING: u8 = 1;

const USB_ENDPOINT_XFER_INT: u8 = 0x03;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NcmFunction {
    pub control: UsbInterfaceDesc,
    pub data: UsbInterfaceDesc,
    pub status_in: Option<UsbEndpointDesc>,
    pub bulk_in: UsbEndpointDesc,
    pub bulk_out: UsbEndpointDesc,
}

/// Finds the NCM control/data interface pair inside an active iPhone configuration.
///
/// The control interface is claimed, the data interface is claimed, and data alternate setting 1, the
/// setting that carries the bulk endpoints, is selected. This only reads descriptors.
pub struct NcmFunctionDiscovery;

impl NcmFunctionDiscovery {
    pub fn find(configuration: &UsbConfigurationDesc) -> Option<NcmFunction> {
        Self::find_cdc_ncm(configuration)
    }

    fn find_cdc_ncm(configuration: &UsbConfigurationDesc) -> Option<NcmFunction> {
        let control = configuration
            .interfaces
            .iter()
            .find(|it| it.class == CONTROL_CLASS && it.subclass == CONTROL_SUBCLASS)?;
        let data = configuration
            .interfaces
            .iter()
            .filter(|it| it.class == DATA_CLASS && bulk_endpoints(it).is_some())
            .min_by_key(|it| {
                if it.alternate_setting == DATA_ALTERNATE_SETTING {
                    0
                } else {
                    1
                }
            })?;
        let (bulk_in, bulk_out) = bulk_endpoints(data)?;
        let status_in = single(
            control
                .endpoints
                .iter()
                .filter(|it| endpoint_direction(it) == USB_DIR_IN && endpoint_type(it) == USB_ENDPOINT_XFER_INT),
        )
        .copied();
        Some(NcmFunction {
            control: control.clone(),
            data: data.clone(),
            status_in,
            bulk_in,
            bulk_out,
        })
    }
}

fn bulk_endpoints(usb_interface: &UsbInterfaceDesc) -> Option<(UsbEndpointDesc, UsbEndpointDesc)> {
    let endpoints = &usb_interface.endpoints;
    let input = single(
        endpoints
            .iter()
            .filter(|it| endpoint_direction(it) == USB_DIR_IN && endpoint_type(it) == USB_ENDPOINT_XFER_BULK),
    );
    let output = single(
        endpoints
            .iter()
            .filter(|it| endpoint_direction(it) == USB_DIR_OUT && endpoint_type(it) == USB_ENDPOINT_XFER_BULK),
    );
    match (input, output) {
        (Some(input), Some(output)) => Some((*input, *output)),
        _ => None,
    }
}

fn single<'a>(mut items: impl Iterator<Item = &'a UsbEndpointDesc>) -> Option<&'a UsbEndpointDesc> {
    let first = items.next()?;
    if items.next().is_some() { None } else { Some(first) }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BULK: u8 = 0x02;
    const INTERRUPT: u8 = 0x03;

    fn endpoint(address: u8, attributes: u8, max_packet_size: u16) -> UsbEndpointDesc {
        UsbEndpointDesc {
            address,
            attributes,
            max_packet_size,
        }
    }

    fn interface(
        number: u8,
        alternate_setting: u8,
        class: u8,
        subclass: u8,
        protocol: u8,
        endpoints: Vec<UsbEndpointDesc>,
    ) -> UsbInterfaceDesc {
        UsbInterfaceDesc {
            number,
            alternate_setting,
            class,
            subclass,
            protocol,
            endpoints,
        }
    }

    fn configuration(interfaces: Vec<UsbInterfaceDesc>) -> UsbConfigurationDesc {
        UsbConfigurationDesc {
            value: 5,
            interfaces,
            raw: Vec::new(),
        }
    }

    fn usbmux() -> UsbInterfaceDesc {
        interface(
            0,
            0,
            0xff,
            0xfe,
            0x02,
            vec![endpoint(0x04, BULK, 512), endpoint(0x85, BULK, 512)],
        )
    }

    fn apple_ethernet() -> UsbInterfaceDesc {
        interface(
            4,
            0,
            APPLE_ETHERNET_CLASS,
            APPLE_ETHERNET_SUBCLASS,
            APPLE_ETHERNET_PROTOCOL,
            Vec::new(),
        )
    }

    #[test]
    fn finds_the_ncm_function_in_an_iphone_car_play_configuration() {
        let configuration = configuration(vec![
            usbmux(),
            interface(
                1,
                0,
                CONTROL_CLASS,
                CONTROL_SUBCLASS,
                0,
                vec![endpoint(0x87, INTERRUPT, 16)],
            ),
            interface(2, 0, DATA_CLASS, 0, 1, Vec::new()),
            interface(
                2,
                1,
                DATA_CLASS,
                0,
                1,
                vec![endpoint(0x86, BULK, 512), endpoint(0x06, BULK, 512)],
            ),
            apple_ethernet(),
        ]);

        let function = NcmFunctionDiscovery::find(&configuration).unwrap();

        assert_eq!(1, function.control.number);
        assert_eq!(2, function.data.number);
        assert_eq!(1, function.data.alternate_setting);
        assert_eq!(Some(endpoint(0x87, INTERRUPT, 16)), function.status_in);
        assert_eq!(endpoint(0x86, BULK, 512), function.bulk_in);
        assert_eq!(endpoint(0x06, BULK, 512), function.bulk_out);
    }

    #[test]
    fn finds_apples_same_interface_alternate_setting_layout() {
        let configuration = configuration(vec![
            usbmux(),
            interface(
                1,
                0,
                CONTROL_CLASS,
                CONTROL_SUBCLASS,
                0,
                vec![endpoint(0x87, INTERRUPT, 16)],
            ),
            interface(
                1,
                1,
                DATA_CLASS,
                0,
                1,
                vec![endpoint(0x86, BULK, 512), endpoint(0x06, BULK, 512)],
            ),
        ]);

        let function = NcmFunctionDiscovery::find(&configuration).unwrap();

        assert_eq!(function.control.number, function.data.number);
        assert_eq!(0, function.control.alternate_setting);
        assert_eq!(1, function.data.alternate_setting);
        assert_eq!(endpoint(0x86, BULK, 512), function.bulk_in);
        assert_eq!(endpoint(0x06, BULK, 512), function.bulk_out);
    }

    #[test]
    fn the_status_endpoint_is_optional() {
        let configuration = configuration(vec![
            interface(1, 0, CONTROL_CLASS, CONTROL_SUBCLASS, 0, Vec::new()),
            interface(
                2,
                1,
                DATA_CLASS,
                0,
                1,
                vec![endpoint(0x86, BULK, 512), endpoint(0x06, BULK, 512)],
            ),
        ]);

        let function = NcmFunctionDiscovery::find(&configuration).unwrap();

        assert_eq!(None, function.status_in);
    }

    #[test]
    fn an_ambiguous_status_endpoint_is_ignored() {
        let configuration = configuration(vec![
            interface(
                1,
                0,
                CONTROL_CLASS,
                CONTROL_SUBCLASS,
                0,
                vec![endpoint(0x87, INTERRUPT, 16), endpoint(0x88, INTERRUPT, 16)],
            ),
            interface(
                2,
                1,
                DATA_CLASS,
                0,
                1,
                vec![endpoint(0x86, BULK, 512), endpoint(0x06, BULK, 512)],
            ),
        ]);

        assert_eq!(None, NcmFunctionDiscovery::find(&configuration).unwrap().status_in);
    }

    #[test]
    fn prefers_alternate_setting_one_over_an_earlier_data_setting() {
        let configuration = configuration(vec![
            interface(1, 0, CONTROL_CLASS, CONTROL_SUBCLASS, 0, Vec::new()),
            interface(
                2,
                0,
                DATA_CLASS,
                0,
                1,
                vec![endpoint(0x82, BULK, 64), endpoint(0x02, BULK, 64)],
            ),
            interface(
                2,
                1,
                DATA_CLASS,
                0,
                1,
                vec![endpoint(0x86, BULK, 512), endpoint(0x06, BULK, 512)],
            ),
        ]);

        let function = NcmFunctionDiscovery::find(&configuration).unwrap();

        assert_eq!(1, function.data.alternate_setting);
        assert_eq!(endpoint(0x86, BULK, 512), function.bulk_in);
    }

    #[test]
    fn requires_a_control_interface_and_two_bulk_endpoints() {
        let data = interface(
            2,
            1,
            DATA_CLASS,
            0,
            1,
            vec![endpoint(0x86, BULK, 512), endpoint(0x06, BULK, 512)],
        );
        assert_eq!(
            None,
            NcmFunctionDiscovery::find(&configuration(vec![usbmux(), data.clone()]))
        );

        let control = interface(1, 0, CONTROL_CLASS, CONTROL_SUBCLASS, 0, Vec::new());
        let one_way = interface(2, 1, DATA_CLASS, 0, 1, vec![endpoint(0x86, BULK, 512)]);
        assert_eq!(
            None,
            NcmFunctionDiscovery::find(&configuration(vec![control.clone(), one_way]))
        );
        let two_in = interface(
            2,
            1,
            DATA_CLASS,
            0,
            1,
            vec![
                endpoint(0x86, BULK, 512),
                endpoint(0x87, BULK, 512),
                endpoint(0x06, BULK, 512),
            ],
        );
        assert_eq!(None, NcmFunctionDiscovery::find(&configuration(vec![control, two_in])));
    }
}
