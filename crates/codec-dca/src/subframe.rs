//! Subframe side information and audio data arrays shared by the core and XCh channel
//! sets (ETSI TS 102 114 clauses 5.5, 5.6, 6.4.4; inverse ADPCM C.3.3; joint intensity
//! C.3.4; block codes C.3.2).

use core::ops::Range;

use crate::DecodeError;
use crate::books;
use crate::header::{ChannelHeader, MAX_SET_CH, SetHeader};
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

    /// Starts a frame: loads the saved history into the rows, or clears it.
    pub(crate) fn start_frame(
        &mut self,
        slots: Range<usize>,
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

    /// Saves the last `HIST` samples of a frame of `len` samples as the next history.
    pub(crate) fn save_history(&mut self, slots: Range<usize>, len: usize) {
        for (row, hist) in self.rows_and_history(slots) {
            hist.copy_from_slice(&row[len..len + HIST]);
        }
    }

    #[inline]
    fn rows_and_history(
        &mut self,
        slots: Range<usize>,
    ) -> impl Iterator<Item = (&mut [f32], &mut [f32; HIST])> {
        let stride = self.stride;
        let start = slots.start * self.bands;
        let end = slots.end * self.bands;
        let rows = self.data[start * stride..end * stride].chunks_exact_mut(stride);
        let (history, _) = self.saved[start * HIST..end * HIST].as_chunks_mut::<HIST>();
        rows.zip(history)
    }
}

/// Saturates a reconstructed subband sample to the 24-bit range.
///
/// Not specified by ETSI TS 102 114; FFmpeg (the reference) saturates dequantized and
/// ADPCM-reconstructed subband samples at [-2^23, 2^23 - 1] (observed with the
/// `scalehigh` and `adpcm_ovf` synthetic streams).
#[inline]
pub(crate) fn sat24(v: f32) -> f32 {
    v.clamp(-8_388_608.0, 8_388_607.0)
}

/// ADPCM prediction of one channel's subbands.
#[derive(Debug)]
pub(crate) struct Prediction<const BANDS: usize> {
    enabled: [bool; BANDS],
    vectors: [u16; BANDS],
}

impl<const BANDS: usize> Prediction<BANDS> {
    pub(crate) const NEW: Self = Self {
        enabled: [false; BANDS],
        vectors: [0; BANDS],
    };

    /// Reads the prediction flag of each band.
    #[inline(always)]
    pub(crate) fn read_flags(&mut self, br: &mut BitReader<'_>, bands: Range<usize>) {
        self.enabled.fill(false);
        for enabled in &mut self.enabled[bands] {
            *enabled = br.bit();
        }
    }

    /// Reads the vector index of each predicted band.
    #[inline(always)]
    pub(crate) fn read_vectors(&mut self, br: &mut BitReader<'_>, bands: Range<usize>) {
        for (vector, &enabled) in self.vectors[bands.clone()]
            .iter_mut()
            .zip(&self.enabled[bands])
        {
            if enabled {
                *vector = br.read(12) as u16;
            }
        }
    }

    /// The vector index of a predicted band.
    #[inline(always)]
    pub(crate) fn vector(&self, band: usize) -> Option<u16> {
        self.enabled[band].then_some(self.vectors[band])
    }
}

/// Joint intensity coding of one channel: the bands above its own coded bands are those of
/// a source channel, scaled.
#[derive(Debug)]
pub(crate) struct Joint<const BANDS: usize> {
    book: u8,
    scale: [f32; BANDS],
}

impl<const BANDS: usize> Joint<BANDS> {
    pub(crate) const NEW: Self = Self {
        book: 0,
        scale: [0.0; BANDS],
    };

    /// Reads the scale codebook of a joint channel.
    #[inline(always)]
    pub(crate) fn read_book<const X96: bool>(
        &mut self,
        br: &mut BitReader<'_>,
    ) -> Result<(), DecodeError> {
        self.book = br.read(3) as u8;
        if !X96 && self.book == 7 {
            return Err(DecodeError::Invalid("JOIN_SHUFF = 7"));
        }
        Ok(())
    }

    /// Reads the scale of each joint band.
    #[inline(always)]
    pub(crate) fn read_scales<const X96: bool>(
        &mut self,
        br: &mut BitReader<'_>,
        bands: Range<usize>,
    ) -> Result<(), DecodeError> {
        for band in bands {
            let index = read_scale_index::<X96>(br, self.book, &mut 0) + 64;
            self.scale[band] =
                *JOINT_SCALE
                    .get(index as usize)
                    .ok_or(DecodeError::Invalid(if X96 {
                        "X96 joint scale index"
                    } else {
                        "joint scale index"
                    }))?;
        }
        Ok(())
    }

    /// Reconstructs the joint bands of slot `target` from slot `source` (C.3.4).
    #[inline(always)]
    pub(crate) fn apply(
        &self,
        buf: &mut SubBuf,
        source: usize,
        target: usize,
        bands: Range<usize>,
        samples: Range<usize>,
    ) {
        for band in bands {
            let (input, output) = buf.row_pair_mut(source, target, band);
            for (sample, &source) in output[samples.clone()]
                .iter_mut()
                .zip(&input[samples.clone()])
            {
                *sample = sat24(source * self.scale[band]);
            }
        }
    }
}

/// Side information of one channel's subframe (Table 5-28).
#[derive(Debug)]
pub(crate) struct ChannelSide {
    prediction: Prediction<32>,
    allocation: [u8; 32],
    transitions: [u8; 32],
    scale: [[f32; 2]; 32],
    joint: Joint<32>,
}

impl ChannelSide {
    pub(crate) const NEW: Self = Self {
        prediction: Prediction::NEW,
        allocation: [0; 32],
        transitions: [0; 32],
        scale: [[0.0; 2]; 32],
        joint: Joint::NEW,
    };
}

/// The side information of every channel a set may carry.
pub(crate) type SetSide = [ChannelSide; MAX_SET_CH];

/// Per-frame parameters that apply to every subframe of a channel set.
#[derive(Clone, Copy)]
pub(crate) struct SubframeParams {
    pub nssc: usize,
    pub sync_each_subsubframe: bool,
    pub crc_present: bool,
    pub lossless: bool,
    /// Core only: DYNF present (RANGE read after the joint scale factors).
    pub dynamic_range_present: bool,
}

/// Where a channel set's subframe is written.
pub(crate) struct SetRows<'a> {
    pub buf: &'a mut SubBuf,
    /// Slot of the set's first channel.
    pub slot0: usize,
    /// Index of the subframe's first sample in every row, the history included.
    pub start: usize,
    /// End of the coded bands of every slot.
    pub end_bands: &'a [usize; MAX_SET_CH],
}

impl SetRows<'_> {
    /// Row `band` of the set's channel `ch`.
    #[inline(always)]
    fn row_mut(&mut self, ch: usize, band: usize) -> &mut [f32] {
        self.buf.row_mut(self.slot0 + ch, band)
    }
}

/// Reads a cumulative scale-book index or its uncoded absolute form.
#[inline]
fn read_scale_index<const X96: bool>(br: &mut BitReader<'_>, book: u8, sum: &mut i32) -> i32 {
    match book {
        0..=4 => *sum += books::SCALE_BOOKS[usize::from(book)].decode(br),
        5 => *sum = br.read(6) as i32,
        _ => *sum = br.read(if X96 { 6 } else { 7 }) as i32,
    }
    *sum
}

/// Reads one scale factor: a core table selected by the book, or the X96 6-bit table.
#[inline]
pub(crate) fn read_scale<const X96: bool>(
    br: &mut BitReader<'_>,
    book: u8,
    sum: &mut i32,
) -> Result<f32, DecodeError> {
    let index = read_scale_index::<X96>(br, book, sum) as usize;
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

/// Decodes one subframe of a channel set into `rows`. `lfe` receives the subframe's
/// decimated LFE samples, which only the core carries.
pub(crate) fn decode_subframe(
    br: &mut BitReader<'_>,
    set: &SetHeader,
    side: &mut SetSide,
    p: &SubframeParams,
    rows: &mut SetRows<'_>,
    lfe: Option<&mut [f32]>,
) -> Result<(), DecodeError> {
    let side = &mut side[..set.count];
    read_side_information(br, set.channels(), side, p, rows)?;
    read_audio_arrays(br, set.channels(), side, p, rows, lfe)?;
    let samples = rows.start..rows.start + p.nssc * 8;
    for (ch, (channel, side)) in set.channels().iter().zip(side).enumerate() {
        if let Some(source) = channel.joint_source {
            let bands = channel.end_band..rows.end_bands[source];
            side.joint
                .apply(rows.buf, source, rows.slot0 + ch, bands, samples.clone());
        }
    }
    Ok(())
}

/// Reads the core subframe side information (Table 5-28). Every field is sent for all
/// channels before the next.
#[inline(always)]
fn read_side_information(
    br: &mut BitReader<'_>,
    channels: &[ChannelHeader],
    side: &mut [ChannelSide],
    p: &SubframeParams,
    rows: &SetRows<'_>,
) -> Result<(), DecodeError> {
    // JOINX counts channels globally (core channels first, then extension channels);
    // the source must precede the joint channel (Table 5-22).
    for (slot, channel) in (rows.slot0..).zip(channels) {
        if channel.joint_source.is_some_and(|source| source >= slot) {
            return Err(DecodeError::Invalid("JOINX source channel"));
        }
    }
    for (channel, side) in channels.iter().zip(&mut *side) {
        side.prediction.read_flags(br, 0..channel.end_band);
    }
    for (channel, side) in channels.iter().zip(&mut *side) {
        side.prediction.read_vectors(br, 0..channel.end_band);
    }
    for (channel, side) in channels.iter().zip(&mut *side) {
        for allocation in &mut side.allocation[..channel.first_vq_band] {
            let abits = match channel.allocation_book {
                book @ 0..=4 => books::ABITS_BOOKS[usize::from(book)].decode(br) as u32,
                5 => br.read(4),
                _ => br.read(5),
            };
            if abits > 26 {
                return Err(DecodeError::Invalid("ABITS above 26"));
            }
            *allocation = abits as u8;
        }
    }
    for (channel, side) in channels.iter().zip(&mut *side) {
        side.transitions.fill(0);
        if p.nssc > 1 {
            let book = books::TMODE_BOOKS[usize::from(channel.transition_book)];
            for (mode, &allocation) in side.transitions[..channel.first_vq_band]
                .iter_mut()
                .zip(&side.allocation)
            {
                if allocation > 0 {
                    *mode = book.decode(br) as u8;
                }
            }
        }
    }
    for (channel, side) in channels.iter().zip(&mut *side) {
        let (book, first_vq_band) = (channel.scale_book, channel.first_vq_band);
        side.scale = [[0.0; 2]; 32];
        let mut sum = 0i32;
        for (band, scale) in side.scale[..first_vq_band].iter_mut().enumerate() {
            if side.allocation[band] > 0 {
                scale[0] = read_scale::<false>(br, book, &mut sum)?;
                if side.transitions[band] > 0 {
                    scale[1] = read_scale::<false>(br, book, &mut sum)?;
                }
            }
        }
        for band in first_vq_band..channel.end_band {
            side.scale[band][0] = read_scale::<false>(br, book, &mut sum)?;
        }
    }
    for (channel, side) in channels.iter().zip(&mut *side) {
        if channel.joint_source.is_some() {
            side.joint.read_book::<false>(br)?;
        }
    }
    for (channel, side) in channels.iter().zip(side) {
        if let Some(source) = channel.joint_source {
            let bands = channel.end_band..rows.end_bands[source];
            side.joint.read_scales::<false>(br, bands)?;
        }
    }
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
fn read_audio_arrays(
    br: &mut BitReader<'_>,
    channels: &[ChannelHeader],
    side: &[ChannelSide],
    p: &SubframeParams,
    rows: &mut SetRows<'_>,
    lfe: Option<&mut [f32]>,
) -> Result<(), DecodeError> {
    let nssc = p.nssc;
    let nsamp = nssc * 8;
    let start = rows.start;
    // Bands below NSUBS are written in full below (quantized or VQ samples); clear this
    // subframe's span of the others, which only joint intensity may fill.
    for (ch, channel) in channels.iter().enumerate() {
        for band in channel.end_band..32 {
            rows.row_mut(ch, band)[start..start + nsamp].fill(0.0);
        }
    }
    for (ch, (channel, side)) in channels.iter().zip(side).enumerate() {
        for band in channel.first_vq_band..channel.end_band {
            let samples = &mut rows.row_mut(ch, band)[start..start + nsamp.min(32)];
            read_hf_vq(br, side.scale[band][0], samples);
        }
    }
    if let Some(lfe) = lfe {
        // Four subsubframes of at most four samples; the scale index follows them.
        let mut q = [0i32; 16];
        let q = &mut q[..lfe.len()];
        for v in &mut *q {
            *v = br.read_signed(8);
        }
        let si = br.read(8) as usize;
        if si >= 125 {
            return Err(DecodeError::Invalid("LFE scale index"));
        }
        let s = SCALE_7BIT[si] as f32 * 0.035;
        // Decimated LFE samples saturate to the 24-bit PCM range (observed FFmpeg
        // behaviour).
        write_samples(lfe, q.iter().copied(), s);
    }
    let steps: &[u32; 27] = if p.lossless {
        &STEP_LOSSLESS
    } else {
        &STEP_LOSSY
    };
    for ssf in 0..nssc {
        for (ch, (channel, side)) in channels.iter().zip(side).enumerate() {
            for band in 0..channel.first_vq_band {
                let abits = usize::from(side.allocation[band]);
                let mut q = [0i32; 8];
                let mut adjustment = 1.0f32;
                if abits > 0 {
                    let sel = channel.sample_books.get(abits - 1).copied().unwrap_or(0);
                    if read_indices::<false>(br, abits as u32, sel.into(), &mut q)?
                        == IndexCoding::Huffman
                    {
                        adjustment = channel.scale_adjustments[abits - 1];
                    }
                }
                let transition = usize::from(side.transitions[band]);
                let after = transition != 0 && ssf >= transition;
                let scale = steps[abits] as f32
                    * (1.0 / 4_194_304.0)
                    * side.scale[band][usize::from(after)]
                    * adjustment;
                let row = rows.row_mut(ch, band);
                let base = start + ssf * 8;
                write_samples(&mut row[base..base + 8], q, scale);
                if let Some(vector) = side.prediction.vector(band) {
                    // History lives immediately before `base` (previous subsubframe,
                    // subframe or, through the HIST area, the previous frame).
                    adpcm(row, base..base + 8, vector);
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
pub(crate) fn adpcm(row: &mut [f32], span: Range<usize>, predictors: u16) {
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
