//! The colour trace's integer view of a track's Colour element.
use crate::{Error, Result, colour::Colour};

/// Bounded nonnegative rational for the reference's numeric view.
/// Continued fractions operate on the exact IEEE binary value. Source floats are
/// never replaced by this comparison-only representation.
fn bounded_rational(value: f64) -> Result<[i64; 2]> {
    const MAX: u128 = i32::MAX as u128;
    if !value.is_finite() || value < 0. || value > MAX as f64 {
        return Err(Error::Overflow);
    }
    let half_minimum = 0.5 / MAX as f64;
    if value < half_minimum {
        return Ok([0, 1]);
    }
    // The reference's public view rounds the representable half-minimum boundary
    // toward 1/MAX. Keep this exact comparison separate from source storage.
    #[expect(
        clippy::float_cmp,
        reason = "an exact boundary value, not a tolerance test"
    )]
    if value == half_minimum {
        return Ok([1, MAX as i64]);
    }
    let bits = value.to_bits();
    let significand = u128::from((bits & ((1_u64 << 52) - 1)) | (1_u64 << 52));
    let exponent = ((bits >> 52) & 0x7ff) as i32 - 1023 - 52;
    let (mut n, mut d) = if exponent >= 0 {
        (
            significand
                .checked_shl(exponent as u32)
                .ok_or(Error::Overflow)?,
            1,
        )
    } else {
        (
            significand,
            1_u128
                .checked_shl((-exponent) as u32)
                .ok_or(Error::Overflow)?,
        )
    };
    let original = (n, d);
    // Convergents above MAX end the expansion, so they are kept in saturating
    // 64-bit arithmetic: saturation only lowers values already above MAX.
    const LIMIT: u64 = MAX as u64;
    let (mut p0, mut q0, mut p1, mut q1) = (0_u64, 1_u64, 1_u64, 0_u64);
    loop {
        let (a, remainder) = div_rem(n, d);
        let a = u64::try_from(a).unwrap_or(u64::MAX);
        let p2 = a.saturating_mul(p1).saturating_add(p0);
        let q2 = a.saturating_mul(q1).saturating_add(q0);
        if p2 > LIMIT || q2 > LIMIT {
            let pn = (LIMIT - p0).checked_div(p1).unwrap_or(LIMIT);
            let qn = (LIMIT - q0).checked_div(q1).unwrap_or(LIMIT);
            let k = pn.min(qn);
            let (p, q) = (p0 + k * p1, q0 + k * q1);
            let error =
                |p: u64, q: u64| (original.0 * u128::from(q)).abs_diff(original.1 * u128::from(p));
            return if q1 != 0 && error(p1, q1) * u128::from(q) <= error(p, q) * u128::from(q1) {
                Ok([p1 as i64, q1 as i64])
            } else {
                Ok([p as i64, q as i64])
            };
        }
        if remainder == 0 {
            return Ok([p2 as i64, q2 as i64]);
        }
        (p0, q0, p1, q1) = (p1, q1, p2, q2);
        (n, d) = (d, remainder);
    }
}

/// `n / d` and `n % d`, in 64-bit arithmetic once both fit. Only a value below
/// 2⁻¹¹ has a denominator wider than 64 bits, and after its first two terms every
/// remainder is below its 53-bit significand.
fn div_rem(n: u128, d: u128) -> (u128, u128) {
    match (u64::try_from(n), u64::try_from(d)) {
        (Ok(n), Ok(d)) => (u128::from(n / d), u128::from(n % d)),
        _ => (n / d, n % d),
    }
}

impl Colour {
    /// The colour fields as the colour trace records them: FFmpeg's stream colour
    /// properties, content light level and mastering display metadata, encoded as
    /// 32 integers with signed 32-bit rationals.
    ///
    /// It omits unavailable bit depth, incomplete or zero primaries and incomplete
    /// light levels as FFmpeg's public API does. Use the source fields above for
    /// complete facts; this view does not delete or mutate them.
    pub fn trace_fields(&self) -> Result<[i64; 32]> {
        let mut out = [0; 32];
        let code = |v| i32::try_from(v).map(i64::from).map_err(|_| Error::Overflow);
        out[0] = code(self.matrix_coefficients)?;
        out[1] = if self.range <= 2 {
            self.range as i64
        } else {
            0
        };
        out[2] = code(self.transfer_characteristics)?;
        out[3] = code(self.primaries)?;
        out[5] = match self.chroma_siting {
            [1, 1] => 3,
            [1, 2] => 1,
            [2, 1] => 4,
            [2, 2] => 2,
            _ => 0,
        };
        if let (Some(cll), Some(fall)) = (self.max_cll, self.max_fall)
            && cll > 0
            && fall > 0
        {
            out[6] = 1;
            out[7] = i64::from(u32::try_from(cll).map_err(|_| Error::Overflow)?);
            out[8] = i64::from(u32::try_from(fall).map_err(|_| Error::Overflow)?);
        }
        if let Some(m) = self.mastering {
            let primaries = m.chromaticity.iter().all(|v| v.is_some_and(|v| v > 0.));
            let luminance = m.luminance_max.filter(|v| *v > 0.).zip(m.luminance_min);
            out[9] = i64::from(primaries || luminance.is_some());
            out[10] = i64::from(primaries);
            out[11] = i64::from(luminance.is_some());
            if primaries {
                for (i, value) in m.chromaticity.into_iter().flatten().enumerate() {
                    out[12 + 2 * i..14 + 2 * i].copy_from_slice(&bounded_rational(value)?);
                }
            }
            if let Some((maximum, minimum)) = luminance {
                out[28..30].copy_from_slice(&bounded_rational(minimum)?);
                out[30..32].copy_from_slice(&bounded_rational(maximum)?);
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_binary_rationals_and_bounded_approximation() {
        for (x, expected) in [
            (0., [0, 1]),
            (0.68, [17, 25]),
            (0.3127, [3127, 10000]),
            (f64::from(0.68_f32), [11408507, 16777216]),
            (1000., [1000, 1]),
            (f64::MIN_POSITIVE, [0, 1]),
        ] {
            assert_eq!(bounded_rational(x).unwrap(), expected);
        }
        let half = 0.5 / i32::MAX as f64;
        assert_eq!(bounded_rational(half).unwrap(), [1, i64::from(i32::MAX)]);
        assert_eq!(
            bounded_rational(f64::from_bits(half.to_bits() - 1)).unwrap(),
            [0, 1]
        );
        assert_eq!(
            bounded_rational(f64::from_bits(half.to_bits() + 1)).unwrap(),
            [1, i64::from(i32::MAX)]
        );
        for x in [f64::NAN, f64::INFINITY, -1., f64::MAX] {
            assert!(bounded_rational(x).is_err());
        }
    }

    /// The same bounded continued fraction of a positive normal value, in 128-bit
    /// arithmetic throughout.
    fn wide_bounded_rational(value: f64) -> [i64; 2] {
        const MAX: u128 = i32::MAX as u128;
        let bits = value.to_bits();
        let significand = u128::from((bits & ((1_u64 << 52) - 1)) | (1_u64 << 52));
        let shift = 1023 + 52 - ((bits >> 52) & 0x7ff) as u32;
        let (mut n, mut d) = (significand, 1_u128 << shift);
        let original = (n, d);
        let (mut p0, mut q0, mut p1, mut q1) = (0_u128, 1_u128, 1_u128, 0_u128);
        loop {
            let a = n / d;
            let (p2, q2) = (p0 + a * p1, q0 + a * q1);
            if p2 > MAX || q2 > MAX {
                let k = ((MAX - p0).checked_div(p1).unwrap_or(MAX))
                    .min((MAX - q0).checked_div(q1).unwrap_or(MAX));
                let (p, q) = (p0 + k * p1, q0 + k * q1);
                let error = |p: u128, q: u128| (original.0 * q).abs_diff(original.1 * p);
                let first = q1 != 0 && error(p1, q1) * q <= error(p, q) * q1;
                return if first { [p1, q1] } else { [p, q] }.map(|v| v as i64);
            }
            if n % d == 0 {
                return [p2 as i64, q2 as i64];
            }
            (p0, q0, p1, q1) = (p1, q1, p2, q2);
            (n, d) = (d, n % d);
        }
    }

    #[test]
    fn narrow_arithmetic_matches_the_wide_expansion() {
        let low = (0.5 / i32::MAX as f64).to_bits() + 1;
        let high = (i32::MAX as f64).to_bits();
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut values: Vec<f64> = (0..200_000)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                f64::from_bits(low + state % (high - low))
            })
            .collect();
        values.extend((1..=2000).map(|k| f64::from(k) / 2000.));
        values.extend((1..=1000).map(|k| f64::from(k as f32 / 1000.)));
        for x in values {
            assert_eq!(
                bounded_rational(x).unwrap(),
                wide_bounded_rational(x),
                "{x:e}"
            );
        }
    }

    #[test]
    fn bounded_rational_checks_each_finite_exponent() {
        let half = 0.5 / i32::MAX as f64;
        let max = i32::MAX as f64;
        for bits in (0..2047_u64).map(|exponent| (exponent << 52) | 0x1234_5678_9abc) {
            let x = f64::from_bits(bits);
            let result = bounded_rational(x);
            if x < half {
                assert_eq!(result, Ok([0, 1]));
            } else if x <= max {
                let [p, q] = result.unwrap();
                assert!((1..=i64::from(i32::MAX)).contains(&p));
                assert!((1..=i64::from(i32::MAX)).contains(&q));
            } else {
                assert_eq!(result, Err(Error::Overflow));
            }
        }
        for bits in [1, (1_u64 << 52) - 1, 1_u64 << 52] {
            assert_eq!(bounded_rational(f64::from_bits(bits)), Ok([0, 1]));
        }
        assert_eq!(
            bounded_rational(f64::from_bits(0x3fefffffffffffff)),
            Ok([1, 1])
        );
        assert_eq!(bounded_rational(max), Ok([i64::from(i32::MAX), 1]));
    }
}
