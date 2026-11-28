//! Charged byte storage: shared immutable spans ([`Bytes`]) and the growable
//! vector they are built in ([`BudgetVec`]).
use crate::{Budget, Error, Reservation, Result};
use std::{collections::VecDeque, ops::Range, sync::Arc};

#[derive(Debug)]
struct Storage {
    // Field drop order releases the allocation before returning its charge.
    data: Vec<u8>,
    charge: Reservation,
}
const STORAGE_BYTES: usize = size_of::<Storage>() + 2 * size_of::<usize>();

/// An immutable span of a shared, charged allocation.
///
/// Clones and slices share the allocation and cost no copy. Its whole capacity
/// and a fixed header ([`Bytes::owner_overhead_bytes`]) stay charged to the pool
/// until the last of them drops, however small the span each one shows.
#[derive(Clone, Debug)]
pub struct Bytes {
    storage: Arc<Storage>,
    range: Range<usize>,
}

/// A borrowed range of a [`Bytes`]. Copying or slicing it touches no reference
/// count; [`into_bytes`](Self::into_bytes) turns it into an owner.
#[derive(Clone, Copy)]
pub struct BytesView<'a> {
    backing: &'a Bytes,
    data: &'a [u8],
}

impl<'a> BytesView<'a> {
    /// Bytes in the range.
    pub fn len(self) -> usize {
        self.data.len()
    }
    /// Whether the range holds no bytes.
    pub fn is_empty(self) -> bool {
        self.data.is_empty()
    }
    /// The handle this range was borrowed from, which may show more or other
    /// bytes of the allocation.
    pub fn backing_bytes(self) -> &'a Bytes {
        self.backing
    }
    /// [`Bytes::retained_capacity`] of the backing handle.
    pub fn retained_capacity(self) -> usize {
        self.backing.retained_capacity()
    }
    /// [`Bytes::belongs_to`] of the backing handle.
    pub fn belongs_to(self, budget: &Budget) -> bool {
        self.backing.belongs_to(budget)
    }
    /// The sub-range `range`, relative to this one. A reversed range or one
    /// past the end is [`Error::Invalid`].
    pub fn slice(self, range: Range<usize>) -> Result<Self> {
        let data = self
            .data
            .get(range)
            .ok_or(Error::Invalid("byte span range"))?;
        Ok(Self {
            backing: self.backing,
            data,
        })
    }
    /// An owner of exactly this range, sharing the allocation.
    pub fn into_bytes(self) -> Result<Bytes> {
        let start = self.offset()?;
        let end = start.checked_add(self.len()).ok_or(Error::Overflow)?;
        self.backing.slice(start..end)
    }

    fn offset(self) -> Result<usize> {
        // Construction and subslicing keep both slices in the same allocation.
        self.data
            .as_ptr()
            .addr()
            .checked_sub(self.backing.as_ref().as_ptr().addr())
            .ok_or(Error::Invalid("byte span range"))
    }
}

impl std::fmt::Debug for BytesView<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let start = self.offset().map_err(|_| std::fmt::Error)?;
        let end = start.checked_add(self.len()).ok_or(std::fmt::Error)?;
        formatter
            .debug_struct("BytesView")
            .field("backing", &self.backing)
            .field("start", &start)
            .field("end", &end)
            .finish()
    }
}

impl AsRef<[u8]> for BytesView<'_> {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        self.data
    }
}

/// The identity of a shared allocation, for telling whether two [`Bytes`] share
/// one without keeping either alive. Equal values mean the same allocation only
/// while an owner of it lives: the address can be reused afterwards.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ByteStorageAddress(usize);

impl Bytes {
    /// A copy of `input` in a new allocation charged to `budget`.
    pub fn copy_from_slice(budget: &Budget, input: &[u8]) -> Result<Self> {
        let BudgetVec { mut data, charge } =
            BudgetVec::try_with_owner_capacity(budget, input.len())?;
        data.extend_from_slice(input);
        Ok(Self::from_storage(data, charge))
    }
    /// Adopts `input` without copying, charging its capacity and the header to
    /// `budget`. A refused charge returns the vector in the error.
    pub fn try_from_vec(
        budget: &Budget,
        input: Vec<u8>,
    ) -> std::result::Result<Self, Refused<Vec<u8>>> {
        let charge = input
            .capacity()
            .checked_add(STORAGE_BYTES)
            .ok_or(Error::Overflow)
            .and_then(|size| budget.reserve(size));
        match charge {
            Ok(charge) => Ok(Self::from_storage(input, charge)),
            Err(error) => Err(Refused {
                error,
                value: input,
            }),
        }
    }
    fn from_storage(data: Vec<u8>, charge: Reservation) -> Self {
        let range = 0..data.len();
        Self {
            storage: Arc::new(Storage { data, charge }),
            range,
        }
    }
    /// Another owner showing `range` of this span. A reversed range or one
    /// past the end is [`Error::Invalid`].
    pub fn slice(&self, range: Range<usize>) -> Result<Self> {
        let range = self.subrange(range)?;
        Ok(Self {
            storage: Arc::clone(&self.storage),
            range,
        })
    }
    /// [`slice`](Self::slice) as a borrow, which adds no owner.
    pub fn view(&self, range: Range<usize>) -> Result<BytesView<'_>> {
        let range = self.subrange(range)?;
        Ok(BytesView {
            backing: self,
            data: &self.storage.data[range],
        })
    }
    /// [`slice`](Self::slice) of this handle itself, which adds no owner. An
    /// invalid range drops the handle.
    pub fn into_slice(mut self, range: Range<usize>) -> Result<Self> {
        self.range = self.subrange(range)?;
        Ok(self)
    }
    fn subrange(&self, range: Range<usize>) -> Result<Range<usize>> {
        if range.start > range.end || range.end > self.len() {
            return Err(Error::Invalid("byte span range"));
        }
        let start = self
            .range
            .start
            .checked_add(range.start)
            .ok_or(Error::Overflow)?;
        let end = self
            .range
            .start
            .checked_add(range.end)
            .ok_or(Error::Overflow)?;
        Ok(start..end)
    }
    /// Bytes in the span.
    pub fn len(&self) -> usize {
        self.range.end - self.range.start
    }
    /// Whether the span holds no bytes.
    pub fn is_empty(&self) -> bool {
        self.range.is_empty()
    }
    /// Capacity of the whole allocation in bytes, whatever part this span shows.
    pub fn retained_capacity(&self) -> usize {
        self.storage.data.capacity()
    }
    /// Bytes the allocation holds charged: its capacity and
    /// [`owner_overhead_bytes`](Self::owner_overhead_bytes). Every owner of one
    /// allocation reports the same figure, so count each allocation once
    /// ([`shares_storage_with`](Self::shares_storage_with)).
    pub fn retained_storage_bytes(&self) -> usize {
        self.storage.charge.bytes()
    }
    /// Bytes charged for the header of every shared allocation, on top of its
    /// capacity.
    pub const fn owner_overhead_bytes() -> usize {
        STORAGE_BYTES
    }
    /// Whether both spans lie in one allocation.
    pub fn shares_storage_with(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.storage, &other.storage)
    }
    /// Whether another owner of this allocation exists.
    pub fn has_shared_storage(&self) -> bool {
        Arc::strong_count(&self.storage) != 1
    }
    /// The allocation's identity, comparable after this handle is gone.
    pub fn storage_address(&self) -> ByteStorageAddress {
        ByteStorageAddress(Arc::as_ptr(&self.storage).addr())
    }
    /// The pool the allocation is charged to.
    pub fn budget(&self) -> &Budget {
        &self.storage.charge.budget
    }
    /// Whether the allocation is charged to `budget`.
    pub fn belongs_to(&self, budget: &Budget) -> bool {
        self.budget().same_pool(budget)
    }
    /// Exclusive write access to a uniquely owned whole allocation, keeping its
    /// bytes and capacity. A shared allocation or a slice is returned intact.
    pub fn try_into_writer(mut self) -> std::result::Result<BytesWriter, Self> {
        if self.range != (0..self.storage.data.len()) || Arc::get_mut(&mut self.storage).is_none() {
            return Err(self);
        }
        Ok(BytesWriter(self.storage))
    }
    /// Reclaims the allocation, as [`BudgetVecIntoIter::reclaim`] does for a
    /// traversed vector: discards the bytes, whatever range this view covers,
    /// and returns an empty vector that keeps the capacity and is charged for
    /// exactly it; the shared-owner header's charge returns to the pool. Fails,
    /// returning this view intact, while another handle shares the allocation.
    pub fn try_reclaim(self) -> std::result::Result<BudgetVec<u8>, Self> {
        let Storage {
            mut data,
            mut charge,
        } = Arc::try_unwrap(self.storage).map_err(|storage| Self {
            storage,
            range: self.range,
        })?;
        data.clear();
        charge.shrink_by(charge.bytes().saturating_sub(data.capacity()));
        Ok(BudgetVec { data, charge })
    }
    /// Refills a uniquely owned allocation in place: `fill` gets its first `len` bytes
    /// and returns how many it wrote (at most `len`), which become this view. The bytes
    /// hold earlier contents, or zero where nothing was written yet; capacity and charge
    /// are unchanged. `None`, without calling `fill`, when another handle shares the
    /// allocation or its capacity is below `len`. A failed fill leaves an empty view.
    pub(crate) fn try_refill<E>(
        &mut self,
        len: usize,
        fill: impl FnOnce(&mut [u8]) -> std::result::Result<usize, E>,
    ) -> Option<std::result::Result<usize, E>> {
        if len > self.storage.data.capacity() {
            return None;
        }
        let storage = Arc::get_mut(&mut self.storage)?;
        if storage.data.len() < len {
            // Within the capacity: no allocation, and the charge already covers it.
            storage.data.resize(len, 0);
        }
        let written = fill(&mut storage.data[..len]).map(|written| written.min(len));
        self.range = 0..*written.as_ref().unwrap_or(&0);
        Some(written)
    }
}

/// Exclusive access to a charged byte allocation, written in place across
/// steps. No other handle exists while it does; [`finish`](Self::finish)
/// publishes the bytes.
#[derive(Debug)]
pub struct BytesWriter(Arc<Storage>);

impl BytesWriter {
    /// Capacity of the allocation in bytes.
    pub fn capacity(&self) -> usize {
        self.0.data.capacity()
    }

    /// Whether the allocation is charged to `budget`.
    pub fn belongs_to(&self, budget: &Budget) -> bool {
        self.0.charge.budget.same_pool(budget)
    }

    /// Writes `len` bytes at `offset` through `fill`, which sees the bytes there
    /// now: earlier contents, or zero past the earlier end. An allocation ending
    /// before `offset + len` grows first; the growth is charged, old and new
    /// buffers together, before it is reserved, and a refused charge or
    /// allocation changes nothing.
    pub fn try_write_at<T, E: From<Error>>(
        &mut self,
        offset: usize,
        len: usize,
        fill: impl FnOnce(&mut [u8]) -> std::result::Result<T, E>,
    ) -> std::result::Result<T, E> {
        // Never refused: a writer is made only from a uniquely owned allocation, and no
        // `Weak` to one exists.
        let storage = Arc::get_mut(&mut self.0).ok_or(Error::Invalid("byte writer shared"))?;
        let end = offset.checked_add(len).ok_or(Error::Overflow)?;
        if end > storage.data.capacity() {
            let held = storage.charge.bytes();
            let during = storage
                .data
                .capacity()
                .checked_add(end)
                .and_then(|bytes| bytes.checked_add(STORAGE_BYTES))
                .ok_or(Error::Overflow)?;
            storage.charge.grow_to(during)?;
            if storage
                .data
                .try_reserve_exact(end - storage.data.len())
                .is_err()
            {
                storage.charge.shrink_by(storage.charge.bytes() - held);
                return Err(Error::Allocation.into());
            }
            // The old buffer is gone: keep the charge of the one now held.
            let after = storage.data.capacity() + STORAGE_BYTES;
            storage.charge.resize_to(after)?;
        }
        if end > storage.data.len() {
            storage.data.resize(end, 0);
        }
        fill(&mut storage.data[offset..end])
    }

    /// The allocation's bytes as a shared span: its earlier contents with
    /// everything written since.
    pub fn finish(self) -> Bytes {
        Bytes {
            range: 0..self.0.data.len(),
            storage: self.0,
        }
    }
}

/// A caller's `Vec<u8>` lent as input, and the only way to get it back.
///
/// The vector is adopted without a copy and charged like any [`Bytes`]. Only
/// this handle can return it ([`try_into_vec`](Self::try_into_vec)); the `Bytes`
/// a parser produces from the input cannot be turned into one:
///
/// ```compile_fail
/// use triergon_core::{Budget, Bytes, OwnedInputBytes};
/// let pool = Budget::new(4096).unwrap();
/// let produced = Bytes::copy_from_slice(&pool, b"packet").unwrap();
/// let input = OwnedInputBytes::from(produced);
/// ```
///
/// ```compile_fail
/// use triergon_core::{Budget, Bytes};
/// let pool = Budget::new(4096).unwrap();
/// let produced = Bytes::copy_from_slice(&pool, b"packet").unwrap();
/// let vector = produced.try_into_vec();
/// ```
#[repr(transparent)]
#[derive(Debug)]
pub struct OwnedInputBytes {
    bytes: Bytes,
}
impl OwnedInputBytes {
    /// Adopts `input`, as [`Bytes::try_from_vec`] does.
    pub fn try_from_vec(
        budget: &Budget,
        input: Vec<u8>,
    ) -> std::result::Result<Self, Refused<Vec<u8>>> {
        Bytes::try_from_vec(budget, input).map(|bytes| Self { bytes })
    }
    /// The input as shared bytes, to clone or slice into windows.
    pub fn as_bytes(&self) -> &Bytes {
        &self.bytes
    }
    /// The vector as it was adopted, its charge returned to the pool. Fails,
    /// returning this handle unchanged, while any `Bytes` made from it lives.
    pub fn try_into_vec(self) -> std::result::Result<Vec<u8>, Self> {
        let Bytes { storage, range } = self.bytes;
        match Arc::try_unwrap(storage) {
            Ok(Storage { data, charge }) => {
                drop(charge);
                Ok(data)
            }
            Err(storage) => Err(Self {
                bytes: Bytes { storage, range },
            }),
        }
    }
}
impl AsRef<[u8]> for OwnedInputBytes {
    fn as_ref(&self) -> &[u8] {
        self.bytes.as_ref()
    }
}

impl AsRef<[u8]> for Bytes {
    fn as_ref(&self) -> &[u8] {
        &self.storage.data[self.range.clone()]
    }
}
impl std::ops::Deref for Bytes {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        self.as_ref()
    }
}

/// A value an operation could not take, handed back unchanged with the
/// reason: the element of [`BudgetVec::try_push`], the buffer of
/// [`BudgetVec::freeze`], the vector of [`Bytes::try_from_vec`]. `?` keeps the
/// reason and drops the value.
#[derive(Debug)]
pub struct Refused<T> {
    /// Why the value was refused.
    pub error: Error,
    /// The value, unchanged.
    pub value: T,
}

impl<T> From<Refused<T>> for Error {
    fn from(refused: Refused<T>) -> Self {
        refused.error
    }
}

/// A vector whose capacity is charged to a [`Budget`].
///
/// It reads and writes as a slice. Every operation that may allocate is
/// `try_`: the new capacity is charged before it is allocated, old and new
/// buffer together while both exist, and a refused charge or allocation
/// returns the error with the vector as it was.
#[derive(Debug)]
pub struct BudgetVec<T> {
    data: Vec<T>,
    charge: Reservation,
}

impl<T> BudgetVec<T> {
    /// An empty vector on `budget`; nothing is charged until it grows.
    pub fn new(budget: &Budget) -> Self {
        Self {
            data: Vec::new(),
            charge: Reservation::empty(budget),
        }
    }
    /// `len` copies of `value`, charged before they are allocated. A refused
    /// charge or allocation is an error, never an abort.
    pub fn try_filled(budget: &Budget, value: T, len: usize) -> Result<Self>
    where
        T: Clone,
    {
        let mut filled = Self::new(budget);
        filled.try_resize(len, value)?;
        Ok(filled)
    }
    /// A copy with its own charge on the same pool.
    pub fn try_clone(&self) -> Result<Self>
    where
        T: Clone,
    {
        let mut copy = Self::new(self.budget());
        copy.grow_to(self.len())?;
        copy.data.extend_from_slice(&self.data);
        Ok(copy)
    }
    /// Elements in the vector.
    pub fn len(&self) -> usize {
        self.data.len()
    }
    /// Whether the vector holds no elements.
    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }
    /// The pool this vector's capacity is charged to.
    pub fn budget(&self) -> &Budget {
        &self.charge.budget
    }
    /// Elements the allocation holds without growing.
    pub fn capacity(&self) -> usize {
        self.data.capacity()
    }
    /// Whether this allocation is of a size comparable to an item of `len`
    /// elements, to hold a reclaimed allocation for: at most twice that, the
    /// slack amortised doubling already leaves a growing vector. A larger one
    /// would keep memory the item does not need.
    pub fn fits_reuse_for(&self, len: usize) -> bool {
        self.capacity() <= len.saturating_mul(2)
    }
    /// The elements.
    pub fn as_slice(&self) -> &[T] {
        &self.data
    }
    /// The elements, mutably.
    pub fn as_mut_slice(&mut self) -> &mut [T] {
        &mut self.data
    }
    /// Drops every element; the allocation and its charge are kept.
    pub fn clear(&mut self) {
        self.data.clear();
    }
    /// Drops the elements from `len` on; the allocation and its charge are kept.
    pub fn truncate(&mut self, len: usize) {
        self.data.truncate(len);
    }
    /// Removes and returns the last element.
    pub fn pop(&mut self) -> Option<T> {
        self.data.pop()
    }
    /// Room for `additional` more elements, growing to exactly that when the
    /// capacity is short.
    #[inline]
    pub fn try_reserve_exact(&mut self, additional: usize) -> Result<()> {
        let target = self.len().checked_add(additional).ok_or(Error::Overflow)?;
        self.grow_to(target)
    }
    #[inline]
    fn grow_to(&mut self, target: usize) -> Result<()> {
        if target <= self.capacity() {
            return Ok(());
        }
        self.reallocate(target, target)
    }
    /// Gives back the capacity beyond `min_capacity` elements, or beyond the
    /// length if that is more: the elements move to an allocation of that
    /// size, charged before the old one is returned. A refused charge or
    /// allocation leaves the vector as it was.
    pub fn try_shrink_to(&mut self, min_capacity: usize) -> Result<()> {
        let target = min_capacity.max(self.len());
        if target >= self.capacity() {
            return Ok(());
        }
        self.reallocate(target, target)
    }
    /// Moves the elements to an allocation of exactly `preferred` elements, or
    /// of `minimum` where the pool refuses `preferred`; both are at least the
    /// length. Only the allocation and the move depend on `T`.
    #[cold]
    #[inline(never)]
    fn reallocate(&mut self, preferred: usize, minimum: usize) -> Result<()> {
        let old = self.charge.bytes();
        let (target, size) =
            charge_replacement(&mut self.charge, preferred, minimum, size_of::<T>())?;
        let mut replacement = Vec::new();
        let capacity = replacement
            .try_reserve_exact(target)
            .ok()
            .map(|()| replacement.capacity());
        if let Err(error) = settle_replacement(&mut self.charge, size, capacity, size_of::<T>()) {
            // The replacement's charge is returned once its storage is gone.
            drop(replacement);
            self.charge.shrink_by(size);
            return Err(error);
        }
        replacement.append(&mut self.data);
        drop(std::mem::replace(&mut self.data, replacement));
        self.charge.shrink_by(old);
        Ok(())
    }
    /// Appends `value`, growing as [`try_reserve`](Self::try_reserve) does; a
    /// refusal returns the value in the error.
    #[inline]
    pub fn try_push(&mut self, value: T) -> std::result::Result<(), Refused<T>> {
        if self.len() == self.capacity()
            && let Err(error) = self.grow_for_push()
        {
            return Err(Refused { error, value });
        }
        self.data.push(value);
        Ok(())
    }

    /// Room for `additional` more elements. A short capacity grows to twice
    /// itself (at least 4) where that is more than needed, and to exactly what
    /// is needed where the pool allows no more.
    #[inline]
    pub fn try_reserve(&mut self, additional: usize) -> Result<()> {
        let needed = self.len().checked_add(additional).ok_or(Error::Overflow)?;
        if needed <= self.capacity() {
            return Ok(());
        }
        self.grow_amortized(needed)
    }

    #[cold]
    #[inline(never)]
    fn grow_for_push(&mut self) -> Result<()> {
        let needed = self.len().checked_add(1).ok_or(Error::Overflow)?;
        self.grow_amortized(needed)
    }

    /// Grows to at least `needed`, more than the capacity, geometrically where
    /// the budget allows.
    #[inline]
    fn grow_amortized(&mut self, needed: usize) -> Result<()> {
        let preferred = needed.max(self.capacity().saturating_mul(2).max(4));
        self.reallocate(preferred, needed)
    }
    /// Appends a copy of `values`, growing to exactly the new length when the
    /// capacity is short.
    #[inline]
    pub fn try_extend_from_slice(&mut self, values: &[T]) -> Result<()>
    where
        T: Copy,
    {
        if values.len() == 1 && self.len() < self.capacity() {
            self.data.push(values[0]);
            return Ok(());
        }
        self.try_reserve_exact(values.len())?;
        self.data.extend_from_slice(values);
        Ok(())
    }

    /// Appends within the reserved capacity, without allocating. Returns
    /// [`Error::Invalid`] before appending anything if there is insufficient room.
    #[inline]
    pub fn extend_reserved(&mut self, values: &[T]) -> Result<()>
    where
        T: Copy,
    {
        if values.len() > self.capacity() - self.len() {
            return Err(Error::Invalid("reserved capacity exceeded"));
        }
        self.data.extend_from_slice(values);
        Ok(())
    }
    /// Appends `make(0)` to `make(count - 1)`. Room for all of them is reserved
    /// first, so `make` does not run when that is refused.
    pub fn try_extend_with(&mut self, count: usize, make: impl FnMut(usize) -> T) -> Result<()> {
        self.try_reserve_exact(count)?;
        self.data.extend((0..count).map(make));
        Ok(())
    }
    /// Moves every element of `other` to the end of this vector, leaving
    /// `other` empty with its allocation. A refusal leaves both as they were.
    pub fn try_append(&mut self, other: &mut Self) -> Result<()> {
        self.try_reserve_exact(other.len())?;
        self.data.append(&mut other.data);
        Ok(())
    }

    /// Sets the length to `new_len`, filling new elements with `value`.
    /// Shortening keeps the allocation and its charge.
    pub fn try_resize(&mut self, new_len: usize, value: T) -> Result<()>
    where
        T: Clone,
    {
        self.grow_to(new_len)?;
        self.data.resize(new_len, value);
        Ok(())
    }
}

/// Charges a replacement allocation of `preferred` elements of `element` bytes
/// on top of the current allocation's charge, or of `minimum` elements where the
/// pool refuses `preferred` or its size overflows. The old part is returned only
/// after the old allocation drops: the same pool totals as a separate
/// reservation, without another pool handle. Returns the elements and bytes
/// charged.
#[inline(never)]
fn charge_replacement(
    charge: &mut Reservation,
    preferred: usize,
    minimum: usize,
    element: usize,
) -> Result<(usize, usize)> {
    let charge_for = |charge: &mut Reservation, target: usize| {
        let size = target.checked_mul(element).ok_or(Error::Overflow)?;
        charge.grow_by(size).map(|()| (target, size))
    };
    match charge_for(charge, preferred) {
        Err(Error::Backpressure { .. } | Error::Limit { .. } | Error::Overflow)
            if minimum != preferred =>
        {
            charge_for(charge, minimum)
        }
        charged => charged,
    }
}

/// Charges whatever capacity a replacement allocation holds beyond the `size`
/// bytes charged for it. Fails when the allocation failed (`capacity` is
/// `None`) or that charge is refused, leaving the `size` bytes charged for the
/// caller to return once the replacement is gone.
#[inline(never)]
fn settle_replacement(
    charge: &mut Reservation,
    size: usize,
    capacity: Option<usize>,
    element: usize,
) -> Result<()> {
    capacity
        .ok_or(Error::Allocation)
        .and_then(|capacity| capacity.checked_mul(element).ok_or(Error::Overflow))
        .and_then(|bytes| charge.grow_by(bytes - size))
}

impl<T> std::ops::Deref for BudgetVec<T> {
    type Target = [T];

    #[inline]
    fn deref(&self) -> &[T] {
        &self.data
    }
}

impl<T> std::ops::DerefMut for BudgetVec<T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut [T] {
        &mut self.data
    }
}

/// The owning iterator of a [`BudgetVec`]. The allocation stays charged until
/// the iterator drops or is [reclaimed](Self::reclaim), however many elements
/// were taken.
#[derive(Debug)]
pub struct BudgetVecIntoIter<T> {
    // Elements leave from the front only, so the remaining ones stay contiguous.
    items: VecDeque<T>,
    charge: Reservation,
}

impl<T> BudgetVecIntoIter<T> {
    /// The elements not yet taken, in order.
    pub fn as_slice(&self) -> &[T] {
        let (remaining, wrapped) = self.items.as_slices();
        debug_assert!(wrapped.is_empty());
        remaining
    }
    /// Reclaims the allocation: drops the elements not yet visited and returns
    /// an empty vector that keeps this capacity and is charged for exactly it,
    /// so a consumer that has used a vector up can hand it back for the next
    /// one to fill without allocating. [`Bytes::try_reclaim`] is the same
    /// operation for frozen bytes.
    pub fn reclaim(mut self) -> BudgetVec<T> {
        // Emptied first, so that the conversion moves no element.
        self.items.clear();
        BudgetVec {
            data: Vec::from(self.items),
            charge: self.charge,
        }
    }
}

impl<T> Iterator for BudgetVecIntoIter<T> {
    type Item = T;

    #[inline]
    fn next(&mut self) -> Option<T> {
        self.items.pop_front()
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.items.len(), Some(self.items.len()))
    }
}

impl<T> ExactSizeIterator for BudgetVecIntoIter<T> {}

impl<T> IntoIterator for BudgetVec<T> {
    type Item = T;
    type IntoIter = BudgetVecIntoIter<T>;

    fn into_iter(self) -> Self::IntoIter {
        BudgetVecIntoIter {
            items: VecDeque::from(self.data),
            charge: self.charge,
        }
    }
}

impl BudgetVec<u8> {
    /// An empty buffer of `capacity` bytes for output whose size is known
    /// before it is written. Its capacity and the shared-owner header that
    /// [`freeze`](Self::freeze) adds are charged in one claim, so filling it
    /// within that capacity and freezing it charge nothing more.
    pub fn try_with_owner_capacity(budget: &Budget, capacity: usize) -> Result<Self> {
        let mut charge =
            budget.reserve(capacity.checked_add(STORAGE_BYTES).ok_or(Error::Overflow)?)?;
        let mut data = Vec::new();
        data.try_reserve_exact(capacity)
            .map_err(|_| Error::Allocation)?;
        // An allocator may hold more than was asked for; charge all of it.
        charge.grow_to(
            data.capacity()
                .checked_add(STORAGE_BYTES)
                .ok_or(Error::Overflow)?,
        )?;
        Ok(Self { data, charge })
    }
    /// Appends `count` bytes copied from `distance` bytes before the end, byte
    /// by byte, so a `count` above `distance` repeats the last `distance` bytes
    /// (an LZ77 match). A `distance` of zero or beyond the length is
    /// [`Error::Invalid`]. The room is reserved before any byte changes.
    #[inline]
    pub fn try_extend_from_history(&mut self, distance: usize, count: usize) -> Result<()> {
        if distance == 0 || distance > self.len() {
            return Err(Error::Invalid("history distance"));
        }
        let start = self.len() - distance;
        let end = self.len().checked_add(count).ok_or(Error::Overflow)?;
        if end > self.capacity() {
            self.grow_to(end)?;
        }
        // A unary run has no changing source. Initializing the new range once
        // avoids repeatedly moving the growing prefix, with the same upfront
        // capacity charge and rejection behavior as general history copies.
        if distance == 1 {
            self.data.resize(end, self.data[start]);
            return Ok(());
        }
        while self.len() < end {
            let count = (self.len() - start).min(end - self.len());
            self.data.extend_from_within(start..start + count);
        }
        Ok(())
    }
    /// The bytes as a shared immutable span, without a copy. The header a
    /// shared allocation adds is charged here; a refusal returns the buffer
    /// in the error.
    pub fn freeze(mut self) -> std::result::Result<Bytes, Refused<Self>> {
        let result = self
            .capacity()
            .checked_add(STORAGE_BYTES)
            .ok_or(Error::Overflow)
            .and_then(|size| self.charge.grow_to(size));
        if let Err(error) = result {
            return Err(Refused { error, value: self });
        }
        let Self { data, charge } = self;
        Ok(Bytes::from_storage(data, charge))
    }
}

/// Number of bytes before the first zero byte: `bytes.len()` when there is none.
#[inline]
#[expect(
    clippy::expect_used,
    reason = "chunks_exact(8) yields eight bytes; the loop keeps its measured form"
)]
pub fn nonzero_prefix_len(bytes: &[u8]) -> usize {
    let mut words = bytes.chunks_exact(8);
    for (index, chunk) in words.by_ref().enumerate() {
        let word = u64::from_le_bytes(chunk.try_into().expect("eight-byte chunk"));
        let zeroes = word.wrapping_sub(0x0101_0101_0101_0101) & !word & 0x8080_8080_8080_8080;
        if zeroes != 0 {
            // Borrow can mark a following byte, so use the lowest marked octet.
            return index * 8 + zeroes.trailing_zeros() as usize / 8;
        }
    }
    let tail = words.remainder();
    bytes.len() - tail.len()
        + tail
            .iter()
            .position(|&byte| byte == 0)
            .unwrap_or(tail.len())
}

#[cfg(test)]
mod tests {
    use super::{BudgetVec, Bytes, BytesView, nonzero_prefix_len};
    use crate::Budget;

    #[test]
    fn a_unique_allocation_comes_back_empty_with_its_capacity_and_charge() {
        let pool = Budget::new(4096).unwrap();
        let mut vector = BudgetVec::new(&pool);
        vector.try_reserve_exact(64).unwrap();
        vector.try_extend_from_slice(&[7; 40]).unwrap();
        let storage = vector.as_slice().as_ptr();
        let used = pool.used();
        let bytes = vector.freeze().unwrap().into_slice(0..32).unwrap();
        let alias = bytes.clone();
        let bytes = bytes.try_reclaim().unwrap_err();
        assert_eq!(bytes.as_ref(), [7; 32]);
        drop(alias);
        let mut reclaimed = bytes.try_reclaim().unwrap();
        assert!(reclaimed.is_empty());
        assert_eq!(reclaimed.capacity(), 64);
        assert_eq!(pool.used(), used);
        reclaimed.try_extend_from_slice(&[1; 64]).unwrap();
        assert_eq!(reclaimed.as_slice().as_ptr(), storage);
        assert_eq!(pool.used(), used);
        drop(reclaimed);
        assert_eq!(pool.used(), Budget::control_storage_bytes());
    }

    #[test]
    fn a_partly_traversed_vector_is_reclaimed_empty_with_its_allocation_and_charge() {
        let pool = Budget::new(4096).unwrap();
        let mut vector = BudgetVec::new(&pool);
        vector.try_reserve_exact(8).unwrap();
        for value in 0..6_u32 {
            vector.try_push(value).unwrap();
        }
        let storage = vector.as_slice().as_ptr();
        let used = pool.used();
        let mut items = vector.into_iter();
        assert_eq!(items.by_ref().take(2).collect::<Vec<_>>(), [0, 1]);
        assert_eq!(items.as_slice(), [2, 3, 4, 5]);
        let mut emptied = items.reclaim();
        assert!(emptied.is_empty());
        assert_eq!(emptied.capacity(), 8);
        for value in 10..18 {
            emptied.try_push(value).unwrap();
        }
        assert_eq!(emptied.as_slice().as_ptr(), storage);
        assert_eq!(pool.used(), used);
        drop(emptied);
        assert_eq!(pool.used(), Budget::control_storage_bytes());
    }

    #[test]
    fn reserving_grows_geometrically_and_exactly_at_the_limit() {
        // Growth charges the new buffer alongside the old until the copy.
        let pool = Budget::new(Budget::control_storage_bytes() + 40).unwrap();
        let mut vec = BudgetVec::<u8>::new(&pool);
        vec.try_reserve(3).unwrap();
        assert_eq!(vec.capacity(), 4);
        vec.try_extend_from_slice(b"abcd").unwrap();
        vec.try_reserve(1).unwrap();
        assert_eq!(vec.capacity(), 8);
        vec.try_extend_from_slice(b"efgh").unwrap();
        vec.try_reserve(8).unwrap();
        assert_eq!(vec.capacity(), 16);
        vec.try_extend_from_slice(&[0; 8]).unwrap();
        // Doubling to 32 beside the 16 would need 48 of the 40: exactly 17.
        vec.try_reserve(1).unwrap();
        assert_eq!(vec.capacity(), 17);
        assert_eq!(&vec.as_slice()[..8], b"abcdefgh");
        // Beyond the pool even exactly: refused, and the vector unchanged.
        assert!(vec.try_reserve(100).is_err());
        assert_eq!((vec.len(), vec.capacity()), (16, 17));
    }

    #[test]
    fn an_owner_capacity_buffer_is_charged_once_for_its_frozen_owner() {
        let pool = Budget::new(1 << 16).unwrap();
        let mut buffer = BudgetVec::try_with_owner_capacity(&pool, 6).unwrap();
        let charged = pool.used();
        assert_eq!(
            charged,
            Budget::control_storage_bytes() + 6 + Bytes::owner_overhead_bytes()
        );
        buffer.try_extend_from_slice(b"abc").unwrap();
        buffer.try_extend_from_slice(b"def").unwrap();
        let bytes = buffer.freeze().unwrap();
        assert_eq!(pool.used(), charged);
        assert_eq!(bytes.as_ref(), b"abcdef");
        assert_eq!(
            bytes.retained_storage_bytes() + Budget::control_storage_bytes(),
            charged
        );
        // Beyond the pool, the claim is refused before anything is allocated.
        assert!(BudgetVec::try_with_owner_capacity(&pool, 1 << 16).is_err());
        drop(bytes);
        assert_eq!(pool.used(), Budget::control_storage_bytes());
    }

    #[test]
    fn shrinking_keeps_the_elements_and_returns_the_charge() {
        let pool = Budget::new(1 << 16).unwrap();
        let mut vec = BudgetVec::new(&pool);
        vec.try_reserve_exact(100).unwrap();
        for i in 0..10_u64 {
            vec.try_push(i).map_err(|e| e.error).unwrap();
        }
        let full = pool.used();
        vec.try_shrink_to(16).unwrap();
        assert_eq!(vec.capacity(), 16);
        assert_eq!(vec.as_slice(), (0..10).collect::<Vec<_>>().as_slice());
        assert_eq!(full - pool.used(), 84 * 8);
        // Never below the length, and never growing.
        vec.try_shrink_to(0).unwrap();
        assert_eq!(vec.capacity(), 10);
        vec.try_shrink_to(64).unwrap();
        assert_eq!(vec.capacity(), 10);
        drop(vec);
        assert_eq!(pool.used(), Budget::control_storage_bytes());
    }

    #[test]
    fn borrowed_ranges_do_not_clone_storage_and_owned_ranges_keep_the_full_charge() {
        fn send_sync<T: Send + Sync>() {}
        send_sync::<BytesView<'static>>();
        let pool = Budget::new(8192).unwrap();
        let bytes = Bytes::copy_from_slice(&pool, b"0123456789").unwrap();
        let charge = bytes.retained_storage_bytes();
        let nested = bytes.slice(2..9).unwrap();
        drop(bytes);
        let view = nested.view(1..5).unwrap();
        let copied = view;
        assert_eq!(copied.as_ref(), b"3456");
        assert_eq!(view.slice(1..3).unwrap().as_ref(), b"45");
        assert!(!nested.has_shared_storage());
        assert_eq!(pool.used(), Budget::control_storage_bytes() + charge);
        for (start, end) in [(5, 4), (0, 8), (usize::MAX, usize::MAX)] {
            assert!(view.slice(start..end).is_err());
        }
        let retained = view.into_bytes().unwrap();
        assert!(nested.has_shared_storage());
        drop(nested);
        assert_eq!(retained.as_ref(), b"3456");
        assert_eq!(pool.used(), Budget::control_storage_bytes() + charge);
        drop(retained);
        assert_eq!(pool.used(), Budget::control_storage_bytes());
    }

    #[test]
    fn borrowed_subranges_preserve_empty_and_nested_storage_windows() {
        let pool = Budget::new(8192).unwrap();
        for input in [b"".as_slice(), b"abcdef".as_slice()] {
            let bytes = Bytes::copy_from_slice(&pool, input).unwrap();
            let charge = pool.used();
            for outer_start in 0..=input.len() {
                for outer_end in outer_start..=input.len() {
                    let backing = bytes.slice(outer_start..outer_end).unwrap();
                    let view = backing.view(0..backing.len()).unwrap();
                    for start in 0..=view.len() {
                        for end in start..=view.len() {
                            let borrowed = view.slice(start..end).unwrap();
                            let retained = borrowed.into_bytes().unwrap();
                            assert_eq!(
                                retained.as_ref(),
                                &input[outer_start + start..outer_start + end]
                            );
                            assert_eq!(retained.as_ref().as_ptr(), borrowed.as_ref().as_ptr());
                            assert!(retained.shares_storage_with(&bytes));
                            assert_eq!(pool.used(), charge);
                        }
                    }
                }
            }
            drop(bytes);
            assert_eq!(pool.used(), Budget::control_storage_bytes());
        }
    }

    #[test]
    fn a_refill_rewrites_an_unshared_allocation_in_place() {
        let budget = Budget::new(4096).unwrap();
        let mut bytes = Bytes::copy_from_slice(&budget, b"abcdefgh").unwrap();
        let address = bytes.as_ptr();
        let charged = budget.used();
        let alias = bytes.slice(0..2).unwrap();
        let refused = bytes.try_refill(4, |_| Ok::<_, ()>(4));
        assert!(refused.is_none());
        drop(alias);
        assert!(bytes.try_refill(9, |_| Ok::<_, ()>(9)).is_none());
        let filled = bytes.try_refill(4, |buffer| {
            assert_eq!(buffer, b"abcd");
            buffer[..3].copy_from_slice(b"xyz");
            Ok::<_, ()>(3)
        });
        assert_eq!(filled, Some(Ok(3)));
        assert_eq!((bytes.as_ref(), bytes.as_ptr()), (&b"xyz"[..], address));
        assert_eq!(bytes.try_refill(8, |_| Err(())), Some(Err(())));
        assert!(bytes.is_empty());
        // A count beyond the requested length is clamped to it.
        assert_eq!(bytes.try_refill(2, |_| Ok::<_, ()>(5)), Some(Ok(2)));
        assert_eq!(bytes.as_ref(), b"xy");
        assert_eq!(budget.used(), charged);
    }

    #[test]
    fn nonzero_prefix_stops_at_the_first_zero_in_groups_and_tails() {
        for fill in [1, 0x80, 0xff] {
            for offset in 0..16 {
                for length in 0..=80 {
                    for zero in 0..=length {
                        let mut data = [fill; 97];
                        data[offset + zero] = 0;
                        let view = &data[offset..offset + length];
                        assert_eq!(nonzero_prefix_len(view), zero);
                    }
                }
            }
        }
    }
}
