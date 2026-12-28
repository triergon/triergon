//! What decides how long the start of a stream is held: the order counts of
//! its pictures as a decoder that outputs from the first one would take them.

/// H.264: the pictures before this index wait for at least one more.
pub(super) const START_WINDOW: u32 = 20;

/// H.264 without a bitstream restriction: the start hold ends once the
/// early decoder ([`EarlyHold`]) has output this many pictures at a depth
/// below [`DEEP`].
const EARLY_OUTPUTS: u32 = 7;

/// H.264 without a bitstream restriction: from this depth the start hold
/// lasts until index [`START_WINDOW`].
const DEEP: u32 = 3;

/// H.264 without a bitstream restriction: the start hold ends at the latest
/// once more pictures are stored than MaxDpbFrames and this many. A bound
/// for streams whose early outputs keep being dropped, so that the seven
/// outputs never come, such as order counts 0, 600, 620, then 100 up by two,
/// which the reference outputs in order. No observation pins the margin;
/// every other observed hold ends by index 24.
const HOLD_MARGIN: usize = 32;

/// H.264: the order counts of the last pictures decoded that a picture's
/// displacement counts.
const RECENT: usize = 16;

/// H.264: a picture whose order count is more than this above the picture
/// before it raises a depth of 0 to 1.
pub(super) const NEXT_STEP: i32 = 2;

/// H.264 without a bitstream restriction: the start of the stream as a
/// decoder that outputs from the first picture would see it, which decides
/// when the reference's start hold ends. Its depth grows to each picture's
/// displacement; at depth 0 a B picture, or a picture more than
/// [`NEXT_STEP`] above the one before it, raises it to 1; pictures leave,
/// lowest order count first, while more wait than the depth, and one below
/// the last to leave is dropped.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct EarlyHold {
    pub(super) depth: u32,
    waiting: [i32; RECENT + 1],
    len: usize,
    last: Option<i32>,
    previous: Option<i32>,
    outputs: u32,
    /// The first output does not count: the stream starts at a non-IDR intra
    /// picture with `frame_num` 0.
    pub(super) uncounted_first: bool,
    /// The hold has ended.
    pub(super) ended: bool,
}

impl EarlyHold {
    /// Takes the next picture: its order count, the number of recent
    /// pictures above it, whether it is a B picture and whether a gap in
    /// `frame_num` comes before it.
    pub(super) fn picture(&mut self, poc: i32, displaced: u32, b: bool, gap: bool) {
        self.depth = self.depth.max(displaced.min(RECENT as u32));
        if self.depth == 0
            && (b
                || !gap
                    && self
                        .previous
                        .is_some_and(|p| poc > p.saturating_add(NEXT_STEP)))
        {
            self.depth = 1;
        }
        self.previous = Some(poc);
        self.waiting[self.len] = poc;
        self.len += 1;
        while self.len > self.depth as usize {
            let (at, &lowest) = self.waiting[..self.len]
                .iter()
                .enumerate()
                .min_by_key(|&(_, &q)| q)
                .unwrap_or((0, &poc));
            self.len -= 1;
            self.waiting[at] = self.waiting[self.len];
            if self.last.is_none_or(|last| lowest >= last) {
                if self.last.is_some() || !self.uncounted_first {
                    self.outputs += 1;
                }
                self.last = Some(lowest);
            }
        }
    }

    /// Whether the hold ends at picture `index`, with `stored` pictures
    /// stored before it: once [`EARLY_OUTPUTS`] pictures have left at a
    /// depth below [`DEEP`] (7, 8, 9 or 10 pictures by the drops and raises
    /// before), at index [`START_WINDOW`] at a deeper depth, when the depth
    /// equals MaxDpbFrames, and at the latest once more than MaxDpbFrames and
    /// [`HOLD_MARGIN`] pictures are stored.
    pub(super) fn ends(&self, index: u32, dpb_frames: u32, stored: usize) -> bool {
        if stored > dpb_frames as usize + HOLD_MARGIN {
            return true;
        }
        if self.depth < DEEP {
            self.outputs >= EARLY_OUTPUTS || self.depth == dpb_frames
        } else {
            index >= START_WINDOW || self.depth == dpb_frames
        }
    }
}

/// The order counts of the last pictures decoded.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Recent {
    pocs: [i32; RECENT],
    pub(super) len: usize,
    next: usize,
}

impl Recent {
    pub(super) fn push(&mut self, poc: i32) {
        self.pocs[self.next] = poc;
        self.next = (self.next + 1) % RECENT;
        self.len = (self.len + 1).min(RECENT);
    }

    /// The order counts, the last `count` decoded.
    pub(super) fn last(&self, count: usize) -> impl Iterator<Item = i32> + '_ {
        let count = count.min(self.len);
        (0..count).map(move |back| self.pocs[(self.next + RECENT - 1 - back) % RECENT])
    }

    /// How many of the order counts are above `poc`: the pictures it is
    /// displaced by.
    pub(super) fn above(&self, poc: i32) -> u32 {
        // Until they wrap, the order counts fill the array from the start.
        let mut above = 0;
        for &q in &self.pocs[..self.len] {
            above += u32::from(q > poc);
        }
        above
    }

    pub(super) fn clear(&mut self) {
        self.len = 0;
        self.next = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::{EarlyHold, HOLD_MARGIN};

    /// The index at which the start hold ends for pictures given as (order
    /// count, B picture), without frame_num gaps, every picture before it
    /// stored.
    fn hold_end(pictures: &[(i32, bool)], dpb_frames: u32) -> Option<u32> {
        hold_end_from(EarlyHold::default(), pictures, dpb_frames)
    }

    fn hold_end_from(
        mut hold: EarlyHold,
        pictures: &[(i32, bool)],
        dpb_frames: u32,
    ) -> Option<u32> {
        for (index, &(poc, b)) in (0u32..).zip(pictures) {
            hold.picture(poc, displaced(&pictures[..index as usize], poc), b, false);
            if hold.ends(index, dpb_frames, index as usize) {
                return Some(index);
            }
        }
        None
    }

    /// How many of the last 16 order counts are above `poc`.
    fn displaced(before: &[(i32, bool)], poc: i32) -> u32 {
        let above = before.iter().rev().take(16).filter(|&&(q, _)| q > poc);
        u32::try_from(above.count()).unwrap()
    }

    /// P frames from order count `first` in steps of 2, with B pictures at
    /// the given indices `below` P frames under the last.
    fn stream(first: i32, bs: &[(usize, usize)], count: usize) -> Vec<(i32, bool)> {
        let mut out = vec![(0, false)];
        let mut p = first - 2;
        let mut ps = vec![0];
        while out.len() < count {
            if let Some(&(_, below)) = bs.iter().find(|&&(at, _)| at == out.len()) {
                out.push((ps[ps.len() - below] - 1, true));
            } else {
                p += 2;
                ps.push(p);
                out.push((p, false));
            }
        }
        out
    }

    #[test]
    fn the_hold_ends_by_the_early_outputs() {
        // As observed: index 6 at depth 0; 8 after a B picture one below (7
        // with P frames from order count 4); 9 after one two below; 10 after
        // one below and a later one two below; 20 at depth 3.
        assert_eq!(hold_end(&stream(2, &[], 30), 16), Some(6));
        assert_eq!(hold_end(&stream(2, &[(2, 1)], 30), 16), Some(8));
        assert_eq!(hold_end(&stream(4, &[(2, 1)], 30), 16), Some(7));
        assert_eq!(hold_end(&stream(2, &[(3, 2)], 30), 16), Some(9));
        assert_eq!(hold_end(&stream(2, &[(2, 1), (5, 2)], 30), 16), Some(10));
        assert_eq!(hold_end(&stream(2, &[(4, 3)], 30), 16), Some(20));
    }

    #[test]
    fn a_first_intra_picture_with_frame_num_0_does_not_count() {
        // From a non-IDR intra picture with frame_num 0 the hold at depth 0
        // ends at index 7, not 6.
        let hold = EarlyHold {
            uncounted_first: true,
            ..EarlyHold::default()
        };
        assert_eq!(hold_end_from(hold, &stream(2, &[], 30), 16), Some(7));
    }

    #[test]
    fn the_hold_ends_when_the_depth_reaches_max_dpb_frames() {
        // A B picture two below at MaxDpbFrames 2, or three below at 3,
        // releases the hold itself; three below at MaxDpbFrames 2 it holds to
        // index 20.
        assert_eq!(hold_end(&stream(2, &[(4, 2)], 30), 2), Some(4));
        assert_eq!(hold_end(&stream(2, &[(5, 3)], 30), 3), Some(5));
        assert_eq!(hold_end(&stream(2, &[(4, 3)], 30), 2), Some(20));
    }

    #[test]
    fn the_hold_ends_once_more_pictures_are_stored_than_it_can_hold() {
        // 0, 30000 (a step raising the depth to 1), 30010, then 50, 51, 52
        // and on (depth 2): every later picture leaves below the last output
        // and is dropped, so the seven outputs never come. The hold ends
        // once more than MaxDpbFrames (3) and the margin are stored.
        let pictures: Vec<_> = [0, 30_000, 30_010]
            .into_iter()
            .chain(50..30_000)
            .map(|poc| (poc, false))
            .collect();
        assert_eq!(
            hold_end(&pictures, 3),
            Some(3 + u32::try_from(HOLD_MARGIN).unwrap() + 1)
        );
        let mut hold = EarlyHold::default();
        for (index, &(poc, b)) in pictures.iter().enumerate().take(1000) {
            hold.picture(poc, displaced(&pictures[..index], poc), b, false);
        }
        assert_eq!((hold.depth, hold.outputs), (2, 2));
    }
}
