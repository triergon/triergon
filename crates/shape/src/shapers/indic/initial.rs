//! The reordering before the basic forms: the base consonant, the visual order
//! around it, and the masks of the forms each glyph may take.
//! Translated from HarfBuzz 14.6.0 (see `docs/provenance.md`).

use super::super::syllabic::{
    self, indic_category as category, indic_position as position,
    indic_set_position as set_position,
};
use super::{IndicPlan, RephMode, is_consonant, is_joiner, is_one_of};
use crate::buffer::{Buffer, Info};
use crate::unicode::{IndicCategory as Cat, IndicPosition as Pos};
use std::ops::Range;
use triergon_core::{Result, WorkBudget};

/// Puts a syllable in its visual order before the basic forms apply, and gives
/// its glyphs the masks of the forms they may take. Vowel, standalone and
/// broken syllables (with their dotted circle) take a base as consonant
/// syllables do.
pub(super) fn initial_reordering(
    indic: &IndicPlan<'_, '_>,
    buffer: &mut Buffer,
    range: Range<usize>,
) -> Result<()> {
    let Range { start, end } = range;
    // Kannada Ra, halant, ZWJ acts as Ra, ZWJ, halant.
    if indic.is(b"Knda") && start + 3 <= end {
        let infos = buffer.infos();
        if is_one_of(&infos[start], &[Cat::Ra])
            && is_one_of(&infos[start + 1], &[Cat::H])
            && is_one_of(&infos[start + 2], &[Cat::Zwj])
        {
            buffer.merge_clusters(start + 1, start + 3)?;
            buffer.infos_mut().swap(start + 1, start + 2);
        }
    }
    let (infos, work) = buffer.infos_and_work();
    let (mut base, has_reph) = find_base(indic, infos, start, end, work)?;

    let infos = buffer.infos_mut();
    for info in &mut infos[start..base] {
        set_position(info, position(info).min(Pos::PreC));
    }
    if base < end {
        set_position(&mut infos[base], Pos::BaseC);
    }
    if has_reph {
        set_position(&mut infos[start], Pos::RaToBecomeReph);
    }
    if indic.old_spec {
        move_first_post_base_halant(indic, &mut infos[base.min(end)..end]);
    }
    attach_marks(&mut infos[start..end]);
    // Post-base consonants own what comes before them since the last consonant
    // or matra.
    let mut last = base;
    for i in base + 1..end {
        if is_consonant(&infos[i]) {
            let owner = position(&infos[i]);
            for info in &mut infos[last + 1..i] {
                if position(info) < Pos::Smvd {
                    set_position(info, owner);
                }
            }
            last = i;
        } else if matches!(category(&infos[i]), Cat::M | Cat::MPst) {
            last = i;
        }
    }

    base = sort_syllable(indic, buffer, start, end)?;
    let (infos, work) = buffer.infos_and_work();
    set_masks(indic, infos, start..end, base, work)
}

/// The base consonant of a syllable and whether it starts with a reph.
///
/// From the end, the base is the first consonant without a below-base or
/// post-base form (post-base forms only follow below-base ones), or the first
/// consonant. A Ra and halant at the start (with ZWJ for explicit reph) that
/// the font forms reph from is not a candidate, unless it is all there is.
fn find_base(
    indic: &IndicPlan<'_, '_>,
    infos: &[Info],
    start: usize,
    end: usize,
    work: &mut WorkBudget,
) -> Result<(usize, bool)> {
    let mut base = end;
    let mut has_reph = false;
    let mut limit = start;
    let mode = indic.config.reph_mode;
    let rphf = indic.masks.rphf;
    if rphf != 0
        && start + 3 <= end
        && ((mode == RephMode::Implicit && !is_joiner(&infos[start + 2]))
            || (mode == RephMode::Explicit && category(&infos[start + 2]) == Cat::Zwj))
    {
        let glyphs = [
            infos[start].glyph,
            infos[start + 1].glyph,
            if mode == RephMode::Explicit {
                infos[start + 2].glyph
            } else {
                0
            },
        ];
        if indic.would_substitute(indic.rphf, &glyphs[..2], work)?
            || (mode == RephMode::Explicit && indic.would_substitute(indic.rphf, &glyphs, work)?)
        {
            limit += 2;
            while limit < end && is_joiner(&infos[limit]) {
                limit += 1;
            }
            base = start;
            has_reph = true;
        }
    } else if mode == RephMode::Logical && category(&infos[start]) == Cat::Repha {
        limit += 1;
        while limit < end && is_joiner(&infos[limit]) {
            limit += 1;
        }
        base = start;
        has_reph = true;
    }

    let mut i = end;
    let mut seen_below = false;
    loop {
        i -= 1;
        let info = &infos[i];
        if is_consonant(info) {
            let position = position(info);
            if position != Pos::BelowC && (position != Pos::PostC || seen_below) {
                base = i;
                break;
            }
            seen_below |= position == Pos::BelowC;
            base = i;
        } else if start < i && category(info) == Cat::Zwj && category(&infos[i - 1]) == Cat::H {
            // A ZWJ after a halant asks for a half form and ends the search.
            break;
        }
        if i <= limit {
            break;
        }
    }
    // Reph needs another consonant.
    if has_reph && base == start && limit - base <= 2 {
        has_reph = false;
    }
    Ok((base, has_reph))
}

/// With the old specification, the first halant after the base moves after
/// the last consonant (Kannada keeps it before a halant already there).
fn move_first_post_base_halant(indic: &IndicPlan<'_, '_>, after_base: &mut [Info]) {
    let disallow_double_halants = indic.is(b"Knda");
    let Some(i) = after_base
        .iter()
        .skip(1)
        .position(|info| category(info) == Cat::H)
        .map(|i| i + 1)
    else {
        return;
    };
    let mut j = after_base.len() - 1;
    while j > i {
        let info = &after_base[j];
        if is_consonant(info) || (disallow_double_halants && category(info) == Cat::H) {
            break;
        }
        j -= 1;
    }
    if category(&after_base[j]) != Cat::H && j > i {
        after_base[i..=j].rotate_left(1);
    }
}

/// Joiners, nuktas, register shifters, medial consonants and halants move
/// with the character before them; a halant after a left matra stays.
fn attach_marks(syllable: &mut [Info]) {
    let mut last = Pos::Start;
    for i in 0..syllable.len() {
        let cat = category(&syllable[i]);
        if matches!(
            cat,
            Cat::Zwj | Cat::Zwnj | Cat::N | Cat::RS | Cat::CM | Cat::H
        ) {
            set_position(&mut syllable[i], last);
            if cat == Cat::H
                && last == Pos::PreM
                && let Some(before) = syllable[..i]
                    .iter()
                    .rev()
                    .map(position)
                    .find(|&p| p != Pos::PreM)
            {
                set_position(&mut syllable[i], before);
            }
        } else if position(&syllable[i]) != Pos::Smvd {
            if cat == Cat::MPst && i > 0 && category(&syllable[i - 1]) == Cat::SM {
                let after = position(&syllable[i]);
                set_position(&mut syllable[i - 1], after);
            }
            last = position(&syllable[i]);
        }
    }
}

/// Sorts the syllable by position, keeping left matras in their order, and
/// merges the clusters of what moved after the base; returns the new base.
fn sort_syllable(
    indic: &IndicPlan<'_, '_>,
    buffer: &mut Buffer,
    start: usize,
    end: usize,
) -> Result<usize> {
    let infos = buffer.infos_mut();
    const VISITED: u8 = u8::MAX;
    // The syllable walk caps this range at 64 glyphs. Reuse its bytes as
    // original positions for stable ordering and for following sort cycles.
    let syllable = infos[start].syllable;
    for (place, info) in infos[start..end].iter_mut().enumerate() {
        info.syllable = place as u8;
    }
    infos[start..end].sort_unstable_by_key(|info| (position(info), info.syllable));

    let mut base = end;
    let mut left_matras: Option<(usize, usize)> = None;
    for (i, info) in infos.iter().enumerate().take(end).skip(start) {
        match position(info) {
            Pos::BaseC => {
                base = i;
                break;
            }
            Pos::PreM => {
                left_matras = Some((left_matras.map_or(i, |(first, _)| first), i));
            }
            _ => {}
        }
    }
    if let Some((first, last)) = left_matras.filter(|(first, last)| first < last) {
        syllabic::restore_prebase_order(buffer, first, last, |cat| {
            matches!(cat, Cat::M | Cat::MPst)
        });
    }

    if indic.old_spec {
        buffer.merge_clusters(base, end)?;
    } else {
        // Merge each cycle of the sort permutation that ends after the base.
        for i in base..end {
            if buffer.infos()[i].syllable == VISITED {
                continue;
            }
            let (mut min, mut max) = (i, i);
            let mut j = start + usize::from(buffer.infos()[i].syllable);
            while j != i && (start..end).contains(&j) {
                min = min.min(j);
                max = max.max(j);
                let infos = buffer.infos_mut();
                let next = start + usize::from(infos[j].syllable);
                infos[j].syllable = VISITED;
                j = next;
            }
            buffer.merge_clusters(base.max(min), max + 1)?;
        }
    }
    for info in &mut buffer.infos_mut()[start..end] {
        info.syllable = syllable;
    }
    Ok(base)
}

/// Gives the glyphs of a sorted syllable the masks of the forms they may take.
fn set_masks(
    indic: &IndicPlan<'_, '_>,
    infos: &mut [Info],
    Range { start, end }: Range<usize>,
    base: usize,
    work: &mut WorkBudget,
) -> Result<()> {
    for info in infos[start..end]
        .iter_mut()
        .take_while(|info| position(info) == Pos::RaToBecomeReph)
    {
        info.mask |= indic.masks.rphf;
    }
    let mut pre_base = indic.masks.half;
    if !indic.old_spec && indic.config.below_forms_before_base {
        pre_base |= indic.masks.blwf;
    }
    for info in &mut infos[start..base] {
        info.mask |= pre_base;
    }
    let post_base = indic.masks.blwf | indic.masks.abvf | indic.masks.pstf;
    for info in infos.iter_mut().take(end).skip(base + 1) {
        info.mask |= post_base;
    }

    if indic.old_spec && indic.is(b"Deva") {
        // The old specification forms eyelash Ra below half forms too, unless
        // a ZWJ asks for it explicitly.
        let blwf = indic.masks.blwf;
        for i in start..base.saturating_sub(1) {
            if category(&infos[i]) == Cat::Ra
                && category(&infos[i + 1]) == Cat::H
                && (i + 2 == base || category(&infos[i + 2]) != Cat::Zwj)
            {
                infos[i].mask |= blwf;
                infos[i + 1].mask |= blwf;
            }
        }
    }

    let pref = indic.masks.pref;
    if pref != 0 && base + 2 < end {
        // A halant and Ra after the base that form a pre-base form.
        for i in base + 1..end - 1 {
            let pair = [infos[i].glyph, infos[i + 1].glyph];
            if indic.would_substitute(indic.pref, &pair, work)? {
                infos[i].mask |= pref;
                infos[i + 1].mask |= pref;
                break;
            }
        }
    }

    // A ZWNJ prevents half forms back to the consonant before it.
    let half = indic.masks.half;
    for i in start + 1..end {
        if is_one_of(&infos[i], &[Cat::Zwnj]) {
            for info in infos[start..i].iter_mut().rev() {
                info.mask &= !half;
                if is_consonant(info) {
                    break;
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buffer::ShaperProps;
    use crate::shapers::testing::shaped_letters;
    use triergon_core::Budget;

    #[test]
    fn marks_take_the_position_of_what_they_follow() {
        let budget = Budget::new(1 << 16).unwrap();
        let props = [
            ShaperProps::Indic(Cat::C, Pos::BaseC),
            ShaperProps::Indic(Cat::N, Pos::Start),
            ShaperProps::Indic(Cat::M, Pos::PreM),
            ShaperProps::Indic(Cat::H, Pos::Start),
        ];
        let mut buffer = shaped_letters(&budget, props.into_iter());
        attach_marks(buffer.infos_mut());
        // The halant after a left matra stays with what is before the matra.
        let positions: Vec<Pos> = buffer.infos().iter().map(position).collect();
        assert_eq!(positions, [Pos::BaseC, Pos::BaseC, Pos::PreM, Pos::BaseC]);
    }
}
