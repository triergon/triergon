use super::super::{
    Format, Input, Limits, Modifier,
    charset::{Charset, CharsetJob, CharsetStatus},
    session::Session,
    tx3g_config::{ConfigJob, ConfigLayout, ConfigStatus},
    unicode::{Cursor, Poll},
    validate_input,
};
use super::{
    DisplayIntent, SemanticFont, SemanticLimits, SemanticStatus, Semantics, ValidationContext,
    parse::{Field, Item, Reader},
    records::Found,
    runs::{Conflicts, Runs, Scan},
};
use crate::cancelled;
use std::sync::atomic::AtomicBool;
use triergon_core::{Budget, Error, Result, WorkBudget};

/// Resolves one tx3g sample and its optional sample description into
/// [`Semantics`]. It runs the tx3g extractor and the description parser itself,
/// so it takes no caller-built `Cue` or `Configuration`.
#[derive(Debug)]
pub struct SemanticJob {
    pool: Budget,
    limits: SemanticLimits,
    state: State,
}

#[derive(Debug)]
#[expect(
    clippy::large_enum_variant,
    reason = "The state is stepped in place; the resolution stays inline rather than in an allocation the pool does not charge."
)]
enum State {
    /// Reading the sample; its description, if any, is parsed after it.
    Source {
        input: Input,
        session: Session,
        description: Option<ConfigJob>,
        context: ValidationContext,
    },
    Resolving(Resolution),
    Taken,
    /// The error that ended the job; its storage is released.
    Failed(Error),
}

#[derive(Debug)]
struct Resolution {
    found: Found,
    phase: Phase,
}

#[derive(Debug)]
pub(super) enum Phase {
    Description(ConfigJob),
    Fonts(Fonts),
    Count(Cursor),
    /// Reading the description's `disp` boxes.
    DescriptionBoxes(BoxCursor),
    /// Reading the sample's modifier boxes and committing their records one
    /// by one.
    Boxes(Boxes),
    /// Checking static highlights and links against karaoke.
    Conflicts(Conflicts),
    Runs(Runs),
    Ready,
}

#[expect(
    clippy::large_enum_variant,
    reason = "The next phase is handed over once per phase, on a path no worker times."
)]
pub(super) enum Flow {
    Yield,
    Stay,
    Next(Phase),
}

/// The font names from the font at `at`.
#[derive(Debug, Default)]
pub(super) struct Fonts {
    at: usize,
    font: FontStep,
}

#[derive(Debug, Default)]
#[expect(
    clippy::large_enum_variant,
    reason = "The step is advanced in place; the conversion stays inline rather than in an allocation the pool does not charge."
)]
enum FontStep {
    #[default]
    Open,
    Convert(CharsetJob),
    /// The font, to enter in the font table.
    Commit(SemanticFont),
}

#[derive(Debug, Default)]
pub(super) struct BoxCursor {
    at: usize,
    open: Option<Reader>,
}

/// The sample's box cursor and a record read but not yet committed.
#[derive(Debug, Default)]
pub(super) struct Boxes {
    cursor: BoxCursor,
    record: Option<Item>,
}

impl SemanticJob {
    /// Starts on `input`, a tx3g sample whose `codec_private` holds the sample
    /// description in `layout`, if one is given. `track_timescale`, in ticks
    /// per second, converts modifier times to [`Time`]; `generation` must be
    /// the input's.
    ///
    /// Fails with `Error::Unsupported` for a format other than `Format::Tx3g`,
    /// `Error::Invalid` for a zero timescale or a layout without
    /// `codec_private`, and as the tx3g extractor and
    /// `ConfigJob::new_unicode_fonts` refuse the input (`Error::StaleGeneration`,
    /// `Error::ForeignPool`, `Error::Limit`). The input is left as it was.
    pub fn new(
        pool: &Budget,
        input: &Input,
        layout: Option<ConfigLayout>,
        track_timescale: Option<u32>,
        limits: SemanticLimits,
        generation: u64,
    ) -> Result<Self> {
        if input.format != Format::Tx3g {
            return Err(Error::Unsupported("tx3g semantic input format"));
        }
        if track_timescale == Some(0) {
            return Err(Error::Invalid("zero tx3g track timescale"));
        }
        validate_input(pool, limits.text, generation, input)?;
        let description = match layout {
            Some(layout) => Some(ConfigJob::new_unicode_fonts(
                pool,
                input
                    .codec_private
                    .as_ref()
                    .ok_or(Error::Invalid("tx3g description layout without source"))?,
                layout,
                limits.config,
            )?),
            None => None,
        };
        let duration_known = input.timing.duration().is_some();
        Ok(Self {
            pool: pool.clone(),
            limits,
            state: State::Source {
                input: input.clone(),
                session: Session::new(input, true),
                description,
                context: ValidationContext {
                    description_parsed: false,
                    description_bytes_absent: input.codec_private.is_none(),
                    explicit_track_timescale: track_timescale,
                    sample_duration_known: duration_known,
                    duration_bounds_checked: track_timescale.is_some() && duration_known,
                    conditional_combinations_checked: true,
                },
            },
        })
    }

    /// Advances by at most `work` units, charged per byte, character, record
    /// and run handled.
    ///
    /// A malformed sample or description fails with `Error::Invalid`,
    /// `Error::Truncated` or `Error::Unsupported`, a modifier time past the
    /// known sample duration with `Error::Invalid`, and too many records or
    /// runs with `Error::Policy`. Such an error releases the job's storage and
    /// every later call returns it; cancellation does not, and the job
    /// resumes. After [`Self::take_output`] the call fails with
    /// `Error::Invalid`.
    pub fn poll(&mut self, work: &mut WorkBudget, cancel: &AtomicBool) -> Result<SemanticStatus> {
        cancelled(cancel)?;
        if let State::Failed(error) = self.state {
            return Err(error);
        }
        match self.inner(work, cancel) {
            Err(Error::Backpressure(pressure)) => Ok(SemanticStatus::Backpressure(pressure)),
            Err(error) if error != Error::Cancelled => {
                self.state = State::Failed(error);
                Err(error)
            }
            result => result,
        }
    }

    fn inner(&mut self, work: &mut WorkBudget, cancel: &AtomicBool) -> Result<SemanticStatus> {
        loop {
            cancelled(cancel)?;
            let resolution = match &mut self.state {
                State::Resolving(Resolution {
                    phase: Phase::Ready,
                    ..
                }) => return Ok(SemanticStatus::Ready),
                State::Taken => return Err(Error::Invalid("tx3g semantics already taken")),
                State::Failed(error) => return Err(*error),
                _ if work.remaining() == 0 => return Ok(SemanticStatus::Yield),
                State::Source {
                    input,
                    session,
                    description,
                    context,
                } => {
                    let Some(cue) =
                        session.step(input, &self.pool, self.limits.text, work, cancel)?
                    else {
                        return Ok(SemanticStatus::Yield);
                    };
                    let phase = match description.take() {
                        Some(job) => Phase::Description(job),
                        None => Phase::Fonts(Fonts::default()),
                    };
                    self.state = State::Resolving(Resolution {
                        found: Found::new(cue, *context, &self.pool),
                        phase,
                    });
                    continue;
                }
                State::Resolving(resolution) => resolution,
            };
            if let Some(status) = resolution.step(&self.pool, self.limits, work, cancel)? {
                return Ok(status);
            }
        }
    }

    /// Hands over the semantics once [`Self::poll`] returned
    /// [`SemanticStatus::Ready`]; `Error::Invalid` before that and on a second
    /// call, and the job's error after a failure.
    pub fn take_output(&mut self, cancel: &AtomicBool) -> Result<Semantics> {
        cancelled(cancel)?;
        match std::mem::replace(&mut self.state, State::Taken) {
            State::Resolving(Resolution {
                found,
                phase: Phase::Ready,
            }) => Ok(found.semantics),
            state => {
                let error = match state {
                    State::Failed(error) => error,
                    _ => Error::Invalid("tx3g semantics not ready"),
                };
                self.state = state;
                Err(error)
            }
        }
    }
}

impl Resolution {
    /// One step of the phase, which takes work while any is left; the status
    /// to return, or `None` to go on.
    fn step(
        &mut self,
        pool: &Budget,
        limits: SemanticLimits,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Option<SemanticStatus>> {
        let found = &mut self.found;
        let flow = match &mut self.phase {
            Phase::Description(job) => {
                if job.poll(work, cancel)? == ConfigStatus::Yield {
                    return Ok(Some(SemanticStatus::Yield));
                }
                let description = job.take_output(cancel)?;
                let semantics = &mut found.semantics;
                semantics.globals.display =
                    Some(DisplayIntent::new(description.defaults.display_flags));
                semantics.context.description_parsed = true;
                semantics.description = Some(description);
                Flow::Next(Phase::Fonts(Fonts::default()))
            }
            Phase::Fonts(fonts) => fonts.step(found, pool, limits.text, work, cancel)?,
            Phase::Count(cursor) => {
                let payload = found.semantics.source.input.payload.as_ref();
                match cursor.poll(payload, work, cancel)? {
                    Poll::Yield => Flow::Yield,
                    Poll::Ready(_) => {
                        let characters = &mut found.semantics.characters;
                        *characters = characters.checked_add(1).ok_or(Error::Overflow)?;
                        Flow::Stay
                    }
                    Poll::End => Flow::Next(Phase::DescriptionBoxes(BoxCursor::default())),
                }
            }
            Phase::DescriptionBoxes(boxes) => boxes.description(found, work, cancel)?,
            Phase::Boxes(boxes) => boxes.step(found, limits.max_records, work, cancel)?,
            Phase::Conflicts(conflicts) => match conflicts.step(&mut found.semantics, work)? {
                Scan::Stepped => Flow::Stay,
                Scan::Done => {
                    let (text, encoding) = found.text()?;
                    Flow::Next(Phase::Runs(Runs::new(text, encoding)))
                }
            },
            Phase::Runs(runs) => runs.step(found, limits.max_runs, work, cancel)?,
            Phase::Ready => return Ok(Some(SemanticStatus::Ready)),
        };
        Ok(match flow {
            Flow::Yield => Some(SemanticStatus::Yield),
            Flow::Stay => None,
            Flow::Next(phase) => {
                self.phase = phase;
                None
            }
        })
    }
}

impl Fonts {
    /// Converts the next font name and enters it in the font table; once
    /// every font is in, checks the default style's font and counts the
    /// text.
    fn step(
        &mut self,
        found: &mut Found,
        pool: &Budget,
        limits: Limits,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Flow> {
        let description = found.semantics.description.as_ref();
        let Some((d, record)) =
            description.and_then(|d| Some((d, d.fonts.as_slice().get(self.at)?)))
        else {
            if let Some(d) = description {
                found.reference_font(d.defaults.style.font_id)?;
            }
            let (text, encoding) = found.text()?;
            return Ok(Flow::Next(Phase::Count(Cursor::new(text, encoding))));
        };
        match &mut self.font {
            FontStep::Open => {
                let bytes = d.raw.slice(record.name_range.clone())?;
                let charset = if bytes.as_ref().starts_with(&[0xfe, 0xff]) {
                    Charset::Utf16Bom
                } else {
                    Charset::Utf8
                };
                self.font =
                    FontStep::Convert(CharsetJob::new(pool, &bytes, None, charset, limits)?);
                work.take(1);
            }
            FontStep::Convert(job) => {
                if job.poll(work, cancel)? == CharsetStatus::Yield {
                    return Ok(Flow::Yield);
                }
                let name = job.take_output(cancel)?;
                self.font = FontStep::Commit(SemanticFont {
                    id: record.id,
                    raw_name: record.name_range.clone(),
                    name_utf8: name.utf8,
                    utf16_bom: name.charset == Charset::Utf16Bom,
                });
            }
            FontStep::Commit(font) => {
                found.commit_font(font)?;
                work.take(1);
                self.at += 1;
                self.font = FontStep::Open;
            }
        }
        Ok(Flow::Stay)
    }
}

impl BoxCursor {
    /// Opens or advances the current box. `Ready(None)` advances the box
    /// number without publishing a record.
    fn step<const DESCRIPTION: bool>(
        &mut self,
        bytes: &[u8],
        modifiers: &[Modifier],
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Poll<Option<Item>>> {
        let Some(modifier) = modifiers.get(self.at) else {
            return Ok(Poll::End);
        };
        let reader = if let Some(reader) = &mut self.open {
            reader
        } else {
            if !work.try_charge(1) {
                return Ok(Poll::Yield);
            }
            let read = !DESCRIPTION || modifier.kind == *b"disp";
            let reader = if read {
                Reader::new(bytes, modifier, self.at)?
            } else {
                None
            };
            let Some(reader) = reader else {
                self.at += 1;
                return Ok(Poll::Ready(None));
            };
            self.open.insert(reader)
        };
        Ok(match reader.poll(bytes, work, cancel)? {
            Poll::Yield => Poll::Yield,
            Poll::Ready(item) => Poll::Ready(Some(item)),
            Poll::End => {
                self.open = None;
                self.at += 1;
                Poll::Ready(None)
            }
        })
    }

    fn description(
        &mut self,
        found: &mut Found,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Flow> {
        let Some(description) = &found.semantics.description else {
            return Ok(Flow::Next(Phase::Boxes(Boxes::default())));
        };
        match self.step::<true>(
            description.raw.as_ref(),
            description.boxes.as_slice(),
            work,
            cancel,
        )? {
            Poll::Yield => Ok(Flow::Yield),
            Poll::Ready(Some(Item {
                field: Field::Disparity(value),
                ..
            })) => {
                let disparity = &mut found.semantics.globals.description_disparity;
                if disparity.is_some() {
                    return Err(Error::Invalid("duplicate tx3g description disparity"));
                }
                *disparity = Some(value);
                Ok(Flow::Stay)
            }
            Poll::Ready(Some(_)) => Err(Error::Invalid("unexpected description semantic field")),
            Poll::Ready(None) => Ok(Flow::Stay),
            Poll::End => Ok(Flow::Next(Phase::Boxes(Boxes::default()))),
        }
    }
}

impl Boxes {
    /// Commits the record read, or reads the next record of the sample's
    /// boxes; once every box is read, resolves the sample-wide values and
    /// checks the conflicts.
    fn step(
        &mut self,
        found: &mut Found,
        max_records: usize,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Flow> {
        if let Some(record) = &self.record {
            found.commit(record, max_records)?;
            work.take(1);
            self.record = None;
            return Ok(Flow::Stay);
        }
        let cue = &found.semantics.source;
        match self.cursor.step::<false>(
            cue.input.payload.as_ref(),
            cue.modifiers.as_slice(),
            work,
            cancel,
        )? {
            Poll::Yield => Ok(Flow::Yield),
            Poll::Ready(item) => {
                self.record = item;
                Ok(Flow::Stay)
            }
            Poll::End => {
                found.finish_globals();
                Ok(Flow::Next(Phase::Conflicts(Conflicts::default())))
            }
        }
    }
}
