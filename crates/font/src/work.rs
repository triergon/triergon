//! Work accounting for one parse or one glyph, over core's [`WorkBudget`].

use triergon_core::{Error, Result, WorkBudget};

pub(crate) const WORK_LIMIT: &str = "font work";

/// Charges `units` before the work is done; running out is `Error::Policy`.
pub(crate) fn charge(work: &mut WorkBudget, units: usize) -> Result<()> {
    work.charge(
        u64::try_from(units).map_err(|_| Error::Overflow)?,
        WORK_LIMIT,
    )
}

/// Charges `passes × count² + extra` before a pairwise scan.
pub(crate) fn charge_pairs(
    work: &mut WorkBudget,
    count: usize,
    passes: u64,
    extra: usize,
) -> Result<()> {
    let count = count as u64;
    let units = count
        .checked_mul(count)
        .and_then(|units| units.checked_mul(passes))
        .and_then(|units| units.checked_add(extra as u64))
        .ok_or(Error::Policy(WORK_LIMIT))?;
    work.charge(units, WORK_LIMIT)
}

/// Whether what failed with `error` may succeed once memory is released, so
/// that the failure is not kept for later loads.
pub(crate) const fn may_clear(error: Error) -> bool {
    matches!(error, Error::Backpressure(_) | Error::Allocation)
}

#[cfg(test)]
mod tests {
    use super::{charge, charge_pairs};
    use triergon_core::{Error, WorkBudget};

    #[test]
    fn work_beyond_the_budget_is_a_policy_error() {
        let mut work = WorkBudget::new(3);
        assert_eq!(charge(&mut work, 3), Ok(()));
        assert_eq!(charge(&mut work, 1), Err(Error::Policy("font work")));
    }
    #[test]
    fn pairwise_work_is_charged_before_a_scan() {
        let mut work = WorkBudget::new(u64::from(u32::MAX));
        assert_eq!(
            charge_pairs(&mut work, 65_536, 2, 1),
            Err(Error::Policy("font work"))
        );
        assert_eq!(work.spent(), 0);
        assert_eq!(charge_pairs(&mut work, 3, 2, 1), Ok(()));
        assert_eq!(work.spent(), 19);
    }
}
