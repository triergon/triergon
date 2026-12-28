//! The storage of decoded objects' pixels.
use super::Rect;
use super::state::Object;
use triergon_core::{Budget, BudgetVec, Bytes, BytesWriter, Error, Result};

/// Plane storage. A display writes the last display's buffer again in place
/// once the caller has released its rectangles, so its pages stay resident:
/// each decoded rectangle's pixels in turn, sliced into the rectangles when the
/// display is stored. Otherwise each plane is its own allocation, and the
/// largest becomes the next display's buffer.
#[derive(Debug, Default)]
pub(super) enum Planes {
    #[default]
    None,
    /// The last display's buffer.
    Kept(Bytes),
    /// The buffer a display writes, and where its next plane starts.
    Writing(BytesWriter, usize),
    /// A display's largest plane so far, each in its own allocation.
    Fresh(Bytes),
}

impl Planes {
    /// The `area` pixels of `object`, or `None` when its RLE does not fill
    /// them. Pixels written to the last display's buffer are an empty view of
    /// `packet` until the display is [stored](Self::store).
    pub(super) fn decode(
        &mut self,
        object: &Object,
        area: usize,
        packet: &Bytes,
        budget: &Budget,
    ) -> Result<Option<Bytes>> {
        *self = match std::mem::take(self) {
            Self::Kept(kept) => kept
                .try_into_writer()
                .map_or(Self::None, |planes| Self::Writing(planes, 0)),
            planes => planes,
        };
        if let Self::Writing(planes, at) = self {
            if !planes.try_write_at(*at, area, |plane| Ok::<_, Error>(object.fill(plane)))? {
                return Ok(None);
            }
            *at += area;
            return packet.slice(0..0).map(Some);
        }
        let mut plane = BudgetVec::new(budget);
        plane.try_resize(area, 0)?;
        if !object.fill(&mut plane) {
            return Ok(None);
        }
        let pixels = plane.freeze().map_err(|failure| failure.error)?;
        if !matches!(self, Self::Fresh(largest) if largest.len() >= pixels.len()) {
            *self = Self::Fresh(pixels.clone());
        }
        Ok(Some(pixels))
    }

    /// Ends a display: slices the pixels of `rectangles` from the buffer they
    /// were written to, and keeps a buffer for the next display.
    pub(super) fn store(&mut self, rectangles: &mut [Rect]) -> Result<()> {
        *self = match std::mem::take(self) {
            Self::Writing(planes, _) => {
                // Each decoded rectangle takes the next width * height bytes of
                // the buffer; the others have no pixels.
                let planes = planes.finish();
                let mut at = 0;
                for rect in rectangles {
                    let area = usize::from(rect.width) * usize::from(rect.height);
                    if area != 0 {
                        rect.pixels = planes.slice(at..at + area)?;
                        at += area;
                    }
                }
                Self::Kept(planes)
            }
            Self::Fresh(planes) => Self::Kept(planes),
            planes => planes,
        };
        Ok(())
    }
}
