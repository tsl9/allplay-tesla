// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/airplay/Bytes.kt).

pub fn concat_bytes(arrays: &[&[u8]]) -> Vec<u8> {
    let mut output = Vec::with_capacity(arrays.iter().map(|array| array.len()).sum());
    for array in arrays {
        output.extend_from_slice(array);
    }
    output
}

/// US-ASCII encoding as the JVM does it: unmappable characters become '?'.
pub fn ascii_bytes(text: &str) -> Vec<u8> {
    text.chars()
        .map(|c| if c.is_ascii() { c as u8 } else { b'?' })
        .collect()
}

pub fn to_hex_string(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for &value in bytes {
        output.push(ALPHABET[usize::from(value >> 4)] as char);
        output.push(ALPHABET[usize::from(value & 0x0f)] as char);
    }
    output
}

/// Parses hexadecimal text (either case, optional whitespace between bytes); None when malformed.
pub fn from_hex(text: &str) -> Option<Vec<u8>> {
    let digits: Vec<u8> = text.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    let (pairs, rest) = digits.as_chunks::<2>();
    if !rest.is_empty() {
        return None;
    }
    pairs
        .iter()
        .map(|pair| {
            let high = char::from(pair[0]).to_digit(16)?;
            let low = char::from(pair[1]).to_digit(16)?;
            u8::try_from(high * 16 + low).ok()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concat_keeps_order() {
        assert_eq!(concat_bytes(&[b"ab", b"", b"c"]), b"abc".to_vec());
        assert!(concat_bytes(&[]).is_empty());
    }

    #[test]
    fn ascii_replaces_unmappable() {
        assert_eq!(ascii_bytes("Pair-Verify"), b"Pair-Verify".to_vec());
        assert_eq!(ascii_bytes("a\u{e9}b"), b"a?b".to_vec());
    }

    #[test]
    fn hex_round_trip() {
        assert_eq!(to_hex_string(&[0x00, 0x0f, 0xa5, 0xff]), "000fa5ff");
        assert_eq!(from_hex("000FA5ff"), Some(vec![0x00, 0x0f, 0xa5, 0xff]));
        assert_eq!(from_hex("00 0f"), Some(vec![0x00, 0x0f]));
        assert_eq!(from_hex("abc"), None);
        assert_eq!(from_hex("zz"), None);
    }
}
