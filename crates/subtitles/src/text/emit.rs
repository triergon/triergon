//! A cue built from its input: the text decoded into charged storage of
//! exactly the counted size, or shared with the payload when it is UTF-8.
use super::{
    Cue, Encoding, Field, Input, Limits, Modifier,
    unicode::{Cursor, Poll, Resolved},
};
use crate::cancelled;
use std::{ops::Range, sync::atomic::AtomicBool};
use triergon_core::{Budget, BudgetVec, Bytes, Error, Result, Time, WorkBudget};

#[derive(Debug, Default)]
pub(crate) struct Fields {
    pub identifier: Option<Field>,
    pub settings: Option<Field>,
    pub comments: Option<Field>,
}

#[derive(Debug)]
pub(crate) struct Times {
    pub start: Option<Time>,
    pub end: Option<Time>,
    pub duration: Option<Time>,
}

impl Times {
    pub(super) fn sample(input: &Input) -> Result<Self> {
        let start = input.timing.start();
        let duration = input.timing.duration();
        let end = match (start, duration) {
            (Some(start), Some(duration)) => Some(start.checked_add(duration)?),
            _ => None,
        };
        Ok(Self {
            start,
            end,
            duration,
        })
    }
}

#[derive(Debug)]
pub(crate) struct TextSpan {
    pub raw: Range<usize>,
    pub text: Range<usize>,
    pub decode: Range<usize>,
    pub encoding: Option<Resolved>,
    /// The UTF-8 length the validation counted.
    pub decoded_len: usize,
}

#[derive(Debug)]
pub(crate) struct Plan {
    pub span: TextSpan,
    pub fields: Fields,
    pub times: Times,
    pub modifiers: BudgetVec<Modifier>,
}

/// The cue's character view, decoded as its encoding requires.
#[derive(Debug)]
enum Text {
    /// None: the encoding is opaque.
    Opaque,
    /// UTF-8: the payload's text range, once paid for.
    Shared,
    /// Another encoding, written as UTF-8 into storage of exactly the
    /// counted size.
    Transcode(Transcode),
    /// The view.
    Decoded(Bytes),
}

#[derive(Debug)]
struct Transcode {
    cursor: Cursor,
    output: BudgetVec<u8>,
    step: Step,
}

#[derive(Clone, Copy, Debug)]
enum Step {
    /// Reserving the output's storage.
    Reserve,
    Decode,
    /// Writing a decoded character.
    Write(char),
    Freeze,
}

#[derive(Debug)]
pub(crate) struct Emitter {
    plan: Plan,
    text: Text,
}

impl Emitter {
    pub(super) fn new(plan: Plan, pool: &Budget) -> Self {
        let text = match plan.span.encoding {
            None => Text::Opaque,
            Some(Resolved::UTF8) => Text::Shared,
            Some(encoding) => Text::Transcode(Transcode {
                cursor: Cursor::new(plan.span.decode.clone(), encoding),
                output: BudgetVec::new(pool),
                step: Step::Reserve,
            }),
        };
        Self { plan, text }
    }

    /// The cue; `None` when `work` runs out first. One unit for the view,
    /// one per character written and one per byte decoded, then one for the
    /// cue.
    pub(super) fn poll(
        &mut self,
        input: &Input,
        pool: &Budget,
        limits: Limits,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Option<Cue>> {
        cancelled(cancel)?;
        let span = &self.plan.span;
        let length = span.decoded_len;
        if span.encoding.is_some() && length > limits.max_decoded_bytes {
            return Err(Error::Limit {
                requested: length,
                maximum: limits.max_decoded_bytes,
            });
        }
        match &mut self.text {
            Text::Opaque | Text::Decoded(_) => {}
            Text::Shared => {
                if !work.try_charge(1) {
                    return Ok(None);
                }
                self.text = Text::Decoded(input.payload.slice(span.text.clone())?);
            }
            Text::Transcode(transcode) => {
                let Some(decoded) = transcode.poll(input, pool, length, work, cancel)? else {
                    return Ok(None);
                };
                self.text = Text::Decoded(decoded);
            }
        }
        cancelled(cancel)?;
        if !work.try_charge(1) {
            return Ok(None);
        }
        let decoded_utf8 = match std::mem::replace(&mut self.text, Text::Opaque) {
            Text::Decoded(bytes) => Some(bytes),
            _ => None,
        };
        let plan = &mut self.plan;
        Ok(Some(Cue {
            input: input.clone(),
            raw_range: plan.span.raw.clone(),
            text_range: plan.span.text.clone(),
            decoded_utf8,
            effective_encoding: plan.span.encoding.map_or(Encoding::Opaque, Encoding::from),
            identifier: plan.fields.identifier.take(),
            settings: plan.fields.settings.take(),
            comments: plan.fields.comments.take(),
            start: plan.times.start,
            end: plan.times.end,
            duration: plan.times.duration,
            modifiers: std::mem::replace(&mut plan.modifiers, BudgetVec::new(pool)),
        }))
    }
}

impl Transcode {
    /// The text as UTF-8 of exactly `length` bytes; `None` when `work` runs
    /// out first. One unit to reserve the storage, one per character written
    /// and one to freeze it, besides the cursor's unit per byte.
    fn poll(
        &mut self,
        input: &Input,
        pool: &Budget,
        length: usize,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Option<Bytes>> {
        loop {
            cancelled(cancel)?;
            match self.step {
                Step::Reserve => {
                    if work.remaining() == 0 {
                        return Ok(None);
                    }
                    self.output.try_reserve_exact(length)?;
                    work.take(1);
                    self.step = Step::Decode;
                }
                Step::Decode => match self.cursor.poll(input.payload.as_ref(), work, cancel)? {
                    Poll::Yield => return Ok(None),
                    Poll::Ready(scalar) => self.step = Step::Write(scalar.value),
                    Poll::End if self.output.len() == length => self.step = Step::Freeze,
                    Poll::End => {
                        return Err(Error::Internal(
                            "decoded text length differs from its count",
                        ));
                    }
                },
                Step::Write(character) => {
                    if !work.try_charge(1) {
                        return Ok(None);
                    }
                    self.output
                        .extend_reserved(character.encode_utf8(&mut [0; 4]).as_bytes())
                        .map_err(|_| Error::Internal("decoded text longer than counted"))?;
                    self.step = Step::Decode;
                }
                Step::Freeze => {
                    if work.remaining() == 0 {
                        return Ok(None);
                    }
                    return match std::mem::replace(&mut self.output, BudgetVec::new(pool)).freeze()
                    {
                        Ok(bytes) => {
                            work.take(1);
                            Ok(Some(bytes))
                        }
                        Err(rejection) => {
                            self.output = rejection.value;
                            Err(rejection.error)
                        }
                    };
                }
            }
        }
    }
}
