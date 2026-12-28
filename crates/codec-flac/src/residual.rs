//! Partitioned Rice residuals (RFC 9639 section 9.2.7).
use crate::DecodeError;
use crate::sample::Sample;
use triergon_bitstream::{CachedBitReader, RiceReader};

/// The two Rice parameter widths of the residual coding method.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Coding {
    /// 4-bit parameters, escape code 15.
    Rice,
    /// 5-bit parameters, escape code 31.
    Rice2,
}

impl Coding {
    fn parameter_bits(self) -> u32 {
        match self {
            Coding::Rice => 4,
            Coding::Rice2 => 5,
        }
    }
}

/// Reads the residual of a subframe with `order` warm-up samples into `samples[order..]`.
pub(crate) fn read<S: Sample>(
    reader: &mut CachedBitReader<'_>,
    order: usize,
    samples: &mut [S],
) -> Result<(), DecodeError> {
    let end = reader.end();
    let mut bits = RiceReader::at(reader.data(), reader.position());
    let coding = match bits.take(2) {
        0 => Coding::Rice,
        1 => Coding::Rice2,
        _ => return Err(DecodeError::Invalid("reserved residual coding method")),
    };
    let partition_order = bits.take(4);
    let partition_len = samples.len() >> partition_order;
    if partition_len << partition_order != samples.len() {
        return Err(DecodeError::Invalid(
            "block size not divisible by partitions",
        ));
    }
    let first = partition_len
        .checked_sub(order)
        .ok_or(DecodeError::Invalid(
            "predictor order above the first partition",
        ))?;
    let escape = (1 << coding.parameter_bits()) - 1;
    let mut rest = &mut samples[order..];
    // Legacy encoders can emit an empty first partition. It still has a Rice parameter.
    let mut len = first;
    loop {
        let (partition, tail) = rest.split_at_mut(len);
        bits.refill();
        match bits.take(coding.parameter_bits()) {
            parameter if parameter == escape => {
                let width = bits.take(5);
                read_escaped(&mut bits, width, partition);
            }
            parameter => read_rice(&mut bits, parameter, end, partition)?,
        }
        // Cached Rice codes and escaped fields defer the end check to here.
        if bits.past_end(end) {
            return Err(PAST_THE_END);
        }
        if tail.is_empty() {
            break;
        }
        rest = tail;
        len = partition_len;
    }
    reader.seek(bits.position());
    Ok(())
}

const PAST_THE_END: DecodeError = DecodeError::Invalid("residual past the end of the frame");
const OUT_OF_RANGE: DecodeError = DecodeError::Invalid("residual of magnitude 2^31 or more");

/// An escaped partition: samples of `width` bits (0 to 31) each.
fn read_escaped<S: Sample>(bits: &mut RiceReader<'_>, width: u32, partition: &mut [S]) {
    if width == 0 {
        partition.fill(S::default());
        return;
    }
    let unused = 32 - width;
    for x in partition {
        bits.refill();
        *x = S::from(((bits.take(width) << unused) as i32) >> unused);
    }
}

/// Rice codes with parameter `k`: a unary quotient, `k` low bits, zigzag folded.
///
/// A refill leaves at least 56 bits, enough for several codes of a typical length
/// (`k` plus a short quotient and the stop bit), so codes are read in groups of one
/// refill each; a code that does not fit takes the slow path, which refills.
fn read_rice<S: Sample>(
    bits: &mut RiceReader<'_>,
    k: u32,
    end: usize,
    partition: &mut [S],
) -> Result<(), DecodeError> {
    match k {
        0..=8 => read_rice_groups::<S, 4>(bits, k, end, partition),
        9..=13 => read_rice_groups::<S, 3>(bits, k, end, partition),
        14..=26 => read_rice_groups::<S, 2>(bits, k, end, partition),
        // Only k > 26 lets a cached code's value pass 32 bits; a loop of its own keeps the
        // reader's test for it out of the loops above (+0.79% on 24-bit FLAC otherwise).
        _ => read_rice_groups::<S, 1>(bits, k, end, partition),
    }
}

#[inline(always)]
fn read_rice_groups<S: Sample, const GROUP: usize>(
    bits: &mut RiceReader<'_>,
    k: u32,
    end: usize,
    partition: &mut [S],
) -> Result<(), DecodeError> {
    let mut groups = partition.chunks_exact_mut(GROUP);
    for group in &mut groups {
        bits.refill();
        for x in group {
            *x = S::from(residual(bits, k, end)?);
        }
    }
    for x in groups.into_remainder() {
        bits.refill();
        *x = S::from(residual(bits, k, end)?);
    }
    Ok(())
}

/// One Rice-coded residual.
#[inline(always)]
fn residual(bits: &mut RiceReader<'_>, k: u32, end: usize) -> Result<i32, DecodeError> {
    match bits.rice_in_partition(k, end) {
        Some(folded) => Ok(unfold(folded)),
        None => Err(refusal(bits, end)),
    }
}

/// Why the reader refused a code: it crossed the end of the frame, or it ended inside the
/// frame with a folded value of 2^32 - 1 or more, a residual of magnitude 2^31 or more,
/// which RFC 9639 section 9.2.7.3 forbids.
#[cold]
fn refusal(bits: &RiceReader<'_>, end: usize) -> DecodeError {
    if bits.past_end(end) {
        PAST_THE_END
    } else {
        OUT_OF_RANGE
    }
}

/// Zigzag decoding: 0, 1, 2, 3, ... to 0, -1, 1, -2, ...
#[inline(always)]
fn unfold(folded: u32) -> i32 {
    ((folded >> 1) as i32) ^ -((folded & 1) as i32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncated_rice_partition_rejects_even_a_cached_last_code() {
        // Method 0, partition order 0, Rice parameter 2, then codes 1|11 (-2).
        let data = [0x00, 0xbf, 0xff, 0x80];
        for len in [4, 5] {
            // Exercise both a full group and a trailing single code.
            let end = 10 + 3 * len;
            let mut samples = [0_i32; 5];
            let mut short = CachedBitReader::with_end(&data, end - 1);
            assert_eq!(read(&mut short, 0, &mut samples[..len]), Err(PAST_THE_END));
            let mut exact = CachedBitReader::with_end(&data, end);
            read(&mut exact, 0, &mut samples[..len]).unwrap();
            assert_eq!(exact.position(), end);
            assert_eq!(&samples[..len], &[-2; 5][..len]);
        }
    }

    /// A Rice2 residual of one partition (order 0) with parameter `k`: `zeros` zeros, the
    /// stop bit and `k` low bits, ones except the last when `odd_low` is false.
    fn one_residual(k: u32, zeros: usize, odd_low: bool) -> Vec<u8> {
        let mut bits = format!("010000{k:05b}");
        bits += &"0".repeat(zeros);
        bits.push('1');
        bits += &"1".repeat(k as usize - 1);
        bits.push(if odd_low { '1' } else { '0' });
        while bits.len() % 8 != 0 {
            bits.push('0');
        }
        bits.as_bytes()
            .chunks(8)
            .map(|byte| {
                byte.iter()
                    .fold(0, |value, &bit| (value << 1) | (bit - b'0'))
            })
            .collect()
    }

    #[test]
    fn a_residual_of_the_most_negative_value_is_refused() {
        // RFC 9639 section 9.2.7.3: |residual| < 2^31. The folded value 2^32 - 1 is -2^31,
        // 2^32 - 2 is 2^31 - 1. k = 30 keeps the code in the reader's cache; k = 20 takes
        // its path for codes longer than the cache.
        for (k, zeros) in [(30, 3), (27, 31), (20, (1 << 12) - 1)] {
            for odd in [false, true] {
                let data = one_residual(k, zeros, odd);
                let mut reader = CachedBitReader::new(&data);
                let mut samples = [0_i32; 1];
                let result = read(&mut reader, 0, &mut samples);
                if odd {
                    assert_eq!(result, Err(OUT_OF_RANGE), "k = {k}");
                } else {
                    assert_eq!(result, Ok(()), "k = {k}");
                    assert_eq!(samples, [i32::MAX], "k = {k}");
                }
            }
        }
        // One more zero: a folded value beyond 32 bits.
        let data = one_residual(30, 4, false);
        let result = read(&mut CachedBitReader::new(&data), 0, &mut [0_i32; 1]);
        assert_eq!(result, Err(OUT_OF_RANGE));
        // A code that crosses the end of the frame keeps its own refusal.
        let data = one_residual(20, (1 << 12) - 1, true);
        let mut short = CachedBitReader::with_end(&data, 11 + (1 << 12));
        assert_eq!(read(&mut short, 0, &mut [0_i32; 1]), Err(PAST_THE_END));
    }

    #[test]
    fn unfold_covers_the_32_bit_range() {
        assert_eq!([0, 1, 2, 3, 4].map(unfold), [0, -1, 1, -2, 2]);
        assert_eq!(unfold(u32::MAX), i32::MIN);
        assert_eq!(unfold(u32::MAX - 1), i32::MAX);
    }
}
