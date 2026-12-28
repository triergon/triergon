//! The order in which a demux-clock seek replays the occurrences of a complete source.

use crate::MAXIMUM_TRACKS;
use std::{
    num::NonZeroUsize,
    sync::atomic::{AtomicBool, Ordering},
};
use triergon_core::{Error, Result, WorkBudget};
use triergon_isobmff::compat::mov::{clock::seekable_head_precedes, packets::PacketOccurrence};

#[derive(Clone, Copy, Debug)]
struct Slot {
    track_id: u32,
    head: Option<usize>,
}

#[derive(Clone, Copy, Debug)]
struct Head {
    slot: usize,
    row: NonZeroUsize,
}

impl Head {
    fn new(slot: usize, row: usize) -> Result<Self> {
        let row = row
            .checked_add(1)
            .and_then(NonZeroUsize::new)
            .ok_or(Error::Overflow)?;
        Ok(Self { slot, row })
    }

    fn row(self) -> usize {
        self.row.get() - 1
    }
}

#[derive(Clone, Copy, Debug)]
enum Phase {
    Ready(Head),
    Search { slot: usize, next: usize },
    Select { next: usize, best: Option<Head> },
    End,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DemuxReplayStep {
    Ready(usize),
    Yield,
    End,
}

/// One head per track in movie catalogue order. The caller keeps the same
/// immutable occurrence table for the lifetime of this replay and its clones.
#[derive(Clone, Debug)]
pub(crate) struct DemuxReplay {
    slots: [Slot; MAXIMUM_TRACKS],
    track_count: usize,
    row_count: usize,
    first_row: usize,
    phase: Phase,
}

impl DemuxReplay {
    pub(crate) fn new(
        track_ids: &[u32],
        starts: &[usize],
        rows: &[PacketOccurrence],
    ) -> Result<Self> {
        if track_ids.len() > MAXIMUM_TRACKS {
            return Err(Error::Limit {
                requested: track_ids.len(),
                maximum: MAXIMUM_TRACKS,
            });
        }
        if track_ids.is_empty() || track_ids.len() != starts.len() {
            return Err(Error::Invalid(
                "MP4 demux replay start positions do not cover the tracks",
            ));
        }
        let mut slots = [Slot {
            track_id: 0,
            head: None,
        }; MAXIMUM_TRACKS];
        let mut first = 0;
        for (slot, (&track_id, &start)) in track_ids.iter().zip(starts).enumerate() {
            let occurrence = rows
                .get(start)
                .filter(|occurrence| occurrence.track_id == track_id)
                .ok_or(Error::Invalid("MP4 demux replay start row missing"))?;
            if track_ids[..slot].contains(&track_id) {
                return Err(Error::Invalid("duplicate MP4 demux replay track"));
            }
            slots[slot] = Slot {
                track_id,
                head: Some(start),
            };
            if slot != 0 && seekable_head_precedes(occurrence, &rows[starts[first]]) {
                first = slot;
            }
        }
        Ok(Self {
            slots,
            track_count: track_ids.len(),
            row_count: rows.len(),
            first_row: starts[first],
            phase: Phase::Ready(Head::new(first, starts[first])?),
        })
    }

    pub(crate) fn first_row(&self) -> usize {
        self.first_row
    }

    pub(crate) fn poll(
        &mut self,
        rows: &[PacketOccurrence],
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<DemuxReplayStep> {
        if rows.len() != self.row_count {
            return Err(Error::Invalid("MP4 demux replay row count changed"));
        }
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            match self.phase {
                Phase::Ready(head) => {
                    return Ok(DemuxReplayStep::Ready(head.row()));
                }
                Phase::Search { slot, next } => {
                    if let Some(row) = rows.get(next) {
                        if !work.try_charge(1) {
                            return Ok(DemuxReplayStep::Yield);
                        }
                        if row.track_id != self.slots[slot].track_id {
                            self.phase = Phase::Search {
                                slot,
                                next: next + 1,
                            };
                            continue;
                        }
                        self.slots[slot].head = Some(next);
                    } else {
                        self.slots[slot].head = None;
                    }
                    self.phase = Phase::Select {
                        next: 0,
                        best: None,
                    };
                }
                Phase::Select { next, mut best } => {
                    if next == self.track_count {
                        self.phase = best.map_or(Phase::End, Phase::Ready);
                        continue;
                    }
                    if !work.try_charge(1) {
                        return Ok(DemuxReplayStep::Yield);
                    }
                    if let Some(row) = self.slots[next].head {
                        let prefer = match best {
                            Some(head) => seekable_head_precedes(&rows[row], &rows[head.row()]),
                            None => true,
                        };
                        if prefer {
                            best = Some(Head::new(next, row)?);
                        }
                    }
                    self.phase = Phase::Select {
                        next: next + 1,
                        best,
                    };
                }
                Phase::End => return Ok(DemuxReplayStep::End),
            }
        }
    }

    pub(crate) fn delivered(&mut self, row: usize) -> Result<()> {
        if let Phase::Ready(head) = self.phase
            && head.row() == row
        {
            self.phase = Phase::Search {
                slot: head.slot,
                next: row + 1,
            };
            return Ok(());
        }
        Err(Error::Invalid(
            "delivered row is not at the head of MP4 demux replay",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use triergon_core::TimeBase;
    use triergon_isobmff::{
        Access, Sample,
        compat::mov::{
            clock::{ClockOrigin, MediaClock, SchedulingClock},
            packets::PacketProjector,
        },
    };

    static RUN: AtomicBool = AtomicBool::new(false);

    fn row(track_id: u32, clock: i64, position: u64) -> PacketOccurrence {
        let base = TimeBase::new(1, 1_000_000).unwrap();
        let source = Sample {
            ordinal: position,
            description_index: 1,
            range: position..position + 1,
            dts_ticks: Some(i128::from(clock)),
            cts_ticks: Some(i128::from(clock)),
            duration_ticks: 1,
            composition_offset: None,
            access: Access::ContainerSync,
            partial_sync: false,
            dependency: None,
            fragment_flags: None,
        };
        let demux = PacketProjector::new(base, None)
            .project(&source, None)
            .unwrap();
        PacketOccurrence {
            track_id,
            scheduling_clock: SchedulingClock::from_demux_clock(demux.dts_field, base).unwrap(),
            source,
            demux,
            edit: None,
            clock_origin: ClockOrigin::SourceClock,
            media_clock: MediaClock::from_source(base).unwrap(),
        }
    }

    #[test]
    fn replay_skips_each_tracks_prefix_and_holds_the_selected_row() {
        let rows = [
            row(1, 2_000_000, 10),
            row(2, 3_000_000, 20),
            row(2, 0, 30),
            row(1, 4_000_000, 40),
            row(2, 4_000_000, 50),
        ];
        let mut replay = DemuxReplay::new(&[1, 2], &[0, 2], &rows).unwrap();
        assert_eq!(replay.first_row(), 2);
        let mut no_work = WorkBudget::new(0);
        assert_eq!(
            replay.poll(&rows, &mut no_work, &AtomicBool::new(true)),
            Err(Error::Cancelled)
        );
        assert!(replay.delivered(0).is_err());
        for _ in 0..2 {
            assert_eq!(
                replay.poll(&rows, &mut no_work, &RUN).unwrap(),
                DemuxReplayStep::Ready(2)
            );
        }
        replay.delivered(2).unwrap();
        assert!(replay.delivered(2).is_err());
        let mut one = WorkBudget::new(1);
        assert_eq!(
            replay.poll(&rows, &mut one, &RUN).unwrap(),
            DemuxReplayStep::Yield
        );
        assert_eq!(one.spent(), 1);
        assert_eq!(
            replay.poll(&rows, &mut no_work, &RUN).unwrap(),
            DemuxReplayStep::Yield
        );
        let mut clone = replay.clone();
        for replay in [&mut replay, &mut clone] {
            let mut delivered = Vec::new();
            for _ in 0..32 {
                match replay.poll(&rows, &mut WorkBudget::new(1), &RUN).unwrap() {
                    DemuxReplayStep::Yield => {}
                    DemuxReplayStep::Ready(row) => {
                        delivered.push(row);
                        replay.delivered(row).unwrap();
                    }
                    DemuxReplayStep::End => break,
                }
            }
            assert_eq!(delivered, [0, 3, 4]);
            assert_eq!(
                replay.poll(&rows, &mut no_work, &RUN).unwrap(),
                DemuxReplayStep::End
            );
        }
    }

    #[test]
    fn replay_uses_seekable_threshold_and_sticky_catalogue_order() {
        let mut rows = [row(1, 2_000_000, 50), row(2, 1_000_000, 80)];
        let first = |rows: &[PacketOccurrence]| {
            DemuxReplay::new(&[1, 2], &[0, 1], rows)
                .unwrap()
                .first_row()
        };
        assert_eq!(first(&rows), 0);
        rows[1].scheduling_clock = SchedulingClock::ExactMicroseconds(999_999);
        assert_eq!(first(&rows), 1);
        rows[1].scheduling_clock = SchedulingClock::ApiSentinel;
        assert_eq!(first(&rows), 0);
        assert_eq!(
            DemuxReplay::new(&[2, 1], &[1, 0], &rows)
                .unwrap()
                .first_row(),
            1
        );
    }
}
