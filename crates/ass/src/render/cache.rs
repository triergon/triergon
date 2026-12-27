//! The renderer cuts outlines by count and bitmaps by bytes, least recently used first.
//! An entry a frame still holds leaves the use queue but remains charged and findable.
//! Bitmap keys keep their outlines alive; composite keys keep the bitmap keys rather
//! than the bitmaps, which may leave their cache while the composite is displayed.
//! Translated from libass 0.17.5 (see `docs/provenance.md`).

use std::hash::{BuildHasher, Hash};
use std::sync::Arc;

use triergon_core::{Budget, BudgetVec, Error, Result};

use super::kept::{Kept, Lent, Node, ReleaseLog, arc_bytes};
use super::table::{Index, KeyHasher, SlotId, Vacancy};

/// A cache key and a borrowed view that hashes and compares alike.
pub(super) trait CacheKey {
    type View<'a>: Hash
    where
        Self: 'a;

    fn view(&self) -> Self::View<'_>;

    /// Whether two views, borrowed for different lifetimes, are equal.
    fn same(a: &Self::View<'_>, b: &Self::View<'_>) -> bool;
}

#[derive(Debug)]
pub(super) enum Found<T> {
    Value(Kept<T>),
    /// No value: the key was kept by [`Cache::insert_absent`].
    Absent,
}

impl<T> Found<T> {
    pub(super) fn value(self) -> Option<Kept<T>> {
        match self {
            Self::Value(kept) => Some(kept),
            Self::Absent => None,
        }
    }
}

/// A failed construction keeps its key without a value.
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
    /// What it counts towards the limit.
    size: usize,
    /// A lent entry is outside the use queue.
    older: Option<SlotId>,
    newer: Option<SlotId>,
}

#[derive(Debug)]
enum SlotState<K, T> {
    Free { next: Option<SlotId> },
    Used(Entry<K, T>),
}

/// The slots, index, shared values and release records charge the renderer's
/// budget. Keys and values charge the allocations they own.
#[derive(Debug)]
pub(super) struct Cache<K, T> {
    slots: BudgetVec<SlotState<K, T>>,
    free: Option<SlotId>,
    index: Index,
    hasher: KeyHasher,
    oldest: Option<SlotId>,
    newest: Option<SlotId>,
    released: Arc<ReleaseLog>,
    records: usize,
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

    /// Finds and queues the entry as newest, including lent values.
    pub(super) fn get(&mut self, key: K::View<'_>) -> Option<Found<T>> {
        let at = self.find(&key)?;
        let entry = self.entry_mut(at);
        let found = match &mut entry.value {
            Value::Kept(node) => Found::Value(Kept(Arc::clone(node))),
            Value::Lent(lent) => {
                let Some(node) = lent.reclaim() else {
                    self.remove(at);
                    return None;
                };
                entry.value = Value::Kept(Arc::clone(&node));
                Found::Value(Kept(node))
            }
            Value::Absent => Found::Absent,
        };
        self.unqueue(at);
        self.queue(at);
        Some(found)
    }

    /// Inserts a new key that counts `size` towards the limit. Overflow or a
    /// budget refusal leaves existing entries intact.
    pub(super) fn insert(&mut self, key: K, value: T, size: usize) -> Result<Kept<T>> {
        let charge = self.slots.budget().reserve(Self::NODE_BYTES)?;
        let at = self.add(key, size)?;
        let node = Arc::new(Node::new(value, charge, &self.released, at));
        self.entry_mut(at).value = Value::Kept(Arc::clone(&node));
        self.settle();
        Ok(Kept(node))
    }

    pub(super) fn insert_absent(&mut self, key: K, size: usize) -> Result<()> {
        self.add(key, size)?;
        self.settle();
        Ok(())
    }

    fn add(&mut self, key: K, size: usize) -> Result<SlotId> {
        let hash = self.hasher.hash_one(key.view());
        debug_assert!(self.find(&key.view()).is_none(), "a key kept twice");
        let total = self.size.checked_add(size).ok_or(Error::Overflow)?;
        let (at, vacancy) = self.reserve()?;
        self.take_slot(at)?;
        self.index.insert(vacancy, hash, at);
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

    /// Keeps at most `limit` beyond held entries, applying the same cut
    /// between frames, after insertions and after a run or event releases keys.
    pub(super) fn cut(&mut self, limit: usize) {
        self.limit = limit;
        self.settle();
    }

    /// Processes releases during eviction because dropping a key can release
    /// another value.
    pub(super) fn settle(&mut self) {
        self.take_released();
        while self.size > self.limit
            && let Some(at) = self.oldest
        {
            self.unqueue(at);
            let entry = self.entry_mut(at);
            let held = match &entry.value {
                Value::Kept(node) if Arc::strong_count(node) > 1 => Some(Lent::new(node)),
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
                && value.is_gone()
            {
                self.remove(at);
            }
        }
    }

    /// Reserves the slot, index bucket and release record before insertion.
    fn reserve(&mut self) -> Result<(SlotId, Vacancy<SlotId>)> {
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
        let vacancy = self.index.reserve()?;
        let records = self.slots.capacity();
        if self.records < records {
            self.released.resize(records)?;
            self.records = records;
        }
        Ok((at, vacancy))
    }

    fn take_slot(&mut self, at: SlotId) -> Result<()> {
        if let Some(SlotState::Free { next }) = self.slots.get(at.index()) {
            self.free = *next;
            return Ok(());
        }
        let free = SlotState::Free { next: None };
        self.slots.try_push(free).map_err(|e| e.error)
    }

    fn find(&self, key: &K::View<'_>) -> Option<SlotId> {
        let hash = self.hasher.hash_one(key);
        self.index
            .get(hash, |&at| K::same(&self.entry(at).key.view(), key))
            .copied()
    }

    // The index and use queue link only occupied slots.
    fn entry(&self, at: SlotId) -> &Entry<K, T> {
        match &self.slots[at.index()] {
            SlotState::Used(entry) => entry,
            SlotState::Free { .. } => unreachable!("a free slot linked"),
        }
    }

    fn entry_mut(&mut self, at: SlotId) -> &mut Entry<K, T> {
        match &mut self.slots[at.index()] {
            SlotState::Used(entry) => entry,
            SlotState::Free { .. } => unreachable!("a free slot linked"),
        }
    }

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
            return;
        }
        if self.newest == Some(at) {
            self.newest = older;
        } else if let Some(newer) = newer {
            self.entry_mut(newer).older = older;
        }
    }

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

    #[cfg(test)]
    pub(super) fn size(&self) -> usize {
        self.size
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        let used = |slot: &&SlotState<K, T>| matches!(slot, SlotState::Used(_));
        self.slots.iter().filter(used).count()
    }
}

#[cfg(test)]
mod tests {
    use triergon_core::Budget;

    use super::super::table::Bucket;
    use super::{CacheKey, Found, Kept, SlotId};

    type Cache<T = u32> = super::Cache<u32, T>;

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
        cache.cut(200);
        assert_eq!(cache.size(), 200);
        assert!(found(&mut cache, 1).is_none() && found(&mut cache, 2).is_none());
        assert!(found(&mut cache, 0).is_some() && found(&mut cache, 3).is_some());
    }

    #[test]
    fn an_insertion_past_the_limit_cuts_as_the_frame_cut_does() {
        let mut cache = cache();
        cache.cut(200);
        let held = cache.insert(0, 0, 100).unwrap();
        for key in 1..4 {
            cache.insert(key, key, 100).unwrap();
        }
        assert_eq!(cache.size(), 200);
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
        assert_eq!((cache.len(), cache.size()), (1, 100));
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
    fn a_stale_release_record_leaves_the_slot_s_new_entry() {
        let mut cache = cache();
        let held = cache.insert(0, 0, 100).unwrap();
        cache.cut(0);
        // Its release is recorded, and the lookup frees its slot before the
        // record is read.
        drop(held);
        assert!(cache.get(0).is_none());
        assert_eq!((cache.len(), cache.size()), (0, 0));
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
        let buckets = 100 * size_of::<Bucket<SlotId>>();
        let full = budget.used();
        assert!(full >= values + buckets);
        cache.cut(0);
        assert!(budget.used() + values <= full, "{} {full}", budget.used());
    }

    #[test]
    fn an_index_refusal_leaves_no_uncharged_buckets() {
        let budget = Budget::new(4096).unwrap();
        let mut cache: Cache = Cache::new(&budget);
        cache.slots.try_reserve_exact(16).unwrap();
        cache.released.resize(16).unwrap();
        cache.records = 16;
        let blocker = budget.reserve(budget.available()).unwrap();

        assert!(cache.insert_absent(0, 1).is_err());
        assert_eq!(cache.index.capacity(), 0);

        drop(blocker);
        cache.insert_absent(0, 1).unwrap();
        assert!(matches!(cache.get(0), Some(Found::Absent)));
    }

    #[test]
    fn a_lent_node_stays_charged_when_the_cache_drops() {
        let budget = Budget::new(4096).unwrap();
        let mut cache: Cache = Cache::new(&budget);
        let held = cache.insert(0, 42, 1).unwrap();
        let records = cache.released.storage_bytes();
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
    fn entries_count_only_the_size_they_were_given() {
        let mut cache = cache();
        for key in 0..3 {
            cache.insert(key, key, 1).unwrap();
        }
        assert_eq!(cache.size(), 3);
        cache.cut(2);
        assert!(found(&mut cache, 0).is_none());
        assert_eq!(cache.size(), 2);
    }

    #[test]
    fn an_absent_value_is_kept_and_cut_as_any_other() {
        let mut cache: Cache = cache();
        cache.insert_absent(0, 10).unwrap();
        assert!(matches!(cache.get(0), Some(Found::Absent)));
        assert_eq!((cache.len(), cache.size()), (1, 10));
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
        cache.cut(0);
        assert_eq!(cache.size(), 64 * 64);
        assert_eq!(budget.used(), charged);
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
