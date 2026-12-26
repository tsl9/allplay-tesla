// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/airplay/BplistCodec.kt).

use crate::{Dict, PlistError, Value};

const MAGIC: &[u8; 8] = b"bplist00";
const MAX_DEPTH: usize = 32;
const WORK_PER_BYTE: u128 = 4;
const WORK_BASE: u128 = 1024;
const MAX_READS: u64 = 100_000;
const MAX_PAYLOAD_BYTES: u64 = 4 * 1024 * 1024;
const SMALL_PAYLOAD_BYTES: u64 = 64;
const INITIAL_CAPACITY: usize = 64;

pub fn decode(bytes: &[u8]) -> Result<Value, PlistError> {
    if bytes.len() < 40 {
        return Err(invalid("bplist: too short"));
    }
    if !bytes.starts_with(MAGIC) {
        return Err(invalid("bplist: bad magic"));
    }

    let trailer = bytes.len() - 32;
    let offset_size = usize::from(bytes[trailer + 6]);
    let ref_size = usize::from(bytes[trailer + 7]);
    if !(1..=8).contains(&offset_size) || !(1..=8).contains(&ref_size) {
        return Err(invalid("bplist: bad offset or reference size"));
    }
    let declared_objects = read_big_endian_i64(bytes, trailer + 8, 8)?;
    let top_object = read_big_endian_i64(bytes, trailer + 16, 8)?;
    let offset_table = read_big_endian_i64(bytes, trailer + 24, 8)?;
    if declared_objects < 1
        || declared_objects as u128 > trailer as u128
        || top_object < 0
        || top_object >= declared_objects
    {
        return Err(invalid("bplist: bad object count"));
    }
    if offset_table < i64::from(MAGIC.len() as u8)
        || offset_table as u128 > trailer as u128
        || offset_table as u128 + declared_objects as u128 * offset_size as u128 > trailer as u128
    {
        return Err(invalid("bplist: bad offset table"));
    }

    let object_count = declared_objects as usize;
    let table_start = offset_table as usize;
    let mut offsets = Vec::with_capacity(object_count);
    for index in 0..object_count {
        let offset = read_big_endian_i64(bytes, table_start + index * offset_size, offset_size)?;
        if offset < i64::from(MAGIC.len() as u8) || offset >= offset_table {
            return Err(invalid("bplist: object offset out of range"));
        }
        offsets.push(offset as usize);
    }

    let allowance = bytes.len() as u128 * WORK_PER_BYTE + WORK_BASE;
    let mut limits = Limits {
        reads: allowance.min(u128::from(MAX_READS)) as u64,
        payload: allowance.min(u128::from(MAX_PAYLOAD_BYTES)) as u64,
    };
    read_object(bytes, &offsets, ref_size, top_object as usize, 0, &mut limits)
}

pub fn encode(root: &Value) -> Result<Vec<u8>, PlistError> {
    let mut nodes = Vec::new();
    let top_index = add_node(root, &mut nodes)?;
    let ref_size = if nodes.len() > 0xffff {
        4
    } else if nodes.len() > 0xff {
        2
    } else {
        1
    };

    let mut output = Vec::new();
    output.extend_from_slice(MAGIC);
    let mut cursor = MAGIC.len();
    let mut offsets = Vec::with_capacity(nodes.len());
    for node in &nodes {
        offsets.push(cursor);
        let serialized = match node {
            Node::Leaf(body) => body.clone(),
            Node::Container { head, refs } => {
                let mut bytes = head.clone();
                bytes.extend_from_slice(&ref_bytes(refs, ref_size));
                bytes
            }
        };
        output.extend_from_slice(&serialized);
        cursor += serialized.len();
    }

    let offset_table_offset = cursor;
    let offset_size = if cursor > 0xffff {
        4
    } else if cursor > 0xff {
        2
    } else {
        1
    };
    for offset in offsets {
        output.extend_from_slice(&big_endian(offset as u64, offset_size));
    }

    let mut trailer = [0u8; 32];
    trailer[6] = offset_size as u8;
    trailer[7] = ref_size as u8;
    write_big_endian(&mut trailer, 8, nodes.len() as u64, 8);
    write_big_endian(&mut trailer, 16, top_index as u64, 8);
    write_big_endian(&mut trailer, 24, offset_table_offset as u64, 8);
    output.extend_from_slice(&trailer);
    Ok(output)
}

fn read_object(
    bytes: &[u8],
    offsets: &[usize],
    ref_size: usize,
    index: usize,
    depth: usize,
    limits: &mut Limits,
) -> Result<Value, PlistError> {
    if depth > MAX_DEPTH {
        return Err(invalid("bplist: nested too deep"));
    }
    if limits.reads == 0 {
        return Err(invalid("bplist: expands to more objects than its size allows"));
    }
    limits.reads -= 1;
    if index >= offsets.len() {
        return Err(invalid("bplist: reference out of range"));
    }

    let mut position = offsets[index];
    let marker_byte = *bytes
        .get(position)
        .ok_or_else(|| invalid("bplist: value runs past the data"))?;
    position += 1;
    let object_type = marker_byte >> 4;
    let nibble = marker_byte & 0x0f;

    match object_type {
        0x0 => match nibble {
            0x08 => Ok(Value::Bool(false)),
            0x09 => Ok(Value::Bool(true)),
            _ => Err(unsupported(&format!("bplist: unsupported primitive 0x0{nibble}"))),
        },
        0x1 => {
            if nibble > 3 {
                return Err(invalid("bplist: integer wider than 8 bytes"));
            }
            let size = 1usize << nibble;
            Ok(Value::Int(read_big_endian_i64(bytes, position, size)?))
        }
        0x2 => {
            let size = 1usize << nibble;
            match size {
                4 => Ok(Value::Real(
                    f32::from_bits(read_big_endian_i64(bytes, position, size)? as u32) as f64,
                )),
                8 => Ok(Value::Real(f64::from_bits(
                    read_big_endian_i64(bytes, position, size)? as u64
                ))),
                _ => Err(unsupported(&format!("bplist: unsupported real size {size}"))),
            }
        }
        0x3 => Ok(Value::Date(f64::from_bits(
            read_big_endian_i64(bytes, position, 8)? as u64
        ))),
        0x4 => {
            let count = read_count(bytes, &mut position, nibble)?;
            charge(limits, count as u64)?;
            let end = position + count;
            Ok(Value::Data(bytes[position..end].to_vec()))
        }
        0x8 => {
            if nibble > 7 {
                return Err(invalid("bplist: uid wider than 8 bytes"));
            }
            Ok(Value::Int(read_big_endian_i64(
                bytes,
                position,
                usize::from(nibble) + 1,
            )?))
        }
        0x5 => {
            let count = read_count(bytes, &mut position, nibble)?;
            charge(limits, count as u64)?;
            let end = position + count;
            let text = bytes[position..end]
                .iter()
                .map(|byte| if byte.is_ascii() { char::from(*byte) } else { '\u{fffd}' })
                .collect();
            Ok(Value::String(text))
        }
        0x6 => {
            let count = read_count(bytes, &mut position, nibble)?;
            if count as u128 * 2 > (bytes.len() - position) as u128 {
                return Err(invalid("bplist: string longer than the data"));
            }
            charge(limits, count as u64 * 2)?;
            let byte_count = count * 2;
            let end = position + byte_count;
            let (pairs, _) = bytes[position..end].as_chunks::<2>();
            let units: Vec<u16> = pairs.iter().map(|pair| u16::from_be_bytes(*pair)).collect();
            Ok(Value::String(String::from_utf16_lossy(&units)))
        }
        0xa | 0xc => {
            let count = read_count(bytes, &mut position, nibble)?;
            if count as u128 * ref_size as u128 > (bytes.len() - position) as u128 {
                return Err(invalid("bplist: array larger than the data"));
            }
            // Cap the initial capacity: a self-referencing container would otherwise allocate its full count at each nesting level.
            let mut array = Vec::with_capacity(count.min(INITIAL_CAPACITY));
            for item_index in 0..count {
                let reference = read_reference(bytes, position + item_index * ref_size, ref_size)?;
                array.push(read_object(bytes, offsets, ref_size, reference, depth + 1, limits)?);
            }
            Ok(Value::Array(array))
        }
        0xd => {
            let count = read_count(bytes, &mut position, nibble)?;
            if count as u128 * 2 * ref_size as u128 > (bytes.len() - position) as u128 {
                return Err(invalid("bplist: dictionary larger than the data"));
            }
            // Cap the initial capacity: a self-referencing container would otherwise allocate its full count at each nesting level.
            let mut dict = Dict::with_capacity(count.min(INITIAL_CAPACITY));
            for item_index in 0..count {
                let key_reference = read_reference(bytes, position + item_index * ref_size, ref_size)?;
                let value_reference = read_reference(bytes, position + (count + item_index) * ref_size, ref_size)?;
                let key = read_object(bytes, offsets, ref_size, key_reference, depth + 1, limits)?;
                let Value::String(key) = key else {
                    return Err(invalid("bplist: dictionary key is not a string"));
                };
                let value = read_object(bytes, offsets, ref_size, value_reference, depth + 1, limits)?;
                dict.insert(key, value);
            }
            Ok(Value::Dict(dict))
        }
        _ => Err(unsupported(&format!(
            "bplist: unsupported object type 0x{object_type:x}"
        ))),
    }
}

fn add_node(value: &Value, nodes: &mut Vec<Node>) -> Result<usize, PlistError> {
    let index = nodes.len();
    nodes.push(Node::Leaf(Vec::new()));
    match value {
        Value::Bool(value) => nodes[index] = Node::Leaf(vec![if *value { 0x09 } else { 0x08 }]),
        Value::Int(number) => {
            nodes[index] = if *number >= 0 {
                Node::Leaf(encode_int(*number as u64))
            } else {
                Node::Leaf(real_bytes(*number as f64))
            };
        }
        Value::UInt(number) => nodes[index] = Node::Leaf(encode_int(*number)),
        Value::Real(number) => nodes[index] = Node::Leaf(real_bytes(*number)),
        Value::Date(_) => return Err(unsupported(&format!("bplist: unsupported value {value:?}"))),
        Value::String(text) => nodes[index] = Node::Leaf(encode_string(text)),
        Value::Data(data) => {
            let mut body = marker(0x4, data.len());
            body.extend_from_slice(data);
            nodes[index] = Node::Leaf(body);
        }
        Value::Array(items) => {
            let mut refs = Vec::with_capacity(items.len());
            for item in items {
                refs.push(add_node(item, nodes)?);
            }
            nodes[index] = Node::Container {
                head: marker(0xa, items.len()),
                refs,
            };
        }
        Value::Dict(dict) => {
            let entries: Vec<(&String, &Value)> = dict.iter().collect();
            let mut key_refs = Vec::with_capacity(entries.len());
            for (key, _) in &entries {
                key_refs.push(add_string_node(key, nodes));
            }
            let mut value_refs = Vec::with_capacity(entries.len());
            for (_, item) in entries {
                value_refs.push(add_node(item, nodes)?);
            }
            let mut refs = key_refs;
            refs.extend(value_refs);
            nodes[index] = Node::Container {
                head: marker(0xd, dict.len()),
                refs,
            };
        }
    }
    Ok(index)
}

fn add_string_node(text: &str, nodes: &mut Vec<Node>) -> usize {
    let index = nodes.len();
    nodes.push(Node::Leaf(encode_string(text)));
    index
}

fn encode_string(value: &str) -> Vec<u8> {
    if value.chars().all(|character| character as u32 <= 0x7f) {
        let mut output = marker(0x5, value.len());
        output.extend_from_slice(value.as_bytes());
        output
    } else {
        let units: Vec<u16> = value.encode_utf16().collect();
        let mut output = marker(0x6, units.len());
        for unit in units {
            output.extend_from_slice(&unit.to_be_bytes());
        }
        output
    }
}

fn encode_int(number: u64) -> Vec<u8> {
    let size = if number > 0xffff_ffff {
        8
    } else if number > 0xffff {
        4
    } else if number > 0xff {
        2
    } else {
        1
    };
    let log = match size {
        8 => 3,
        4 => 2,
        2 => 1,
        _ => 0,
    };
    let mut output = vec![0x10 | log];
    output.extend_from_slice(&big_endian(number, size));
    output
}

fn real_bytes(number: f64) -> Vec<u8> {
    let mut output = vec![0x23];
    output.extend_from_slice(&big_endian(number.to_bits(), 8));
    output
}

fn marker(object_type: u8, count: usize) -> Vec<u8> {
    if count < 0x0f {
        return vec![(object_type << 4) | count as u8];
    }
    let size = if count > 0xffff {
        4
    } else if count > 0xff {
        2
    } else {
        1
    };
    let log = match size {
        4 => 2,
        2 => 1,
        _ => 0,
    };
    let mut output = vec![(object_type << 4) | 0x0f, 0x10 | log];
    output.extend_from_slice(&big_endian(count as u64, size));
    output
}

fn ref_bytes(refs: &[usize], ref_size: usize) -> Vec<u8> {
    let mut output = vec![0; refs.len() * ref_size];
    for (index, reference) in refs.iter().enumerate() {
        write_big_endian(&mut output, index * ref_size, *reference as u64, ref_size);
    }
    output
}

fn big_endian(value: u64, size: usize) -> Vec<u8> {
    let mut output = vec![0; size];
    write_big_endian(&mut output, 0, value, size);
    output
}

fn write_big_endian(target: &mut [u8], offset: usize, value: u64, size: usize) {
    let mut current = value;
    for index in (0..size).rev() {
        target[offset + index] = (current & 0xff) as u8;
        current >>= 8;
    }
}

fn read_reference(bytes: &[u8], offset: usize, size: usize) -> Result<usize, PlistError> {
    let reference = read_big_endian_i64(bytes, offset, size)?;
    if reference < 0 || reference > i64::from(i32::MAX) {
        return Err(invalid("bplist: reference out of range"));
    }
    Ok(reference as usize)
}

fn read_count(bytes: &[u8], position: &mut usize, nibble: u8) -> Result<usize, PlistError> {
    if nibble != 0x0f {
        return Ok(usize::from(nibble));
    }
    let size_marker = *bytes
        .get(*position)
        .ok_or_else(|| invalid("bplist: value runs past the data"))?;
    *position += 1;
    let int_bytes = 1usize << (size_marker & 0x0f);
    if int_bytes > 8 {
        return Err(invalid("bplist: count wider than 8 bytes"));
    }
    let count = read_big_endian_i64(bytes, *position, int_bytes)?;
    *position += int_bytes;
    if count < 0 || count as u128 > (bytes.len() - *position) as u128 {
        return Err(invalid("bplist: count larger than the data"));
    }
    Ok(count as usize)
}

fn charge(limits: &mut Limits, size: u64) -> Result<(), PlistError> {
    if size <= SMALL_PAYLOAD_BYTES {
        return Ok(());
    }
    if size > limits.payload {
        return Err(invalid("bplist: shared data is read more often than its size allows"));
    }
    limits.payload -= size;
    Ok(())
}

fn read_big_endian_i64(bytes: &[u8], offset: usize, size: usize) -> Result<i64, PlistError> {
    let end = offset
        .checked_add(size)
        .ok_or_else(|| invalid("bplist: value runs past the data"))?;
    if end > bytes.len() {
        return Err(invalid("bplist: value runs past the data"));
    }
    let mut value = 0u64;
    for byte in &bytes[offset..end] {
        value = (value << 8) | u64::from(*byte);
    }
    Ok(value as i64)
}

fn invalid(message: &str) -> PlistError {
    PlistError::Invalid(message.to_owned())
}

fn unsupported(message: &str) -> PlistError {
    PlistError::Unsupported(message.to_owned())
}

struct Limits {
    reads: u64,
    payload: u64,
}

enum Node {
    Leaf(Vec<u8>),
    Container { head: Vec<u8>, refs: Vec<usize> },
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dict;

    fn hex_bytes(hex: &str) -> Vec<u8> {
        assert_eq!(hex.len() % 2, 0);
        (0..hex.len())
            .step_by(2)
            .map(|index| match u8::from_str_radix(&hex[index..index + 2], 16) {
                Ok(byte) => byte,
                Err(error) => panic!("bad hex in test vector: {error}"),
            })
            .collect()
    }

    fn long_bytes(value: u64) -> [u8; 8] {
        value.to_be_bytes()
    }

    fn plist(objects: &[&[u8]], declared_objects: u64, offset_size: usize) -> Vec<u8> {
        let mut out = MAGIC.to_vec();
        let mut offsets = Vec::new();
        for object_bytes in objects {
            offsets.push(out.len());
            out.extend_from_slice(object_bytes);
        }
        let table_offset = out.len();
        for offset in offsets {
            let bytes = long_bytes(offset as u64);
            out.extend_from_slice(&bytes[8 - offset_size..]);
        }
        let mut trailer = [0u8; 32];
        trailer[6] = offset_size as u8;
        trailer[7] = 1;
        trailer[8..16].copy_from_slice(&long_bytes(declared_objects));
        trailer[16..24].copy_from_slice(&long_bytes(0));
        trailer[24..32].copy_from_slice(&long_bytes(table_offset as u64));
        out.extend_from_slice(&trailer);
        out
    }

    fn simple_plist(objects: &[&[u8]]) -> Vec<u8> {
        plist(objects, objects.len() as u64, 1)
    }

    fn int_bytes(value: u32) -> [u8; 4] {
        value.to_be_bytes()
    }

    fn decoded(bytes: &[u8]) -> Value {
        match decode(bytes) {
            Ok(value) => value,
            Err(error) => panic!("decode failed in test: {error}"),
        }
    }

    fn encoded(value: &Value) -> Vec<u8> {
        match encode(value) {
            Ok(bytes) => bytes,
            Err(error) => panic!("encode failed in test: {error}"),
        }
    }

    fn assert_rejected(bytes: &[u8]) {
        assert!(decode(bytes).is_err());
    }

    fn assert_rejected_with(bytes: &[u8], message: &str) {
        match decode(bytes) {
            Ok(_) => panic!("hostile plist decoded"),
            Err(error) => assert_eq!(error.to_string(), message),
        }
    }

    #[test]
    fn decodes_dates() {
        let hex = "62706c6973743030d201020308546974656d5474797065d2040506075f1010436f6e74656e742d4c6f636174696f6e\
            5a53746172742d446174655f101968747470733a2f2f6578616d706c652e636f6d2f762e6d70343341c83698a00000005f1013\
            696e73657274506c617951756575654974656d080d12171c2f3a565f000000000000010100000000000000090000000000000000\
            0000000000000075";
        let bytes = hex_bytes(hex);

        let root = decoded(&bytes);
        let item = root
            .get("item")
            .and_then(Value::as_dict)
            .unwrap_or_else(|| panic!("item is not a dictionary"));

        assert_eq!(root.get("type").and_then(Value::as_str), Some("insertPlayQueueItem"));
        assert_eq!(
            item.get("Content-Location").and_then(Value::as_str),
            Some("https://example.com/v.mp4")
        );
        assert_eq!(item.get("Start-Date"), Some(&Value::Date(812_462_400.0)));
    }

    #[test]
    fn an_object_count_larger_than_the_plist_can_hold_is_rejected() {
        let hostile = plist(&[&[0x08]], 0x7fff_ffff, 1);
        assert_rejected_with(&hostile, "bplist: bad object count");
    }

    #[test]
    fn a_dictionary_that_contains_itself_is_rejected() {
        let dictionary = [0xd1, 1, 0];
        let key = [0x51, b'k'];
        assert_rejected_with(&simple_plist(&[&dictionary, &key]), "bplist: nested too deep");
    }

    #[test]
    fn an_array_count_larger_than_the_plist_can_hold_is_rejected() {
        let array = [0xaf, 0x12, 0x7f, 0xff, 0xff, 0xff];
        assert_rejected_with(&simple_plist(&[&array]), "bplist: count larger than the data");
    }

    #[test]
    fn a_small_plist_that_expands_exponentially_is_rejected() {
        let levels = 30;
        let mut owned: Vec<Vec<u8>> = (0..levels)
            .map(|index| vec![0xa2, (index + 1) as u8, (index + 1) as u8])
            .collect();
        owned.push(vec![0x08]);
        let objects: Vec<&[u8]> = owned.iter().map(Vec::as_slice).collect();
        assert_rejected_with(
            &simple_plist(&objects),
            "bplist: expands to more objects than its size allows",
        );
    }

    #[test]
    fn a_large_blob_that_many_references_point_at_is_rejected() {
        let mut blob = vec![0x4f, 0x12];
        blob.extend_from_slice(&int_bytes(200_000));
        blob.extend_from_slice(&vec![0; 200_000]);
        let mut array = vec![0xaf, 0x12];
        array.extend_from_slice(&int_bytes(20_000));
        array.extend_from_slice(&vec![1; 20_000]);
        assert_rejected_with(
            &plist(&[&array, &blob], 2, 4),
            "bplist: shared data is read more often than its size allows",
        );
    }

    #[test]
    fn a_wide_integer_that_the_data_could_hold_is_rejected() {
        let mut wide = vec![0x1f];
        wide.extend_from_slice(&vec![0; 32_768]);
        assert_rejected_with(&plist(&[&wide], 1, 4), "bplist: integer wider than 8 bytes");
    }

    #[test]
    fn a_wide_uid_is_rejected() {
        let mut wide = vec![0x8f];
        wide.extend_from_slice(&[0; 16]);
        assert_rejected_with(&simple_plist(&[&wide]), "bplist: uid wider than 8 bytes");
    }

    #[test]
    fn a_plist_that_shares_containers_into_millions_of_objects_is_rejected() {
        let mut outer = vec![0xaf, 0x12];
        outer.extend_from_slice(&int_bytes(250_000));
        outer.extend_from_slice(&vec![1; 250_000]);
        let mut middle = vec![0xa8];
        middle.extend_from_slice(&[2; 8]);
        let inner = [0xa0];
        assert_rejected_with(
            &plist(&[&outer, &middle, &inner], 3, 4),
            "bplist: expands to more objects than its size allows",
        );
    }

    #[test]
    fn an_array_that_contains_itself_does_not_allocate_its_full_count_at_every_level() {
        let count = 16_000_000;
        let mut array = vec![0xaf, 0x12];
        array.extend_from_slice(&int_bytes(count));
        array.extend_from_slice(&vec![0; count as usize]);
        assert_rejected_with(&plist(&[&array], 1, 4), "bplist: nested too deep");
    }

    #[test]
    fn more_than_a_hundred_thousand_object_reads_are_rejected() {
        let mut outer = vec![0xaf, 0x12];
        outer.extend_from_slice(&int_bytes(250_000));
        outer.extend_from_slice(&vec![1; 250_000]);
        let inner = [0xa0];
        assert_rejected_with(
            &plist(&[&outer, &inner], 2, 4),
            "bplist: expands to more objects than its size allows",
        );
    }

    #[test]
    fn a_writer_that_shares_the_keys_of_many_dictionaries_still_decodes() {
        let dictionaries = 100usize;
        let key_count = 5usize;
        let mut array = vec![0xaf, 0x12];
        array.extend_from_slice(&int_bytes(dictionaries as u32));
        array.extend((0..dictionaries).map(|index| (index + 1) as u8));
        let mut dictionary = vec![0xd0 | key_count as u8];
        dictionary.extend((0..key_count).map(|index| (dictionaries + 1 + index) as u8));
        dictionary.extend(vec![(dictionaries + 1 + key_count) as u8; key_count]);
        let keys: Vec<Vec<u8>> = (0..key_count)
            .map(|index| {
                let mut key = vec![0x5f, 0x10, 20];
                key.extend_from_slice(format!("key-number-{index}-padxxx").as_bytes());
                key.truncate(3 + 20);
                key
            })
            .collect();
        let value = [0x10, 7];
        let mut owned: Vec<Vec<u8>> = vec![array];
        owned.extend(vec![dictionary; dictionaries]);
        owned.extend(keys);
        owned.push(value.to_vec());
        let objects: Vec<&[u8]> = owned.iter().map(Vec::as_slice).collect();
        let decoded = decoded(&plist(&objects, owned.len() as u64, 2));
        let array = decoded.as_array().unwrap_or_else(|| panic!("root is not an array"));
        assert_eq!(array.len(), dictionaries);
        assert_eq!(
            array[0]
                .as_dict()
                .unwrap_or_else(|| panic!("entry is not a dictionary"))
                .len(),
            key_count
        );
    }

    #[test]
    fn a_large_picture_inside_a_dictionary_still_decodes() {
        let mut picture = vec![0x4f, 0x12];
        picture.extend_from_slice(&int_bytes(500_000));
        picture.extend_from_slice(&vec![7; 500_000]);
        let dictionary = [0xd1, 1, 2];
        let key = [0x51, b'p'];
        let decoded = decoded(&plist(&[&dictionary, &key, &picture], 3, 4));
        assert_eq!(
            decoded.get("p").and_then(Value::as_data).map(<[u8]>::len),
            Some(500_000)
        );
    }

    #[test]
    fn a_dictionary_key_that_is_not_a_string_is_rejected() {
        let dictionary = [0xd1, 1, 2];
        let empty_array = [0xa0];
        let false_object = [0x08];
        assert_rejected_with(
            &simple_plist(&[&dictionary, &empty_array, &false_object]),
            "bplist: dictionary key is not a string",
        );
    }

    #[test]
    fn an_integer_that_runs_past_the_data_is_rejected_with_an_error() {
        let too_wide = [0x1f];
        assert_rejected(&simple_plist(&[&too_wide]));
    }

    #[test]
    fn a_plist_with_repeated_references_to_one_string_still_decodes() {
        let dictionary = [0xd2, 1, 2, 3, 3];
        let first = [0x51, b'a'];
        let second = [0x51, b'b'];
        let shared = [0x52, b'o', b'k'];
        let decoded = decoded(&simple_plist(&[&dictionary, &first, &second, &shared]));
        let expected = dict! {
            "a" => "ok",
            "b" => "ok",
        };
        assert_eq!(decoded, Value::Dict(expected));
    }

    #[test]
    fn an_encoded_nested_plist_round_trips() {
        let stream = dict! {
            "type" => 110i64,
            "audioType" => "default",
            "data" => vec![1u8, 2, 3],
        };
        let value = Value::Dict(dict! {
            "streams" => vec![Value::Dict(stream)],
            "name" => "DiPlay",
            "flag" => true,
        });
        let decoded = decoded(&encoded(&value));
        assert_eq!(decoded.get("name").and_then(Value::as_str), Some("DiPlay"));
        assert_eq!(decoded.get("flag").and_then(Value::as_bool), Some(true));
        let streams = decoded
            .get("streams")
            .and_then(Value::as_array)
            .unwrap_or_else(|| panic!("streams is not an array"));
        let stream = streams[0]
            .as_dict()
            .unwrap_or_else(|| panic!("stream is not a dictionary"));
        assert_eq!(stream.get("type").and_then(Value::as_i64), Some(110));
        assert_eq!(stream.get("data").and_then(Value::as_data), Some(&[1u8, 2, 3][..]));
    }

    #[test]
    fn twenty_nested_arrays_still_decode() {
        let mut nested = Value::Bool(true);
        for _ in 0..20 {
            nested = Value::Array(vec![nested]);
        }
        let mut decoded = decoded(&encoded(&nested));
        for _ in 0..20 {
            let items = decoded.as_array().unwrap_or_else(|| panic!("level is not an array"));
            assert_eq!(items.len(), 1);
            decoded = items[0].clone();
        }
        assert_eq!(decoded, Value::Bool(true));
    }

    #[test]
    fn byte_exact_encoding_matches_the_reference_order() {
        let value = Value::Dict(dict! {
            "a" => 1i64,
            "b" => vec![Value::Bool(true), Value::from("x")],
        });
        let expected = hex_bytes(
            "62706c6973743030d201020304516151621001a20506095178080d0f11131617\
             0000000000000101000000000000000700000000000000000000000000000019",
        );
        assert_eq!(encoded(&value), expected);
    }

    #[test]
    fn integers_use_the_reference_encoding_widths() {
        let cases = [
            (Value::Int(0), vec![0x10, 0x00]),
            (Value::Int(0xff), vec![0x10, 0xff]),
            (Value::Int(0x100), vec![0x11, 0x01, 0x00]),
            (Value::Int(0xffff), vec![0x11, 0xff, 0xff]),
            (Value::Int(0x1_0000), vec![0x12, 0x00, 0x01, 0x00, 0x00]),
            (Value::Int(0xffff_ffff), vec![0x12, 0xff, 0xff, 0xff, 0xff]),
            (
                Value::Int(0x1_0000_0000),
                vec![0x13, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00],
            ),
            (
                Value::UInt(u64::MAX),
                vec![0x13, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff],
            ),
        ];
        for (value, leaf) in cases {
            let bytes = encoded(&value);
            assert_eq!(
                &bytes[MAGIC.len()..MAGIC.len() + leaf.len()],
                &leaf[..],
                "wrong leaf for {value:?}"
            );
        }
    }

    #[test]
    fn negative_integers_are_written_as_reals() {
        let bytes = encoded(&Value::Int(-1));
        assert_eq!(
            &bytes[MAGIC.len()..MAGIC.len() + 9],
            &[0x23, 0xbf, 0xf0, 0, 0, 0, 0, 0, 0]
        );
        assert_eq!(decoded(&bytes), Value::Real(-1.0));
        for number in [-2i64, -256, -65_536, -4_294_967_296, i64::MIN] {
            assert_eq!(decoded(&encoded(&Value::Int(number))), Value::Real(number as f64));
        }
    }

    #[test]
    fn unsigned_integers_decode_to_their_raw_signed_bits() {
        assert_eq!(decoded(&encoded(&Value::UInt(u64::MAX))), Value::Int(-1));
        assert_eq!(
            decoded(&encoded(&Value::UInt(9_223_372_036_854_775_808))),
            Value::Int(i64::MIN)
        );
    }

    #[test]
    fn equal_values_are_written_once_per_value() {
        let value = Value::Dict(dict! {
            "a" => "same",
            "b" => "same",
        });
        let bytes = encoded(&value);
        assert_eq!(bytes.windows(4).filter(|window| *window == b"same").count(), 2);
    }

    #[test]
    fn unicode_encoding_matches_the_kotlin_vector() {
        let expected = hex_bytes(
            "62706c69737430306597f3697d0020d83cdfb5080000000000000101000000000000000100000000000000000000000000000013",
        );
        assert_eq!(encoded(&Value::from("音楽 🎵")), expected);
    }

    #[test]
    fn nested_encoding_matches_the_kotlin_vector() {
        let blob = dict! {
            "blob" => (0u8..=15).collect::<Vec<u8>>(),
        };
        let value = Value::Dict(dict! {
            "empty" => Vec::<Value>::new(),
            "items" => vec![Value::Bool(true), Value::Bool(false), Value::Dict(blob)],
        });
        let expected = hex_bytes(
            "62706c6973743030d20102030455656d707479556974656d73a0a30506070908d1080954626c6f624f1010000102030405060708090a0b0c0d0e0f080d13191a1e1f2023280000000000000101000000000000000a0000000000000000000000000000003b",
        );
        assert_eq!(encoded(&value), expected);
    }

    #[test]
    fn round_trip_property_for_supported_values() {
        for seed in 0..200u64 {
            let value = generated_value(seed, 0);
            assert_eq!(decoded(&encoded(&value)), value, "seed {seed}");
        }
    }

    #[test]
    fn unsigned_helper_ports_cover_kotlin_cases() {
        assert_eq!(
            Value::Int(-1).unsigned_decimal().as_deref(),
            Some("18446744073709551615")
        );
        assert_eq!(Value::Int(42).unsigned_decimal().as_deref(), Some("42"));
        assert_eq!(
            Value::UInt(9_223_372_036_854_775_808).unsigned_decimal().as_deref(),
            Some("9223372036854775808")
        );
        assert_eq!(
            Value::UInt(u64::MAX).unsigned_decimal().as_deref(),
            Some("18446744073709551615")
        );
        assert_eq!(Value::unsigned_integer(Some(&Value::Int(-1))), Value::UInt(u64::MAX));
        assert_eq!(Value::unsigned_integer(Some(&Value::Int(7))), Value::Int(7));
        assert_eq!(Value::unsigned_integer(None), Value::Int(0));
    }

    #[test]
    fn strings_cover_ascii_utf16_and_graphemes_outside_the_bmp() {
        for text in ["", "ascii", "é", "汉字", "🚗"] {
            let value = Value::String(text.to_owned());
            assert_eq!(decoded(&encoded(&value)), value);
        }
    }

    fn generated_value(seed: u64, depth: usize) -> Value {
        let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15).wrapping_add(1);
        fn next(state: &mut u64) -> u64 {
            *state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            *state >> 11
        }
        if depth == 3 {
            return Value::Int((next(&mut state) % 20_000) as i64);
        }
        match next(&mut state) % 7 {
            0 => Value::Bool(next(&mut state).is_multiple_of(2)),
            1 => Value::Int((next(&mut state) % 1_000_000) as i64),
            2 => Value::Real((next(&mut state) % 20_000) as f64 / 8.0 - 1000.0),
            3 => {
                let len = (next(&mut state) % 20) as usize;
                Value::Data((0..len).map(|_| (next(&mut state) & 0xff) as u8).collect())
            }
            4 => {
                let len = (next(&mut state) % 8) as usize;
                let text: String = (0..len)
                    .map(|index| {
                        if (next(&mut state) + index as u64).is_multiple_of(3) {
                            char::from_u32(0x4e00 + (next(&mut state) % 100) as u32).unwrap_or('x')
                        } else {
                            (b'a' + (next(&mut state) % 26) as u8) as char
                        }
                    })
                    .collect();
                Value::String(text)
            }
            5 => {
                let len = (next(&mut state) % 4) as usize;
                Value::Array(
                    (0..len)
                        .map(|index| generated_value(seed + index as u64 + 1, depth + 1))
                        .collect(),
                )
            }
            _ => {
                let len = (next(&mut state) % 4) as usize;
                let mut dict = Dict::new();
                for index in 0..len {
                    dict.insert(
                        format!("k{index}"),
                        generated_value(seed + index as u64 + 11, depth + 1),
                    );
                }
                Value::Dict(dict)
            }
        }
    }
}
