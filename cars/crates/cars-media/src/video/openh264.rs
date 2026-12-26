// SPDX-License-Identifier: GPL-3.0-only
// Derived from ChairPlay (io/github/numberonebot/chairplay/media/VideoDecoder.kt).

use cars_airplay::VideoCodec;
use openh264::decoder::Decoder;
use openh264::formats::YUVSource;

use super::sps::h264_video_signal;
use super::{ColorSpace, PixelFormat, VideoDecoder, VideoFrame};
use crate::MediaError;

/// Software H.264 through the bundled OpenH264: Annex B in, tightly packed I420 out.
#[derive(Default)]
pub struct Openh264Decoder {
    decoder: Option<Decoder>,
    parameter_sets: Vec<u8>,
    color: ColorSpace,
}

impl Openh264Decoder {
    pub fn new() -> Self {
        Self::default()
    }

    fn follow_color(&mut self, annex_b: &[u8]) {
        let Some(signal) = h264_video_signal(annex_b) else {
            return;
        };
        let color = signal.color_space();
        if color != self.color {
            tracing::info!("H264 video signal {signal:?}, drawn as {color:?}");
        }
        self.color = color;
    }

    fn fresh() -> Result<Decoder, MediaError> {
        Decoder::new().map_err(|error| MediaError::Decode(format!("cannot open the H264 decoder ({error})")))
    }
}

impl VideoDecoder for Openh264Decoder {
    /// A configuration starts the stream again with a fresh decoder, fed `annex_b_parameter_sets` (SPS and PPS) at
    /// once; none (empty) leaves the stream to bring its own.
    fn configure(&mut self, codec: VideoCodec, annex_b_parameter_sets: &[u8]) -> Result<(), MediaError> {
        if codec != VideoCodec::H264 {
            self.decoder = None;
            return Err(MediaError::Unsupported(format!("OpenH264 has no {codec:?} decoder")));
        }
        let mut decoder = Self::fresh()?;
        if !annex_b_parameter_sets.is_empty() {
            decoder
                .decode(annex_b_parameter_sets)
                .map_err(|error| MediaError::Decode(format!("parameter sets rejected: {error}")))?;
        }
        self.decoder = Some(decoder);
        self.parameter_sets = annex_b_parameter_sets.to_vec();
        self.color = ColorSpace::default();
        self.follow_color(annex_b_parameter_sets);
        Ok(())
    }

    fn decode(&mut self, annex_b: &[u8]) -> Result<Vec<VideoFrame>, MediaError> {
        self.follow_color(annex_b);
        let decoder = match &mut self.decoder {
            Some(decoder) => decoder,
            empty => empty.insert(Self::fresh()?),
        };
        match decoder.decode(annex_b) {
            Ok(Some(picture)) => Ok(vec![copy_i420(&picture, self.color)?]),
            Ok(None) => Ok(Vec::new()),
            Err(error) => {
                let failure = MediaError::Decode(format!("decode failed: {error}"));
                // An error resets OpenH264 and drops the parameter sets, and a repeated configuration keeps this
                // decoder, so without them again no later keyframe would decode.
                if !self.parameter_sets.is_empty() {
                    let _ = decoder.decode(&self.parameter_sets);
                }
                Err(failure)
            }
        }
    }
}

fn copy_i420(picture: &impl YUVSource, color: ColorSpace) -> Result<VideoFrame, MediaError> {
    let (width, height) = picture.dimensions();
    let (y_stride, u_stride, v_stride) = picture.strides();
    let chroma_width = width.div_ceil(2);
    let chroma_height = height.div_ceil(2);
    let planes = vec![
        pack_plane(picture.y(), y_stride, width, height)?,
        pack_plane(picture.u(), u_stride, chroma_width, chroma_height)?,
        pack_plane(picture.v(), v_stride, chroma_width, chroma_height)?,
    ];
    Ok(VideoFrame {
        width: u32::try_from(width).map_err(|_| MediaError::Decode(format!("picture width {width}")))?,
        height: u32::try_from(height).map_err(|_| MediaError::Decode(format!("picture height {height}")))?,
        format: PixelFormat::I420,
        planes,
        strides: vec![width, chroma_width, chroma_width],
        sender_nanos: 0,
        color,
    })
}

pub(crate) fn pack_plane(source: &[u8], stride: usize, width: usize, height: usize) -> Result<Vec<u8>, MediaError> {
    let mut packed = Vec::with_capacity(width * height);
    for row in 0..height {
        let start = row * stride;
        let line = source
            .get(start..start + width)
            .ok_or_else(|| MediaError::Decode(format!("plane of {} bytes is short of row {row}", source.len())))?;
        packed.extend_from_slice(line);
    }
    Ok(packed)
}

#[cfg(test)]
mod tests {
    use super::super::nal::fixtures::*;
    use super::*;

    #[test]
    fn decodes_annex_b_stream_with_the_sps_pps_of_avcc() {
        let mut decoder = Openh264Decoder::new();
        decoder.configure(VideoCodec::H264, &avc_parameter_sets()).unwrap();
        let mut frames = Vec::new();
        for index in 0..3 {
            frames.extend(decoder.decode(&avc_frame(index)).unwrap());
        }
        assert_eq!(frames.len(), 3);
        for frame in frames {
            assert_eq!(frame.width, 320);
            assert_eq!(frame.height, 240);
            assert_eq!(frame.format, PixelFormat::I420);
            assert_eq!(frame.strides, vec![320, 160, 160]);
            assert_eq!(frame.planes[0].len(), 320 * 240);
            assert_eq!(frame.planes[1].len(), 160 * 120);
            assert_eq!(frame.planes[2].len(), 160 * 120);
        }
    }

    #[test]
    fn frames_carry_the_color_their_sps_signals() {
        let mut decoder = Openh264Decoder::new();
        let units = annex_b_units(&read("h264/carplay-home.h264"));
        let iphone = ColorSpace {
            range: crate::ColorRange::Full,
            matrix: crate::ColorMatrix::Bt601,
        };
        decoder.configure(VideoCodec::H264, &units[..2].concat()).unwrap();
        assert_eq!(decoder.decode(&units[2]).unwrap()[0].color, iphone);

        decoder.configure(VideoCodec::H264, &avc_parameter_sets()).unwrap();
        assert_eq!(
            decoder.decode(&avc_frame(0)).unwrap()[0].color,
            ColorSpace::BT709_LIMITED
        );

        decoder.configure(VideoCodec::H264, &[]).unwrap();
        assert_eq!(decoder.decode(&units[..3].concat()).unwrap()[0].color, iphone);
    }

    #[test]
    fn a_new_configuration_starts_again() {
        let mut decoder = Openh264Decoder::new();
        decoder.configure(VideoCodec::H264, &avc_parameter_sets()).unwrap();
        assert_eq!(decoder.decode(&avc_frame(0)).unwrap().len(), 1);
        decoder.configure(VideoCodec::H264, &avc_parameter_sets()).unwrap();
        assert_eq!(decoder.decode(&avc_frame(0)).unwrap().len(), 1);
        assert_eq!(decoder.decode(&avc_frame(1)).unwrap().len(), 1);
    }

    fn fnv1a(planes: &[Vec<u8>]) -> String {
        let hash = planes.iter().flatten().fold(0xcbf2_9ce4_8422_2325u64, |hash, &byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
        });
        format!("{hash:016x}")
    }

    fn decode_carplay_home(decoder: &mut Openh264Decoder) -> Vec<String> {
        let units = annex_b_units(&read("h264/carplay-home.h264"));
        let (parameter_sets, slices) = units.split_at(2);
        decoder.configure(VideoCodec::H264, &parameter_sets.concat()).unwrap();
        slices
            .iter()
            .enumerate()
            .flat_map(|(index, slice)| {
                decoder
                    .decode(slice)
                    .unwrap_or_else(|error| panic!("frame {index}: {error}"))
            })
            .map(|frame| fnv1a(&frame.planes))
            .collect()
    }

    #[test]
    fn decodes_the_iphones_long_term_references_as_ffmpeg_does() {
        let expected: Vec<String> = String::from_utf8(read("h264/carplay-home.fnv"))
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        assert_eq!(expected.len(), 34);

        let decoded = decode_carplay_home(&mut Openh264Decoder::new());

        assert_eq!(decoded.len(), expected.len());
        for (index, (decoded, expected)) in decoded.iter().zip(&expected).enumerate() {
            assert_eq!(decoded, expected, "frame {index}");
        }
    }

    #[test]
    fn a_rejected_packet_leaves_the_decoder_able_to_start_again_from_a_keyframe() {
        let mut decoder = Openh264Decoder::new();
        decoder.configure(VideoCodec::H264, &avc_parameter_sets()).unwrap();
        assert_eq!(decoder.decode(&avc_frame(0)).unwrap().len(), 1);

        assert!(decoder.decode(&[0, 0, 0, 1, 0x65, 0xff, 0xff, 0xff, 0xff]).is_err());

        assert_eq!(decoder.decode(&avc_frame(0)).unwrap().len(), 1);
        assert_eq!(decoder.decode(&avc_frame(1)).unwrap().len(), 1);
    }

    #[test]
    fn hevc_is_unsupported() {
        let mut decoder = Openh264Decoder::new();
        assert!(matches!(
            decoder.configure(VideoCodec::H265, &[]),
            Err(MediaError::Unsupported(_))
        ));
    }

    #[test]
    fn pack_plane_drops_row_padding_and_rejects_short_planes() {
        assert_eq!(pack_plane(&[1, 2, 0, 3, 4, 0], 3, 2, 2).unwrap(), vec![1, 2, 3, 4]);
        assert!(pack_plane(&[1, 2, 0, 3], 3, 2, 2).is_err());
    }
}
