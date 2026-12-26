// SPDX-License-Identifier: GPL-3.0-only
// Original to cars; no DiPlay or ChairPlay source.

use std::path::Path;

use ab_glyph::{Font, FontVec, PxScale, PxScaleFont, ScaleFont, point};
use cars_media::{ColorSpace, PixelFormat, VideoFrame};

/// The renderer's placeholder grey, so a notice sits on the same ground as the empty window.
const BACKGROUND: [u8; 3] = [43, 43, 46];
const INK: [u8; 3] = [232, 232, 237];
const LINE_SPACING: f32 = 1.3;
const LARGEST_PX: f32 = 72.0;
const SMALLEST_PX: f32 = 10.0;

#[cfg(target_os = "macos")]
const FONT_FILES: &[&str] = &[
    "/System/Library/Fonts/SFNS.ttf",
    "/System/Library/Fonts/Helvetica.ttc",
    "/System/Library/Fonts/Supplemental/Arial.ttf",
];
#[cfg(windows)]
const FONT_FILES: &[&str] = &[r"C:\Windows\Fonts\segoeui.ttf", r"C:\Windows\Fonts\arial.ttf"];
#[cfg(not(any(target_os = "macos", windows)))]
const FONT_FILES: &[&str] = &[
    "/usr/share/fonts/TTF/DejaVuSans.ttf",
    "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
    "/usr/share/fonts/dejavu/DejaVuSans.ttf",
    "/usr/share/fonts/noto/NotoSans-Regular.ttf",
    "/usr/share/fonts/truetype/noto/NotoSans-Regular.ttf",
    "/usr/share/fonts/google-noto/NotoSans-Regular.ttf",
];

/// Text drawn into the window while there is no picture, such as why the last bring-up failed.
pub struct NoticeFont {
    font: FontVec,
}

impl NoticeFont {
    /// One of the system's sans-serif fonts; None when none of the usual files can be read.
    pub fn system() -> Option<Self> {
        let font = system_font_files().iter().find_map(|path| read_font(path));
        if font.is_none() {
            tracing::debug!("no font for the window's notices; they show only in the title");
        }
        font
    }

    pub fn from_bytes(bytes: Vec<u8>) -> Option<Self> {
        FontVec::try_from_vec_and_index(bytes, 0).ok().map(|font| Self { font })
    }

    /// `text` centred on the placeholder grey in a `width` by `height` picture, wrapped to its width and made smaller
    /// until it fits.
    pub fn render(&self, text: &str, (width, height): (u32, u32)) -> VideoFrame {
        let (w, h) = (width.max(1) as usize, height.max(1) as usize);
        let mut rgba = BACKGROUND
            .into_iter()
            .chain([255])
            .cycle()
            .take(w * h * 4)
            .collect::<Vec<u8>>();
        let max_width = width as f32 * 0.84;
        let max_height = height as f32 * 0.84;
        let mut px = (height as f32 / 16.0).clamp(SMALLEST_PX, LARGEST_PX);
        let lines = loop {
            let scaled = self.font.as_scaled(PxScale::from(px));
            let lines = wrap(text, max_width, |line| line_width(&scaled, line));
            let block = lines.len() as f32 * px * LINE_SPACING;
            if block <= max_height || px <= SMALLEST_PX {
                break lines;
            }
            px = (px * 0.9).max(SMALLEST_PX);
        };
        let scaled = self.font.as_scaled(PxScale::from(px));
        let line_height = px * LINE_SPACING;
        let top = (height as f32 - lines.len() as f32 * line_height) / 2.0;
        for (index, line) in lines.iter().enumerate() {
            let left = (width as f32 - line_width(&scaled, line)) / 2.0;
            let baseline = top + index as f32 * line_height + (line_height + scaled.ascent() + scaled.descent()) / 2.0;
            self.draw_line(&scaled, line, point(left, baseline), &mut rgba, (w, h));
        }
        VideoFrame {
            width: w as u32,
            height: h as u32,
            format: PixelFormat::Rgba,
            planes: vec![rgba],
            strides: vec![w * 4],
            sender_nanos: 0,
            color: ColorSpace::default(),
        }
    }

    fn draw_line(
        &self,
        scaled: &PxScaleFont<&FontVec>,
        line: &str,
        origin: ab_glyph::Point,
        rgba: &mut [u8],
        (w, h): (usize, usize),
    ) {
        let mut x = origin.x;
        let mut previous = None;
        for c in line.chars() {
            let id = scaled.glyph_id(c);
            if let Some(previous) = previous {
                x += scaled.kern(previous, id);
            }
            let glyph = id.with_scale_and_position(scaled.scale(), point(x, origin.y));
            x += scaled.h_advance(id);
            previous = Some(id);
            let Some(outline) = self.font.outline_glyph(glyph) else {
                continue;
            };
            let bounds = outline.px_bounds();
            outline.draw(|gx, gy, coverage| {
                let px = bounds.min.x as i64 + i64::from(gx);
                let py = bounds.min.y as i64 + i64::from(gy);
                if px < 0 || py < 0 || px as usize >= w || py as usize >= h {
                    return;
                }
                let at = (py as usize * w + px as usize) * 4;
                let coverage = coverage.clamp(0.0, 1.0);
                for (channel, ink) in rgba[at..at + 3].iter_mut().zip(INK) {
                    let blended = f32::from(*channel) + (f32::from(ink) - f32::from(*channel)) * coverage;
                    *channel = blended.round() as u8;
                }
            });
        }
    }
}

fn system_font_files() -> Vec<String> {
    let mut files = Vec::new();
    #[cfg(not(any(target_os = "macos", windows)))]
    if let Ok(output) = std::process::Command::new("fc-match")
        .args(["--format=%{file}", "sans-serif"])
        .output()
        && output.status.success()
    {
        files.push(String::from_utf8_lossy(&output.stdout).into_owned());
    }
    files.extend(FONT_FILES.iter().map(|file| (*file).to_owned()));
    files
}

fn read_font(path: &str) -> Option<NoticeFont> {
    let path = Path::new(path);
    let bytes = std::fs::read(path).ok()?;
    let font = NoticeFont::from_bytes(bytes);
    if font.is_none() {
        tracing::debug!("{} is not a font the window can draw with", path.display());
    }
    font
}

fn line_width(scaled: &PxScaleFont<&FontVec>, line: &str) -> f32 {
    let mut width = 0.0;
    let mut previous = None;
    for c in line.chars() {
        let id = scaled.glyph_id(c);
        if let Some(previous) = previous {
            width += scaled.kern(previous, id);
        }
        width += scaled.h_advance(id);
        previous = Some(id);
    }
    width
}

/// `text`'s lines, each broken at spaces into lines at most `max_width` wide; a word wider than that gets a line of
/// its own.
fn wrap(text: &str, max_width: f32, width: impl Fn(&str) -> f32) -> Vec<String> {
    let mut lines = Vec::new();
    for paragraph in text.lines() {
        let mut line = String::new();
        for word in paragraph.split_whitespace() {
            if line.is_empty() {
                line.push_str(word);
                continue;
            }
            let longer = format!("{line} {word}");
            if width(&longer) <= max_width {
                line = longer;
            } else {
                lines.push(std::mem::replace(&mut line, word.to_owned()));
            }
        }
        lines.push(line);
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pixels(rgba: &[u8]) -> impl Iterator<Item = &[u8; 4]> {
        rgba.as_chunks::<4>().0.iter()
    }

    #[test]
    fn lines_break_at_spaces_to_fit_and_keep_their_own_breaks() {
        let chars = |line: &str| line.chars().count() as f32;
        assert_eq!(
            wrap("Failed: none of the paired phones answered\nAgain in 5 s", 16.0, chars),
            ["Failed: none of", "the paired", "phones answered", "Again in 5 s"]
        );
        assert_eq!(wrap("AA:BB:CC:DD:EE:01,", 4.0, chars), ["AA:BB:CC:DD:EE:01,"]);
        assert_eq!(wrap("a\n\nb", 4.0, chars), ["a", "", "b"]);
    }

    #[test]
    fn a_notice_is_light_text_on_the_placeholder_grey() {
        let Some(font) = NoticeFont::system() else {
            eprintln!("no system font: skipped");
            return;
        };
        let frame = font.render("Failed: no paired phone (again in 5 s)", (640, 360));
        assert_eq!((frame.width, frame.height, frame.format), (640, 360, PixelFormat::Rgba));
        assert_eq!(frame.planes[0].len(), 640 * 360 * 4);
        assert_eq!(&frame.planes[0][..4], &[43, 43, 46, 255]);
        let inked = pixels(&frame.planes[0]).filter(|pixel| pixel[0] > 200).count();
        assert!(inked > 200, "{inked} inked pixels");
        let middle_row = &frame.planes[0][180 * 640 * 4..181 * 640 * 4];
        assert!(pixels(middle_row).any(|pixel| pixel[0] > 120));
    }

    #[test]
    fn a_long_notice_shrinks_to_fit_the_picture() {
        let Some(font) = NoticeFont::system() else {
            eprintln!("no system font: skipped");
            return;
        };
        let text = "word ".repeat(120);
        let frame = font.render(&text, (640, 360));
        let rows_inked = frame.planes[0]
            .chunks(640 * 4)
            .map(|row| pixels(row).any(|pixel| pixel[0] > 120))
            .collect::<Vec<_>>();
        assert!(!rows_inked[0] && !rows_inked[359]);
        assert!(rows_inked.iter().any(|inked| *inked));
    }
}
