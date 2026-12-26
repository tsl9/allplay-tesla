// SPDX-License-Identifier: GPL-3.0-only
// Derived from ChairPlay (io/github/numberonebot/chairplay/media/PcmDecoders.kt).

use cars_airplay::{AudioCodecKind, AudioFormat};
use symphonia::core::codecs::audio::well_known::CODEC_ID_AAC;
use symphonia::core::codecs::audio::{AudioCodecParameters, AudioDecoder, AudioDecoderOptions};
use symphonia::core::packet::PacketRef;
use symphonia::core::units::{Duration, Timestamp};
use symphonia::default::codecs::AacDecoder;

use crate::codec_support::aac_frequency_index;
use crate::{MediaError, PcmDecoder};

const RTP_HEADER_LEN: usize = 12;
const MIN_OPUS_PACKET_BYTES: usize = 4;

/// The RTP payload of `rtp`: past the fixed header and any CSRC entries. The audio stream hands over the
/// 12-byte header followed by the already decrypted payload, so for CarPlay streams, which carry no CSRC,
/// this is simply byte 12 onwards.
pub fn rtp_payload(rtp: &[u8]) -> &[u8] {
    let csrc_count = rtp.first().map_or(0, |first| usize::from(first & 0x0f));
    rtp.get(RTP_HEADER_LEN + 4 * csrc_count..).unwrap_or_default()
}

/// CarPlay's LPCM is big-endian 16-bit. A stray odd byte is dropped.
pub fn lpcm_big_endian_to_little(payload: &[u8]) -> Vec<u8> {
    payload
        .as_chunks::<2>()
        .0
        .iter()
        .flat_map(|&[high, low]| [low, high])
        .collect()
}

pub struct LpcmDecoder;

impl PcmDecoder for LpcmDecoder {
    fn decode(&mut self, payload: &[u8]) -> Result<Vec<i16>, MediaError> {
        Ok(payload
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&pair| i16::from_be_bytes(pair))
            .collect())
    }
}

pub struct OpusPcmDecoder {
    decoder: opus::Decoder,
    channels: usize,
    pcm: Vec<i16>,
}

impl OpusPcmDecoder {
    /// 120 ms at 48 kHz, the longest Opus packet.
    const MAX_FRAME_SAMPLES: usize = 5760;

    pub fn new(sample_rate: u32, channels: u16) -> Result<Self, MediaError> {
        let opus_channels = match channels {
            1 => opus::Channels::Mono,
            2 => opus::Channels::Stereo,
            _ => return Err(MediaError::InvalidArgument("Number of channels must be 1 or 2".into())),
        };
        let decoder = opus::Decoder::new(sample_rate, opus_channels)
            .map_err(|e| MediaError::InvalidArgument(format!("cannot open the Opus decoder: {e}")))?;
        let channels = usize::from(channels);
        Ok(Self {
            decoder,
            channels,
            pcm: vec![0; Self::MAX_FRAME_SAMPLES * channels],
        })
    }
}

impl PcmDecoder for OpusPcmDecoder {
    fn decode(&mut self, payload: &[u8]) -> Result<Vec<i16>, MediaError> {
        let samples = self
            .decoder
            .decode(payload, &mut self.pcm, false)
            .map_err(|e| MediaError::Decode(format!("Opus decode failed ({e})")))?;
        Ok(self.pcm.get(..samples * self.channels).unwrap_or_default().to_vec())
    }
}

/// AAC-LC over symphonia's decoder, fed raw access units with an AudioSpecificConfig built from the stream's
/// rate and channels. Its float output is interleaved to 16-bit here.
pub struct AacPcmDecoder {
    decoder: AacDecoder,
    floats: Vec<f32>,
}

impl AacPcmDecoder {
    pub fn new(sample_rate: u32, channels: u16) -> Result<Self, MediaError> {
        let mut params = AudioCodecParameters::new();
        params
            .for_codec(CODEC_ID_AAC)
            .with_sample_rate(sample_rate)
            .with_extra_data(audio_specific_config(sample_rate, channels).into());
        let decoder = AacDecoder::try_new(&params, &AudioDecoderOptions::default())
            .map_err(|e| MediaError::Unsupported(format!("cannot open the AAC decoder: {e}")))?;
        Ok(Self {
            decoder,
            floats: Vec::new(),
        })
    }
}

impl PcmDecoder for AacPcmDecoder {
    fn decode(&mut self, payload: &[u8]) -> Result<Vec<i16>, MediaError> {
        if payload.is_empty() {
            return Ok(Vec::new());
        }
        let packet = PacketRef::new(0, Timestamp::from(0i64), Duration::from(0u64), payload);
        let decoded = self
            .decoder
            .decode_ref(&packet)
            .map_err(|e| MediaError::Decode(format!("AAC decode failed ({e})")))?;
        decoded.copy_to_vec_interleaved(&mut self.floats);
        Ok(self
            .floats
            .iter()
            .map(|&value| ((value * 32768.0) as i32).clamp(-32768, 32767) as i16)
            .collect())
    }
}

/// An AAC-LC AudioSpecificConfig: object type 2, the rate's frequency index, the channel configuration, and a
/// GASpecificConfig of 1024-sample frames without core coder or extension.
fn audio_specific_config(sample_rate: u32, channels: u16) -> [u8; 2] {
    let object_type: u16 = 2;
    let frequency_index = u16::from(aac_frequency_index(sample_rate));
    let channel_config = channels.clamp(1, 7);
    ((object_type << 11) | (frequency_index << 7) | (channel_config << 3)).to_be_bytes()
}

/// The decoder for `format`'s codec.
pub fn pcm_decoder(format: &AudioFormat) -> Result<Box<dyn PcmDecoder>, MediaError> {
    Ok(match format.codec {
        AudioCodecKind::Opus => Box::new(OpusPcmDecoder::new(format.sample_rate, format.channels)?),
        AudioCodecKind::AacLc => Box::new(AacPcmDecoder::new(format.sample_rate, format.channels)?),
        AudioCodecKind::Lpcm => Box::new(LpcmDecoder),
    })
}

/// What of `rtp` goes to the `codec`'s decoder.
pub fn audio_payload(rtp: &[u8], codec: AudioCodecKind) -> &[u8] {
    let payload = rtp_payload(rtp);
    // Opus packets shorter than 4 bytes are DTX filler; the Android sink skips them as well.
    if codec == AudioCodecKind::Opus && payload.len() < MIN_OPUS_PACKET_BYTES {
        &[]
    } else {
        payload
    }
}

#[cfg(test)]
mod tests {
    use std::f64::consts::PI;

    use super::*;
    use crate::codec_support::adts_frame;

    /// ADTS frames from FFmpeg's AAC encoder (96 kb/s) of a 440 Hz sine at 0.3 full scale, one per 1024-sample
    /// frame, the first being the encoder's priming frame.
    const AAC_44100_STEREO: &[&str] = &[
        "fff1508014bffcde02004c61766336332e32342e3130300042589fffffffe000055b311c2f0419af555c71f522ee4924968dcb492222033b3b3d3aafe1fb504848495cd2532348cec0c6c18181818181818d83030303220606366c181912206366c181819122446cd9b06448914b29b372cb2c008402b084215ad4054405484056a8420ad6b084215ad484056b08420ad4056a8420ad4056b084215ad4400007c1f2000007",
        "fff150800d1ffc2149eefffff456608e03658921afa9c69c6bfbbae1ae3561bfc49cbd618ccd2c5d5f9e0cd2aa07ce263fce7ea7f39fa9fcdea202230088f388bc07eecd9e11fd0df7789d04eb8ff094bfac678b9e89e2fa5084c413041ac107c00130000741d0e0",
        "fff15080139ffc217c4ffffffff000024ed4c3250c81073dfa7d74a58b5dac2492e4922490146e5e61fd2facffa7b87f4bc6368c1207768ac7c2f9afeb6ce870ec2d3e4f261209d38e38b327dfdf41fe3e1b4fbfbe83fc7c369f7f784ff1f0d8f7f72793f8997c43c24a05308c004a0065f114c265c03099700c265c030997018b0997c462c24a004a004a0065c02665c057092800003e0f90000038",
        "fff15080105ffc211c4ffffffff00002148963240d01cdbf6fe1d7fb5deb5d092ee4924492240fa51420e68c996c6ed780a28a28a28a28a28a28a362289b0d9b23b363f944f86b35ebd736bd7af5ebd7af5ebd7af5835eb986bd7af58d7af5ebd7af5b5ebd7af5ebd7af580d7af5ebd7335ebd7af5eb9ebd7ad30000f83e400000e0",
        "fff15080105ffc211c4ffffffff000021887642b8941cc67ff59ffbaf5ad6ae0b972449244883e53ce6293d5704a84685fa64f3cf3cf3cf3cf3cf3cf3cf3cea02750501f2e657cbe5c47cb8c517ca28a288800228800228a220228a28a2211451451445145145145145a806ad50d41ab56ad5ab5421001ab542b00001f07c800001c",
        "fff1508012bffc211c4ffffffff000021d8962679381c5faffb38ffcaf56bbb5b4649249244903b3b4930694df96b3ef741f10926926926926919d9d9d9d9d9d9d9d9d9d9d9d9d9d9d9d9d9d9d9d9d9d9d9dbe5c40f94e07ca7501cd3ce04f3cea0279e75013cf3cf3813cf3cf3ce279e79e79e73cf3cf3cf3cf3ce700002751d40013cf3cf3ce713cf3cf3cf3ce001f07c800001c",
    ];
    const AAC_48000_MONO: &[&str] = &[
        "fff14c401fbffcde02004c61766336332e32342e313030000264ad5b28d05470a0c772f3eaf57b5c3259cc9124922398880f82f49fb17de7cebf3bfc6cea8bb82423ca9755d0dfe1b5b6c8578ef0ef0dd8df9df0ef4deb2f45f42e61e6aca73ab8e4ae366accf626e565b9596e53b628d9ea592a5927d6cd5f998ccc665a65a8ad456a6ce9b1998ccc665a25a25a8ad1251253251b0606448911b366cda2448911b366cda2448a594d9b9659659659659659659659659659659659659659659659659659659659659659659659659659659659659659659659659659659659659659600210ad6a42054210d55ad508415a886ad55ad610842b5a90800e",
        "fff14c400f1ffc013e8fded3227692097f32e5ebfa7b65eae86d4ecde0dc96ad6b979efaeb3431ece76f393e71760b23af0d125c6658bcce46cfa7d2703e9f4fa6b9c01f4fa7d358150ab00836450b4f8e331ea6b64ddf179b5d5deafab914faa9d3f16d8eefc641a5ba120d2dd090606965bae1212045c0",
        "fff14c40149ffc0116f52dcc4250b99eb04d7d4990335a4bd1ac5c92491205f5f56fc17f1a2c9f0dc15190f584b9ef33ada59262091478f83fdaf9afb36cebb857961beb3f81fbefdf7bc734b8513ba329ea7a8b351e2c3c9e4f276e0e0d8e38e2cc0fefef09fe3e3e13efefa0ff1f1987bfbe81f1f1f03dfdf40f8f8f819fdf407fe0c33fbe80ffc44c82803b0b8a00a00a00a00a00a0b8a44bdca00a00a44c97280380",
    ];

    fn hex(text: &str) -> Vec<u8> {
        (0..text.len())
            .step_by(2)
            .map(|at| u8::from_str_radix(&text[at..at + 2], 16).unwrap())
            .collect()
    }

    fn access_units(frames: &[&str], sample_rate: u32, channels: u16) -> Vec<Vec<u8>> {
        frames
            .iter()
            .map(|frame| {
                let adts = hex(frame);
                let unit = adts[7..].to_vec();
                assert_eq!(adts, adts_frame(&unit, sample_rate, channels));
                unit
            })
            .collect()
    }

    fn rtp_header(csrc_count: u8) -> Vec<u8> {
        let mut header = vec![0u8; 12 + 4 * usize::from(csrc_count)];
        header[0] = 0x80 | csrc_count;
        header[1] = 96;
        header
    }

    fn tone(frames: usize, channels: usize, sample_rate: f64, amplitude: f64) -> Vec<i16> {
        (0..frames * channels)
            .map(|at| ((2.0 * PI * 440.0 * (at / channels) as f64 / sample_rate).sin() * amplitude) as i16)
            .collect()
    }

    /// The amplitude of the 440 Hz component of one channel, and the share of the channel's energy it holds.
    fn tone_at_440(pcm: &[i16], channels: usize, channel: usize, sample_rate: f64) -> (f64, f64) {
        let samples: Vec<f64> = pcm
            .iter()
            .skip(channel)
            .step_by(channels)
            .map(|&s| f64::from(s))
            .collect();
        let n = samples.len() as f64;
        let (mut re, mut im) = (0.0, 0.0);
        for (at, sample) in samples.iter().enumerate() {
            let phase = 2.0 * PI * 440.0 * at as f64 / sample_rate;
            re += sample * phase.cos();
            im -= sample * phase.sin();
        }
        let amplitude = 2.0 * (re * re + im * im).sqrt() / n;
        let energy = samples.iter().map(|s| s * s).sum::<f64>() / n;
        (amplitude, amplitude * amplitude / 2.0 / energy)
    }

    #[test]
    fn strips_rtp_header_with_csrc() {
        let payload = [9u8, 8, 7];
        assert_eq!(payload, rtp_payload(&[rtp_header(0), payload.to_vec()].concat()));
        assert_eq!(payload, rtp_payload(&[rtp_header(2), payload.to_vec()].concat()));
        let mut rtp: Vec<u8> = (0..24).collect();
        rtp[0] = 0x82;
        assert_eq!(20, rtp_payload(&rtp)[0]);
        assert_eq!(0, rtp_payload(&[0; 11]).len());
        assert_eq!(0, rtp_payload(&[]).len());
    }

    #[test]
    fn lpcm_swapped_to_little_endian() {
        assert_eq!(vec![0x34, 0x12], lpcm_big_endian_to_little(&[0x12, 0x34]));
        assert_eq!(vec![2, 1, 4, 3], lpcm_big_endian_to_little(&[1, 2, 3, 4, 5]));
    }

    #[test]
    fn lpcm_decodes_big_endian_samples() {
        let mut decoder = LpcmDecoder;
        assert_eq!(
            vec![0x1234, -2, 0x0100],
            decoder.decode(&[0x12, 0x34, 0xff, 0xfe, 0x01, 0x00, 0x77]).unwrap()
        );
        let swapped = lpcm_big_endian_to_little(&[0x12, 0x34, 0xff, 0xfe]);
        let native: Vec<i16> = swapped
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&pair| i16::from_le_bytes(pair))
            .collect();
        assert_eq!(native, decoder.decode(&[0x12, 0x34, 0xff, 0xfe]).unwrap());
    }

    #[test]
    fn opus_packet_decodes_to_960_samples_at_48k() {
        let mut encoder = opus::Encoder::new(48_000, opus::Channels::Stereo, opus::Application::Audio).unwrap();
        let packet = encoder.encode_vec(&tone(960, 2, 48_000.0, 8000.0), 1275).unwrap();
        let mut decoder = OpusPcmDecoder::new(48_000, 2).unwrap();
        assert_eq!(960 * 2, decoder.decode(&packet).unwrap().len());
    }

    #[test]
    fn opus_round_trip_keeps_a_440_hz_tone() {
        let mut encoder = opus::Encoder::new(48_000, opus::Channels::Stereo, opus::Application::Audio).unwrap();
        let mut decoder = OpusPcmDecoder::new(48_000, 2).unwrap();
        let input = tone(960 * 50, 2, 48_000.0, 8000.0);
        let mut output = Vec::new();
        for frame in input.as_chunks::<{ 960 * 2 }>().0 {
            let packet = encoder.encode_vec(frame.as_slice(), 1275).unwrap();
            output.extend(decoder.decode(&packet).unwrap());
        }
        assert_eq!(input.len(), output.len());
        let settled = &output[960 * 2 * 10..];
        for channel in 0..2 {
            let (amplitude, share) = tone_at_440(settled, 2, channel, 48_000.0);
            assert!(
                (amplitude - 8000.0).abs() < 800.0,
                "channel {channel}: amplitude {amplitude}"
            );
            assert!(share > 0.95, "channel {channel}: share {share}");
        }
    }

    #[test]
    fn opus_rejects_more_than_two_channels() {
        assert!(matches!(
            OpusPcmDecoder::new(48_000, 6),
            Err(MediaError::InvalidArgument(_))
        ));
    }

    #[test]
    fn aac_access_unit_decodes_to_1024_samples() {
        let units = access_units(AAC_44100_STEREO, 44_100, 2);
        let mut decoder = AacPcmDecoder::new(44_100, 2).unwrap();
        assert_eq!(1024 * 2, decoder.decode(&units[0]).unwrap().len());
    }

    #[test]
    fn aac_frames_decode_at_their_rate_and_keep_the_tone() {
        for (frames, sample_rate, channels) in [(AAC_44100_STEREO, 44_100, 2u16), (AAC_48000_MONO, 48_000, 1)] {
            let units = access_units(frames, sample_rate, channels);
            let mut decoder = AacPcmDecoder::new(sample_rate, channels).unwrap();
            assert_eq!(Some(sample_rate), decoder.decoder.codec_params().sample_rate);
            let mut pcm = Vec::new();
            for unit in &units {
                let decoded = decoder.decode(unit).unwrap();
                assert_eq!(1024 * usize::from(channels), decoded.len());
                pcm.extend(decoded);
            }
            let settled = &pcm[2048 * usize::from(channels)..];
            for channel in 0..usize::from(channels) {
                let (amplitude, share) = tone_at_440(settled, usize::from(channels), channel, f64::from(sample_rate));
                assert!(
                    (amplitude - 0.3 * 32768.0).abs() < 0.1 * 0.3 * 32768.0,
                    "{sample_rate}: amplitude {amplitude}"
                );
                assert!(share > 0.95, "{sample_rate}: share {share}");
            }
        }
    }

    #[test]
    fn empty_aac_payload_decodes_to_nothing() {
        let mut decoder = AacPcmDecoder::new(44_100, 2).unwrap();
        assert!(decoder.decode(&[]).unwrap().is_empty());
    }

    #[test]
    fn audio_specific_config_matches_the_stream() {
        assert_eq!([0x12, 0x10], audio_specific_config(44_100, 2));
        assert_eq!([0x11, 0x88], audio_specific_config(48_000, 1));
    }

    #[test]
    fn pcm_decoder_picks_the_codec() {
        let lpcm = AudioFormat::new(AudioCodecKind::Lpcm, 48_000, 1, 100);
        assert_eq!(vec![0x1000], pcm_decoder(&lpcm).unwrap().decode(&[0x10, 0x00]).unwrap());
        let aac = AudioFormat::new(AudioCodecKind::AacLc, 44_100, 2, 96);
        let units = access_units(AAC_44100_STEREO, 44_100, 2);
        assert_eq!(2048, pcm_decoder(&aac).unwrap().decode(&units[0]).unwrap().len());
        let opus = AudioFormat::new(AudioCodecKind::Opus, 48_000, 2, 96);
        assert!(pcm_decoder(&opus).is_ok());
        let opus_surround = AudioFormat::new(AudioCodecKind::Opus, 48_000, 6, 96);
        assert!(pcm_decoder(&opus_surround).is_err());
    }

    #[test]
    fn short_opus_packets_are_dtx_filler() {
        let rtp = |payload: &[u8]| [rtp_header(0), payload.to_vec()].concat();
        assert!(audio_payload(&rtp(&[1, 2, 3]), AudioCodecKind::Opus).is_empty());
        assert_eq!([1, 2, 3, 4], audio_payload(&rtp(&[1, 2, 3, 4]), AudioCodecKind::Opus));
        assert_eq!([1, 2, 3], audio_payload(&rtp(&[1, 2, 3]), AudioCodecKind::AacLc));
        assert_eq!([1, 2], audio_payload(&rtp(&[1, 2]), AudioCodecKind::Lpcm));
    }
}
