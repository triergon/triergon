//! Layer I and II (ISO/IEC 11172-3 2.4.3.2–3 and ISO/IEC 13818-3 2.4.3.1).
//! A frame has 12 groups, of one synthesis slot in Layer I or three in Layer II.

use triergon_bitstream::CachedBitReader;
use triergon_framing::mpeg_audio::{MpegAudioHeader, MpegChannelMode, MpegVersion};

use crate::DecodeError;
use crate::synthesis::{LeeFactors, Synthesis};

/// Scalefactor `index` of Table B.1 (a 6-bit field): `2^(1 - index / 3)`.
fn scalefactor(index: u32) -> f32 {
    const THIRDS: [f32; 3] = [1.0, 0.793_700_5, 0.629_960_5];
    const TABLE: [f32; 64] = {
        let mut table = [0.0; 64];
        let mut index = 0;
        while index < 64 {
            let mut power = 2.0f32;
            let mut halvings = 0;
            while halvings < index / 3 {
                power *= 0.5;
                halvings += 1;
            }
            table[index] = power * THIRDS[index % 3];
            index += 1;
        }
        table
    };
    TABLE[index as usize & 63]
}

/// The fraction a code `code` of a quantizer with `levels` steps stands for:
/// `(2 code - (levels - 1)) / levels`. This is `C (s''' + D)` of Table B.4 (and the
/// Layer I formula of 2.4.3.2.3) with the most significant bit inverted.
#[inline(always)]
fn dequantize(code: u32, levels: u32) -> f32 {
    (2.0 * code as f32 - (levels - 1) as f32) / levels as f32
}

/// A quantizer of Table B.4.
#[derive(Clone, Copy, Debug)]
struct Quantizer {
    levels: u32,
    /// Bits of one sample, or of three samples when `grouped`.
    bits: u32,
    grouped: bool,
    /// `ceil(2^32 / levels)`: for a grouped code `c` (at most 10 bits),
    /// `(c reciprocal) >> 32` is `c / levels`, as the error `c (reciprocal - 2^32 /
    /// levels) / 2^32 < c / 2^32` stays below the `1 / levels` that separates
    /// `c / levels` from the next integer (T. Granlund and P. L. Montgomery, "Division
    /// by invariant integers using multiplication", 1994).
    reciprocal: u32,
}

impl Quantizer {
    const fn new(levels: u32) -> Quantizer {
        let (bits, grouped) = match levels {
            3 => (5, true),
            5 => (7, true),
            9 => (10, true),
            _ => (levels.ilog2() + 1, false),
        };
        Quantizer {
            levels,
            bits,
            grouped,
            reciprocal: (1u64 << 32).div_ceil(levels as u64) as u32,
        }
    }

    const fn linear(bits: u32) -> Self {
        Self {
            levels: (1 << bits) - 1,
            bits,
            grouped: false,
            reciprocal: 0,
        }
    }

    /// `code / levels`, for a grouped code.
    #[inline(always)]
    fn quotient(self, code: u32) -> u32 {
        ((u64::from(code) * u64::from(self.reciprocal)) >> 32) as u32
    }

    fn read<const SLOTS: usize>(self, reader: &mut CachedBitReader<'_>) -> [f32; SLOTS] {
        if SLOTS == 3 && self.grouped {
            // Base `levels` digits, least significant first.
            let mut code = reader.read(self.bits);
            core::array::from_fn(|_| {
                let quotient = self.quotient(code);
                let sample = code - quotient * self.levels;
                code = quotient;
                dequantize(sample, self.levels)
            })
        } else {
            core::array::from_fn(|_| dequantize(reader.read(self.bits), self.levels))
        }
    }
}

/// Quantizers selectable by allocation codes 1, 2, ... of a group of subbands.
type Quantizers = &'static [Quantizer];

const fn quantizers<const N: usize>(levels: [u32; N]) -> [Quantizer; N] {
    let mut out = [Quantizer::new(3); N];
    let mut i = 0;
    while i < N {
        out[i] = Quantizer::new(levels[i]);
        i += 1;
    }
    out
}

const WIDE_LOW: [Quantizer; 15] = quantizers([
    3, 7, 15, 31, 63, 127, 255, 511, 1023, 2047, 4095, 8191, 16383, 32767, 65535,
]);
const WIDE_MID: [Quantizer; 15] = quantizers([
    3, 5, 7, 9, 15, 31, 63, 127, 255, 511, 1023, 2047, 4095, 8191, 65535,
]);
const WIDE_HIGH: [Quantizer; 7] = quantizers([3, 5, 7, 9, 15, 31, 65535]);
const WIDE_TOP: [Quantizer; 3] = quantizers([3, 5, 65535]);
const NARROW_LOW: [Quantizer; 15] = quantizers([
    3, 5, 9, 15, 31, 63, 127, 255, 511, 1023, 2047, 4095, 8191, 16383, 32767,
]);
const NARROW_HIGH: [Quantizer; 7] = quantizers([3, 5, 9, 15, 31, 63, 127]);
const LSF_LOW: [Quantizer; 15] = quantizers([
    3, 5, 7, 9, 15, 31, 63, 127, 255, 511, 1023, 2047, 4095, 8191, 16383,
]);
const LSF_TOP: [Quantizer; 3] = quantizers([3, 5, 9]);

/// A bit allocation table: runs of subbands with their field width and quantizers.
#[derive(Debug)]
struct AllocationTable {
    groups: &'static [(usize, u32, Quantizers)],
    limit: usize,
}

const LAYER_I: AllocationTable = AllocationTable {
    groups: &[(32, 4, &{
        // The reference policy treats reserved allocation 15 as 16 bits.
        let mut table = [Quantizer::linear(2); 15];
        let mut i = 1;
        while i < table.len() {
            table[i] = Quantizer::linear(i as u32 + 2);
            i += 1;
        }
        table
    })],
    limit: 32,
};

const WIDE: &[(usize, u32, Quantizers)] = &[
    (3, 4, &WIDE_LOW),
    (8, 4, &WIDE_MID),
    (12, 3, &WIDE_HIGH),
    (7, 2, &WIDE_TOP),
];
const NARROW: &[(usize, u32, Quantizers)] = &[(2, 4, &NARROW_LOW), (10, 3, &NARROW_HIGH)];

/// Tables B.2a and B.2b share all their groups; so do B.2c and B.2d.
const B2A: AllocationTable = AllocationTable::new(WIDE, 27);
const B2B: AllocationTable = AllocationTable::new(WIDE, 30);
const B2C: AllocationTable = AllocationTable::new(NARROW, 8);
const B2D: AllocationTable = AllocationTable::new(NARROW, 12);

/// ISO/IEC 13818-3 Table B.1: 30 subbands.
const LSF: AllocationTable = AllocationTable::new(
    &[(4, 4, &LSF_LOW), (7, 3, &NARROW_HIGH), (19, 2, &LSF_TOP)],
    30,
);

impl AllocationTable {
    const fn new(groups: &'static [(usize, u32, Quantizers)], limit: usize) -> Self {
        Self { groups, limit }
    }

    /// The table of 2.4.3.3.1 (Annex B, Table B.2) for a frame: by sample rate and
    /// bit rate per channel, and the single table of the low sampling frequencies.
    fn for_frame(header: &MpegAudioHeader) -> &'static AllocationTable {
        if header.version != MpegVersion::Mpeg1 {
            return &LSF;
        }
        match u32::from(header.bitrate_kbps) / u32::from(header.channels()) {
            0..=48 if header.sample_rate == 32_000 => &B2D,
            0..=48 => &B2C,
            49..=80 => &B2A,
            _ if header.sample_rate == 48_000 => &B2A,
            _ => &B2B,
        }
    }

    /// Allocation field width and quantizers of each subband below `sblimit`.
    fn subbands(&self) -> impl Iterator<Item = (u32, Quantizers)> {
        self.groups
            .iter()
            .flat_map(|&(count, bits, quantizers)| core::iter::repeat_n((bits, quantizers), count))
            .take(self.limit)
    }
}

/// Per channel and subband: the quantizer, if the subband carries samples.
type Allocation = [[Option<Quantizer>; 32]; 2];

/// Per channel and subband: the scalefactors of the three parts of the frame
/// (granules 0-3, 4-7 and 8-11).
type Scales = [[[f32; 3]; 32]; 2];

/// Refuse reserved Layer I allocation nibbles before reading scalefactors.
// Keep Layer II code generation independent of the Layer I syntax check.
#[cold]
#[inline(never)]
pub(crate) fn validate_layer1(header: &MpegAudioHeader, frame: &[u8]) -> Result<(), DecodeError> {
    let upper = LAYER_I.limit;
    let separate = if header.channel_mode == MpegChannelMode::JointStereo {
        4 * (usize::from(header.mode_extension) + 1)
    } else {
        upper
    };
    let nibbles = upper + separate * (usize::from(header.channels()) - 1);
    let start = if header.crc { 6 } else { 4 };
    // Unavailable allocation bits are zero-extended.
    let available = &frame[start.min(frame.len())..];
    if available
        .iter()
        .take(nibbles / 2)
        .any(|&byte| byte >> 4 == 15 || byte & 15 == 15)
    {
        return Err(DecodeError::Invalid("Layer I allocation 15"));
    }
    Ok(())
}

/// Decodes one frame into the sized output planes.
pub(crate) fn decode<const SLOTS: usize>(
    header: &MpegAudioHeader,
    frame: &[u8],
    synthesis: &mut [Synthesis; 2],
    planes: &mut [Vec<f32>],
) {
    const { assert!(SLOTS == 1 || SLOTS == 3) };
    let lee = LeeFactors::shared();
    let channels = usize::from(header.channels());
    let table = if SLOTS == 1 {
        &LAYER_I
    } else {
        AllocationTable::for_frame(header)
    };
    let sblimit = table.limit;
    let bound = if header.channel_mode == MpegChannelMode::JointStereo {
        (4 * (usize::from(header.mode_extension) + 1)).min(sblimit)
    } else {
        sblimit
    };
    let mut reader = CachedBitReader::at(frame, if header.crc { 48 } else { 32 });
    let allocation = read_allocation(&mut reader, table, channels, bound);
    let scales = read_scalefactors::<SLOTS>(&mut reader, &allocation, channels, sblimit);

    let mut subbands = [[[0f32; 32]; SLOTS]; 2];
    for granule in 0..12 {
        let part = if SLOTS == 1 { 0 } else { granule / 4 };
        for sb in 0..sblimit {
            let coded = if sb < bound { channels } else { 1 };
            let mut fractions = [0.0; SLOTS];
            for ch in 0..channels {
                // Above the bound both channels share the samples of the first.
                if ch < coded {
                    fractions = allocation[ch][sb].map_or([0.0; SLOTS], |q| q.read(&mut reader));
                }
                for (slot, fraction) in fractions.iter().enumerate() {
                    subbands[ch][slot][sb] = fraction * scales[ch][sb][part];
                }
            }
        }
        for ((filter, slots), plane) in synthesis.iter_mut().zip(&subbands).zip(planes.iter_mut()) {
            let pcm = &mut plane.as_chunks_mut::<32>().0[granule * SLOTS..][..SLOTS];
            for (subbands, pcm) in slots.iter().zip(pcm) {
                filter.run(subbands, pcm, lee);
            }
        }
    }
}

/// The bit allocation: one field per channel below `bound`, one for both above.
fn read_allocation(
    reader: &mut CachedBitReader<'_>,
    table: &AllocationTable,
    channels: usize,
    bound: usize,
) -> Allocation {
    let mut allocation: Allocation = [[None; 32]; 2];
    for (sb, (bits, quantizers)) in table.subbands().enumerate() {
        let coded = if sb < bound { channels } else { 1 };
        for ch in 0..coded {
            let code = reader.read(bits) as usize;
            allocation[ch][sb] = code.checked_sub(1).and_then(|i| quantizers.get(i).copied());
        }
        if coded < channels {
            allocation[1][sb] = allocation[0][sb];
        }
    }
    allocation
}

/// The scalefactor selection information, then the scalefactors it selects: three,
/// two (shared by parts 0 and 1, or 1 and 2) or one per subband with samples.
fn read_scalefactors<const SLOTS: usize>(
    reader: &mut CachedBitReader<'_>,
    allocation: &Allocation,
    channels: usize,
    sblimit: usize,
) -> Scales {
    let mut selection = [[0u32; 32]; 2];
    for sb in 0..sblimit {
        for ch in 0..channels {
            if SLOTS == 3 && allocation[ch][sb].is_some() {
                selection[ch][sb] = reader.read(2);
            }
        }
    }
    let mut scales: Scales = [[[0.0; 3]; 32]; 2];
    for sb in 0..sblimit {
        for ch in 0..channels {
            if allocation[ch][sb].is_none() {
                continue;
            }
            let mut read = || scalefactor(reader.read(6));
            scales[ch][sb] = match selection[ch][sb] {
                _ if SLOTS == 1 => [read(); 3],
                0 => [read(), read(), read()],
                1 => {
                    let (first, last) = (read(), read());
                    [first, first, last]
                }
                2 => [read(); 3],
                _ => {
                    let (first, last) = (read(), read());
                    [first, last, last]
                }
            };
        }
    }
    scales
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scalefactors_follow_table_b1() {
        assert_eq!(scalefactor(0), 2.0);
        assert_eq!(scalefactor(3), 1.0);
        assert!((scalefactor(1) - 1.587_401).abs() < 1e-6);
        assert!((scalefactor(62) - 2f32.powf(1.0 - 62.0 / 3.0)).abs() < 1e-12);
    }

    #[test]
    fn requantized_levels_are_symmetric() {
        assert_eq!(
            [0, 1, 2].map(|c| dequantize(c, 3)),
            [-2.0 / 3.0, 0.0, 2.0 / 3.0]
        );
        assert_eq!(dequantize(3, 7), 0.0);
        assert_eq!(dequantize(0, 7), -dequantize(6, 7));
    }

    #[test]
    fn tables_cover_their_subband_limits() {
        let limits = [&B2A, &B2B, &B2C, &B2D, &LSF].map(|t| t.subbands().count());
        assert_eq!(limits, [27, 30, 8, 12, 30]);
        assert_eq!(Quantizer::new(65535).bits, 16);
        assert_eq!(Quantizer::new(7).bits, 3);
    }

    #[test]
    fn grouped_codes_divide_exactly() {
        for levels in [3, 5, 9] {
            let quantizer = Quantizer::new(levels);
            for code in 0..1 << quantizer.bits {
                assert_eq!(quantizer.quotient(code), code / levels, "{code} / {levels}");
            }
        }
    }
}
