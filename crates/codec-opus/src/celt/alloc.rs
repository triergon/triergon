//! Bit allocation (RFC 6716 section 4.3.3): band caps, the dynamic boosts' effect, the
//! interpolation between static allocation vectors, band skipping, intensity and dual
//! stereo signalling, and the split between fine energy and PVQ bits.
//!
//! Bit counts are in 1/8 bit units (`BITRES`) unless stated otherwise.

use super::energy::MAX_FINE_BITS;
use super::tables::{
    ALLOC_VECTORS, BANDS, CACHE_BITS, CACHE_CAPS, CACHE_INDEX, EBANDS, LOG_N, LOG2_FRAC,
};
use crate::range::RangeDecoder;
use core::ops::Range;
use triergon_codec::divide;

/// Fractional bits per bit.
pub(super) const BITRES: i32 = 3;
const ALLOC_STEPS: u32 = 6;
const FINE_OFFSET: i32 = 21;

/// The decoded allocation of one frame.
#[derive(Clone, Debug, Default)]
pub(super) struct Allocation {
    /// PVQ bits per band (1/8 bit, both channels).
    pub(super) pulses: [i32; BANDS],
    /// Fine energy bits per band and channel (whole bits).
    pub(super) fine_bits: [i32; BANDS],
    /// Bands that come first in the final energy refinement pass.
    pub(super) fine_priority: [bool; BANDS],
    /// Bands after the last coded band get no PVQ bits.
    pub(super) coded_bands: usize,
    /// Bits beyond the caps, rebalanced while decoding the bands.
    pub(super) balance: i32,
    /// First band coded with intensity stereo.
    pub(super) intensity: usize,
    pub(super) dual_stereo: bool,
}

/// Width of `band` in bins at frame size `lm`.
#[inline]
pub(super) fn band_width(band: usize, lm: usize) -> usize {
    (EBANDS[band + 1] - EBANDS[band]) << lm
}

/// The largest useful allocation of each band (`init_caps`).
pub(super) fn caps(lm: usize, channels: usize) -> [i32; BANDS] {
    let row = &CACHE_CAPS[BANDS * (2 * lm + channels - 1)..];
    core::array::from_fn(|band| {
        ((i32::from(row[band]) + 64) * channels as i32 * band_width(band, lm) as i32) >> 2
    })
}

/// The CELT scale plus one, so the smallest partition has index zero.
#[derive(Clone, Copy)]
pub(super) struct SplitDepth(u32);

impl SplitDepth {
    #[inline]
    pub(super) fn from_scale(scale: usize) -> Self {
        debug_assert!(scale <= 3);
        Self(scale as u32 + 1)
    }

    #[inline]
    pub(super) fn smaller(self) -> Self {
        Self(self.0 - 1)
    }

    #[inline]
    pub(super) fn scale(self) -> i32 {
        self.0 as i32 - 1
    }

    #[inline]
    fn band_index(self, band: usize) -> usize {
        self.0 as usize * BANDS + band
    }
}

/// The pulse cache of `band` for a (possibly split) block of size `lm`, which may be -1:
/// entry 0 is the largest pulse index, entry `q` the bits for index `q`, minus one.
#[inline]
fn pulse_cache(band: usize, depth: SplitDepth) -> &'static [u8] {
    // A missing row (-1) uses the cache at offset zero.
    let index = CACHE_INDEX[depth.band_index(band)];
    &CACHE_BITS[index.max(0) as usize..]
}

// At scale -1 a partition cannot split. For the other scales, cache the last
// pulse cost plus the margin specified by RFC 6716 section 4.3.4.4.
static SPLIT_THRESHOLD: [i32; CACHE_INDEX.len()] = {
    let mut thresholds = [i32::MAX; CACHE_INDEX.len()];
    let mut i = BANDS;
    while i < thresholds.len() {
        let offset = if CACHE_INDEX[i] < 0 {
            0
        } else {
            CACHE_INDEX[i] as usize
        };
        thresholds[i] = CACHE_BITS[offset + CACHE_BITS[offset] as usize] as i32 + 12;
        i += 1;
    }
    thresholds
};

/// Bit budget above which a band can split at scale `lm` (-1 to 3).
#[inline]
pub(super) fn split_threshold(band: usize, depth: SplitDepth) -> i32 {
    SPLIT_THRESHOLD[depth.band_index(band)]
}

// The last column represents a budget above every stored cost.
const PULSE_BUDGETS: usize = u8::MAX as usize + 3;
const PULSE_ROWS: usize = {
    let mut offset = 0;
    let mut rows = 0;
    while offset < CACHE_BITS.len() {
        offset += 1 + CACHE_BITS[offset] as usize;
        rows += 1;
    }
    rows
};

struct PulseLookup {
    rows: [u8; CACHE_INDEX.len()],
    pulses: [[u8; PULSE_BUDGETS]; PULSE_ROWS],
}

// Bands and block sizes that share a pulse cache share the same lookup row.
static PULSE_LOOKUP: PulseLookup = {
    let mut lookup = PulseLookup {
        rows: [0; CACHE_INDEX.len()],
        pulses: [[0; PULSE_BUDGETS]; PULSE_ROWS],
    };
    let mut row = 0;
    let mut offset = 0;
    while offset < CACHE_BITS.len() {
        let mut index = 0;
        while index < CACHE_INDEX.len() {
            let start = CACHE_INDEX[index];
            if start == offset as i16 {
                lookup.rows[index] = row as u8;
            }
            index += 1;
        }
        let mut budget = 0;
        while budget < PULSE_BUDGETS {
            lookup.pulses[row][budget] = closest_pulse(offset, budget as i32);
            budget += 1;
        }
        offset += 1 + CACHE_BITS[offset] as usize;
        row += 1;
    }
    lookup
};

/// Search the cache as specified for shape decoding, including equal costs.
const fn closest_pulse(start: usize, budget: i32) -> u8 {
    let bits = budget - 1;
    let (mut lo, mut hi) = (0, CACHE_BITS[start] as usize);
    let mut step = 0;
    while step < 6 {
        let mid = (lo + hi + 1) >> 1;
        if CACHE_BITS[start + mid] as i32 >= bits {
            hi = mid;
        } else {
            lo = mid;
        }
        step += 1;
    }
    let below = if lo == 0 {
        -1
    } else {
        CACHE_BITS[start + lo] as i32
    };
    let pulse = if bits - below <= CACHE_BITS[start + hi] as i32 - bits {
        lo
    } else {
        hi
    };
    pulse as u8
}

/// The pulse index whose cost is closest to `bits` (`bits2pulses`).
#[inline]
pub(super) fn bits_to_pulses(band: usize, depth: SplitDepth, bits: i32) -> usize {
    let row = usize::from(PULSE_LOOKUP.rows[depth.band_index(band)]);
    let budget = bits.clamp(0, PULSE_BUDGETS as i32 - 1) as usize;
    usize::from(PULSE_LOOKUP.pulses[row][budget])
}

/// Bits used by pulse index `q` in `band` (`pulses2bits`).
#[inline]
pub(super) fn pulses_to_bits(band: usize, depth: SplitDepth, q: usize) -> i32 {
    if q == 0 {
        0
    } else {
        i32::from(pulse_cache(band, depth)[q]) + 1
    }
}

/// Pulses for pulse index `q` (`get_pulses`): exact up to 8, then 8 per octave.
#[inline]
pub(super) fn pulse_count(q: usize) -> usize {
    if q < 8 {
        q
    } else {
        (8 + (q & 7)) << ((q >> 3) - 1)
    }
}

/// Inputs of [`allocate`] decoded from the frame header.
pub(super) struct AllocationRequest<'a> {
    pub(super) bands: Range<usize>,
    pub(super) boosts: &'a [i32; BANDS],
    pub(super) caps: &'a [i32; BANDS],
    pub(super) trim: i32,
    /// Bits available (1/8 bit).
    pub(super) total: i32,
    pub(super) channels: usize,
    pub(super) lm: usize,
}

/// Sum proposed shape bits from high to low. Below-threshold bands at the top can
/// retain one fine energy bit per channel. Once a band codes shapes, lower bands
/// take their proposed allocation up to each band's cap. A cap is at least
/// 16 eighth-bits per channel, so it always covers the fine energy floor.
#[inline(always)]
fn scan_allocation(
    bands: Range<usize>,
    floor: i32,
    thresholds: &[i32; BANDS],
    caps: &[i32; BANDS],
    mut proposed: impl FnMut(usize) -> i32,
    mut record: impl FnMut(usize, i32),
) -> i32 {
    let mut coded_shapes = false;
    let mut total = 0;
    for band in bands.rev() {
        let bits = proposed(band);
        let assigned = if coded_shapes || bits >= thresholds[band] {
            coded_shapes = true;
            bits.min(caps[band])
        } else if bits >= floor {
            floor
        } else {
            0
        };
        total += assigned;
        record(band, assigned);
    }
    total
}

/// Decode the band allocation (`compute_allocation`).
pub(super) fn allocate(rc: &mut RangeDecoder<'_>, request: &AllocationRequest<'_>) -> Allocation {
    let AllocationRequest {
        ref bands,
        boosts,
        caps,
        trim,
        total,
        channels,
        lm,
    } = *request;
    let (start, end) = (bands.start, bands.end);
    let c = channels as i32;
    let mut total = total.max(0);
    // Reserve a bit to signal the end of skipped bands.
    let skip_reserve = if total >= 1 << BITRES { 1 << BITRES } else { 0 };
    total -= skip_reserve;
    // Reserve bits for the intensity and dual stereo parameters.
    let (mut intensity_reserve, mut dual_reserve) = (0, 0);
    if channels == 2 {
        intensity_reserve = i32::from(LOG2_FRAC[end - start]);
        if intensity_reserve > total {
            intensity_reserve = 0;
        } else {
            total -= intensity_reserve;
            dual_reserve = if total >= 1 << BITRES { 1 << BITRES } else { 0 };
            total -= dual_reserve;
        }
    }

    let mut thresh = [0i32; BANDS];
    let mut trim_offset = [0i32; BANDS];
    for j in bands.clone() {
        let width = (EBANDS[j + 1] - EBANDS[j]) as i32;
        // Below this threshold no PVQ bits are allocated.
        thresh[j] = (c << BITRES).max((((3 * width) << lm) << BITRES) >> 4);
        // Tilt of the allocation curve.
        trim_offset[j] = (c
            * width
            * (trim - 5 - lm as i32)
            * (end - j - 1) as i32
            * (1 << (lm as i32 + BITRES)))
            >> 6;
        // Single-bin bands benefit more from coarse energy.
        if band_width(j, lm) == 1 {
            trim_offset[j] -= c << BITRES;
        }
    }
    // The trim tilts every nonzero allocation, the caps included.
    let tilt = |bits: i32, j: usize| {
        if bits > 0 {
            (bits + trim_offset[j]).max(0)
        } else {
            bits
        }
    };
    let vector_bits = |vector: usize, j: usize| {
        let width = (EBANDS[j + 1] - EBANDS[j]) as i32;
        tilt(
            ((c * width * i32::from(ALLOC_VECTORS[vector][j])) << lm) >> 2,
            j,
        )
    };

    // Find the two allocation vectors that bracket the budget.
    let (mut lo, mut hi) = (1usize, ALLOC_VECTORS.len() - 1);
    while lo <= hi {
        let mid = (lo + hi) >> 1;
        let psum = scan_allocation(
            bands.clone(),
            c << BITRES,
            &thresh,
            caps,
            |band| vector_bits(mid, band) + boosts[band],
            |_, _| {},
        );
        // `mid >= 1`, so `hi` cannot wrap.
        if psum > total {
            hi = mid - 1;
        } else {
            lo = mid + 1;
        }
    }
    let hi = lo;
    let lo = lo - 1;
    let mut skip_start = start;
    let mut bits1 = [0i32; BANDS];
    let mut bits2 = [0i32; BANDS];
    for j in bands.clone() {
        let mut low = vector_bits(lo, j);
        let mut high = if hi >= ALLOC_VECTORS.len() {
            tilt(caps[j], j)
        } else {
            vector_bits(hi, j)
        };
        if lo > 0 {
            low += boosts[j];
        }
        high += boosts[j];
        if boosts[j] > 0 {
            skip_start = j;
        }
        bits1[j] = low;
        bits2[j] = (high - low).max(0);
    }

    interpolate(
        rc,
        &Interpolation {
            bands: bands.clone(),
            skip_start,
            bits1,
            bits2,
            thresh,
            caps,
            channels,
            lm,
        },
        total,
        Reserves {
            skip: skip_reserve,
            intensity: intensity_reserve,
            dual: dual_reserve,
        },
    )
}

struct Interpolation<'a> {
    bands: Range<usize>,
    skip_start: usize,
    bits1: [i32; BANDS],
    bits2: [i32; BANDS],
    thresh: [i32; BANDS],
    caps: &'a [i32; BANDS],
    channels: usize,
    lm: usize,
}

struct Reserves {
    skip: i32,
    intensity: i32,
    dual: i32,
}

/// Interpolate between the bracketing vectors, decode skipping and the stereo
/// parameters, and split each band's bits between fine energy and PVQ
/// (`interp_bits2pulses`).
fn interpolate(
    rc: &mut RangeDecoder<'_>,
    p: &Interpolation<'_>,
    mut total: i32,
    reserves: Reserves,
) -> Allocation {
    let mut out = Allocation::default();
    let alloc_floor = (p.channels as i32) << BITRES;

    let interpolated =
        |scale, band: usize| p.bits1[band] + ((scale * p.bits2[band]) >> ALLOC_STEPS);
    let (mut lo, mut hi) = (0, 1 << ALLOC_STEPS);
    for _ in 0..ALLOC_STEPS {
        let mid = (lo + hi) >> 1;
        let psum = scan_allocation(
            p.bands.clone(),
            alloc_floor,
            &p.thresh,
            p.caps,
            |band| interpolated(mid, band),
            |_, _| {},
        );
        if psum > total {
            hi = mid;
        } else {
            lo = mid;
        }
    }

    let bits = &mut out.pulses;
    let psum = scan_allocation(
        p.bands.clone(),
        alloc_floor,
        &p.thresh,
        p.caps,
        |band| interpolated(lo, band),
        |band, assigned| bits[band] = assigned,
    );

    let (coded, psum, intensity_reserve) = skip_bands(rc, p, bits, &mut total, psum, &reserves);
    let start = p.bands.start;
    out.intensity = if intensity_reserve > 0 {
        start + rc.uint((coded + 1 - start) as u32) as usize
    } else {
        0
    };
    let mut dual_reserve = reserves.dual;
    if out.intensity <= start {
        total += dual_reserve;
        dual_reserve = 0;
    }
    out.dual_stereo = dual_reserve > 0 && rc.bit_logp(1);
    out.coded_bands = coded;

    split_fine_energy(p, total - psum, &mut out);
    out
}

/// Return the number of coded bands, the bits in use and the updated intensity reserve.
fn skip_bands(
    rc: &mut RangeDecoder<'_>,
    p: &Interpolation<'_>,
    bits: &mut [i32; BANDS],
    total: &mut i32,
    mut psum: i32,
    reserves: &Reserves,
) -> (usize, i32, i32) {
    let start = p.bands.start;
    let alloc_floor = (p.channels as i32) << BITRES;
    let mut intensity_reserve = reserves.intensity;
    let width_from_start = |band: usize| (EBANDS[band] - EBANDS[start]) as i32;
    let mut coded = p.bands.end;
    loop {
        let j = coded - 1;
        // Never skip the first band, nor a boosted one.
        if j <= p.skip_start {
            *total += reserves.skip;
            break;
        }
        // The left-over bits this band would get, including those of skipped bands.
        let mut left = *total - psum;
        let per_coeff = divide(left, width_from_start(coded));
        left -= width_from_start(coded) * per_coeff;
        let rem = (left - width_from_start(j)).max(0);
        let width = (EBANDS[coded] - EBANDS[j]) as i32;
        let mut band_bits = bits[j] + per_coeff * width + rem;
        // A skip decision is coded only above the threshold; otherwise it is forced.
        if band_bits >= p.thresh[j].max(alloc_floor + (1 << BITRES)) {
            if rc.bit_logp(1) {
                break;
            }
            psum += 1 << BITRES;
            band_bits -= 1 << BITRES;
        }
        // Reclaim this band's bits.
        psum -= bits[j] + intensity_reserve;
        if intensity_reserve > 0 {
            intensity_reserve = i32::from(LOG2_FRAC[j - start]);
        }
        psum += intensity_reserve;
        if band_bits >= alloc_floor {
            // Enough for one fine energy bit per channel.
            psum += alloc_floor;
            bits[j] = alloc_floor;
        } else {
            bits[j] = 0;
        }
        coded -= 1;
    }

    (coded, psum, intensity_reserve)
}

/// Allocate each coded band's share, then separate its fine energy and shape bits.
fn split_fine_energy(p: &Interpolation<'_>, mut left: i32, out: &mut Allocation) {
    let (start, end) = (p.bands.start, p.bands.end);
    let coded = out.coded_bands;
    let bits = &mut out.pulses;
    let c = p.channels as i32;
    let stereo = i32::from(p.channels > 1);
    let log_m = (p.lm as i32) << BITRES;
    let width_from_start = |band: usize| (EBANDS[band] - EBANDS[start]) as i32;
    let per_coeff = divide(left, width_from_start(coded));
    left -= width_from_start(coded) * per_coeff;
    for j in start..coded {
        let width = (EBANDS[j + 1] - EBANDS[j]) as i32;
        bits[j] += per_coeff * width;
        let extra = left.min(width);
        bits[j] += extra;
        left -= extra;
    }

    let mut balance = 0;
    for j in start..coded {
        let n = band_width(j, p.lm) as i32;
        bits[j] += balance;
        let mut excess;
        if n > 1 {
            excess = (bits[j] - p.caps[j]).max(0);
            bits[j] -= excess;
            // Compensate for the extra degree of freedom in stereo.
            let den = c * n
                + i32::from(p.channels == 2 && n > 2 && !out.dual_stereo && j < out.intensity);
            let nc_log_n = den * (LOG_N[j] + log_m);
            // Offset the fine bits by log2(N)/2 + FINE_OFFSET from their fair share.
            let mut offset = (nc_log_n >> 1) - den * FINE_OFFSET;
            // N = 2 is the only point off the curve.
            if n == 2 {
                offset += den << BITRES >> 2;
            }
            // The second and third fine energy bits.
            if bits[j] + offset < (den * 2) << BITRES {
                offset += nc_log_n >> 2;
            } else if bits[j] + offset < (den * 3) << BITRES {
                offset += nc_log_n >> 3;
            }
            let mut fine = divide(bits[j] + offset + (den << (BITRES - 1)), den << BITRES).max(0);
            if c * fine > bits[j] >> BITRES {
                fine = bits[j] >> stereo >> BITRES;
            }
            fine = fine.min(MAX_FINE_BITS);
            out.fine_priority[j] = fine * (den << BITRES) >= bits[j] + offset;
            out.fine_bits[j] = fine;
            bits[j] -= (c * fine) << BITRES;
        } else {
            // A single bin: everything but a sign bit goes to fine energy.
            excess = (bits[j] - (c << BITRES)).max(0);
            bits[j] -= excess;
            out.fine_bits[j] = 0;
            out.fine_priority[j] = true;
        }
        // Fine energy cannot use the rebalancing of the band loop; do it here.
        if excess > 0 {
            let extra_fine = (excess >> (stereo + BITRES)).min(MAX_FINE_BITS - out.fine_bits[j]);
            out.fine_bits[j] += extra_fine;
            let extra_bits = (extra_fine * c) << BITRES;
            out.fine_priority[j] = extra_bits >= excess - balance;
            excess -= extra_bits;
        }
        balance = excess;
    }
    out.balance = balance;
    // Skipped bands use all their bits for fine energy.
    for j in coded..end {
        out.fine_bits[j] = bits[j] >> stereo >> BITRES;
        bits[j] = 0;
        out.fine_priority[j] = out.fine_bits[j] < 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pulse_lookup_matches_the_search_at_every_cost() {
        for lm in -1..=3 {
            let depth = SplitDepth((lm + 1) as u32);
            for band in 0..BANDS {
                let start = CACHE_INDEX[depth.band_index(band)].max(0) as usize;
                for budget in (-1..=PULSE_BUDGETS as i32).chain([512, 16_383]) {
                    assert_eq!(
                        bits_to_pulses(band, depth, budget),
                        usize::from(closest_pulse(start, budget)),
                        "band {band}, block size {lm}, budget {budget}"
                    );
                }
            }
        }
    }
}
