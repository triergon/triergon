//! Format-local growth work state; all storage/reservations remain core BudgetVec.
//! Copy records only: committing drops the old allocation without element destructors.
use crate::step::check;
use crate::{Error, Result, step::ParseStep};
use std::sync::atomic::AtomicBool;
use triergon_core::{Budget, BudgetVec, WorkBudget};

/// Reserves `target` elements, or only the `needed` ones when `target` does not fit.
pub(crate) fn reserve_up_to<T>(
    buffer: &mut BudgetVec<T>,
    target: usize,
    needed: usize,
) -> Result<()> {
    buffer
        .try_reserve_exact(target)
        .or_else(|error| match error {
            Error::Backpressure { .. } | Error::Limit { .. } | Error::Overflow
                if target > needed =>
            {
                buffer.try_reserve_exact(needed)
            }
            error => Err(error),
        })
}

/// Copies `data` to its larger replacement in bounded units and puts that in its
/// place. `false` when the work ran out first.
pub(crate) fn finish_growth<T: Copy>(
    data: &mut BudgetVec<T>,
    growth: &mut Option<BudgetVec<T>>,
    work: &mut WorkBudget,
    cancel: &AtomicBool,
) -> Result<bool> {
    while let Some(replacement) = growth {
        check(cancel)?;
        let at = replacement.len();
        if at == data.len() {
            std::mem::swap(data, replacement);
            *growth = None;
            break;
        }
        let count = work.take((data.len() - at).min(64) as u64) as usize;
        if count == 0 {
            return Ok(false);
        }
        replacement.try_extend_from_slice(&data.as_slice()[at..at + count])?;
    }
    Ok(true)
}

#[derive(Debug)]
enum Operation<T> {
    Reserve(usize),
    Push(T),
}
#[derive(Debug)]
pub(crate) struct CopyVec<T: Copy> {
    data: BudgetVec<T>,
    operation: Option<Operation<T>>,
    // The larger allocation, holding the elements copied so far.
    growth: Option<BudgetVec<T>>,
}
impl<T: Copy> CopyVec<T> {
    pub(crate) fn new(pool: &Budget) -> Self {
        Self {
            data: BudgetVec::new(pool),
            operation: None,
            growth: None,
        }
    }
    pub(crate) fn len(&self) -> usize {
        self.data.len()
    }
    pub(crate) fn as_slice(&self) -> &[T] {
        self.data.as_slice()
    }
    pub(crate) fn cancel_pending(&mut self) {
        self.operation = None;
        self.growth = None;
    }
    /// Drops every element and the allocation (and its charge), keeping only
    /// the pool: the same state as a new arena, without another pool handle.
    // Keep arena teardown outside the cue traversal loop.
    #[inline(never)]
    pub(crate) fn reset(&mut self) {
        self.cancel_pending();
        self.data = BudgetVec::new(self.data.budget());
    }
    pub(crate) fn truncate(&mut self, len: usize) -> Result<()> {
        if len > self.data.len() {
            return Err(Error::Internal("copy arena truncate grows"));
        }
        if let Some(value) = self.data.as_slice().first().copied() {
            self.data.try_resize(len, value)?;
        }
        Ok(())
    }
    pub(crate) fn push_precharged(&mut self, value: T) -> Result<()> {
        if self.operation.is_some()
            || self.growth.is_some()
            || self.data.len() == self.data.capacity()
        {
            return Err(Error::Internal("copy arena admission missing"));
        }
        self.data.try_push(value).map_err(|e| e.error)
    }
    pub(crate) fn reserve(&mut self, additional: usize) -> Result<()> {
        if self.operation.is_some() {
            return Err(Error::Internal("copy arena operation already pending"));
        }
        self.operation = Some(Operation::Reserve(
            self.len().checked_add(additional).ok_or(Error::Overflow)?,
        ));
        Ok(())
    }
    pub(crate) fn push(&mut self, value: T) -> Result<()> {
        if self.operation.is_some() {
            return Err(Error::Internal("copy arena operation already pending"));
        }
        self.operation = Some(Operation::Push(value));
        Ok(())
    }
    /// The completed elements; the arena is left empty, on the same pool.
    pub(crate) fn take(&mut self) -> Result<BudgetVec<T>> {
        if self.operation.is_some() || self.growth.is_some() {
            return Err(Error::Internal("copy arena is incomplete"));
        }
        let empty = BudgetVec::new(self.data.budget());
        Ok(std::mem::replace(&mut self.data, empty))
    }
    pub(crate) fn step(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<ParseStep<()>> {
        loop {
            check(cancel)?;
            if !finish_growth(&mut self.data, &mut self.growth, work, cancel)? {
                return Ok(ParseStep::Yield);
            }
            let Some(operation) = &self.operation else {
                return Ok(ParseStep::Finished);
            };
            let needed = match operation {
                Operation::Reserve(needed) => *needed,
                Operation::Push(_) => self.data.len().checked_add(1).ok_or(Error::Overflow)?,
            };
            if !work.try_charge(1) {
                return Ok(ParseStep::Yield);
            }
            if needed > self.data.capacity() {
                let target = needed.max(self.data.capacity().saturating_mul(2)).max(4);
                let mut replacement = BudgetVec::new(self.data.budget());
                reserve_up_to(&mut replacement, target, needed)?;
                self.growth = Some(replacement);
                continue;
            }
            if let Some(Operation::Push(value)) = self.operation.take()
                && let Err(error) = self.data.try_push(value)
            {
                self.operation = Some(Operation::Push(error.value));
                return Err(error.error);
            }
            return Ok(ParseStep::Event(()));
        }
    }
}

impl<T: Copy> crate::storage::usage::Storage for CopyVec<T> {
    fn storage_slots(&self) -> Result<usize> {
        crate::storage::usage::slots(&[&self.data, &self.growth])
    }
    fn storage_owner(&self, index: usize) -> Result<Option<crate::storage::usage::Owner>> {
        crate::storage::usage::owner(&[&self.data, &self.growth], index)
    }
}
