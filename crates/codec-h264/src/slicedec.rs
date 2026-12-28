//! Slice data decoding (clause 7.3.4): macroblock loop, neighbour derivation (6.4.9 - 6.4.12)
//! and the shared per-slice / per-picture contexts.

use crate::SliceError;
use crate::cabac::Cabac;
use crate::cavlc::{self, CavlcTables};
use crate::mbdec::Cavlc;
use crate::mbinfo::{Kind, MbInfo, MbWidth, SliceDbk};
use crate::picture::{Field, FrameBuf, FrameStore, Motion, RefPic, Structure};
use crate::slice::{SliceHeader, SliceType};
use core::num::NonZeroU16;
use triergon_bitstream::BitReader;
use triergon_codec::BudgetVec;

/// Weighted prediction mode for a slice.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Wp {
    Default,
    Explicit,
    Implicit,
}

/// Explicit weights: [list][refIdxWP][component] = (weight, offset).
pub(crate) type WeightTable = [[[(i32, i32); 3]; 32]; 2];

/// Immutable per-slice decoding parameters.
pub(crate) struct SliceCtx<'scale> {
    pub(crate) sh: SliceHeader,
    pub(crate) slice_tag: NonZeroU16,
    pub(crate) cabac: bool,
    pub(crate) constrained_intra: bool,
    pub(crate) t8x8_mode: bool,
    pub(crate) chroma: bool,
    pub(crate) chroma_qp_off: [i32; 2],
    /// LevelScale4x4: [iYCbCr + 3 * inter][qP % 6][raster].
    pub(crate) ls4: &'scale [[[i32; 16]; 6]; 6],
    /// LevelScale8x8: [inter][qP % 6][raster].
    pub(crate) ls8: &'scale [[[i32; 64]; 6]; 2],
    pub(crate) ref_list: [Vec<RefPic>; 2],
    pub(crate) direct_8x8_inference: bool,
    pub(crate) wp: Wp,
    /// Explicit weights: [list][refIdxWP] = (luma w, o), (cb w, o), (cr w, o).
    pub(crate) weights: Box<WeightTable>,
    pub(crate) log_wd: [u32; 2],
    /// Colocated picture motion for temporal/spatial direct: see `ColPic`.
    pub(crate) col: Option<ColInfo>,
}

/// Information about RefPicList1[0] for direct prediction.
#[derive(Clone, Copy, Debug)]
// repr(C) in the measured field order: the macroblock functions load neighbouring fields together.
#[repr(C)]
pub(crate) struct ColInfo {
    /// Position in the decoded picture buffer of the frame store holding RefPicList1[0].
    pub(crate) idx: usize,
    /// RefPicList1[0]: a frame or one of its fields.
    pub(crate) parity: Structure,
    pub(crate) short_term: bool,
}

/// The picture being decoded.
#[derive(Debug)]
// repr(C) in the measured field order: the macroblock functions load neighbouring fields together.
#[repr(C)]
pub(crate) struct CurPic {
    /// Position in the decoded picture buffer of the current frame's first field, while
    /// its second field is decoded into the same frame buffer.
    pub(crate) first_field: Option<usize>,
    pub(crate) buf: FrameBuf,
    pub(crate) motion: Motion,
    pub(crate) mbs: BudgetVec<MbInfo>,
    pub(crate) slices: BudgetVec<SliceDbk>,
    pub(crate) dbk: crate::deblock::Progress,
    /// Width in MBs and height in MBs of this picture (field: half the frame height).
    pub(crate) w: MbWidth,
    pub(crate) h: usize,
    pub(crate) poc: [i32; 2],
    pub(crate) decoded_mbs: usize,
    pub(crate) mbaff: bool,
    pub(crate) chroma: bool,
    pub(crate) structure: Structure,
}

impl CurPic {
    /// Gives macroblock `addr` the samples of a new frame buffer. A reused buffer holds
    /// an earlier picture, which a macroblock that is never decoded would show.
    pub(crate) fn blank_mb(&mut self, addr: usize) {
        // Column, then the first line and the line step in lines of this picture, in
        // luma and chroma (6.4.1; chroma is 4:2:0 or absent).
        let (column, luma, chroma, step) = if self.mbaff {
            let (column, pair) = self.w.split(addr / 2);
            let field = [addr, addr ^ 1]
                .iter()
                .any(|&mb| self.mbs.as_slice().get(mb).is_some_and(|mb| mb.field));
            if field {
                (column, pair * 32 + (addr & 1), pair * 16 + (addr & 1), 2)
            } else {
                let second = addr & 1;
                (column, pair * 32 + second * 16, pair * 16 + second * 8, 1)
            }
        } else {
            let (column, row) = self.w.split(addr);
            (column, row * 16, row * 8, 1)
        };
        // A field picture holds every second line of the frame buffer.
        let (first, lines) = self.structure.field().map_or((0, 1), |f| (f.index(), 2));
        let planes = if self.chroma { 3 } else { 1 };
        for (index, plane) in self.buf.planes.iter_mut().enumerate().take(planes) {
            let (size, origin, value) = if index == 0 {
                (16, luma, 0)
            } else {
                (8, chroma, 128)
            };
            let stride = plane.stride;
            let data: &mut [u8] = &mut plane.data;
            for line in 0..size {
                let start = (first + (origin + line * step) * lines) * stride + column * size;
                if let Some(row) = data.get_mut(start..start + size) {
                    row.fill(value);
                }
            }
        }
    }

    pub(crate) fn pic_poc(&self) -> i32 {
        match self.structure {
            Structure::Top => self.poc[0],
            Structure::Bottom => self.poc[1],
            Structure::Frame => self.poc[0].min(self.poc[1]),
        }
    }
}

/// Read-only access to reference frame stores during slice decoding.
#[derive(Clone, Copy)]
pub(crate) struct Refs<'a> {
    /// The stored frame stores, by position in the decoded picture buffer.
    pub(crate) dpb: &'a [&'a FrameStore],
    /// Stands in for the samples of a store that has none; callers check first.
    pub(crate) no_samples: &'a FrameBuf,
}

impl<'a> Refs<'a> {
    #[inline(always)]
    pub(crate) fn samples(&self, i: usize) -> &'a FrameBuf {
        self.dpb[i]
            .buf
            .as_deref()
            .map_or(self.no_samples, |frame| &**frame)
    }
}

/// Geometry of a macroblock in the current picture's planes.
#[derive(Clone, Copy, Debug, Default)]
// repr(C) in the measured field order: the macroblock functions load neighbouring fields together.
#[repr(C)]
pub(crate) struct MbGeom {
    pub(crate) mbx: usize,
    /// Luma y of the MB's first row in its own (field or frame) coordinates.
    pub(crate) y_pic: usize,
    pub(crate) off_y: usize,
    pub(crate) stride_y: usize,
    pub(crate) off_c: usize,
    pub(crate) stride_c: usize,
    /// The field the MB samples belong to (field picture or MBAFF field MB), else `Frame`.
    pub(crate) field_parity: Structure,
}

/// Neighbouring macroblock addresses (6.4.9 / 6.4.10) of the current MB; None = unavailable.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct NbAddr {
    pub(crate) a: Option<usize>,
    pub(crate) b: Option<usize>,
    pub(crate) c: Option<usize>,
    pub(crate) d: Option<usize>,
}

/// Reference indices and vectors for both prediction lists of a macroblock.
#[derive(Clone, Copy)]
pub(crate) struct MbMotion {
    pub(crate) ref_idx: [i32; 2],
    pub(crate) vectors: [[i32; 2]; 2],
}

/// Spatial direct predictions and the inferred directZeroPredictionFlag.
#[derive(Clone, Copy)]
pub(crate) struct SpatialMotion {
    pub(crate) prediction: MbMotion,
    pub(crate) zero: bool,
}

// repr(C) in the measured field order: the macroblock functions load neighbouring fields together.
#[repr(C)]
pub(crate) struct SliceDecoder<'a> {
    pub(crate) nb: NbAddr,
    pub(crate) s: &'a SliceCtx<'a>,
    pub(crate) pic: &'a mut CurPic,
    pub(crate) refs: Refs<'a>,
    pub(crate) vlc: &'static CavlcTables,
    pub(crate) br: BitReader<'a>,
    /// Prediction of the current macroblock when it may read its own picture.
    pub(crate) mb_out: &'a mut crate::inter::MbSamples,
    pub(crate) cur: usize,
    pub(crate) geom: MbGeom,
    pub(crate) last_mb_in_slice: usize,
    /// Second-list prediction scratch for motion compensation.
    pub(crate) mc_tmp: crate::inter::McTmp,
    /// Whole-MB motion (refIdx and vector per list, refIdx -1 = list unused) when the MB is
    /// predicted as one 16x16 block, recorded while deriving it for motion compensation.
    pub(crate) mb_motion: Option<MbMotion>,
    pub(crate) mb: crate::mbdec::MbData,
    pub(crate) spatial_cache: Option<SpatialMotion>,
    pub(crate) qp: i32,
    pub(crate) prev_qp_delta_nz: bool,
    /// Some reference is the first field of the current frame (second-field decoding).
    pub(crate) self_ref_possible: bool,
    /// MBAFF: field flag decoded ahead for a skipped top MB (CAVLC) or for the pair (CABAC).
    pub(crate) pending_field: Option<bool>,
}

impl<'a> SliceDecoder<'a> {
    pub(crate) fn new(
        s: &'a SliceCtx<'a>,
        pic: &'a mut CurPic,
        refs: Refs<'a>,
        rbsp: &'a [u8],
        rbsp_len: usize,
        mb_out: &'a mut crate::inter::MbSamples,
    ) -> SliceDecoder<'a> {
        let mut br = BitReader::with_end(rbsp, rbsp_len * 8);
        br.seek(s.sh.data_bit_pos);
        let qp = s.sh.slice_qp;
        let first_field = pic.first_field;
        let self_ref_possible = s
            .ref_list
            .iter()
            .flatten()
            .any(|r| Some(r.idx) == first_field);
        SliceDecoder {
            s,
            pic,
            refs,
            vlc: cavlc::tables(),
            br,
            cur: 0,
            nb: NbAddr::default(),
            geom: MbGeom::default(),
            qp,
            prev_qp_delta_nz: false,
            mb: crate::mbdec::MbData::new(),
            pending_field: None,
            last_mb_in_slice: 0,
            spatial_cache: None,
            mb_motion: None,
            self_ref_possible,
            mc_tmp: crate::inter::McTmp::new(),
            mb_out,
        }
    }

    #[inline(always)]
    pub(crate) fn avail(&self, addr: usize) -> bool {
        self.pic.mbs[addr].slice == Some(self.s.slice_tag)
    }

    pub(crate) fn pic_size(&self) -> usize {
        self.pic.w.get() * self.pic.h
    }

    /// Compute neighbouring MB addresses (6.4.9 non-MBAFF, 6.4.10 MBAFF).
    pub(crate) fn compute_nb(&mut self) {
        let cols = self.pic.w;
        let w = cols.get();
        // MBAFF addresses macroblock pairs by their top macroblock.
        let k = 1 + usize::from(self.pic.mbaff);
        let unit = self.cur / k;
        let x = cols.split(unit).0;
        let at = |unit: usize| (self.avail(k * unit)).then_some(k * unit);
        let mut nb = NbAddr::default();
        if x > 0 {
            nb.a = at(unit - 1);
        }
        if unit >= w {
            nb.b = at(unit - w);
            if x + 1 < w {
                nb.c = at(unit - w + 1);
            }
            if x > 0 {
                nb.d = at(unit - w - 1);
            }
        }
        self.nb = nb;
    }

    /// Geometry of macroblock `addr` in the current picture (uses mbs[addr].field for MBAFF).
    pub(crate) fn geom_of(&self, addr: usize) -> MbGeom {
        let p = &*self.pic;
        let sy = p.buf.planes[0].stride;
        let sc = p.buf.planes[1].stride;
        // The MB's column, its first luma row in its own frame or field, its first luma and
        // chroma rows in the frame buffer, the row step (2 in a field) and its field.
        let (mbx, y_pic, row_y, row_c, step, field_parity) = if p.mbaff {
            let (mbx, py) = p.w.split(addr / 2);
            let bot = addr & 1;
            if p.mbs[addr].field {
                let parity = Field::ALL[bot].structure();
                (mbx, py * 16, py * 32 + bot, py * 16 + bot, 2, parity)
            } else {
                let y = py * 32 + bot * 16;
                (mbx, y, y, py * 16 + bot * 8, 1, Structure::Frame)
            }
        } else {
            let (mbx, mby) = p.w.split(addr);
            match p.structure.field() {
                Some(f) => {
                    let par = f.index();
                    (
                        mbx,
                        mby * 16,
                        mby * 32 + par,
                        mby * 16 + par,
                        2,
                        p.structure,
                    )
                }
                None => (mbx, mby * 16, mby * 16, mby * 8, 1, Structure::Frame),
            }
        };
        MbGeom {
            mbx,
            y_pic,
            off_y: row_y * sy + mbx * 16,
            stride_y: sy * step,
            off_c: row_c * sc + mbx * 8,
            stride_c: sc * step,
            field_parity,
        }
    }

    /// Non-MBAFF fast path of 6.4.12.1: the MB covering (xN, yN), or None.
    #[inline(always)]
    pub(crate) fn nb_mb_simple(&self, xn: i32, yn: i32, maxw: i32, maxh: i32) -> Option<usize> {
        let nb = &self.nb;
        if yn < 0 {
            if xn < 0 {
                nb.d
            } else if xn < maxw {
                nb.b
            } else {
                nb.c
            }
        } else if yn < maxh {
            if xn < 0 {
                nb.a
            } else if xn < maxw {
                Some(self.cur)
            } else {
                None
            }
        } else {
            None
        }
    }

    /// Clause 6.4.12: neighbouring location (xN, yN) relative to the current MB, for luma
    /// (max 16x16) or chroma (max 8x8). Returns (mbAddrN, xW, yW).
    #[inline]
    // The branches follow the neighbour locations and pair cases of Table 6-4.
    pub(crate) fn loc(&self, xn: i32, yn: i32, maxw: i32, maxh: i32) -> Option<(usize, i32, i32)> {
        // xW and yW (6-34, 6-35) as masks: maxW and maxH are 16 or 8 here.
        debug_assert!(maxw.count_ones() == 1 && maxh.count_ones() == 1);
        let cur = self.cur;
        let nb = &self.nb;
        if !self.pic.mbaff {
            let addr = self.nb_mb_simple(xn, yn, maxw, maxh)?;
            return Some((addr, (xn + maxw) & (maxw - 1), (yn + maxh) & (maxh - 1)));
        }
        if yn >= maxh {
            return None;
        }
        let mbs = &self.pic.mbs;
        let cur_frame = !mbs[cur].field;
        let top = cur & 1 == 0;
        let (addr, ym): (usize, i32);
        if xn < 0 && yn < 0 {
            if cur_frame {
                if top {
                    let d = nb.d?;
                    addr = d + 1;
                    ym = yn;
                } else {
                    let a = nb.a?;
                    if !mbs[a].field {
                        addr = a;
                        ym = yn;
                    } else {
                        addr = a + 1;
                        ym = (yn + maxh) >> 1;
                    }
                }
            } else if top {
                let d = nb.d?;
                if !mbs[d].field {
                    addr = d + 1;
                    ym = 2 * yn;
                } else {
                    addr = d;
                    ym = yn;
                }
            } else {
                let d = nb.d?;
                addr = d + 1;
                ym = yn;
            }
        } else if xn < 0 {
            let a = nb.a?;
            let af = !mbs[a].field;
            if cur_frame {
                if top {
                    if af {
                        addr = a;
                        ym = yn;
                    } else if yn % 2 == 0 {
                        addr = a;
                        ym = yn >> 1;
                    } else {
                        addr = a + 1;
                        ym = yn >> 1;
                    }
                } else if af {
                    addr = a + 1;
                    ym = yn;
                } else if yn % 2 == 0 {
                    addr = a;
                    ym = (yn + maxh) >> 1;
                } else {
                    addr = a + 1;
                    ym = (yn + maxh) >> 1;
                }
            } else if top {
                if af {
                    if yn < maxh / 2 {
                        addr = a;
                        ym = yn << 1;
                    } else {
                        addr = a + 1;
                        ym = (yn << 1) - maxh;
                    }
                } else {
                    addr = a;
                    ym = yn;
                }
            } else if af {
                if yn < maxh / 2 {
                    addr = a;
                    ym = (yn << 1) + 1;
                } else {
                    addr = a + 1;
                    ym = (yn << 1) + 1 - maxh;
                }
            } else {
                addr = a + 1;
                ym = yn;
            }
        } else if xn < maxw {
            if yn >= 0 {
                return Some((cur, xn, yn));
            }
            if cur_frame {
                if top {
                    addr = nb.b? + 1;
                    ym = yn;
                } else {
                    addr = cur - 1;
                    ym = yn;
                }
            } else if top {
                let b = nb.b?;
                if !mbs[b].field {
                    addr = b + 1;
                    ym = 2 * yn;
                } else {
                    addr = b;
                    ym = yn;
                }
            } else {
                addr = nb.b? + 1;
                ym = yn;
            }
        } else {
            if yn >= 0 {
                return None;
            }
            if cur_frame {
                if top {
                    addr = nb.c? + 1;
                    ym = yn;
                } else {
                    return None;
                }
            } else if top {
                let c = nb.c?;
                if !mbs[c].field {
                    addr = c + 1;
                    ym = 2 * yn;
                } else {
                    addr = c;
                    ym = yn;
                }
            } else {
                addr = nb.c? + 1;
                ym = yn;
            }
        }
        Some((addr, (xn + maxw) & (maxw - 1), (ym + maxh) & (maxh - 1)))
    }

    /// Left neighbour MB (A) for MB-level contexts (6.4.11.1): the MB covering (-1, 0).
    #[inline]
    pub(crate) fn mb_a(&self) -> Option<usize> {
        self.loc(-1, 0, 16, 16).map(|v| v.0)
    }
    /// Above neighbour MB (B) for MB-level contexts: the MB covering (0, -1).
    #[inline]
    pub(crate) fn mb_b(&self) -> Option<usize> {
        self.loc(0, -1, 16, 16).map(|v| v.0)
    }

    fn begin_mb(&mut self, addr: usize) -> Result<(), SliceError> {
        if addr >= self.pic_size() {
            return Err(SliceError::Invalid("slice runs past picture end"));
        }
        if self.pic.mbs[addr].slice.is_some() {
            return Err(SliceError::Invalid("macroblock decoded twice"));
        }
        self.cur = addr;
        self.compute_nb();
        let field = if !self.pic.mbaff {
            self.pic.structure.is_field()
        } else if addr & 1 == 0 {
            // Inferred from pair A, else pair B, when the pair does not code it (7.4.4).
            self.nb
                .a
                .or(self.nb.b)
                .is_some_and(|n| self.pic.mbs[n].field)
        } else {
            self.pic.mbs[addr - 1].field
        };
        self.pic.mbs[addr] = MbInfo {
            slice: Some(self.s.slice_tag),
            field,
            ..MbInfo::default()
        };
        Ok(())
    }

    fn set_field(&mut self, f: bool) {
        let addr = self.cur;
        self.pic.mbs[addr].field = f;
        if addr & 1 == 1 {
            self.pic.mbs[addr - 1].field = f;
        }
        self.compute_nb();
    }

    /// Blanks the macroblocks this slice began and did not finish, after `run` failed.
    /// `decoded_before` is the picture's count of decoded macroblocks before the slice.
    pub(crate) fn blank_unfinished(&mut self, decoded_before: usize) {
        let from = if self.pic.decoded_mbs == decoded_before {
            self.s.sh.first_mb as usize * (1 + self.pic.mbaff as usize)
        } else {
            self.last_mb_in_slice + 1
        };
        for addr in from..self.pic_size() {
            if self.pic.mbs[addr].slice == Some(self.s.slice_tag) {
                self.pic.blank_mb(addr);
            }
        }
    }

    /// Decode all macroblocks of the slice (7.3.4 slice_data()).
    pub(crate) fn run(&mut self) -> Result<(), SliceError> {
        let s = self.s;
        let sh = &s.sh;
        let first = sh.first_mb as usize * (1 + self.pic.mbaff as usize);
        if !s.cabac {
            return self.run_cavlc(first);
        }
        self.br.align(8);
        let start = self.br.position() / 8;
        let len = self.br.end() / 8;
        let init_idx = if sh.slice_type.is_intra() {
            0
        } else {
            sh.cabac_init_idc as usize + 1
        };
        let mut cabac = Cabac::new(self.br.data(), start, len, sh.slice_qp, init_idx)?;
        self.run_cabac(&mut cabac, first)
    }

    /// The CAVLC macroblock loop from address `addr`.
    fn run_cavlc(&mut self, mut addr: usize) -> Result<(), SliceError> {
        let mbaff = self.pic.mbaff;
        let is_i = self.s.sh.slice_type.is_intra();
        let mut more = true;
        let mut prev_skipped = false;
        while more {
            if !is_i {
                let run = self.br.ue() as usize;
                if run > self.pic_size() {
                    return Err(SliceError::Invalid("mb_skip_run"));
                }
                prev_skipped = run > 0;
                for i in 0..run {
                    self.pending_field = None;
                    self.begin_mb(addr)?;
                    if mbaff && addr & 1 == 0 && i + 1 == run && self.br.more_rbsp_data() {
                        // The bottom MB is coded and its mb_field_decoding_flag follows.
                        let f = self.br.bit();
                        self.pending_field = Some(f);
                        self.set_field(f);
                    }
                    self.decode_skip_mb()?;
                    self.finish_mb();
                    addr += 1;
                }
                if run > 0 {
                    more = self.br.more_rbsp_data();
                }
            }
            if more {
                let pend = self.pending_field;
                self.begin_mb(addr)?;
                self.pending_field = pend;
                if mbaff && (addr & 1 == 0 || prev_skipped) {
                    let f = match self.pending_field.take() {
                        Some(f) => f,
                        None => self.br.bit(),
                    };
                    self.set_field(f);
                }
                self.pending_field = None;
                self.decode_coded_mb(&mut Cavlc)?;
                self.finish_mb();
            }
            more = self.br.more_rbsp_data();
            if self.br.overrun() {
                return Err(SliceError::Invalid("CAVLC data overrun"));
            }
            addr += 1;
        }
        Ok(())
    }

    /// The CABAC macroblock loop from address `addr`.
    fn run_cabac(&mut self, c: &mut Cabac<'_>, mut addr: usize) -> Result<(), SliceError> {
        let mbaff = self.pic.mbaff;
        let is_i = self.s.sh.slice_type.is_intra();
        let mut more = true;
        let mut prev_skipped = false;
        let mut bottom_skip: Option<bool> = None;
        while more {
            let mut skip_flag = false;
            if !is_i {
                let pend = self.pending_field;
                self.begin_mb(addr)?;
                skip_flag = match bottom_skip.take() {
                    Some(v) if addr & 1 == 1 => v,
                    _ => self.decode_skip_flag_cabac(c),
                };
                if skip_flag && mbaff && addr & 1 == 0 {
                    let (bs, f) = self.cabac_mbaff_lookahead(c);
                    bottom_skip = Some(bs);
                    self.pending_field = f;
                    if let Some(f) = f {
                        self.set_field(f);
                    }
                } else if addr & 1 == 1 {
                    self.pending_field = pend;
                }
                more = !skip_flag;
                if skip_flag {
                    self.decode_skip_mb()?;
                }
            }
            if more {
                if is_i {
                    let pend = self.pending_field;
                    self.begin_mb(addr)?;
                    self.pending_field = pend;
                }
                if mbaff && (addr & 1 == 0 || prev_skipped) {
                    let f = match self.pending_field.take() {
                        Some(f) => f,
                        None => self.decode_field_flag_cabac(c),
                    };
                    self.set_field(f);
                }
                self.pending_field = None;
                self.decode_coded_mb(c)?;
            }
            if !is_i {
                prev_skipped = skip_flag;
            }
            if mbaff && addr & 1 == 0 {
                more = true;
            } else {
                more = c.terminate() == 0;
                if c.overrun() {
                    return Err(SliceError::Invalid("CABAC data overrun"));
                }
            }
            self.finish_mb();
            addr += 1;
        }
        Ok(())
    }

    fn finish_mb(&mut self) {
        self.pic.decoded_mbs += 1;
        crate::deblock::mb_done(self.pic, self.cur);
        self.last_mb_in_slice = self.cur;
    }

    /// CABAC MBAFF: the top MB is skipped; decode the bottom MB's mb_skip_flag (and
    /// mb_field_decoding_flag when it is not skipped) so the pair's field mode is known.
    fn cabac_mbaff_lookahead(&mut self, c: &mut Cabac<'_>) -> (bool, Option<bool>) {
        let top = self.cur;
        let bot = top + 1;
        let saved_top = self.pic.mbs[top];
        self.pic.mbs[top].kind = if self.s.sh.slice_type == SliceType::B {
            Kind::BSkip
        } else {
            Kind::PSkip
        };
        self.pic.mbs[bot] = MbInfo {
            slice: Some(self.s.slice_tag),
            field: saved_top.field,
            ..MbInfo::default()
        };
        self.cur = bot;
        self.compute_nb();
        let bot_skip = self.decode_skip_flag_cabac(c);
        let f = if !bot_skip {
            Some(self.decode_field_flag_cabac(c))
        } else {
            None
        };
        self.pic.mbs[bot] = MbInfo::default();
        self.pic.mbs[top] = saved_top;
        self.cur = top;
        self.compute_nb();
        (bot_skip, f)
    }
}
