//! What the renderer keeps between frames within a limit: outlines by
//! count, glyph bitmaps and composited runs by bytes, as libass keeps them.
//!
//! A cache queues its entries by their last use. Cutting it to a size, which
//! the renderer does as each frame starts, pops that queue from the oldest:
//! an entry nothing else holds goes, and one still held, by the previous
//! frame's images or by another entry's key, leaves the queue but stays in
//! the cache, findable and counted, until its last holder lets go or a
//! lookup queues it again. The cut stops once the cache counts at most the
//! limit. Whatever the previous frame's images show therefore survives the
//! cut, so an equal key finds the same value in the next frame, and a value
//! is identified by itself.
//!
//! The renderer's keys hold what libass's do, but for a composite's: it
//! holds its glyphs' bitmap keys, and through them their outlines, where
//! libass's holds the bitmaps. Equal bitmap keys draw equal bitmaps, so it
//! finds the same composites, and the bitmaps a shown composite was made
//! from can leave the cache.
//! Translated from libass 0.17.5 (see `docs/provenance.md`).

use std::hash::{BuildHasher, Hash, Hasher, RandomState};
use std::num::NonZeroU32;
use std::ops::Deref;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use triergon_core::{Budget, BudgetVec, Error, Reservation, Result};

/// What libass counts for an entry beyond its value: eight words.
const ITEM_BYTES: usize = sizes::item(size_of::<usize>());

/// A one-based address in the cache slab.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct SlotId(NonZeroU32);

impl SlotId {
    pub(super) fn new(index: usize) -> Option<Self> {
        NonZeroU32::new(u32::try_from(index).ok()?.checked_add(1)?).map(Self)
    }

    pub(super) fn index(self) -> usize {
        self.0.get() as usize - 1
    }
}

/// A value a cache keeps, shared with whatever holds it; the entry is held
/// while anything besides the cache does.
#[derive(Debug)]
pub(super) struct Kept<T>(Arc<Node<T>>);

impl<T> Kept<T> {
    /// Whether `a` and `b` are the same kept value.
    pub(super) fn ptr_eq(a: &Self, b: &Self) -> bool {
        Arc::ptr_eq(&a.0, &b.0)
    }

    /// The kept value's address, which identifies it while it is kept.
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

/// A kept value and where to tell its cache when its last holder lets go
/// of it.
#[derive(Debug)]
struct Node<T> {
    value: T,
    released: Released,
    charge: Mutex<Option<Reservation>>,
}

#[derive(Debug)]
struct Lent<T> {
    // The weak reference drops before the charge if the value is gone.
    node: Weak<Node<T>>,
    charge: Option<Reservation>,
}

impl<T> Node<T> {
    fn charge(&self) -> MutexGuard<'_, Option<Reservation>> {
        self.charge.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl<T> Lent<T> {
    fn new(node: &Arc<Node<T>>) -> Self {
        Self {
            node: Arc::downgrade(node),
            charge: node.charge().take(),
        }
    }

    fn reclaim(&mut self) -> Option<Arc<Node<T>>> {
        let node = self.node.upgrade()?;
        self.node = Weak::new();
        *node.charge() = self.charge.take();
        Some(node)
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

#[derive(Debug)]
struct ReleaseLog {
    queue: Mutex<ReleaseQueue>,
    pending: AtomicBool,
}

impl ReleaseLog {
    fn new(budget: &Budget) -> Self {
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

    fn push(&self, slot: SlotId) {
        let mut queue = self.lock();
        if matches!(queue.slots[slot.index()], Release::Idle) {
            queue.slots[slot.index()] = Release::Queued(queue.newest);
            queue.newest = Some(slot);
            self.pending.store(true, Ordering::Relaxed);
        }
    }

    fn pop(&self) -> Option<SlotId> {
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
    /// Whether the cache holds the value only weakly, cut while held: its
    /// last holder then tells the cache.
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

/// A key of a cache, looked up through a borrowed view: a drawing by the
/// text the script holds, a composite by the key being made. A key and its
/// view must hash and compare alike.
pub(super) trait CacheKey {
    type View<'a>: Hash
    where
        Self: 'a;

    fn view(&self) -> Self::View<'_>;

    /// Whether two views, borrowed for different lifetimes, are equal.
    fn same(a: &Self::View<'_>, b: &Self::View<'_>) -> bool;
}

/// What a lookup finds for a key the cache keeps.
#[derive(Debug)]
pub(super) enum Found<T> {
    /// Its value.
    Value(Kept<T>),
    /// No value: the key was kept by [`Cache::insert_absent`].
    Absent,
}

impl<T> Found<T> {
    /// The value found, `None` for a key kept without one.
    pub(super) fn value(self) -> Option<Kept<T>> {
        match self {
            Self::Value(kept) => Some(kept),
            Self::Absent => None,
        }
    }
}

/// Storage for a sized value and the two counts in its shared allocation.
pub(super) const fn arc_bytes<T>() -> usize {
    ((2 * size_of::<usize>()).next_multiple_of(align_of::<T>()) + size_of::<T>())
        .next_multiple_of(align_of::<usize>())
}

/// An entry's value: kept by the cache, or, cut while held, kept only by its
/// holders; or none, for a key whose value cannot be made, which is kept so
/// that it is not tried again and which nothing can hold.
#[derive(Debug)]
enum Value<T> {
    Kept(Arc<Node<T>>),
    Lent(Lent<T>),
    Absent,
}

#[derive(Debug)]
struct Entry<K, T> {
    key: K,
    hash: u64,
    value: Value<T>,
    /// What libass counts for it.
    size: usize,
    /// Neighbours in the use queue, older and newer; an entry cut while held
    /// is in no queue.
    older: Option<SlotId>,
    newer: Option<SlotId>,
}

#[derive(Debug)]
enum SlotState<K, T> {
    Free { next: Option<SlotId> },
    Used(Entry<K, T>),
}

/// How a cache hashes its keys, every lookup of every frame: each word is
/// mixed in with a folded 64-by-64-bit multiply, far cheaper than SipHash on
/// the short keys the caches look up. The seed, drawn afresh for each cache,
/// keeps a script from choosing keys that collide.
#[derive(Clone, Copy, Debug)]
struct KeyHasher {
    seed: u64,
}

impl KeyHasher {
    fn new() -> Self {
        Self {
            seed: RandomState::new().hash_one(0_u64),
        }
    }
}

impl BuildHasher for KeyHasher {
    type Hasher = KeyState;

    fn build_hasher(&self) -> KeyState {
        KeyState(self.seed)
    }
}

/// The odd constant the state is multiplied by: 2^64 over the golden ratio.
const MIX: u64 = 0x9e37_79b9_7f4a_7c15;

/// The low and high halves of `a * b`, folded together.
const fn folded_multiply(a: u64, b: u64) -> u64 {
    let product = (a as u128) * (b as u128);
    (product as u64) ^ ((product >> 64) as u64)
}

/// A key's hash being built.
struct KeyState(u64);

impl Hasher for KeyState {
    fn finish(&self) -> u64 {
        folded_multiply(self.0, MIX.rotate_left(32))
    }

    fn write(&mut self, bytes: &[u8]) {
        let (words, rest) = bytes.as_chunks::<8>();
        for word in words {
            self.write_u64(u64::from_le_bytes(*word));
        }
        if !rest.is_empty() {
            let mut word = [0; 8];
            word[..rest.len()].copy_from_slice(rest);
            self.write_u64(u64::from_le_bytes(word));
        }
    }

    fn write_u8(&mut self, value: u8) {
        self.write_u64(u64::from(value));
    }

    fn write_u16(&mut self, value: u16) {
        self.write_u64(u64::from(value));
    }

    fn write_u32(&mut self, value: u32) {
        self.write_u64(u64::from(value));
    }

    fn write_u64(&mut self, value: u64) {
        self.0 = folded_multiply(self.0 ^ value, MIX);
    }

    fn write_usize(&mut self, value: usize) {
        self.write_u64(value as u64);
    }
}

#[derive(Debug)]
struct Bucket<T> {
    hash: u64,
    value: Option<T>,
}

impl<T> Bucket<T> {
    const EMPTY: Self = Self {
        hash: 0,
        value: None,
    };
}

/// A charged table with wraparound probing and backshift deletion.
#[derive(Debug)]
pub(super) struct Table<T> {
    buckets: BudgetVec<Bucket<T>>,
    len: usize,
}

pub(super) type Index = Table<SlotId>;

impl<T> Table<T> {
    pub(super) fn new(budget: &Budget) -> Self {
        Self {
            buckets: BudgetVec::new(budget),
            len: 0,
        }
    }

    pub(super) fn clear(&mut self) {
        for bucket in &mut *self.buckets {
            *bucket = Bucket::EMPTY;
        }
        self.len = 0;
    }

    fn position(buckets: &[Bucket<T>], hash: u64, matches: impl Fn(&T) -> bool) -> usize {
        let mask = buckets.len() - 1;
        let mut index = hash as usize & mask;
        while let Some(value) = &buckets[index].value {
            if buckets[index].hash == hash && matches(value) {
                break;
            }
            index = (index + 1) & mask;
        }
        index
    }

    pub(super) fn get(&self, hash: u64, matches: impl Fn(&T) -> bool) -> Option<&T> {
        if self.buckets.is_empty() {
            return None;
        }
        self.buckets[Self::position(&self.buckets, hash, matches)]
            .value
            .as_ref()
    }

    pub(super) fn get_mut(&mut self, hash: u64, matches: impl Fn(&T) -> bool) -> Option<&mut T> {
        if self.buckets.is_empty() {
            return None;
        }
        let at = Self::position(&self.buckets, hash, matches);
        self.buckets[at].value.as_mut()
    }

    pub(super) fn insert(&mut self, hash: u64, value: T) {
        let index = Self::position(&self.buckets, hash, |_| false);
        self.buckets[index] = Bucket {
            hash,
            value: Some(value),
        };
        self.len += 1;
    }

    pub(super) fn remove(&mut self, hash: u64, matches: impl Fn(&T) -> bool) {
        let gap = Self::position(&self.buckets, hash, matches);
        self.remove_at(gap);
    }

    fn remove_at(&mut self, mut gap: usize) {
        self.buckets[gap] = Bucket::EMPTY;
        let mask = self.buckets.len() - 1;
        let mut next = (gap + 1) & mask;
        while self.buckets[next].value.is_some() {
            let home = self.buckets[next].hash as usize & mask;
            if gap.wrapping_sub(home) & mask < next.wrapping_sub(home) & mask {
                self.buckets.swap(gap, next);
                gap = next;
            }
            next = (next + 1) & mask;
        }
        self.len -= 1;
    }

    pub(super) fn values(&self) -> impl Iterator<Item = &T> {
        self.buckets.iter().filter_map(|b| b.value.as_ref())
    }

    pub(super) fn retain(&mut self, mut keep: impl FnMut(&mut T) -> bool) {
        let Some(end) = self.buckets.iter().position(|b| b.value.is_none()) else {
            return;
        };
        let mask = self.buckets.len() - 1;
        let mut at = (end + 1) & mask;
        while at != end {
            if self.buckets[at]
                .value
                .as_mut()
                .is_some_and(|value| !keep(value))
            {
                self.remove_at(at);
            } else {
                at = (at + 1) & mask;
            }
        }
    }

    pub(super) fn reserve(&mut self) -> Result<()> {
        let buckets = self.buckets.len();
        // Leave at least one bucket empty so every probe terminates.
        if self.len + (buckets / 8).max(1) >= buckets {
            self.resize(buckets.checked_mul(2).ok_or(Error::Overflow)?.max(4))?;
        }
        Ok(())
    }

    fn shrink(&mut self) {
        if self.buckets.len() > 4 * self.len + 64 {
            let buckets = if self.len == 0 {
                0
            } else {
                (2 * self.len).next_power_of_two().max(4)
            };
            let _ = self.resize(buckets);
        }
    }

    #[cold]
    #[inline(never)]
    fn resize(&mut self, size: usize) -> Result<()> {
        let mut buckets = BudgetVec::new(self.buckets.budget());
        buckets.try_extend_with(size, |_| Bucket::EMPTY)?;
        for old in &mut *self.buckets {
            if old.value.is_some() {
                let index = Self::position(&buckets, old.hash, |_| false);
                buckets[index] = std::mem::replace(old, Bucket::EMPTY);
            }
        }
        self.buckets = buckets;
        Ok(())
    }
}

/// Values of `T` by keys `K`, cut to a limit as libass cuts its caches, and
/// charged to the renderer's budget: its slots, its index, each value's
/// shared allocation and the room its release records need. What a key or
/// value holds beyond them is charged where it is allocated.
#[derive(Debug)]
pub(super) struct Cache<K, T> {
    slots: BudgetVec<SlotState<K, T>>,
    /// The first free slot.
    free: Option<SlotId>,
    index: Index,
    hasher: KeyHasher,
    /// The use queue, oldest and newest.
    oldest: Option<SlotId>,
    newest: Option<SlotId>,
    released: Arc<ReleaseLog>,
    /// The release records the log has room for.
    records: usize,
    /// What the entries kept count, held ones too.
    size: usize,
    limit: usize,
}

impl<K: CacheKey, T> Cache<K, T> {
    const NODE_BYTES: usize = arc_bytes::<Node<T>>();

    pub(super) fn new(budget: &Budget) -> Self {
        Self {
            slots: BudgetVec::new(budget),
            free: None,
            index: Index::new(budget),
            hasher: KeyHasher::new(),
            oldest: None,
            newest: None,
            released: Arc::new(ReleaseLog::new(budget)),
            records: 0,
            size: 0,
            limit: usize::MAX,
        }
    }

    /// What is kept for `key`, which is now the newest in the use queue,
    /// queued again if it was cut while held.
    pub(super) fn get(&mut self, key: K::View<'_>) -> Option<Found<T>> {
        let at = self.find(&key)?;
        let entry = self.entry_mut(at);
        let found = match &mut entry.value {
            Value::Kept(node) => Found::Value(Kept(Arc::clone(node))),
            Value::Lent(lent) => {
                let Some(node) = lent.reclaim() else {
                    // Let go but not yet taken out: as good as gone.
                    self.remove(at);
                    return None;
                };
                node.released.lent.store(false, Ordering::Relaxed);
                entry.value = Value::Kept(Arc::clone(&node));
                Found::Value(Kept(node))
            }
            Value::Absent => Found::Absent,
        };
        self.unqueue(at);
        self.queue(at);
        Some(found)
    }

    /// Keeps `value` for `key`, absent before, counted as `size` and,
    /// unless it counts 1 as an outline does, `ITEM_BYTES` for its record;
    /// then cuts the cache to its limit if it is past it.
    ///
    /// # Errors
    ///
    /// `Overflow` when the count would, and the budget's errors; the cache is
    /// then unchanged.
    pub(super) fn insert(&mut self, key: K, value: T, size: usize) -> Result<Kept<T>> {
        let charge = self.slots.budget().reserve(Self::NODE_BYTES)?;
        let at = self.add(key, size)?;
        let node = Arc::new(Node {
            value,
            released: Released {
                log: Arc::clone(&self.released),
                slot: at,
                lent: AtomicBool::new(false),
            },
            charge: Mutex::new(Some(charge)),
        });
        self.entry_mut(at).value = Value::Kept(Arc::clone(&node));
        self.settle();
        Ok(Kept(node))
    }

    /// Keeps `key` without a value, as [`Cache::insert`] keeps a value.
    ///
    /// # Errors
    ///
    /// As [`Cache::insert`].
    pub(super) fn insert_absent(&mut self, key: K, size: usize) -> Result<()> {
        self.add(key, size)?;
        self.settle();
        Ok(())
    }

    /// Adds an entry for `key` without a value as the newest in the queue.
    fn add(&mut self, key: K, size: usize) -> Result<SlotId> {
        let hash = self.hasher.hash_one(key.view());
        debug_assert!(self.find(&key.view()).is_none(), "a key kept twice");
        let size = if size == 1 {
            Some(1)
        } else {
            size.checked_add(ITEM_BYTES)
        };
        let total = size
            .and_then(|size| self.size.checked_add(size).map(|total| (size, total)))
            .ok_or(Error::Overflow)?;
        let at = self.reserve()?;
        let (size, total) = total;
        self.take_slot(at);
        self.index.insert(hash, at);
        self.slots[at.index()] = SlotState::Used(Entry {
            key,
            hash,
            value: Value::Absent,
            size,
            older: None,
            newer: None,
        });
        self.size = total;
        self.queue(at);
        Ok(at)
    }

    /// Cuts the cache to `limit` as libass cuts its caches, and keeps it
    /// within `limit` until the next cut.
    ///
    /// libass cuts only when a frame starts, so whatever a frame draws stays
    /// until the next one. This cache is also cut, the same way, when an
    /// insertion takes it past `limit` and when the renderer lets go of a run
    /// or an event ([`settle`](Self::settle)), so it holds at most `limit`
    /// beyond what is in use. Those cuts never take an entry something holds,
    /// so nothing a frame shows goes, and an entry looked up again is drawn
    /// the same under its key: images and change values stay libass's.
    pub(super) fn cut(&mut self, limit: usize) {
        self.limit = limit;
        self.settle();
    }

    /// Takes out the entries let go of since the last look, as libass
    /// frees an entry cut while held when its last holder lets go; then,
    /// oldest first, an entry nothing holds goes and a held one leaves the
    /// queue, until the cache counts at most its limit. Taking an entry out
    /// lets go of its key, which may let go of another entry, as libass's
    /// keys hold the entries they name.
    pub(super) fn settle(&mut self) {
        self.take_released();
        while self.size > self.limit
            && let Some(at) = self.oldest
        {
            self.unqueue(at);
            let entry = self.entry_mut(at);
            let held = match &entry.value {
                Value::Kept(node) if Arc::strong_count(node) > 1 => {
                    // Lent before the cache lets go, so that the last holder
                    // tells it.
                    node.released.lent.store(true, Ordering::Relaxed);
                    Some(Lent::new(node))
                }
                _ => None,
            };
            match held {
                Some(node) => entry.value = Value::Lent(node),
                None => self.remove(at),
            }
            self.take_released();
        }
        self.index.shrink();
    }

    /// Takes out the entries whose values were let go, cut while held.
    fn take_released(&mut self) {
        while let Some(at) = self.released.pop() {
            // A release may arrive after a lookup removed the dead value and
            // the slot was reused. Only the slot's current dead value can go.
            if let Some(SlotState::Used(Entry {
                value: Value::Lent(value),
                ..
            })) = self.slots.get(at.index())
                && value.node.strong_count() == 0
            {
                self.remove(at);
            }
        }
    }

    /// Room for one more entry's slot, index bucket and release record.
    ///
    /// # Errors
    ///
    /// `Overflow` when every slot number is taken, and the budget's errors.
    fn reserve(&mut self) -> Result<SlotId> {
        let at = if let Some(free) = self.free {
            free
        } else {
            let at = SlotId::new(self.slots.len()).ok_or(Error::Overflow)?;
            if self.slots.len() == self.slots.capacity() {
                // By half: a run holds its entries, so the slab grows to the
                // longest run, and keeps the slack.
                self.slots
                    .try_reserve_exact((self.slots.len() / 2).max(16))?;
            }
            at
        };
        self.index.reserve()?;
        let records = self.slots.capacity();
        if self.records < records {
            self.released
                .lock()
                .slots
                .try_resize(records, Release::Idle)?;
            self.records = records;
        }
        Ok(at)
    }

    /// A free slot, from the free list or new.
    fn take_slot(&mut self, at: SlotId) {
        if let Some(SlotState::Free { next }) = self.slots.get(at.index()) {
            self.free = *next;
            return;
        }
        let free = SlotState::Free { next: None };
        // Reserved in `reserve`.
        let _ = self.slots.try_push(free);
    }

    fn find(&self, key: &K::View<'_>) -> Option<SlotId> {
        let hash = self.hasher.hash_one(key);
        self.index
            .get(hash, |&at| K::same(&self.entry(at).key.view(), key))
            .copied()
    }

    /// The entry at `at`, a slot the index or the use queue links.
    fn entry(&self, at: SlotId) -> &Entry<K, T> {
        match &self.slots[at.index()] {
            SlotState::Used(entry) => entry,
            SlotState::Free { .. } => unreachable!("a free slot linked"),
        }
    }

    /// [`Cache::entry`], to change.
    fn entry_mut(&mut self, at: SlotId) -> &mut Entry<K, T> {
        match &mut self.slots[at.index()] {
            SlotState::Used(entry) => entry,
            SlotState::Free { .. } => unreachable!("a free slot linked"),
        }
    }

    /// Makes `at` the newest in the use queue.
    fn queue(&mut self, at: SlotId) {
        let newest = self.newest;
        let entry = self.entry_mut(at);
        entry.older = newest;
        entry.newer = None;
        if let Some(newest) = newest {
            self.entry_mut(newest).newer = Some(at);
        } else {
            self.oldest = Some(at);
        }
        self.newest = Some(at);
    }

    /// Takes `at` out of the use queue, if it is in it.
    fn unqueue(&mut self, at: SlotId) {
        let entry = self.entry_mut(at);
        let (older, newer) = (entry.older, entry.newer);
        entry.older = None;
        entry.newer = None;
        if self.oldest == Some(at) {
            self.oldest = newer;
        } else if let Some(older) = older {
            self.entry_mut(older).newer = newer;
        } else {
            // Not queued.
            return;
        }
        if self.newest == Some(at) {
            self.newest = older;
        } else if let Some(newer) = newer {
            self.entry_mut(newer).older = older;
        }
    }

    /// Takes the entry at `at` out of the cache, its key and value with it.
    fn remove(&mut self, at: SlotId) {
        self.unqueue(at);
        self.index.remove(self.entry(at).hash, |&slot| slot == at);
        let state = std::mem::replace(
            &mut self.slots[at.index()],
            SlotState::Free { next: self.free },
        );
        self.free = Some(at);
        if let SlotState::Used(entry) = state {
            debug_assert!(entry.size <= self.size);
            self.size = self.size.saturating_sub(entry.size);
            // Dropping the entry lets go of its key and value, which may log
            // other entries as released.
            drop(entry);
        }
    }

    /// What libass counts for the entries kept.
    #[cfg(test)]
    pub(super) fn size(&self) -> usize {
        self.size
    }

    /// The entries kept.
    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        let used = |slot: &&SlotState<K, T>| matches!(slot, SlotState::Used(_));
        self.slots.iter().filter(used).count()
    }
}

/// What the caches count for an entry, as libass counts it: an outline 1;
/// a bitmap a fixed part for its key, its bitmap and its outline, in words
/// of the target and bytes, then its pixels, 8 bytes an outline point and 1
/// a segment; a composite a fixed part for its key and value, a part per
/// glyph and its pixels; each but an outline also an entry's [`item`]. Those
/// counts make the caches cut in the order libass's do, which the
/// `cache-eviction.ass` fixture of `ass-render` observes through change
/// values. Each takes the word size, so both targets' counts are checked.
pub(super) mod sizes {
    const WORD: usize = size_of::<usize>();

    /// An entry: eight words.
    pub(super) const fn item(word: usize) -> usize {
        8 * word
    }

    /// A bitmap: 16 bytes and two words.
    const fn bitmap_record(word: usize) -> usize {
        16 + 2 * word
    }

    /// A bitmap's key: a word and 32 bytes.
    const fn bitmap_key(word: usize) -> usize {
        word + 32
    }

    /// An outline: 13 words and 28 bytes, rounded up to a whole word.
    const fn outline_value(word: usize) -> usize {
        (13 * word + 28).next_multiple_of(word)
    }

    /// A composite's key: 24 bytes and two words.
    const fn composite_key(word: usize) -> usize {
        24 + 2 * word
    }

    /// A composite's value: three bitmaps.
    const fn composite_value(word: usize) -> usize {
        3 * bitmap_record(word)
    }

    /// A glyph of a composite's key: two words and 16 bytes.
    const fn bitmap_ref(word: usize) -> usize {
        2 * word + 16
    }

    /// What a bitmap of `pixels` bytes, stride × height, counts when drawn
    /// from outlines of `points` points and `segments` segments in all.
    pub(in super::super) const fn bitmap(pixels: usize, points: usize, segments: usize) -> usize {
        bitmap_on(WORD, pixels, points, segments)
    }

    const fn bitmap_on(word: usize, pixels: usize, points: usize, segments: usize) -> usize {
        (bitmap_key(word) + bitmap_record(word) + outline_value(word))
            .saturating_add(pixels)
            .saturating_add(points.saturating_mul(8))
            .saturating_add(segments)
    }

    /// What a composite of `glyphs` glyphs counts, its fill, border and
    /// shadow holding `pixels` bytes.
    pub(in super::super) const fn composite(glyphs: usize, pixels: usize) -> usize {
        composite_on(WORD, glyphs, pixels)
    }

    const fn composite_on(word: usize, glyphs: usize, pixels: usize) -> usize {
        (composite_key(word) + composite_value(word))
            .saturating_add(glyphs.saturating_mul(bitmap_ref(word)))
            .saturating_add(pixels)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// The parts on 64-bit and on 32-bit ARM: an entry, a bitmap's key, a
        /// bitmap, an outline, a composite's key and value, and a glyph of a
        /// composite's key.
        const LAYOUTS: [(usize, [usize; 7]); 2] = [
            (8, [64, 40, 32, 136, 40, 96, 32]),
            (4, [32, 36, 24, 80, 32, 72, 24]),
        ];

        #[test]
        fn entry_counts_hold_for_both_word_sizes() {
            for (word, [item_, key, record, outline, composite, value, reference]) in LAYOUTS {
                assert_eq!(item(word), item_);
                assert_eq!(bitmap_key(word), key);
                assert_eq!(bitmap_record(word), record);
                assert_eq!(outline_value(word), outline);
                assert_eq!(composite_key(word), composite);
                assert_eq!(composite_value(word), value);
                assert_eq!(bitmap_ref(word), reference);
                assert_eq!(
                    bitmap_on(word, 100, 3, 2),
                    key + record + outline + 100 + 24 + 2
                );
                assert_eq!(
                    composite_on(word, 2, 100),
                    composite + value + 2 * reference + 100
                );
            }
        }

        #[test]
        fn counts_saturate() {
            assert_eq!(bitmap(usize::MAX, usize::MAX, 1), usize::MAX);
            assert_eq!(composite(usize::MAX, 1), usize::MAX);
        }
    }
}

#[cfg(test)]
mod tests {
    use triergon_core::Budget;

    use std::hash::BuildHasher;

    use super::{
        Bucket, CacheKey, Found, ITEM_BYTES, Index, Kept, KeyHasher, Release, ReleaseLog, SlotId,
    };

    type Cache<T = u32> = super::Cache<u32, T>;

    #[test]
    fn keys_hash_alike_within_a_cache_and_apart_by_any_word() {
        let hasher = KeyHasher::new();
        let keys: [&[u8]; 5] = [b"", b"a", b"a\0", b"abcdefgh", b"abcdefghi"];
        let hashes = keys.map(|key| hasher.hash_one(key));
        for (i, a) in hashes.iter().enumerate() {
            assert_eq!(*a, hasher.hash_one(keys[i]));
            assert!(hashes[i + 1..].iter().all(|b| a != b), "{:?}", keys[i]);
        }
        assert_ne!(
            hasher.hash_one((1_u32, 2_u32)),
            hasher.hash_one((2_u32, 1_u32))
        );
    }

    impl CacheKey for u32 {
        type View<'a> = u32;

        fn view(&self) -> u32 {
            *self
        }

        fn same(a: &u32, b: &u32) -> bool {
            a == b
        }
    }

    fn cache<T>() -> Cache<T> {
        Cache::new(&Budget::new(1 << 20).unwrap())
    }

    fn found<T: Copy>(cache: &mut Cache<T>, key: u32) -> Option<T> {
        cache.get(key).and_then(Found::value).map(|value| *value)
    }

    #[test]
    fn a_cut_takes_the_least_recently_used_until_it_fits() {
        let mut cache = cache();
        for key in 0..4 {
            cache.insert(key, key, 100).unwrap();
        }
        assert_eq!(found(&mut cache, 0), Some(0));
        // 1 and 2 go: the oldest uses, until two entries remain.
        cache.cut(2 * (100 + ITEM_BYTES));
        assert_eq!(cache.size(), 2 * (100 + ITEM_BYTES));
        assert!(found(&mut cache, 1).is_none() && found(&mut cache, 2).is_none());
        assert!(found(&mut cache, 0).is_some() && found(&mut cache, 3).is_some());
    }

    #[test]
    fn an_insertion_past_the_limit_cuts_as_the_frame_cut_does() {
        let mut cache = cache();
        cache.cut(2 * (100 + ITEM_BYTES));
        let held = cache.insert(0, 0, 100).unwrap();
        for key in 1..4 {
            cache.insert(key, key, 100).unwrap();
        }
        // The oldest free entries went as the newer came; the held one stays,
        // out of the queue and counted.
        assert_eq!(cache.size(), 2 * (100 + ITEM_BYTES));
        assert!(found(&mut cache, 1).is_none() && found(&mut cache, 2).is_none());
        assert!(found(&mut cache, 3).is_some());
        let Some(Found::Value(again)) = cache.get(0) else {
            panic!("the held entry went");
        };
        assert!(Kept::ptr_eq(&held, &again));
    }

    #[test]
    fn a_held_entry_goes_when_its_last_holder_lets_go() {
        let mut cache = cache();
        let held = cache.insert(0, 0, 100).unwrap();
        cache.insert(1, 1, 100).unwrap();
        cache.insert(2, 2, 100).unwrap();
        // The cut passes the held entry and takes the free ones after it
        // until the size fits, which the held one alone does not.
        cache.cut(0);
        assert_eq!((cache.len(), cache.size()), (1, 100 + ITEM_BYTES));
        // The moment it is let go, it leaves the cache.
        drop(held);
        cache.settle();
        assert_eq!((cache.len(), cache.size()), (0, 0));
        assert!(cache.get(0).is_none());
    }

    #[test]
    fn a_lookup_queues_a_held_entry_again() {
        let mut cache = cache();
        let held = cache.insert(0, 0, 100).unwrap();
        cache.cut(0);
        assert!(found(&mut cache, 0).is_some());
        // Queued again, it stays when let go until a cut takes it.
        drop(held);
        cache.cut(1000);
        assert_eq!(cache.len(), 1);
        cache.cut(0);
        assert_eq!(cache.len(), 0);
    }

    #[test]
    fn a_lookup_of_a_held_entry_let_go_since_finds_nothing() {
        let mut cache = cache();
        let held = cache.insert(0, 0, 100).unwrap();
        cache.cut(0);
        // Let go, but not yet taken out: the lookup takes it out.
        drop(held);
        assert!(cache.get(0).is_none());
        assert_eq!((cache.len(), cache.size()), (0, 0));
    }

    #[test]
    fn releases_use_one_charged_record_per_slot() {
        let budget = Budget::new(1024).unwrap();
        let log = ReleaseLog::new(&budget);
        log.lock().slots.try_resize(1, Release::Idle).unwrap();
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

    #[test]
    fn a_stale_release_record_leaves_the_slot_s_new_entry() {
        let mut cache = cache();
        let held = cache.insert(0, 0, 100).unwrap();
        cache.cut(0);
        // Its release is recorded, and the lookup frees its slot before the
        // record is read.
        drop(held);
        assert!(cache.get(0).is_none());
        // The next entry takes the slot while the record is pending; held,
        // it outlasts the cut that reads the record.
        let next = cache.insert(1, 1, 100).unwrap();
        cache.settle();
        assert_eq!(cache.len(), 1);
        let Some(Found::Value(found)) = cache.get(1) else {
            panic!("the stale record took the new entry");
        };
        assert!(Kept::ptr_eq(&found, &next));
    }

    #[test]
    fn each_value_and_the_index_are_charged() {
        let budget = Budget::new(1 << 20).unwrap();
        let mut cache: Cache = Cache::new(&budget);
        cache.insert(0, 0, 10).unwrap();
        let one = budget.used();
        for key in 1..100 {
            cache.insert(key, key, 10).unwrap();
        }
        let values = 99 * Cache::<u32>::NODE_BYTES;
        assert!(budget.used() >= one + values, "{} {one}", budget.used());
        // At least a bucket per entry besides.
        let buckets = 100 * size_of::<Bucket<SlotId>>();
        let full = budget.used();
        assert!(full >= values + buckets);
        // The values' charges go with them.
        cache.cut(0);
        assert!(budget.used() + values <= full, "{} {full}", budget.used());
    }

    #[test]
    fn an_index_refusal_leaves_no_uncharged_buckets() {
        let budget = Budget::new(4096).unwrap();
        let mut cache: Cache = Cache::new(&budget);
        cache.slots.try_reserve_exact(16).unwrap();
        cache
            .released
            .lock()
            .slots
            .try_resize(16, Release::Idle)
            .unwrap();
        cache.records = 16;
        let blocker = budget.reserve(budget.available()).unwrap();

        assert!(cache.insert_absent(0, 1).is_err());
        assert_eq!(cache.index.buckets.capacity(), 0);

        drop(blocker);
        cache.insert_absent(0, 1).unwrap();
        assert!(matches!(cache.get(0), Some(Found::Absent)));
    }

    #[test]
    fn a_lent_node_stays_charged_when_the_cache_drops() {
        let budget = Budget::new(4096).unwrap();
        let mut cache: Cache = Cache::new(&budget);
        let held = cache.insert(0, 42, 1).unwrap();
        let records = cache.released.lock().slots.capacity() * size_of::<Release>();
        cache.cut(0);
        drop(cache);

        assert_eq!(*held, 42);
        assert_eq!(
            budget.used(),
            Budget::control_storage_bytes() + records + Cache::<u32>::NODE_BYTES,
        );
        drop(held);
        assert_eq!(budget.used(), Budget::control_storage_bytes());
    }

    #[test]
    fn a_dead_lent_nodes_backing_allocation_stays_charged_until_eviction() {
        let budget = Budget::new(4096).unwrap();
        let mut cache: Cache = Cache::new(&budget);
        let held = cache.insert(0, 42, 1).unwrap();
        cache.cut(0);
        let charged = budget.used();

        drop(held);
        assert_eq!(budget.used(), charged);
        cache.settle();
        assert_eq!(budget.used(), charged - Cache::<u32>::NODE_BYTES);
    }

    #[test]
    fn removing_a_wrapped_probe_chain_keeps_its_storage_charged() {
        let budget = Budget::new(4096).unwrap();
        let mut index = Index::new(&budget);
        let [first, collision, last] = [0, 1, 2].map(|i| SlotId::new(i).unwrap());
        for (hash, slot) in [(3, first), (3, collision), (4, last)] {
            index.reserve().unwrap();
            index.insert(hash, slot);
        }
        let charged = Budget::control_storage_bytes() + 4 * size_of::<Bucket<SlotId>>();
        assert_eq!(budget.used(), charged);
        index.remove(3, |&slot| slot == first);
        assert_eq!(index.get(3, |&slot| slot == first), None);
        assert_eq!(index.get(3, |&slot| slot == collision), Some(&collision));
        assert_eq!(index.get(4, |_| true), Some(&last));
        assert_eq!(budget.used(), charged);
        drop(index);
        assert_eq!(budget.used(), Budget::control_storage_bytes());
    }

    #[test]
    fn an_entry_counted_as_one_takes_no_item_record() {
        let mut cache = cache();
        for key in 0..3 {
            cache.insert(key, key, 1).unwrap();
        }
        assert_eq!(cache.size(), 3);
        cache.cut(2);
        assert!(found(&mut cache, 0).is_none());
        assert_eq!(cache.size(), 2);
    }

    /// A key whose value cannot be made, such as an outline that cannot be
    /// built, is kept without one, counted, found as such, and goes at a cut
    /// like any entry nothing holds.
    #[test]
    fn an_absent_value_is_kept_and_cut_as_any_other() {
        let mut cache: Cache = cache();
        cache.insert_absent(0, 10).unwrap();
        assert!(matches!(cache.get(0), Some(Found::Absent)));
        assert_eq!((cache.len(), cache.size()), (1, 10 + ITEM_BYTES));
        cache.cut(0);
        assert!(cache.get(0).is_none());
    }

    /// Outlines whose keys hold others: G, a border B(G) whose key holds
    /// G, and X, cut to one. libass's cut finds G held and takes it out of
    /// the queue, takes B, which lets go of G, which goes too, and keeps X.
    #[test]
    fn letting_go_of_a_key_cascades_as_in_libass() {
        type Outlines = super::Cache<Key, u32>;
        #[derive(Debug)]
        enum Key {
            Glyph(u32),
            Border(Kept<u32>),
        }
        impl CacheKey for Key {
            type View<'a> = (u32, *const ());

            fn view(&self) -> (u32, *const ()) {
                match self {
                    Key::Glyph(id) => (*id, std::ptr::null()),
                    Key::Border(glyph) => (u32::MAX, Kept::as_ptr(glyph)),
                }
            }

            fn same(a: &(u32, *const ()), b: &(u32, *const ())) -> bool {
                a == b
            }
        }
        let mut cache = Outlines::new(&Budget::new(1 << 20).unwrap());
        let g = cache.insert(Key::Glyph(0), 0, 1).unwrap();
        cache.insert(Key::Border(g.clone()), 1, 1).unwrap();
        drop(g);
        cache.insert(Key::Glyph(2), 2, 1).unwrap();
        cache.cut(1);
        assert_eq!(cache.len(), 1);
        assert!(cache.get((2, std::ptr::null())).is_some());
    }

    /// Lookups leave nothing behind that holds a value: an outline a
    /// bitmap's key held goes once that bitmap does, however often it was
    /// looked up.
    #[test]
    fn lookups_do_not_hold_other_caches_values() {
        let mut outlines: Cache = cache();
        let outline = outlines.insert(0, 0, 1).unwrap();
        let mut bitmaps: super::Cache<u32, Kept<u32>> =
            super::Cache::new(&Budget::new(1 << 20).unwrap());
        bitmaps.insert(7, outline, 100).unwrap();
        for _ in 0..1000 {
            assert!(bitmaps.get(7).is_some());
        }
        outlines.cut(0);
        assert_eq!(outlines.len(), 1);
        bitmaps.cut(0);
        outlines.settle();
        assert_eq!(outlines.len(), 0);
    }

    #[test]
    fn an_exhausted_budget_leaves_the_cache_unchanged() {
        let budget = Budget::new(4096).unwrap();
        let mut cache: Cache = Cache::new(&budget);
        let mut kept = 0;
        while cache.insert(kept, kept, 10).is_ok() {
            kept += 1;
            assert!(kept < 10_000, "the budget never ran out");
        }
        // The refused insertion left nothing behind, and lookups and cuts
        // need nothing of the budget.
        assert_eq!(cache.len(), kept as usize);
        assert!(cache.get(kept).is_none());
        assert_eq!(found(&mut cache, 0), Some(0));
        cache.cut(0);
        assert_eq!(cache.len(), 0);
        assert!(cache.insert(0, 0, 10).is_ok());
    }

    #[test]
    fn a_held_bitmap_stays_charged_until_it_is_let_go() {
        use triergon_raster::{Bitmap, Limits};
        let budget = Budget::new(1 << 20).unwrap();
        let mut cache: super::Cache<u32, Bitmap> = super::Cache::new(&budget);
        let bitmap = Bitmap::new(&budget, 64, 64, &Limits::default()).unwrap();
        let held = cache.insert(0, bitmap, 64 * 64).unwrap();
        let charged = budget.used();
        // Cut to nothing while held: it stays, counted and charged.
        cache.cut(0);
        assert_eq!(cache.size(), 64 * 64 + ITEM_BYTES);
        assert_eq!(budget.used(), charged);
        // Let go, it goes, and so does its pixels' charge.
        drop(held);
        cache.settle();
        assert_eq!(cache.size(), 0);
        assert!(
            budget.used() + 64 * 64 <= charged,
            "{} {charged}",
            budget.used()
        );
    }
}
