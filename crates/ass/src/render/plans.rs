//! Shaping plans, kept by face, direction, script, language and features.
//! Translated from libass 0.17.5 (see `docs/provenance.md`).

use std::hash::{BuildHasher, RandomState};

use triergon_core::{Budget, BudgetVec, Error, Result};
use triergon_shape::{Direction, Feature, Plan, Script as WritingScript, Tag};

use super::table::{Index, SlotId};

/// What a plan is built for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct PlanKey {
    pub(super) face: u32,
    pub(super) direction: Direction,
    pub(super) script: WritingScript,
    pub(super) language: [u8; 4],
    pub(super) features: Features,
}

/// The features libass sets.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct Features {
    /// `vert` and `vkna`, for `@` fonts.
    pub(super) vertical: bool,
    /// `kern`, by the `Kerning` header.
    pub(super) kerning: bool,
    /// `liga` and `clig`, without letter spacing.
    pub(super) ligatures: bool,
}

impl Features {
    pub(super) fn plan(self) -> [Feature; 5] {
        let feature = |tag: &[u8; 4], on: bool| Feature {
            tag: Tag::new(tag),
            value: u32::from(on),
        };
        [
            feature(b"vert", self.vertical),
            feature(b"vkna", self.vertical),
            feature(b"kern", self.kerning),
            feature(b"liga", self.ligatures),
            feature(b"clig", self.ligatures),
        ]
    }
}

/// Plans kept at most; more are built again when needed.
const MAX_PLANS: usize = 256;

#[derive(Debug)]
pub(super) struct Plans {
    entries: BudgetVec<(PlanKey, Plan)>,
    index: Index,
    hasher: RandomState,
}

impl Plans {
    pub(super) fn new(budget: &Budget) -> Self {
        Self {
            entries: BudgetVec::new(budget),
            index: Index::new(budget),
            hasher: RandomState::new(),
        }
    }

    pub(super) fn get_or_build(
        &mut self,
        key: PlanKey,
        build: impl FnOnce() -> Result<Plan>,
    ) -> Result<&Plan> {
        let hash = self.hasher.hash_one(key);
        if let Some(&id) = self.index.get(hash, |id| self.entries[id.index()].0 == key) {
            return Ok(&self.entries[id.index()].1);
        }
        if self.entries.len() == MAX_PLANS {
            self.entries.clear();
            self.index.clear();
        }
        let plan = build()?;
        let vacancy = self.index.reserve()?;
        let id = SlotId::new(self.entries.len()).ok_or(Error::Overflow)?;
        self.entries.try_push((key, plan)).map_err(|e| e.error)?;
        self.index.insert(vacancy, hash, id);
        Ok(&self.entries[id.index()].1)
    }
}

#[cfg(test)]
mod tests {
    use triergon_core::Budget;
    use triergon_font::{Font, Limits};
    use triergon_shape::{Direction, Face, Language, Plan, Script as WritingScript};

    use super::super::font_fixture;
    use super::{Features, MAX_PLANS, PlanKey, Plans};

    #[test]
    fn clearing_plans_keeps_the_entry_capacity_charged() {
        let budget = Budget::new(16 << 20).unwrap();
        let (font_budget, data) = font_fixture::bytes(&font_fixture::font(
            b"\0\x01\0\0",
            &font_fixture::truetype_tables(400, 0x40, "Plan Test", "Regular"),
        ));
        let font = Font::new(data, 0, &font_budget, Limits::default()).unwrap();
        let face = Face::new(&font);
        let mut plans = Plans::new(&budget);
        let mut key = PlanKey {
            face: 0,
            direction: Direction::LeftToRight,
            script: WritingScript::of('A'),
            language: *b"ENG ",
            features: Features {
                vertical: false,
                kerning: true,
                ligatures: true,
            },
        };
        for i in 0..=MAX_PLANS {
            key.face = i as u32;
            plans
                .get_or_build(key, || {
                    Plan::new(
                        &face,
                        key.direction,
                        key.script,
                        &Language::new(key.language),
                        &key.features.plan(),
                        &budget,
                    )
                })
                .unwrap();
        }
        assert_eq!(plans.entries.len(), 1);
        let entry_bytes = plans.entries.capacity() * size_of::<(PlanKey, Plan)>();
        let used = budget.used() - Budget::control_storage_bytes();
        assert!(
            used >= entry_bytes,
            "{used} bytes charged for {entry_bytes} bytes of entries"
        );
    }
}
