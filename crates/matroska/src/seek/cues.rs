//! Resumable CuePoint parsing in source order.
use super::Cue;
use crate::ebml::{self, ChildCursor, ChildStep};
use crate::ids::{
    CUE_BLOCK_NUMBER, CUE_CLUSTER_POSITION, CUE_CODEC_STATE, CUE_POINT, CUE_RELATIVE_POSITION,
    CUE_TIME, CUE_TRACK, CUE_TRACK_POSITIONS,
};
use crate::step::{ParseStep, check};
use crate::storage::{SharedBytes, copy_vec::CopyVec};
use crate::{Error, Result};
use std::sync::atomic::AtomicBool;
use triergon_core::{Budget, BudgetVec, WorkBudget};
#[derive(Clone, Copy, Debug)]
struct Position {
    track: u64,
    cluster: u64,
    relative: Option<u64>,
    block: Option<u64>,
    codec_state: u64,
}
/// The first of each field of a CueTrackPositions.
#[derive(Clone, Copy, Debug, Default)]
struct Fields {
    track: Option<u64>,
    cluster: Option<u64>,
    relative: Option<u64>,
    block: Option<u64>,
    codec_state: Option<u64>,
}
#[derive(Debug)]
pub(crate) struct SourceOrderedCues {
    pub source: SharedBytes,
    pub entries: BudgetVec<Cue>,
}
/// Where the reading of Cues stands. A CuePoint's cursor lives in the phases that
/// read it; from the end of the CuePoint its CueTime does.
#[derive(Debug)]
enum Phase {
    /// The children of Cues.
    Root,
    /// The children of a CuePoint.
    Point(ChildCursor),
    /// The children of a CueTrackPositions of the CuePoint read by `point`.
    Position {
        point: ChildCursor,
        cursor: ChildCursor,
    },
    /// Adding the position just read; the CuePoint goes on after it.
    PositionAppend(ChildCursor),
    /// Making room in the output for the positions of a CuePoint at `ticks`.
    ReserveMerge {
        ticks: u64,
    },
    WaitReserve {
        ticks: u64,
    },
    /// Appending position `at` of the CuePoint at `ticks`.
    Merge {
        ticks: u64,
        at: usize,
    },
    WaitMerge {
        ticks: u64,
        at: usize,
    },
    Done,
}
#[derive(Debug)]
pub(crate) struct CuesJob {
    source: SharedBytes,
    segment: u64,
    limit: usize,
    root: ChildCursor,
    // The first CueTime of the current CuePoint.
    ticks: Option<u64>,
    fields: Fields,
    positions: CopyVec<Position>,
    output: CopyVec<Cue>,
    phase: Phase,
    failed: bool,
}
impl CuesJob {
    pub(crate) fn new(
        source: SharedBytes,
        segment: u64,
        limit: usize,
        pool: &Budget,
    ) -> Result<Self> {
        if !source.belongs_to(pool) {
            return Err(Error::ForeignPool);
        }
        let len = source.len();
        Ok(Self {
            source,
            segment,
            limit,
            root: ChildCursor::new(0..len),
            ticks: None,
            fields: Fields::default(),
            positions: CopyVec::new(pool),
            output: CopyVec::new(pool),
            phase: Phase::Root,
            failed: false,
        })
    }
    pub(crate) fn step(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<ParseStep<SourceOrderedCues>> {
        crate::step::finish_job_step!(self, ParseStep, self.advance(work, cancel))
    }
    #[inline]
    fn position(&self) -> Result<Position> {
        let track = self
            .fields
            .track
            .filter(|n| *n != 0)
            .ok_or(Error::Invalid("missing CueTrack"))?;
        let cluster = self
            .segment
            .checked_add(
                self.fields
                    .cluster
                    .ok_or(Error::Invalid("missing CueClusterPosition"))?,
            )
            .ok_or(Error::Overflow)?;
        if self.fields.block == Some(0) {
            return Err(Error::Invalid("zero CueBlockNumber"));
        }
        Ok(Position {
            track,
            cluster,
            relative: self.fields.relative,
            block: self.fields.block,
            codec_state: self.fields.codec_state.unwrap_or(0),
        })
    }

    fn advance(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<ParseStep<SourceOrderedCues>> {
        loop {
            check(cancel)?;
            match &mut self.phase {
                Phase::Root => match self.root.step(&self.source, work, cancel)? {
                    ChildStep::Yield => return Ok(ParseStep::Yield),
                    ChildStep::End => {
                        let entries = self.output.take()?;
                        self.phase = Phase::Done;
                        return Ok(ParseStep::Event(SourceOrderedCues {
                            source: self.source.clone(),
                            entries,
                        }));
                    }
                    ChildStep::Child(child) => {
                        if child.id == CUE_POINT {
                            self.ticks = None;
                            self.phase = Phase::Point(ChildCursor::new(child.payload));
                        }
                    }
                },
                Phase::Point(point) => match point.step(&self.source, work, cancel)? {
                    ChildStep::Yield => return Ok(ParseStep::Yield),
                    ChildStep::End => {
                        let ticks = self.ticks.ok_or(Error::Invalid("missing CueTime"))?;
                        if self.positions.len() == 0 {
                            return Err(Error::Invalid("missing CueTrackPositions"));
                        }
                        self.phase = Phase::ReserveMerge { ticks };
                    }
                    ChildStep::Child(child) => match child.id {
                        // A repeated child is passed over (RFC 8794 §12).
                        CUE_TIME if self.ticks.is_none() => {
                            self.ticks = Some(ebml::uint(&self.source[child.payload])?);
                        }
                        CUE_TRACK_POSITIONS => {
                            if self
                                .output
                                .len()
                                .checked_add(self.positions.len())
                                .ok_or(Error::Overflow)?
                                >= self.limit
                            {
                                return Err(Error::Policy("cue entries"));
                            }
                            self.fields = Fields::default();
                            self.phase = Phase::Position {
                                point: *point,
                                cursor: ChildCursor::new(child.payload),
                            };
                        }
                        _ => (),
                    },
                },
                Phase::Position { point, cursor } => {
                    match cursor.step(&self.source, work, cancel)? {
                        ChildStep::Yield => return Ok(ParseStep::Yield),
                        ChildStep::Child(child) => {
                            let field = match child.id {
                                CUE_TRACK => &mut self.fields.track,
                                CUE_CLUSTER_POSITION => &mut self.fields.cluster,
                                CUE_RELATIVE_POSITION => &mut self.fields.relative,
                                CUE_BLOCK_NUMBER => &mut self.fields.block,
                                CUE_CODEC_STATE => &mut self.fields.codec_state,
                                _ => continue,
                            };
                            if field.is_none() {
                                *field = Some(ebml::uint(&self.source[child.payload])?);
                            }
                        }
                        ChildStep::End => {
                            let point = *point;
                            self.positions.push(self.position()?)?;
                            self.phase = Phase::PositionAppend(point);
                        }
                    }
                }
                Phase::PositionAppend(point) => match self.positions.step(work, cancel)? {
                    ParseStep::Event(()) => self.phase = Phase::Point(*point),
                    other => return crate::step::pending(other),
                },
                Phase::ReserveMerge { ticks } => {
                    self.output.reserve(self.positions.len())?;
                    self.phase = Phase::WaitReserve { ticks: *ticks };
                }
                Phase::WaitReserve { ticks } => match self.output.step(work, cancel)? {
                    ParseStep::Event(()) => {
                        self.phase = Phase::Merge {
                            ticks: *ticks,
                            at: 0,
                        };
                    }
                    other => return crate::step::pending(other),
                },
                Phase::Merge { ticks, at } => {
                    if *at == self.positions.len() {
                        self.positions.reset();
                        self.phase = Phase::Root;
                        continue;
                    }
                    if !work.try_charge(1) {
                        return Ok(ParseStep::Yield);
                    }
                    let p = self.positions.as_slice()[*at];
                    self.output.push(Cue {
                        ticks: *ticks,
                        track: p.track,
                        cluster: p.cluster,
                        relative: p.relative,
                        block: p.block,
                        codec_state: p.codec_state,
                    })?;
                    self.phase = Phase::WaitMerge {
                        ticks: *ticks,
                        at: *at,
                    };
                }
                Phase::WaitMerge { ticks, at } => match self.output.step(work, cancel)? {
                    ParseStep::Event(()) => {
                        self.phase = Phase::Merge {
                            ticks: *ticks,
                            at: *at + 1,
                        };
                    }
                    other => return crate::step::pending(other),
                },
                Phase::Done => return Ok(ParseStep::Finished),
            }
        }
    }
}

crate::storage::usage::storage!(CuesJob, |s| [s.source, s.positions, s.output]);

#[cfg(test)]
mod tests;
