//! A charged hash table, its hasher for short keys and the slot numbers it indexes.
//! Translated from libass 0.17.5 (see `docs/provenance.md`).

use std::hash::{BuildHasher, Hasher, RandomState};
use std::marker::PhantomData;
use std::num::NonZeroU32;

use triergon_core::{Budget, BudgetVec, Error, Result};

/// The position of a value in a slab, one-based so that an absent one takes no room.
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

/// A seeded hash for short keys, with a folded multiply per word.
#[derive(Clone, Copy, Debug)]
pub(super) struct KeyHasher {
    seed: u64,
}

impl KeyHasher {
    pub(super) fn new() -> Self {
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

pub(super) struct KeyState(u64);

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
pub(super) struct Bucket<T> {
    hash: u64,
    value: Option<T>,
}

impl<T> Bucket<T> {
    const EMPTY: Self = Self {
        hash: 0,
        value: None,
    };
}

/// Room in a table for its next insertion, from [`Table::reserve`].
#[derive(Debug)]
#[must_use]
pub(super) struct Vacancy<T>(PhantomData<T>);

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

    pub(super) fn insert(&mut self, _: Vacancy<T>, hash: u64, value: T) {
        let index = Self::position(&self.buckets, hash, |_| false);
        self.buckets[index] = Bucket {
            hash,
            value: Some(value),
        };
        self.len += 1;
    }

    pub(super) fn remove(&mut self, hash: u64, matches: impl Fn(&T) -> bool) -> Option<T> {
        if self.buckets.is_empty() {
            return None;
        }
        self.take(Self::position(&self.buckets, hash, matches))
    }

    /// Empties bucket `gap` and closes the probe chains that ran through it.
    fn take(&mut self, mut gap: usize) -> Option<T> {
        let value = self.buckets[gap].value.take()?;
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
        Some(value)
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
                self.take(at);
            } else {
                at = (at + 1) & mask;
            }
        }
    }

    /// Makes room for one more value.
    pub(super) fn reserve(&mut self) -> Result<Vacancy<T>> {
        let buckets = self.buckets.len();
        // Leave at least one bucket empty so every probe terminates.
        if self.len + (buckets / 8).max(1) >= buckets {
            self.resize(buckets.checked_mul(2).ok_or(Error::Overflow)?.max(4))?;
        }
        Ok(Vacancy(PhantomData))
    }

    pub(super) fn shrink(&mut self) {
        if self.buckets.len() > 4 * self.len + 64 {
            let buckets = if self.len == 0 {
                0
            } else {
                (2 * self.len).next_power_of_two().max(4)
            };
            let _ = self.resize(buckets);
        }
    }

    #[cfg(test)]
    pub(super) fn capacity(&self) -> usize {
        self.buckets.capacity()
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

#[cfg(test)]
mod tests {
    use std::hash::BuildHasher;

    use triergon_core::Budget;

    use super::{Bucket, Index, KeyHasher, SlotId};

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

    #[test]
    fn removing_a_wrapped_probe_chain_keeps_its_storage_charged() {
        let budget = Budget::new(4096).unwrap();
        let mut index = Index::new(&budget);
        let [first, collision, last] = [0, 1, 2].map(|i| SlotId::new(i).unwrap());
        for (hash, slot) in [(3, first), (3, collision), (4, last)] {
            let vacancy = index.reserve().unwrap();
            index.insert(vacancy, hash, slot);
        }
        let charged = Budget::control_storage_bytes() + 4 * size_of::<Bucket<SlotId>>();
        assert_eq!(budget.used(), charged);
        assert_eq!(index.remove(3, |&slot| slot == first), Some(first));
        assert_eq!(index.get(3, |&slot| slot == first), None);
        assert_eq!(index.get(3, |&slot| slot == collision), Some(&collision));
        assert_eq!(index.get(4, |_| true), Some(&last));
        assert_eq!(budget.used(), charged);
        drop(index);
        assert_eq!(budget.used(), Budget::control_storage_bytes());
    }

    #[test]
    fn removing_an_absent_value_changes_nothing() {
        let budget = Budget::new(4096).unwrap();
        let mut index = Index::new(&budget);
        assert_eq!(index.remove(3, |_| true), None);
        let vacancy = index.reserve().unwrap();
        let slot = SlotId::new(0).unwrap();
        index.insert(vacancy, 3, slot);
        assert_eq!(index.remove(3, |_| false), None);
        assert_eq!(index.remove(2, |_| true), None);
        assert_eq!(index.get(3, |_| true), Some(&slot));
        assert_eq!(index.values().count(), 1);
    }
}
