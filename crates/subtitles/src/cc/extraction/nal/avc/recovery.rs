//! Recovery of a stream that does not start at an IDR picture: at a reference
//! picture a recovery point names, or at the end of the reorder window above
//! the first intra picture.

use super::{Avc, AvcHeld, AvcState};
use crate::cc::extraction::nal::Decode;
use crate::cc::video::avc;
use triergon_framing::avc::AvcSps;
use triergon_framing::picture_output::PictureId;

/// H.264 streams that start without an IDR picture: whether a B picture
/// comes among the first [`START_WINDOW`](super::START_WINDOW) + 1 pictures.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum BWindow {
    #[default]
    Open,
    Seen,
    Closed,
}

/// H.264: a stream that recovered at depth 0 while the [`BWindow`] was
/// open. A B picture in the window drops the first picture above the intra
/// picture and keeps the intra picture; none keeps the first picture above
/// and drops the intra picture unless it is kept. The frames, in the frames
/// kept until the choice is made.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct StartChoice {
    pub(super) key: Option<usize>,
    pub(super) above: Option<usize>,
}

/// H.264: the first intra picture of a stream decoded before it recovers.
#[derive(Clone, Copy, Debug)]
pub(super) struct Key {
    /// Its order count, until the pictures above it recover the stream.
    poc: Option<i32>,
    /// The pictures above it decoded since.
    above: u32,
    /// Where it is stored.
    pub(super) id: Option<PictureId>,
    /// Whether it is kept when the stream recovers at depth 0: the stream's
    /// first picture, with a `frame_num` other than 0.
    kept: bool,
    /// Whether it is a reference picture.
    reference: bool,
}

/// Progress towards the first displayable picture.
#[repr(u32)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Recovery {
    #[default]
    Searching,
    /// The frame number named by a recovery point SEI.
    Awaiting(u32),
    Complete,
}

impl AvcState {
    /// Whether the first intra picture can recover the stream: a reference
    /// picture, or one kept at depth 0.
    fn key_recovers(&self) -> bool {
        self.key
            .is_some_and(|key| key.reference || key.kept && self.recovery_depth() == 0)
    }

    /// The reorder depth that decides recovery: at least 1 after a B picture
    /// in the [`BWindow`].
    fn recovery_depth(&self) -> u32 {
        if self.b_window == BWindow::Seen {
            self.depth.max(1)
        } else {
            self.depth
        }
    }
}

impl Decode<Avc> {
    /// Recovery of a stream that did not start at an IDR picture, as the
    /// module documentation describes: marks `held` as an intra picture
    /// before recovery or the stream's first, and returns whether the
    /// picture is its first intra picture and whether it is one of those
    /// above it that are not recovered.
    #[inline(always)]
    pub(super) fn avc_recovery(
        &mut self,
        slice: &avc::Slice,
        recovery: Option<u32>,
        fields: &AvcSps,
        order: i32,
        held: &mut AvcHeld,
    ) -> (bool, bool) {
        let header = &slice.header;
        let state = &mut self.codec.output;
        if slice.idr {
            state.recovery = Recovery::Complete;
        }
        if let Some(count) = recovery
            && state.recovery == Recovery::Searching
        {
            let max_frame_num = 1u32 << fields.frame_num_bits.min(16);
            state.recovery =
                Recovery::Awaiting(u32::from(header.frame_num).wrapping_add(count) % max_frame_num);
        }
        // Before recovery: the pictures above the first intra picture up to
        // the reorder depth are not recovered, and the stream recovers at the
        // last of them; at depth 0 at the first, where the intra picture is
        // kept only as the stream's first picture with `frame_num` other than
        // 0. During the start hold the depth at its end decides.
        // Intra pictures decoded before recovery are output only when they
        // are reference pictures, or a non-reference one that is the
        // stream's first picture with `frame_num` other than 0.
        let key = header.intra() && slice.reference;
        let first_key = state.recovery != Recovery::Complete
            && state.key.is_none()
            && header.intra()
            && (slice.reference || state.decoded == 1 && header.frame_num != 0);
        // The reference picture a recovery point names, and the first intra
        // picture's order count before this picture.
        let target =
            slice.reference && state.recovery == Recovery::Awaiting(u32::from(header.frame_num));
        let key_poc = state.key.and_then(|first| first.poc);
        let deferring = state.holds && !state.early.ended;
        if state.deferred && !deferring {
            self.resolve_recovery();
        }
        let state = &mut self.codec.output;
        let mut unrecovered = false;
        let recovered = state.recovery == Recovery::Complete;
        if !recovered
            && !first_key
            && let Some(first) = &mut state.key
            && first.poc.is_some_and(|poc| order > poc)
        {
            first.above = first.above.saturating_add(1);
            let above = first.above;
            held.above = above;
            if deferring {
                state.deferred = true;
            } else {
                let depth = state.recovery_depth();
                unrecovered = above <= depth;
                if above >= depth.max(1) {
                    self.recover_above_key();
                }
            }
        }
        let state = &mut self.codec.output;
        if (state.recovery != Recovery::Complete || unrecovered) && (key || first_key) {
            held.key = true;
        }
        if first_key {
            held.first_key = true;
            state.floor = Some(order);
            state.key = Some(Key {
                poc: Some(order),
                above: 0,
                id: None,
                kept: state.decoded == 1 && header.frame_num != 0,
                reference: slice.reference,
            });
        }
        if target {
            if matches!(state.recovery, Recovery::Awaiting(_)) {
                state.recovery = Recovery::Searching;
            }
            if first_key || key_poc.is_none_or(|key| order < key) {
                // Before any intra picture, at the first or below it: the
                // recovery point recovers the pictures still waiting too.
                state.recovery = Recovery::Complete;
                state.floor = Some(state.floor.map_or(order, |old| old.min(order)));
                for mut entry in self.pictures.entries_mut() {
                    entry.picture_mut().fields.recovered = true;
                }
            } else {
                // After the first intra picture it recovers itself and the
                // pictures above it, waiting or later; those below it still
                // count above the intra picture.
                state.recovered_from = Some(order);
                for mut entry in self.pictures.entries_mut() {
                    if entry.poc() >= order {
                        entry.picture_mut().fields.recovered = true;
                    }
                }
            }
        }
        (first_key, unrecovered)
    }

    /// Decides the recovery of the pictures above the first intra picture
    /// counted during the start hold, by the reorder depth at its end: those
    /// up to the depth are not recovered.
    // Inlining recovery into picture admission costs up to 0.0445% more instructions.
    #[inline(never)]
    pub(super) fn resolve_recovery(&mut self) {
        let state = &mut self.codec.output;
        state.deferred = false;
        let depth = state.recovery_depth();
        if state.key.map_or(0, |key| key.above) < depth.max(1) {
            return;
        }
        if !state.key_recovers() {
            self.recover_above_key();
            return;
        }
        for mut entry in self.pictures.entries_mut() {
            let avc = &mut entry.picture_mut().fields;
            if avc.above > depth {
                avc.recovered = true;
            }
        }
        self.recover_above_key();
    }

    /// The stream recovers by the pictures above the first intra picture;
    /// at depth 0 the intra picture is dropped unless it is kept.
    fn recover_above_key(&mut self) {
        let state = &mut self.codec.output;
        if !state.key_recovers() {
            // A non-reference intra picture recovers the stream only when it
            // is kept at depth 0; otherwise the next intra picture is the
            // first (one with `frame_num` 0, or one at reorder depth 1,
            // outputs nothing).
            let id = state.key.take().and_then(|key| key.id);
            state.floor = None;
            if let Some(id) = id
                && let Some(mut entry) = self.pictures.entry(id)
            {
                entry.picture_mut().fields.key = false;
            }
            return;
        }
        if let Some(key) = &mut state.key {
            key.poc = None;
        }
        state.recovery = Recovery::Complete;
        if state.recovery_depth() == 0 {
            if state.b_window == BWindow::Open {
                state.choice = Some(StartChoice::default());
            } else {
                self.drop_key();
            }
        }
    }

    /// Drops the first intra picture unless it is kept.
    fn drop_key(&mut self) {
        let state = &self.codec.output;
        if state.key.is_some_and(|key| key.kept) {
            return;
        }
        if let Some(id) = state.key.and_then(|key| key.id)
            && let Some(mut entry) = self.pictures.entry(id)
        {
            entry.picture_mut().fields.key = false;
        }
        if let Some(choice) = state.choice {
            self.codec.skip = choice.key;
        }
    }

    /// Makes the start choice once the [`BWindow`] is decided.
    // Inlining the three start choices costs up to 0.031% more instructions.
    #[inline(never)]
    pub(super) fn choose_start(&mut self) {
        let Some(choice) = self.codec.output.choice else {
            return;
        };
        if self.codec.output.b_window == BWindow::Seen {
            let from = self.codec.output.recovered_from;
            for mut entry in self.pictures.entries_mut() {
                let poc = entry.poc();
                let avc = &mut entry.picture_mut().fields;
                if avc.above == 1 && from.is_none_or(|from| poc < from) {
                    avc.recovered = false;
                }
            }
            self.codec.skip = choice.above;
        } else {
            self.drop_key();
        }
        self.codec.output.choice = None;
    }
}
