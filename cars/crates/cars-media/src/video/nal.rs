// SPDX-License-Identifier: GPL-3.0-only
// Derived from ChairPlay (io/github/numberonebot/chairplay/media/NalUnits.kt).

use cars_airplay::VideoCodec;

const H264_IDR: u8 = 5;
const HEVC_IRAP: std::ops::RangeInclusive<u8> = 16..=21;

/// Whether `annex_b` holds a picture a decoder can start from: an IDR slice (H.264 type 5), or an IRAP picture (HEVC
/// types 16 to 21: BLA, IDR and CRA). The reserved IRAP types 22 and 23 count as no keyframe, as in DiPlay's
/// MediaCodecSupport.isRandomAccess.
pub fn is_random_access(annex_b: &[u8], codec: VideoCodec) -> bool {
    let at = |index: usize| annex_b.get(index).copied();
    let mut cursor = 0usize;
    while cursor + 3 < annex_b.len() {
        let prefix = if at(cursor) != Some(0) || at(cursor + 1) != Some(0) {
            0
        } else if at(cursor + 2) == Some(1) {
            3
        } else if at(cursor + 2) == Some(0) && at(cursor + 3) == Some(1) {
            4
        } else {
            0
        };
        if prefix > 0 && cursor + prefix < annex_b.len() {
            let header = at(cursor + prefix).unwrap_or(0);
            match codec {
                VideoCodec::H264 => {
                    if header & 31 == H264_IDR {
                        return true;
                    }
                }
                // HEVC's NAL header has two bytes; the type is in the first.
                VideoCodec::H265 => {
                    if cursor + prefix + 1 < annex_b.len() && HEVC_IRAP.contains(&((header >> 1) & 63)) {
                        return true;
                    }
                }
            }
            cursor += prefix;
        } else {
            cursor += 1;
        }
    }
    false
}

#[cfg(test)]
pub(crate) mod fixtures {
    const START_CODE: [u8; 4] = [0, 0, 0, 1];

    pub fn read(path: &str) -> Vec<u8> {
        let full = format!("{}/../../testdata/{path}", env!("CARGO_MANIFEST_DIR"));
        std::fs::read(&full).unwrap_or_else(|error| panic!("cannot read {full}: {error}"))
    }

    pub fn avc_frame(index: usize) -> Vec<u8> {
        read(&format!("h264/frame{index}.h264"))
    }

    /// Each NAL unit of an Annex B stream written with 4-byte start codes, start code included.
    pub fn annex_b_units(stream: &[u8]) -> Vec<Vec<u8>> {
        let starts: Vec<usize> = (0..stream.len().saturating_sub(3))
            .filter(|&at| stream[at..at + 4] == START_CODE)
            .chain([stream.len()])
            .collect();
        starts
            .windows(2)
            .map(|pair| stream[pair[0]..pair[1]].to_vec())
            .collect()
    }

    pub fn hevc_frame(index: usize) -> Vec<u8> {
        read(&format!("hevc/frame{index}.hevc"))
    }

    fn length_prefixed(data: &[u8], at: &mut usize) -> Vec<u8> {
        let length = usize::from(u16::from_be_bytes([data[*at], data[*at + 1]]));
        let unit = data[*at + 2..*at + 2 + length].to_vec();
        *at += 2 + length;
        unit
    }

    /// avcC's first SPS and PPS as Annex B, what the sink hands a configuration.
    pub fn avc_parameter_sets() -> Vec<u8> {
        let avcc = read("h264/avcC.bin");
        let mut at = 6;
        let sps = length_prefixed(&avcc, &mut at);
        for _ in 1..(avcc[5] & 31) {
            length_prefixed(&avcc, &mut at);
        }
        at += 1;
        let pps = length_prefixed(&avcc, &mut at);
        [START_CODE.as_slice(), &sps, &START_CODE, &pps].concat()
    }

    /// hvcC's VPS, SPS and PPS as Annex B.
    pub fn hevc_parameter_sets() -> Vec<u8> {
        let hvcc = read("hevc/hvcC.bin");
        let arrays = hvcc[22];
        let mut at = 23;
        let mut out = Vec::new();
        for _ in 0..arrays {
            let kind = hvcc[at] & 63;
            let count = u16::from_be_bytes([hvcc[at + 1], hvcc[at + 2]]);
            at += 3;
            for _ in 0..count {
                let unit = length_prefixed(&hvcc, &mut at);
                if (32..=34).contains(&kind) {
                    out.extend_from_slice(&START_CODE);
                    out.extend_from_slice(&unit);
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::*;
    use super::*;

    #[test]
    fn h264_idr_is_random_access_and_p_slices_are_not() {
        assert!(is_random_access(&avc_frame(0), VideoCodec::H264));
        assert!(!is_random_access(&avc_frame(1), VideoCodec::H264));
        assert!(!is_random_access(&avc_frame(2), VideoCodec::H264));
    }

    #[test]
    fn hevc_idr_is_random_access_and_p_slices_are_not() {
        assert!(is_random_access(&hevc_frame(0), VideoCodec::H265));
        assert!(!is_random_access(&hevc_frame(1), VideoCodec::H265));
    }

    #[test]
    fn parameter_sets_are_no_keyframe() {
        assert!(!is_random_access(&avc_parameter_sets(), VideoCodec::H264));
        assert!(!is_random_access(&hevc_parameter_sets(), VideoCodec::H265));
    }

    #[test]
    fn three_byte_start_codes_count() {
        assert!(is_random_access(&[0, 0, 1, 0x65, 0x88], VideoCodec::H264));
        assert!(is_random_access(&[9, 0, 0, 1, 0x26, 0x01], VideoCodec::H265));
    }

    #[test]
    fn reserved_irap_types_and_truncated_headers_are_no_keyframe() {
        assert!(!is_random_access(&[0, 0, 1, 22 << 1, 0x01], VideoCodec::H265));
        assert!(!is_random_access(&[0, 0, 1, 23 << 1, 0x01], VideoCodec::H265));
        assert!(!is_random_access(&[0, 0, 0, 1, 0x26], VideoCodec::H265));
        assert!(!is_random_access(&[0, 0, 0, 1], VideoCodec::H264));
        assert!(!is_random_access(&[], VideoCodec::H264));
    }
}
