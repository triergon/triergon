//! Sample planes, frames and per-picture side information.

use std::sync::Arc;

use triergon_codec::{Budget, BudgetVec, Error};

pub(crate) use triergon_pixel::{Frame, FramePlane as Plane, FramePool, FrameRef, SharedFrame};

/// Sample storage type: u8 for 8-bit streams, u16 for 9..10-bit streams.
pub(crate) trait Pixel:
    crate::kernels::Kernels + Copy + Default + Send + Sync + 'static + PartialEq + core::fmt::Debug
{
    fn to_i32(self) -> i32;
    fn from_i32(v: i32) -> Self;
    const IS_U8: bool;
    fn view(f: &FrameRef) -> Option<&Frame<Self>>;
}

impl Pixel for u8 {
    #[inline(always)]
    fn to_i32(self) -> i32 {
        self as i32
    }
    #[inline(always)]
    fn from_i32(v: i32) -> Self {
        v as u8
    }
    const IS_U8: bool = true;
    fn view(f: &FrameRef) -> Option<&Frame<Self>> {
        match f {
            FrameRef::U8(f) => Some(f),
            FrameRef::U16(_) => None,
        }
    }
}

impl Pixel for u16 {
    #[inline(always)]
    fn to_i32(self) -> i32 {
        self as i32
    }
    #[inline(always)]
    fn from_i32(v: i32) -> Self {
        v as u16
    }
    const IS_U8: bool = false;
    fn view(f: &FrameRef) -> Option<&Frame<Self>> {
        match f {
            FrameRef::U16(f) => Some(f),
            FrameRef::U8(_) => None,
        }
    }
}

/// A picture being written by the decoder.
#[derive(Debug)]
pub(crate) enum AnyFrame {
    U8(Frame<u8>),
    U16(Frame<u16>),
}

impl AnyFrame {
    pub(crate) fn share(self, pool: &Arc<FramePool>) -> FrameRef {
        match self {
            Self::U8(frame) => FrameRef::U8(SharedFrame::new(frame, pool)),
            Self::U16(frame) => FrameRef::U16(SharedFrame::new(frame, pool)),
        }
    }
}

/// Motion vector in quarter luma samples.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub(crate) struct Mv {
    pub(crate) x: i16,
    pub(crate) y: i16,
}

impl Mv {
    pub(crate) const ZERO: Mv = Mv { x: 0, y: 0 };
    #[inline(always)]
    pub(crate) fn new(x: i32, y: i32) -> Mv {
        Mv {
            x: x as i16,
            y: y as i16,
        }
    }
}

/// Motion of one 4x4 luma block. `ref_idx[l] < 0` means list l is unused; the matching mv is zero.
#[derive(Clone, Copy, Eq, Debug)]
#[repr(C)]
pub(crate) struct PuMotion {
    pub(crate) mv: [Mv; 2],
    pub(crate) ref_idx: [i8; 2],
}

impl PartialEq for PuMotion {
    /// Field-wise equality evaluated on packed words (two compares instead of six).
    #[inline(always)]
    fn eq(&self, o: &Self) -> bool {
        self.key() == o.key()
    }
}

impl Default for PuMotion {
    fn default() -> Self {
        PuMotion {
            mv: [Mv::ZERO; 2],
            ref_idx: [-1, -1],
        }
    }
}

impl PuMotion {
    #[inline(always)]
    fn key(&self) -> (u64, u16) {
        let m = |v: Mv| (v.x as u16 as u64) | ((v.y as u16 as u64) << 16);
        (
            m(self.mv[0]) | (m(self.mv[1]) << 32),
            (self.ref_idx[0] as u8 as u16) | ((self.ref_idx[1] as u8 as u16) << 8),
        )
    }
    #[inline(always)]
    pub(crate) fn is_inter(&self) -> bool {
        self.ref_idx[0] >= 0 || self.ref_idx[1] >= 0
    }
}

/// Collocated motion (16x16 granularity) kept with a reference picture for TMVP.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ColMv {
    pub(crate) mv: [Mv; 2],
    pub(crate) ref_poc: [i32; 2],
    /// bit0/1: predFlagL0/L1, bit2/3: L0/L1 reference was long-term.
    flags: u8,
}

impl ColMv {
    #[inline]
    pub(crate) fn set_reference(&mut self, list: usize, poc: i32, long_term: bool) {
        self.ref_poc[list] = poc;
        self.flags |= 1 << list;
        if long_term {
            self.flags |= 4 << list;
        }
    }

    #[inline]
    pub(crate) fn predicts_from(&self, list: usize) -> bool {
        self.flags & (1 << list) != 0
    }

    #[inline]
    pub(crate) fn uses_long_term(&self, list: usize) -> bool {
        self.flags & (4 << list) != 0
    }
}

/// Collocated motion of a picture, `w16` blocks to a row.
#[derive(Debug)]
pub(crate) struct ColMotion {
    pub(crate) w16: usize,
    pub(crate) data: BudgetVec<ColMv>,
}

impl ColMotion {
    /// Default (unused) motion for a picture of this luma size.
    pub(crate) fn try_new(budget: &Budget, width: usize, height: usize) -> Result<Self, Error> {
        let w16 = width.div_ceil(16);
        let h16 = height.div_ceil(16);
        let len = w16.checked_mul(h16).ok_or(Error::Overflow)?;
        Ok(ColMotion {
            w16,
            data: BudgetVec::try_filled(budget, ColMv::default(), len)?,
        })
    }
}
