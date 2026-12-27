//! individual_channel_stream() parsing, inverse quantisation and the spectral tools
//! (PNS, M/S, intensity, TNS) of ISO/IEC 14496-3 subpart 4.

use crate::error::{DecodeError, Feature, Result};
use crate::huffman::{FAST_BITS, SpectralBook, books, fast_field};
use crate::tables::{
    MAX_LTP_LONG_SFB, PRED_SFB_MAX, TNS_MAX_BANDS_LONG, TNS_MAX_BANDS_SHORT, swb_long, swb_short,
};
use core::num::NonZeroU8;
use std::sync::LazyLock;
use triergon_bitstream::CachedBitReader;

/// The window_sequence of ics_info(): the windows and transform lengths of a frame. The
/// discriminants are the field's values.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum WindowSequence {
    #[default]
    OnlyLong = 0,
    LongStart = 1,
    EightShort = 2,
    LongStop = 3,
}

impl WindowSequence {
    /// The sequence the 2-bit field value `bits` codes.
    fn from_bits(bits: u32) -> WindowSequence {
        match bits & 3 {
            0 => WindowSequence::OnlyLong,
            1 => WindowSequence::LongStart,
            2 => WindowSequence::EightShort,
            _ => WindowSequence::LongStop,
        }
    }
}

macro_rules! band_types {
    ($($code:literal => $name:ident),+ $(,)?) => {
        /// Huffman book selected by one AAC section. Wire code 12 is reserved.
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        #[repr(u8)]
        pub(crate) enum BandType {
            $($name = $code),+
        }

        impl BandType {
            fn read(br: &mut CachedBitReader<'_>) -> Result<Self> {
                match br.read(4) {
                    $($code => Ok(Self::$name),)+
                    _ => Err(DecodeError::Invalid("reserved codebook 12")),
                }
            }
        }
    };
}

band_types! {
    0 => Zero,
    1 => Spectral1,
    2 => Spectral2,
    3 => Spectral3,
    4 => Spectral4,
    5 => Spectral5,
    6 => Spectral6,
    7 => Spectral7,
    8 => Spectral8,
    9 => Spectral9,
    10 => Spectral10,
    11 => Escape,
    13 => Noise,
    14 => IntensityInverted,
    15 => Intensity,
}

impl BandType {
    fn is_spectral(self) -> bool {
        (1..=11).contains(&(self as u8))
    }

    fn permits_ms(self) -> bool {
        (self as u8) < Self::Noise as u8
    }
}

/// Core audio object types (ISO/IEC 14496-3 Table 1.17).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum ObjectType {
    Main = 1,
    Lc = 2,
    Ltp = 4,
}

impl ObjectType {
    pub(crate) fn from_code(code: u8) -> Result<Self> {
        match code {
            1 => Ok(Self::Main),
            2 => Ok(Self::Lc),
            3 => Err(DecodeError::Unsupported(Feature::SsrGainControl)),
            4 => Ok(Self::Ltp),
            _ => Err(DecodeError::Unsupported(Feature::ObjectType(code))),
        }
    }
}

pub(crate) const MAX_SFB: usize = 64;

#[derive(Debug, Clone, Copy)]
#[cfg_attr(test, derive(PartialEq))]
pub(crate) struct Ltp {
    pub(crate) lag: u16,
    pub(crate) coef: u8,
    pub(crate) long_used: [bool; MAX_LTP_LONG_SFB],
}

/// Window family of `ics_info()` (ISO/IEC 14496-3 4.6.11.3.2).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum WindowShape {
    #[default]
    Sine = 0,
    KaiserBessel = 1,
}

#[derive(Debug, Clone, Copy)]
// Pinning the original 64-bit field order changed instruction counts by 0.000000%.
#[cfg_attr(target_pointer_width = "64", repr(C))]
#[cfg_attr(test, derive(PartialEq))]
pub(crate) struct IcsInfo {
    pub(crate) ltp: [Option<Ltp>; 2],
    pub(crate) swb: &'static [u16],
    pub(crate) max_sfb: usize,
    // Deriving the window and band counts from tables adds 1.281% instructions on 7.35 kHz AAC.
    pub(crate) num_windows: usize,
    pub(crate) num_window_groups: usize,
    pub(crate) window_group_len: [u8; 8],
    pub(crate) num_swb: usize,
    pub(crate) prediction_used: [bool; 41],
    pub(crate) window_sequence: WindowSequence,
    pub(crate) window_shape: WindowShape,
    pub(crate) predictor_reset_group: Option<NonZeroU8>,
}

impl IcsInfo {
    pub(crate) fn groups(&self) -> impl Iterator<Item = WindowBands> {
        let mut first = 0;
        let edges = &self.swb[..=self.max_sfb];
        self.window_group_len[..self.num_window_groups]
            .iter()
            .enumerate()
            .map(move |(group, &len)| {
                let begin = first;
                first += usize::from(len);
                WindowBands {
                    index: group * MAX_SFB,
                    begin,
                    end: first,
                    edges,
                }
            })
    }
}

pub(crate) struct WindowBands {
    index: usize,
    begin: usize,
    end: usize,
    edges: &'static [u16],
}

impl WindowBands {
    fn windows(&self) -> core::ops::Range<usize> {
        self.begin..self.end
    }

    pub(crate) fn indices(&self) -> core::ops::Range<usize> {
        self.index..self.index + self.edges.len() - 1
    }

    pub(crate) fn bands(&self) -> impl Iterator<Item = Band> {
        self.edges.windows(2).enumerate().map(|(band, edge)| Band {
            index: self.index + band,
            windows: self.windows(),
            start: usize::from(edge[0]),
            end: usize::from(edge[1]),
        })
    }
}

pub(crate) struct Band {
    pub(crate) index: usize,
    windows: core::ops::Range<usize>,
    start: usize,
    end: usize,
}

impl Band {
    pub(crate) fn coefficients(&self) -> impl Iterator<Item = core::ops::Range<usize>> {
        self.windows.clone().map(|window| {
            let offset = window * 128;
            offset + self.start..offset + self.end
        })
    }
}

impl Default for IcsInfo {
    fn default() -> Self {
        IcsInfo {
            window_sequence: WindowSequence::OnlyLong,
            window_shape: WindowShape::Sine,
            max_sfb: 0,
            num_windows: 1,
            num_window_groups: 1,
            window_group_len: [1, 0, 0, 0, 0, 0, 0, 0],
            predictor_reset_group: None,
            prediction_used: [false; 41],
            ltp: [None; 2],
            swb: swb_long(4),
            num_swb: 49,
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
#[repr(u8)]
#[cfg_attr(test, derive(PartialEq))]
enum Direction {
    #[default]
    Upward = 0,
    Downward = 1,
}

#[derive(Debug, Clone, Copy, Default)]
#[cfg_attr(test, derive(PartialEq))]
struct TnsFilter {
    length: u8,
    order: u8,
    direction: Direction,
    lpc: [f32; 21],
}

#[derive(Debug, Clone, Copy, Default)]
#[cfg_attr(test, derive(PartialEq))]
pub(crate) struct Tns {
    n_filt: [u8; 8],
    filt: [[TnsFilter; 3]; 8],
}

/// One decoded channel of a syntactic element for the current frame.
#[derive(Debug)]
#[cfg_attr(test, derive(PartialEq))]
pub(crate) struct ChannelData {
    pub(crate) info: IcsInfo,
    pub(crate) global_gain: u8,
    /// band_type[g * MAX_SFB + sfb]
    pub(crate) band_type: [BandType; 8 * MAX_SFB],
    /// scalefactor / intensity position / noise energy per band
    pub(crate) sf: [i32; 8 * MAX_SFB],
    pub(crate) tns: Option<Tns>,
    pub(crate) coef: [f32; 1024],
    /// quantised values, only kept for frames with pulse data
    pub(crate) qbuf: [i32; 1024],
}

impl ChannelData {
    pub(crate) fn new() -> ChannelData {
        ChannelData {
            info: IcsInfo::default(),
            global_gain: 0,
            band_type: [BandType::Zero; 8 * MAX_SFB],
            sf: [0; 8 * MAX_SFB],
            tns: None,
            coef: [0.0; 1024],
            qbuf: [0; 1024],
        }
    }
}

/// Shared decode context for the core.
pub(crate) struct CoreCfg {
    pub(crate) aot: ObjectType,
    pub(crate) frequency_index: usize,
}

fn pow43_table() -> &'static [f32] {
    static T: LazyLock<Vec<f32>> = LazyLock::new(|| {
        (0..8192)
            .map(|i| (i as f64).powf(4.0 / 3.0) as f32)
            .collect()
    });
    &T
}

/// 2^((i - 300) / 4) for i in 0..600: covers scalefactors, noise energies and IS positions.
fn pow2_quarter_table() -> &'static [f32; 600] {
    static T: LazyLock<[f32; 600]> =
        LazyLock::new(|| std::array::from_fn(|i| 2f64.powf((i as f64 - 300.0) / 4.0) as f32));
    &T
}

/// 2^(i / 4), clamped to the table.
#[inline(always)]
fn quarter(table: &[f32; 600], i: i32) -> f32 {
    table[(i + 300).clamp(0, 599) as usize]
}

/// 2^(i / 4), for i in -300..300.
pub(crate) fn pow2_quarter(i: i32) -> f32 {
    quarter(pow2_quarter_table(), i)
}

pub(crate) fn parse_ics_info(
    br: &mut CachedBitReader<'_>,
    cfg: &CoreCfg,
    common_window: bool,
    info: &mut IcsInfo,
) -> Result<()> {
    if br.bit() {
        return Err(DecodeError::Invalid("ics_reserved_bit"));
    }
    info.window_sequence = WindowSequence::from_bits(br.read(2));
    info.window_shape = if br.bit() {
        WindowShape::KaiserBessel
    } else {
        WindowShape::Sine
    };
    info.predictor_reset_group = None;
    info.ltp = [None; 2];
    if info.window_sequence == WindowSequence::EightShort {
        info.max_sfb = br.read(4) as usize;
        let grouping = br.read(7);
        info.num_windows = 8;
        info.num_window_groups = 1;
        info.window_group_len = [1, 0, 0, 0, 0, 0, 0, 0];
        for i in 0..7 {
            if grouping & (1 << (6 - i)) != 0 {
                info.window_group_len[info.num_window_groups - 1] += 1;
            } else {
                info.num_window_groups += 1;
                info.window_group_len[info.num_window_groups - 1] = 1;
            }
        }
        info.swb = swb_short(cfg.frequency_index);
    } else {
        info.max_sfb = br.read(6) as usize;
        info.num_windows = 1;
        info.num_window_groups = 1;
        info.window_group_len = [1, 0, 0, 0, 0, 0, 0, 0];
        info.swb = swb_long(cfg.frequency_index);
        if br.bit() {
            match cfg.aot {
                ObjectType::Main => {
                    if br.bit() {
                        let group = br.read(5) as u8;
                        info.predictor_reset_group = NonZeroU8::new(group);
                        if group == 0 || group > 30 {
                            return Err(DecodeError::Invalid("predictor_reset_group_number"));
                        }
                    }
                    let n = info.max_sfb.min(PRED_SFB_MAX[cfg.frequency_index] as usize);
                    let (used, rest) = info.prediction_used.split_at_mut(n);
                    for u in used {
                        *u = br.bit();
                    }
                    rest.fill(false);
                }
                ObjectType::Ltp => {
                    for ltp in &mut info.ltp[..1 + usize::from(common_window)] {
                        if br.bit() {
                            *ltp = Some(parse_ltp(br, info.max_sfb));
                        }
                    }
                }
                ObjectType::Lc => return Err(DecodeError::Invalid("predictor_data_present in LC")),
            }
        } else if cfg.aot == ObjectType::Main {
            info.prediction_used.fill(false);
        }
    }
    info.num_swb = info.swb.len() - 1;
    if info.max_sfb > info.num_swb {
        return Err(DecodeError::Invalid("max_sfb"));
    }
    Ok(())
}

fn parse_ltp(br: &mut CachedBitReader<'_>, max_sfb: usize) -> Ltp {
    let lag = br.read(11) as u16;
    let coef = br.read(3) as u8;
    let mut long_used = [false; MAX_LTP_LONG_SFB];
    long_used[..max_sfb.min(MAX_LTP_LONG_SFB)].fill_with(|| br.bit());
    Ltp {
        lag,
        coef,
        long_used,
    }
}

/// Reads an individual channel stream, with shared window information for a channel pair.
pub(crate) fn parse_ics(
    br: &mut CachedBitReader<'_>,
    cfg: &CoreCfg,
    common_window: bool,
    ch: &mut ChannelData,
    random: &mut u32,
) -> Result<()> {
    ch.global_gain = br.read(8) as u8;
    if !common_window {
        let mut info = ch.info;
        parse_ics_info(br, cfg, false, &mut info)?;
        ch.info = info;
    }
    parse_section_data(br, ch)?;
    parse_scalefactors(br, ch)?;
    let mut pulse = [Pulse::default(); 4];
    let mut npulse = 0;
    if br.bit() {
        if ch.info.window_sequence == WindowSequence::EightShort {
            return Err(DecodeError::Invalid("pulse data in short window"));
        }
        npulse = br.read(2) as usize + 1;
        let start = br.read(6) as usize;
        if start >= ch.info.num_swb {
            return Err(DecodeError::Invalid("pulse_start_sfb"));
        }
        let mut k = ch.info.swb[start] as usize;
        for p in pulse.iter_mut().take(npulse) {
            k += br.read(5) as usize;
            if k >= 1024 {
                return Err(DecodeError::Invalid("pulse offset"));
            }
            *p = Pulse {
                bin: k,
                amplitude: br.read(4) as i32,
            };
        }
    }
    if br.bit() {
        parse_tns(br, cfg, &ch.info, ch.tns.get_or_insert_default())?;
    } else {
        ch.tns = None;
    }
    if br.bit() {
        return Err(DecodeError::Unsupported(Feature::SsrGainControl));
    }
    decode_spectrum(br, ch, &pulse[..npulse], random)?;
    if br.overrun() {
        return Err(DecodeError::Invalid("channel stream overrun"));
    }
    Ok(())
}

fn parse_section_data(br: &mut CachedBitReader<'_>, ch: &mut ChannelData) -> Result<()> {
    let info = &ch.info;
    let (bits, esc) = if info.window_sequence == WindowSequence::EightShort {
        (3, 7)
    } else {
        (5, 31)
    };
    for g in 0..info.num_window_groups {
        let mut k = 0usize;
        while k < info.max_sfb {
            let cb = BandType::read(br)?;
            let mut len = 0usize;
            loop {
                let inc = br.read(bits) as usize;
                len += inc;
                if inc != esc {
                    break;
                }
                if br.overrun() {
                    return Err(DecodeError::Invalid("section data overrun"));
                }
            }
            if k + len > info.max_sfb {
                return Err(DecodeError::Invalid("section length"));
            }
            for sfb in k..k + len {
                ch.band_type[g * MAX_SFB + sfb] = cb;
            }
            k += len;
            if br.overrun() {
                return Err(DecodeError::Invalid("section data overrun"));
            }
        }
        for sfb in info.max_sfb..MAX_SFB {
            ch.band_type[g * MAX_SFB + sfb] = BandType::Zero;
        }
    }
    Ok(())
}

fn parse_scalefactors(br: &mut CachedBitReader<'_>, ch: &mut ChannelData) -> Result<()> {
    let vlc = &books().scalefactor;
    let mut sf = ch.global_gain as i32;
    let mut is_pos = 0i32;
    let mut noise = ch.global_gain as i32 - 90;
    let mut noise_pcm = true;
    for group in ch.info.groups() {
        for i in group.indices() {
            match ch.band_type[i] {
                BandType::Zero => ch.sf[i] = 0,
                BandType::Intensity | BandType::IntensityInverted => {
                    let d = vlc
                        .decode(br)
                        .ok_or(DecodeError::Invalid("scalefactor code"))?
                        as i32
                        - 60;
                    is_pos += d;
                    ch.sf[i] = is_pos;
                }
                BandType::Noise => {
                    if noise_pcm {
                        noise_pcm = false;
                        noise += br.read(9) as i32 - 256;
                    } else {
                        let d = vlc
                            .decode(br)
                            .ok_or(DecodeError::Invalid("scalefactor code"))?
                            as i32
                            - 60;
                        noise += d;
                    }
                    ch.sf[i] = noise;
                }
                _ => {
                    let d = vlc
                        .decode(br)
                        .ok_or(DecodeError::Invalid("scalefactor code"))?
                        as i32
                        - 60;
                    sf += d;
                    if !(0..=255).contains(&sf) {
                        return Err(DecodeError::Invalid("scalefactor out of range"));
                    }
                    ch.sf[i] = sf;
                }
            }
        }
    }
    Ok(())
}

fn parse_tns(
    br: &mut CachedBitReader<'_>,
    cfg: &CoreCfg,
    info: &IcsInfo,
    tns: &mut Tns,
) -> Result<()> {
    let short = info.window_sequence == WindowSequence::EightShort;
    let (nf_bits, len_bits, ord_bits, max_order) = if short {
        (1, 4, 3, 7u8)
    } else {
        (2, 6, 5, if cfg.aot == ObjectType::Main { 20 } else { 12 })
    };
    for w in 0..info.num_windows {
        let n = br.read(nf_bits) as u8;
        tns.n_filt[w] = n;
        if n == 0 {
            continue;
        }
        let coef_res = br.read(1);
        for flt in &mut tns.filt[w][..n as usize] {
            flt.length = br.read(len_bits) as u8;
            flt.order = br.read(ord_bits) as u8;
            if flt.order > max_order {
                return Err(DecodeError::Invalid("TNS order"));
            }
            if flt.order > 0 {
                flt.direction = if br.bit() {
                    Direction::Downward
                } else {
                    Direction::Upward
                };
                let compress = br.read(1);
                let coef_bits = coef_res + 3 - compress;
                let mut tmp = [0f32; 20];
                let res_bits = coef_res + 3;
                let iqfac = ((1u32 << (res_bits - 1)) as f64 - 0.5) / (std::f64::consts::PI / 2.0);
                let iqfac_m =
                    ((1u32 << (res_bits - 1)) as f64 + 0.5) / (std::f64::consts::PI / 2.0);
                for t in tmp.iter_mut().take(flt.order as usize) {
                    let raw = br.read(coef_bits) as i32;
                    let v = (raw << (32 - coef_bits)) >> (32 - coef_bits);
                    let v = v as f64;
                    *t = (v / if v >= 0.0 { iqfac } else { iqfac_m }).sin() as f32;
                }
                // reflection coefficients -> LPC (step-up)
                let ord = flt.order as usize;
                let mut a = [0f32; 21];
                a[0] = 1.0;
                for m in 1..=ord {
                    let mut b = [0f32; 21];
                    for i in 1..m {
                        b[i] = tmp[m - 1].mul_add(a[m - i], a[i]);
                    }
                    a[1..m].copy_from_slice(&b[1..m]);
                    a[m] = tmp[m - 1];
                }
                flt.lpc = a;
            }
        }
    }
    Ok(())
}

/// Advances the PNS random state and returns the next signed noise value.
#[inline(always)]
pub(crate) fn lcg(state: &mut u32) -> i32 {
    *state = state.wrapping_mul(1664525).wrapping_add(1013904223);
    *state as i32
}

/// Negate the non-zero entries of `v` whose sign bit (MSB first, one per non-zero value,
/// following the codeword) is set. Branch-free: sign bits are data, not control flow.
#[inline(always)]
fn read_signs_f32(br: &mut CachedBitReader<'_>, v: &mut [f32]) {
    let bits = br.peek32();
    let mut used = 0u32;
    for x in v.iter_mut() {
        // unsigned codebooks: values are +0.0 or positive
        let nz = (x.to_bits() != 0) as u32;
        let sign = ((bits << used) >> 31) & nz;
        *x = f32::from_bits(x.to_bits() ^ (sign << 31));
        used += nz;
    }
    br.skip(used as usize);
}

#[inline(always)]
fn read_signs_i32(br: &mut CachedBitReader<'_>, v: &mut [i32]) {
    let bits = br.peek32();
    let mut used = 0u32;
    for x in v.iter_mut() {
        let nz = (*x != 0) as u32;
        let sign = (((bits << used) >> 31) & nz) as i32;
        *x = (*x ^ -sign) + sign;
        used += nz;
    }
    br.skip(used as usize);
}

/// sign(v) |v|^(4/3) for v in -16..=16 (index v + 16).
fn pow43_signed() -> &'static [f32; 33] {
    static T: LazyLock<[f32; 33]> = LazyLock::new(|| {
        let p = pow43_table();
        std::array::from_fn(|i| if i < 16 { -p[16 - i] } else { p[i - 16] })
    });
    &T
}

/// One band of an N-tuple codebook without escapes, decoded and inverse quantised.
#[inline(always)]
fn band<const N: usize, const UNSIGNED: bool>(
    br: &mut CachedBitReader<'_>,
    book: &SpectralBook,
    p43: &[f32; 33],
    gain: f32,
    out: &mut [f32],
) -> Result<()> {
    for o in out.chunks_exact_mut(N) {
        let e = book.fast[(br.peek32() >> (32 - FAST_BITS)) as usize];
        if e != 0 {
            br.skip((e & 63) as usize);
            for i in 0..N {
                o[i] = p43[(fast_field(e, i) + 16) as usize & 31] * gain;
            }
            continue;
        }
        let sym = book
            .vlc
            .decode(br)
            .ok_or(DecodeError::Invalid("spectral code"))? as usize;
        let mut v = [0f32; N];
        v.copy_from_slice(&book.fvalues[sym][..N]);
        if UNSIGNED {
            read_signs_f32(br, &mut v);
        }
        for i in 0..N {
            o[i] = v[i] * gain;
        }
    }
    Ok(())
}

/// Escape sequence of codebook 11 for a value of magnitude 16.
#[inline(always)]
fn escape(br: &mut CachedBitReader<'_>, v: i32) -> Result<i32> {
    if v != 16 && v != -16 {
        return Ok(v);
    }
    let mut nbits = 4u32;
    while br.bit() {
        nbits += 1;
        if nbits > 12 {
            return Err(DecodeError::Invalid("escape sequence"));
        }
    }
    let e = (1i32 << nbits) + br.read(nbits) as i32;
    Ok(if v < 0 { -e } else { e })
}

#[inline(always)]
fn dequant(q: i32, pow43: &[f32], gain: f32) -> f32 {
    let a = q.unsigned_abs() as usize;
    let v = if a < 8192 {
        pow43[a]
    } else {
        (a as f32).powf(4.0 / 3.0)
    };
    if q < 0 { -v * gain } else { v * gain }
}

/// One band of codebook 11 (pairs, unsigned, escapes), decoded and inverse quantised.
#[inline(always)]
fn band_esc(
    br: &mut CachedBitReader<'_>,
    book: &SpectralBook,
    gain: f32,
    pow43: &[f32],
    out: &mut [f32],
) -> Result<()> {
    for o in out.chunks_exact_mut(2) {
        let e = book.fast[(br.peek32() >> (32 - FAST_BITS)) as usize];
        let mut q = if e != 0 {
            br.skip((e & 63) as usize);
            [fast_field(e, 0), fast_field(e, 1)]
        } else {
            let sym = book
                .vlc
                .decode(br)
                .ok_or(DecodeError::Invalid("spectral code"))? as usize;
            let vals = book.values[sym];
            let mut q = [vals[0] as i32, vals[1] as i32];
            read_signs_i32(br, &mut q);
            q
        };
        q[0] = escape(br, q[0])?;
        q[1] = escape(br, q[1])?;
        o[0] = dequant(q[0], pow43, gain);
        o[1] = dequant(q[1], pow43, gain);
    }
    Ok(())
}

/// One band decoded to quantised integers (used when pulse data follows).
#[inline(always)]
fn band_int(
    br: &mut CachedBitReader<'_>,
    book: &SpectralBook,
    esc: bool,
    out: &mut [i32],
) -> Result<()> {
    let n = if book.quad { 4 } else { 2 };
    for o in out.chunks_exact_mut(n) {
        let sym = book
            .vlc
            .decode(br)
            .ok_or(DecodeError::Invalid("spectral code"))? as usize;
        let vals = book.values[sym];
        for i in 0..n {
            o[i] = vals[i] as i32;
        }
        // sign bits for all non-zero values follow the codeword, then the escapes
        if book.unsigned {
            read_signs_i32(br, o);
        }
        if esc {
            o[0] = escape(br, o[0])?;
            o[1] = escape(br, o[1])?;
        }
    }
    Ok(())
}

/// An increment to the magnitude of one quantised spectral coefficient.
#[derive(Clone, Copy, Default)]
struct Pulse {
    bin: usize,
    amplitude: i32,
}

/// The spectral data of one channel, decoded and inverse quantised into `ch.coef`;
/// every coefficient no band codes is zero.
fn decode_spectrum(
    br: &mut CachedBitReader<'_>,
    ch: &mut ChannelData,
    pulse: &[Pulse],
    random: &mut u32,
) -> Result<()> {
    // A copy of the reader that no other reference reaches, so that its state can stay in
    // registers through the band loops.
    let mut reader = *br;
    let decoded = decode_bands(&mut reader, ch, pulse, random);
    *br = reader;
    if decoded.is_err() {
        ch.coef.fill(0.0);
    }
    decoded
}

// Sharing this coefficient walk adds 0.749% instructions on configured AAC surround.
fn decode_bands(
    br: &mut CachedBitReader<'_>,
    ch: &mut ChannelData,
    pulse: &[Pulse],
    random: &mut u32,
) -> Result<()> {
    let bk = books();
    let pow43 = pow43_table();
    let p43 = pow43_signed();
    let quarters = pow2_quarter_table();
    let info = &ch.info;
    let swb = info.swb;
    let window_len = 1024 / info.num_windows;
    let coded_end = swb[info.max_sfb] as usize;
    let coef = &mut ch.coef[..];
    // pulse data modifies the quantised integers: only then keep them before dequantisation
    // (only bands with a spectral codebook are read back, so no clearing is needed)
    let need_int = !pulse.is_empty();
    let qbuf = &mut ch.qbuf[..];
    let mut win = 0usize;
    for g in 0..info.num_window_groups {
        let glen = info.window_group_len[g] as usize;
        for sfb in 0..info.max_sfb {
            let bi = g * MAX_SFB + sfb;
            let cb = ch.band_type[bi];
            let start = swb[sfb] as usize;
            let end = swb[sfb + 1] as usize;
            let width = end - start;
            match cb {
                BandType::Zero | BandType::Intensity | BandType::IntensityInverted => {
                    for w in win..win + glen {
                        let off = w * 128 + start;
                        coef[off..off + width].fill(0.0);
                    }
                }
                BandType::Noise => {
                    let scale0 = quarter(quarters, ch.sf[bi]);
                    for w in win..win + glen {
                        let off = w * 128 + start;
                        let band = &mut coef[off..off + width];
                        let mut energy = 0f32;
                        for v in band.iter_mut() {
                            let r = lcg(random) as f32;
                            *v = r;
                            energy += r * r;
                        }
                        let scale = scale0 / energy.sqrt();
                        for v in band.iter_mut() {
                            *v *= scale;
                        }
                    }
                }
                _ => {
                    let book = &bk.spectral[cb as usize - 1];
                    let gain = quarter(quarters, ch.sf[bi] - 100);
                    for w in win..win + glen {
                        let off = w * 128 + start;
                        if need_int {
                            band_int(
                                br,
                                book,
                                cb == BandType::Escape,
                                &mut qbuf[off..off + width],
                            )?;
                            continue;
                        }
                        let out = &mut coef[off..off + width];
                        match cb as u8 {
                            1 | 2 => band::<4, false>(br, book, p43, gain, out)?,
                            3 | 4 => band::<4, true>(br, book, p43, gain, out)?,
                            5 | 6 => band::<2, false>(br, book, p43, gain, out)?,
                            7..=10 => band::<2, true>(br, book, p43, gain, out)?,
                            _ => band_esc(br, book, gain, pow43, out)?,
                        }
                    }
                }
            }
            if br.overrun() {
                return Err(DecodeError::Invalid("spectral data overrun"));
            }
        }
        for w in win..win + glen {
            coef[w * 128 + coded_end..w * 128 + window_len].fill(0.0);
        }
        win += glen;
    }
    if need_int {
        for &Pulse {
            bin: k,
            amplitude: amp,
        } in pulse
        {
            let q = &mut qbuf[k];
            if *q > 0 {
                *q += amp;
            } else {
                *q -= amp;
            }
        }
        for sfb in 0..info.max_sfb {
            let cb = ch.band_type[sfb];
            if cb.is_spectral() {
                let gain = quarter(quarters, ch.sf[sfb] - 100);
                for k in swb[sfb] as usize..swb[sfb + 1] as usize {
                    coef[k] = dequant(qbuf[k], pow43, gain);
                }
            }
        }
    }
    Ok(())
}

/// M/S stereo (ISO/IEC 14496-3 4.6.8.1). `mask[g*MAX_SFB+sfb]`.
pub(crate) fn apply_ms(l: &mut ChannelData, r: &mut ChannelData, mask: &[bool]) {
    for group in l.info.groups() {
        for band in group.bands() {
            let index = band.index;
            if !mask[index] || !l.band_type[index].permits_ms() || !r.band_type[index].permits_ms()
            {
                continue;
            }
            for range in band.coefficients() {
                let (left, right) = (&mut l.coef[range.clone()], &mut r.coef[range]);
                for (mid, side) in left.iter_mut().zip(right) {
                    let m = *mid;
                    let s = *side;
                    *mid = m + s;
                    *side = m - s;
                }
            }
        }
    }
}

/// Perceptual noise substitution in a channel pair: a band coded as noise in both
/// channels whose M/S flag is set takes the left channel's noise vector at the right
/// channel's own energy, so the two channels are correlated.
pub(crate) fn correlate_noise(l: &ChannelData, r: &mut ChannelData, mask: &[bool]) {
    for group in r.info.groups() {
        for band in group.bands() {
            let i = band.index;
            if !mask[i] || l.band_type[i] != BandType::Noise || r.band_type[i] != BandType::Noise {
                continue;
            }
            let scale = pow2_quarter(r.sf[i] - l.sf[i]);
            for range in band.coefficients() {
                for (right, &left) in r.coef[range.clone()].iter_mut().zip(&l.coef[range]) {
                    *right = left * scale;
                }
            }
        }
    }
}

/// Intensity stereo. `inverted` holds the per-band M/S flags when the element codes
/// them one by one; only then do they invert a band's sign.
pub(crate) fn apply_intensity(l: &ChannelData, r: &mut ChannelData, inverted: Option<&[bool]>) {
    for group in r.info.groups() {
        for band in group.bands() {
            let i = band.index;
            let sign = match r.band_type[i] {
                BandType::Intensity => 1.0,
                BandType::IntensityInverted => -1.0,
                _ => continue,
            };
            let sign = if inverted.is_some_and(|mask| mask[i]) {
                -sign
            } else {
                sign
            };
            let scale = sign * pow2_quarter(-r.sf[i]);
            for range in band.coefficients() {
                for (right, &left) in r.coef[range.clone()].iter_mut().zip(&l.coef[range]) {
                    *right = left * scale;
                }
            }
        }
    }
}

/// TNS synthesis filtering (ISO/IEC 14496-3 4.6.9.3) of the channel spectrum.
pub(crate) fn apply_tns(ch: &mut ChannelData, cfg: &CoreCfg) {
    if let Some(tns) = &ch.tns {
        tns_filter::<true>(tns, &ch.info, cfg, &mut ch.coef);
    }
}

/// All-pole (synthesis) or all-zero (analysis, used by LTP) TNS filtering of `coef`.
/// Each filter tap uses fused multiply-add.
#[inline(never)] // Keep the order-dependent recurrence outside the channel parser.
pub(crate) fn tns_filter<const ALL_POLE: bool>(
    tns: &Tns,
    info: &IcsInfo,
    cfg: &CoreCfg,
    coef: &mut [f32],
) {
    let short = info.window_sequence == WindowSequence::EightShort;
    let max_bands = if short {
        TNS_MAX_BANDS_SHORT[cfg.frequency_index]
    } else {
        TNS_MAX_BANDS_LONG[cfg.frequency_index]
    } as usize;
    let mb = max_bands.min(info.max_sfb);
    for w in 0..info.num_windows {
        let mut bottom = info.num_swb;
        for flt in &tns.filt[w][..tns.n_filt[w] as usize] {
            let top = bottom;
            bottom = top.saturating_sub(flt.length as usize);
            let order = flt.order as usize;
            if order == 0 {
                continue;
            }
            let start = info.swb[bottom.min(mb)] as usize;
            let end = info.swb[top.min(mb)] as usize;
            if end <= start {
                continue;
            }
            let spec = &mut coef[w * 128..w * 128 + if short { 128 } else { 1024 }];
            let mut state = [0f32; 20];
            let size = end - start;
            let lpc = &flt.lpc;
            for i in 0..size {
                let k = match flt.direction {
                    Direction::Upward => start + i,
                    Direction::Downward => end - 1 - i,
                };
                let x = spec[k];
                let mut y = x;
                for j in 0..order {
                    let tap = if ALL_POLE { -state[j] } else { state[j] };
                    y = tap.mul_add(lpc[j + 1], y);
                }
                for j in (1..order).rev() {
                    state[j] = state[j - 1];
                }
                state[0] = if ALL_POLE { y } else { x };
                spec[k] = y;
            }
        }
    }
}
