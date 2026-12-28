//! Bounded reading of demuxed text samples into cues that keep every input
//! byte and exact times.
//!
//! An [`Extractor`] reads each sample by its [`Format`]: [`Format::Tx3g`],
//! [`Format::Utf8Packet`], [`Format::MatroskaWebVtt`] or
//! [`Format::OpaqueAss`]. Their rules and default limits are documented in
//! this module's README.md. These operations follow the specifications, not
//! FFmpeg; the FFmpeg-compatible readers and conversions are in
//! [`crate::compat::document`], [`crate::compat::ass`],
//! [`crate::compat::charset`] and [`crate::compat::mov_text`].

pub(crate) mod ass_decoder;
pub mod charset;
pub(crate) mod decoded;
pub(crate) mod demuxer;
pub(crate) mod mov_text;
pub(crate) mod receiver_charset;
pub mod tx3g_config;
pub mod tx3g_semantics;

mod box_header;
mod emit;
mod model;
mod sample;
mod session;
mod unicode;

pub use self::model::{
    Addition, Cue, Encoding, Field, FieldOwner, Format, Input, Limits, Modifier, RawClock, Timing,
};

use self::session::Session;
use std::sync::atomic::AtomicBool;
use triergon_core::{Backpressure, Budget, Bytes, Error, Refused, Result, SourceId, WorkBudget};

// Failure must return the exact input even when no output budget is available.
// The Result envelope permits one extra 16-byte alignment unit for its tag.
const _: () = assert!(size_of::<Refused<Input>>() <= 432);
const _: () = assert!(size_of::<std::result::Result<(), Refused<Input>>>() <= 448);

/// What [`Extractor::step`] or [`Receiver::poll`] produced.
#[derive(Debug)]
pub enum Status<T = Cue> {
    /// No input is pending; provide the next.
    NeedInput,
    /// The work budget ran out; step again.
    Yield,
    /// An outcome for the pending input. The next input can be provided.
    Ready(T),
    /// The pool could not hold the output; step again once memory is free.
    Backpressure(Backpressure),
    /// Input is finished and none is pending.
    End,
}

impl<T> Status<T> {
    fn map<U>(self, output: impl FnOnce(T) -> U) -> Status<U> {
        match self {
            Self::NeedInput => Status::NeedInput,
            Self::Yield => Status::Yield,
            Self::Ready(cue) => Status::Ready(output(cue)),
            Self::Backpressure(pressure) => Status::Backpressure(pressure),
            Self::End => Status::End,
        }
    }
}

const _: () = assert!(size_of::<Status>() <= 672);
const _: () = assert!(size_of::<Result<Status>>() <= 688);

/// Reads one demuxed sample per [`provide`](Self::provide) into a [`Cue`]:
/// its text range, strict character decoding, tx3g modifier boxes and WebVTT
/// fields. Transport assembly, charset selection and container discovery
/// stay with the caller.
#[derive(Debug)]
pub struct Extractor(Reading<()>);

impl Extractor {
    /// [`new`](Self::new), with tx3g modifier boxes also read in their ISO
    /// forms: size 0 (to the end of the sample), size 1 (a 64-bit size) and
    /// `uuid` boxes.
    pub fn tx3g_iso_boxes(pool: &Budget, limits: Limits, generation: u64) -> Self {
        Self(Reading::new(pool, limits, generation, true))
    }

    /// An extractor charging `pool`, bounded by `limits`, that accepts
    /// inputs of `generation`. A tx3g modifier box of size 0 or 1 is
    /// `Error::Unsupported`.
    pub fn new(pool: &Budget, limits: Limits, generation: u64) -> Self {
        Self(Reading::new(pool, limits, generation, false))
    }

    /// Takes the next input. It is handed back unchanged with
    /// `Error::Invalid` after [`finish_input`](Self::finish_input) or while
    /// an input is pending, `Error::StaleGeneration` for another generation,
    /// `Error::ForeignPool` for bytes of another pool and `Error::Limit` for
    /// bytes beyond their limit.
    #[expect(
        clippy::result_large_err,
        reason = "A refusal returns the original input inline."
    )]
    pub fn provide(&mut self, input: Input) -> std::result::Result<(), Refused<Input>> {
        self.0
            .provide(Packet {
                input,
                metadata: (),
            })
            .map_err(|rejected| Refused {
                error: rejected.error,
                value: rejected.value.input,
            })
    }

    /// Ends input. [`step`](Self::step) returns [`Status::End`] once no
    /// input is pending.
    pub fn finish_input(&mut self) {
        self.0.finished = true;
    }

    /// Drops the pending input and any sticky error, and accepts inputs
    /// of `generation`. Cues already returned stay valid.
    pub fn reset(&mut self, generation: u64) {
        self.0.reset(generation);
    }

    /// Reads the pending input, spending `work`. Cancellation and backpressure
    /// keep the input pending. Other errors stay until [`reset`](Self::reset).
    pub fn step(&mut self, work: &mut WorkBudget, cancel: &AtomicBool) -> Result<Status> {
        Ok(self.0.step(work, cancel)?.map(|(cue, ())| cue))
    }
}

/// A demuxed text input with its caller's owner or metadata.
#[derive(Debug)]
pub struct Packet<M> {
    /// The text input, with original bytes and timing.
    pub input: Input,
    /// Returned beside the cue or with a refusal.
    pub metadata: M,
}

/// How a packet's reading ended.
#[derive(Debug)]
#[expect(
    clippy::large_enum_variant,
    reason = "The receiver returns its packet or cue without another allocation."
)]
pub enum PacketOutcome<M> {
    /// The decoded cue and the supplied metadata.
    Cue {
        /// The cue's text and exact times.
        cue: Cue,
        /// The metadata supplied with the input.
        metadata: M,
    },
    /// The original packet and metadata, with the reason it was refused.
    Refused(Refused<Packet<M>>),
}

/// Reads one demuxed text packet at a time. A packet refused for its format
/// or configured limits goes back to the caller and later packets can proceed.
#[derive(Debug)]
pub struct Receiver<M> {
    source: SourceId,
    reading: Reading<M>,
}

impl<M> Receiver<M> {
    /// A receiver for `source` and `generation`, with ISO tx3g modifier boxes.
    pub fn new(pool: &Budget, source: SourceId, generation: u64, limits: Limits) -> Self {
        Self {
            source,
            reading: Reading::new(pool, limits, generation, true),
        }
    }

    /// Takes the packet or returns it intact for `Error::SourceMismatch` or
    /// a refusal under [`Extractor::provide`]'s rules.
    #[expect(
        clippy::result_large_err,
        reason = "A refusal returns the original packet and metadata inline."
    )]
    pub fn provide(&mut self, packet: Packet<M>) -> std::result::Result<(), Refused<Packet<M>>> {
        if packet.input.source_id != self.source {
            return Err(Refused {
                error: Error::SourceMismatch,
                value: packet,
            });
        }
        self.reading.provide(packet)
    }

    /// Whether a packet is waiting to be decoded or returned.
    #[must_use]
    pub fn is_pending(&self) -> bool {
        self.reading.pending.is_some()
    }

    /// Ends the input after the pending packet.
    pub fn finish_input(&mut self) {
        self.reading.finished = true;
    }

    /// Discards the pending packet and reopens input for `generation`.
    pub fn reset(&mut self, generation: u64) {
        self.reading.reset(generation);
    }

    /// Reads within `work`. Completion returns the cue or a packet refusal.
    /// Cancellation and backpressure keep the packet pending.
    pub fn poll(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Status<PacketOutcome<M>>> {
        match self.reading.step(work, cancel) {
            Ok(status) => Ok(status.map(|(cue, metadata)| PacketOutcome::Cue { cue, metadata })),
            Err(
                error @ (Error::Invalid(_)
                | Error::Truncated
                | Error::Overflow
                | Error::Limit { .. }
                | Error::Policy(_)),
            ) => {
                let pending = self.reading.pending.take().ok_or(error)?;
                Ok(Status::Ready(PacketOutcome::Refused(Refused {
                    error,
                    value: pending.packet,
                })))
            }
            Err(error) => Err(error),
        }
    }
}

#[derive(Debug)]
struct Reading<M> {
    pool: Budget,
    iso_tx3g: bool,
    limits: Limits,
    generation: u64,
    pending: Option<Pending<M>>,
    finished: bool,
}

#[derive(Debug)]
struct Pending<M> {
    packet: Packet<M>,
    session: std::result::Result<Session, Error>,
}

impl<M> Reading<M> {
    fn new(pool: &Budget, limits: Limits, generation: u64, iso_tx3g: bool) -> Self {
        Self {
            pool: pool.clone(),
            iso_tx3g,
            limits,
            generation,
            pending: None,
            finished: false,
        }
    }

    #[expect(
        clippy::result_large_err,
        reason = "A refusal returns the original packet and metadata inline."
    )]
    fn provide(&mut self, packet: Packet<M>) -> std::result::Result<(), Refused<Packet<M>>> {
        let refusal = if self.finished {
            Err(Error::Invalid("text input after finish"))
        } else if self.pending.is_some() {
            Err(Error::Invalid("text input already pending"))
        } else {
            validate_input(&self.pool, self.limits, self.generation, &packet.input)
        };
        match refusal {
            Ok(()) => {
                self.pending = Some(Pending {
                    session: Ok(Session::new(&packet.input, self.iso_tx3g)),
                    packet,
                });
                Ok(())
            }
            Err(error) => Err(Refused {
                error,
                value: packet,
            }),
        }
    }

    fn reset(&mut self, generation: u64) {
        self.pending = None;
        self.generation = generation;
        self.finished = false;
    }

    fn step(&mut self, work: &mut WorkBudget, cancel: &AtomicBool) -> Result<Status<(Cue, M)>> {
        crate::cancelled(cancel)?;
        let Some(pending) = self.pending.as_mut() else {
            return Ok(if self.finished {
                Status::End
            } else {
                Status::NeedInput
            });
        };
        let session = match &mut pending.session {
            Ok(session) => session,
            Err(error) => return Err(*error),
        };
        if work.remaining() == 0 {
            return Ok(Status::Yield);
        }
        match session.step(&pending.packet.input, &self.pool, self.limits, work, cancel) {
            Ok(None) => Ok(Status::Yield),
            Ok(Some(cue)) => {
                let metadata = self
                    .pending
                    .take()
                    .ok_or(Error::Internal("text input missing"))?
                    .packet
                    .metadata;
                Ok(Status::Ready((cue, metadata)))
            }
            Err(Error::Backpressure(pressure)) => Ok(Status::Backpressure(pressure)),
            Err(Error::Cancelled) => Err(Error::Cancelled),
            Err(error) => {
                // Cues already returned keep their storage; the session's
                // own is released, and the error stays until reset.
                pending.session = Err(error);
                Err(error)
            }
        }
    }
}

/// Whether the ASS receivers accept `bytes` as text: UTF-8 without U+FFFE.
#[inline]
fn is_ass_utf8(bytes: &[u8]) -> bool {
    std::str::from_utf8(bytes).is_ok_and(|text| !text.contains('\u{fffe}'))
}

fn check_bytes(pool: &Budget, bytes: &Bytes, maximum: usize) -> Result<()> {
    if !bytes.belongs_to(pool) {
        return Err(Error::ForeignPool);
    }
    crate::bound_bytes(bytes.len(), maximum)
}

fn validate_input(pool: &Budget, limits: Limits, generation: u64, input: &Input) -> Result<()> {
    if input.generation != generation {
        return Err(Error::StaleGeneration {
            expected: generation,
            received: input.generation,
        });
    }
    for (bytes, maximum) in [
        (Some(&input.payload), limits.max_input_bytes),
        (input.codec_private.as_ref(), limits.max_config_bytes),
        (input.codec_id.as_ref(), limits.max_label_bytes),
        (input.charset_label.as_ref(), limits.max_label_bytes),
        (
            input.addition.as_ref().map(|addition| &addition.bytes),
            limits.max_addition_bytes,
        ),
    ]
    .into_iter()
    .filter_map(|(bytes, maximum)| bytes.map(|bytes| (bytes, maximum)))
    {
        check_bytes(pool, bytes, maximum)?;
    }
    Ok(())
}
