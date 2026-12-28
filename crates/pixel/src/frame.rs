//! Charged storage shared by decoded-picture buffers and their callers.

use std::sync::{Arc, Mutex, Weak};

use triergon_core::{Budget, BudgetVec, Error};

/// One decoded sample plane and its coded geometry.
#[derive(Debug)]
pub struct FramePlane<P> {
    /// Samples including any padding at the right of a row.
    pub data: BudgetVec<P>,
    /// Samples between the starts of successive rows.
    pub stride: usize,
    /// Coded samples in a row, excluding padding.
    pub width: usize,
    /// Coded rows in the plane.
    pub height: usize,
}

impl<P: Copy> FramePlane<P> {
    fn filled(
        budget: &Budget,
        width: usize,
        height: usize,
        stride: usize,
        fill: P,
    ) -> Result<Self, Error> {
        let len = stride.checked_mul(height).ok_or(Error::Overflow)?;
        Ok(Self {
            data: BudgetVec::try_filled(budget, fill, len)?,
            stride,
            width,
            height,
        })
    }

    /// Allocate and fill a plane, rounding its stride up to a multiple of 32 samples.
    pub fn try_new(budget: &Budget, width: usize, height: usize, fill: P) -> Result<Self, Error> {
        let stride = width.checked_add(31).ok_or(Error::Overflow)? & !31;
        Self::filled(budget, width, height, stride, fill)
    }

    fn take_storage(&mut self) -> Self {
        let empty = BudgetVec::new(self.data.budget());
        Self {
            data: std::mem::replace(&mut self.data, empty),
            ..*self
        }
    }
}

/// Three decoded sample planes whose allocations carry their live-storage charges.
#[derive(Debug)]
pub struct Frame<P> {
    /// Y, Cb and Cr, in that order.
    pub planes: [FramePlane<P>; 3],
}

impl<P: Copy> Frame<P> {
    /// Allocate a 4:2:0 frame with padded rows and chroma dimensions rounded up.
    pub fn try_new(budget: &Budget, width: usize, height: usize, fill: P) -> Result<Self, Error> {
        let chroma = (width.div_ceil(2), height.div_ceil(2));
        Self::with_planes(budget, [(width, height), chroma, chroma], fill)
    }

    /// Allocate three padded planes with the given coded sample widths and heights.
    pub fn with_planes(
        budget: &Budget,
        sizes: [(usize, usize); 3],
        fill: P,
    ) -> Result<Self, Error> {
        let [(w0, h0), (w1, h1), (w2, h2)] = sizes;
        Ok(Self {
            planes: [
                FramePlane::try_new(budget, w0, h0, fill)?,
                FramePlane::try_new(budget, w1, h1, fill)?,
                FramePlane::try_new(budget, w2, h2, fill)?,
            ],
        })
    }

    /// Allocate tightly packed 4:2:0 planes, each filled with its initial sample.
    pub fn packed(
        budget: &Budget,
        width: usize,
        height: usize,
        [y, cb, cr]: [P; 3],
    ) -> Result<Self, Error> {
        let (cw, ch) = (width.div_ceil(2), height.div_ceil(2));
        Ok(Self {
            planes: [
                FramePlane::filled(budget, width, height, width, y)?,
                FramePlane::filled(budget, cw, ch, cw, cb)?,
                FramePlane::filled(budget, cw, ch, cw, cr)?,
            ],
        })
    }

    /// A frame with no samples or allocation.
    pub fn empty(budget: &Budget) -> Self {
        Self {
            planes: std::array::from_fn(|_| FramePlane {
                data: BudgetVec::new(budget),
                stride: 0,
                width: 0,
                height: 0,
            }),
        }
    }

    /// Copy the samples and charge the copy to the same budget as the source.
    pub fn try_clone(&self) -> Result<Self, Error> {
        fn plane<P: Copy>(p: &FramePlane<P>) -> Result<FramePlane<P>, Error> {
            Ok(FramePlane {
                data: p.data.try_clone()?,
                ..*p
            })
        }
        let [y, cb, cr] = &self.planes;
        Ok(Self {
            planes: [plane(y)?, plane(cb)?, plane(cr)?],
        })
    }

    /// Whether the coded luma plane has these sample dimensions.
    pub fn same_geometry(&self, width: usize, height: usize) -> bool {
        self.planes[0].width == width && self.planes[0].height == height
    }

    fn take_storage(&mut self) -> Self {
        Self {
            planes: self.planes.each_mut().map(FramePlane::take_storage),
        }
    }
}

mod sealed {
    use std::sync::Mutex;

    use super::{Frame, FramePool};

    pub trait PoolSlot: Sized {
        fn slot(pool: &FramePool) -> &Mutex<Option<Frame<Self>>>;
    }

    impl PoolSlot for u8 {
        fn slot(pool: &FramePool) -> &Mutex<Option<Frame<Self>>> {
            &pool.u8
        }
    }

    impl PoolSlot for u16 {
        fn slot(pool: &FramePool) -> &Mutex<Option<Frame<Self>>> {
            &pool.u16
        }
    }
}

/// The two sample storage widths supported by shared decoded frames.
pub trait FrameSample: sealed::PoolSlot + Copy {}

impl FrameSample for u8 {}
impl FrameSample for u16 {}

/// Holds at most one spare frame per sample width. A shared frame returns its
/// storage after its last holder drops, while the original charge stays live.
#[derive(Debug, Default)]
pub struct FramePool {
    u8: Mutex<Option<Frame<u8>>>,
    u16: Mutex<Option<Frame<u16>>>,
}

impl FramePool {
    /// Take a frame with the given coded luma dimensions.
    /// A spare of a different geometry is released.
    pub fn take<P: FrameSample>(&self, width: usize, height: usize) -> Option<Frame<P>> {
        P::slot(self)
            .lock()
            .ok()?
            .take()
            .filter(|f| f.same_geometry(width, height))
    }

    fn put<P: FrameSample>(&self, frame: &mut Frame<P>) {
        if let Ok(mut spare) = P::slot(self).lock()
            && spare.is_none()
        {
            *spare = Some(frame.take_storage());
        }
    }
}

/// Sample storage retained by a decoder or a caller. The pool is weakly held,
/// so a caller can keep a frame after the decoder drops.
#[derive(Debug)]
pub struct SharedFrame<P: FrameSample> {
    frame: Frame<P>,
    pool: Weak<FramePool>,
}

impl<P: FrameSample> SharedFrame<P> {
    /// Share a frame with output pictures and return its storage to this pool on last drop.
    pub fn new(frame: Frame<P>, pool: &Arc<FramePool>) -> Arc<Self> {
        Arc::new(Self {
            frame,
            pool: Arc::downgrade(pool),
        })
    }

    /// Recover a frame for decoding when this is its sole owner.
    /// Returns the original handle otherwise.
    pub fn reclaim(mut frame: Arc<Self>) -> Result<Frame<P>, Arc<Self>> {
        if let Some(shared) = Arc::get_mut(&mut frame) {
            shared.pool = Weak::new();
            Ok(shared.frame.take_storage())
        } else {
            Err(frame)
        }
    }
}

impl<P: FrameSample> core::ops::Deref for SharedFrame<P> {
    type Target = Frame<P>;

    #[inline]
    fn deref(&self) -> &Frame<P> {
        &self.frame
    }
}

impl<P: FrameSample> Drop for SharedFrame<P> {
    fn drop(&mut self) {
        if let Some(pool) = self.pool.upgrade() {
            pool.put(&mut self.frame);
        }
    }
}

/// A retained frame of byte or word samples.
#[derive(Clone, Debug)]
pub enum FrameRef {
    /// Byte samples.
    U8(Arc<SharedFrame<u8>>),
    /// Word samples.
    U16(Arc<SharedFrame<u16>>),
}
