// SPDX-License-Identifier: GPL-3.0-only

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ColorRange {
    #[default]
    Limited,
    Full,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ColorMatrix {
    Bt601,
    #[default]
    Bt709,
}

impl ColorMatrix {
    /// The matrix an ITU-T H.273 `matrix_coefficients` code names, or none for one this renderer cannot draw.
    pub fn from_h273(code: u8) -> Option<Self> {
        match code {
            1 => Some(Self::Bt709),
            4..=6 => Some(Self::Bt601),
            _ => None,
        }
    }

    fn kr_kb(self) -> (f32, f32) {
        match self {
            Self::Bt601 => (0.299, 0.114),
            Self::Bt709 => (0.2126, 0.0722),
        }
    }
}

/// How a picture's YCbCr samples map to R'G'B': limited-range BT.709 unless its stream says otherwise.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct ColorSpace {
    pub range: ColorRange,
    pub matrix: ColorMatrix,
}

impl ColorSpace {
    pub const BT709_LIMITED: Self = Self {
        range: ColorRange::Limited,
        matrix: ColorMatrix::Bt709,
    };

    /// Rows that take `(y, cb, cr, 1)`, each sample an 8-bit code divided by 255 as a unorm texture reads it, to
    /// non-linear R'G'B' in 0..1.
    pub fn yuv_to_rgb_rows(self) -> [[f32; 4]; 3] {
        let (kr, kb) = self.matrix.kr_kb();
        let kg = 1.0 - kr - kb;
        let (luma_scale, luma_offset, chroma_scale) = match self.range {
            ColorRange::Limited => (255.0 / 219.0, 16.0 / 255.0, 255.0 / 224.0),
            ColorRange::Full => (1.0, 0.0, 1.0),
        };
        let chroma_offset = 128.0 / 255.0;
        let cr_r = 2.0 * (1.0 - kr) * chroma_scale;
        let cb_g = -2.0 * kb * (1.0 - kb) / kg * chroma_scale;
        let cr_g = -2.0 * kr * (1.0 - kr) / kg * chroma_scale;
        let cb_b = 2.0 * (1.0 - kb) * chroma_scale;
        let row = |cb: f32, cr: f32| {
            [
                luma_scale,
                cb,
                cr,
                -luma_scale * luma_offset - (cb + cr) * chroma_offset,
            ]
        };
        [row(0.0, cr_r), row(cb_g, cr_g), row(cb_b, 0.0)]
    }

    pub fn to_rgb(self, y: u8, cb: u8, cr: u8) -> [f32; 3] {
        let sample = [f32::from(y) / 255.0, f32::from(cb) / 255.0, f32::from(cr) / 255.0, 1.0];
        self.yuv_to_rgb_rows()
            .map(|row| row.iter().zip(sample).map(|(k, s)| k * s).sum::<f32>().clamp(0.0, 1.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BT601_FULL: ColorSpace = ColorSpace {
        range: ColorRange::Full,
        matrix: ColorMatrix::Bt601,
    };
    const BT601_LIMITED: ColorSpace = ColorSpace {
        range: ColorRange::Limited,
        matrix: ColorMatrix::Bt601,
    };
    const BT709_FULL: ColorSpace = ColorSpace {
        range: ColorRange::Full,
        matrix: ColorMatrix::Bt709,
    };

    fn bytes(rgb: [f32; 3]) -> [u8; 3] {
        rgb.map(|c| (c * 255.0).round() as u8)
    }

    #[test]
    fn the_default_is_limited_range_bt709() {
        assert_eq!(ColorSpace::default(), ColorSpace::BT709_LIMITED);
    }

    #[test]
    fn black_and_white_land_on_the_ends_of_each_range() {
        for space in [ColorSpace::BT709_LIMITED, BT601_LIMITED] {
            assert_eq!(bytes(space.to_rgb(16, 128, 128)), [0, 0, 0], "{space:?}");
            assert_eq!(bytes(space.to_rgb(235, 128, 128)), [255, 255, 255], "{space:?}");
        }
        for space in [BT709_FULL, BT601_FULL] {
            assert_eq!(bytes(space.to_rgb(0, 128, 128)), [0, 0, 0], "{space:?}");
            assert_eq!(bytes(space.to_rgb(255, 128, 128)), [255, 255, 255], "{space:?}");
            assert_eq!(bytes(space.to_rgb(128, 128, 128)), [128, 128, 128], "{space:?}");
        }
    }

    #[test]
    fn full_range_white_read_as_limited_range_clips_and_black_lifts() {
        assert_eq!(bytes(ColorSpace::BT709_LIMITED.to_rgb(255, 128, 128)), [255, 255, 255]);
        assert_eq!(bytes(ColorSpace::BT709_LIMITED.to_rgb(30, 128, 128)), [16, 16, 16]);
        assert_eq!(bytes(BT601_FULL.to_rgb(30, 128, 128)), [30, 30, 30]);
    }

    #[test]
    fn primaries_round_trip_through_their_reference_codes() {
        let cases = [
            (BT601_FULL, (76, 85, 255), [255, 0, 0]),
            (BT601_FULL, (150, 44, 21), [0, 255, 0]),
            (BT601_FULL, (29, 255, 107), [0, 0, 255]),
            (BT601_LIMITED, (81, 90, 240), [255, 0, 0]),
            (BT601_LIMITED, (145, 54, 34), [0, 255, 0]),
            (BT601_LIMITED, (41, 240, 110), [0, 0, 255]),
            (ColorSpace::BT709_LIMITED, (63, 102, 240), [255, 0, 0]),
            (ColorSpace::BT709_LIMITED, (173, 42, 26), [0, 255, 0]),
            (ColorSpace::BT709_LIMITED, (32, 240, 118), [0, 0, 255]),
            (BT709_FULL, (54, 99, 255), [255, 0, 0]),
            (BT709_FULL, (182, 30, 12), [0, 255, 0]),
            (BT709_FULL, (18, 255, 116), [0, 0, 255]),
        ];
        for (space, (y, cb, cr), expected) in cases {
            let rgb = bytes(space.to_rgb(y, cb, cr));
            for (got, want) in rgb.iter().zip(expected) {
                assert!(
                    got.abs_diff(want) <= 3,
                    "{space:?} ({y}, {cb}, {cr}) -> {rgb:?}, want {expected:?}"
                );
            }
        }
    }

    #[test]
    fn mid_grey_chroma_is_neutral_in_every_space() {
        for space in [ColorSpace::BT709_LIMITED, BT601_LIMITED, BT709_FULL, BT601_FULL] {
            let [r, g, b] = space.to_rgb(120, 128, 128);
            assert!((r - g).abs() < 1e-5 && (g - b).abs() < 1e-5, "{space:?}");
        }
    }

    #[test]
    fn matrices_follow_h273() {
        assert_eq!(ColorMatrix::from_h273(1), Some(ColorMatrix::Bt709));
        assert_eq!(ColorMatrix::from_h273(5), Some(ColorMatrix::Bt601));
        assert_eq!(ColorMatrix::from_h273(6), Some(ColorMatrix::Bt601));
        assert_eq!(ColorMatrix::from_h273(2), None);
        assert_eq!(ColorMatrix::from_h273(9), None);
    }
}
