//! Applying lookups: the context every subtable sees, glyph skipping and matching,
//! and the sequence machinery shared by ligatures and contextual lookups.
//! Translated from HarfBuzz 14.6.0 (see `docs/provenance.md`).

use super::data::Data;
use super::gdef::Gdef;
pub(crate) use super::layout::Stage;
use super::layout::{LayoutTable, Lookup, LookupFlags, class, coverage};
use crate::buffer::{Buffer, GlyphClass, GlyphProps, Info, LigProps, Substitution};
use crate::metrics::Scaled;
use crate::tag::Direction;
use crate::work;
use triergon_core::{Error, Result};

/// Glyphs one rule may match, as HarfBuzz bounds them.
pub(crate) const MAX_CONTEXT_LENGTH: usize = 64;
const MAX_NESTING_LEVEL: u8 = 64;

/// How the features that want a lookup have it match.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LookupSettings {
    /// Skip ZWNJ when matching context.
    pub(crate) auto_zwnj: bool,
    /// Skip ZWJ when matching input.
    pub(crate) auto_zwj: bool,
    /// Keep matches within a syllable.
    pub(crate) per_syllable: bool,
    /// Pick alternates at random.
    pub(crate) random: bool,
}

impl LookupSettings {
    /// HarfBuzz's defaults.
    pub(crate) const DEFAULT: Self = Self {
        auto_zwnj: true,
        auto_zwj: true,
        per_syllable: false,
        random: false,
    };
}

/// Everything a subtable reads or changes while it applies.
pub(crate) struct Apply<'a, 'b> {
    pub(crate) stage: Stage,
    pub(crate) table: LayoutTable<'a>,
    pub(crate) gdef: &'b Gdef<'a>,
    pub(crate) buffer: &'b mut Buffer,
    /// Positioning needs the font's scale and metrics.
    pub(crate) font: &'b Scaled<'b>,
    pub(crate) direction: Direction,
    pub(crate) lookup_mask: u32,
    pub(crate) lookup_flags: LookupFlags,
    pub(crate) settings: LookupSettings,
    nesting_left: u8,
    /// Where the glyphs of the last match are, input first.
    pub(crate) positions: [usize; MAX_CONTEXT_LENGTH],
    /// The syllable a shaper gives glyphs a substitution produces, if any.
    pub(crate) new_syllables: Option<u8>,
    /// The last base a mark-to-base lookup found, valid before `last_base_until`.
    pub(crate) last_base: Option<usize>,
    pub(crate) last_base_until: usize,
}

impl std::fmt::Debug for Apply<'_, '_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Apply")
            .field("stage", &self.stage)
            .finish_non_exhaustive()
    }
}

/// Whether a glyph may be skipped while matching.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Skip {
    No,
    /// A default ignorable: skipped unless it matches.
    Maybe,
    Yes,
}

/// What the next glyph of a sequence must be.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Values<'a> {
    /// Any glyph.
    Any,
    /// Glyph ids, one `u16` each.
    Glyphs(Data<'a>),
    /// Classes, one `u16` each, in a class definition.
    Classes(Data<'a>, Data<'a>),
    /// Offsets, one `u16` each from `base`, to coverage tables.
    Coverages(Data<'a>, Data<'a>),
}

impl Values<'_> {
    /// Whether `glyph` is what value `i` asks for; any glyph is for
    /// [`Values::Any`].
    pub(crate) fn matches_glyph(self, glyph: u32, i: usize) -> bool {
        let value = |data: Data<'_>| data.u16(2 * i);
        match self {
            Self::Any => true,
            Self::Glyphs(glyphs) => u32::from(value(glyphs)) == glyph,
            Self::Classes(values, classes) => class(classes, glyph) == value(values),
            Self::Coverages(offsets, base) => {
                coverage(base.at(usize::from(value(offsets))), glyph).is_some()
            }
        }
    }

    /// Whether `info` matches value `i`; `None` when any glyph would.
    fn matches(self, info: &Info, i: usize) -> Option<bool> {
        (!matches!(self, Self::Any)).then(|| self.matches_glyph(info.glyph, i))
    }
}

/// How one pass over the buffer matches glyphs: HarfBuzz's skipping iterator.
#[derive(Clone, Copy)]
pub(crate) struct Matcher<'a> {
    flags: LookupFlags,
    mask: u32,
    ignore_zwnj: bool,
    ignore_zwj: bool,
    ignore_hidden: bool,
    per_syllable: bool,
    syllable: u8,
    values: Values<'a>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Match,
    NotMatch,
    Skip,
}

/// Where a search for the next glyph of a sequence ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Next {
    /// At the glyph that matched.
    Match(usize),
    /// Before this index: after the glyph that did not match, or at the end.
    Stop(usize),
}

impl<'a, 'b> Apply<'a, 'b> {
    pub(crate) fn new(
        stage: Stage,
        table: LayoutTable<'a>,
        gdef: &'b Gdef<'a>,
        buffer: &'b mut Buffer,
        font: &'b Scaled<'b>,
        direction: Direction,
    ) -> Self {
        Self {
            stage,
            table,
            gdef,
            buffer,
            font,
            direction,
            lookup_mask: 1,
            lookup_flags: LookupFlags::default(),
            settings: LookupSettings::DEFAULT,
            nesting_left: MAX_NESTING_LEVEL,
            positions: [0; MAX_CONTEXT_LENGTH],
            new_syllables: None,
            last_base: None,
            last_base_until: 0,
        }
    }

    /// Sets the flags lookups apply with, dropping a mark filtering set GDEF
    /// does not have, as HarfBuzz sanitises them.
    pub(crate) fn set_lookup_flags(&mut self, flags: LookupFlags) {
        self.lookup_flags = flags.with_mark_sets(self.gdef.mark_set_count());
    }

    pub(crate) fn set_lookup_mask(&mut self, mask: u32) {
        self.lookup_mask = mask;
        self.last_base = None;
        self.last_base_until = 0;
    }

    /// Whether lookups with `flags` see `info` at all.
    pub(crate) fn check_glyph_property(&self, info: &Info, flags: LookupFlags) -> bool {
        let props = info.glyph_props;
        let class = props.class();
        if flags.ignores(class) {
            return false;
        }
        if class == GlyphClass::Mark {
            if let Some(set) = flags.mark_filtering_set() {
                return self.gdef.mark_set_covers(set, info.glyph);
            }
            let attachment = flags.mark_attachment_class();
            if attachment != 0 {
                return attachment == props.mark_attachment_class();
            }
        }
        true
    }

    /// The matcher for the glyphs a rule reads (`context` false, under the lookup
    /// mask) or the context around them (`context` true, any mask).
    pub(crate) fn matcher(&self, context: bool, values: Values<'a>) -> Matcher<'a> {
        self.matcher_with(self.lookup_flags, context, values)
    }

    /// [`Self::matcher`] with other lookup flags.
    pub(crate) fn matcher_with(
        &self,
        flags: LookupFlags,
        context: bool,
        values: Values<'a>,
    ) -> Matcher<'a> {
        let gpos = self.stage == Stage::Position;
        let syllable = self
            .buffer
            .infos()
            .get(self.buffer.idx)
            .map_or(0, |i| i.syllable);
        Matcher {
            flags,
            mask: if context { u32::MAX } else { self.lookup_mask },
            ignore_zwnj: gpos || (context && self.settings.auto_zwnj),
            ignore_zwj: context || self.settings.auto_zwj,
            ignore_hidden: gpos,
            per_syllable: !gpos && self.settings.per_syllable,
            syllable,
            values,
        }
    }

    fn may_skip(&self, m: &Matcher<'_>, info: &Info) -> Skip {
        if !self.check_glyph_property(info, m.flags) {
            return Skip::Yes;
        }
        if info.is_default_ignorable()
            && (m.ignore_zwnj || !info.is_zwnj())
            && (m.ignore_zwj || !info.is_zwj())
            && (m.ignore_hidden || !info.is_hidden())
        {
            return Skip::Maybe;
        }
        Skip::No
    }

    /// Whether `info` would be skipped outright by `m`.
    pub(crate) fn skipped(&self, m: &Matcher<'_>, info: &Info) -> bool {
        self.may_skip(m, info) == Skip::Yes
    }

    fn outcome(&self, m: &Matcher<'_>, info: &Info, value: usize) -> Outcome {
        let skip = self.may_skip(m, info);
        if skip == Skip::Yes {
            return Outcome::Skip;
        }
        let matched = if info.mask & m.mask == 0
            || (m.per_syllable && m.syllable != 0 && m.syllable != info.syllable)
        {
            Some(false)
        } else {
            m.values.matches(info, value)
        };
        match (matched, skip) {
            (Some(true), _) | (None, Skip::No) => Outcome::Match,
            (_, Skip::No) => Outcome::NotMatch,
            _ => Outcome::Skip,
        }
    }

    /// Whether `m` matches `info` outright (rather than skipping or rejecting it).
    pub(crate) fn outcome_is_match(&self, m: &Matcher<'_>, info: &Info) -> bool {
        self.outcome(m, info, 0) == Outcome::Match
    }

    /// The input glyph after `idx` that matches value `value` of `m`, if the next
    /// glyph that is not skipped does. Each glyph looked at is charged.
    pub(crate) fn next(
        &mut self,
        m: &Matcher<'_>,
        idx: usize,
        value: usize,
    ) -> Result<Option<usize>> {
        Ok(match self.next_or_stop(m, idx, value)? {
            Next::Match(i) => Some(i),
            Next::Stop(_) => None,
        })
    }

    /// [`Self::next`], or where the search stopped.
    pub(crate) fn next_or_stop(
        &mut self,
        m: &Matcher<'_>,
        idx: usize,
        value: usize,
    ) -> Result<Next> {
        let mut i = idx;
        while i + 1 < self.buffer.len() {
            i += 1;
            self.buffer.charge(1)?;
            let info = self.buffer.infos()[i];
            match self.outcome(m, &info, value) {
                Outcome::Match => return Ok(Next::Match(i)),
                Outcome::NotMatch => return Ok(Next::Stop(i + 1)),
                Outcome::Skip => {}
            }
        }
        Ok(Next::Stop(self.buffer.len()))
    }

    /// The backtrack glyph before `idx` that matches value `value` of `m`. Each
    /// glyph looked at is charged.
    pub(crate) fn prev(
        &mut self,
        m: &Matcher<'_>,
        idx: usize,
        value: usize,
    ) -> Result<Option<usize>> {
        let mut i = idx;
        while i > 0 {
            i -= 1;
            self.buffer.charge(1)?;
            let info = *self.buffer.out_info(i);
            match self.outcome(m, &info, value) {
                Outcome::Match => return Ok(Some(i)),
                Outcome::NotMatch => return Ok(None),
                Outcome::Skip => {}
            }
        }
        Ok(None)
    }

    /// Matches the rest of an input sequence after the current glyph, filling
    /// `positions`. Returns the end of the match and, for ligatures, the number of
    /// components the matched glyphs carry.
    pub(crate) fn match_input(
        &mut self,
        count: usize,
        values: Values<'a>,
    ) -> Result<Option<(usize, u8)>> {
        if count > MAX_CONTEXT_LENGTH {
            return Ok(None);
        }
        let idx = self.buffer.idx;
        self.positions[0] = idx;
        if count <= 1 {
            return Ok(Some((idx + 1, self.buffer.cur().lig_components())));
        }
        let m = self.matcher(false, values);
        let first = self.buffer.cur().lig;
        let (first_id, first_component) = (first.id(), first.component());
        let mut lig_base_skippable = None;
        let mut components = 0_u8;
        let mut at = idx;
        for i in 1..count {
            let Some(next) = self.next(&m, at, i - 1)? else {
                return Ok(None);
            };
            at = next;
            self.positions[i] = at;
            let this = self.buffer.infos()[at];
            let (this_id, this_component) = (this.lig.id(), this.lig.component());
            if first_id != 0 && first_component != 0 {
                // A mark of a ligature component may only combine with marks of the
                // same component, unless the ligature itself is skipped.
                if first_id != this_id || first_component != this_component {
                    let skippable = match lig_base_skippable {
                        Some(skippable) => skippable,
                        None => {
                            *lig_base_skippable.insert(self.ligature_base_skippable(&m, first_id)?)
                        }
                    };
                    if !skippable {
                        return Ok(None);
                    }
                }
            } else if this_id != 0 && this_component != 0 && this_id != first_id {
                // Do not ligate marks of another ligature with a different first.
                return Ok(None);
            }
            components = components.wrapping_add(this.lig_components_in_ligation());
        }
        let total = components.wrapping_add(self.buffer.cur().lig_components());
        Ok(Some((at + 1, total)))
    }

    /// Whether the ligature that the current mark belongs to would be skipped.
    fn ligature_base_skippable(&mut self, m: &Matcher<'_>, lig_id: u8) -> Result<bool> {
        let mut j = self.buffer.out_len;
        while j > 0 && self.buffer.out_info(j - 1).lig.id() == lig_id {
            self.buffer.charge(1)?;
            if self.buffer.out_info(j - 1).lig.component() == 0 {
                return Ok(self.skipped(m, self.buffer.out_info(j - 1)));
            }
            j -= 1;
        }
        Ok(false)
    }

    /// Matches `count` backtrack glyphs before the current one.
    pub(crate) fn match_backtrack(&mut self, count: usize, values: Values<'a>) -> Result<bool> {
        let m = self.matcher(true, values);
        let mut at = self.buffer.backtrack_len();
        for i in 0..count {
            let Some(p) = self.prev(&m, at, i)? else {
                return Ok(false);
            };
            at = p;
        }
        Ok(true)
    }

    /// Matches `count` lookahead glyphs from `start`.
    pub(crate) fn match_lookahead(
        &mut self,
        count: usize,
        values: Values<'a>,
        start: usize,
    ) -> Result<bool> {
        let m = self.matcher(true, values);
        let mut at = start - 1;
        for i in 0..count {
            let Some(n) = self.next(&m, at, i)? else {
                return Ok(false);
            };
            at = n;
        }
        Ok(true)
    }

    /// Records in its glyph props that `how` put `glyph` in place of the
    /// current glyph: GDEF's class of `glyph`, else `class_guess`, else the
    /// class it had.
    fn set_glyph_class(&mut self, glyph: u32, class_guess: Option<GlyphClass>, how: Substitution) {
        let class = if self.gdef.has_glyph_classes() {
            Some(self.gdef.glyph_props(glyph))
        } else {
            class_guess.map(|class| GlyphProps::new(class, 0))
        };
        let syllable = self.new_syllables;
        self.buffer.digest.add(glyph);
        let cur = self.buffer.cur_mut();
        if let Some(syllable) = syllable {
            cur.syllable = syllable;
        }
        cur.glyph_props = cur.glyph_props.substituted_by(how, class);
    }

    pub(crate) fn replace_glyph(&mut self, glyph: u32) -> Result<()> {
        self.set_glyph_class(glyph, None, Substitution::Single);
        self.buffer.replace_glyph(glyph)
    }

    pub(crate) fn replace_glyph_inplace(&mut self, glyph: u32) {
        self.set_glyph_class(glyph, None, Substitution::Single);
        self.buffer.cur_mut().glyph = glyph;
    }

    pub(crate) fn replace_glyph_with_ligature(
        &mut self,
        glyph: u32,
        class_guess: Option<GlyphClass>,
    ) -> Result<()> {
        self.set_glyph_class(glyph, class_guess, Substitution::Ligature);
        self.buffer.replace_glyph(glyph)
    }

    pub(crate) fn output_glyph_for_component(
        &mut self,
        glyph: u32,
        class_guess: Option<GlyphClass>,
    ) -> Result<()> {
        self.set_glyph_class(glyph, class_guess, Substitution::Component);
        self.buffer.output_glyph(glyph)
    }

    /// Replaces the matched glyphs by `glyph`, keeping marks between them and
    /// recording which ligature component each mark belongs to.
    pub(crate) fn ligate(
        &mut self,
        count: usize,
        match_end: usize,
        glyph: u32,
        total: u8,
    ) -> Result<()> {
        let buffer = &mut *self.buffer;
        buffer.merge_clusters(buffer.idx, match_end)?;
        let positions = self.positions;
        let infos = buffer.infos();
        let first = &infos[positions[0]];
        let rest_are_marks = positions[1..count].iter().all(|&p| infos[p].is_mark());
        let is_base_ligature = first.is_base_glyph() && rest_are_marks;
        let is_mark_ligature = first.is_mark() && rest_are_marks;
        let is_ligature = !is_base_ligature && !is_mark_ligature;
        let class_guess = is_ligature.then_some(GlyphClass::Ligature);
        let lig_id = if is_ligature {
            buffer.allocate_lig_id()
        } else {
            0
        };
        let mut last_lig_id = buffer.cur().lig.id();
        let mut last_components = buffer.cur().lig_components();
        let mut components_so_far = last_components;
        if is_ligature {
            let cur = buffer.cur_mut();
            cur.lig = LigProps::ligature(lig_id, total);
            if cur.category() == crate::unicode::GeneralCategory::NonSpacingMark {
                cur.unicode
                    .set_category(crate::unicode::GeneralCategory::OtherLetter);
            }
        }
        self.replace_glyph_with_ligature(glyph, class_guess)?;
        let component_of = |this: u8, so_far: u8, last: u8| {
            let this = if this == 0 { last } else { this };
            so_far.wrapping_sub(last).wrapping_add(this.min(last))
        };
        for &position in &positions[1..count] {
            while self.buffer.idx < position {
                if is_ligature {
                    let cur = self.buffer.cur_mut();
                    let component =
                        component_of(cur.lig.component(), components_so_far, last_components);
                    cur.lig = LigProps::mark(lig_id, component);
                }
                self.buffer.next_glyph()?;
            }
            let cur = self.buffer.cur();
            last_lig_id = cur.lig.id();
            last_components = cur.lig_components_in_ligation();
            components_so_far = components_so_far.wrapping_add(last_components);
            self.buffer.skip_glyph();
        }
        if !is_mark_ligature && last_lig_id != 0 {
            // Marks that followed the last component keep belonging to it.
            let idx = self.buffer.idx;
            let (infos, work) = self.buffer.infos_and_work();
            for info in &mut infos[idx..] {
                if info.lig.id() != last_lig_id || info.lig.component() == 0 {
                    break;
                }
                work::charge(work, 1)?;
                let component =
                    component_of(info.lig.component(), components_so_far, last_components);
                info.lig = LigProps::mark(lig_id, component);
            }
        }
        Ok(())
    }

    /// Applies nested lookups at positions of the last match (`count` glyphs ending
    /// at `match_end`), then moves past the match. Each record is charged, those
    /// for positions the match does not have too.
    pub(crate) fn apply_records(
        &mut self,
        mut count: usize,
        records: Data<'a>,
        record_count: usize,
        match_end: usize,
    ) -> Result<()> {
        let backtrack = self.buffer.backtrack_len();
        let mut end = (backtrack + match_end - self.buffer.idx) as isize;
        let delta = backtrack as isize - self.buffer.idx as isize;
        for p in &mut self.positions[..count] {
            *p = (*p as isize + delta) as usize;
        }
        for r in 0..record_count {
            self.buffer.charge(1)?;
            let index = usize::from(records.u16(4 * r));
            let lookup = records.u16(4 * r + 2);
            if index >= count {
                continue;
            }
            let orig_len = self.buffer.sequence_len();
            if self.positions[index] >= orig_len {
                continue;
            }
            self.buffer.move_to(self.positions[index])?;
            if !self.recurse(lookup)? {
                continue;
            }
            let new_len = self.buffer.sequence_len();
            let mut delta = new_len as isize - orig_len as isize;
            if delta == 0 {
                continue;
            }
            // The nested lookup changed the glyph count: shift the later positions.
            end += delta;
            let at = self.positions[index] as isize;
            if end < at {
                delta += at - end;
                end = at;
            }
            let mut next = index + 1;
            if delta > 0 {
                if delta as usize + count > MAX_CONTEXT_LENGTH {
                    break;
                }
            } else {
                delta = delta.max(next as isize - count as isize);
                next = (next as isize - delta) as usize;
            }
            let moved = count - next;
            let target = (next as isize + delta) as usize;
            self.positions.copy_within(next..next + moved, target);
            next = target;
            count = (count as isize + delta) as usize;
            for j in index + 1..next {
                self.positions[j] = self.positions[j - 1] + 1;
            }
            for p in &mut self.positions[next..count] {
                *p = (*p as isize + delta) as usize;
            }
        }
        self.buffer.move_to(end.max(0) as usize)
    }

    fn recurse(&mut self, lookup: u16) -> Result<bool> {
        if self.nesting_left == 0 {
            return Err(Error::Policy("nested lookups"));
        }
        self.nesting_left -= 1;
        let result = self.apply_nested(lookup);
        self.nesting_left += 1;
        result
    }

    /// Whether this is the outermost lookup (reverse chaining lookups only apply
    /// there).
    pub(crate) fn is_outermost(&self) -> bool {
        self.nesting_left == MAX_NESTING_LEVEL
    }

    /// Applies lookup `index` to the current glyph, as a nested lookup does, with
    /// its own flags.
    fn apply_nested(&mut self, index: u16) -> Result<bool> {
        let Some(lookup) = self.table.lookup(index) else {
            return Ok(false);
        };
        let saved = self.lookup_flags;
        // The nested lookup's matches must not overwrite the positions of the
        // rule that applies it.
        let positions = self.positions;
        self.set_lookup_flags(lookup.flags);
        let applied = self.apply_subtables(&lookup);
        self.lookup_flags = saved;
        self.positions = positions;
        applied
    }

    /// Applies the first subtable of `lookup` that applies to the current glyph.
    /// Each subtable tried or passed over is charged.
    pub(crate) fn apply_subtables(&mut self, lookup: &Lookup<'a>) -> Result<bool> {
        for subtable in lookup.subtables() {
            self.buffer.charge(1)?;
            let Some((kind, data)) = subtable else {
                continue;
            };
            let applied = match self.stage {
                Stage::Substitute => super::gsub::apply(self, kind, data)?,
                Stage::Position => super::gpos::apply(self, kind, data)?,
            };
            if applied {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shapers::testing::{TestFont, scaled, text_buffer};
    use triergon_core::Budget;

    /// The work `step` charges on `buffer` in a substitution pass at its first
    /// glyph.
    fn charged<'a>(
        buffer: &mut Buffer,
        step: impl FnOnce(&mut Apply<'a, '_>) -> Result<bool>,
    ) -> u64 {
        buffer.clear_output();
        let before = buffer.work().remaining();
        let table = LayoutTable::new(Stage::Substitute, None);
        let (gdef, font) = (Gdef::default(), TestFont(&[]));
        let font = scaled(&font);
        let direction = Direction::LeftToRight;
        let mut ctx = Apply::new(Stage::Substitute, table, &gdef, buffer, &font, direction);
        step(&mut ctx).unwrap();
        before - buffer.work().remaining()
    }

    #[test]
    fn the_marks_a_ligature_renumbers_are_charged() {
        let budget = Budget::new(1 << 20).unwrap();
        let mut buffer = text_buffer(&budget, &[0x41; 102]);
        // The second letter is a ligature part with a hundred marks after it.
        for info in &mut buffer.infos_mut()[1..] {
            info.lig = LigProps::mark(3, 1);
        }
        let work = charged(&mut buffer, |ctx| {
            ctx.positions[1] = 1;
            ctx.ligate(2, 2, 9, 2).map(|()| true)
        });
        // The two clusters merged and the marks.
        assert_eq!(work, 2 + 100);
        assert_eq!(buffer.infos()[101].lig.id(), 1);
    }

    #[test]
    fn nested_lookup_records_for_other_positions_are_charged() {
        let budget = Budget::new(1 << 20).unwrap();
        let mut buffer = text_buffer(&budget, &[0x41]);
        // Position 1 of a match of one glyph, a hundred times over.
        let records = [0, 1, 0, 0].repeat(100);
        let work = charged(&mut buffer, |ctx| {
            ctx.apply_records(1, Data(&records), 100, 1).map(|()| true)
        });
        // The records, and the move past the match.
        assert_eq!(work, 100 + 1);
    }

    #[test]
    fn subtables_passed_over_are_charged() {
        let budget = Budget::new(1 << 20).unwrap();
        let mut buffer = text_buffer(&budget, &[0x41]);
        // An extension lookup of a hundred subtables: the first names type 1,
        // the others, all one table, type 2.
        let (first, other) = (6 + 200, 6 + 200 + 8);
        let mut lookup = vec![0, 7, 0, 0, 0, 100, 0, first];
        lookup.extend([0, other].repeat(99));
        lookup.extend([0, 1, 0, 1, 0, 0, 0, 0]);
        lookup.extend([0, 1, 0, 2, 0, 0, 0, 0]);
        let lookup = Lookup::new(Stage::Substitute, Data(&lookup));
        let work = charged(&mut buffer, |ctx| ctx.apply_subtables(&lookup));
        assert_eq!(work, 100);
    }
}
