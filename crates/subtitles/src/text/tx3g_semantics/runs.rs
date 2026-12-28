//! Checks of the committed records against each other, and the runs they cut
//! the text into.
use super::super::unicode::{Cursor, Poll, Resolved};
use super::{
    CharacterSpan, ResolvedRun, Semantics, StyleOrigin,
    job::{Flow, Phase},
    records::Found,
};
use std::{ops::Range, sync::atomic::AtomicBool};
use triergon_core::{Error, Result, WorkBudget};

/// The records whose ranges the scan checks against karaoke.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Checked {
    #[default]
    Highlights,
    Links,
}

#[derive(Debug, Default)]
pub(super) struct Conflicts {
    checked: Checked,
    /// The record being checked.
    at: usize,
    /// The karaoke entry it is checked against.
    event: usize,
}

pub(super) enum Scan {
    /// It checked a pair or moved on.
    Stepped,
    Done,
}

#[derive(Debug)]
pub(super) struct Runs {
    cursor: Cursor,
    /// The next run's first character.
    position: usize,
    /// The style, highlight, link and blink record the sweep is at.
    sweep: [usize; 4],
    /// Characters the cursor has read, and the source and UTF-8 offsets it
    /// has reached.
    character: usize,
    source: usize,
    utf8: usize,
    run: RunStep,
}

#[derive(Debug)]
enum RunStep {
    Prepare,
    /// Reading the run's characters to find its byte ranges.
    Text(ResolvedRun),
    /// The run, to append.
    Commit(ResolvedRun),
}

impl Conflicts {
    /// Checks the next highlight or link against the next karaoke entry: a
    /// static range that a positive-duration entry, or the continuous
    /// karaoke prefix, overlaps is an error.
    pub(super) fn step(
        &mut self,
        semantics: &mut Semantics,
        work: &mut WorkBudget,
    ) -> Result<Scan> {
        let span = match self.checked {
            Checked::Highlights => semantics.highlights().get(self.at).map(|x| &x.span),
            Checked::Links => semantics.hyperlinks().get(self.at).map(|x| &x.span),
        };
        let Some(range) = span.map(|span| span.characters.clone()) else {
            if self.checked == Checked::Links {
                return Ok(Scan::Done);
            }
            *self = Self {
                checked: Checked::Links,
                ..Self::default()
            };
            return Ok(Scan::Stepped);
        };
        work.take(1);
        if range.is_empty() {
            self.at += 1;
            return Ok(Scan::Stepped);
        }
        let continuous = semantics.globals.display.map(|x| x.continuous_karaoke);
        if continuous != Some(false) && range.start < semantics.possible_karaoke_end.unwrap_or(0) {
            if continuous == Some(true) {
                return Err(Error::Invalid(
                    "tx3g dynamic highlight conflicts with static highlight or link",
                ));
            }
            semantics.context.conditional_combinations_checked = false;
        }
        let Some(event) = semantics.karaoke.as_slice().get(self.event) else {
            self.at += 1;
            return Ok(Scan::Stepped);
        };
        // An entry with an empty time interval never highlights: it is kept,
        // and the scan passes it.
        if event.start_tick == event.end_tick {
            self.event += 1;
            return Ok(Scan::Stepped);
        }
        let other = &event.span.characters;
        if !other.is_empty() && range.start < other.end && other.start < range.end {
            return Err(Error::Invalid(
                "tx3g dynamic highlight conflicts with static highlight or link",
            ));
        }
        if other.end <= range.start || other.is_empty() {
            self.event += 1;
        } else {
            self.at += 1;
        }
        Ok(Scan::Stepped)
    }
}

impl Runs {
    pub(super) fn new(text: Range<usize>, encoding: Resolved) -> Self {
        Self {
            position: 0,
            sweep: [0; 4],
            character: 0,
            source: text.start,
            utf8: 0,
            cursor: Cursor::new(text, encoding),
            run: RunStep::Prepare,
        }
    }

    /// Cuts the next run, maps its characters to its byte ranges and appends
    /// it; once every character is in a run, the semantics are ready.
    pub(super) fn step(
        &mut self,
        found: &mut Found,
        max_runs: usize,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Flow> {
        match &mut self.run {
            RunStep::Prepare => {
                if self.position == found.semantics.characters {
                    return Ok(Flow::Next(Phase::Ready));
                }
                work.take(1);
                if let Some(run) = self.prepare(found)? {
                    self.run = RunStep::Text(run);
                }
            }
            RunStep::Text(run) => {
                if self.character == run.characters.end {
                    run.source_bytes.end = self.source;
                    run.utf8_bytes.end = self.utf8;
                    self.run = RunStep::Commit(run.clone());
                    return Ok(Flow::Stay);
                }
                let payload = found.semantics.source.input.payload.as_ref();
                match self.cursor.poll(payload, work, cancel)? {
                    Poll::Yield => return Ok(Flow::Yield),
                    Poll::End => return Err(Error::Truncated),
                    Poll::Ready(scalar) => {
                        self.character += 1;
                        self.source = scalar.end;
                        self.utf8 = scalar.decoded_end;
                    }
                }
            }
            RunStep::Commit(run) => {
                let resolved = &mut found.semantics.runs;
                if resolved.len() >= max_runs {
                    return Err(Error::Policy("tx3g resolved run count"));
                }
                resolved.try_push(run.clone())?;
                work.take(1);
                self.position = run.characters.end;
                self.run = RunStep::Prepare;
            }
        }
        Ok(Flow::Stay)
    }

    /// Cuts the next run at the first record boundary after its start; `None`
    /// when it passed a record that ends before the run instead.
    fn prepare(&mut self, found: &Found) -> Result<Option<ResolvedRun>> {
        let semantics = &found.semantics;
        let position = self.position;
        let mut end = semantics.characters;
        let [style, highlight, hyperlink, blink] = self.sweep;
        let spans: [Option<&CharacterSpan>; 4] = [
            semantics.styles().get(style).map(|x| &x.span),
            semantics.highlights().get(highlight).map(|x| &x.span),
            semantics.hyperlinks().get(hyperlink).map(|x| &x.span),
            semantics.blink().get(blink).map(|x| &x.span),
        ];
        let mut active = [None; 4];
        for ((at, slot), span) in self.sweep.iter_mut().zip(&mut active).zip(spans) {
            let Some(range) = span.map(|span| &span.characters) else {
                continue;
            };
            if range.is_empty() || range.end <= position {
                *at += 1;
                return Ok(None);
            }
            if range.start <= position {
                end = end.min(range.end);
                *slot = Some(*at);
            } else {
                end = end.min(range.start);
            }
        }
        let [style, highlight, hyperlink, blink] = active;
        let (style, style_origin) = match (style, &semantics.description) {
            (Some(index), _) => (
                Some(semantics.styles()[index].style),
                Some(StyleOrigin::Sample(index)),
            ),
            (None, Some(description)) => (
                Some(description.defaults.style.into()),
                Some(StyleOrigin::Description),
            ),
            (None, None) => (None, None),
        };
        let font_index = match style {
            Some(style) => found.reference_font(style.font_id)?,
            None => None,
        };
        Ok(Some(ResolvedRun {
            characters: position..end,
            source_bytes: self.source..self.source,
            utf8_bytes: self.utf8..self.utf8,
            style,
            style_origin,
            font_index,
            highlight,
            hyperlink,
            blink,
        }))
    }
}
