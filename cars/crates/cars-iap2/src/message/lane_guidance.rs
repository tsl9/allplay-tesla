// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/iap2/message/Iap2LaneGuidance.kt).

use crate::wire::parameter::{Iap2Parameter, Iap2ParameterList};

/// One lane from iAP2 `0x5204 LaneGuidanceInfoUpdate`.
///
/// Field ids come from the iOS `AccessoryNavigation.framework` and the RGI hook's TLV tables: outer id 2
/// carries a lane, and inside it 0 = index, 1 = status, 2 = angle, 3 = angle-highlight. Angles are signed
/// degrees: 0 straight, positive right, negative left (measured on the car).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LaneGuidanceLane {
    pub index: u16,
    pub status: u8,
    pub angle: i16,
    pub highlight_angle: Option<i16>,
}

impl LaneGuidanceLane {
    /// The car marks the lane it recommends with status 2 (measured on the car).
    pub fn recommended(&self) -> bool {
        self.status == 2
    }
}

/// Parser for the lane list in iAP2 `0x5204`.
pub struct Iap2LaneGuidance;

impl Iap2LaneGuidance {
    const LANE_INFORMATION: u16 = 0x0002;
    const FIELD_INDEX: u16 = 0x0000;
    const FIELD_STATUS: u16 = 0x0001;
    const FIELD_ANGLE: u16 = 0x0002;
    const FIELD_ANGLE_HIGHLIGHT: u16 = 0x0003;

    /// Every lane carried by one `0x5204` payload. A malformed payload yields an empty list rather than an
    /// error: lane guidance is optional and must never break the session.
    pub fn parse(payload: &[u8]) -> Vec<LaneGuidanceLane> {
        let Ok(outer) = Iap2ParameterList::parse(payload) else {
            return Vec::new();
        };
        let mut lanes: Vec<LaneGuidanceLane> = outer
            .all(Self::LANE_INFORMATION)
            .into_iter()
            .filter_map(|parameter| {
                let fields = Iap2ParameterList::parse(parameter.payload()).ok()?;
                Some(LaneGuidanceLane {
                    index: fields.first(Self::FIELD_INDEX).map_or(0, u16_of),
                    status: fields.first(Self::FIELD_STATUS).map_or(0, u8_of),
                    angle: fields.first(Self::FIELD_ANGLE).map_or(0, s16_of),
                    highlight_angle: fields.first(Self::FIELD_ANGLE_HIGHLIGHT).map(s16_of),
                })
            })
            .collect();
        lanes.sort_by_key(|lane| lane.index);
        lanes
    }
}

fn u16_of(parameter: &Iap2Parameter) -> u16 {
    match parameter.payload() {
        [high, low, ..] => u16::from_be_bytes([*high, *low]),
        _ => 0,
    }
}

fn u8_of(parameter: &Iap2Parameter) -> u8 {
    parameter.payload().first().copied().unwrap_or(0)
}

fn s16_of(parameter: &Iap2Parameter) -> i16 {
    u16_of(parameter) as i16
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Vec<u8> {
        hex(concat!(
            "00 06 00 00 00 2a",
            " 00 06 00 01 00 00",
            " 00 15 00 02 00 06 00 00 00 00 00 05 00 01 00 00 06 00 02 ff a6",
            " 00 15 00 02 00 06 00 00 00 01 00 05 00 01 00 00 06 00 02 00 00",
            " 00 1b 00 02 00 06 00 00 00 02 00 05 00 01 02 00 06 00 02 00 00",
            " 00 06 00 03 00 5a",
        ))
    }

    fn hex(text: &str) -> Vec<u8> {
        text.split(' ')
            .filter(|part| !part.trim().is_empty())
            .map(|part| u8::from_str_radix(part, 16).unwrap())
            .collect()
    }

    #[test]
    fn the_captured_payload_has_three_lanes() {
        let lanes = Iap2LaneGuidance::parse(&sample());
        assert_eq!(lanes.len(), 3);
        assert_eq!(lanes.iter().map(|lane| lane.index).collect::<Vec<_>>(), vec![0, 1, 2]);
    }

    #[test]
    fn angles_are_signed_degrees() {
        let lanes = Iap2LaneGuidance::parse(&sample());
        assert_eq!(lanes[0].angle, -90);
        assert_eq!(lanes[1].angle, 0);
        assert_eq!(lanes[2].angle, 0);
    }

    #[test]
    fn the_third_lane_is_recommended_and_highlighted() {
        let lanes = Iap2LaneGuidance::parse(&sample());
        assert_eq!(lanes[0].status, 0);
        assert_eq!(lanes[1].status, 0);
        assert_eq!(lanes[2].status, 2);
        assert!(lanes[2].recommended());
        assert_eq!(lanes[2].highlight_angle, Some(90));
        assert_eq!(lanes[0].highlight_angle, None);
    }

    #[test]
    fn a_malformed_payload_yields_no_lanes() {
        assert_eq!(Iap2LaneGuidance::parse(&[0, 1, 2]), Vec::<LaneGuidanceLane>::new());
    }

    #[test]
    fn lanes_are_sorted_by_index_and_bad_lanes_are_skipped() {
        let lane = |index: u8| -> Vec<u8> { vec![0, 0x0e, 0, 2, 0, 6, 0, 0, 0, index, 0, 4, 0, 1] };
        let mut payload = lane(2);
        payload.extend(lane(0));
        payload.extend([0, 9, 0, 2, 0, 7, 0, 0, 1]);
        let lanes = Iap2LaneGuidance::parse(&payload);
        assert_eq!(lanes.iter().map(|lane| lane.index).collect::<Vec<_>>(), vec![0, 2]);
    }
}
