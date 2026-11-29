//! Subframe side information and audio data arrays shared by the core and XCh channel
//! sets (ETSI TS 102 114 clauses 5.5, 5.6, 6.4.4; inverse ADPCM C.3.3; joint intensity
//! C.3.4; block codes C.3.2).

use crate::DecodeError;
use crate::books;
use crate::header::{LfeInterpolation, MAX_SET_CH, SetHeader};
use crate::tables::{JOINT_SCALE, SCALE_6BIT, SCALE_7BIT, STEP_LOSSLESS, STEP_LOSSY};
use crate::vq::{ADPCM_VQ, HF_VQ};
use triergon_bitstream::CachedBitReader as BitReader;
use triergon_codec::{Budget, BudgetVec, Error};

/// ADPCM history length (NumADPCMCoeff).
pub(crate) const HIST: usize = 4;
/// Maximum subband samples per frame (NBLKS + 1 <= 128).
pub(crate) const MAX_T: usize = 128;

/// Frame-long subband sample storage: `slots x bands` rows of `stride` floats. The first
/// `HIST` floats of a row hold the ADPCM history (the previous frame's last samples).
/// Rows are sized for the longest frame and the most slots seen so far (most streams use
/// 16 samples per band, a small fraction of the 128 the syntax allows).
#[derive(Debug)]
pub(crate) struct SubBuf {
    data: BudgetVec<f32>,
    slots: usize,
    bands: usize,
    stride: usize,
    /// Last `HIST` reconstructed samples of every row, saved before synthesis-side
    /// in-place processing (sum/difference, down-mix removal, X96 recombination).
    saved: BudgetVec<f32>,
}

impl SubBuf {
    /// Rows for up to `slots` slots of `bands` bands, allocated by the first frame.
    pub(crate) fn new(budget: &Budget, slots: usize, bands: usize) -> Self {
        Self {
            data: BudgetVec::new(budget),
            slots,
            bands,
            stride: HIST,
            saved: BudgetVec::new(budget),
        }
    }

    /// Room for `slots` slots of frames with `samples` subband samples. A longer frame
    /// changes the row layout, which is only valid before any row of the frame is
    /// written (the first `start_frame` of a frame); more slots only append rows.
    /// A refused charge changes nothing.
    fn reserve(&mut self, slots: usize, samples: usize) -> Result<(), Error> {
        if self.saved.is_empty() {
            return self.reserve_initial(slots, samples);
        }
        self.reserve_data(slots, samples)
    }

    #[cold]
    fn reserve_initial(&mut self, slots: usize, samples: usize) -> Result<(), Error> {
        let history =
            BudgetVec::try_filled(self.saved.budget(), 0.0, self.slots * self.bands * HIST)?;
        self.reserve_data(slots, samples)?;
        self.saved = history;
        Ok(())
    }

    fn reserve_data(&mut self, slots: usize, samples: usize) -> Result<(), Error> {
        let stride = self.stride.max(HIST + samples.min(MAX_T));
        let len = (slots * self.bands * stride).max(self.data.len() / self.stride * stride);
        if stride != self.stride || len > self.data.len() {
            self.data.try_resize(len, 0.0)?;
            self.stride = stride;
        }
        Ok(())
    }

    #[inline(always)]
    pub(crate) fn row_mut(&mut self, slot: usize, band: usize) -> &mut [f32] {
        let o = (slot * self.bands + band) * self.stride;
        &mut self.data[o..o + self.stride]
    }

    /// Rows `band` of two distinct slots.
    #[inline(always)]
    pub(crate) fn row_pair_mut(
        &mut self,
        slot_a: usize,
        slot_b: usize,
        band: usize,
    ) -> (&mut [f32], &mut [f32]) {
        let stride = self.stride;
        let a = (slot_a * self.bands + band) * stride;
        let b = (slot_b * self.bands + band) * stride;
        if a < b {
            let (lo, hi) = self.data.split_at_mut(b);
            (&mut lo[a..a + stride], &mut hi[..stride])
        } else {
            let (lo, hi) = self.data.split_at_mut(a);
            (&mut hi[..stride], &mut lo[b..b + stride])
        }
    }

    #[inline(always)]
    pub(crate) fn row(&self, slot: usize, band: usize) -> &[f32] {
        let o = (slot * self.bands + band) * self.stride;
        &self.data[o..o + self.stride]
    }

    /// Start a frame: load the saved history into the rows, or clear it.
    pub(crate) fn start_frame(
        &mut self,
        slots: core::ops::Range<usize>,
        samples: usize,
        keep: bool,
    ) -> Result<(), Error> {
        self.reserve(slots.end, samples)?;
        for (row, hist) in self.rows_and_history(slots) {
            if keep {
                row[..HIST].copy_from_slice(hist);
            } else {
                row[..HIST].fill(0.0);
            }
        }
        Ok(())
    }

    /// Save the last `HIST` samples of a frame of `len` samples as the next history.
    pub(crate) fn save_history(&mut self, slots: core::ops::Range<usize>, len: usize) {
        for (row, hist) in self.rows_and_history(slots) {
            hist.copy_from_slice(&row[len..len + HIST]);
        }
    }

    #[inline]
    fn rows_and_history(
        &mut self,
        slots: core::ops::Range<usize>,
    ) -> impl Iterator<Item = (&mut [f32], &mut [f32; HIST])> {
        let stride = self.stride;
        let start = slots.start * self.bands;
        let end = slots.end * self.bands;
        let rows = self.data[start * stride..end * stride].chunks_exact_mut(stride);
        let (history, _) = self.saved[start * HIST..end * HIST].as_chunks_mut::<HIST>();
        rows.zip(history)
    }
}

/// Saturate a reconstructed subband sample to the 24-bit range.
///
/// Not specified by ETSI TS 102 114; FFmpeg (the reference) saturates dequantized and
/// ADPCM-reconstructed subband samples at [-2^23, 2^23 - 1] (observed with the
/// `scalehigh` and `adpcm_ovf` synthetic streams).
#[inline]
pub(crate) fn sat24(v: f32) -> f32 {
    v.clamp(-8_388_608.0, 8_388_607.0)
}

/// Per-subframe side information of a channel set.
#[derive(Debug)]
pub(crate) struct SideInfo {
    pub prediction: [[bool; 32]; MAX_SET_CH],
    pub predictors: [[u16; 32]; MAX_SET_CH],
    pub allocation: [[u8; 32]; MAX_SET_CH],
    pub transitions: [[u8; 32]; MAX_SET_CH],
    pub scale: [[[f32; 2]; 32]; MAX_SET_CH],
    pub joint_scale: [[f32; 32]; MAX_SET_CH],
}

impl SideInfo {
    pub(crate) fn new() -> Self {
        Self {
            prediction: [[false; 32]; MAX_SET_CH],
            predictors: [[0; 32]; MAX_SET_CH],
            allocation: [[0; 32]; MAX_SET_CH],
            transitions: [[0; 32]; MAX_SET_CH],
            scale: [[[0.0; 2]; 32]; MAX_SET_CH],
            joint_scale: [[0.0; 32]; MAX_SET_CH],
        }
    }
}

/// Per-frame parameters that apply to every subframe of a channel set.
#[derive(Clone, Copy)]
pub(crate) struct SubframeParams {
    pub nssc: usize,
    pub sync_each_subsubframe: bool,
    pub crc_present: bool,
    pub lossless: bool,
    /// Core only: DYNF present (RANGE read after the joint scale factors).
    pub dynamic_range_present: bool,
    /// Core only: LFF (decimated LFE samples read after the high-frequency VQ).
    pub lfe_mode: LfeInterpolation,
}

/// Reads a cumulative scale-book index or its uncoded absolute form.
#[inline]
pub(crate) fn read_scale_index<const X96: bool>(
    br: &mut BitReader<'_>,
    book: u8,
    sum: &mut i32,
) -> i32 {
    match book {
        0..=4 => *sum += books::SCALE_BOOKS[usize::from(book)].decode(br),
        5 => *sum = br.read(6) as i32,
        _ => *sum = br.read(if X96 { 6 } else { 7 }) as i32,
    }
    *sum
}

/// Looks up the core scale table selected by the book, or the X96 6-bit table.
#[inline]
pub(crate) fn scale_value<const X96: bool>(book: u8, index: i32) -> Result<f32, DecodeError> {
    let index = index as usize;
    let value = if !X96 && book == 6 {
        SCALE_7BIT[..125]
            .get(index)
            .ok_or(DecodeError::Invalid("7-bit scale factor index"))?
    } else {
        SCALE_6BIT[..63]
            .get(index)
            .ok_or(DecodeError::Invalid(if X96 {
                "X96 scale factor index"
            } else {
                "6-bit scale factor index"
            }))?
    };
    Ok(*value as f32)
}

/// Decode one subframe of a channel set into `buf` rows `slot0 + ch`, samples
/// `t0 .. t0 + nssc * 8` (relative to the row's sample area).
#[expect(
    clippy::too_many_arguments,
    reason = "the channel set's header, side information and state, borrowed field by field"
)]
pub(crate) fn decode_subframe(
    br: &mut BitReader<'_>,
    hdr: &SetHeader,
    side: &mut SideInfo,
    p: &SubframeParams,
    buf: &mut SubBuf,
    slot0: usize,
    t0: usize,
    lfe: Option<&mut [f32]>,
    band_counts: &[u8; 8],
) -> Result<(), DecodeError> {
    read_side_information(br, hdr, side, p, slot0, band_counts)?;
    read_audio_arrays(br, hdr, side, p, buf, slot0, t0, lfe)?;
    apply_joint(
        &hdr.joint_sources[..hdr.channels],
        &side.joint_scale,
        buf,
        slot0,
        HIST + t0..HIST + t0 + p.nssc * 8,
        |slot| usize::from(band_counts[slot]),
    );
    Ok(())
}

/// Reads prediction flags followed by predictor vector indices in channel order.
#[inline(always)]
pub(crate) fn read_prediction<const BANDS: usize>(
    br: &mut BitReader<'_>,
    modes: &mut [[bool; BANDS]],
    vectors: &mut [[u16; BANDS]],
    first: usize,
    end: impl Fn(usize) -> usize,
) {
    for (ch, row) in modes.iter_mut().enumerate() {
        let end = end(ch);
        row.fill(false);
        for mode in &mut row[first..end.max(first)] {
            *mode = br.bit();
        }
    }
    for (ch, (modes, row)) in modes.iter().zip(vectors).enumerate() {
        for band in first..end(ch) {
            if modes[band] {
                row[band] = br.read(12) as u16;
            }
        }
    }
}

/// Reads the core subframe side information (Table 5-28).
#[inline(always)]
fn read_side_information(
    br: &mut BitReader<'_>,
    hdr: &SetHeader,
    side: &mut SideInfo,
    p: &SubframeParams,
    slot0: usize,
    band_counts: &[u8; 8],
) -> Result<(), DecodeError> {
    let channels = hdr.channels;
    // JOINX counts channels globally (core channels first, then extension channels);
    // the source must precede the joint channel (Table 5-22).
    for ch in 0..channels {
        let j = hdr.joint_sources[ch] as usize;
        if j > slot0 + ch {
            return Err(DecodeError::Invalid("JOINX source channel"));
        }
    }
    let nssc = p.nssc;
    read_prediction(
        br,
        &mut side.prediction[..channels],
        &mut side.predictors[..channels],
        0,
        |ch| usize::from(hdr.coded_bands[ch]),
    );
    for ch in 0..channels {
        let sel = hdr.allocation_books[ch];
        let nvq = (hdr.first_vq_band[ch] as usize).min(32);
        side.allocation[ch] = [0; 32];
        for n in 0..nvq {
            let a = match sel {
                0..=4 => books::ABITS_BOOKS[sel as usize].decode(br) as u32,
                5 => br.read(4),
                _ => br.read(5),
            };
            if a > 26 {
                return Err(DecodeError::Invalid("ABITS above 26"));
            }
            side.allocation[ch][n] = a as u8;
        }
    }
    for ch in 0..channels {
        side.transitions[ch] = [0; 32];
    }
    if nssc > 1 {
        for ch in 0..channels {
            let book = books::TMODE_BOOKS[hdr.transition_books[ch] as usize];
            let nvq = (hdr.first_vq_band[ch] as usize).min(32);
            for n in 0..nvq {
                if side.allocation[ch][n] > 0 {
                    side.transitions[ch][n] = book.decode(br) as u8;
                }
            }
        }
    }
    for ch in 0..channels {
        let scale_book = hdr.scale_books[ch];
        side.scale[ch] = [[0.0; 2]; 32];
        let mut sum = 0i32;
        let nvq = (hdr.first_vq_band[ch] as usize).min(32);
        for n in 0..nvq {
            if side.allocation[ch][n] > 0 {
                let i = read_scale_index::<false>(br, scale_book, &mut sum);
                side.scale[ch][n][0] = scale_value::<false>(scale_book, i)?;
                if side.transitions[ch][n] > 0 {
                    let i = read_scale_index::<false>(br, scale_book, &mut sum);
                    side.scale[ch][n][1] = scale_value::<false>(scale_book, i)?;
                }
            }
        }
        for n in nvq..hdr.coded_bands[ch] as usize {
            let i = read_scale_index::<false>(br, scale_book, &mut sum);
            side.scale[ch][n][0] = scale_value::<false>(scale_book, i)?;
        }
    }
    read_joint_information::<32, false>(
        br,
        &hdr.joint_sources[..channels],
        &mut side.joint_scale,
        slot0,
        |slot| usize::from(band_counts[slot]),
    )?;
    // RANGE (dynamic range coefficient): parsed, not applied — FFmpeg, the reference,
    // does not apply it (synthetic `dynf` stream).
    if p.dynamic_range_present {
        let _range = br.read(8);
    }
    if p.crc_present {
        let _sicrc = br.read(16);
    }
    if br.overrun() {
        return Err(DecodeError::Invalid("side information past frame end"));
    }

    Ok(())
}

/// Reads all joint scale book selectors, then the joint scale of each added band.
#[inline(always)]
pub(crate) fn read_joint_information<const BANDS: usize, const X96: bool>(
    br: &mut BitReader<'_>,
    sources: &[u8],
    scales: &mut [[f32; BANDS]],
    slot0: usize,
    end: impl Fn(usize) -> usize,
) -> Result<(), DecodeError> {
    let mut selectors = [0u8; MAX_SET_CH];
    for (selector, &source) in selectors.iter_mut().zip(sources) {
        if source != 0 {
            *selector = br.read(3) as u8;
            if !X96 && *selector == 7 {
                return Err(DecodeError::Invalid("JOIN_SHUFF = 7"));
            }
        }
    }
    for (ch, (&source, &selector)) in sources.iter().zip(&selectors).enumerate() {
        if let Some(source) = source.checked_sub(1) {
            for band in end(slot0 + ch)..end(usize::from(source)) {
                let index = read_scale_index::<X96>(br, selector, &mut 0) + 64;
                scales[ch][band] =
                    *JOINT_SCALE
                        .get(index as usize)
                        .ok_or(DecodeError::Invalid(if X96 {
                            "X96 joint scale index"
                        } else {
                            "joint scale index"
                        }))?;
            }
        }
    }
    Ok(())
}

/// Checks the subframe sync word where the frame's sync interval places it.
#[inline(always)]
pub(crate) fn check_subsubframe_sync<const X96: bool>(
    br: &mut BitReader<'_>,
    p: &SubframeParams,
    ssf: usize,
) -> Result<(), DecodeError> {
    if (ssf + 1 == p.nssc || p.sync_each_subsubframe) && br.read(16) != 0xFFFF {
        return Err(DecodeError::Invalid(if X96 {
            "X96 DSYNC"
        } else {
            "DSYNC"
        }));
    }
    Ok(())
}

/// Reads the core audio data arrays (Table 5-29).
#[inline(always)]
#[expect(
    clippy::too_many_arguments,
    reason = "the output rows, LFE and channel slot are independent destinations"
)]
fn read_audio_arrays(
    br: &mut BitReader<'_>,
    hdr: &SetHeader,
    side: &SideInfo,
    p: &SubframeParams,
    buf: &mut SubBuf,
    slot0: usize,
    t0: usize,
    lfe: Option<&mut [f32]>,
) -> Result<(), DecodeError> {
    let channels = hdr.channels;
    let nssc = p.nssc;
    let nsamp = nssc * 8;
    // Bands below NSUBS are written in full below (quantized or VQ samples); clear this
    // subframe's span of the others, which only joint intensity may fill.
    for ch in 0..channels {
        for b in hdr.coded_bands[ch] as usize..32 {
            let row = buf.row_mut(slot0 + ch, b);
            row[HIST + t0..HIST + t0 + nsamp].fill(0.0);
        }
    }
    for ch in 0..channels {
        let nvq = (hdr.first_vq_band[ch] as usize).min(32);
        for n in nvq..hdr.coded_bands[ch] as usize {
            let row = buf.row_mut(slot0 + ch, n);
            let start = HIST + t0;
            read_hf_vq(
                br,
                side.scale[ch][n][0],
                &mut row[start..start + nsamp.min(32)],
            );
        }
    }
    if let Some(lfe) = lfe {
        let count = p.lfe_mode.decimated_per_subsubframe() * nssc;
        let mut q = [0i32; 64];
        for v in q.iter_mut().take(count) {
            *v = br.read_signed(8);
        }
        let si = br.read(8) as usize;
        if si >= 125 {
            return Err(DecodeError::Invalid("LFE scale index"));
        }
        let s = SCALE_7BIT[si] as f32 * 0.035;
        for k in 0..count {
            // Decimated LFE samples saturate to the 24-bit PCM range (observed FFmpeg
            // behaviour).
            lfe[k] = sat24(q[k] as f32 * s);
        }
    }
    let steps: &[u32; 27] = if p.lossless {
        &STEP_LOSSLESS
    } else {
        &STEP_LOSSY
    };
    for ssf in 0..nssc {
        for ch in 0..channels {
            let nvq = (hdr.first_vq_band[ch] as usize).min(32);
            for n in 0..nvq {
                let abits = u32::from(side.allocation[ch][n]);
                let mut q = [0i32; 8];
                let mut adjustment = 1.0f32;
                if abits > 0 {
                    let sel = if abits <= 10 {
                        u32::from(hdr.sample_books[ch][abits as usize - 1])
                    } else {
                        0
                    };
                    if read_indices::<false>(br, abits, sel, &mut q)? == IndexCoding::Huffman {
                        adjustment = hdr.scale_adjustments[ch][abits as usize - 1];
                    }
                }
                let tm = side.transitions[ch][n] as usize;
                let tm = if tm == 0 { nssc } else { tm };
                let sf = if ssf < tm {
                    side.scale[ch][n][0]
                } else {
                    side.scale[ch][n][1]
                };
                let scale = steps[abits as usize] as f32 * (1.0 / 4_194_304.0) * sf * adjustment;
                let row = buf.row_mut(slot0 + ch, n);
                let base = HIST + t0 + ssf * 8;
                write_samples(&mut row[base..base + 8], q, scale);
                if side.prediction[ch][n] {
                    // History lives immediately before `base` (previous subsubframe,
                    // subframe or, through the HIST area, the previous frame).
                    adpcm(row, base..base + 8, side.predictors[ch][n]);
                }
            }
        }
        check_subsubframe_sync::<false>(br, p, ssf)?;
    }
    if br.overrun() {
        return Err(DecodeError::Invalid("audio data past frame end"));
    }
    Ok(())
}

/// Reconstructs one high-frequency vector using its scale factor.
#[inline(always)]
pub(crate) fn read_hf_vq(br: &mut BitReader<'_>, scale: f32, out: &mut [f32]) {
    let vector = &HF_VQ[br.read(10) as usize];
    write_samples(
        out,
        vector.iter().copied().map(i32::from),
        scale * (1.0 / 16.0),
    );
}

/// Scales and saturates each decoded subband sample.
#[inline(always)]
pub(crate) fn write_samples(out: &mut [f32], samples: impl IntoIterator<Item = i32>, scale: f32) {
    for (out, sample) in out.iter_mut().zip(samples) {
        *out = sat24(sample as f32 * scale);
    }
}

/// Reconstructs higher bands by scaling the source subbands (C.3.4).
#[inline(always)]
pub(crate) fn apply_joint<const BANDS: usize>(
    sources: &[u8],
    scales: &[[f32; BANDS]],
    buf: &mut SubBuf,
    slot0: usize,
    samples: core::ops::Range<usize>,
    end: impl Fn(usize) -> usize,
) {
    for (ch, (&source, scales)) in sources.iter().zip(scales).enumerate() {
        if source == 0 {
            continue;
        }
        let src = usize::from(source - 1);
        let dst = slot0 + ch;
        for band in end(dst)..end(src) {
            let (input, output) = buf.row_pair_mut(src, dst, band);
            for (sample, &source) in output[samples.clone()]
                .iter_mut()
                .zip(&input[samples.clone()])
            {
                *sample = sat24(source * scales[band]);
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum IndexCoding {
    Huffman,
    Direct,
}

/// Reads eight quantization indices (Tables 5-29 and 6-10). Huffman-coded indices
/// use the codebook's adjustment. Block and linear codes use the direct scale.
#[inline(always)]
pub(crate) fn read_indices<const X96: bool>(
    br: &mut BitReader<'_>,
    abits: u32,
    sel: u32,
    q: &mut [i32; 8],
) -> Result<IndexCoding, DecodeError> {
    if let Some(book) = books::sample_book(abits, sel) {
        for v in q {
            *v = book.decode(br);
        }
        return Ok(IndexCoding::Huffman);
    }
    if let Some(bc) = books::block_code(abits) {
        for block in q.as_chunks_mut::<4>().0 {
            *block = bc
                .split(br.read(bc.bits))
                .ok_or(DecodeError::Invalid(if X96 {
                    "X96 block code"
                } else {
                    "block code"
                }))?;
        }
    } else {
        let bits = abits - 3;
        for v in q {
            *v = br.read_signed(bits);
        }
    }
    Ok(IndexCoding::Direct)
}

/// Inverse ADPCM (C.3.3) of `row[span]` with prediction vector `pvq`; each sample is
/// predicted from the four before it.
#[inline(always)]
pub(crate) fn adpcm(row: &mut [f32], span: core::ops::Range<usize>, predictors: u16) {
    let c = ADPCM_VQ[predictors as usize].map(|v| f32::from(v) * (1.0 / 8192.0));
    for m in span {
        let p = c[0] * row[m - 1] + c[1] * row[m - 2] + c[2] * row[m - 3] + c[3] * row[m - 4];
        row[m] = sat24(row[m] + p);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refused_initial_rows_return_the_history_charge() {
        let budget = Budget::new(8 << 10).unwrap();
        let initial = budget.used();
        let mut buffer = SubBuf::new(&budget, 8, 32);
        assert!(matches!(
            buffer.start_frame(0..8, 128, false),
            Err(Error::Limit { .. })
        ));
        assert_eq!(budget.used(), initial);
        buffer.start_frame(0..1, 8, false).unwrap();
        assert_eq!(&buffer.row(0, 0)[..HIST], &[0.0; HIST]);
    }
}
