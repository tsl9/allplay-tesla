// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/airplay/Tlv8Codec.kt).

use std::collections::HashMap;

const SEPARATOR_TYPE: u8 = 0xff;
const MAX_FRAGMENT: usize = 255;

pub const TYPE_METHOD: u8 = 0;
pub const TYPE_IDENTIFIER: u8 = 1;
pub const TYPE_SALT: u8 = 2;
pub const TYPE_PUBLIC_KEY: u8 = 3;
pub const TYPE_PROOF: u8 = 4;
pub const TYPE_ENCRYPTED_DATA: u8 = 5;
pub const TYPE_STATE: u8 = 6;
pub const TYPE_ERROR: u8 = 7;
pub const TYPE_SIGNATURE: u8 = 10;
const ERROR_AUTHENTICATION: u8 = 2;

pub type Tlv8Item<'a> = (u8, &'a [u8]);
pub type Tlv8Map = HashMap<u8, Vec<u8>>;

pub struct Tlv8Codec;

impl Tlv8Codec {
    pub fn encode(items: &[Tlv8Item<'_>]) -> Vec<u8> {
        let mut output = Vec::new();
        let mut previous_type = None;
        for &(kind, value) in items {
            if previous_type == Some(kind) {
                output.extend_from_slice(&[SEPARATOR_TYPE, 0]);
            }
            if value.is_empty() {
                output.extend_from_slice(&[kind, 0]);
            }
            for fragment in value.chunks(MAX_FRAGMENT) {
                output.extend_from_slice(&[kind, fragment.len() as u8]);
                output.extend_from_slice(fragment);
            }
            previous_type = Some(kind);
        }
        output
    }

    pub fn decode(mut buffer: &[u8]) -> Tlv8Map {
        let mut output = Tlv8Map::new();
        let mut continuation = None;
        while let [kind, length, rest @ ..] = buffer {
            let Some((value, tail)) = rest.split_at_checked(usize::from(*length)) else {
                break;
            };
            if continuation == Some(*kind) {
                output.entry(*kind).or_default().extend_from_slice(value);
            } else {
                output.insert(*kind, value.to_vec());
            }
            continuation = (value.len() == MAX_FRAGMENT).then_some(*kind);
            buffer = tail;
        }
        output
    }
}

pub(super) fn state(tlv: &Tlv8Map) -> u8 {
    tlv.get(&TYPE_STATE)
        .and_then(|value| value.first())
        .copied()
        .unwrap_or(0)
}

pub(super) fn err(state: u8) -> Vec<u8> {
    Tlv8Codec::encode(&[(TYPE_STATE, &[state]), (TYPE_ERROR, &[ERROR_AUTHENTICATION])])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fragments_and_reassembles_600_bytes() {
        let value: Vec<_> = (0..600).map(|index| index as u8).collect();
        let encoded = Tlv8Codec::encode(&[(3, &value)]);
        assert_eq!(encoded.len(), 606);
        assert_eq!(&encoded[..2], &[3, 255]);
        assert_eq!(&encoded[257..259], &[3, 255]);
        assert_eq!(&encoded[514..516], &[3, 90]);
        assert_eq!(Tlv8Codec::decode(&encoded)[&3], value);
    }

    #[test]
    fn separator_stops_continuation_and_short_repeats_replace() {
        let encoded = Tlv8Codec::encode(&[(1, &[42; 255]), (1, b"a"), (1, b"")]);
        assert_eq!(&encoded[257..], &[255, 0, 1, 1, b'a', 255, 0, 1, 0]);
        let decoded = Tlv8Codec::decode(&encoded);
        assert!(decoded[&1].is_empty());
        assert!(decoded[&255].is_empty());
        assert_eq!(Tlv8Codec::decode(&[1, 1, 2, 1, 1, 3, 1, 2, 4])[&1], [3]);
    }
}
