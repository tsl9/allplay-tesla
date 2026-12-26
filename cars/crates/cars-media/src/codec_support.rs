// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/media/MediaCodecSupport.kt).

use cars_airplay::VideoCodec;

const START_CODE: [u8; 4] = [0x00, 0x00, 0x00, 0x01];
const HEVC_FIXED_RECORD_SIZE: usize = 23;
const HEVC_ARRAY_COUNT_OFFSET: usize = 22;
const MAX_INT: usize = i32::MAX as usize;

/// Splits an AVCDecoderConfigurationRecord into raw first SPS and first PPS.
pub fn avc_parameter_sets(codec_data: &[u8]) -> (Vec<u8>, Vec<u8>) {
    if codec_data.len() < 7 {
        return empty_set();
    }
    let mut cursor = 6;
    let sps = read_parameter_sets(codec_data, cursor, usize::from(codec_data[5] & 0x1f));
    cursor += sps.iter().map(|set| set.len() + 2).sum::<usize>();
    let Some(&pps_count) = codec_data.get(cursor) else {
        return empty_set();
    };
    let pps = read_parameter_sets(codec_data, cursor + 1, usize::from(pps_count));
    (
        sps.into_iter().next().unwrap_or_default(),
        pps.into_iter().next().unwrap_or_default(),
    )
}

/// Converts an HEVCDecoderConfigurationRecord (hvcC) into Annex B VPS/SPS/PPS CSD.
pub fn hevc_codec_specific_data(codec_data: &[u8]) -> Vec<u8> {
    if codec_data.len() < HEVC_FIXED_RECORD_SIZE || codec_data[0] != 1 {
        return Vec::new();
    }

    let mut cursor = HEVC_ARRAY_COUNT_OFFSET;
    let array_count = codec_data[cursor];
    cursor += 1;
    let mut output = Vec::new();
    for _ in 0..array_count {
        if cursor >= codec_data.len() {
            return Vec::new();
        }
        cursor += 1;
        let Some(nal_unit_count) = read_u16_be(codec_data, cursor) else {
            return Vec::new();
        };
        cursor += 2;
        for _ in 0..nal_unit_count {
            let Some(nal_unit_length) = read_u16_be(codec_data, cursor) else {
                return Vec::new();
            };
            cursor += 2;
            let Some(nal_unit) = codec_data.get(cursor..cursor + usize::from(nal_unit_length)) else {
                return Vec::new();
            };
            output.extend_from_slice(&START_CODE);
            output.extend_from_slice(nal_unit);
            cursor += usize::from(nal_unit_length);
        }
    }
    output
}

/// Converts CarPlay's length-prefixed NAL units into an Annex B byte stream.
pub fn to_annex_b(length_prefixed: &[u8]) -> Vec<u8> {
    if length_prefixed.starts_with(&START_CODE) {
        return length_prefixed.to_vec();
    }

    let mut input_offset = 0;
    let mut output_size: usize = 0;
    while let Some(length) = read_u32_be(length_prefixed, input_offset) {
        input_offset += 4;
        let length = length as usize;
        if length == 0 || length > MAX_INT || length > length_prefixed.len() - input_offset {
            return Vec::new();
        }
        if length > MAX_INT.saturating_sub(output_size).saturating_sub(START_CODE.len()) {
            return Vec::new();
        }
        output_size += START_CODE.len() + length;
        input_offset += length;
    }
    if output_size == 0 || input_offset != length_prefixed.len() {
        return Vec::new();
    }

    let mut output = Vec::with_capacity(output_size);
    let mut offset = 0;
    while let Some(length) = read_u32_be(length_prefixed, offset) {
        offset += 4;
        let Some(nal_unit) = length_prefixed.get(offset..offset + length as usize) else {
            break;
        };
        if nal_unit.is_empty() {
            break;
        }
        output.extend_from_slice(&START_CODE);
        output.extend_from_slice(nal_unit);
        offset += nal_unit.len();
    }
    output
}

/// IDR (AVC) or IRAP (HEVC) starts an independently decodable reference chain.
pub fn is_random_access(annex_b: &[u8], codec: VideoCodec) -> bool {
    let mut cursor = 0;
    while cursor + 3 < annex_b.len() {
        let prefix = if annex_b[cursor] != 0 || annex_b[cursor + 1] != 0 {
            0
        } else if annex_b[cursor + 2] == 1 {
            3
        } else if annex_b[cursor + 2] == 0 && annex_b[cursor + 3] == 1 {
            4
        } else {
            0
        };
        if prefix > 0 && cursor + prefix < annex_b.len() {
            let header = annex_b[cursor + prefix];
            if codec == VideoCodec::H264 && header & 31 == 5 {
                return true;
            }
            if codec == VideoCodec::H265
                && cursor + prefix + 1 < annex_b.len()
                && (16..=21).contains(&((header >> 1) & 63))
            {
                return true;
            }
            cursor += prefix;
        } else {
            cursor += 1;
        }
    }
    false
}

/// Wraps one raw AAC-LC access unit in an MPEG-4 ADTS frame.
pub fn adts_frame(access_unit: &[u8], sample_rate: u32, channels: u16) -> Vec<u8> {
    let frequency_index = u32::from(aac_frequency_index(sample_rate));
    let channel_config = u32::from(channels.clamp(1, 7));
    let frame_length = (access_unit.len() as u32).wrapping_add(7);
    let mut frame = Vec::with_capacity(access_unit.len() + 7);
    frame.push(0xff);
    frame.push(0xf1);
    frame.push(((1 << 6) | (frequency_index << 2) | (channel_config >> 2)) as u8);
    frame.push((((channel_config & 0x3) << 6) | (frame_length >> 11)) as u8);
    frame.push(((frame_length >> 3) & 0xff) as u8);
    frame.push((((frame_length & 0x7) << 5) | 0x1f) as u8);
    frame.push(0xfc);
    frame.extend_from_slice(access_unit);
    frame
}

/// Extracts one RFC 3640 AAC access unit from an RTP payload.
pub fn aac_access_unit(rtp_payload: &[u8]) -> Vec<u8> {
    if rtp_payload.len() < 4 {
        return Vec::new();
    }
    let header_bits = usize::from(u16::from_be_bytes([rtp_payload[0], rtp_payload[1]]));
    if header_bits < 16 || !header_bits.is_multiple_of(16) {
        return Vec::new();
    }
    let header_bytes = header_bits / 8;
    if 2 + header_bytes > rtp_payload.len() {
        return Vec::new();
    }
    let au_size = usize::from((u16::from_be_bytes([rtp_payload[2], rtp_payload[3]]) >> 3) & 0x1fff);
    let start = 2 + header_bytes;
    let end = (start + au_size).min(rtp_payload.len());
    if end <= start {
        Vec::new()
    } else {
        rtp_payload[start..end].to_vec()
    }
}

/// MPEG-4 sampling frequency index used by both ADTS and AudioSpecificConfig.
pub fn aac_frequency_index(sample_rate: u32) -> u8 {
    match sample_rate {
        96_000 => 0,
        88_200 => 1,
        64_000 => 2,
        48_000 => 3,
        44_100 => 4,
        32_000 => 5,
        24_000 => 6,
        22_050 => 7,
        16_000 => 8,
        12_000 => 9,
        11_025 => 10,
        8_000 => 11,
        7_350 => 12,
        _ => 3,
    }
}

fn empty_set() -> (Vec<u8>, Vec<u8>) {
    (Vec::new(), Vec::new())
}

fn read_parameter_sets(source: &[u8], offset: usize, count: usize) -> Vec<Vec<u8>> {
    let mut sets = Vec::with_capacity(count);
    let mut cursor = offset;
    let mut index = 0;
    while index < count {
        let Some(length) = read_u16_be(source, cursor) else {
            break;
        };
        index += 1;
        cursor += 2;
        let Some(set) = source.get(cursor..cursor + usize::from(length)) else {
            break;
        };
        sets.push(set.to_vec());
        cursor += set.len();
    }
    sets
}

fn read_u16_be(source: &[u8], offset: usize) -> Option<u16> {
    let bytes = source.get(offset..offset.checked_add(2)?)?;
    Some(u16::from_be_bytes([bytes[0], bytes[1]]))
}

fn read_u32_be(source: &[u8], offset: usize) -> Option<u32> {
    let bytes = source.get(offset..offset.checked_add(4)?)?;
    Some(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn testdata(path: &str) -> Vec<u8> {
        std::fs::read(format!("{}/../../testdata/{path}", env!("CARGO_MANIFEST_DIR"))).unwrap()
    }

    fn cat(parts: &[&[u8]]) -> Vec<u8> {
        parts.concat()
    }

    const LONG: &[u8] = &[0, 0, 0, 1];
    const SHORT: &[u8] = &[0, 0, 1];

    fn avc(nal_type: u8, start: &[u8]) -> Vec<u8> {
        cat(&[start, &[nal_type, 0x11, 0x22]])
    }

    fn hevc(nal_type: u8, start: &[u8]) -> Vec<u8> {
        cat(&[start, &[nal_type << 1, 1, 0x11]])
    }

    #[test]
    fn truncated_access_unit_is_rejected_instead_of_submitting_its_valid_prefix() {
        assert_eq!(0, to_annex_b(&[0, 0, 0, 2, 0x41, 1, 0, 0, 0, 9, 0x41]).len());
        assert_eq!(0, to_annex_b(&[0, 0, 0, 2, 0x41, 1, 0]).len());
    }

    #[test]
    fn finds_random_access_after_parameter_sets_but_never_on_interframes() {
        let sps: &[u8] = &[0, 0, 0, 1, 0x67, 10];
        assert!(is_random_access(&cat(&[sps, &[0, 0, 1, 0x65, 20]]), VideoCodec::H264));
        assert!(!is_random_access(&cat(&[sps, &[0, 0, 1, 0x41, 20]]), VideoCodec::H264));
        for nal_type in 16u8..=21 {
            assert!(is_random_access(&[0, 0, 0, 1, nal_type << 1, 1, 20], VideoCodec::H265));
        }
        assert!(!is_random_access(&[0, 0, 0, 1, 2, 1, 20], VideoCodec::H265));
    }

    #[test]
    fn length_prefixed_nal_units_become_one_annex_b_buffer() {
        let first: &[u8] = &[0x40, 0x01];
        let second: &[u8] = &[0x42, 0x01, 0x02];
        let length_prefixed = cat(&[&[0, 0, 0, 2], first, &[0, 0, 0, 3], second]);

        assert_eq!(cat(&[LONG, first, LONG, second]), to_annex_b(&length_prefixed));
    }

    #[test]
    fn annex_b_input_passes_through() {
        let annex_b = cat(&[LONG, &[0x65, 1, 2]]);
        assert_eq!(annex_b, to_annex_b(&annex_b));
        assert!(to_annex_b(&[]).is_empty());
        assert!(to_annex_b(&[0, 0, 0, 0]).is_empty());
        assert!(to_annex_b(&[0xff, 0xff, 0xff, 0xff, 1]).is_empty());
    }

    #[test]
    fn hevc_codec_specific_data_builds_annex_b_parameter_sets() {
        let vps: &[u8] = &[0x40, 0x01];
        let sps: &[u8] = &[0x42, 0x01, 0x02];
        let pps: &[u8] = &[0x44, 0x01];
        let record = hevc_record(&[vps, sps, pps]);

        assert_eq!(
            cat(&[LONG, vps, LONG, sps, LONG, pps]),
            hevc_codec_specific_data(&record)
        );
    }

    #[test]
    fn malformed_hevc_codec_specific_data_is_rejected() {
        let truncated = hevc_record(&[&[0x40, 0x01], &[]])[..25].to_vec();

        assert_eq!(0, hevc_codec_specific_data(&truncated).len());
    }

    fn hevc_record(parameter_sets: &[&[u8]]) -> Vec<u8> {
        let mut record = vec![0u8; 23];
        record[0] = 1;
        record[21] = 3;
        record[22] = parameter_sets.len() as u8;
        for (index, parameter_set) in parameter_sets.iter().enumerate() {
            record.push(32 + index as u8);
            record.push(0);
            record.push(1);
            record.push((parameter_set.len() >> 8) as u8);
            record.push(parameter_set.len() as u8);
            record.extend_from_slice(parameter_set);
        }
        record
    }

    #[test]
    fn avcc_fixture_yields_its_sps_and_pps() {
        let (sps, pps) = avc_parameter_sets(&testdata("h264/avcC.bin"));
        assert_eq!(
            vec![
                0x67, 0x42, 0xc0, 0x14, 0x8c, 0x8d, 0x40, 0xa0, 0xf9, 0x80, 0x80, 0xf0, 0x88, 0x46, 0xa0
            ],
            sps
        );
        assert_eq!(vec![0x68, 0xce, 0x3c, 0x80], pps);
    }

    #[test]
    fn short_or_truncated_avcc_yields_nothing() {
        assert_eq!(empty_set(), avc_parameter_sets(&[1, 0x42, 0xc0, 0x14, 0xff, 0xe1]));
        let avcc = testdata("h264/avcC.bin");
        assert_eq!(empty_set(), avc_parameter_sets(&avcc[..23]));
        let (sps, pps) = avc_parameter_sets(&avcc[..avcc.len() - 1]);
        assert_eq!(15, sps.len());
        assert!(pps.is_empty());
    }

    #[test]
    fn hvcc_fixture_yields_vps_sps_and_pps_in_annex_b() {
        let hvcc = testdata("hevc/hvcC.bin");
        let csd = hevc_codec_specific_data(&hvcc);
        let mut nal_types = Vec::new();
        let mut lengths = Vec::new();
        let mut cursor = 0;
        while cursor < csd.len() {
            assert_eq!(START_CODE, csd[cursor..cursor + 4]);
            let start = cursor + 4;
            let end = (start..csd.len())
                .find(|&at| csd[at..].starts_with(&START_CODE))
                .unwrap_or(csd.len());
            nal_types.push((csd[start] >> 1) & 63);
            lengths.push(end - start);
            cursor = end;
        }
        assert_eq!(vec![32, 33, 34, 39], nal_types);
        assert_eq!(vec![0x18, 0x29, 0x07], lengths[..3].to_vec());
        assert_eq!(&hvcc[0x1c..0x1c + 0x18], &csd[4..4 + 0x18]);
    }

    fn random_access_samples() -> Vec<(String, Vec<u8>, bool, bool)> {
        let mut samples = Vec::new();
        for nal_type in 0u8..=31 {
            let idr = nal_type == 5;
            samples.push((format!("H.264 NAL {nal_type}"), avc(nal_type, LONG), idr, false));
            samples.push((
                format!("H.264 NAL {nal_type}, 3-byte start"),
                avc(nal_type, SHORT),
                idr,
                false,
            ));
        }
        for nal_type in 0u8..=63 {
            let irap = (16..=21).contains(&nal_type);
            samples.push((format!("HEVC NAL {nal_type}"), hevc(nal_type, LONG), false, irap));
            samples.push((
                format!("HEVC NAL {nal_type}, 3-byte start"),
                hevc(nal_type, SHORT),
                false,
                irap,
            ));
        }
        let sps_pps = cat(&[&avc(7, LONG), &avc(8, LONG)]);
        let vps_sps_pps = cat(&[&hevc(32, LONG), &hevc(33, LONG), &hevc(34, LONG)]);
        samples.push((
            "H.264 IDR after SPS and PPS".into(),
            cat(&[&sps_pps, &avc(5, LONG)]),
            true,
            false,
        ));
        samples.push((
            "H.264 non-IDR after SPS and PPS".into(),
            cat(&[&sps_pps, &avc(1, LONG)]),
            false,
            false,
        ));
        samples.push((
            "HEVC IDR after VPS, SPS and PPS".into(),
            cat(&[&vps_sps_pps, &hevc(19, LONG)]),
            false,
            true,
        ));
        samples.push((
            "HEVC CRA after VPS, SPS and PPS".into(),
            cat(&[&vps_sps_pps, &hevc(21, LONG)]),
            false,
            true,
        ));
        samples.push((
            "HEVC TRAIL after VPS, SPS and PPS".into(),
            cat(&[&vps_sps_pps, &hevc(1, LONG)]),
            false,
            false,
        ));
        samples.push((
            "HEVC header cut after its first byte".into(),
            cat(&[LONG, &[19 << 1]]),
            false,
            false,
        ));
        samples.push((
            "H.264 start code at the end".into(),
            cat(&[&avc(1, LONG), LONG]),
            false,
            false,
        ));
        samples.push(("no start code".into(), vec![0x65, 0x26, 1, 2, 3], false, false));
        samples.push(("empty".into(), Vec::new(), false, false));
        samples.push(("zeros".into(), vec![0; 16], false, false));
        for n in 0..3 {
            samples.push((
                format!("H.264 fixture {n}"),
                testdata(&format!("h264/frame{n}.h264")),
                n == 0,
                false,
            ));
        }
        for n in 0..3 {
            samples.push((
                format!("HEVC fixture {n}"),
                testdata(&format!("hevc/frame{n}.hevc")),
                false,
                n == 0,
            ));
        }
        samples
    }

    #[test]
    fn nal_units_agree_with_di_play() {
        for (name, annex_b, h264, h265) in random_access_samples() {
            assert_eq!(h264, is_random_access(&annex_b, VideoCodec::H264), "{name} as H264");
            assert_eq!(h265, is_random_access(&annex_b, VideoCodec::H265), "{name} as H265");
        }
    }

    #[test]
    fn an_idr_or_an_irap_is_a_random_access_point() {
        assert!(is_random_access(
            &cat(&[&avc(7, LONG), &avc(8, LONG), &avc(5, LONG)]),
            VideoCodec::H264
        ));
        assert!(!is_random_access(&avc(1, LONG), VideoCodec::H264));
        for nal_type in [16, 19, 21] {
            assert!(is_random_access(&hevc(nal_type, LONG), VideoCodec::H265), "{nal_type}");
        }
        assert!(!is_random_access(&hevc(1, LONG), VideoCodec::H265));
    }

    #[test]
    fn adts_frame_header_matches_the_access_unit() {
        let access_unit = vec![0xab; 300];
        let frame = adts_frame(&access_unit, 44_100, 2);
        assert_eq!(307, frame.len());
        assert_eq!(&[0xff, 0xf1, 0x50, 0x80, 0x26, 0x7f, 0xfc], &frame[..7]);
        assert_eq!(access_unit, frame[7..]);

        let header = &frame[..7];
        let frame_length =
            (usize::from(header[3] & 3) << 11) | (usize::from(header[4]) << 3) | usize::from(header[5] >> 5);
        assert_eq!(frame.len(), frame_length);
        assert_eq!(4, (header[2] >> 2) & 0x0f);
        let channel_config = |header: &[u8]| ((header[2] & 1) << 2) | (header[3] >> 6);
        assert_eq!(2, channel_config(header));
        assert_eq!(1, channel_config(&adts_frame(&[], 48_000, 0)));
        assert_eq!(7, channel_config(&adts_frame(&[], 48_000, 9)));
    }

    #[test]
    fn aac_access_unit_strips_the_rfc_3640_header() {
        let unit = [1u8, 2, 3, 4, 5];
        let payload = cat(&[&[0x00, 0x10, 0x00, (unit.len() << 3) as u8], &unit]);
        assert_eq!(unit.to_vec(), aac_access_unit(&payload));
        let longer = cat(&[&[0x00, 0x10, 0x00, 0xff], &unit]);
        assert_eq!(unit.to_vec(), aac_access_unit(&longer));
        assert!(aac_access_unit(&[0x00, 0x10, 0x00]).is_empty());
        assert!(aac_access_unit(&[0x00, 0x08, 0x00, 0x28, 1]).is_empty());
        assert!(aac_access_unit(&[0x00, 0x30, 0x00, 0x28, 1]).is_empty());
        assert!(aac_access_unit(&[0x00, 0x10, 0x00, 0x00, 1]).is_empty());
    }

    #[test]
    fn aac_frequency_index_falls_back_to_48k() {
        assert_eq!(4, aac_frequency_index(44_100));
        assert_eq!(3, aac_frequency_index(48_000));
        assert_eq!(12, aac_frequency_index(7_350));
        assert_eq!(3, aac_frequency_index(45_000));
    }
}
