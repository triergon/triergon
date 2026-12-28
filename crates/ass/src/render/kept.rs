//! Cache values that images and frames hold after the cache lets go of them.
//! An image may carry a value to another thread and outlive the renderer, so a value
//! holds its own charge behind a lock and reports its release through one. The
//! allocation of a value the cache lent out stays charged until its weak reference goes.
//! Translated from libass 0.17.5 (see `docs/provenance.md`).

use std::ops::Deref;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use triergon_core::{Budget, BudgetVec, Reservation, Result};

use super::table::SlotId;

/// Storage for a sized value and the two counts in its shared allocation.
pub(super) const fn arc_bytes<T>() -> usize {
    ((2 * size_of::<usize>()).next_multiple_of(align_of::<T>()) + size_of::<T>())
        .next_multiple_of(align_of::<usize>())
}

/// A shared cache value. External holders pin its entry.
#[derive(Debug)]
pub(super) struct Kept<T>(pub(super) Arc<Node<T>>);

impl<T> Kept<T> {
    pub(super) fn ptr_eq(a: &Self, b: &Self) -> bool {
        Arc::ptr_eq(&a.0, &b.0)
    }

    pub(super) fn as_ptr(this: &Self) -> *const () {
        Arc::as_ptr(&this.0).cast()
    }
}

impl<T> Clone for Kept<T> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

impl<T> Deref for Kept<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.0.value
    }
}

/// A value with the charge of its shared allocation.
#[derive(Debug)]
pub(super) struct Node<T> {
    value: T,
    released: Released,
    charge: Mutex<Option<Reservation>>,
}

/// A value the cache no longer keeps alive but still finds.
#[derive(Debug)]
pub(super) struct Lent<T> {
    // The weak reference drops before the charge if the value is gone.
    node: Weak<Node<T>>,
    charge: Option<Reservation>,
}

impl<T> Node<T> {
    /// A value for the cache's `slot`, whose release `log` records once it is
    /// lent.
    pub(super) fn new(value: T, charge: Reservation, log: &Arc<ReleaseLog>, slot: SlotId) -> Self {
        Self {
            value,
            released: Released {
                log: Arc::clone(log),
                slot,
                lent: AtomicBool::new(false),
            },
            charge: Mutex::new(Some(charge)),
        }
    }

    fn charge(&self) -> MutexGuard<'_, Option<Reservation>> {
        self.charge.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl<T> Lent<T> {
    /// Lends `node`, before the cache lets go of it, so that its last holder
    /// tells the cache.
    pub(super) fn new(node: &Arc<Node<T>>) -> Self {
        node.released.lent.store(true, Ordering::Relaxed);
        Self {
            node: Arc::downgrade(node),
            charge: node.charge().take(),
        }
    }

    /// Takes the value back, `None` once its last holder let go.
    pub(super) fn reclaim(&mut self) -> Option<Arc<Node<T>>> {
        let node = self.node.upgrade()?;
        node.released.lent.store(false, Ordering::Relaxed);
        self.node = Weak::new();
        *node.charge() = self.charge.take();
        Some(node)
    }

    pub(super) fn is_gone(&self) -> bool {
        self.node.strong_count() == 0
    }
}

impl<T> Drop for Lent<T> {
    fn drop(&mut self) {
        // Return the charge to a value that outlives the cache.
        if self.charge.is_some() {
            self.reclaim();
        }
    }
}

/// A slot queues once until the cache checks whether its lent value is gone.
#[derive(Clone, Copy, Debug)]
enum Release {
    Idle,
    Queued(Option<SlotId>),
}

#[derive(Debug)]
struct ReleaseQueue {
    slots: BudgetVec<Release>,
    newest: Option<SlotId>,
}

/// The slots of lent values that went, for the cache to take out.
#[derive(Debug)]
pub(super) struct ReleaseLog {
    queue: Mutex<ReleaseQueue>,
    pending: AtomicBool,
}

impl ReleaseLog {
    pub(super) fn new(budget: &Budget) -> Self {
        Self {
            queue: Mutex::new(ReleaseQueue {
                slots: BudgetVec::new(budget),
                newest: None,
            }),
            pending: AtomicBool::new(false),
        }
    }

    fn lock(&self) -> MutexGuard<'_, ReleaseQueue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Keeps a record for each of `slots` slots, so that a release needs no
    /// storage.
    pub(super) fn resize(&self, slots: usize) -> Result<()> {
        self.lock().slots.try_resize(slots, Release::Idle)
    }

    #[cfg(test)]
    pub(super) fn storage_bytes(&self) -> usize {
        self.lock().slots.capacity() * size_of::<Release>()
    }

    fn push(&self, slot: SlotId) {
        let mut queue = self.lock();
        if matches!(queue.slots[slot.index()], Release::Idle) {
            queue.slots[slot.index()] = Release::Queued(queue.newest);
            queue.newest = Some(slot);
            self.pending.store(true, Ordering::Relaxed);
        }
    }

    pub(super) fn pop(&self) -> Option<SlotId> {
        if !self.pending.load(Ordering::Relaxed) {
            return None;
        }
        let mut queue = self.lock();
        let slot = queue.newest.take()?;
        if let Release::Queued(next) =
            std::mem::replace(&mut queue.slots[slot.index()], Release::Idle)
        {
            queue.newest = next;
        }
        self.pending
            .store(queue.newest.is_some(), Ordering::Relaxed);
        Some(slot)
    }
}

#[derive(Debug)]
struct Released {
    log: Arc<ReleaseLog>,
    slot: SlotId,
    /// A lent node tells the cache when its last strong reference drops.
    lent: AtomicBool,
}

impl<T> Drop for Node<T> {
    fn drop(&mut self) {
        let Released { log, slot, lent } = &self.released;
        if lent.load(Ordering::Relaxed) {
            log.push(*slot);
        }
    }
}

#[cfg(test)]
mod tests {
    use triergon_core::Budget;

    use super::{ReleaseLog, SlotId};

    #[test]
    fn releases_use_one_charged_record_per_slot() {
        let budget = Budget::new(1024).unwrap();
        let log = ReleaseLog::new(&budget);
        log.resize(1).unwrap();
        let charge = budget.used();
        let slot = SlotId::new(0).unwrap();
        log.push(slot);
        log.push(slot);
        assert_eq!(log.pop(), Some(slot));
        assert_eq!(log.pop(), None);
        assert_eq!(budget.used(), charge);
        assert!(charge > Budget::control_storage_bytes());
        drop(log);
        assert_eq!(budget.used(), Budget::control_storage_bytes());
    }
}
