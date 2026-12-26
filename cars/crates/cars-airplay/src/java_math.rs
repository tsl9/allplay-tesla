// SPDX-License-Identifier: GPL-3.0-only

/// `java.lang.Math.round(double)`: rounds half up, saturates at the `i64` range, maps NaN to 0.
pub(crate) fn java_round(value: f64) -> i64 {
    let floor = value.floor();
    if value - floor >= 0.5 {
        (floor + 1.0) as i64
    } else {
        floor as i64
    }
}

/// `Math.round(value).toInt()`: the `Long` result is truncated to its low 32 bits.
pub(crate) fn java_round_to_int(value: f64) -> i32 {
    java_round(value) as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rounds_half_up() {
        assert_eq!(java_round(2.5), 3);
        assert_eq!(java_round(-2.5), -2);
        assert_eq!(java_round(61_500.0), 61_500);
        assert_eq!(java_round(0.499_999_999_999_999_94), 0);
    }

    #[test]
    fn saturates_and_maps_nan_to_zero() {
        assert_eq!(java_round(f64::NAN), 0);
        assert_eq!(java_round(f64::INFINITY), i64::MAX);
        assert_eq!(java_round(f64::NEG_INFINITY), i64::MIN);
        assert_eq!(java_round(1e300), i64::MAX);
        assert_eq!(java_round(-1e300), i64::MIN);
    }

    #[test]
    fn to_int_truncates_the_long_result() {
        assert_eq!(java_round_to_int(1.5), 2);
        assert_eq!(java_round_to_int(4_294_967_296.0 + 7.0), 7);
    }
}
