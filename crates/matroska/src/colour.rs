//! Matroska Colour and static HDR source facts (RFC 9559 §5.1.4.1.28).
//! No decoder, display policy or native library belongs in this module.
#[cfg(feature = "reference-trace")]
use crate::{Error, Result};

pub(crate) mod parse;

pub(crate) use crate::ids::COLOUR;

/// All ten source floats as written, without rational quantization or filling absent
/// fields. Values outside the schema's ranges (chromaticity 0 to 1, luminance at least
/// 0) are reported, not refused.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct MasteringMetadata {
    /// CIE xy coordinates in R, G, B, white-point order.
    pub chromaticity: [Option<f64>; 8],
    /// LuminanceMax: peak mastering display luminance in cd/m².
    pub luminance_max: Option<f64>,
    /// LuminanceMin: minimum mastering display luminance in cd/m².
    pub luminance_min: Option<f64>,
}

/// Numeric colour identifiers stay numeric, including future registry values.
/// Defaults apply only to elements for which the Matroska schema defines them.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Colour {
    /// MatrixCoefficients code point (ITU-T H.273); 2 (unspecified) when absent or empty.
    pub matrix_coefficients: u64,
    /// BitsPerChannel per colour component; 0 (unspecified) when absent.
    pub bits_per_channel: u64,
    /// ChromaSubsamplingHorz and ChromaSubsamplingVert: pixels removed from Cr and Cb
    /// per pixel kept, in horizontal, vertical order; `None` when absent.
    pub chroma_subsampling: [Option<u64>; 2],
    /// CbSubsamplingHorz and CbSubsamplingVert: pixels removed from Cb on top of the
    /// chroma subsampling, in horizontal, vertical order; `None` when absent.
    pub cb_subsampling: [Option<u64>; 2],
    /// ChromaSitingHorz and ChromaSitingVert in horizontal, vertical order: 0
    /// unspecified (the default), 1 collocated, 2 half.
    pub chroma_siting: [u64; 2],
    /// Range: 0 unspecified (the default), 1 broadcast, 2 full, 3 defined by the
    /// matrix and transfer characteristics.
    pub range: u64,
    /// TransferCharacteristics code point (ITU-T H.273); 2 (unspecified) when absent or empty.
    pub transfer_characteristics: u64,
    /// Primaries code point (ITU-T H.273); 2 (unspecified) when absent or empty.
    pub primaries: u64,
    /// MaxCLL: maximum content light level in cd/m², `None` when absent.
    pub max_cll: Option<u64>,
    /// MaxFALL: maximum frame-average light level in cd/m², `None` when absent.
    pub max_fall: Option<u64>,
    /// The MasteringMetadata child, `None` when absent.
    pub mastering: Option<MasteringMetadata>,
}

impl Default for Colour {
    fn default() -> Self {
        Self {
            matrix_coefficients: 2,
            bits_per_channel: 0,
            chroma_subsampling: [None; 2],
            cb_subsampling: [None; 2],
            chroma_siting: [0; 2],
            range: 0,
            transfer_characteristics: 2,
            primaries: 2,
            max_cll: None,
            max_fall: None,
            mastering: None,
        }
    }
}

/// Bounded nonnegative rational for the reference's numeric view.
/// Continued fractions operate on the exact IEEE binary value. Source floats are
/// never replaced by this comparison-only representation.
#[cfg(feature = "reference-trace")]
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
#[cfg(feature = "reference-trace")]
fn div_rem(n: u128, d: u128) -> (u128, u128) {
    match (u64::try_from(n), u64::try_from(d)) {
        (Ok(n), Ok(d)) => (u128::from(n / d), u128::from(n % d)),
        _ => (n / d, n % d),
    }
}

#[cfg(feature = "reference-trace")]
impl Colour {
    /// The colour fields as the colour trace records them: FFmpeg's stream colour
    /// properties, content light level and mastering display metadata, encoded as
    /// 32 integers with signed 32-bit rationals. Comparison-only; see
    /// [`reference_trace`](crate::reference_trace).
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
            let luminance = m.luminance_max.is_some_and(|v| v > 0.) && m.luminance_min.is_some();
            out[9] = i64::from(primaries || luminance);
            out[10] = i64::from(primaries);
            out[11] = i64::from(luminance);
            if primaries {
                for (i, value) in m.chromaticity.into_iter().enumerate() {
                    out[12 + 2 * i..14 + 2 * i].copy_from_slice(&bounded_rational(
                        value.ok_or(Error::Invalid("missing primary"))?,
                    )?);
                }
            }
            if luminance {
                out[28..30].copy_from_slice(&bounded_rational(
                    m.luminance_min
                        .ok_or(Error::Invalid("missing minimum luminance"))?,
                )?);
                out[30..32].copy_from_slice(&bounded_rational(
                    m.luminance_max
                        .ok_or(Error::Invalid("missing maximum luminance"))?,
                )?);
            }
        }
        Ok(out)
    }
}

#[cfg(all(test, feature = "reference-trace"))]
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
}

#[cfg(test)]
mod source_tests {
    use super::*;
    use crate::Result;
    use crate::ebml_kit::element as e;
    use crate::step::ParseStep;
    use std::sync::atomic::AtomicBool;
    use triergon_core::WorkBudget;
    /// Run the typed Colour job over one Colour element payload.
    fn parse(data: &[u8]) -> Result<Colour> {
        let pool = triergon_core::Budget::new(1 << 20)?;
        let source = crate::storage::SharedBytes::try_from_vec(&pool, data.to_vec())?;
        let mut job = parse::ColourJob::new(source, 0..data.len());
        loop {
            match job.step(&mut WorkBudget::new(u64::MAX), &AtomicBool::new(false))? {
                ParseStep::Event(colour) => return Ok(colour),
                ParseStep::Yield => continue,
                other => panic!("unexpected colour step {other:?}"),
            }
        }
    }
    #[test]
    fn defaults_zero_widths_future_values_and_source_precision() {
        let data = [
            e(0x55b1, &[]),
            e(0x55ba, &[]),
            e(0x55bb, &[]),
            e(0x55b2, &[12]),
            e(0x55b3, &[1]),
            e(0x55bc, &[0]),
            e(
                0x55d0,
                &[e(0x55d1, &0.68_f32.to_be_bytes()), e(0x55da, &[])].concat(),
            ),
        ]
        .concat();
        let c = parse(&data).unwrap();
        assert_eq!(c.matrix_coefficients, 2);
        assert_eq!(c.transfer_characteristics, 2);
        assert_eq!(c.primaries, 2);
        assert_eq!(c.bits_per_channel, 12);
        assert_eq!(c.chroma_subsampling, [Some(1), None]);
        assert_eq!(c.max_cll, Some(0));
        assert_eq!(c.max_fall, None);
        let m = c.mastering.unwrap();
        assert_eq!(m.chromaticity[0], Some(f64::from(0.68_f32)));
        assert_ne!(m.chromaticity[0], Some(0.68));
        assert_eq!(m.luminance_min, Some(0.));
        assert_eq!(m.luminance_max, None);
        let c = parse(&e(0x55bb, &u64::MAX.to_be_bytes())).unwrap();
        assert_eq!(c.primaries, u64::MAX);
        #[cfg(feature = "reference-trace")]
        assert!(c.trace_fields().is_err());
    }
    #[test]
    fn malformed_widths_and_elements_fail() {
        for data in [
            e(0x55b1, &[0; 9]),
            e(0x55d0, &e(0x55d1, &[1, 2, 3])),
            vec![0x55, 0xb1, 0x82, 0],
        ] {
            assert!(parse(&data).is_err(), "{data:?}");
        }
    }
    #[test]
    fn repeated_children_keep_the_first_and_values_are_reported_as_written() {
        let c = parse(&[e(0x55b1, &[1]), e(0x55b1, &[2])].concat()).unwrap();
        assert_eq!(c.matrix_coefficients, 1);
        let mastering = |luminance: f64| e(0x55d0, &e(0x55d9, &luminance.to_be_bytes()));
        let c = parse(&[mastering(5.), mastering(7.)].concat()).unwrap();
        assert_eq!(c.mastering.unwrap().luminance_max, Some(5.));
        let c = parse(&e(
            0x55d0,
            &[e(0x55d1, &[]), e(0x55d1, &0.5_f64.to_be_bytes())].concat(),
        ))
        .unwrap();
        assert_eq!(c.mastering.unwrap().chromaticity[0], Some(0.));
        for (id, value) in [
            (0x55d1, 1.0001),
            (0x55d1, -1.),
            (0x55d9, f64::INFINITY),
            (0x55da, f64::NEG_INFINITY),
            (0x55d9, f64::MAX),
            (0x55da, f64::NAN),
        ] {
            let m = parse(&e(0x55d0, &e(id, &value.to_be_bytes())))
                .unwrap()
                .mastering
                .unwrap();
            let read = match id {
                0x55d1 => m.chromaticity[0],
                0x55d9 => m.luminance_max,
                _ => m.luminance_min,
            };
            assert_eq!(read.map(f64::to_bits), Some(value.to_bits()), "{id:x}");
        }
    }
    #[cfg(feature = "reference-trace")]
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
