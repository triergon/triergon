//! Scripts, styles and which style hints each glyph of a face, assigned from
//! the character ranges of the scripts. No style reaches a glyph through
//! OpenType features, as in FreeType built without HarfBuzz, so only the
//! characters of the face's Unicode charmap count. Translated from FreeType
//! 2.15.0 (see `docs/provenance.md`).

use super::tables::{SCRIPTS, STYLE_FALLBACK, STYLES};
use crate::cmap::Charmap;
use crate::work::charge;
use triergon_core::{Budget, BudgetVec, Result, WorkBudget};

/// The hinter of a style.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WritingSystem {
    /// No hinting: the outline is only scaled.
    Dummy,
    /// Blue zones and stems, the hinter of most scripts.
    Latin,
    /// CJK ideographs, and every glyph no script covers.
    Cjk,
    /// Indic scripts, whose glyphs this crate does not hint.
    Indic,
}

/// A script: the characters it covers, those of them that are not base
/// characters, the direction its horizontal edges are sorted in, and the
/// characters its standard stem widths are measured on.
#[derive(Debug)]
pub(crate) struct Script {
    /// Inclusive ranges of code points.
    pub(crate) ranges: &'static [(u32, u32)],
    /// Inclusive ranges of the code points blue zones do not apply to.
    pub(crate) nonbase: &'static [(u32, u32)],
    /// Whether horizontal edges are sorted downwards.
    pub(crate) top_to_bottom: bool,
    /// Space-separated clusters; the first one the face maps wins.
    pub(crate) standard: &'static str,
}

/// A style: a script hinted by a writing system.
#[derive(Debug)]
pub(crate) struct Style {
    pub(crate) writing_system: WritingSystem,
    /// The index of the script in [`SCRIPTS`].
    pub(crate) script: usize,
    /// The blue strings of a style of the latin or CJK writing system.
    pub(crate) blues: &'static [BlueString],
    /// Whether the style covers its script's characters rather than the
    /// glyphs of an OpenType feature.
    pub(crate) default_coverage: bool,
}

/// A blue string: space-separated clusters whose extrema give one blue
/// zone, and the zone's properties, as the style's writing system reads
/// them.
#[derive(Debug)]
pub(crate) struct BlueString {
    pub(crate) text: &'static str,
    pub(crate) properties: u8,
}

/// The flags a scaled blue zone carries.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct BlueFlags(u8);

impl BlueFlags {
    pub(super) const ACTIVE: Self = Self(1 << 0);
    pub(super) const TOP: Self = Self(1 << 1);
    pub(super) const SUB_TOP: Self = Self(1 << 2);
    pub(super) const NEUTRAL: Self = Self(1 << 3);
    /// The x height, which the vertical scale is fitted to.
    pub(super) const ADJUSTMENT: Self = Self(1 << 4);
    pub(super) const BOTTOM: Self = Self(1 << 5);
    pub(super) const BOTTOM_SMALL: Self = Self(1 << 6);

    pub(super) const EMPTY: Self = Self(0);

    pub(super) const fn intersects(self, flags: Self) -> bool {
        self.0 & flags.0 != 0
    }

    pub(super) const fn insert(&mut self, flags: Self) {
        self.0 |= flags.0;
    }

    pub(super) const fn remove(&mut self, flags: Self) {
        self.0 &= !flags.0;
    }

    pub(super) const fn union(self, flags: Self) -> Self {
        Self(self.0 | flags.0)
    }

    pub(super) const fn contains(self, flags: Self) -> bool {
        self.0 & flags.0 == flags.0
    }
}

/// The most blue zones one style may have.
pub(crate) const MAX_BLUES: usize = 8;
/// The most clusters one blue string may have.
pub(crate) const MAX_CLUSTERS: usize = 51;

/// A glyph's style identifier and its digit and non-base flags.
#[repr(transparent)]
#[derive(Clone, Copy, Debug)]
pub(crate) struct CoverageEntry(u16);

impl CoverageEntry {
    const STYLE_MASK: u16 = 0x1fff;
    const DIGIT: u16 = 0x8000;
    const NONBASE: u16 = 0x4000;
    const UNASSIGNED: Self = Self(Self::STYLE_MASK);

    const fn style(self) -> u16 {
        self.0 & Self::STYLE_MASK
    }

    const fn is_unassigned(self) -> bool {
        self.style() == Self::STYLE_MASK
    }

    /// The entry given `style`, with the flags it has.
    const fn with_style(self, style: u16) -> Self {
        Self(self.0 & !Self::STYLE_MASK | style)
    }

    pub(super) const fn is_digit(self) -> bool {
        self.0 & Self::DIGIT != 0
    }

    pub(super) const fn is_nonbase(self) -> bool {
        self.0 & Self::NONBASE != 0
    }
}

/// The characters of a string of space-separated clusters: each cluster's
/// character, or `None` for a cluster of several characters, which the
/// callers skip.
pub(crate) fn clusters(text: &'static str) -> impl Iterator<Item = Option<char>> {
    text.split(' ').filter(|c| !c.is_empty()).map(|cluster| {
        let mut chars = cluster.chars();
        let first = chars.next();
        chars.next().is_none().then_some(first).flatten()
    })
}

/// The reference and overshoot medians, or the median of whichever sample
/// is present. An overshoot on the wrong side collapses to their mean.
pub(super) fn blue_positions(
    reference: &mut [i64],
    overshoot: &mut [i64],
    overshoot_above: bool,
) -> Option<(i64, i64)> {
    let median = |values: &mut [i64]| {
        values.sort_unstable();
        values.get(values.len() / 2).copied()
    };
    match (median(reference), median(overshoot)) {
        (None, None) => None,
        (Some(value), None) | (None, Some(value)) => Some((value, value)),
        (Some(reference), Some(shoot)) => {
            if shoot != reference && overshoot_above != (shoot > reference) {
                let mean = crate::fixed::wrap32::wrap(shoot + reference) / 2;
                Some((mean, mean))
            } else {
                Some((reference, shoot))
            }
        }
    }
}

/// The style of each glyph of a face and its per-glyph flags.
#[derive(Debug)]
pub(crate) struct Coverage {
    entries: BudgetVec<CoverageEntry>,
}

impl Coverage {
    /// The coverage of a face of `glyph_count` glyphs through `charmap`, its
    /// Unicode charmap (`None` without one: every glyph then takes the
    /// fallback style).
    ///
    /// Styles are visited in order and each gives its script's characters
    /// to the glyphs no earlier style took; a style then marks those of its
    /// glyphs a non-base character maps to. The glyphs of the ASCII digits
    /// are marked, and every glyph left takes the fallback style, CJK.
    pub(crate) fn new(
        charmap: Option<Charmap<'_>>,
        glyph_count: u16,
        budget: &Budget,
        work: &mut WorkBudget,
    ) -> Result<Self> {
        let mut entries =
            BudgetVec::try_filled(budget, CoverageEntry::UNASSIGNED, usize::from(glyph_count))?;
        if let Some(charmap) = charmap {
            // Every mapping, in order of code.
            let mut mappings = BudgetVec::new(budget);
            for mapping in charmap.mappings() {
                let (code, glyph) = mapping?;
                mappings.try_push((code, glyph.0)).map_err(|e| e.error)?;
            }
            charge(work, mappings.len())?;
            mappings.as_mut_slice().sort_unstable();
            let mappings = mappings.as_slice();
            let within = |first: u32, last: u32| {
                let start = mappings.partition_point(|&(code, _)| code < first);
                mappings[start..]
                    .iter()
                    .take_while(move |&&(code, _)| code <= last)
            };
            for (index, style) in STYLES.iter().enumerate() {
                // Other coverages are OpenType features, found only by HarfBuzz.
                if !style.default_coverage {
                    continue;
                }
                let style_index = index as u16;
                let script = &SCRIPTS[style.script];
                for &(first, last) in script.ranges {
                    for &(_, glyph) in within(first, last) {
                        charge(work, 1)?;
                        let entry = &mut entries[usize::from(glyph)];
                        if entry.is_unassigned() {
                            *entry = entry.with_style(style_index);
                        }
                    }
                }
                for &(first, last) in script.nonbase {
                    for &(_, glyph) in within(first, last) {
                        charge(work, 1)?;
                        let entry = &mut entries[usize::from(glyph)];
                        if entry.style() == style_index {
                            entry.0 |= CoverageEntry::NONBASE;
                        }
                    }
                }
            }
            for digit in 0x30..=0x39 {
                if let Some(glyph) = charmap.glyph(digit) {
                    entries[usize::from(glyph.0)].0 |= CoverageEntry::DIGIT;
                }
            }
        }
        for entry in entries.iter_mut() {
            if entry.is_unassigned() {
                *entry = entry.with_style(STYLE_FALLBACK);
            }
        }
        Ok(Self { entries })
    }

    /// The entry of `glyph`, a glyph of the face.
    pub(crate) fn entry(&self, glyph: u16) -> CoverageEntry {
        self.entries
            .get(usize::from(glyph))
            .copied()
            .unwrap_or(CoverageEntry(STYLE_FALLBACK))
    }

    /// The style of `glyph`, an index into [`STYLES`].
    pub(crate) fn style(&self, glyph: u16) -> usize {
        usize::from(self.entry(glyph).style())
    }
}

#[cfg(test)]
mod tests {
    use super::super::tables::{SCRIPTS, STYLE_FALLBACK, STYLES};
    use super::{Coverage, CoverageEntry, MAX_BLUES, MAX_CLUSTERS, WritingSystem, clusters};
    use crate::cmap::{Charmap, Source};
    use crate::postscript::UnicodeMap;
    use triergon_core::{Budget, WorkBudget};

    #[test]
    fn clusters_of_several_characters_are_skipped() {
        let found: Vec<_> = clusters("o  O \u{915}\u{94d} 0").collect();
        assert_eq!(found, [Some('o'), Some('O'), None, Some('0')]);
    }

    #[test]
    fn the_blue_strings_fit_the_lists_they_are_measured_in() {
        assert!(STYLES.len() < usize::from(CoverageEntry::STYLE_MASK));
        for style in &STYLES {
            assert!(style.blues.len() <= MAX_BLUES);
            for blue in style.blues {
                assert!(clusters(blue.text).count() <= MAX_CLUSTERS, "{}", blue.text);
            }
        }
    }

    #[test]
    fn a_glyph_takes_the_style_and_the_flags_of_its_character() {
        let names: [Option<&[u8]>; 6] = [
            None,
            Some(b"A"),
            Some(b"one"),
            Some(b"uni0301"),
            Some(b"uni4E00"),
            None,
        ];
        let budget = Budget::new(1 << 20).unwrap();
        let map = UnicodeMap::new(names.into_iter(), &budget)
            .unwrap()
            .unwrap();
        let charmap = Charmap::new(&[], 6, Source::Names(&map), 1 << 20);
        let mut work = WorkBudget::new(1 << 20);
        let coverage = Coverage::new(Some(charmap), 6, &budget, &mut work).unwrap();
        let found = |glyph| {
            let entry = coverage.entry(glyph);
            let system = STYLES[coverage.style(glyph)].writing_system;
            (system, entry.is_digit(), entry.is_nonbase())
        };
        assert_eq!(found(1), (WritingSystem::Latin, false, false));
        assert_eq!(found(2), (WritingSystem::Latin, true, false));
        // A combining accent is no base character.
        assert_eq!(found(3), (WritingSystem::Latin, false, true));
        assert_eq!(found(4), (WritingSystem::Cjk, false, false));
        // A glyph without a character takes the fallback style.
        assert_eq!(coverage.style(5), usize::from(STYLE_FALLBACK));
    }

    #[test]
    fn the_tables_name_the_styles_the_loader_relies_on() {
        let fallback = &STYLES[usize::from(STYLE_FALLBACK)];
        assert_eq!(fallback.writing_system, WritingSystem::Cjk);
        // Its blue zones are a top and a bottom one, each string's
        // reference characters before a `|` and its overshoot ones after.
        let properties: Vec<_> = fallback.blues.iter().map(|b| b.properties).collect();
        assert_eq!(properties, [0x01, 0x00]);
        assert!(fallback.blues[0].text.starts_with("\u{4ed6} \u{4eec} "));
        assert!(fallback.blues.iter().all(|b| b.text.contains(" | ")));
        // The dummy style covers no characters.
        let dummy: Vec<_> = STYLES
            .iter()
            .filter(|s| s.writing_system == WritingSystem::Dummy)
            .collect();
        assert_eq!(dummy.len(), 1);
        assert!(SCRIPTS[dummy[0].script].ranges.is_empty());
        // The Latin default style measures its stems on "o O 0".
        let latin = STYLES
            .iter()
            .find(|s| SCRIPTS[s.script].standard == "o O 0" && s.default_coverage)
            .expect("a Latin default style");
        assert_eq!(latin.writing_system, WritingSystem::Latin);
        assert_eq!(latin.blues.len(), 6);
        assert_eq!(latin.blues[0].text, "T H E Z O C Q S");
    }
}
