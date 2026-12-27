//! The CFF2 variation store, read at the default instance.
//! Translated from FreeType 2.15.0 (see `docs/provenance.md`).

use crate::fixed::mul_fix;
use crate::fixed::wrap32::mul_div;
use crate::read::Reader;
use crate::work::charge;
use triergon_core::{Budget, BudgetVec, Error, Result, WorkBudget};

/// The region scalars of a CFF2 face's variation store, at its default
/// instance.
#[derive(Debug)]
pub(super) struct VariationStore {
    /// The scalars of each item variation data's regions, one after another.
    scalars: BudgetVec<RegionScalar>,
    /// The first scalar and the count of each `vsindex`.
    data: BudgetVec<(u32, u32)>,
    /// The axis count of the store's regions, and of the face's `fvar`.
    axes: u16,
    face_axes: u16,
}

impl VariationStore {
    pub(super) fn new(budget: &Budget, face_axes: u16) -> Self {
        Self {
            scalars: BudgetVec::new(budget),
            data: BudgetVec::new(budget),
            axes: 0,
            face_axes,
        }
    }

    /// Reads the store at `offset`, which a 16-bit length precedes.
    pub(super) fn read(
        &mut self,
        table: &[u8],
        offset: usize,
        work: &mut WorkBudget,
    ) -> Result<()> {
        let start = offset.checked_add(2).ok_or(Error::Overflow)?;
        let mut r = Reader::at(table, start)?;
        if r.u16()? != 1 {
            return Err(Error::Invalid("ItemVariationStore format"));
        }
        let regions = usize::try_from(r.u32()?).map_err(|_| Error::Overflow)?;
        let count = r.u16()?;
        charge(work, usize::from(count))?;
        let mut list = Reader::at(table, start.checked_add(regions).ok_or(Error::Overflow)?)?;
        self.axes = list.u16()?;
        let axes = usize::from(self.axes);
        let region_count = list.u16()?;
        let records = list.offset();
        self.data.try_reserve_exact(usize::from(count))?;
        for _ in 0..count {
            let data_offset = usize::try_from(r.u32()?).map_err(|_| Error::Overflow)?;
            let mut item = Reader::at(
                table,
                start.checked_add(data_offset).ok_or(Error::Overflow)?,
            )?;
            item.skip(4)?; // itemCount, wordDeltaCount
            let indices = item.u16()?;
            // Every region index costs work, also when there are no axes.
            charge(work, usize::from(indices) * axes.max(1))?;
            let first = u32::try_from(self.scalars.len()).map_err(|_| Error::Overflow)?;
            self.scalars.try_reserve_exact(usize::from(indices))?;
            for _ in 0..indices {
                let region = item.u16()?;
                if region >= region_count {
                    return Err(Error::Invalid("variation region index"));
                }
                let at = usize::from(region)
                    .checked_mul(axes * 6)
                    .and_then(|n| n.checked_add(records))
                    .ok_or(Error::Overflow)?;
                let axis = &mut Reader::at(table, at)?;
                let scalar = region_scalar(self.face_axes, self.axes, axis)?;
                self.scalars.try_push(scalar).map_err(|e| e.error)?;
            }
            self.data
                .try_push((first, u32::from(indices)))
                .map_err(|e| e.error)?;
        }
        Ok(())
    }

    /// Whether blends apply scalars that may differ from zero.
    pub(super) fn varies(&self) -> bool {
        self.face_axes != 0 && !self.data.is_empty()
    }

    /// The region scalars a `blend` applies under `vsindex`. The variation
    /// store must have as many axes as `fvar`, as FreeType requires to build
    /// its blend vector.
    pub(super) fn blend_scalars(&self, vsindex: usize) -> Result<&[RegionScalar]> {
        if self.face_axes != 0 && self.face_axes != self.axes {
            return Err(Error::Invalid(
                "CFF2 variation store and fvar axis counts differ",
            ));
        }
        self.scalars(vsindex)
    }

    /// The region scalars of `vsindex`.
    pub(super) fn scalars(&self, vsindex: usize) -> Result<&[RegionScalar]> {
        let &(first, len) = self
            .data
            .as_slice()
            .get(vsindex)
            .ok_or(Error::Invalid("CFF2 vsindex outside the variation store"))?;
        let (first, len) = (first as usize, len as usize);
        Ok(&self.scalars.as_slice()[first..first + len])
    }

    /// A store of one region that weighs one, without `fvar`.
    #[cfg(test)]
    pub(super) fn of_one_region(budget: &Budget) -> Result<Self> {
        let mut store = Self::new(budget, 0);
        store
            .scalars
            .try_push(RegionScalar(0x10000))
            .map_err(|e| e.error)?;
        store.data.try_push((0, 1)).map_err(|e| e.error)?;
        Ok(store)
    }
}

/// A CFF2 variation region's weight in signed 16.16.
#[repr(transparent)]
#[derive(Clone, Copy, Debug)]
pub(super) struct RegionScalar(pub(super) i32);

impl RegionScalar {
    pub(super) const ZERO: Self = Self(0);

    pub(super) fn apply(self, delta: i64) -> i64 {
        mul_fix(delta, i64::from(self.0))
    }
}

/// The scalar of the region whose `axes` axes `axis` reads, at the default
/// instance: zero without `fvar`; else, at a coordinate of zero on every
/// axis, one, scaled down by each axis that peaks away from zero with a
/// range around it, and zero when such an axis's range excludes zero.
fn region_scalar(fvar_axes: u16, axes: u16, axis: &mut Reader<'_>) -> Result<RegionScalar> {
    if fvar_axes == 0 {
        return Ok(RegionScalar::ZERO);
    }
    let mut scalar: i64 = 0x10000;
    for _ in 0..axes {
        // F2Dot14 coordinates, used as they are: only their ratios matter.
        let [start, peak, end] = [axis.i16()?, axis.i16()?, axis.i16()?].map(i64::from);
        if peak == 0 {
            continue;
        }
        if start >= 0 || end <= 0 {
            return Ok(RegionScalar::ZERO);
        }
        scalar = if peak > 0 {
            mul_div(scalar, -start, peak - start)
        } else {
            mul_div(scalar, end, end - peak)
        };
    }
    Ok(RegionScalar(scalar as i32))
}

#[cfg(test)]
mod tests {
    use super::region_scalar;
    use crate::read::Reader;

    #[test]
    fn region_scalars_follow_freetypes_blend_vector_at_the_origin() {
        let scalar = |fvar: u16, axes: &[[i16; 3]]| {
            let bytes: Vec<u8> = axes
                .iter()
                .flatten()
                .flat_map(|v| v.to_be_bytes())
                .collect();
            region_scalar(fvar, axes.len() as u16, &mut Reader::new(&bytes))
                .unwrap()
                .0
        };
        let half = 1 << 13;
        // Without fvar, FreeType has no design vector: every region weighs 0.
        assert_eq!(scalar(0, &[[0, 0, 0]]), 0);
        // An axis peaking at zero, or not peaking, keeps the region whole.
        assert_eq!(scalar(1, &[[-half, 0, half]]), 0x10000);
        // A range that excludes zero excludes the region, ordered or not.
        assert_eq!(scalar(1, &[[0, half, 2 * half]]), 0);
        assert_eq!(scalar(1, &[[half, -half, 2 * half]]), 0);
        // A range around zero with a peak away from it scales the region:
        // from -0.5 to the peak at 0.5, zero is halfway; past a negative
        // peak at -0.5 towards 1, two thirds of the way back.
        assert_eq!(scalar(1, &[[-half, half, 2 * half]]), 0x8000);
        assert_eq!(scalar(1, &[[-2 * half, -half, 2 * half]]), 43691);
        // Axes multiply; a disordered range around zero still scales.
        assert_eq!(
            scalar(2, &[[-half, half, 2 * half], [-half, 2 * half, half]]),
            10923
        );
    }
}
