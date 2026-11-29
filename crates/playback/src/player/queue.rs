//! An opt-in FIFO for staged playback delivery.

use super::{Playback, Player, State};
use crate::{Engine, Output, PlayerPolicy, Progress, Selection};
use std::sync::atomic::AtomicBool;
use triergon_core::{
    Budget, BudgetVec, Result, WorkBudget,
    source::{Source, SourceOwner},
};

/// A player with a bounded FIFO for callers that separate reading from delivery.
pub type QueuedPlayer<S> = Playback<S, OutputQueue>;

/// Output storage used by the queued player. The direct player has no queue.
#[derive(Debug)]
pub struct OutputQueue {
    slots: BudgetVec<Option<Output>>,
    head: usize,
    count: usize,
    bytes: usize,
}

mod sealed {
    pub trait Sealed {}
    impl Sealed for () {}
    impl Sealed for super::OutputQueue {}
}

/// The direct or queued delivery storage of a player.
#[doc(hidden)]
pub trait OutputBuffer: sealed::Sealed {
    /// Borrows the FIFO when delivery is queued.
    fn queue(&self) -> Option<&OutputQueue>;
    /// Borrows the FIFO mutably when delivery is queued.
    fn queue_mut(&mut self) -> Option<&mut OutputQueue>;
}

impl OutputBuffer for () {
    #[inline]
    fn queue(&self) -> Option<&OutputQueue> {
        None
    }
    #[inline]
    fn queue_mut(&mut self) -> Option<&mut OutputQueue> {
        None
    }
}

impl OutputBuffer for OutputQueue {
    #[inline]
    fn queue(&self) -> Option<&OutputQueue> {
        Some(self)
    }
    #[inline]
    fn queue_mut(&mut self) -> Option<&mut OutputQueue> {
        Some(self)
    }
}

impl OutputQueue {
    pub(super) fn new(pool: &Budget) -> Self {
        Self {
            slots: BudgetVec::new(pool),
            head: 0,
            count: 0,
            bytes: 0,
        }
    }

    pub(super) fn prepare(&mut self, slots: usize) -> Result<()> {
        if self.slots.is_empty() {
            allocate_slots(&mut self.slots, slots)?;
        }
        Ok(())
    }

    pub(super) fn len(&self) -> usize {
        self.count
    }

    pub(super) fn payload_bytes(&self) -> usize {
        self.bytes
    }

    fn index(&self, offset: usize) -> usize {
        let at = self.head + offset;
        if at < self.slots.len() {
            at
        } else {
            at - self.slots.len()
        }
    }

    pub(super) fn pop(&mut self) -> Option<Output> {
        if self.count == 0 {
            return None;
        }
        let out = self.slots.as_mut_slice()[self.head].take()?;
        self.head = self.index(1);
        self.count -= 1;
        self.bytes -= out.bytes;
        Some(out)
    }

    pub(super) fn reserve_output(&mut self, bytes: usize) -> &mut Option<Output> {
        let at = self.index(self.count);
        self.count += 1;
        self.bytes += bytes;
        &mut self.slots.as_mut_slice()[at]
    }

    pub(super) fn clear(&mut self) {
        for slot in self.slots.as_mut_slice() {
            *slot = None;
        }
        self.reset();
    }

    pub(super) fn retire_into(&mut self, retired: &mut BudgetVec<Option<Output>>) {
        for slot in retired.as_mut_slice() {
            *slot = self.pop();
        }
        self.reset();
    }

    fn reset(&mut self) {
        self.head = 0;
        self.count = 0;
        self.bytes = 0;
    }
}

pub(super) fn allocate_slots(queue: &mut BudgetVec<Option<Output>>, slots: usize) -> Result<()> {
    queue.try_reserve_exact(slots)?;
    for _ in 0..slots {
        queue.try_push(None).map_err(|failure| failure.error)?;
    }
    Ok(())
}

impl<S: Source> From<Player<S>> for QueuedPlayer<S> {
    fn from(player: Player<S>) -> Self {
        player.into_queued()
    }
}

impl<S: Source> QueuedPlayer<S> {
    /// Binds the engine, source and track selection. The first advance reserves
    /// the FIFO before reading. Fails with `Invalid` for invalid bounds, track
    /// selection or engine state.
    pub fn new_queued(
        engine: Engine,
        source: SourceOwner<S>,
        selection: Selection,
        policy: PlayerPolicy,
    ) -> Result<Self> {
        Player::new(engine, source, selection, policy).map(Player::into_queued)
    }

    /// The number of outputs waiting in the FIFO.
    pub fn queued(&self) -> usize {
        self.output.len()
    }

    /// Removes the oldest output unless the player is paused.
    pub fn pop(&mut self) -> Option<Output> {
        if self.state() == State::Paused {
            return None;
        }
        self.output.pop()
    }

    /// Reads, classifies and queues within `work`. Admission of a new event
    /// begins on the following turn.
    pub fn advance(&mut self, work: &mut WorkBudget, cancel: &AtomicBool) -> Result<Progress> {
        self.drive::<false>(work, cancel, None, None)
    }

    /// Admits a ready event in this turn if its work and FIFO charges fit.
    /// Otherwise the event remains pending for the next turn.
    pub fn advance_ready(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Progress> {
        self.drive::<true>(work, cancel, None, None)
    }
}
