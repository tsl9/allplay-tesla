// SPDX-License-Identifier: GPL-3.0-only

use super::color::{ColorMatrix, ColorRange, ColorSpace};

const NAL_SPS: u8 = 7;
const H273_UNSPECIFIED: u8 = 2;

/// An H.264 SPS's VUI video signal type, with the spec's inferred values (limited range, every code unspecified) for
/// whatever the SPS leaves out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VideoSignal {
    pub full_range: bool,
    pub colour_primaries: u8,
    pub transfer_characteristics: u8,
    pub matrix_coefficients: u8,
}

impl Default for VideoSignal {
    fn default() -> Self {
        Self {
            full_range: false,
            colour_primaries: H273_UNSPECIFIED,
            transfer_characteristics: H273_UNSPECIFIED,
            matrix_coefficients: H273_UNSPECIFIED,
        }
    }
}

impl VideoSignal {
    pub fn color_space(self) -> ColorSpace {
        ColorSpace {
            range: if self.full_range {
                ColorRange::Full
            } else {
                ColorRange::Limited
            },
            matrix: ColorMatrix::from_h273(self.matrix_coefficients).unwrap_or_default(),
        }
    }
}

/// The video signal of the last SPS in `annex_b`, if it holds one that parses.
pub fn h264_video_signal(annex_b: &[u8]) -> Option<VideoSignal> {
    annex_b_units(annex_b)
        .filter(|unit| unit.first().is_some_and(|header| header & 31 == NAL_SPS))
        .filter_map(|unit| parse_sps(&unit[1..]))
        .last()
}

fn annex_b_units(stream: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut rest = stream;
    std::iter::from_fn(move || {
        let start = find_start_code(rest)?;
        let body = &rest[start..];
        let end = find_start_code(body).map_or(body.len(), |next| {
            let prefix_at = next - 3;
            if prefix_at > 0 && body[prefix_at - 1] == 0 {
                prefix_at - 1
            } else {
                prefix_at
            }
        });
        rest = &body[end..];
        Some(&body[..end])
    })
}

/// The index just past the first `00 00 01` in `data`.
fn find_start_code(data: &[u8]) -> Option<usize> {
    data.windows(3).position(|window| window == [0, 0, 1]).map(|at| at + 3)
}

fn parse_sps(payload: &[u8]) -> Option<VideoSignal> {
    let rbsp = unescape(payload);
    let mut bits = BitReader::new(&rbsp);
    let profile_idc = bits.bits(8)?;
    bits.skip(16)?;
    bits.ue()?;
    if matches!(
        profile_idc,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        let chroma_format_idc = bits.ue()?;
        if chroma_format_idc == 3 {
            bits.skip(1)?;
        }
        bits.ue()?;
        bits.ue()?;
        bits.skip(1)?;
        if bits.flag()? {
            let lists = if chroma_format_idc == 3 { 12 } else { 8 };
            for index in 0..lists {
                if bits.flag()? {
                    skip_scaling_list(&mut bits, if index < 6 { 16 } else { 64 })?;
                }
            }
        }
    }
    bits.ue()?;
    match bits.ue()? {
        0 => {
            bits.ue()?;
        }
        1 => {
            bits.skip(1)?;
            bits.se()?;
            bits.se()?;
            for _ in 0..bits.ue()? {
                bits.se()?;
            }
        }
        _ => {}
    }
    bits.ue()?;
    bits.skip(1)?;
    bits.ue()?;
    bits.ue()?;
    if !bits.flag()? {
        bits.skip(1)?;
    }
    bits.skip(1)?;
    if bits.flag()? {
        for _ in 0..4 {
            bits.ue()?;
        }
    }
    if !bits.flag()? {
        return Some(VideoSignal::default());
    }
    if bits.flag()? && bits.bits(8)? == 255 {
        bits.skip(32)?;
    }
    if bits.flag()? {
        bits.skip(1)?;
    }
    let mut signal = VideoSignal::default();
    if bits.flag()? {
        bits.skip(3)?;
        signal.full_range = bits.flag()?;
        if bits.flag()? {
            signal.colour_primaries = bits.byte()?;
            signal.transfer_characteristics = bits.byte()?;
            signal.matrix_coefficients = bits.byte()?;
        }
    }
    Some(signal)
}

fn skip_scaling_list(bits: &mut BitReader, size: usize) -> Option<()> {
    let mut last = 8i64;
    let mut next = 8i64;
    for _ in 0..size {
        if next != 0 {
            next = (last + bits.se()? + 256).rem_euclid(256);
        }
        if next != 0 {
            last = next;
        }
    }
    Some(())
}

fn unescape(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len());
    let mut zeros = 0;
    for &byte in payload {
        if zeros >= 2 && byte == 3 {
            zeros = 0;
            continue;
        }
        zeros = if byte == 0 { zeros + 1 } else { 0 };
        out.push(byte);
    }
    out
}

struct BitReader<'a> {
    data: &'a [u8],
    position: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, position: 0 }
    }

    fn flag(&mut self) -> Option<bool> {
        let byte = *self.data.get(self.position / 8)?;
        let bit = (byte >> (7 - self.position % 8)) & 1;
        self.position += 1;
        Some(bit == 1)
    }

    fn bits(&mut self, count: u32) -> Option<u64> {
        (0..count).try_fold(0u64, |value, _| Some((value << 1) | u64::from(self.flag()?)))
    }

    fn byte(&mut self) -> Option<u8> {
        self.bits(8).and_then(|value| u8::try_from(value).ok())
    }

    fn skip(&mut self, count: usize) -> Option<()> {
        let end = self.position.checked_add(count)?;
        (end <= self.data.len() * 8).then(|| self.position = end)
    }

    fn ue(&mut self) -> Option<u64> {
        let mut zeros = 0u32;
        while !self.flag()? {
            zeros += 1;
            if zeros > 32 {
                return None;
            }
        }
        Some((1u64 << zeros) - 1 + self.bits(zeros)?)
    }

    fn se(&mut self) -> Option<i64> {
        let code = i64::try_from(self.ue()?).ok()?;
        Some(if code % 2 == 1 { (code + 1) / 2 } else { -(code / 2) })
    }
}

#[cfg(test)]
mod tests {
    use super::super::nal::fixtures::{self, avc_frame, avc_parameter_sets};
    use super::*;

    fn carplay_home_parameter_sets() -> Vec<u8> {
        fixtures::annex_b_units(&fixtures::read("h264/carplay-home.h264"))[..2].concat()
    }

    #[test]
    fn the_iphones_sps_signals_full_range_bt601() {
        let signal = h264_video_signal(&carplay_home_parameter_sets()).unwrap();
        assert_eq!(
            signal,
            VideoSignal {
                full_range: true,
                colour_primaries: 1,
                transfer_characteristics: 13,
                matrix_coefficients: 6,
            }
        );
        assert_eq!(
            signal.color_space(),
            ColorSpace {
                range: ColorRange::Full,
                matrix: ColorMatrix::Bt601,
            }
        );
    }

    #[test]
    fn an_sps_without_vui_falls_back_to_limited_range_bt709() {
        let signal = h264_video_signal(&avc_parameter_sets()).unwrap();
        assert_eq!(signal, VideoSignal::default());
        assert_eq!(signal.color_space(), ColorSpace::BT709_LIMITED);
    }

    #[test]
    fn slices_and_truncated_parameter_sets_carry_no_signal() {
        assert_eq!(h264_video_signal(&avc_frame(0)), None);
        let sps = &carplay_home_parameter_sets()[..12];
        assert_eq!(h264_video_signal(sps), None);
        assert_eq!(h264_video_signal(&[]), None);
    }

    #[test]
    fn three_byte_start_codes_and_emulation_prevention_are_handled() {
        let stream = carplay_home_parameter_sets();
        let three_byte = &stream[1..];
        assert_eq!(
            h264_video_signal(three_byte).map(VideoSignal::color_space),
            h264_video_signal(&stream).map(VideoSignal::color_space)
        );
        assert_eq!(unescape(&[0, 0, 3, 1, 0, 0, 3, 0]), vec![0, 0, 1, 0, 0, 0]);
    }

    #[test]
    fn exp_golomb_codes_decode() {
        let mut bits = BitReader::new(&[0b1010_0110, 0b0111_0000]);
        assert_eq!(bits.ue(), Some(0));
        assert_eq!(bits.ue(), Some(1));
        assert_eq!(bits.ue(), Some(2));
        assert_eq!(bits.se(), Some(-3));
    }
}
