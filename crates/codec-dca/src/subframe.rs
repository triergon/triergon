//! Subframe side information and audio data arrays shared by the core and XCh channel
//! sets (ETSI TS 102 114 clauses 5.5, 5.6, 6.4.4; inverse ADPCM C.3.3; joint intensity
//! C.3.4; block codes C.3.2).

use crate::DecodeError;
use crate::bits::BitReader;
use crate::books;
use crate::header::{LfeInterpolation, MAX_SET_CH, SetHeader};
use crate::tables::{JOINT_SCALE, SCALE_6BIT, SCALE_7BIT, STEP_LOSSLESS, STEP_LOSSY};
use crate::vq::{ADPCM_VQ, HF_VQ};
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
            self.saved.try_resize(self.slots * self.bands * HIST, 0.0)?;
        }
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
        let (rows, stride) = (
            slots.start * self.bands..slots.end * self.bands,
            self.stride,
        );
        let data = &mut self.data[rows.start * stride..rows.end * stride];
        let saved = &self.saved[rows.start * HIST..rows.end * HIST];
        for (row, hist) in data.chunks_exact_mut(stride).zip(saved.chunks_exact(HIST)) {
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
        let (rows, stride) = (
            slots.start * self.bands..slots.end * self.bands,
            self.stride,
        );
        let data = &self.data[rows.start * stride..rows.end * stride];
        let saved = &mut self.saved[rows.start * HIST..rows.end * HIST];
        for (hist, row) in saved.chunks_exact_mut(HIST).zip(data.chunks_exact(stride)) {
            hist.copy_from_slice(&row[len..len + HIST]);
        }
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
    pub pmode: [[bool; 32]; MAX_SET_CH],
    pub pvq: [[u16; 32]; MAX_SET_CH],
    pub abits: [[u8; 32]; MAX_SET_CH],
    pub tmode: [[u8; 32]; MAX_SET_CH],
    pub scale: [[[f32; 2]; 32]; MAX_SET_CH],
    pub jscale: [[f32; 32]; MAX_SET_CH],
}

impl SideInfo {
    pub(crate) fn new() -> Self {
        Self {
            pmode: [[false; 32]; MAX_SET_CH],
            pvq: [[0; 32]; MAX_SET_CH],
            abits: [[0; 32]; MAX_SET_CH],
            tmode: [[0; 32]; MAX_SET_CH],
            scale: [[[0.0; 2]; 32]; MAX_SET_CH],
            jscale: [[0.0; 32]; MAX_SET_CH],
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

#[inline]
fn read_scale_index(br: &mut BitReader<'_>, shuff: u8, sum: &mut i32) -> i32 {
    match shuff {
        0..=4 => {
            *sum += br.huff(books::SCALE_BOOKS[shuff as usize]);
        }
        5 => *sum = br.read(6) as i32,
        _ => *sum = br.read(7) as i32,
    }
    *sum
}

#[inline]
fn scale_value(shuff: u8, idx: i32) -> Result<f32, DecodeError> {
    let v = if shuff == 6 {
        if !(0..125).contains(&idx) {
            return Err(DecodeError::Invalid("7-bit scale factor index"));
        }
        SCALE_7BIT[idx as usize]
    } else {
        if !(0..63).contains(&idx) {
            return Err(DecodeError::Invalid("6-bit scale factor index"));
        }
        SCALE_6BIT[idx as usize]
    };
    Ok(v as f32)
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
    nsubs_all: &[u8; 8],
) -> Result<(), DecodeError> {
    read_side_information(br, hdr, side, p, slot0, nsubs_all)?;
    read_audio_arrays(br, hdr, side, p, buf, slot0, t0, lfe)?;
    apply_joint(hdr, side, buf, slot0, t0, p.nssc * 8, nsubs_all);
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
    nsubs_all: &[u8; 8],
) -> Result<(), DecodeError> {
    let nch = hdr.nch;
    // JOINX counts channels globally (core channels first, then extension channels);
    // the source must precede the joint channel (Table 5-22).
    for ch in 0..nch {
        let j = hdr.joinx[ch] as usize;
        if j > slot0 + ch {
            return Err(DecodeError::Invalid("JOINX source channel"));
        }
    }
    let nssc = p.nssc;
    read_prediction(br, &mut side.pmode[..nch], &mut side.pvq[..nch], 0, |ch| {
        usize::from(hdr.nsubs[ch])
    });
    for ch in 0..nch {
        let sel = hdr.bhuff[ch];
        let nvq = (hdr.nvqsub[ch] as usize).min(32);
        side.abits[ch] = [0; 32];
        for n in 0..nvq {
            let a = match sel {
                0..=4 => br.huff(books::ABITS_BOOKS[sel as usize]) as u32,
                5 => br.read(4),
                _ => br.read(5),
            };
            if a > 26 {
                return Err(DecodeError::Invalid("ABITS above 26"));
            }
            side.abits[ch][n] = a as u8;
        }
    }
    for ch in 0..nch {
        side.tmode[ch] = [0; 32];
    }
    if nssc > 1 {
        for ch in 0..nch {
            let book = books::TMODE_BOOKS[hdr.thuff[ch] as usize];
            let nvq = (hdr.nvqsub[ch] as usize).min(32);
            for n in 0..nvq {
                if side.abits[ch][n] > 0 {
                    side.tmode[ch][n] = br.huff(book) as u8;
                }
            }
        }
    }
    for ch in 0..nch {
        let shuff = hdr.shuff[ch];
        side.scale[ch] = [[0.0; 2]; 32];
        let mut sum = 0i32;
        let nvq = (hdr.nvqsub[ch] as usize).min(32);
        for n in 0..nvq {
            if side.abits[ch][n] > 0 {
                let i = read_scale_index(br, shuff, &mut sum);
                side.scale[ch][n][0] = scale_value(shuff, i)?;
                if side.tmode[ch][n] > 0 {
                    let i = read_scale_index(br, shuff, &mut sum);
                    side.scale[ch][n][1] = scale_value(shuff, i)?;
                }
            }
        }
        for n in nvq..hdr.nsubs[ch] as usize {
            let i = read_scale_index(br, shuff, &mut sum);
            side.scale[ch][n][0] = scale_value(shuff, i)?;
        }
    }
    let mut join_shuff = [0u8; MAX_SET_CH];
    for ch in 0..nch {
        if hdr.joinx[ch] > 0 {
            join_shuff[ch] = br.read(3) as u8;
            if join_shuff[ch] == 7 {
                return Err(DecodeError::Invalid("JOIN_SHUFF = 7"));
            }
        }
    }
    for ch in 0..nch {
        if hdr.joinx[ch] > 0 {
            let src = hdr.joinx[ch] as usize - 1;
            for n in hdr.nsubs[ch] as usize..nsubs_all[src] as usize {
                let mut s = 0;
                let v = read_scale_index(br, join_shuff[ch], &mut s) + 64;
                if !(0..=128).contains(&v) {
                    return Err(DecodeError::Invalid("joint scale index"));
                }
                side.jscale[ch][n] = JOINT_SCALE[v as usize];
            }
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
    let nch = hdr.nch;
    let nssc = p.nssc;
    let nsamp = nssc * 8;
    // Bands below NSUBS are written in full below (quantized or VQ samples); clear this
    // subframe's span of the others, which only joint intensity may fill.
    for ch in 0..nch {
        for b in hdr.nsubs[ch] as usize..32 {
            let row = buf.row_mut(slot0 + ch, b);
            row[HIST + t0..HIST + t0 + nsamp].fill(0.0);
        }
    }
    for ch in 0..nch {
        let nvq = (hdr.nvqsub[ch] as usize).min(32);
        for n in nvq..hdr.nsubs[ch] as usize {
            let idx = br.read(10) as usize;
            let s = side.scale[ch][n][0] * (1.0 / 16.0);
            let row = buf.row_mut(slot0 + ch, n);
            let v = &HF_VQ[idx];
            for m in 0..nsamp.min(32) {
                row[HIST + t0 + m] = sat24(s * f32::from(v[m]));
            }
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
        for ch in 0..nch {
            let nvq = (hdr.nvqsub[ch] as usize).min(32);
            for n in 0..nvq {
                let abits = u32::from(side.abits[ch][n]);
                let mut q = [0i32; 8];
                let mut adj = 1.0f32;
                if abits > 0 {
                    let sel = if abits <= 10 {
                        u32::from(hdr.sel[ch][abits as usize - 1])
                    } else {
                        0
                    };
                    if read_indices(br, abits, sel, &mut q, "sample codebook", "block code")? {
                        adj = hdr.adj[ch][abits as usize - 1];
                    }
                }
                let tm = side.tmode[ch][n] as usize;
                let tm = if tm == 0 { nssc } else { tm };
                let sf = if ssf < tm {
                    side.scale[ch][n][0]
                } else {
                    side.scale[ch][n][1]
                };
                let scale = steps[abits as usize] as f32 * (1.0 / 4_194_304.0) * sf * adj;
                let row = buf.row_mut(slot0 + ch, n);
                let base = HIST + t0 + ssf * 8;
                for m in 0..8 {
                    row[base + m] = sat24(q[m] as f32 * scale);
                }
                if side.pmode[ch][n] {
                    // History lives immediately before `base` (previous subsubframe,
                    // subframe or, through the HIST area, the previous frame).
                    adpcm(row, base..base + 8, side.pvq[ch][n]);
                }
            }
        }
        if (ssf == nssc - 1 || p.sync_each_subsubframe) && br.read(16) != 0xFFFF {
            return Err(DecodeError::Invalid("DSYNC"));
        }
    }
    if br.overrun() {
        return Err(DecodeError::Invalid("audio data past frame end"));
    }
    Ok(())
}

/// Reconstructs higher bands by scaling the source subbands (C.3.4).
#[inline(always)]
fn apply_joint(
    hdr: &SetHeader,
    side: &SideInfo,
    buf: &mut SubBuf,
    slot0: usize,
    t0: usize,
    nsamp: usize,
    nsubs_all: &[u8; 8],
) {
    let nch = hdr.nch;
    for ch in 0..nch {
        if hdr.joinx[ch] > 0 {
            let src = hdr.joinx[ch] as usize - 1;
            for n in hdr.nsubs[ch] as usize..nsubs_all[src] as usize {
                joint_copy(buf, src, slot0 + ch, n, side.jscale[ch][n], t0, nsamp);
            }
        }
    }
}

/// Reads the eight quantization indices of one subband and subsubframe into `q`
/// (Table 5-29): Huffman codes from codebook `sel` of quantizer group `abits` (1..=26),
/// else a block code (`abits` up to 7), else linear codes. Returns whether a Huffman
/// codebook coded them; the errors name the failing codebook and block code.
#[inline(always)]
pub(crate) fn read_indices(
    br: &mut BitReader<'_>,
    abits: u32,
    sel: u32,
    q: &mut [i32; 8],
    codebook_error: &'static str,
    block_code_error: &'static str,
) -> Result<bool, DecodeError> {
    let nh = books::huffman_sel_count(abits);
    if abits <= 10 && sel < nh {
        let book = books::sample_book(abits, sel).ok_or(DecodeError::Invalid(codebook_error))?;
        for v in q {
            *v = br.huff(book);
        }
        Ok(true)
    } else if abits <= 7 {
        let bc = books::block_code(abits);
        for blk in 0..2 {
            let digits = bc
                .split(br.read(bc.bits))
                .ok_or(DecodeError::Invalid(block_code_error))?;
            q[blk * 4..blk * 4 + 4].copy_from_slice(&digits);
        }
        Ok(false)
    } else {
        let bits = abits - 3;
        for v in q {
            *v = br.read_signed(bits);
        }
        Ok(false)
    }
}

/// Inverse ADPCM (C.3.3) of `row[span]` with prediction vector `pvq`; each sample is
/// predicted from the four before it.
#[inline(always)]
pub(crate) fn adpcm(row: &mut [f32], span: core::ops::Range<usize>, pvq: u16) {
    let c = ADPCM_VQ[pvq as usize].map(|v| f32::from(v) * (1.0 / 8192.0));
    for m in span {
        let p = c[0] * row[m - 1] + c[1] * row[m - 2] + c[2] * row[m - 3] + c[3] * row[m - 4];
        row[m] = sat24(row[m] + p);
    }
}

/// Joint intensity (C.3.4): samples `t0 .. t0 + nsamp` of band `band` of slot `dst`
/// become those of slot `src` scaled by `js`.
#[inline(always)]
pub(crate) fn joint_copy(
    buf: &mut SubBuf,
    src: usize,
    dst: usize,
    band: usize,
    js: f32,
    t0: usize,
    nsamp: usize,
) {
    let samples = HIST + t0..HIST + t0 + nsamp;
    if src == dst {
        for sample in &mut buf.row_mut(dst, band)[samples] {
            *sample = sat24(*sample * js);
        }
        return;
    }
    let (input, output) = buf.row_pair_mut(src, dst, band);
    for (sample, &source) in output[samples.clone()].iter_mut().zip(&input[samples]) {
        *sample = sat24(source * js);
    }
}
