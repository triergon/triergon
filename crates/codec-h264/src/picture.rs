//! Frame buffers, per-picture motion storage, the frame stores of the decoded picture
//! buffer, and fixed-size views of their rows.

use triergon_codec::{Budget, BudgetVec, Error};
use triergon_framing::picture_output::Parity;

/// The `N` elements of `s` from `at`; a range past the end panics as indexing does.
#[inline(always)]
#[expect(
    clippy::unwrap_used,
    reason = "the range has length N; `as_chunks` compiles worse"
)]
pub(crate) fn array<T, const N: usize>(s: &[T], at: usize) -> &[T; N] {
    s[at..at + N].try_into().unwrap()
}

/// A copy of the `N` elements of `s` from `at`; a range past the end panics as indexing does.
#[inline(always)]
#[expect(
    clippy::unwrap_used,
    reason = "the range has length N; `as_chunks` compiles worse"
)]
pub(crate) fn copied<T: Copy, const N: usize>(s: &[T], at: usize) -> [T; N] {
    s[at..at + N].try_into().unwrap()
}

/// The `N` elements of `s` from `at`, mutably; a range past the end panics as indexing does.
#[inline(always)]
#[expect(
    clippy::unwrap_used,
    reason = "the range has length N; `as_chunks` compiles worse"
)]
pub(crate) fn array_mut<T, const N: usize>(s: &mut [T], at: usize) -> &mut [T; N] {
    (&mut s[at..at + N]).try_into().unwrap()
}

/// Planar 4:2:0 8-bit frame buffer (luma dimensions are multiples of 16). The planes carry
/// their charge, so output pictures sharing the buffer keep it charged.
#[derive(Debug)]
pub(crate) struct FrameBuf {
    pub(crate) y: BudgetVec<u8>,
    pub(crate) cb: BudgetVec<u8>,
    pub(crate) cr: BudgetVec<u8>,
    pub(crate) width: usize,
    pub(crate) height: usize,
    pub(crate) cwidth: usize,
    pub(crate) cheight: usize,
}

impl FrameBuf {
    /// A buffer without samples.
    pub(crate) fn empty(budget: &Budget) -> FrameBuf {
        FrameBuf {
            y: BudgetVec::new(budget),
            cb: BudgetVec::new(budget),
            cr: BudgetVec::new(budget),
            width: 0,
            height: 0,
            cwidth: 0,
            cheight: 0,
        }
    }

    /// Monochrome streams keep the 128-filled chroma planes.
    pub(crate) fn new(width: usize, height: usize, budget: &Budget) -> Result<FrameBuf, Error> {
        let (cw, ch) = (width / 2, height / 2);
        Ok(FrameBuf {
            y: BudgetVec::try_filled(budget, 0, width * height)?,
            cb: BudgetVec::try_filled(budget, 128, cw * ch)?,
            cr: BudgetVec::try_filled(budget, 128, cw * ch)?,
            width,
            height,
            cwidth: cw,
            cheight: ch,
        })
    }

    pub(crate) fn try_clone(&self) -> Result<FrameBuf, Error> {
        Ok(FrameBuf {
            y: self.y.try_clone()?,
            cb: self.cb.try_clone()?,
            cr: self.cr.try_clone()?,
            ..*self
        })
    }
}

/// Motion data of one coded picture (frame, or one field). Indexed MB-major:
/// mv: `mb * 16 + raster4x4` (`mb * 4 + 8x8 index` when `corners`), ref_idx/ref_id:
/// `mb * 4 + 8x8 index`.
#[derive(Debug)]
pub(crate) struct Motion {
    pub(crate) mv: [BudgetVec<[i16; 2]>; 2],
    /// Only the corner 4x4 block of each 8x8 is kept (a stored reference of a frame-only
    /// stream with direct_8x8_inference_flag, whose co-located blocks are always corners).
    pub(crate) corners: bool,
    // Encoding both reference arrays as niche options adds 0.059229% instructions on interlaced AVC.
    pub(crate) ref_idx: [BudgetVec<i8>; 2],
    pub(crate) ref_id: [BudgetVec<i32>; 2],
    /// Per MB: bit 0 intra, bit 1 field macroblock.
    pub(crate) mb_flags: BudgetVec<MacroblockFlags>,
    pub(crate) mbs: usize,
}

/// Coding flags retained with each macroblock's motion.
#[derive(Clone, Copy, Debug, Default)]
#[repr(transparent)]
pub(crate) struct MacroblockFlags(u8);

impl MacroblockFlags {
    #[inline(always)]
    pub(crate) const fn new(intra: bool, field: bool) -> Self {
        Self((intra as u8) | ((field as u8) << 1))
    }

    #[inline(always)]
    pub(crate) fn is_intra(self) -> bool {
        self.0 & 1 != 0
    }

    #[inline(always)]
    pub(crate) fn is_field(self) -> bool {
        self.0 & 2 != 0
    }
}

impl Motion {
    /// Motion of no macroblocks.
    pub(crate) fn empty(budget: &Budget) -> Motion {
        Motion {
            mv: [BudgetVec::new(budget), BudgetVec::new(budget)],
            corners: false,
            ref_idx: [BudgetVec::new(budget), BudgetVec::new(budget)],
            ref_id: [BudgetVec::new(budget), BudgetVec::new(budget)],
            mb_flags: BudgetVec::new(budget),
            mbs: 0,
        }
    }

    /// Arrays for `mbs` macroblocks, all blocks unreferenced. The current arrays are freed
    /// before the new ones are charged.
    fn reset(&mut self, mbs: usize, corners: bool) -> Result<(), Error> {
        let budget = self.mb_flags.budget().clone();
        *self = Motion::empty(&budget);
        let (mvs, blocks) = (mbs * if corners { 4 } else { 16 }, mbs * 4);
        *self = Motion {
            mv: [
                BudgetVec::try_filled(&budget, [0; 2], mvs)?,
                BudgetVec::try_filled(&budget, [0; 2], mvs)?,
            ],
            corners,
            ref_idx: [
                BudgetVec::try_filled(&budget, -1, blocks)?,
                BudgetVec::try_filled(&budget, -1, blocks)?,
            ],
            ref_id: [
                BudgetVec::try_filled(&budget, -1, blocks)?,
                BudgetVec::try_filled(&budget, -1, blocks)?,
            ],
            mb_flags: BudgetVec::try_filled(&budget, MacroblockFlags::default(), mbs)?,
            mbs,
        };
        Ok(())
    }

    pub(crate) fn alloc(&mut self, mbs: usize) -> Result<(), Error> {
        if self.mbs != mbs || self.corners {
            self.reset(mbs, false)?;
        }
        Ok(())
    }
}

impl Motion {
    /// Motion vector of 4x4 block `b4` of MB `mb` (with `corners`, b4 must be a corner block).
    #[inline(always)]
    pub(crate) fn mv_at(&self, l: usize, mb: usize, b4: usize) -> [i16; 2] {
        debug_assert!(!self.corners || matches!(b4, 0 | 3 | 12 | 15));
        if self.corners {
            self.mv[l][mb * 4 + (b4 / 8) * 2 + (b4 % 4) / 2]
        } else {
            self.mv[l][mb * 16 + b4]
        }
    }

    /// Store `full` into `self` keeping only corner motion vectors (allocation reused).
    pub(crate) fn compact_from(&mut self, full: &Motion) -> Result<(), Error> {
        if !self.corners || self.mbs != full.mbs {
            self.reset(full.mbs, true)?;
        }
        for l in 0..2 {
            for (d, s) in self.mv[l]
                .chunks_exact_mut(4)
                .zip(full.mv[l].chunks_exact(16))
            {
                d[0] = s[0];
                d[1] = s[3];
                d[2] = s[12];
                d[3] = s[15];
            }
            self.ref_idx[l].copy_from_slice(&full.ref_idx[l]);
            self.ref_id[l].copy_from_slice(&full.ref_id[l]);
        }
        self.mb_flags.copy_from_slice(&full.mb_flags);
        Ok(())
    }
}

/// A field of a frame. Its value is the field's bit in DecodedFields.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Field {
    Top = 1,
    Bottom = 2,
}

impl Field {
    /// The order of field samples and picture order counts.
    pub(crate) const ALL: [Self; 2] = [Self::Top, Self::Bottom];

    #[inline]
    pub(crate) fn index(self) -> usize {
        self as usize - 1
    }

    #[inline]
    pub(crate) fn structure(self) -> Structure {
        match self {
            Self::Top => Structure::Top,
            Self::Bottom => Structure::Bottom,
        }
    }

    pub(crate) fn opposite(self) -> Self {
        match self {
            Self::Top => Self::Bottom,
            Self::Bottom => Self::Top,
        }
    }
}

/// A coded or reference picture: a frame or one of its fields. A field's
/// discriminant is its bit in [`DecodedFields`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Structure {
    #[default]
    Frame = 0,
    Top = 1,
    Bottom = 2,
}

impl Structure {
    pub(crate) fn is_field(self) -> bool {
        self != Structure::Frame
    }

    /// The field of the other parity; a frame stays a frame.
    pub(crate) fn opposite(self) -> Structure {
        match self {
            Structure::Frame => Structure::Frame,
            Structure::Top => Structure::Bottom,
            Structure::Bottom => Structure::Top,
        }
    }

    #[inline]
    pub(crate) fn field(self) -> Option<Field> {
        match self {
            Structure::Frame => None,
            Structure::Top => Some(Field::Top),
            Structure::Bottom => Some(Field::Bottom),
        }
    }

    /// The field marking of the picture buffer that a field has (a frame: the top field's).
    pub(crate) fn parity(self) -> Parity {
        if self == Structure::Bottom {
            Parity::Bottom
        } else {
            Parity::Top
        }
    }
}

/// Which fields of a frame store have decoded samples.
#[derive(Clone, Copy, Debug)]
#[repr(u8)]
pub(crate) enum DecodedFields {
    Empty = 0,
    Top = 1,
    Bottom = 2,
    Both = 3,
}

impl DecodedFields {
    pub(crate) fn include(&mut self, field: Option<Field>) {
        let field = field.map_or(Self::Both as u8, |field| field as u8);
        *self = match *self as u8 | field {
            1 => Self::Top,
            2 => Self::Bottom,
            _ => Self::Both,
        };
    }
}

/// How a frame store's content was coded (Table 8-7 PicCodingStruct).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(crate) enum Coding {
    #[default]
    Frame,
    Mbaff,
    Fields,
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct OutputInfo {
    pub(crate) crop: (u32, u32, u32, u32),
    pub(crate) sar: (u32, u32),
    pub(crate) colour: crate::ColourDescription,
}

/// The contents of a frame buffer of the decoded picture buffer: a frame, a complementary
/// field pair or a single field. Its reference marking and output state are kept by the
/// buffer (`triergon_framing::picture_output::DecodedPictures`) that stores it.
#[derive(Debug)]
pub(crate) struct FrameStore {
    /// The frame buffer's number. A picture takes the free frame buffer with the lowest
    /// number, so buffers, and the samples they keep, are reused in a fixed order.
    pub(crate) number: usize,
    /// Shared with output pictures; the decoder writes only into an unshared buffer. None
    /// before first use and while the store's picture is being decoded.
    pub(crate) buf: Option<std::sync::Arc<FrameBuf>>,
    /// Frame motion in `motion[0]`, or top / bottom field motion in `motion[0]` / `motion[1]`.
    pub(crate) motion: [Motion; 2],
    pub(crate) uid: u32,
    pub(crate) fields: DecodedFields,
    pub(crate) coding: Coding,
    pub(crate) frame_num: u32,
    pub(crate) long_term_frame_idx: u32,
    pub(crate) poc: [i32; 2],
    pub(crate) pts: Option<i64>,
    pub(crate) non_existing: bool,
    pub(crate) info: OutputInfo,
    pub(crate) idr: bool,
}

impl FrameStore {
    /// Frame buffer `number`, empty and without samples.
    pub(crate) fn new(number: usize, budget: &Budget) -> FrameStore {
        FrameStore {
            number,
            buf: None,
            motion: [Motion::empty(budget), Motion::empty(budget)],
            uid: 0,
            fields: DecodedFields::Empty,
            coding: Coding::default(),
            frame_num: 0,
            long_term_frame_idx: 0,
            poc: [0; 2],
            pts: None,
            non_existing: false,
            info: OutputInfo::default(),
            idr: false,
        }
    }
    /// The field `field` is decoded.
    pub(crate) fn has_field(&self, field: Field) -> bool {
        self.fields as u8 & field as u8 != 0
    }
    /// PicOrderCnt of the frame / complementary field pair (8-1): min of the decoded fields.
    pub(crate) fn frame_poc(&self) -> i32 {
        match self.fields {
            DecodedFields::Top => self.poc[0],
            DecodedFields::Bottom => self.poc[1],
            DecodedFields::Empty | DecodedFields::Both => self.poc[0].min(self.poc[1]),
        }
    }
}

/// An entry of RefPicList0/1: a frame or a field of a DPB entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
// repr(C) in the measured field order: the macroblock functions load neighbouring fields together.
#[repr(C)]
pub(crate) struct RefPic {
    pub(crate) idx: usize,
    pub(crate) poc: i32,
    /// Identity used to compare reference pictures (uid << 2 | field bits).
    pub(crate) id: i32,
    /// The frame or the field of the store the entry is.
    pub(crate) parity: Structure,
    pub(crate) long: bool,
}

/// The identity of field or frame `parity` of the store `uid`.
pub(crate) fn ref_id(uid: u32, parity: Structure) -> i32 {
    ((uid as i32) << 2)
        | if parity == Structure::Frame {
            3
        } else {
            parity as i32
        }
}
