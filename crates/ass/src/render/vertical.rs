//! Identifiers of the vertical (`@`) font descriptions a renderer has shaped with.
//! Translated from libass 0.17.5 (see `docs/provenance.md`).

use triergon_core::{Budget, BudgetVec, Error, Result, WorkBudget};

use crate::charge;

/// Vertical font identifiers remain stable while their descriptions are sorted.
#[derive(Debug)]
pub(super) struct VerticalFonts {
    fonts: BudgetVec<VerticalFont>,
    names: BudgetVec<u8>,
}

#[derive(Clone, Copy, Debug)]
struct Name {
    start: usize,
    len: usize,
}

#[derive(Clone, Copy, Debug)]
struct VerticalFont {
    /// Where its family lies in `names`.
    name: Name,
    weight: u32,
    slant: u32,
    id: u32,
}

impl VerticalFonts {
    pub(super) fn new(budget: &Budget) -> Self {
        Self {
            fonts: BudgetVec::new(budget),
            names: BudgetVec::new(budget),
        }
    }

    /// The identifier of a description, given on first use.
    pub(super) fn id(
        &mut self,
        family: &[u8],
        weight: u32,
        slant: u32,
        work: &mut WorkBudget,
    ) -> Result<u32> {
        let names = self.names.as_slice();
        let found = self.fonts.as_slice().binary_search_by(|f| {
            let Name { start, len } = f.name;
            (&names[start..start + len], f.weight, f.slant).cmp(&(family, weight, slant))
        });
        let at = match found {
            Ok(i) => return Ok(self.fonts.as_slice()[i].id),
            Err(at) => at,
        };
        charge(work, self.fonts.len() - at)?;
        let id = u32::try_from(self.fonts.len()).map_err(|_| Error::Overflow)?;
        let name = Name {
            start: self.names.len(),
            len: family.len(),
        };
        self.names.try_reserve(family.len())?;
        let font = VerticalFont {
            name,
            weight,
            slant,
            id,
        };
        self.fonts.try_push(font).map_err(|e| e.error)?;
        // The reserved name bytes can be filled once the description fits.
        self.names.try_extend_from_slice(family)?;
        self.fonts.as_mut_slice()[at..].rotate_right(1);
        Ok(id)
    }
}

#[cfg(test)]
mod tests {
    use triergon_core::{Budget, Error, WorkBudget};

    use super::VerticalFonts;

    #[test]
    fn vertical_font_insertion_charges_each_shifted_description() {
        let budget = Budget::new(1 << 20).unwrap();
        let mut fonts = VerticalFonts::new(&budget);
        let mut work = WorkBudget::new(0);
        assert_eq!(fonts.id(b"Z", 400, 0, &mut work), Ok(0));
        assert_eq!(
            fonts.id(b"A", 400, 0, &mut work),
            Err(Error::Policy("ass work"))
        );
        assert_eq!(fonts.names.as_slice(), b"Z");
        assert_eq!(fonts.id(b"Z", 400, 0, &mut work), Ok(0));
        let mut work = WorkBudget::new(1);
        assert_eq!(fonts.id(b"A", 400, 0, &mut work), Ok(1));
        assert_eq!(work.spent(), 1);
    }

    #[test]
    fn a_refused_font_description_leaves_no_name() {
        let family = b"face";
        let budget = Budget::new(Budget::control_storage_bytes() + family.len()).unwrap();
        let mut fonts = VerticalFonts::new(&budget);
        assert!(fonts.id(family, 400, 0, &mut WorkBudget::new(0)).is_err());
        assert!(fonts.names.capacity() >= family.len());
        assert!(fonts.names.is_empty());
        assert!(fonts.fonts.is_empty());
    }
}
