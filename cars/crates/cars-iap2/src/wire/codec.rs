// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/iap2/wire/Iap2WireCodec.kt).

use crate::Iap2Error;

pub struct Iap2WireCodec;

impl Iap2WireCodec {
    pub fn void() -> Vec<u8> {
        Vec::new()
    }

    pub fn u8(value: u8) -> Vec<u8> {
        vec![value]
    }

    pub fn i8(value: i8) -> Vec<u8> {
        value.to_be_bytes().to_vec()
    }

    pub fn bool(value: bool) -> Vec<u8> {
        Self::u8(u8::from(value))
    }

    pub fn u16(value: u16) -> Vec<u8> {
        value.to_be_bytes().to_vec()
    }

    pub fn i16(value: i16) -> Vec<u8> {
        value.to_be_bytes().to_vec()
    }

    pub fn u32(value: u32) -> Vec<u8> {
        value.to_be_bytes().to_vec()
    }

    pub fn i32(value: i32) -> Vec<u8> {
        value.to_be_bytes().to_vec()
    }

    pub fn u64(value: u64) -> Vec<u8> {
        value.to_be_bytes().to_vec()
    }

    pub fn bytes(value: &[u8]) -> Vec<u8> {
        value.to_vec()
    }

    pub fn string(value: &str) -> Result<Vec<u8>, Iap2Error> {
        if value.contains('\u{0}') {
            return Err(Iap2Error::InvalidArgument(
                "NUL-terminated strings must not contain U+0000".to_string(),
            ));
        }
        let mut encoded = value.as_bytes().to_vec();
        encoded.push(0);
        Ok(encoded)
    }

    pub fn strings<S: AsRef<str>>(values: &[S]) -> Result<Vec<u8>, Iap2Error> {
        let mut output = Vec::new();
        for value in values {
            output.extend_from_slice(&Self::string(value.as_ref())?);
        }
        Ok(output)
    }

    pub fn u16_list(values: &[u16]) -> Vec<u8> {
        values.iter().flat_map(|value| value.to_be_bytes()).collect()
    }

    pub fn read_u8(bytes: &[u8], offset: usize) -> Result<u8, Iap2Error> {
        let [value] = read_array::<1>(bytes, offset)?;
        Ok(value)
    }

    pub fn read_i8(bytes: &[u8], offset: usize) -> Result<i8, Iap2Error> {
        Ok(i8::from_be_bytes(read_array::<1>(bytes, offset)?))
    }

    pub fn read_bool(bytes: &[u8], offset: usize, nonzero_is_true: bool) -> Result<bool, Iap2Error> {
        let value = Self::read_u8(bytes, offset)?;
        Ok(if nonzero_is_true { value != 0 } else { value == 1 })
    }

    pub fn read_u16(bytes: &[u8], offset: usize) -> Result<u16, Iap2Error> {
        Ok(u16::from_be_bytes(read_array::<2>(bytes, offset)?))
    }

    pub fn read_i16(bytes: &[u8], offset: usize) -> Result<i16, Iap2Error> {
        Ok(i16::from_be_bytes(read_array::<2>(bytes, offset)?))
    }

    pub fn read_u32(bytes: &[u8], offset: usize) -> Result<u32, Iap2Error> {
        Ok(u32::from_be_bytes(read_array::<4>(bytes, offset)?))
    }

    pub fn read_i32(bytes: &[u8], offset: usize) -> Result<i32, Iap2Error> {
        Ok(i32::from_be_bytes(read_array::<4>(bytes, offset)?))
    }

    pub fn read_u64(bytes: &[u8], offset: usize) -> Result<u64, Iap2Error> {
        Ok(u64::from_be_bytes(read_array::<8>(bytes, offset)?))
    }

    pub fn read_bytes(payload: &[u8]) -> Vec<u8> {
        payload.to_vec()
    }

    pub fn read_string(payload: &[u8]) -> Result<String, Iap2Error> {
        match payload.split_last() {
            Some((0, content)) => Ok(String::from_utf8_lossy(content).into_owned()),
            _ => Err(Iap2Error::Protocol("CSM string is not NUL terminated".to_string())),
        }
    }

    pub fn read_strings(payload: &[u8]) -> Result<Vec<String>, Iap2Error> {
        if payload.is_empty() {
            return Ok(Vec::new());
        }
        if payload.last() != Some(&0) {
            return Err(Iap2Error::Protocol("CSM string[] is not NUL terminated".to_string()));
        }
        let mut values = Vec::new();
        let mut start = 0;
        for (index, byte) in payload.iter().enumerate() {
            if *byte != 0 {
                continue;
            }
            values.push(String::from_utf8_lossy(&payload[start..index]).into_owned());
            start = index + 1;
        }
        Ok(values)
    }

    pub fn read_u16_list(payload: &[u8]) -> Result<Vec<u16>, Iap2Error> {
        if !payload.len().is_multiple_of(2) {
            return Err(Iap2Error::Protocol(format!(
                "CSM u16[] payload has odd length {}",
                payload.len()
            )));
        }
        let (pairs, _) = payload.as_chunks::<2>();
        Ok(pairs.iter().map(|pair| u16::from_be_bytes(*pair)).collect())
    }
}

fn read_array<const N: usize>(bytes: &[u8], offset: usize) -> Result<[u8; N], Iap2Error> {
    offset
        .checked_add(N)
        .and_then(|end| bytes.get(offset..end))
        .and_then(|slice| <[u8; N]>::try_from(slice).ok())
        .ok_or_else(|| {
            Iap2Error::Protocol(format!(
                "CSM value needs {N} bytes at offset {offset}, payload has {}",
                bytes.len()
            ))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scalars_are_big_endian_and_round_trip() {
        assert_eq!(Iap2WireCodec::u16(0x1234), vec![0x12, 0x34]);
        assert_eq!(Iap2WireCodec::i16(-2), vec![0xff, 0xfe]);
        assert_eq!(Iap2WireCodec::u32(0x0102_0304), vec![1, 2, 3, 4]);
        assert_eq!(Iap2WireCodec::i32(-1), vec![0xff; 4]);
        assert_eq!(Iap2WireCodec::u64(0x0102_0304_0506_0708), vec![1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(Iap2WireCodec::i8(-128), vec![0x80]);
        assert_eq!(Iap2WireCodec::bool(true), vec![1]);

        assert_eq!(Iap2WireCodec::read_u16(&[0x12, 0x34], 0).unwrap(), 0x1234);
        assert_eq!(Iap2WireCodec::read_i16(&[0xff, 0xfe], 0).unwrap(), -2);
        assert_eq!(Iap2WireCodec::read_u32(&[9, 1, 2, 3, 4], 1).unwrap(), 0x0102_0304);
        assert_eq!(Iap2WireCodec::read_i32(&[0xff; 4], 0).unwrap(), -1);
        assert_eq!(
            Iap2WireCodec::read_u64(&[0x80, 0, 0, 0, 0, 0, 0, 1], 0).unwrap(),
            0x8000_0000_0000_0001
        );
        assert_eq!(Iap2WireCodec::read_i8(&[0x80], 0).unwrap(), -128);
        assert!(Iap2WireCodec::read_bool(&[2], 0, true).unwrap());
        assert!(!Iap2WireCodec::read_bool(&[2], 0, false).unwrap());
    }

    #[test]
    fn reads_past_the_end_are_errors_not_panics() {
        assert!(Iap2WireCodec::read_u8(&[], 0).is_err());
        assert!(Iap2WireCodec::read_u16(&[1], 0).is_err());
        assert!(Iap2WireCodec::read_u32(&[1, 2, 3, 4], 1).is_err());
        assert!(Iap2WireCodec::read_u64(&[0; 8], usize::MAX).is_err());
    }

    #[test]
    fn strings_are_nul_terminated() {
        assert_eq!(Iap2WireCodec::string("ab").unwrap(), b"ab\0".to_vec());
        assert!(matches!(
            Iap2WireCodec::string("a\0b"),
            Err(Iap2Error::InvalidArgument(_))
        ));
        assert_eq!(Iap2WireCodec::strings(&["a", "bc"]).unwrap(), b"a\0bc\0".to_vec());
        assert_eq!(Iap2WireCodec::read_string(b"hi\0").unwrap(), "hi");
        assert!(Iap2WireCodec::read_string(b"hi").is_err());
        assert!(Iap2WireCodec::read_string(b"").is_err());
        assert_eq!(
            Iap2WireCodec::read_strings(b"a\0\0c\0").unwrap(),
            vec!["a".to_string(), String::new(), "c".to_string()]
        );
        assert!(Iap2WireCodec::read_strings(b"").unwrap().is_empty());
        assert!(Iap2WireCodec::read_strings(b"a").is_err());
    }

    #[test]
    fn u16_lists_round_trip_and_reject_odd_lengths() {
        let encoded = Iap2WireCodec::u16_list(&[0x1d00, 0xaa01]);
        assert_eq!(encoded, vec![0x1d, 0x00, 0xaa, 0x01]);
        assert_eq!(Iap2WireCodec::read_u16_list(&encoded).unwrap(), vec![0x1d00, 0xaa01]);
        assert!(Iap2WireCodec::read_u16_list(&[1, 2, 3]).is_err());
    }
}
