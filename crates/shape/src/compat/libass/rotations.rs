//! The rotation decisions of libass's glyph metrics cache for `@` fonts.

use std::cell::RefCell;
use std::hash::{BuildHasher, Hash, RandomState};
use triergon_core::{Budget, BudgetVec, Error, Result};
use triergon_font::GlyphId;

/// The first code point an `@` font draws rotated.
const VERTICAL_LOWER_BOUND: u32 = 0x2F1;

/// Whether an `@` font draws a glyph found through `code` turned by 90°, and
/// whether that lookup rotates the glyph's metrics when it is the glyph's
/// first: code points from U+02F1.
pub const fn rotates(code: u32) -> bool {
    code >= VERTICAL_LOWER_BOUND
}

/// The rotation decisions of libass's glyph metrics cache for `@` fonts:
/// whether the default-load metrics the cache keeps for a glyph of face `K`
/// are rotated, their horizontal advance replaced by the vertical one.
///
/// The first lookup that loads a glyph decides: a character lookup through a
/// code point that [`rotates`] rotates it, and any other lookup (another
/// character, or an advance or extents asked of a glyph no character lookup
/// returned, such as one a substitution made) keeps it horizontal. libass
/// keys the cache by font, face, size and glyph and never cuts it, so its
/// owner keys the faces as libass does and keeps the decisions as long as it
/// shapes. Their storage is charged to a budget before it grows; a decision
/// whose storage cannot be charged is not kept, and the shaping call that
/// made it fails with the charge's error.
#[derive(Debug)]
pub struct GlyphRotations<K> {
    buckets: BudgetVec<Option<Decision<K>>>,
    hasher: RandomState,
    len: usize,
    /// The failed charge of the current shaping call.
    refused: Option<Error>,
}

#[derive(Clone, Copy, Debug)]
struct Decision<K> {
    hash: u64,
    key: K,
    glyph: GlyphId,
    rotated: bool,
}

impl<K: Copy + Eq + Hash> GlyphRotations<K> {
    /// No decisions yet, their storage charged to `budget`.
    pub fn new(budget: &Budget) -> Self {
        Self {
            buckets: BudgetVec::new(budget),
            hasher: RandomState::new(),
            len: 0,
            refused: None,
        }
    }

    /// The decision kept for `glyph` of face `key`, else `rotate`, kept when
    /// its storage can be charged.
    fn decide(&mut self, key: K, glyph: GlyphId, rotate: bool) -> bool {
        let hash = self.hasher.hash_one((key, glyph));
        let mut at = 0;
        if !self.buckets.is_empty() {
            at = Self::position(&self.buckets, hash, |d| d.key == key && d.glyph == glyph);
            if let Some(decision) = self.buckets[at] {
                return decision.rotated;
            }
        }
        if self.refused.is_some() {
            return rotate;
        }
        let buckets = self.buckets.len();
        if self.len + (buckets / 8).max(1) >= buckets {
            if let Err(error) = self.grow() {
                self.refused = Some(error);
                return rotate;
            }
            at = Self::position(&self.buckets, hash, |_| false);
        }
        self.buckets[at] = Some(Decision {
            hash,
            key,
            glyph,
            rotated: rotate,
        });
        self.len += 1;
        rotate
    }

    fn position(
        buckets: &[Option<Decision<K>>],
        hash: u64,
        matches: impl Fn(&Decision<K>) -> bool,
    ) -> usize {
        let mask = buckets.len() - 1;
        let mut at = hash as usize & mask;
        while let Some(decision) = &buckets[at] {
            if decision.hash == hash && matches(decision) {
                break;
            }
            at = (at + 1) & mask;
        }
        at
    }

    #[cold]
    #[inline(never)]
    fn grow(&mut self) -> Result<()> {
        let count = self
            .buckets
            .len()
            .checked_mul(2)
            .ok_or(Error::Overflow)?
            .max(4);
        let mut buckets = BudgetVec::try_filled(self.buckets.budget(), None, count)?;
        for &decision in self.buckets.iter().flatten() {
            let at = Self::position(&buckets, decision.hash, |_| false);
            buckets[at] = Some(decision);
        }
        self.buckets = buckets;
        Ok(())
    }

    #[cfg(test)]
    fn kept(&self, key: K, glyph: GlyphId) -> Option<bool> {
        self.buckets
            .iter()
            .flatten()
            .find(|d| (d.key, d.glyph) == (key, glyph))
            .map(|d| d.rotated)
    }
}

/// The decisions of one face at one size, which [`SizedMetrics::rotating`]
/// reads and records.
///
/// [`SizedMetrics::rotating`]: super::SizedMetrics::rotating
#[derive(Debug)]
pub struct FaceRotations<'a, K> {
    rotations: &'a RefCell<GlyphRotations<K>>,
    key: K,
}

impl<'a, K> FaceRotations<'a, K> {
    /// The decisions of face `key` among `rotations`.
    pub const fn new(rotations: &'a RefCell<GlyphRotations<K>>, key: K) -> Self {
        Self { rotations, key }
    }
}

/// What the font functions ask of a face's decisions, whatever its key.
pub(crate) trait Decide {
    /// Records that a lookup loaded `glyph` (through the character `c`, or
    /// `None` for another lookup) and returns whether its cached metrics are
    /// rotated: the decision of its first lookup.
    fn decide(&self, glyph: GlyphId, c: Option<char>) -> bool;
    /// The failed charge of the shaping call, taken.
    fn take_refusal(&self) -> Option<Error>;
}

impl<K: Copy + Eq + Hash> Decide for FaceRotations<'_, K> {
    fn decide(&self, glyph: GlyphId, c: Option<char>) -> bool {
        let rotate = c.is_some_and(|c| rotates(u32::from(c)));
        self.rotations.borrow_mut().decide(self.key, glyph, rotate)
    }

    fn take_refusal(&self) -> Option<Error> {
        self.rotations.borrow_mut().refused.take()
    }
}

#[cfg(test)]
mod metrics_tests;

#[cfg(test)]
mod tests {
    use super::{Decide, FaceRotations, GlyphRotations, rotates};
    use std::cell::RefCell;
    use triergon_core::{Budget, Error};
    use triergon_font::GlyphId;

    #[test]
    fn the_first_lookup_of_a_glyph_decides_for_its_face() {
        let rotations = RefCell::new(GlyphRotations::new(&Budget::new(1 << 20).unwrap()));
        let (regular, bold) = (
            FaceRotations::new(&rotations, 1_u8),
            FaceRotations::new(&rotations, 2),
        );
        // An advance first keeps a glyph horizontal, also when a rotating
        // character finds it later.
        assert!(!regular.decide(GlyphId(5), None));
        assert!(!regular.decide(GlyphId(5), Some('\u{fe11}')));
        // Another face decides on its own.
        assert!(bold.decide(GlyphId(5), Some('\u{fe11}')));
        assert!(bold.decide(GlyphId(5), None));
        assert!(!bold.decide(GlyphId(6), Some('A')));
        assert!(!bold.decide(GlyphId(6), Some('\u{3001}')));
        let kept = rotations.borrow();
        assert_eq!(
            [(1, 5), (2, 5), (2, 6), (1, 6)].map(|(k, g)| kept.kept(k, GlyphId(g))),
            [Some(false), Some(true), Some(false), None]
        );
        assert_eq!(kept.len, 3);
        assert!(!rotates(0x2f0) && rotates(0x2f1));
    }

    #[test]
    fn a_decision_whose_storage_cannot_be_charged_is_refused() {
        let budget = Budget::new(Budget::control_storage_bytes()).unwrap();
        let rotations = RefCell::new(GlyphRotations::new(&budget));
        let face = FaceRotations::new(&rotations, 0_u32);
        // The first lookup's answer stands, but nothing is kept and the call
        // is refused once.
        assert!(face.decide(GlyphId(1), Some('\u{3042}')));
        assert!(!face.decide(GlyphId(1), None));
        assert!(rotations.borrow().buckets.is_empty());
        assert!(matches!(face.take_refusal(), Some(Error::Limit { .. })));
        assert_eq!(face.take_refusal(), None);
    }

    #[test]
    fn refused_rotation_growth_keeps_only_the_old_buckets_charged() {
        let bucket = size_of::<(u64, u32, GlyphId, bool)>();
        let control = Budget::control_storage_bytes();
        let budget = Budget::new(control + 12 * bucket).unwrap();
        let mut rotations = GlyphRotations::new(&budget);
        for id in 0..3 {
            assert!(rotations.decide(1_u32, GlyphId(id), true));
        }
        assert_eq!(budget.used() - control, 4 * bucket);
        let blocker = budget.reserve(1).unwrap();
        assert!(rotations.decide(1, GlyphId(3), true));
        assert!(rotations.refused.take().is_some());
        assert_eq!(budget.used() - control, 4 * bucket + 1);
        drop(blocker);
        assert!(!rotations.decide(1, GlyphId(3), false));
        assert!(rotations.decide(1, GlyphId(2), false));
        assert_eq!(budget.used() - control, 8 * bucket);
    }
}
