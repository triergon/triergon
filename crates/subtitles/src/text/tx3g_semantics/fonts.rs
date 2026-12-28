//! The description's fonts by identifier.
use triergon_core::{Budget, BudgetVec, Error, Result};

#[derive(Debug)]
struct FontPage {
    entries: [u16; 256],
}
/// Font indices in pages of 256 identifiers, one for each high byte in use.
#[derive(Debug)]
pub(super) struct FontIndex {
    pages: BudgetVec<FontPage>,
    mapping: [Option<u8>; 256],
}
impl FontIndex {
    pub(super) fn new(pool: &Budget) -> Self {
        Self {
            pages: BudgetVec::new(pool),
            mapping: [None; 256],
        }
    }
    pub(super) fn get(&self, id: u16) -> Option<usize> {
        let page = usize::from(self.mapping[usize::from(id >> 8)]?);
        let value = self.pages.as_slice().get(page)?.entries[usize::from(id & 255)];
        value.checked_sub(1).map(usize::from)
    }
    /// The page of `id`'s high byte, added when there is none.
    pub(super) fn page(&mut self, id: u16) -> Result<usize> {
        let high = usize::from(id >> 8);
        if let Some(page) = self.mapping[high] {
            return Ok(usize::from(page));
        }
        let index = self.pages.len();
        let value = u8::try_from(index).map_err(|_| Error::Overflow)?;
        self.pages.try_push(FontPage { entries: [0; 256] })?;
        self.mapping[high] = Some(value);
        Ok(index)
    }
    /// Records `entry`, the font's index plus one, for `id` in `page`.
    pub(super) fn set(&mut self, page: usize, id: u16, entry: u16) {
        self.pages.as_mut_slice()[page].entries[usize::from(id & 255)] = entry;
    }
}
