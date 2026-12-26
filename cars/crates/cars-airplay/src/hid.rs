// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/airplay/AirPlayHid.kt).

use cars_plist::{Dict, Value};

/// One normalized touch contact (0..1 coordinates).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AirPlayContact {
    pub id: i32,
    pub x: f64,
    pub y: f64,
    pub down: bool,
}

/// Momentary knob and button state for the head-unit rotary controller.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct AirPlayKnobState {
    pub select: bool,
    pub home: bool,
    pub back: bool,
    pub x: i32,
    pub y: i32,
    pub wheel: i32,
}

pub struct AirPlayHid;

impl AirPlayHid {
    pub const TOUCH_HID_UID: i32 = 0x2a2a2a2a;
    pub const KNOB_HID_UID: i32 = 0x2a2a2a2b;
    pub const MEDIA_HID_UID: i32 = 0x2a2a2a2c;
    pub const TELEPHONY_HID_UID: i32 = 0x2a2a2a2d;

    pub const TOUCH_CONTACTS: usize = 2;
    const BYTES_PER_FINGER: usize = 6;

    pub fn touch_hid_device(x_max: i32, y_max: i32, display_uuid: &str) -> Dict {
        Self::hid_device_entry(
            Self::TOUCH_HID_UID,
            "xcertplay Touchscreen",
            Self::multitouch_descriptor(x_max, y_max),
            display_uuid,
        )
    }

    pub fn knob_hid_device(display_uuid: &str) -> Dict {
        Self::hid_device_entry(
            Self::KNOB_HID_UID,
            "xcertplay Knob",
            Self::knob_descriptor(),
            display_uuid,
        )
    }

    pub fn media_hid_device(display_uuid: &str) -> Dict {
        Self::hid_device_entry(
            Self::MEDIA_HID_UID,
            "xcertplay Media",
            Self::media_descriptor(),
            display_uuid,
        )
    }

    pub fn telephony_hid_device(display_uuid: &str) -> Dict {
        Self::hid_device_entry(
            Self::TELEPHONY_HID_UID,
            "xcertplay Telephony",
            Self::telephony_descriptor(),
            display_uuid,
        )
    }

    pub fn touch_report(contacts: &[AirPlayContact]) -> Vec<u8> {
        let mut report = vec![0; Self::BYTES_PER_FINGER * Self::TOUCH_CONTACTS];
        for slot in 0..Self::TOUCH_CONTACTS {
            let offset = slot * Self::BYTES_PER_FINGER;
            report[offset] = slot as u8;
            let Some(contact) = contacts.iter().find(|contact| contact.id == slot as i32) else {
                continue;
            };
            report[offset + 1] = u8::from(contact.down);
            write_u16_le(&mut report, offset + 2, rounded_coordinate(contact.x));
            write_u16_le(&mut report, offset + 4, rounded_coordinate(contact.y));
        }
        report
    }

    pub fn knob_report(state: &AirPlayKnobState) -> Vec<u8> {
        vec![
            u8::from(state.select) | if state.home { 0x02 } else { 0 } | if state.back { 0x04 } else { 0 },
            clamp_axis(state.x),
            clamp_axis(state.y),
            clamp_axis(state.wheel),
        ]
    }

    pub fn media_report(index: i32) -> Vec<u8> {
        vec![index as u8]
    }

    pub fn telephony_report(index: i32) -> Vec<u8> {
        vec![index as u8]
    }

    fn hid_device_entry(uid: i32, name: &str, descriptor: Vec<u8>, display_uuid: &str) -> Dict {
        let mut entry = Dict::new();
        entry.insert("hidProductID".into(), Value::Int(1));
        entry.insert("hidVendorID".into(), Value::Int(2));
        entry.insert("hidCountryCode".into(), Value::Int(0));
        entry.insert("uuid".into(), Value::String(format!("{uid:x}")));
        entry.insert("name".into(), Value::String(name.into()));
        entry.insert("displayUUID".into(), Value::String(display_uuid.into()));
        entry.insert("hidDescriptor".into(), Value::Data(descriptor));
        entry
    }

    fn multitouch_descriptor(x_max: i32, y_max: i32) -> Vec<u8> {
        let mut bytes = vec![0x05, 0x0d, 0x09, 0x04, 0xa1, 0x01];
        for _ in 0..Self::TOUCH_CONTACTS {
            bytes.extend_from_slice(&Self::finger_collection(x_max, y_max));
        }
        bytes.push(0xc0);
        bytes
    }

    fn finger_collection(x_max: i32, y_max: i32) -> Vec<u8> {
        vec![
            0x05,
            0x0d,
            0x09,
            0x22,
            0xa1,
            0x02,
            0x09,
            0x38,
            0x75,
            0x08,
            0x95,
            0x01,
            0x81,
            0x02,
            0x15,
            0x00,
            0x25,
            0x01,
            0x09,
            0x33,
            0x75,
            0x01,
            0x95,
            0x01,
            0x81,
            0x02,
            0x95,
            0x07,
            0x81,
            0x03,
            0x05,
            0x01,
            0x26,
            (x_max & 0xff) as u8,
            ((x_max >> 8) & 0xff) as u8,
            0x09,
            0x30,
            0x75,
            0x10,
            0x95,
            0x01,
            0x81,
            0x02,
            0x26,
            (y_max & 0xff) as u8,
            ((y_max >> 8) & 0xff) as u8,
            0x09,
            0x31,
            0x81,
            0x02,
            0xc0,
        ]
    }

    fn knob_descriptor() -> Vec<u8> {
        descriptor(&[
            0x05, 0x01, 0x09, 0x08, 0xa1, 0x01, 0x05, 0x09, 0x09, 0x01, 0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x01,
            0x81, 0x02, 0x05, 0x0c, 0x0a, 0x23, 0x02, 0x0a, 0x24, 0x02, 0x95, 0x02, 0x81, 0x02, 0x95, 0x05, 0x81, 0x01,
            0x05, 0x01, 0x09, 0x01, 0xa1, 0x00, 0x09, 0x30, 0x09, 0x31, 0x15, 0x81, 0x25, 0x7f, 0x75, 0x08, 0x95, 0x02,
            0x81, 0x02, 0xc0, 0x09, 0x38, 0x15, 0x81, 0x25, 0x7f, 0x75, 0x08, 0x95, 0x01, 0x81, 0x06, 0xc0,
        ])
    }

    fn media_descriptor() -> Vec<u8> {
        descriptor(&[
            0x05, 0x0c, 0x09, 0x01, 0xa1, 0x01, 0x15, 0x00, 0x25, 0x06, 0x05, 0x0c, 0x0a, 0x00, 0x00, 0x0a, 0xb0, 0x00,
            0x0a, 0xb1, 0x00, 0x0a, 0xcd, 0x00, 0x0a, 0xb5, 0x00, 0x0a, 0xb6, 0x00, 0x0a, 0x9e, 0x02, 0x75, 0x08, 0x95,
            0x01, 0x81, 0x00, 0xc0,
        ])
    }

    fn telephony_descriptor() -> Vec<u8> {
        descriptor(&[
            0x05, 0x0b, 0x09, 0x07, 0xa1, 0x01, 0x15, 0x00, 0x25, 0x11, 0x05, 0x0b, 0x09, 0x00, 0x09, 0x20, 0x09, 0x21,
            0x09, 0x26, 0x09, 0x2f, 0x09, 0xb0, 0x09, 0xb1, 0x09, 0xb2, 0x09, 0xb3, 0x09, 0xb4, 0x09, 0xb5, 0x09, 0xb6,
            0x09, 0xb7, 0x09, 0xb8, 0x09, 0xb9, 0x09, 0xba, 0x09, 0xbb, 0x05, 0x07, 0x09, 0x2a, 0x75, 0x08, 0x95, 0x01,
            0x81, 0x00, 0xc0,
        ])
    }
}

fn descriptor(bytes: &[i32]) -> Vec<u8> {
    bytes.iter().map(|byte| *byte as u8).collect()
}

fn clamp_axis(value: i32) -> u8 {
    value.clamp(-127, 127) as u8
}

fn rounded_coordinate(value: f64) -> i32 {
    (value.max(0.0).round() as i64) as i32
}

fn write_u16_le(target: &mut [u8], offset: usize, value: i32) {
    target[offset] = (value & 0xff) as u8;
    target[offset + 1] = ((value >> 8) & 0xff) as u8;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn touchscreen_coordinates_remain_absolute_sixteen_bit_values_for_both_contacts() {
        let device = AirPlayHid::touch_hid_device(1920, 1080, "test-display");
        let descriptor = device["hidDescriptor"].as_data().unwrap();
        let fields: Vec<_> = input_fields(descriptor)
            .into_iter()
            .filter(|field| field.page == 1 && (field.usages.contains(&0x30) || field.usages.contains(&0x31)))
            .collect();
        assert_eq!(fields.len(), 4);
        assert!(
            fields
                .iter()
                .all(|field| field.size == 16 && field.count == 1 && field.flags == 0x02)
        );
        assert_eq!(
            fields.iter().map(|field| field.usages[0]).collect::<Vec<_>>(),
            vec![0x30, 0x31, 0x30, 0x31]
        );
    }

    #[test]
    fn a_report_carries_every_contact_where_the_descriptor_puts_it() {
        let device = AirPlayHid::touch_hid_device(1920, 1080, "test-display");
        let fields = input_fields(device["hidDescriptor"].as_data().unwrap());
        let report = AirPlayHid::touch_report(&[
            AirPlayContact {
                id: 1,
                x: 1500.0,
                y: 900.0,
                down: true,
            },
            AirPlayContact {
                id: 0,
                x: 300.0,
                y: 400.0,
                down: false,
            },
        ]);
        let bits: i32 = fields.iter().map(|field| field.size * field.count).sum();
        assert_eq!(report.len() * 8, bits as usize);
        let mut offset = 0;
        let mut values = Vec::new();
        for field in &fields {
            for _ in 0..field.count {
                if field.flags & 0x01 == 0 {
                    values.push((field.page, field.usages[0], read_bits(&report, offset, field.size)));
                }
                offset += field.size;
            }
        }
        assert_eq!(
            values,
            vec![
                (0x0d, 0x38, 0),
                (0x0d, 0x33, 0),
                (0x01, 0x30, 300),
                (0x01, 0x31, 400),
                (0x0d, 0x38, 1),
                (0x0d, 0x33, 1),
                (0x01, 0x30, 1500),
                (0x01, 0x31, 900),
            ]
        );
    }

    #[test]
    fn a_slot_without_a_contact_reports_its_index_and_no_touch() {
        assert_eq!(AirPlayHid::touch_report(&[]), vec![0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0]);
    }

    fn read_bits(report: &[u8], offset: i32, size: i32) -> i32 {
        (0..size).fold(0, |value, bit| {
            let at = (offset + bit) as usize;
            value | (i32::from((report[at / 8] >> (at % 8)) & 1) << bit)
        })
    }

    #[test]
    fn legacy_knob_coordinates_stay_absolute_while_wheel_movement_remains_relative() {
        let device = AirPlayHid::knob_hid_device("test-display");
        let fields = input_fields(device["hidDescriptor"].as_data().unwrap());
        let coordinates = fields
            .iter()
            .find(|field| field.page == 1 && field.usages == vec![0x30, 0x31])
            .unwrap();
        let wheel = fields
            .iter()
            .find(|field| field.page == 1 && field.usages == vec![0x38])
            .unwrap();
        assert_eq!(coordinates.flags, 0x02);
        assert_eq!(coordinates.size, 8);
        assert_eq!(coordinates.count, 2);
        assert_eq!(wheel.flags, 0x06);
        assert_eq!(wheel.size, 8);
        assert_eq!(wheel.count, 1);
    }

    #[test]
    fn hid_devices_carry_their_descriptor_values() {
        let device = AirPlayHid::touch_hid_device(1920, 1080, "test-display");
        assert_eq!(device["hidProductID"].as_i64(), Some(1));
        assert_eq!(device["hidVendorID"].as_i64(), Some(2));
        assert_eq!(device["hidCountryCode"].as_i64(), Some(0));
        assert_eq!(device["uuid"].as_str(), Some("2a2a2a2a"));
        assert_eq!(device["name"].as_str(), Some("xcertplay Touchscreen"));
        assert_eq!(device["displayUUID"].as_str(), Some("test-display"));
    }

    #[test]
    fn knob_media_and_telephony_reports_are_single_wire_values() {
        let state = AirPlayKnobState {
            select: true,
            home: true,
            back: true,
            x: -200,
            y: 127,
            wheel: 200,
        };
        assert_eq!(AirPlayHid::knob_report(&state), vec![0x07, 0x81, 0x7f, 0x7f]);
        assert_eq!(AirPlayHid::media_report(0x1cd), vec![0xcd]);
        assert_eq!(AirPlayHid::telephony_report(0x12a), vec![0x2a]);
    }

    #[derive(Debug)]
    struct InputField {
        page: i32,
        usages: Vec<i32>,
        size: i32,
        count: i32,
        flags: i32,
    }

    fn input_fields(descriptor: &[u8]) -> Vec<InputField> {
        let mut fields = Vec::new();
        let mut usages = Vec::new();
        let mut page = 0;
        let mut report_size = 0;
        let mut report_count = 0;
        let mut offset = 0;
        while offset < descriptor.len() {
            let prefix = i32::from(descriptor[offset]);
            offset += 1;
            assert_ne!(prefix, 0xfe, "Only HID short items are expected");
            let size = if prefix & 3 == 3 { 4 } else { prefix & 3 };
            let mut value = 0;
            for byte in 0..size {
                value |= i32::from(descriptor[offset]) << (8 * byte);
                offset += 1;
            }
            let kind = (prefix >> 2) & 3;
            let tag = prefix >> 4;
            match kind {
                1 => match tag {
                    0 => page = value,
                    7 => report_size = value,
                    9 => report_count = value,
                    _ => {}
                },
                2 if tag == 0 => usages.push(value),
                0 => {
                    if tag == 8 {
                        fields.push(InputField {
                            page,
                            usages: usages.clone(),
                            size: report_size,
                            count: report_count,
                            flags: value,
                        });
                    }
                    usages.clear();
                }
                _ => {}
            }
        }
        fields
    }
}
