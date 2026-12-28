//! What a packet presents: the page's drawn regions with their palettes, kept
//! in the decoder's slots until the next call.
use super::epoch::{Epoch, Region};
use super::palette::DEFAULT;
use super::{AutomaticPalette, Decoder, Status, push_exact};
use crate::dvb::{Depth, Size};
use triergon_core::{BudgetVec, Result};

/// One presented subtitle; valid until the next call.
#[derive(Clone, Copy, Debug)]
pub struct Subtitle<'a> {
    /// Microseconds; `None` when unknown.
    pub pts: Option<i64>,
    // Omitting the constant start adds 0.268% instructions on a DVB object-order stream.
    /// Milliseconds after `pts` the subtitle shows; always 0.
    pub start_display_ms: u32,
    /// Milliseconds after `pts` the subtitle ends: the page's time-out, a
    /// whole number of seconds, or with
    /// [`Options::end_from_next`](super::Options::end_from_next) one
    /// millisecond before the next display set, `u32::MAX` when that starts
    /// within the same millisecond.
    pub end_display_ms: u32,
    /// The display size rectangle positions refer to, as the receiver keeps
    /// it: the first display definition's, or 720 × 576 once a packet held a
    /// page, a region and an object segment without one; `None` before.
    pub display_size: Option<Size>,
    slots: &'a [Slot],
    epoch: &'a Epoch,
}

impl<'a> Subtitle<'a> {
    /// The rectangles, bottom of the page's region list first.
    pub fn rects(self) -> impl ExactSizeIterator<Item = Rect<'a>> {
        let epoch = self.epoch;
        self.slots.iter().map(move |slot| Rect {
            x: slot.x,
            y: slot.y,
            width: slot.width,
            height: slot.height,
            palette: &slot.palette[..1 << slot.depth.bits()],
            colours: &slot.palette,
            pixels: match slot.region {
                Some(index) => epoch.region_at(index).pixels(),
                None => slot.pixels.as_slice(),
            },
        })
    }
}

/// One region's bitmap on the page.
#[derive(Clone, Copy, Debug)]
pub struct Rect<'a> {
    /// Left edge in display pixels: the region's place on the page plus the
    /// display window's horizontal offset.
    pub x: i32,
    /// Top edge in display pixels: the region's place on the page plus the
    /// display window's vertical offset.
    pub y: i32,
    /// Width in pixels.
    pub width: u16,
    /// Height in pixels.
    pub height: u16,
    /// ARGB words, alpha in the top byte; `1 << depth` of them.
    pub palette: &'a [u32],
    /// The colour of every pixel value, `palette` first. A region recomposed
    /// at a smaller depth without a fill keeps pixel values past `palette`;
    /// as in the reference, they are transparent, or under the automatic
    /// palette take the levels it ranked them at.
    pub colours: &'a [u32; 256],
    /// `width * height` indices into `colours`, row by row.
    pub pixels: &'a [u8],
}

/// A presented rectangle. Its pixels stay in the region until a later
/// segment of the same packet changes the epoch; they are copied then.
#[derive(Debug)]
pub(super) struct Slot {
    x: i32,
    y: i32,
    width: u16,
    height: u16,
    depth: Depth,
    palette: [u32; 256],
    /// The epoch region holding the pixels, or `None` once copied.
    region: Option<usize>,
    pub(super) pixels: BudgetVec<u8>,
}

/// The display size before any display definition.
const DEFAULT_DISPLAY: Size = Size {
    width: 720,
    height: 576,
};

/// The subtitle of the current call: its clock and the rectangles in use.
#[derive(Clone, Copy, Debug)]
pub(super) struct Presented {
    pts: Option<i64>,
    end_display_ms: u32,
    rects: usize,
    /// The subtitle is output; one built only for its automatic palettes is
    /// not.
    output: bool,
}

impl Decoder {
    /// What the packet presented, once it is decoded.
    pub(super) fn status(&self) -> Status<'_> {
        match self.presented {
            Some(p) if p.output => Status::Ready(Subtitle {
                pts: p.pts,
                start_display_ms: 0,
                end_display_ms: p.end_display_ms,
                display_size: self.display_size,
                slots: &self.slots[..p.rects],
                epoch: &self.epoch,
            }),
            _ => Status::Nothing,
        }
    }

    /// Once a packet held a display set, a stream without a display definition
    /// has the default display size.
    pub(super) fn settle_display_size(&mut self) {
        if self.held.display_set() {
            self.display_size.get_or_insert(DEFAULT_DISPLAY);
        }
    }

    /// Whether `region` is presented with the automatic palette.
    fn automatic(&self, region: &Region) -> bool {
        match self.options.automatic_palette {
            AutomaticPalette::Never => false,
            AutomaticPalette::WithoutClut | AutomaticPalette::WithoutClutOnce => {
                self.epoch.tables(region.clut).is_none()
            }
            AutomaticPalette::Always => true,
        }
    }

    /// The work of presenting the page now: the automatic palettes to
    /// compute, and the pixels of its rectangles.
    pub(super) fn present_work(&self) -> (u64, u64) {
        if self.page.version.is_none() || self.presented.is_some() {
            return (0, 0);
        }
        self.page
            .placements
            .iter()
            .filter_map(|placement| self.epoch.drawn_region(placement.region))
            .fold((0, 0), |(palettes, pixels), (_, region)| {
                let palette = if self.automatic(region) {
                    region.automatic_palette_work()
                } else {
                    0
                };
                (palettes + palette, pixels + region.pixels().len() as u64)
            })
    }

    /// Present the page as it stands, unless no page was composed yet or this
    /// packet presented already. Without `output` the subtitle is built, its
    /// automatic palettes computed, but not output.
    pub(super) fn present(
        &mut self,
        pts: Option<i64>,
        end_display_ms: u32,
        output: bool,
    ) -> Result<()> {
        if self.page.version.is_none() || self.presented.is_some() {
            return Ok(());
        }
        self.settle_display_size();
        let (dx, dy) = self.page.display.map_or((0, 0), |d| d.offset);
        let mut count = 0;
        for placement in self.page.placements.iter().rev() {
            let Some((index, region)) = self.epoch.drawn_region(placement.region) else {
                continue;
            };
            if count == self.slots.len() {
                let slot = Slot {
                    x: 0,
                    y: 0,
                    width: 0,
                    height: 0,
                    depth: Depth::Two,
                    palette: [0; 256],
                    region: None,
                    pixels: BudgetVec::new(&self.budget),
                };
                push_exact(&mut self.slots, slot)?;
            }
            let automatic = self.automatic(region);
            let table = self
                .epoch
                .tables(region.clut)
                .unwrap_or(&DEFAULT)
                .get(region.depth);
            let slot = &mut self.slots[count];
            slot.x = i32::from(placement.x) + i32::from(dx);
            slot.y = i32::from(placement.y) + i32::from(dy);
            slot.width = region.width;
            slot.height = region.height;
            slot.depth = region.depth;
            slot.region = Some(index);
            if automatic {
                slot.palette = *self.epoch.automatic_palette(index, &mut self.census)?;
            } else {
                let (defined, rest) = slot.palette.split_at_mut(table.len());
                defined.copy_from_slice(table);
                rest.fill(0);
            }
            count += 1;
        }
        self.presented = Some(Presented {
            pts,
            end_display_ms,
            rects: count,
            output,
        });
        Ok(())
    }

    /// The work of [`detach`](Self::detach): the pixels it copies.
    pub(super) fn detach_work(&self) -> u64 {
        let count = self.presented.map_or(0, |p| p.rects);
        self.slots[..count]
            .iter()
            .filter_map(|slot| slot.region)
            .map(|index| self.epoch.region_at(index).pixels().len() as u64)
            .sum()
    }

    /// Copy the presented pixels out of the regions before a segment of the
    /// same packet changes them.
    pub(super) fn detach(&mut self) -> Result<()> {
        let count = self.presented.map_or(0, |p| p.rects);
        for slot in &mut self.slots[..count] {
            if let Some(index) = slot.region {
                slot.pixels.clear();
                slot.pixels
                    .try_extend_from_slice(self.epoch.region_at(index).pixels())?;
                slot.region = None;
            }
        }
        Ok(())
    }
}
