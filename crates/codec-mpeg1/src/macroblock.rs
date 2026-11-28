//! The slice and macroblock layers (ISO/IEC 11172-2 §2.4.2.5–2.4.2.7): coding one
//! macroblock row of a slice, intra and inter macroblocks with their blocks, skipped
//! macroblocks, and the reconstruction the next picture predicts from.

use crate::motion::{self, Mv};
use crate::planes::samples;
use crate::rate::VBV_GUARD_BITS;
use crate::syntax::{PictureType, write_coefficients, write_dc, write_mv_component};
use crate::tables::*;
use crate::{Encoder, NonZeroU8};
use crate::{block, dct};
use triergon_pixel::{CodedPicture, MacroblockGeometry};

/// How `inter_mb` codes one macroblock of a P picture.
#[derive(Clone, Copy)]
pub(crate) struct Inter {
    pub(crate) mv: Mv,
    pub(crate) f_code: u32,
    /// First or last macroblock of the slice, which is never skipped.
    pub(crate) edge: bool,
    /// Under the VBV guard: no coefficients.
    pub(crate) tight: bool,
    /// The source picture equals the previous one in every plane.
    pub(crate) repeated: bool,
}

/// Per-slice state reset at every slice start. Each picture is one slice
/// (ISO/IEC 11172-2 lets a slice span macroblock rows), so DC and vector
/// predictors run across row ends; per-row quantiser changes travel in
/// macroblock_quant fields instead of slice headers.
pub(crate) struct SliceState {
    /// quantizer_scale currently in force at the decoder.
    pub(crate) q: u32,
    /// quantizer_scale wanted for the current row; sent with the next
    /// macroblock that carries coefficients.
    pub(crate) target_q: u32,
    /// DC predictors of Y, Cb and Cr.
    pub(crate) dc_pred: [i32; 3],
    /// Forward motion vector predictor.
    pub(crate) pmv: Mv,
    /// Address of the last intra macroblock: the DC predictors reset unless it is
    /// the one before.
    pub(crate) last_intra: Option<usize>,
    /// Macroblocks skipped since the last coded one.
    pub(crate) skipped: usize,
}

impl SliceState {
    /// The state at a slice start with quantizer_scale `q`.
    pub(crate) fn new(q: u32) -> SliceState {
        SliceState {
            q,
            target_q: q,
            dc_pred: [128; 3],
            pmv: Mv::ZERO,
            last_intra: None,
            skipped: 0,
        }
    }
}

impl Encoder {
    /// Code one macroblock row and return whether the VBV guard held for any of
    /// it. `picture` carries the picture's `f_code` and whether it repeats the
    /// previous source; each macroblock sets the rest. From `economy` on, or once
    /// the row comes within [`VBV_GUARD_BITS`] of `hard_limit`, macroblocks take the
    /// cheapest codes.
    #[expect(
        clippy::too_many_arguments,
        reason = "the row's coding state stays in arguments, as the macroblock path was measured"
    )]
    pub(crate) fn encode_row(
        &mut self,
        input: &CodedPicture,
        mb_y: usize,
        s: &mut SliceState,
        kind: PictureType,
        picture: Inter,
        economy: bool,
        hard_limit: f64,
    ) -> bool {
        let g = self.cfg.geometry;
        let last = g.macroblock_width() * g.macroblock_height() - 1;
        let mut censored = false;
        for mb_x in 0..g.macroblock_width() {
            let address = mb_y * g.macroblock_width() + mb_x;
            // The first and last macroblock of a slice are never skipped.
            let edge = address == 0 || address == last;
            // Hard VBV guard: past this point only the cheapest legal codes.
            let tight = economy || self.writer.bit_len() as f64 > hard_limit - VBV_GUARD_BITS;
            censored |= tight;
            match kind {
                PictureType::Intra => {
                    self.intra_mb::<false>(
                        input,
                        mb_x,
                        mb_y,
                        address,
                        s,
                        PictureType::Intra,
                        tight,
                    );
                }
                PictureType::Predicted => {
                    let a = self.analysis[address];
                    if a.intra && !tight {
                        self.skipped_at[address] = None;
                        self.intra_mb::<false>(
                            input,
                            mb_x,
                            mb_y,
                            address,
                            s,
                            PictureType::Predicted,
                            false,
                        );
                    } else {
                        let mv = if a.intra { Mv::ZERO } else { a.mv };
                        let inter = Inter {
                            mv,
                            edge,
                            tight,
                            ..picture
                        };
                        self.inter_mb(input, mb_x, mb_y, address, s, inter);
                    }
                }
            }
        }
        censored
    }

    /// macroblock_address_increment (with escapes) over the macroblocks skipped
    /// since the last coded one.
    fn write_address(&mut self, s: &mut SliceState) {
        let mut increment = s.skipped + 1;
        while increment > 33 {
            self.writer.put(ADDRESS_ESCAPE.0, ADDRESS_ESCAPE.1);
            increment -= 33;
        }
        let (code, len) = ADDRESS_INCREMENT[increment];
        self.writer.put(code, len);
        s.skipped = 0;
    }

    /// Code an intra macroblock of an I or P picture. The trial pass counts AC
    /// coefficient bits (excluding end_of_block) and leaves reconstruction alone.
    /// The final pass reconstructs the macroblock and returns 0. The VBV guard
    /// sets `dc_only` to drop every AC coefficient.
    #[expect(
        clippy::too_many_arguments,
        reason = "a per-macroblock call whose arguments a struct would pass through memory"
    )]
    pub(crate) fn intra_mb<const MEASURE: bool>(
        &mut self,
        input: &CodedPicture,
        mb_x: usize,
        mb_y: usize,
        address: usize,
        s: &mut SliceState,
        kind: PictureType,
        dc_only: bool,
    ) -> usize {
        let g = self.cfg.geometry;
        if s.last_intra.is_none_or(|a| address - a > 1) {
            s.dc_pred = [128; 3];
        }
        self.write_address(s);
        let requant = s.target_q != s.q;
        let (code, len) = match (kind, requant) {
            (PictureType::Intra, false) => MB_I_INTRA,
            (PictureType::Intra, true) => MB_I_INTRA_QUANT,
            (PictureType::Predicted, false) => MB_P_INTRA,
            (PictureType::Predicted, true) => MB_P_INTRA_QUANT,
        };
        self.writer.put(code, len);
        if requant {
            self.writer.put(s.target_q, 5);
            s.q = s.target_q;
        }
        let mut coeffs = [0i32; 64];
        let mut levels = [0i32; 64];
        let mut coefficient_bits = 0;
        for b in 0..6 {
            let (component, stride, x, y) = block_origin(g, b, mb_x, mb_y);
            let src = match component {
                Component::Y => input.y(),
                Component::Cb => input.cb(),
                Component::Cr => input.cr(),
            };
            for r in 0..8 {
                let row = &src[(y + r) * stride + x..(y + r) * stride + x + 8];
                for c in 0..8 {
                    coeffs[dct::fdct_input_index(r, c)] = row[c] as i32;
                }
            }
            dct::fdct(&mut coeffs);
            let dc = ((coeffs[0] + 4) >> 3).clamp(0, 255);
            write_dc(
                &mut self.writer,
                dc - s.dc_pred[component as usize],
                component == Component::Y,
            );
            s.dc_pred[component as usize] = dc;
            let mask = if dc_only {
                0
            } else if MEASURE {
                self.quant.intra::<false>(&coeffs, s.q, &mut levels)
            } else {
                self.quant.intra::<true>(&coeffs, s.q, &mut levels)
            };
            let start = self.writer.bit_len() + END_OF_BLOCK.1 as usize;
            write_coefficients(&mut self.writer, &levels, mask, true);
            if MEASURE {
                coefficient_bits += self.writer.bit_len() - start;
            } else {
                block::dequant_intra(&levels, mask, dc, s.q, &mut coeffs);
                dct::idct(&mut coeffs, mask | 1);
                let dst = match component {
                    Component::Y => self.recon.y_mut(),
                    Component::Cb => self.recon.cb_mut(),
                    Component::Cr => self.recon.cr_mut(),
                };
                for r in 0..8 {
                    let row = &mut dst[(y + r) * stride + x..(y + r) * stride + x + 8];
                    for c in 0..8 {
                        row[c] = coeffs[r * 8 + c].clamp(0, 255) as u8;
                    }
                }
            }
        }
        s.last_intra = Some(address);
        s.pmv = Mv::ZERO;
        coefficient_bits
    }

    // Extracting prediction, residual analysis and mode writing adds 0.489547% instructions on capture.
    /// Code a P macroblock with forward prediction, as a skipped macroblock where
    /// that is allowed and exact, and reconstruct it.
    pub(crate) fn inter_mb(
        &mut self,
        input: &CodedPicture,
        mb_x: usize,
        mb_y: usize,
        address: usize,
        s: &mut SliceState,
        inter: Inter,
    ) {
        let Inter {
            mv,
            f_code,
            edge,
            tight,
            repeated,
        } = inter;
        let zero = mv == Mv::ZERO;
        let skipped_at = u32::from(self.skipped_at[address].map_or(0, NonZeroU8::get));
        if repeated && zero && !edge && skipped_at != 0 && s.target_q >= skipped_at {
            // The previous picture skipped this macroblock and the picture is
            // repeated, so its residual is the one that quantised to zero
            // there, at a quantiser no coarser than this one: skip again.
            // The previous skip copied the zero-vector prediction, so both
            // reconstruction buffers already hold the same samples here.
            s.skipped += 1;
            s.pmv = Mv::ZERO;
            return;
        }
        let g = self.cfg.geometry;
        let mut pred = [[0u8; 64]; 6];
        let ls = g.luma_stride();
        motion::predict_luma_blocks(
            self.reference.y(),
            ls,
            mb_x * 16,
            mb_y * 16,
            mv.x,
            mv.y,
            &mut pred,
        );
        let cs = g.chroma_stride();
        let (cx, cy) = (motion::chroma(mv.x), motion::chroma(mv.y));
        motion::predict::<8>(
            self.reference.cb(),
            cs,
            mb_x * 8,
            mb_y * 8,
            cx,
            cy,
            &mut pred[4],
        );
        motion::predict::<8>(
            self.reference.cr(),
            cs,
            mb_x * 8,
            mb_y * 8,
            cx,
            cy,
            &mut pred[5],
        );

        let mut masks = [0u64; 6];
        let mut cbp = 0u32;
        if !tight {
            let mut coeffs = [0i32; 64];
            for b in 0..6 {
                let (component, stride, x, y) = block_origin(g, b, mb_x, mb_y);
                let src = match component {
                    Component::Y => input.y(),
                    Component::Cb => input.cb(),
                    Component::Cr => input.cr(),
                };
                // Residuals and their per-column magnitudes in 16-bit lanes
                // (a column sums at most 8 × 255).
                let mut columns = [0u16; 8];
                for r in 0..8 {
                    let row = samples::<8>(src, (y + r) * stride + x);
                    let p = samples::<8>(&pred[b], r * 8);
                    for c in 0..8 {
                        let d = i16::from(row[c]) - i16::from(p[c]);
                        coeffs[dct::fdct_input_index(r, c)] = i32::from(d);
                        columns[c] += d.unsigned_abs();
                    }
                }
                let magnitude: u32 = columns.iter().map(|&m| u32::from(m)).sum();
                if self.quant.inter_is_zero(magnitude, s.target_q) {
                    continue;
                }
                dct::fdct(&mut coeffs);
                masks[b] = self.quant.inter(&coeffs, s.target_q, &mut self.levels[b]);
                if masks[b] != 0 {
                    cbp |= 32 >> b;
                }
            }
        }

        if cbp == 0 && zero && !edge {
            // Skipped: zero vector, prediction copied, predictors reset.
            s.skipped += 1;
            s.pmv = Mv::ZERO;
            // A skip forced by the VBV guard proves nothing about the residual.
            self.skipped_at[address] = if tight {
                None
            } else {
                NonZeroU8::new(s.target_q as u8)
            };
            self.store_prediction(mb_x, mb_y, &pred);
            return;
        }
        self.skipped_at[address] = None;
        self.write_address(s);
        let requant = cbp != 0 && s.target_q != s.q;
        match (cbp != 0, zero) {
            (true, true) => {
                let (code, len) = if requant {
                    MB_P_NOMC_CODED_QUANT
                } else {
                    MB_P_NOMC_CODED
                };
                self.writer.put(code, len);
                if requant {
                    self.writer.put(s.target_q, 5);
                    s.q = s.target_q;
                }
                s.pmv = Mv::ZERO;
            }
            (true, false) => {
                let (code, len) = if requant {
                    MB_P_MC_CODED_QUANT
                } else {
                    MB_P_MC_CODED
                };
                self.writer.put(code, len);
                if requant {
                    self.writer.put(s.target_q, 5);
                    s.q = s.target_q;
                }
                self.write_mv(s, mv, f_code);
            }
            (false, _) => {
                self.writer.put(MB_P_MC_NOT_CODED.0, MB_P_MC_NOT_CODED.1);
                self.write_mv(s, mv, f_code);
            }
        }
        if cbp != 0 {
            let (code, len) = CODED_BLOCK_PATTERN[cbp as usize];
            self.writer.put(code, len);
        }
        let mut coeffs = [0i32; 64];
        for b in 0..6 {
            if cbp & (32 >> b) == 0 {
                continue;
            }
            write_coefficients(&mut self.writer, &self.levels[b], masks[b], false);
            block::dequant_inter(&self.levels[b], masks[b], s.q, &mut coeffs);
            dct::idct(&mut coeffs, masks[b]);
            for (p, &c) in pred[b].iter_mut().zip(&coeffs) {
                *p = (*p as i32 + c).clamp(0, 255) as u8;
            }
        }
        self.store_prediction(mb_x, mb_y, &pred);
    }

    /// The forward motion vector as differences to the slice's predictor, which
    /// it then replaces.
    fn write_mv(&mut self, s: &mut SliceState, mv: Mv, f_code: u32) {
        for (v, p) in [(mv.x, s.pmv.x), (mv.y, s.pmv.y)] {
            write_mv_component(&mut self.writer, v - p, f_code);
        }
        s.pmv = mv;
    }

    /// Write a macroblock's six predicted (or reconstructed) blocks to the
    /// reconstruction.
    fn store_prediction(&mut self, mb_x: usize, mb_y: usize, blocks: &[[u8; 64]; 6]) {
        let g = self.cfg.geometry;
        for (b, block) in blocks.iter().enumerate() {
            let (component, stride, x, y) = block_origin(g, b, mb_x, mb_y);
            let dst = match component {
                Component::Y => self.recon.y_mut(),
                Component::Cb => self.recon.cb_mut(),
                Component::Cr => self.recon.cr_mut(),
            };
            for r in 0..8 {
                dst[(y + r) * stride + x..(y + r) * stride + x + 8]
                    .copy_from_slice(&block[r * 8..r * 8 + 8]);
            }
        }
    }
}

/// The colour component of a block: its plane and its DC predictor (`dc_pred` index).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum Component {
    Y = 0,
    Cb = 1,
    Cr = 2,
}

/// Component, stride and sample origin of block `b` of the macroblock at (mb_x, mb_y).
#[inline]
fn block_origin(
    g: MacroblockGeometry,
    b: usize,
    mb_x: usize,
    mb_y: usize,
) -> (Component, usize, usize, usize) {
    match b {
        0..=3 => (
            Component::Y,
            g.luma_stride(),
            mb_x * 16 + (b & 1) * 8,
            mb_y * 16 + (b >> 1) * 8,
        ),
        4 => (Component::Cb, g.chroma_stride(), mb_x * 8, mb_y * 8),
        _ => (Component::Cr, g.chroma_stride(), mb_x * 8, mb_y * 8),
    }
}

#[cfg(test)]
mod tests;
