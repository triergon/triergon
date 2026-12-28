//! The functions and instructions a face's programs define.

use triergon_core::{Budget, BudgetVec, Result};

/// Where code lives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Program {
    /// `fpgm`.
    Font = 0,
    /// `prep`, the control value program.
    Control = 1,
    /// A glyph's instructions.
    Glyph = 2,
}

/// A run of instructions: a function or instruction definition's body.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Code {
    pub(super) program: Program,
    pub(super) start: u32,
    pub(super) end: u32,
}

/// Function definitions by number: any number may be defined, up to a
/// capacity of distinct numbers, which `maxp` sets (see `Profile::read`).
#[derive(Debug)]
pub(super) struct Functions {
    /// Numbers below the capacity, by number.
    numbered: BudgetVec<Option<Code>>,
    /// Larger numbers, in order.
    others: BudgetVec<(u32, Code)>,
    defined: usize,
    capacity: usize,
}

impl Functions {
    pub(super) fn new(budget: &Budget, capacity: usize) -> Result<Self> {
        Ok(Self {
            numbered: BudgetVec::try_filled(budget, None, capacity)?,
            others: BudgetVec::new(budget),
            defined: 0,
            capacity,
        })
    }

    pub(super) fn get(&self, number: i32) -> Option<Code> {
        let number = number as u32;
        if let Some(code) = self.numbered.as_slice().get(number as usize) {
            return *code;
        }
        let others = self.others.as_slice();
        others
            .binary_search_by_key(&number, |&(n, _)| n)
            .ok()
            .map(|i| others[i].1)
    }

    /// Defines function `number`; `None` when that would define more
    /// numbers than the capacity, else how many definitions it moved.
    pub(super) fn define(&mut self, number: i32, code: Code) -> Result<Option<usize>> {
        let number = number as u32;
        if let Some(slot) = self.numbered.as_mut_slice().get_mut(number as usize) {
            if slot.is_none() {
                if self.defined == self.capacity {
                    return Ok(None);
                }
                self.defined += 1;
            }
            *slot = Some(code);
            return Ok(Some(0));
        }
        let at = match self
            .others
            .as_slice()
            .binary_search_by_key(&number, |&(n, _)| n)
        {
            Ok(i) => {
                self.others.as_mut_slice()[i].1 = code;
                return Ok(Some(0));
            }
            Err(at) => at,
        };
        if self.defined == self.capacity {
            return Ok(None);
        }
        self.others.try_push((number, code)).map_err(|e| e.error)?;
        self.defined += 1;
        self.others.as_mut_slice()[at..].rotate_right(1);
        Ok(Some(self.others.len() - at))
    }
}

/// Instruction definitions by opcode. Observed: as many distinct opcodes may
/// be defined as `maxp` allows, a definition of an opcode already defined
/// replaces it, and a definition past the limit or of a number outside a
/// byte is an error (`idef-opcode`, `idef-opcode-none-allowed`,
/// `idef-opcode-wide`, `idef-opcode-negative`, `idef-limit-two`,
/// `idef-limit-same`).
#[derive(Debug)]
pub(super) struct Instructions {
    by_opcode: BudgetVec<Option<Code>>,
    defined: usize,
    capacity: usize,
}

impl Instructions {
    pub(super) fn new(budget: &Budget, capacity: u16) -> Result<Self> {
        Ok(Self {
            by_opcode: BudgetVec::try_filled(budget, None, 256)?,
            defined: 0,
            capacity: usize::from(capacity),
        })
    }

    pub(super) fn get(&self, op: u8) -> Option<Code> {
        self.by_opcode.as_slice()[usize::from(op)]
    }

    /// Defines `number`'s instruction; `false` for a number outside a byte
    /// or past the capacity.
    pub(super) fn define(&mut self, number: i32, code: Code) -> bool {
        let Some(slot) = u8::try_from(number)
            .ok()
            .map(|op| &mut self.by_opcode.as_mut_slice()[usize::from(op)])
        else {
            return false;
        };
        if slot.is_none() {
            if self.defined == self.capacity {
                return false;
            }
            self.defined += 1;
        }
        *slot = Some(code);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::{Code, Functions, Program};
    use triergon_core::{Budget, Error};

    #[test]
    fn a_refused_function_allocation_leaves_the_slot_available() {
        let budget = Budget::new(1 << 16).unwrap();
        let mut functions = Functions::new(&budget, 1).unwrap();
        let code = Code {
            program: Program::Control,
            start: 2,
            end: 3,
        };
        let reserved = budget.reserve(budget.available()).unwrap();
        assert!(matches!(
            functions.define(1, code),
            Err(Error::Backpressure { .. })
        ));
        drop(reserved);
        assert_eq!(functions.define(1, code).unwrap(), Some(1));
        assert_eq!(functions.get(1), Some(code));
    }
}
