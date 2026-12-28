//! Renders evaluated and shaped events into positioned alpha images,
//! with complex shaping and unhinted outlines.
//! Translated from libass 0.17.5 (see `docs/provenance.md`).

mod bitmaps;
mod cache;
mod collisions;
#[cfg(test)]
#[path = "../../../font/tests/support/mod.rs"]
#[allow(unreachable_pub, reason = "the fixture also serves integration tests")]
mod font_fixture;
mod fonts;
mod geometry;
mod images;
mod items;
mod kept;
mod layout;
mod outlines;
mod pipeline;
mod placement;
mod plans;
mod shaping;
mod table;
mod text;
mod vertical;
mod wrap;

use triergon_core::{Budget, BudgetVec, Error, Result, Rounding, Time, TimeBase, WorkBudget};

use crate::Script;
use collisions::{EventBox, History};
pub use fonts::Fonts;
use geometry::Canvas;
pub use geometry::{CacheLimits, FrameMargins, Settings, Size};
pub use images::{Change, Image, ImageKind};
use pipeline::Pipeline;

/// One rendered frame.
#[derive(Clone, Copy, Debug)]
pub struct Frame<'r> {
    /// The images, in drawing order.
    pub images: &'r [Image],
    /// How they differ from the previous frame's, as `ass_render_frame`
    /// reports it.
    pub change: Change,
}

fn from_26_6(x: i32) -> f64 {
    f64::from(x) / 64.0
}

const SPARE_BYTES: usize = 128;

/// Keeps enough slack for similarly sized events and releases larger excesses.
#[inline]
pub(super) fn fit<T>(store: &mut BudgetVec<T>) -> Result<()> {
    let spare = SPARE_BYTES / size_of::<T>().max(1);
    if store.capacity() - store.len() > spare {
        store.try_shrink_to(store.len() + spare)?;
    }
    Ok(())
}

/// A position on the script's timeline in signed whole milliseconds.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Timestamp(i64);

impl Timestamp {
    /// A position already expressed in whole milliseconds.
    pub const fn from_milliseconds(milliseconds: i64) -> Self {
        Self(milliseconds)
    }
}

impl TryFrom<Time> for Timestamp {
    type Error = Error;

    /// Rounds down to whole milliseconds. Returns `Overflow` outside the
    /// range of a signed 64-bit millisecond count.
    fn try_from(time: Time) -> Result<Self> {
        time.to_i64_ticks(TimeBase::MILLISECONDS, Rounding::Floor)
            .map(Self)
    }
}

/// Renders frames of scripts as libass's renderer does.
///
/// See the [crate's compositing example](crate#usage) for rendering into an RGBA frame.
#[derive(Debug)]
pub struct Renderer {
    canvas: Canvas,
    pipeline: Pipeline,
    /// The images of the last frame rendered, which [`Frame`] shows.
    last_frame: BudgetVec<Image>,
    /// The frame being assembled, then the one before it.
    next_frame: BudgetVec<Image>,
    boxes: BudgetVec<EventBox>,
    histories: BudgetVec<History>,
    used: collisions::Fixed,
    /// The work the last call to [`Renderer::render`] spent.
    #[cfg(feature = "work-probe")]
    work_spent: u64,
}

impl Renderer {
    /// A renderer for `settings` drawing with `fonts`, whose storage is
    /// charged to `budget`.
    ///
    /// # Errors
    ///
    /// `Invalid` for a frame with a side of 0, which libass draws nothing in;
    /// `Policy` when parsing the attached fonts takes more work than
    /// [`Settings::work`] or [`Settings::DEFAULT_WORK`], whichever is greater;
    /// and the budget's errors.
    pub fn new(budget: &Budget, settings: &Settings, fonts: &Fonts) -> Result<Self> {
        let mut work = WorkBudget::new(settings.work.max(Settings::DEFAULT_WORK));
        Ok(Self {
            canvas: Canvas::new(settings)?,
            pipeline: Pipeline::new(budget, fonts, &mut work)?,
            last_frame: BudgetVec::new(budget),
            next_frame: BudgetVec::new(budget),
            boxes: BudgetVec::new(budget),
            histories: BudgetVec::new(budget),
            used: collisions::Fixed::new(budget),
            #[cfg(feature = "work-probe")]
            work_spent: 0,
        })
    }

    /// The frame of `script` at `now` milliseconds: its images, in the order
    /// libass lists them (event by event in layer and read order, each
    /// event's background, shadows, borders and fills; fully transparent
    /// images left out), and how they differ from the previous frame's.
    /// Each renderer keeps its own collision placements for later frames.
    ///
    /// A script without events gives no images and [`Change::Content`], as
    /// libass gives when it renders nothing; the next frame is then compared
    /// with the last one that was rendered.
    ///
    /// # Errors
    ///
    /// Returns budget errors for storage; `Policy` past [`Settings::work`] or
    /// when one glyph exceeds the work limit of its font; or `Unsupported`
    /// when a selected font requires unsupported character mapping, AAT
    /// layout, or default glyph hinting. The previous frame is kept for
    /// comparison after an error.
    pub fn render(&mut self, script: &Script, now: Timestamp) -> Result<Frame<'_>> {
        if script.events().is_empty() {
            #[cfg(feature = "work-probe")]
            {
                self.work_spent = 0;
            }
            return Ok(Frame {
                images: &[],
                change: Change::Content,
            });
        }
        // One budget bounds the whole frame: every event's evaluation, font
        // selection, shaping, layout and drawing, and collision handling.
        let mut work = WorkBudget::new(self.canvas.settings.work);
        let change = self.render_frame(script, now.0, &mut work);
        #[cfg(feature = "work-probe")]
        {
            self.work_spent = work.spent();
        }
        Ok(Frame {
            images: &self.last_frame,
            change: change?,
        })
    }

    /// The work units the last call to [`Renderer::render`] spent: 0 for a
    /// script without events, and for a frame refused past
    /// [`Settings::work`] what it spent before the charge it refused. A
    /// development aid, with the `work-probe` feature.
    #[cfg(feature = "work-probe")]
    pub fn work_spent(&self) -> u64 {
        self.work_spent
    }

    fn render_frame(&mut self, script: &Script, now: i64, work: &mut WorkBudget) -> Result<Change> {
        let settings = &self.canvas.settings;
        let pipeline = &mut self.pipeline;
        pipeline.begin_frame(script, &settings.cache, work)?;
        let geometry = self.canvas.place(script);
        let boxes = &mut self.boxes;
        boxes.clear();
        for index in 0..script.events().len() {
            if script.events()[index].is_shown_at(now)
                && let Some(event) = pipeline.render_event(script, index, now, &geometry, work)?
            {
                boxes.try_push(event)?;
            }
        }
        // libass sorts by layer and read order with qsort, which glibc runs
        // as a stable merge sort, and a ReadOrder repeats (0 for every event
        // of a whole script): equal keys keep the script's order. Boxes are
        // collected in that order, so the event index completes the key and
        // the sort needs no scratch.
        boxes
            .as_mut_slice()
            .sort_unstable_by_key(|b| (b.layer, b.read_order, b.event));
        // Publish collision placements only after the frame is complete.
        let saved = collisions::history(&mut self.histories, script, &pipeline.budget)?;
        for layer in boxes.as_mut_slice().chunk_by_mut(|a, b| a.layer == b.layer) {
            collisions::fix(
                layer,
                saved,
                pipeline.event_images.as_mut_slice(),
                &mut self.used,
                self.canvas.height,
                work,
            )?;
        }
        let next = &mut self.next_frame;
        next.clear();
        for b in boxes.as_slice() {
            for image in &pipeline.event_images[b.images.clone()] {
                next.try_push(image.clone())?;
            }
        }
        for b in boxes.as_slice() {
            b.publish(saved);
        }
        images::drop_transparent(next);
        let change = Change::between(&self.last_frame, next);
        std::mem::swap(&mut self.last_frame, next);
        // Releasing the previous frame may let more cached values go.
        next.clear();
        Ok(change)
    }
}
