//! Resumable heapsort of identifiers, for finding duplicates.
use crate::step::check;
use crate::{Error, Result};
use std::sync::atomic::AtomicBool;
use triergon_core::WorkBudget;

#[derive(Debug, Clone, Copy)]
enum HeapPhase {
    Build,
    Sift {
        root: usize,
        end: usize,
        building: bool,
    },
    Extract,
    Done,
}
/// Sorts a slice in place, ascending. Each work unit covers at most one heap move and
/// two comparisons.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Heap {
    build: usize,
    end: usize,
    phase: HeapPhase,
}
impl Heap {
    pub(crate) fn new(len: usize) -> Self {
        Self {
            build: len / 2,
            end: len,
            phase: HeapPhase::Build,
        }
    }
    pub(crate) fn step(
        &mut self,
        values: &mut [u64],
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<bool> {
        // The phase stays local while the sort runs and is stored on every return.
        let mut phase = self.phase;
        let result = self.run(&mut phase, values, work, cancel);
        self.phase = phase;
        result
    }
    fn run(
        &mut self,
        phase: &mut HeapPhase,
        values: &mut [u64],
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<bool> {
        loop {
            check(cancel)?;
            match *phase {
                HeapPhase::Build => {
                    if self.build == 0 {
                        *phase = HeapPhase::Extract;
                        continue;
                    }
                    if !work.try_charge(1) {
                        return Ok(false);
                    }
                    self.build -= 1;
                    *phase = HeapPhase::Sift {
                        root: self.build,
                        end: values.len(),
                        building: true,
                    };
                }
                HeapPhase::Sift {
                    root,
                    end,
                    building,
                } => {
                    let left = root
                        .checked_mul(2)
                        .and_then(|n| n.checked_add(1))
                        .ok_or(Error::Overflow)?;
                    if left >= end {
                        *phase = if building {
                            HeapPhase::Build
                        } else {
                            HeapPhase::Extract
                        };
                        continue;
                    }
                    if !work.try_charge(1) {
                        return Ok(false);
                    }
                    let child = if left + 1 < end && values[left + 1] > values[left] {
                        left + 1
                    } else {
                        left
                    };
                    if values[child] > values[root] {
                        values.swap(root, child);
                        *phase = HeapPhase::Sift {
                            root: child,
                            end,
                            building,
                        };
                    } else {
                        *phase = if building {
                            HeapPhase::Build
                        } else {
                            HeapPhase::Extract
                        };
                    }
                }
                HeapPhase::Extract => {
                    if self.end <= 1 {
                        *phase = HeapPhase::Done;
                        continue;
                    }
                    if !work.try_charge(1) {
                        return Ok(false);
                    }
                    self.end -= 1;
                    values.swap(0, self.end);
                    *phase = HeapPhase::Sift {
                        root: 0,
                        end: self.end,
                        building: false,
                    };
                }
                HeapPhase::Done => return Ok(true),
            }
        }
    }
}
