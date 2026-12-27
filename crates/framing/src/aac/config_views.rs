//! An AudioSpecificConfig read at two extents, the caller's bit length and every
//! byte of the buffer. Neither extent is derived from a parse that succeeds, a file
//! name, padding or how the record was carried.
use crate::{
    BuildStep,
    aac::{AacAscParser, AacAudioSpecificConfig, AacConfigLimits, AacSource},
    retryable,
};
use std::sync::atomic::{AtomicBool, Ordering};
use triergon_core::{Budget, Bytes, Error, Result, WorkBudget};

/// The result of parsing an AudioSpecificConfig over one extent.
#[derive(Debug)]
pub enum AacAscScopeOutcome {
    /// The extent holds a configuration the parser accepts.
    Parsed(AacAudioSpecificConfig),
    /// The parser refused the extent's content: it ends inside a field
    /// ([`Error::Truncated`]), breaks the syntax ([`Error::Invalid`]) or uses what
    /// the parser does not support ([`Error::Unsupported`]).
    Refused(Error),
}
impl AacAscScopeOutcome {
    /// The configuration; `None` for a refused extent.
    pub const fn parsed(&self) -> Option<&AacAudioSpecificConfig> {
        match self {
            Self::Parsed(o) => Some(o),
            Self::Refused(_) => None,
        }
    }
    /// The refusal; `None` for a parsed extent.
    pub const fn error(&self) -> Option<Error> {
        match self {
            Self::Parsed(_) => None,
            Self::Refused(e) => Some(*e),
        }
    }
}
/// One record parsed by [`AacAscScopeParser`] over its declared bit length and over
/// every byte, with the record.
#[derive(Debug)]
pub struct AacAscScopeViews {
    raw: Bytes,
    source: AacSource,
    declared_bits: usize,
    declared: Option<AacAscScopeOutcome>,
    physical: AacAscScopeOutcome,
}
impl AacAscScopeViews {
    /// Every byte of the record as the parser was given it.
    pub fn source_bytes(&self) -> &Bytes {
        &self.raw
    }
    /// Where the record starts in its source.
    pub const fn source(&self) -> AacSource {
        self.source
    }
    /// The bit length the caller declared.
    pub const fn declared_bits(&self) -> usize {
        self.declared_bits
    }
    /// The bits in the record's bytes: eight per byte.
    pub fn physical_bits(&self) -> usize {
        self.raw.len() * 8
    }
    /// The parse of the first [`declared_bits`](Self::declared_bits) bits. It is the
    /// same outcome as [`physical`](Self::physical) when the two extents are equal.
    pub fn declared(&self) -> &AacAscScopeOutcome {
        self.declared.as_ref().unwrap_or(&self.physical)
    }
    /// The parse of every byte of the record.
    pub fn physical(&self) -> &AacAscScopeOutcome {
        &self.physical
    }
    /// Whether the declared bit length covers every byte, so that the record was
    /// parsed once.
    pub fn same_extent(&self) -> bool {
        self.declared_bits == self.physical_bits()
    }
}
/// Parses one AudioSpecificConfig record over two extents: the bit length the caller
/// declares and every byte of the buffer. A record whose declared length covers
/// every byte is parsed once.
///
/// A parse the record's content refuses is an [`AacAscScopeOutcome::Refused`] of
/// that extent, not a failure of the parser.
#[derive(Debug)]
pub struct AacAscScopeParser {
    pool: Budget,
    source: AacSource,
    bits: usize,
    state: State,
}

/// Where the parses stand: the declared extent comes first, then every byte.
#[derive(Debug)]
#[expect(
    clippy::large_enum_variant,
    reason = "one parse per parser; boxing it would allocate outside the pool"
)]
enum State {
    Reading {
        raw: Bytes,
        /// The parse of a declared extent that does not cover every byte, until it ends.
        narrow: Option<AacAscParser>,
        /// Its outcome.
        declared: Option<AacAscScopeOutcome>,
        physical: AacAscParser,
    },
    /// Both outcomes, until a unit of work pays for handing them over.
    Publish(AacAscScopeViews),
    Complete,
    Failed(Error),
}

impl AacAscScopeParser {
    /// A parser of `raw`, the record that starts at `source`, whose declared length is
    /// `bits` bits. Fails when `bits` exceeds the bits in `raw`, and as
    /// [`AacAscParser::new`].
    pub fn new(
        pool: &Budget,
        source: AacSource,
        raw: Bytes,
        bits: usize,
        limits: AacConfigLimits,
    ) -> Result<Self> {
        let physical_bits = raw.len().checked_mul(8).ok_or(Error::Overflow)?;
        if bits > physical_bits {
            return Err(Error::Invalid("AAC bit extent exceeds physical record"));
        }
        let narrow = if bits == physical_bits {
            None
        } else {
            let raw = raw.clone();
            Some(AacAscParser::with_bit_length(
                pool, source, raw, bits, limits,
            )?)
        };
        let physical = AacAscParser::new(pool, source, raw.clone(), limits)?;
        Ok(Self {
            pool: pool.clone(),
            source,
            bits,
            state: State::Reading {
                raw,
                narrow,
                declared: None,
                physical,
            },
        })
    }
    /// An error of an extent's parser: backpressure becomes a limit when the pool
    /// could never hold the record, both parses and the request together.
    fn refusal(&self, error: Error) -> Error {
        let Error::Backpressure(triergon_core::Backpressure { requested, .. }) = error else {
            return error;
        };
        match self.minimum_owned_storage(requested) {
            Ok(minimum) if minimum > self.pool.limit() => Error::Limit {
                requested: minimum,
                maximum: self.pool.limit(),
            },
            Ok(_) => error,
            Err(e) => e,
        }
    }
    fn minimum_owned_storage(&self, requested: usize) -> Result<usize> {
        let mut parts = [Budget::control_storage_bytes(), requested, 0, 0, 0, 0];
        if let State::Reading {
            raw,
            narrow,
            declared,
            physical,
        } = &self.state
        {
            parts[2] = raw.retained_storage_bytes();
            parts[3] = physical.descriptor_storage_bytes()?;
            if let Some(parser) = narrow {
                parts[4] = parser.descriptor_storage_bytes()?;
            }
            if let Some(AacAscScopeOutcome::Parsed(configuration)) = declared {
                parts[5] = configuration.descriptor_storage_bytes()?;
            }
        }
        parts
            .into_iter()
            .try_fold(0_usize, usize::checked_add)
            .ok_or(Error::Overflow)
    }
    /// Parses for as long as `work` lasts, the declared extent first.
    ///
    /// [`BuildStep::Yield`] asks for another call with more work.
    /// [`BuildStep::Ready`] carries both outcomes, once; later calls return
    /// [`BuildStep::Complete`].
    ///
    /// Fails when `cancel` is set, or a program config element exceeds the limits or
    /// what the pool can ever hold. The parser then returns the same error from every
    /// later call. [`Error::Backpressure`] and [`Error::Allocation`] leave it as it
    /// was, to be stepped again.
    pub fn step(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<BuildStep<AacAscScopeViews>> {
        let result = self.advance(work, cancel);
        if let Err(e) = result
            && !retryable(e)
        {
            self.state = State::Failed(e);
        }
        result
    }
    fn advance(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<BuildStep<AacAscScopeViews>> {
        loop {
            let State::Reading {
                raw,
                narrow,
                declared,
                physical,
            } = &mut self.state
            else {
                return self.publish(work, cancel);
            };
            if cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            let parser = narrow.as_mut().unwrap_or(physical);
            let outcome = match parser.poll(work, cancel) {
                Ok(Some(configuration)) => AacAscScopeOutcome::Parsed(configuration),
                Ok(None) => return Ok(BuildStep::Yield),
                Err(error @ (Error::Invalid(_) | Error::Unsupported(_) | Error::Truncated)) => {
                    AacAscScopeOutcome::Refused(error)
                }
                Err(error) => return Err(self.refusal(error)),
            };
            if narrow.take().is_some() {
                *declared = Some(outcome);
                continue;
            }
            self.state = State::Publish(AacAscScopeViews {
                raw: raw.clone(),
                source: self.source,
                declared_bits: self.bits,
                declared: declared.take(),
                physical: outcome,
            });
        }
    }
    /// Hands the finished views over once, for one unit of work.
    fn publish(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<BuildStep<AacAscScopeViews>> {
        if let State::Failed(e) = self.state {
            return Err(e);
        }
        if matches!(self.state, State::Publish(_)) {
            if cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            if !work.try_charge(1) {
                return Ok(BuildStep::Yield);
            }
        }
        match std::mem::replace(&mut self.state, State::Complete) {
            State::Publish(views) => Ok(BuildStep::Ready(views)),
            State::Reading { .. } | State::Complete | State::Failed(_) => Ok(BuildStep::Complete),
        }
    }
}
