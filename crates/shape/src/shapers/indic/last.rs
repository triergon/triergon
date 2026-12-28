//! The reordering after the basic forms: left matras, reph and pre-base forms
//! go where what the font formed puts them.
//! Translated from HarfBuzz 14.6.0 (see `docs/provenance.md`).

use super::super::syllabic::{
    indic_category as category, indic_position as position, indic_set_position as set_position,
};
use super::{IndicPlan, is_consonant, is_halant, is_joiner, is_one_of, ligated_and_didnt_multiply};
use crate::buffer::{Buffer, Info, ShaperProps};
use crate::unicode::{IndicCategory as Cat, IndicPosition as Pos};
use std::ops::Range;
use triergon_core::Result;

/// After the basic forms: finds the base again, moves left matras, reph and
/// pre-base forms to their places by what the font formed, and marks a word
/// initial left matra for `init`.
pub(super) fn final_reordering(
    indic: &IndicPlan<'_, '_>,
    buffer: &mut Buffer,
    range: Range<usize>,
    virama: u32,
) -> Result<()> {
    let Range { start, end } = range;
    if virama != 0 {
        // A virama that came out of a ligature and a multiple substitution is
        // still a halant.
        for info in &mut buffer.infos_mut()[start..end] {
            if info.glyph == virama && info.ligated() && info.multiplied() {
                info.shaper = ShaperProps::Indic(Cat::H, position(info));
                info.glyph_props = info.glyph_props.without_ligation();
            }
        }
    }
    let pref = indic.masks.pref;
    let (mut base, try_pref) = final_base(indic, buffer.infos_mut(), start, end);

    if start + 1 < end && start < base {
        base = move_left_matras(indic, buffer, start, base, end)?;
    }
    let infos = buffer.infos();
    if start + 1 < end
        && position(&infos[start]) == Pos::RaToBecomeReph
        && ((category(&infos[start]) == Cat::Repha) ^ ligated_and_didnt_multiply(&infos[start]))
    {
        let target = reph_target(indic, infos, start, base, end);
        buffer.merge_clusters(start, target + 1)?;
        buffer.infos_mut()[start..=target].rotate_left(1);
        if start < base && base <= target {
            base -= 1;
        }
    }

    if try_pref && base + 1 < end {
        let infos = buffer.infos();
        if let Some(i) = (base + 1..end).find(|&i| infos[i].mask & pref != 0) {
            // Only a pre-base form the font made moves.
            if ligated_and_didnt_multiply(&infos[i]) {
                let mut target = base;
                if !indic.is(b"Mlym") && !indic.is(b"Taml") {
                    while target > start
                        && !is_one_of(&infos[target - 1], &[Cat::M, Cat::MPst, Cat::H])
                    {
                        target -= 1;
                    }
                }
                if target > start
                    && is_halant(&infos[target - 1])
                    && target < end
                    && is_joiner(&infos[target])
                {
                    target += 1;
                }
                buffer.merge_clusters(target, i + 1)?;
                buffer.infos_mut()[target..=i].rotate_right(1);
            }
        }
    }

    let infos = buffer.infos_mut();
    if position(&infos[start]) == Pos::PreM
        && (start == 0 || !infos[start - 1].category().continues_word())
    {
        // A left matra at the start of a word.
        infos[start].mask |= indic.masks.init;
    }
    Ok(())
}

/// The base of a syllable after the basic forms, and whether a pre-base form
/// may still need moving.
fn final_base(
    indic: &IndicPlan<'_, '_>,
    infos: &mut [Info],
    start: usize,
    end: usize,
) -> (usize, bool) {
    let pref = indic.masks.pref;
    let mut try_pref = pref != 0;
    let mut base = start;
    while base < end {
        if position(&infos[base]) < Pos::BaseC {
            base += 1;
            continue;
        }
        if try_pref && base + 1 < end {
            if let Some(i) = (base + 1..end).find(|&i| infos[i].mask & pref != 0) {
                let info = &infos[i];
                if !(info.substituted() && ligated_and_didnt_multiply(info)) {
                    // A pre-base candidate that formed nothing: the base is
                    // around here.
                    base = i;
                    while base < end && is_halant(&infos[base]) {
                        base += 1;
                    }
                    if base < end {
                        set_position(&mut infos[base], Pos::BaseC);
                    }
                    try_pref = false;
                }
            }
            if base == end {
                break;
            }
        }
        if indic.is(b"Mlym") {
            // Malayalam skips over below-base forms it did not form.
            let mut i = base + 1;
            while i < end {
                while i < end && is_joiner(&infos[i]) {
                    i += 1;
                }
                if i == end || !is_halant(&infos[i]) {
                    break;
                }
                i += 1;
                while i < end && is_joiner(&infos[i]) {
                    i += 1;
                }
                if i < end && is_consonant(&infos[i]) && position(&infos[i]) == Pos::BelowC {
                    base = i;
                    set_position(&mut infos[base], Pos::BaseC);
                }
                i += 1;
            }
        }
        if start < base && position(&infos[base]) > Pos::BaseC {
            base -= 1;
        }
        break;
    }
    if base == end && start < base && is_one_of(&infos[base - 1], &[Cat::Zwj]) {
        base -= 1;
    }
    if base < end {
        while start < base && is_one_of(&infos[base], &[Cat::N, Cat::H]) {
            base -= 1;
        }
    }
    (base, try_pref)
}

/// Moves pre-base matras from the start of the syllable to after the last
/// standalone halant before the base (Malayalam and Tamil, whose half forms
/// are chillus or explicit viramas, to right before the base), merging their
/// clusters up to the base; returns the base.
fn move_left_matras(
    indic: &IndicPlan<'_, '_>,
    buffer: &mut Buffer,
    start: usize,
    mut base: usize,
    end: usize,
) -> Result<usize> {
    let infos = buffer.infos();
    // Without a base, before the last glyph.
    let mut target = if base == end { base - 2 } else { base - 1 };
    if !indic.is(b"Mlym") && !indic.is(b"Taml") {
        loop {
            while target > start && !is_one_of(&infos[target], &[Cat::M, Cat::MPst, Cat::H]) {
                target -= 1;
            }
            // A halant that is not the matra's own; a ZWJ after it keeps the
            // matra searching further left.
            if is_halant(&infos[target]) && position(&infos[target]) != Pos::PreM {
                if target + 1 < end && category(&infos[target + 1]) == Cat::Zwj && target > start {
                    target -= 1;
                    continue;
                }
            } else {
                target = start;
            }
            break;
        }
    }
    if start < target && position(&infos[target]) != Pos::PreM {
        let mut i = target;
        while i > start {
            if position(&buffer.infos()[i - 1]) == Pos::PreM {
                let old = i - 1;
                if old < base && base <= target {
                    base -= 1;
                }
                buffer.infos_mut()[old..=target].rotate_left(1);
                buffer.merge_clusters(target, end.min(base + 1))?;
                target -= 1;
            }
            i -= 1;
        }
    } else if let Some(i) = (start..base).find(|&i| position(&infos[i]) == Pos::PreM) {
        buffer.merge_clusters(i, end.min(base + 1))?;
    }
    Ok(base)
}

/// Where reph goes, by the script's reph position and what formed.
fn reph_target(
    indic: &IndicPlan<'_, '_>,
    infos: &[Info],
    start: usize,
    base: usize,
    end: usize,
) -> usize {
    // After the first explicit halant between reph and the base (or the ZWJ or
    // ZWNJ after it).
    let after_explicit_halant = || {
        let halant = (start + 1..base).find(|&i| is_halant(&infos[i]))?;
        Some(if halant + 1 < base && is_joiner(&infos[halant + 1]) {
            halant + 1
        } else {
            halant
        })
    };
    let position_after = |stop: &dyn Fn(Pos) -> bool| {
        let mut target = base;
        while target + 1 < end && !stop(position(&infos[target + 1])) {
            target += 1;
        }
        (target < end).then_some(target)
    };
    let reph = indic.config.reph_position;
    let found = after_explicit_halant().or_else(|| match reph {
        Pos::AfterMain => position_after(&|p| p > Pos::AfterMain),
        Pos::AfterSub => position_after(&|p| matches!(p, Pos::PostC | Pos::AfterPost | Pos::Smvd)),
        _ => None,
    });
    found.unwrap_or_else(|| {
        // The end of the syllable, before syllable modifiers; before a final
        // halant that follows a matra, so that it can interact with it.
        let mut target = end - 1;
        while target > start && position(&infos[target]) == Pos::Smvd {
            target -= 1;
        }
        if is_halant(&infos[target]) {
            let mut i = base + 1;
            while i < target {
                if matches!(category(&infos[i]), Cat::M | Cat::MPst) {
                    target -= 1;
                }
                i += 1;
            }
        }
        target
    })
}
