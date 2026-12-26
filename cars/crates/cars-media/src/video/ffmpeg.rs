// SPDX-License-Identifier: GPL-3.0-only
// Derived from ChairPlay (io/github/numberonebot/chairplay/media/FfmpegHardware.kt, io/github/numberonebot/chairplay/media/VideoFrameCopy.kt).

use std::ffi::c_void;
use std::ptr;

use cars_airplay::VideoCodec;
use cars_core::Diag;
use ffmpeg::codec::{self, Id};
use ffmpeg::ffi;
use ffmpeg::format::Pixel;
use ffmpeg::software::scaling;
use ffmpeg::util::{color, frame};
use ffmpeg_next as ffmpeg;

use super::nal::is_random_access;
use super::openh264::pack_plane;
use super::{ColorMatrix, ColorRange, ColorSpace, PixelFormat, VideoDecoder, VideoFrame};
use crate::MediaError;

/// The GPU video decoding FFmpeg offers on a system: its device type, the pixel format of the frames it decodes into,
/// and the names the log uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HardwareVideo {
    pub device_type: ffi::AVHWDeviceType,
    pub pixel_format: Pixel,
    pub name: &'static str,
    pub api_name: &'static str,
}

impl HardwareVideo {
    pub const D3D11VA: Self = Self {
        device_type: ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_D3D11VA,
        pixel_format: Pixel::D3D11,
        name: "D3D11",
        api_name: "D3D11VA",
    };
    pub const VIDEOTOOLBOX: Self = Self {
        device_type: ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VIDEOTOOLBOX,
        pixel_format: Pixel::VIDEOTOOLBOX,
        name: "VideoToolbox",
        api_name: "VideoToolbox",
    };
    pub const VAAPI: Self = Self {
        device_type: ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
        pixel_format: Pixel::VAAPI,
        name: "VAAPI",
        api_name: "VA-API",
    };

    /// The GPU decoding ChairPlay uses on this system; None decodes in software only.
    pub fn current() -> Option<Self> {
        if cfg!(windows) { Some(Self::D3D11VA) } else { None }
    }
}

fn codec_id(codec: VideoCodec) -> Id {
    match codec {
        VideoCodec::H264 => Id::H264,
        VideoCodec::H265 => Id::HEVC,
    }
}

fn init() {
    let _ = ffmpeg::init();
}

pub fn has_decoder(codec: VideoCodec) -> bool {
    init();
    ffmpeg::decoder::find(codec_id(codec)).is_some()
}

struct FfmpegHardware {
    video: HardwareVideo,
    downloaded: frame::Video,
}

/// Picks the device's format, else the first software one. FFmpeg calls again without the hardware format if this
/// stream or profile cannot use the device. The wanted format travels in the context's `opaque`.
unsafe extern "C" fn get_format(
    context: *mut ffi::AVCodecContext,
    formats: *const ffi::AVPixelFormat,
) -> ffi::AVPixelFormat {
    let wanted = unsafe { (*context).opaque } as isize;
    let mut software = ffi::AVPixelFormat::AV_PIX_FMT_NONE;
    let mut cursor = formats;
    loop {
        let candidate = unsafe { *cursor };
        if candidate == ffi::AVPixelFormat::AV_PIX_FMT_NONE {
            break;
        }
        if candidate as isize == wanted {
            return candidate;
        }
        let desc = unsafe { ffi::av_pix_fmt_desc_get(candidate) };
        if software == ffi::AVPixelFormat::AV_PIX_FMT_NONE
            && !desc.is_null()
            && unsafe { (*desc).flags } & ffi::AV_PIX_FMT_FLAG_HWACCEL as u64 == 0
        {
            software = candidate;
        }
        cursor = unsafe { cursor.add(1) };
    }
    software
}

impl FfmpegHardware {
    fn open(context: &mut codec::Context, codec: &codec::codec::Codec, video: HardwareVideo) -> Option<Self> {
        let mut index = 0;
        loop {
            let config = unsafe { ffi::avcodec_get_hw_config(codec.as_ptr(), index) };
            if config.is_null() {
                return None;
            }
            index += 1;
            let (device_type, methods) = unsafe { ((*config).device_type, (*config).methods) };
            if device_type == video.device_type && methods & ffi::AV_CODEC_HW_CONFIG_METHOD_HW_DEVICE_CTX as i32 != 0 {
                break;
            }
        }
        let mut device: *mut ffi::AVBufferRef = ptr::null_mut();
        unsafe {
            if ffi::av_hwdevice_ctx_create(&mut device, video.device_type, ptr::null(), ptr::null_mut(), 0) < 0 {
                return None;
            }
            let raw = context.as_mut_ptr();
            (*raw).hw_device_ctx = ffi::av_buffer_ref(device);
            (*raw).opaque = ffi::AVPixelFormat::from(video.pixel_format) as isize as *mut c_void;
            (*raw).get_format = Some(get_format);
            ffi::av_buffer_unref(&mut device);
        }
        Some(Self {
            video,
            downloaded: frame::Video::empty(),
        })
    }

    fn download(&mut self, source: &frame::Video) -> Result<&frame::Video, String> {
        let result = unsafe {
            ffi::av_frame_unref(self.downloaded.as_mut_ptr());
            ffi::av_hwframe_transfer_data(self.downloaded.as_mut_ptr(), source.as_ptr(), 0)
        };
        if result < 0 {
            return Err(format!("{} frame transfer failed ({result})", self.video.name));
        }
        Ok(&self.downloaded)
    }
}

/// H.264 or HEVC through FFmpeg: GPU decoding with a download when `hardware` and `video` allow it, software after a
/// GPU failure. Pictures come out as packed I420, or NV12 as the GPU downloads them.
pub struct FfmpegDecoder {
    codec: VideoCodec,
    hardware: bool,
    video: Option<HardwareVideo>,
    log: Diag,
    decoder: ffmpeg::decoder::Video,
    gpu: Option<FfmpegHardware>,
    parameter_sets: Option<Vec<u8>>,
    prepend_parameters: bool,
    waiting_for_keyframe: bool,
    reported_hardware: Option<bool>,
    scaler: Option<(Pixel, u32, u32, scaling::Context)>,
    converted: frame::Video,
    hardware_frames: u64,
}

// SAFETY: every FFmpeg object here is owned by this decoder and used only through `&mut self`.
unsafe impl Send for FfmpegDecoder {}

impl FfmpegDecoder {
    pub fn new(codec: VideoCodec, hardware: bool, video: Option<HardwareVideo>, log: Diag) -> Result<Self, MediaError> {
        init();
        let (decoder, gpu) = open_context(codec, hardware, video, &log)?;
        Ok(Self {
            codec,
            hardware,
            video,
            log,
            decoder,
            gpu,
            parameter_sets: None,
            prepend_parameters: false,
            waiting_for_keyframe: false,
            reported_hardware: None,
            scaler: None,
            converted: frame::Video::empty(),
            hardware_frames: 0,
        })
    }

    pub fn hardware_frames(&self) -> u64 {
        self.hardware_frames
    }

    fn video_name(&self) -> &'static str {
        self.video.map_or("GPU", |video| video.name)
    }

    fn drain(&mut self, frames: &mut Vec<VideoFrame>) -> Option<String> {
        loop {
            let mut decoded = frame::Video::empty();
            match self.decoder.receive_frame(&mut decoded) {
                Ok(()) => {}
                Err(ffmpeg::Error::Other { errno }) if errno == ffmpeg::util::error::EAGAIN => return None,
                Err(ffmpeg::Error::Eof) => return None,
                Err(error) => return Some(format!("receive_frame failed: {error}")),
            }
            let on_gpu = self.video.is_some_and(|video| decoded.format() == video.pixel_format);
            let picture = if on_gpu {
                match self.gpu.as_mut().map(|gpu| gpu.download(&decoded)) {
                    Some(Ok(readable)) => copy_frame(readable, &mut self.scaler, &mut self.converted),
                    Some(Err(error)) => Err(error),
                    None => Err("a GPU frame without a GPU decoder".to_string()),
                }
            } else {
                copy_frame(&decoded, &mut self.scaler, &mut self.converted)
            };
            match picture {
                Ok(picture) => frames.push(picture),
                Err(error) => return Some(error),
            }
            if on_gpu {
                self.hardware_frames += 1;
            }
            if self.reported_hardware != Some(on_gpu) {
                self.reported_hardware = Some(on_gpu);
                let api = if on_gpu {
                    self.video.map_or("GPU", |video| video.api_name)
                } else {
                    "software"
                };
                (self.log)(&format!("{:?} decoder: {api}", self.codec));
            }
        }
    }
}

fn open_context(
    codec: VideoCodec,
    try_hardware: bool,
    video: Option<HardwareVideo>,
    log: &Diag,
) -> Result<(ffmpeg::decoder::Video, Option<FfmpegHardware>), MediaError> {
    let av_codec = ffmpeg::decoder::find(codec_id(codec))
        .ok_or_else(|| MediaError::Unsupported(format!("FFmpeg has no {codec:?} decoder")))?;
    let mut context = codec::Context::new_with_codec(av_codec);
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get()).clamp(1, 4);
    unsafe {
        let raw = context.as_mut_ptr();
        (*raw).flags |= ffi::AV_CODEC_FLAG_LOW_DELAY as i32;
        // FF_THREAD_SLICE: frame threading adds latency.
        (*raw).thread_type = 2;
        (*raw).thread_count = threads as i32;
    }
    let mut gpu = None;
    if try_hardware && let Some(video) = video {
        gpu = FfmpegHardware::open(&mut context, &av_codec, video);
    }
    match context.decoder().open_as(av_codec).and_then(|opened| opened.video()) {
        Ok(decoder) => Ok((decoder, gpu)),
        Err(error) => match (gpu, video) {
            (Some(_), Some(video)) => {
                log(&format!(
                    "{codec:?} {} open failed ({error}); using software",
                    video.name
                ));
                open_context(codec, false, None, log)
            }
            _ => Err(MediaError::Decode(format!(
                "cannot open the {codec:?} decoder ({error})"
            ))),
        },
    }
}

impl VideoDecoder for FfmpegDecoder {
    /// Starts the stream again with `annex_b_parameter_sets` (H.264 SPS and PPS; HEVC VPS, SPS and PPS) put before the
    /// next frame; none (empty) leaves the stream to bring its own.
    fn configure(&mut self, codec: VideoCodec, annex_b_parameter_sets: &[u8]) -> Result<(), MediaError> {
        if codec != self.codec {
            let (decoder, gpu) = open_context(codec, self.hardware, self.video, &self.log)?;
            self.decoder = decoder;
            self.gpu = gpu;
            self.codec = codec;
            self.reported_hardware = None;
        } else {
            self.decoder.flush();
            // FFmpeg's H.264 decoder only overwrites these when an SPS signals them, so a new stream without VUI
            // would inherit the last stream's.
            unsafe {
                let raw = self.decoder.as_mut_ptr();
                (*raw).color_range = ffi::AVColorRange::AVCOL_RANGE_UNSPECIFIED;
                (*raw).colorspace = ffi::AVColorSpace::AVCOL_SPC_UNSPECIFIED;
            }
        }
        self.parameter_sets = (!annex_b_parameter_sets.is_empty()).then(|| annex_b_parameter_sets.to_vec());
        self.prepend_parameters = true;
        self.waiting_for_keyframe = false;
        Ok(())
    }

    fn decode(&mut self, annex_b: &[u8]) -> Result<Vec<VideoFrame>, MediaError> {
        if self.waiting_for_keyframe {
            if !is_random_access(annex_b, self.codec) {
                return Ok(Vec::new());
            }
            self.waiting_for_keyframe = false;
        }
        let packet = match (&self.parameter_sets, self.prepend_parameters) {
            (Some(parameter_sets), true) => ffmpeg::Packet::copy(&[parameter_sets.as_slice(), annex_b].concat()),
            _ => ffmpeg::Packet::copy(annex_b),
        };
        self.prepend_parameters = false;
        let mut frames = Vec::new();
        let failure = match self.decoder.send_packet(&packet) {
            Err(error) => Some(format!("send_packet failed: {error}")),
            Ok(()) => self.drain(&mut frames),
        };
        let Some(failure) = failure else {
            return Ok(frames);
        };
        if self.gpu.is_none() {
            return Err(MediaError::Decode(failure));
        }
        let name = self.video_name();
        let (decoder, gpu) = open_context(self.codec, false, None, &self.log)?;
        self.decoder = decoder;
        self.gpu = gpu;
        self.hardware = false;
        self.prepend_parameters = true;
        self.waiting_for_keyframe = true;
        (self.log)(&format!("{:?} {name} failed; using software: {failure}", self.codec));
        if is_random_access(annex_b, self.codec) {
            frames.extend(self.decode(annex_b)?);
            Ok(frames)
        } else {
            Err(MediaError::Decode(format!(
                "software decoder needs a keyframe after {name} failure"
            )))
        }
    }
}

/// Software pictures are YUV420P and GPU downloads usually NV12, both kept as they are; anything else (P010 for Main
/// 10, say) is converted to YUV420P.
fn copy_frame(
    source: &frame::Video,
    scaler: &mut Option<(Pixel, u32, u32, scaling::Context)>,
    converted: &mut frame::Video,
) -> Result<VideoFrame, String> {
    let (width, height) = (source.width(), source.height());
    let mut frame = match source.format() {
        Pixel::YUV420P | Pixel::YUVJ420P => pack(source, PixelFormat::I420),
        Pixel::NV12 => pack(source, PixelFormat::Nv12),
        format => {
            let reuse = matches!(scaler, Some((f, w, h, _)) if *f == format && *w == width && *h == height);
            if !reuse {
                let context = scaling::Context::get(
                    format,
                    width,
                    height,
                    Pixel::YUV420P,
                    width,
                    height,
                    scaling::Flags::BILINEAR,
                )
                .map_err(|_| format!("cannot convert video pixel format {format:?}"))?;
                *scaler = Some((format, width, height, context));
            }
            if converted.width() != width || converted.height() != height || converted.format() != Pixel::YUV420P {
                *converted = frame::Video::new(Pixel::YUV420P, width, height);
            }
            let Some((_, _, _, context)) = scaler.as_mut() else {
                return Err(format!("cannot convert video pixel format {format:?}"));
            };
            context
                .run(source, converted)
                .map_err(|error| format!("incomplete converted video frame: {error}"))?;
            pack(converted, PixelFormat::I420)
        }
    }?;
    frame.color = color_of(source);
    Ok(frame)
}

fn pack(source: &frame::Video, format: PixelFormat) -> Result<VideoFrame, String> {
    let width = source.width() as usize;
    let height = source.height() as usize;
    let chroma_width = width.div_ceil(2);
    let chroma_height = height.div_ceil(2);
    let layout: Vec<(usize, usize)> = match format {
        PixelFormat::Nv12 => vec![(width, height), (chroma_width * 2, chroma_height)],
        _ => vec![
            (width, height),
            (chroma_width, chroma_height),
            (chroma_width, chroma_height),
        ],
    };
    if source.planes() < layout.len() {
        return Err(format!("{:?} frame with {} planes", source.format(), source.planes()));
    }
    let mut planes = Vec::with_capacity(layout.len());
    for (index, &(plane_width, plane_height)) in layout.iter().enumerate() {
        let plane = pack_plane(source.data(index), source.stride(index), plane_width, plane_height)
            .map_err(|error| error.to_string())?;
        planes.push(plane);
    }
    Ok(VideoFrame {
        width: source.width(),
        height: source.height(),
        format,
        planes,
        strides: layout.iter().map(|&(plane_width, _)| plane_width).collect(),
        sender_nanos: 0,
        color: ColorSpace::default(),
    })
}

fn color_of(source: &frame::Video) -> ColorSpace {
    let full = source.color_range() == color::Range::JPEG || source.format() == Pixel::YUVJ420P;
    let matrix = match source.color_space() {
        color::Space::BT709 => ColorMatrix::Bt709,
        color::Space::FCC | color::Space::BT470BG | color::Space::SMPTE170M => ColorMatrix::Bt601,
        _ => ColorMatrix::default(),
    };
    ColorSpace {
        range: if full { ColorRange::Full } else { ColorRange::Limited },
        matrix,
    }
}

#[cfg(test)]
mod tests {
    use super::super::nal::fixtures::*;
    use super::*;

    fn software(codec: VideoCodec) -> FfmpegDecoder {
        FfmpegDecoder::new(codec, false, None, cars_core::no_diag()).unwrap()
    }

    #[test]
    fn decodes_the_h264_fixture() {
        let mut decoder = software(VideoCodec::H264);
        decoder.configure(VideoCodec::H264, &avc_parameter_sets()).unwrap();
        let mut frames = Vec::new();
        for index in 0..3 {
            frames.extend(decoder.decode(&avc_frame(index)).unwrap());
        }
        assert_eq!(frames.len(), 3);
        for frame in frames {
            assert_eq!((frame.width, frame.height, frame.format), (320, 240, PixelFormat::I420));
            assert_eq!(
                frame.planes.iter().map(Vec::len).collect::<Vec<_>>(),
                vec![320 * 240, 160 * 120, 160 * 120]
            );
        }
    }

    #[test]
    fn frames_carry_the_color_their_stream_signals() {
        let mut decoder = software(VideoCodec::H264);
        let units = annex_b_units(&read("h264/carplay-home.h264"));
        decoder.configure(VideoCodec::H264, &units[..2].concat()).unwrap();
        let frames = decoder.decode(&units[2]).unwrap();
        assert_eq!(
            frames[0].color,
            ColorSpace {
                range: ColorRange::Full,
                matrix: ColorMatrix::Bt601,
            }
        );

        decoder.configure(VideoCodec::H264, &avc_parameter_sets()).unwrap();
        let frames = decoder.decode(&avc_frame(0)).unwrap();
        assert_eq!(frames[0].color, ColorSpace::BT709_LIMITED);
    }

    #[test]
    fn decodes_the_hevc_fixture_to_solid_red() {
        let mut decoder = software(VideoCodec::H265);
        decoder.configure(VideoCodec::H265, &hevc_parameter_sets()).unwrap();
        let mut frames = Vec::new();
        for index in 0..3 {
            frames.extend(decoder.decode(&hevc_frame(index)).unwrap());
        }
        assert_eq!(frames.len(), 3);
        for frame in frames {
            assert_eq!((frame.width, frame.height, frame.format), (320, 240, PixelFormat::I420));
            // The fixture is solid red in limited-range YUV420, not merely a valid frame size.
            assert!(frame.planes[0][0].abs_diff(81) <= 3, "y {}", frame.planes[0][0]);
            assert!(frame.planes[1][0].abs_diff(90) <= 3, "u {}", frame.planes[1][0]);
            assert!(frame.planes[2][0].abs_diff(240) <= 3, "v {}", frame.planes[2][0]);
        }
    }

    #[test]
    fn switches_between_codecs() {
        let mut decoder = software(VideoCodec::H265);
        for codec in [VideoCodec::H265, VideoCodec::H264, VideoCodec::H265] {
            let hevc = codec == VideoCodec::H265;
            decoder
                .configure(
                    codec,
                    &if hevc {
                        hevc_parameter_sets()
                    } else {
                        avc_parameter_sets()
                    },
                )
                .unwrap();
            for index in 0..3 {
                let frame = if hevc { hevc_frame(index) } else { avc_frame(index) };
                let frames = decoder.decode(&frame).unwrap();
                assert_eq!(frames.len(), 1, "{codec:?} frame {index}");
                assert_eq!((frames[0].width, frames[0].height), (320, 240));
            }
        }
    }

    #[test]
    fn hevc_is_advertised() {
        assert!(has_decoder(VideoCodec::H265));
        assert!(super::super::screens::supports_hevc());
    }
}
