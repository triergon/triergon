//! Budgeted text storage with geometric growth.

use triergon_core::{Budget, BudgetVec, Result};

/// A byte buffer charged to a budget. It keeps its capacity when cleared, so a
/// decoder reaches its steady size after a few captions.
#[derive(Debug)]
pub(crate) struct TextBuffer<const GROW_WITH_SLACK: bool = false>(BudgetVec<u8>);

impl<const GROW_WITH_SLACK: bool> TextBuffer<GROW_WITH_SLACK> {
    pub(crate) fn new(pool: &Budget) -> Self {
        Self(BudgetVec::new(pool))
    }

    pub(crate) fn put(&mut self, bytes: &[u8]) -> Result<()> {
        self.reserve(bytes.len())?;
        self.0.try_extend_from_slice(bytes)
    }

    pub(crate) fn put_reserved(&mut self, bytes: &[u8]) -> Result<()> {
        self.0.extend_reserved(bytes)
    }

    /// Makes room for `additional` more bytes: putting them then neither
    /// allocates nor fails.
    #[inline]
    pub(crate) fn reserve(&mut self, additional: usize) -> Result<()> {
        if GROW_WITH_SLACK {
            if self.0.capacity() - self.0.len() < additional {
                self.0
                    .try_reserve_exact(additional.max(self.0.capacity()).max(1024))?;
            }
        } else {
            let needed = self.0.len() + additional;
            if needed > self.0.capacity() {
                let target = needed.max(self.0.capacity() * 2).max(64);
                self.0.try_reserve_exact(target - self.0.len())?;
            }
        }
        Ok(())
    }

    pub(crate) fn clear(&mut self) {
        self.0.clear();
    }

    pub(crate) fn truncate(&mut self, len: usize) {
        self.0.truncate(len);
    }

    /// Copies the bytes in `source` to `destination` within the buffer.
    pub(crate) fn copy_within(&mut self, source: std::ops::Range<usize>, destination: usize) {
        self.0.as_mut_slice().copy_within(source, destination);
    }

    pub(crate) fn as_bytes(&self) -> &[u8] {
        self.0.as_slice()
    }

    pub(crate) fn len(&self) -> usize {
        self.0.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Drops the first `count` bytes, keeping the rest.
    pub(crate) fn drop_front(&mut self, count: usize) {
        let len = self.0.len();
        self.0.as_mut_slice().copy_within(count.min(len)..len, 0);
        self.0.truncate(len - count.min(len));
    }
}
