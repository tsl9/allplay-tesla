// SPDX-License-Identifier: GPL-3.0-only
// Derived from ChairPlay (io/github/numberonebot/chairplay/media/Screenshot.kt).

use std::fs::File;
use std::io::BufWriter;
use std::path::{Path, PathBuf};

use anyhow::Context;
use cars_media::{PixelFormat, VideoFrame};

use crate::window::renderer::plane_specs;

pub(crate) const SCREENSHOT_DIR: &str = "screenshots";

/// screenshots/carplay-<yyyy-MM-dd-HHmmss>.png in the config folder, the time in UTC as the log files name it.
pub(crate) fn screenshot_file(config_dir: &Path, unix_seconds: u64) -> PathBuf {
    config_dir
        .join(SCREENSHOT_DIR)
        .join(format!("carplay-{}.png", crate::logging::file_time(unix_seconds)))
}

/// `frame` as 8-bit R'G'B' rows, converted as the window's shader draws it.
pub(crate) fn rgb(frame: &VideoFrame) -> anyhow::Result<Vec<u8>> {
    plane_specs(frame)?;
    let (width, height) = (frame.width as usize, frame.height as usize);
    let rows = frame.color.yuv_to_rgb_rows();
    let yuv = |y: u8, cb: u8, cr: u8| {
        let sample = [f32::from(y) / 255.0, f32::from(cb) / 255.0, f32::from(cr) / 255.0, 1.0];
        rows.map(|row| {
            let value: f32 = row.iter().zip(sample).map(|(k, s)| k * s).sum();
            (value.clamp(0.0, 1.0) * 255.0).round() as u8
        })
    };
    let planes = &frame.planes;
    let strides = &frame.strides;
    let mut out = Vec::with_capacity(width * height * 3);
    for y in 0..height {
        for x in 0..width {
            let luma = || planes[0][y * strides[0] + x];
            let pixel = match frame.format {
                PixelFormat::Rgba => {
                    let at = y * strides[0] + x * 4;
                    [planes[0][at], planes[0][at + 1], planes[0][at + 2]]
                }
                PixelFormat::I420 => yuv(
                    luma(),
                    planes[1][y / 2 * strides[1] + x / 2],
                    planes[2][y / 2 * strides[2] + x / 2],
                ),
                PixelFormat::Nv12 => {
                    let at = y / 2 * strides[1] + x / 2 * 2;
                    yuv(luma(), planes[1][at], planes[1][at + 1])
                }
            };
            out.extend_from_slice(&pixel);
        }
    }
    Ok(out)
}

/// Writes `frame` to `file` as an RGB PNG, making its folder first.
pub(crate) fn save(frame: &VideoFrame, file: &Path) -> anyhow::Result<()> {
    let pixels = rgb(frame)?;
    if let Some(dir) = file.parent() {
        crate::stores::create_private_dir(dir).with_context(|| format!("{} could not be created", dir.display()))?;
    }
    let out = File::create(file).with_context(|| format!("{} could not be created", file.display()))?;
    let mut encoder = png::Encoder::new(BufWriter::new(out), frame.width, frame.height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header()?;
    writer.write_image_data(&pixels)?;
    writer.finish()?;
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use cars_media::ColorSpace;

    use super::*;
    use crate::stores::tests::TempDir;

    pub(crate) fn i420(width: u32, height: u32, y: u8, cb: u8, cr: u8) -> VideoFrame {
        let (w, h) = (width as usize, height as usize);
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
        VideoFrame {
            width,
            height,
            format: PixelFormat::I420,
            planes: vec![vec![y; w * h], vec![cb; cw * ch], vec![cr; cw * ch]],
            strides: vec![w, cw, cw],
            sender_nanos: 0,
            color: ColorSpace::BT709_LIMITED,
        }
    }

    pub(crate) fn decode(file: &Path) -> (u32, u32, Vec<u8>) {
        let decoder = png::Decoder::new(std::io::BufReader::new(File::open(file).unwrap()));
        let mut reader = decoder.read_info().unwrap();
        let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut pixels).unwrap();
        assert_eq!(info.color_type, png::ColorType::Rgb);
        pixels.truncate(info.buffer_size());
        (info.width, info.height, pixels)
    }

    #[test]
    fn the_file_is_named_after_the_utc_time_in_the_screenshots_folder() {
        assert_eq!(
            screenshot_file(Path::new("/cfg"), 1_765_000_000),
            Path::new("/cfg/screenshots/carplay-2025-12-06-054640.png")
        );
    }

    #[test]
    fn limited_range_white_black_and_red_convert_as_the_shader_draws_them() {
        assert_eq!(rgb(&i420(2, 2, 235, 128, 128)).unwrap(), [255; 12]);
        assert_eq!(rgb(&i420(2, 2, 16, 128, 128)).unwrap(), [0; 12]);
        let red = rgb(&i420(1, 1, 63, 102, 240)).unwrap();
        assert!(red[0] > 250 && red[1] < 5 && red[2] < 5, "{red:?}");
    }

    #[test]
    fn nv12_and_rgba_frames_read_their_own_layouts_with_padded_strides() {
        let nv12 = VideoFrame {
            width: 2,
            height: 2,
            format: PixelFormat::Nv12,
            planes: vec![vec![235, 235, 0, 16, 16, 0], vec![128, 128, 9]],
            strides: vec![3, 3],
            sender_nanos: 0,
            color: ColorSpace::BT709_LIMITED,
        };
        assert_eq!(rgb(&nv12).unwrap(), [255, 255, 255, 255, 255, 255, 0, 0, 0, 0, 0, 0]);
        let rgba = VideoFrame {
            width: 1,
            height: 2,
            format: PixelFormat::Rgba,
            planes: vec![vec![1, 2, 3, 255, 0, 0, 0, 0, 4, 5, 6, 255]],
            strides: vec![8],
            sender_nanos: 0,
            color: ColorSpace::BT709_LIMITED,
        };
        assert_eq!(rgb(&rgba).unwrap(), [1, 2, 3, 4, 5, 6]);
    }

    #[test]
    fn a_short_plane_is_an_error_not_a_panic() {
        let mut frame = i420(4, 4, 16, 128, 128);
        frame.planes[0].truncate(10);
        assert!(rgb(&frame).is_err());
    }

    #[test]
    fn save_writes_a_png_of_the_picture_in_a_new_folder() {
        let dir = TempDir::new();
        let file = dir.path().join(SCREENSHOT_DIR).join("shot.png");
        save(&i420(3, 2, 235, 128, 128), &file).unwrap();
        assert_eq!(decode(&file), (3, 2, vec![255; 18]));
    }
}
