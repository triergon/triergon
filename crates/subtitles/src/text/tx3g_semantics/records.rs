//! The records of a sample, checked and committed one by one.
use super::super::{Cue, Encoding, unicode::Resolved};
use super::{
    CharacterSpan, DerivedValue, FontIndex, GlobalEffects, Hyperlink, KaraokeEvent, KaraokeHeader,
    RecordSource, SampleValue, SemanticFont, Semantics, SpanEffect, StyleSpan, ValidationContext,
    ValueOrigin,
    parse::{Field, Item},
};
use std::ops::Range;
use triergon_core::{Budget, BudgetVec, Error, Result, Time};

#[derive(Debug)]
pub(super) struct Found {
    pub(super) semantics: Semantics,
    /// Records committed, against [`super::SemanticLimits::max_records`].
    records: usize,
    /// Where the next karaoke entry starts: the end of the one before it.
    next_tick: u32,
}

impl Found {
    pub(super) fn new(cue: Cue, context: ValidationContext, pool: &Budget) -> Self {
        Self {
            semantics: Semantics {
                source: cue,
                description: None,
                fonts: BudgetVec::new(pool),
                styles: BudgetVec::new(pool),
                highlights: BudgetVec::new(pool),
                hyperlinks: BudgetVec::new(pool),
                blink: BudgetVec::new(pool),
                karaoke_header: None,
                karaoke: BudgetVec::new(pool),
                possible_karaoke_end: None,
                globals: GlobalEffects::default(),
                runs: BudgetVec::new(pool),
                characters: 0,
                font_index: FontIndex::new(pool),
                context,
            },
            records: 0,
            next_tick: 0,
        }
    }

    /// The text's characters in the payload, the UTF-16 byte-order mark left
    /// out, and their encoding.
    pub(super) fn text(&self) -> Result<(Range<usize>, Resolved)> {
        let cue = &self.semantics.source;
        let mut range = cue.text_range.clone();
        let encoding = if cue.effective_encoding == Encoding::Utf16Be {
            range.start = range.start.checked_add(2).ok_or(Error::Overflow)?;
            Resolved::UTF16_BE
        } else {
            Resolved::UTF8
        };
        Ok((range, encoding))
    }

    /// The declared characters checked against the text; with `sentinel` they
    /// may end one past it.
    fn span(&self, declared: &Range<u16>, sentinel: bool) -> Result<CharacterSpan> {
        let characters = self.semantics.characters;
        let start = usize::from(declared.start);
        let raw_end = usize::from(declared.end);
        let special = sentinel && raw_end == characters.checked_add(1).ok_or(Error::Overflow)?;
        if start > raw_end || start > characters || (raw_end > characters && !special) {
            return Err(Error::Invalid("tx3g character range"));
        }
        Ok(CharacterSpan {
            declared_start: declared.start,
            declared_end: declared.end,
            characters: start..if special { characters } else { raw_end },
            end_of_text_sentinel: special,
        })
    }

    fn relative(&self, ticks: u32) -> Result<Option<Time>> {
        self.semantics
            .context
            .explicit_track_timescale
            .map(|scale| Time::new(i128::from(ticks), u128::from(scale)))
            .transpose()
    }

    fn checked_time(&self, ticks: u32) -> Result<Option<Time>> {
        let relative = self.relative(ticks)?;
        if let (Some(relative), Some(duration)) = (relative, self.semantics.source.duration)
            && relative > duration
        {
            return Err(Error::Invalid("tx3g modifier time exceeds sample duration"));
        }
        Ok(relative)
    }

    pub(super) fn reference_font(&self, id: u16) -> Result<Option<usize>> {
        let index = self.semantics.font_index.get(id);
        if self.semantics.description.is_some() && index.is_none() {
            return Err(Error::Invalid(
                "tx3g font reference absent from description",
            ));
        }
        Ok(index)
    }

    /// Checks one record against the text, the clock and the records before it
    /// and keeps it. A refused allocation leaves everything as it was.
    pub(super) fn commit(&mut self, item: &Item, max_records: usize) -> Result<()> {
        if self.records >= max_records {
            return Err(Error::Policy("tx3g modifier record count"));
        }
        let source = item.source.clone();
        match &item.field {
            Field::Style(record) => {
                let style = StyleSpan {
                    source,
                    span: self.span(&(record.start..record.end), false)?,
                    style: (*record).into(),
                };
                self.reference_font(record.font_id)?;
                append(&mut self.semantics.styles, style, |x| &x.span)?;
            }
            Field::Highlight(characters) => {
                let span = self.span(characters, true)?;
                let effect = SpanEffect { source, span };
                append(&mut self.semantics.highlights, effect, |x| &x.span)?;
            }
            Field::Blink(characters) => {
                let span = self.span(characters, false)?;
                let effect = SpanEffect { source, span };
                append(&mut self.semantics.blink, effect, |x| &x.span)?;
            }
            Field::Hyperlink(link) => {
                let link = Hyperlink {
                    source,
                    span: self.span(&link.characters, false)?,
                    url: link.url.clone(),
                    alternate: link.alternate.clone(),
                };
                append(&mut self.semantics.hyperlinks, link, |x| &x.span)?;
            }
            &Field::KaraokeHeader {
                start_tick,
                entries,
            } => {
                if self.semantics.karaoke_header.is_some() {
                    return Err(Error::Invalid("duplicate tx3g karaoke box"));
                }
                self.checked_time(start_tick)?;
                self.semantics.karaoke_header = Some(KaraokeHeader {
                    source,
                    start_tick,
                    entries,
                });
                self.next_tick = start_tick;
            }
            Field::Karaoke {
                end_tick,
                characters,
            } => self.commit_karaoke(source, *end_tick, characters)?,
            &Field::HighlightColour(rgba) => {
                set_once(&mut self.semantics.globals.highlight_colour, rgba, source)?;
            }
            &Field::ScrollDelay(ticks) => {
                self.checked_time(ticks)?;
                set_once(&mut self.semantics.globals.scroll_delay, ticks, source)?;
            }
            &Field::TextBox(rect) => {
                set_once(&mut self.semantics.globals.text_box, rect, source)?;
            }
            &Field::Wrap(mode) => set_once(&mut self.semantics.globals.wrap, mode, source)?,
            &Field::Disparity(shift) => {
                set_once(&mut self.semantics.globals.disparity, shift, source)?;
            }
        }
        self.records += 1;
        Ok(())
    }

    fn commit_karaoke(
        &mut self,
        source: RecordSource,
        end_tick: u32,
        characters: &Range<u16>,
    ) -> Result<()> {
        let start_tick = self.next_tick;
        if end_tick < start_tick {
            return Err(Error::Invalid("unordered tx3g karaoke times"));
        }
        let span = self.span(characters, true)?;
        let end = span.characters.end;
        let event = KaraokeEvent {
            source,
            span,
            start_tick,
            end_tick,
            start_time: self.relative(start_tick)?,
            end_time: self.checked_time(end_tick)?,
        };
        append(&mut self.semantics.karaoke, event, |x| &x.span)?;
        if end_tick > start_tick {
            let possible = &mut self.semantics.possible_karaoke_end;
            *possible = (*possible).max(Some(end));
        }
        self.next_tick = end_tick;
        Ok(())
    }

    /// Enters `font` in the font table. A refused allocation leaves the font
    /// to commit again.
    pub(super) fn commit_font(&mut self, font: &SemanticFont) -> Result<()> {
        let semantics = &mut self.semantics;
        if semantics.font_index.get(font.id).is_some() {
            return Err(Error::Invalid("duplicate tx3g font identifier"));
        }
        let page = semantics.font_index.page(font.id)?;
        let entry = u16::try_from(semantics.fonts.len() + 1).map_err(|_| Error::Overflow)?;
        semantics.fonts.try_push(font.clone())?;
        semantics.font_index.set(page, font.id, entry);
        Ok(())
    }

    /// Resolves the sample-wide values once every record is in.
    pub(super) fn finish_globals(&mut self) {
        let semantics = &mut self.semantics;
        let globals = &mut semantics.globals;
        globals.resolved_text_box = resolve_global(
            globals.text_box.as_ref(),
            semantics.description.as_ref().map(|d| d.defaults.text_box),
        );
        let absent_disparity = semantics
            .context
            .description_parsed
            .then_some(DerivedValue {
                value: 0,
                origin: ValueOrigin::SpecifiedAbsentDefault,
            });
        globals.resolved_disparity =
            resolve_global(globals.disparity.as_ref(), globals.description_disparity)
                .or(absent_disparity);
    }
}

fn resolve_global<T: Copy>(
    sample: Option<&SampleValue<T>>,
    description: Option<T>,
) -> Option<DerivedValue<T>> {
    let (value, origin) = match sample {
        Some(sample) => (sample.value, ValueOrigin::Sample),
        None => (description?, ValueOrigin::Description),
    };
    Some(DerivedValue { value, origin })
}

/// Appends `record`, which must not start before the last one ends.
fn append<T>(
    records: &mut BudgetVec<T>,
    record: T,
    span: impl Fn(&T) -> &CharacterSpan,
) -> Result<()> {
    let last = records.as_slice().last();
    if last.is_some_and(|last| span(last).declared_end > span(&record).declared_start) {
        return Err(Error::Invalid("tx3g overlapping or unordered ranges"));
    }
    Ok(records.try_push(record)?)
}

/// Sets a value a sample gives at most once.
fn set_once<T>(slot: &mut Option<SampleValue<T>>, value: T, source: RecordSource) -> Result<()> {
    if slot.is_some() {
        return Err(Error::Invalid("duplicate global tx3g modifier"));
    }
    *slot = Some(SampleValue { value, source });
    Ok(())
}
