//! Open bitstream units of AV1 v1.0.0 with Errata 1 (§5.3): headers, sizes and
//! payload spans. Payloads stay unread: no operating point is selected, no
//! trailing bits are removed and no frame is assembled.
use crate::{ReaderInput, freeze_whole, retryable};
use std::sync::atomic::{AtomicBool, Ordering};
use triergon_core::{
    Budget, BudgetVec, Bytes, Error, InputCursor, InputRequest, InputToken, InputWindow, Result,
    SourceCapabilities, SourceFailure, SourceId, SourceLocation, Step, WorkBudget,
};

// `obu_type` values, section 6.2.2.
pub(super) const SEQUENCE_HEADER: u8 = 1;
pub(super) const TEMPORAL_DELIMITER: u8 = 2;
pub(super) const METADATA: u8 = 5;

/// How the OBUs of a source are delimited.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Av1ObuFraming {
    /// Section 5.2: every OBU has its own size field; a missing size is not
    /// inferred from the end of a packet or transport chunk.
    LowOverhead,
    /// Exactly one externally delimited OBU in a known-length source entity.
    /// Its internal size, when present, must agree with that boundary. This is
    /// not an Annex-B temporal-unit/frame-unit parser.
    OneObu,
}

/// Bounds on what an [`Av1ObuReader`] accepts. Each must be non-zero.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Av1ObuLimits {
    /// The longest OBU accepted, in bytes: header, extension, size field and payload.
    pub maximum_obu_bytes: usize,
    /// The most OBUs one reader frames; the start of one more is refused.
    pub maximum_obus: usize,
    /// The most bytes one answered input window may hold.
    pub maximum_input_window: usize,
}

impl Av1ObuLimits {
    pub(crate) fn validate(self) -> Result<()> {
        if self.maximum_obu_bytes == 0 || self.maximum_obus == 0 || self.maximum_input_window == 0 {
            return Err(Error::Invalid("zero AV1 OBU policy"));
        }
        Ok(())
    }
}

/// Exact LEB128 spelling, including redundant zero groups. AV1 permits up to
/// eight bytes, a terminating eighth byte, and values no greater than u32::MAX.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Av1Leb128 {
    raw: [u8; 8],
    width: u8,
    value: u32,
}

impl Av1Leb128 {
    /// The bytes as coded, 1 to 8 of them.
    pub fn raw_bytes(&self) -> &[u8] {
        &self.raw[..usize::from(self.width)]
    }
    /// Number of coded bytes, 1 to 8.
    pub const fn width(self) -> u8 {
        self.width
    }
    /// The value the bytes decode to.
    pub const fn value(self) -> u32 {
        self.value
    }
}

pub(crate) fn push_leb_byte(value: &mut u64, width: &mut u8, byte: u8) -> Result<bool> {
    let shift = u32::from(*width) * 7;
    *value |= u64::from(byte & 127)
        .checked_shl(shift)
        .ok_or(Error::Overflow)?;
    *width += 1;
    if byte & 128 == 0 {
        if *value > u64::from(u32::MAX) {
            return Err(Error::Invalid("AV1 LEB128 exceeds 32 bits"));
        }
        return Ok(true);
    }
    if *width == 8 {
        return Err(Error::Invalid("AV1 eighth LEB128 byte continues"));
    }
    Ok(false)
}

/// The OBU extension header byte (`obu_extension_header`, section 5.3.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Av1ObuExtension {
    /// The byte as coded.
    pub raw_byte: u8,
}

impl Av1ObuExtension {
    /// `temporal_id`, 0 to 7.
    pub const fn temporal_id(self) -> u8 {
        self.raw_byte >> 5
    }
    /// `spatial_id`, 0 to 3.
    pub const fn spatial_id(self) -> u8 {
        (self.raw_byte >> 3) & 3
    }
    /// `extension_header_reserved_3bits` as coded; the specification has them
    /// zero.
    pub const fn reserved_bits(self) -> u8 {
        self.raw_byte & 7
    }
}

/// Which must-be-zero fields of an OBU header are set. The header keeps them as coded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Av1ObuHeaderIssues(u8);

impl Av1ObuHeaderIssues {
    /// `obu_forbidden_bit`.
    pub const FORBIDDEN: Self = Self(1);
    /// `obu_reserved_1bit`.
    pub const RESERVED: Self = Self(2);
    /// `extension_header_reserved_3bits`.
    pub const EXTENSION_RESERVED: Self = Self(4);
    /// The set as bits, one for each constant.
    pub const fn bits(self) -> u8 {
        self.0
    }
    /// Whether no field is set.
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
    /// Whether every issue of `issues` is in the set.
    pub const fn contains(self, issues: Self) -> bool {
        self.0 & issues.0 == issues.0
    }
}

/// An OBU header (`obu_header`, section 5.3.2): its first byte and, when
/// `obu_extension_flag` is set, the extension byte.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Av1ObuHeader {
    /// The first header byte as coded.
    pub raw_byte: u8,
    /// The extension byte; `None` when absent, which differs from a present zero byte.
    pub extension: Option<Av1ObuExtension>,
}

impl Av1ObuHeader {
    /// `obu_type`, 0 to 15; reserved values are returned as coded.
    pub const fn obu_type(self) -> u8 {
        (self.raw_byte >> 3) & 15
    }
    /// `obu_has_size_field`: an `obu_size` follows the header.
    pub const fn has_size_field(self) -> bool {
        self.raw_byte & 2 != 0
    }
    /// `obu_extension_flag`: an extension byte follows the first byte.
    pub const fn extension_present(self) -> bool {
        self.raw_byte & 4 != 0
    }
    const fn forbidden_bit(self) -> bool {
        self.raw_byte & 0x80 != 0
    }
    const fn reserved_bit(self) -> bool {
        self.raw_byte & 1 != 0
    }
    /// The must-be-zero fields of the header that are set.
    pub fn syntax_issues(self) -> Av1ObuHeaderIssues {
        Av1ObuHeaderIssues(
            u8::from(self.forbidden_bit())
                | (u8::from(self.reserved_bit()) << 1)
                | (u8::from(
                    self.extension
                        .is_some_and(|value| value.reserved_bits() != 0),
                ) << 2),
        )
    }
}

/// Where one OBU lies in its source, with its header and size field as coded.
/// Offsets and lengths are in bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Av1ObuFacts {
    /// The source the OBU was read from.
    pub source: SourceId,
    /// The generation of the input the OBU was read from
    /// ([`InputToken::generation`]).
    pub generation: u64,
    /// Offset of the OBU's first byte in the source.
    pub offset: u64,
    /// Offset of the payload in the source: after the header, extension and
    /// size field.
    pub payload_offset: u64,
    /// Bytes of payload: `obu_size` when it is coded, otherwise what the
    /// external length leaves after the header.
    pub payload_length: usize,
    /// Bytes of the whole OBU as coded: header, extension, size field and
    /// payload.
    pub wire_length: usize,
    /// The header as coded.
    pub header: Av1ObuHeader,
    /// The `obu_size` field as coded; `None` when `obu_has_size_field` is 0.
    pub size_field: Option<Av1Leb128>,
    /// Whole OBU length in bytes supplied by [`Av1ObuFraming::OneObu`].
    /// Absent for low-overhead streams.
    pub external_length: Option<u64>,
}

/// One complete OBU: its bytes as coded and where they lie in the source.
#[derive(Clone, Debug)]
pub struct Av1Obu {
    wire: Bytes,
    facts: Av1ObuFacts,
}

impl Av1Obu {
    /// The whole OBU as coded: header, extension, size field and payload.
    pub fn wire_bytes(&self) -> &Bytes {
        &self.wire
    }
    /// Where the OBU lies in its source, with its header and size field.
    pub const fn facts(&self) -> Av1ObuFacts {
        self.facts
    }
    /// The payload, sharing the allocation of [`wire_bytes`](Self::wire_bytes). Fails
    /// only when the lengths of [`facts`](Self::facts) do not describe the bytes, which
    /// holds for no OBU a reader or parser of this module returns.
    pub fn payload_bytes(&self) -> Result<Bytes> {
        let start = self
            .facts
            .wire_length
            .checked_sub(self.facts.payload_length)
            .ok_or(Error::Overflow)?;
        self.wire.slice(start..self.facts.wire_length)
    }

    /// Only the private config parser calls this, after feeding that exact
    /// immutable record into the same cursor. All offsets stay record-relative.
    pub(crate) fn configuration_view(mut self, source: &Bytes) -> Result<Self> {
        self.wire = crate::record_input::slice(source, self.facts.offset, self.facts.wire_length)?;
        Ok(self)
    }
}

/// Bytes of the longest OBU prefix: the header, its extension and the size field.
const MAXIMUM_PREFIX: usize = 10;

#[derive(Debug)]
enum Phase {
    /// Reading the first header byte of the next OBU.
    Header,
    /// Reading the extension byte.
    Extension,
    /// Reading the size field, whose first `width` bytes give `value`.
    Size {
        width: u8,
        value: u64,
    },
    /// Checking the extent of the OBU whose prefix is read.
    Resolve {
        size_field: Option<Av1Leb128>,
    },
    /// Copying the OBU that `facts` describe into `output`.
    Obu {
        facts: Av1ObuFacts,
        output: BudgetVec<u8>,
        step: ObuStep,
    },
    /// The single OBU is returned; the source must end here.
    AwaitEnd,
    End,
}

#[derive(Debug)]
enum ObuStep {
    Reserve,
    Prefix,
    Payload,
    Freeze,
}

/// Reads the complete OBUs of a source from input of any chunking. A returned OBU is
/// complete and within the limits, which says nothing of AV1 conformance. Header
/// issues, reserved types, trailing bits and metadata bytes are kept as coded.
#[derive(Debug)]
pub struct Av1ObuReader {
    input: ReaderInput,
    framing: Av1ObuFraming,
    limits: Av1ObuLimits,
    phase: Phase,
    /// The header, extension and size field of the OBU being read.
    prefix: [u8; MAXIMUM_PREFIX],
    prefix_len: usize,
    /// Offset in the source of the OBU being read.
    offset: u64,
    completed: usize,
}

impl Av1ObuReader {
    /// A reader at offset zero of `source`, taking input windows charged to `pool`.
    /// Fails when a limit is zero, or when `framing` is [`Av1ObuFraming::OneObu`] and
    /// `capabilities` gives no length or a length of zero.
    pub fn new(
        pool: &Budget,
        source: SourceId,
        capabilities: SourceCapabilities,
        framing: Av1ObuFraming,
        limits: Av1ObuLimits,
    ) -> Result<Self> {
        limits.validate()?;
        Self::from_cursor(
            InputCursor::new(pool, source, capabilities, limits.maximum_input_window)?,
            framing,
            limits,
        )
    }

    pub(crate) fn from_cursor(
        cursor: InputCursor,
        framing: Av1ObuFraming,
        limits: Av1ObuLimits,
    ) -> Result<Self> {
        limits.validate()?;
        if framing == Av1ObuFraming::OneObu {
            let length = cursor.capabilities().length.ok_or(Error::Unsupported(
                "one AV1 OBU needs a known external length",
            ))?;
            if length <= cursor.position() {
                return Err(Error::Invalid("empty external AV1 OBU"));
            }
        }
        Ok(Self {
            input: ReaderInput::Open(cursor),
            framing,
            limits,
            phase: Phase::Header,
            prefix: [0; MAXIMUM_PREFIX],
            prefix_len: 0,
            offset: 0,
            completed: 0,
        })
    }

    /// Reads bytes that precede the first OBU, as
    /// [`InputCursor::read_into`](triergon_core::InputCursor::read_into) does.
    pub(crate) fn read_into(
        &mut self,
        output: &mut [u8],
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Step<usize>> {
        self.input.cursor()?.read_into(output, work, cancel)
    }

    /// The request for the bytes at [`position`](Self::position).
    pub fn request(&self) -> InputRequest {
        self.input.request()
    }
    /// The token an answer to the current request must carry.
    pub fn token(&self) -> InputToken {
        self.input.token()
    }
    /// The generation of the reader's input, which the facts of each OBU carry.
    pub fn generation(&self) -> u64 {
        self.input.generation()
    }
    /// Offset in the source of the next byte the reader takes.
    pub fn position(&self) -> u64 {
        self.input.position()
    }

    /// A refused window leaves the request open. A failed reader returns its error.
    pub fn provide(&mut self, window: &InputWindow) -> Result<()> {
        self.input.provide(window)
    }

    /// An end before the known source length fails the reader with [`Error::Truncated`]. An end
    /// inside an OBU makes the next [`step`](Self::step) fail as truncated.
    pub fn finish(&mut self, source: SourceId, token: InputToken) -> Result<()> {
        self.input.finish(source, token, || self.phase = Phase::End)
    }

    /// Subsequent calls return [`Error::Transport`] or [`Error::Cancelled`].
    pub fn fail(
        &mut self,
        source: SourceId,
        token: InputToken,
        failure: SourceFailure,
    ) -> Result<()> {
        self.input
            .fail(source, token, failure, || self.phase = Phase::End)
    }

    fn stop(&mut self, error: Error) {
        self.input.stop(error, || self.phase = Phase::End);
    }

    /// Reads on, as far as `work` allows: one unit per input byte, per prefix byte
    /// copied, and per resolve, reserve and freeze. Storage does not grow once it is
    /// reserved, and payload copies are at most 4096 bytes each. `Ready` carries the
    /// next complete OBU, and `End` the end of the source at an OBU boundary, after
    /// the single OBU of [`Av1ObuFraming::OneObu`].
    ///
    /// Fails on cancellation; a source that ends inside an OBU; a size field that
    /// continues past eight bytes or exceeds `u32::MAX`; an OBU longer than
    /// `maximum_obu_bytes`, or one more than `maximum_obus`; an OBU without a size
    /// field in low-overhead framing; for a single OBU, a size that disagrees with the
    /// source length, or bytes after the OBU. Each stops the reader, and every later
    /// call returns the same error. A pool that refuses the OBU's storage returns
    /// backpressure or an allocation error, after which the call may be repeated.
    pub fn step(&mut self, work: &mut WorkBudget, cancel: &AtomicBool) -> Result<Step<Av1Obu>> {
        if let Some(error) = self.input.failure() {
            return Err(error);
        }
        if cancel.load(Ordering::Relaxed) {
            self.stop(Error::Cancelled);
            return Err(Error::Cancelled);
        }
        let result = self.step_inner(work, cancel);
        if let Err(error) = result
            && !retryable(error)
        {
            self.stop(error);
        }
        result
    }

    fn header(&self) -> Av1ObuHeader {
        Av1ObuHeader {
            raw_byte: self.prefix[0],
            extension: if self.prefix[0] & 4 != 0 {
                Some(Av1ObuExtension {
                    raw_byte: self.prefix[1],
                })
            } else {
                None
            },
        }
    }

    #[inline]
    fn accept_prefix(&mut self, byte: u8) -> Result<()> {
        match self.phase {
            Phase::AwaitEnd => return Err(Error::Invalid("extra bytes after one AV1 OBU")),
            Phase::Header if self.completed >= self.limits.maximum_obus => {
                return Err(Error::Policy("AV1 OBU count"));
            }
            Phase::Header => self.prefix_len = 0,
            _ => {}
        }
        debug_assert!(self.prefix_len < self.prefix.len());
        self.prefix[self.prefix_len] = byte;
        self.prefix_len += 1;
        self.phase = match &mut self.phase {
            Phase::Header if byte & 4 != 0 => Phase::Extension,
            Phase::Size { width, value } => {
                if !push_leb_byte(value, width, byte)? {
                    return Ok(());
                }
                let mut raw = [0; 8];
                let coded = usize::from(*width);
                raw[..coded]
                    .copy_from_slice(&self.prefix[self.prefix_len - coded..self.prefix_len]);
                Phase::Resolve {
                    size_field: Some(Av1Leb128 {
                        raw,
                        width: *width,
                        value: u32::try_from(*value).map_err(|_| Error::Overflow)?,
                    }),
                }
            }
            _ if self.prefix[0] & 2 != 0 => Phase::Size { width: 0, value: 0 },
            _ => Phase::Resolve { size_field: None },
        };
        Ok(())
    }

    /// The facts of the OBU whose prefix is read, once its extent is within the limits
    /// and the source.
    fn resolve(&mut self, size_field: Option<Av1Leb128>) -> Result<Av1ObuFacts> {
        let header = self.header();
        let cursor = self.input.cursor()?;
        let source_length = cursor.capabilities().length;
        let external_length = match self.framing {
            Av1ObuFraming::LowOverhead => None,
            Av1ObuFraming::OneObu => Some(
                source_length
                    .ok_or(Error::Unsupported("unknown external OBU length"))?
                    .checked_sub(self.offset)
                    .ok_or(Error::Overflow)?,
            ),
        };
        let prefix = self.prefix_len as u64; // at most `MAXIMUM_PREFIX`
        let payload = match size_field {
            Some(size) => u64::from(size.value),
            None => external_length
                .ok_or(Error::Unsupported("size-less OBU in low-overhead stream"))?
                .checked_sub(prefix)
                .ok_or(Error::Truncated)?,
        };
        // The limit is checked on the 64-bit wire length, so a declared size
        // that does not fit `usize` is a limit refusal on every target.
        let wire = prefix.checked_add(payload).ok_or(Error::Overflow)?;
        let maximum = self.limits.maximum_obu_bytes;
        if wire > u64::try_from(maximum).unwrap_or(u64::MAX) {
            return Err(Error::Limit {
                requested: usize::try_from(wire).unwrap_or(usize::MAX),
                maximum,
            });
        }
        if external_length.is_some_and(|external| external != wire) {
            return Err(Error::Invalid(
                "AV1 internal and external OBU sizes disagree",
            ));
        }
        let end = self.offset.checked_add(wire).ok_or(Error::Overflow)?;
        if source_length.is_some_and(|length| end > length) {
            return Err(Error::Truncated);
        }
        Ok(Av1ObuFacts {
            source: cursor.source(),
            generation: cursor.generation(),
            offset: self.offset,
            payload_offset: self.offset + prefix, // at most `end`
            payload_length: usize::try_from(payload).map_err(|_| Error::Overflow)?,
            wire_length: usize::try_from(wire).map_err(|_| Error::Overflow)?,
            header,
            size_field,
            external_length,
        })
    }

    // One loop over every phase, as the NAL and AC-3 readers keep theirs.
    fn step_inner(&mut self, work: &mut WorkBudget, cancel: &AtomicBool) -> Result<Step<Av1Obu>> {
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            match &mut self.phase {
                Phase::Header | Phase::Extension | Phase::Size { .. } | Phase::AwaitEnd => {
                    let cursor = self.input.cursor()?;
                    if matches!(self.phase, Phase::Header) {
                        self.offset = cursor.position();
                    }
                    let mut byte = [0];
                    match cursor.read_nonempty(&mut byte, work, cancel)? {
                        Step::Ready(_) => self.accept_prefix(byte[0])?,
                        Step::NeedInput(request) => return Ok(Step::NeedInput(request)),
                        Step::Yield => return Ok(Step::Yield),
                        Step::End(location) => {
                            if matches!(self.phase, Phase::Extension | Phase::Size { .. }) {
                                return Err(Error::Truncated);
                            }
                            self.phase = Phase::End;
                            return Ok(Step::End(location));
                        }
                    }
                }
                &mut Phase::Resolve { size_field } => {
                    if !work.try_charge(1) {
                        return Ok(Step::Yield);
                    }
                    let facts = self.resolve(size_field)?;
                    self.phase = Phase::Obu {
                        facts,
                        output: BudgetVec::new(self.input.cursor()?.budget()),
                        step: ObuStep::Reserve,
                    };
                }
                Phase::Obu {
                    facts,
                    output,
                    step,
                } => match step {
                    ObuStep::Reserve => {
                        if !work.try_charge(1) {
                            return Ok(Step::Yield);
                        }
                        output.try_reserve_exact(facts.wire_length)?;
                        *step = ObuStep::Prefix;
                    }
                    ObuStep::Prefix => {
                        let rest = &self.prefix[output.len()..self.prefix_len];
                        if rest.is_empty() {
                            *step = ObuStep::Payload;
                            continue;
                        }
                        let count = work.take(rest.len() as u64) as usize; // at most `rest`
                        if count == 0 {
                            return Ok(Step::Yield);
                        }
                        output.extend_reserved(&rest[..count])?;
                    }
                    ObuStep::Payload => {
                        let remaining = facts
                            .wire_length
                            .checked_sub(output.len())
                            .ok_or(Error::Overflow)?;
                        if remaining == 0 {
                            *step = ObuStep::Freeze;
                            continue;
                        }
                        let cursor = self.input.cursor()?;
                        match cursor.read_append(output, remaining.min(4096), work, cancel)? {
                            Step::Ready(_) => {}
                            Step::NeedInput(request) => return Ok(Step::NeedInput(request)),
                            Step::Yield => return Ok(Step::Yield),
                            Step::End(_) => return Err(Error::Truncated),
                        }
                    }
                    ObuStep::Freeze => {
                        if !work.try_charge(1) {
                            return Ok(Step::Yield);
                        }
                        let obu = Av1Obu {
                            wire: freeze_whole(output)?,
                            facts: *facts,
                        };
                        self.completed = self.completed.checked_add(1).ok_or(Error::Overflow)?;
                        self.phase = match self.framing {
                            Av1ObuFraming::OneObu => Phase::AwaitEnd,
                            Av1ObuFraming::LowOverhead => Phase::Header,
                        };
                        return Ok(Step::Ready(obu));
                    }
                },
                Phase::End => {
                    return Ok(Step::End(SourceLocation {
                        source: self.input.cursor()?.source(),
                        offset: self.input.cursor()?.position(),
                    }));
                }
            }
        }
    }
}
