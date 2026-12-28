//! AC3SpecificBox / EC3SpecificBox payloads, ETSI TS 102 366 V1.4.1 Annex F.
//! The caller supplies the box kind and exact payload; box headers and later
//! reserved-tail extensions are not guessed. Source fields are not repaired.
use crate::{BuildStep, record_input};
use std::sync::atomic::{AtomicBool, Ordering};
use triergon_core::{Budget, Bytes, Error, InputCursor, Result, SourceId, Step, WorkBudget};

/// Which record a payload holds. The payload does not say: the caller knows it from
/// the type of the box.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ac3ConfigKind {
    /// The payload of an AC3SpecificBox (`dac3`), ETSI TS 102 366 Annex F.4: three
    /// bytes.
    Dac3,
    /// The payload of an EC3SpecificBox (`dec3`), ETSI TS 102 366 Annex F.6.
    Dec3,
}

/// Caller limits of an [`Ac3ConfigParser`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ac3ConfigLimits {
    /// The longest record accepted, in bytes; not zero.
    pub maximum_record_bytes: usize,
    /// The most independent substreams a `dec3` record may declare
    /// (`num_ind_sub + 1`): 1 to 8.
    pub maximum_independent_substreams: u8,
    /// The most bytes of the record the parser takes in at a time; not zero.
    pub maximum_input_window: usize,
}

/// Which fields of a `dac3` or `dec3` record hold reserved or unsupported values. The
/// record is not compared with its stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ac3ConfigIssues(u8);

impl Ac3ConfigIssues {
    /// Reserved bits are not zero.
    pub const RESERVED: Self = Self(1);
    /// `fscod` is the reserved code 3.
    pub const SAMPLE_RATE: Self = Self(2);
    /// `bsid` is above 8 in a `dac3` record, or outside 11 to 16 in a `dec3` record.
    pub const BSID: Self = Self(4);
    /// `bit_rate_code` of a `dac3` record is above 18.
    pub const BIT_RATE: Self = Self(8);
    /// The set as bits, one for each constant.
    pub const fn bits(self) -> u8 {
        self.0
    }
    /// Whether no issue was found.
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
    /// Whether every issue of `issues` is in the set.
    pub const fn contains(self, issues: Self) -> bool {
        self.0 & issues.0 == issues.0
    }
}

/// The 24 bits of a `dac3` record. Every field reads as coded, reserved values
/// included.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Dac3Fields {
    raw: [u8; 3],
}

impl Dac3Fields {
    const fn word(self) -> u32 {
        u32::from_be_bytes([0, self.raw[0], self.raw[1], self.raw[2]])
    }
    /// `fscod`, the sample rate code: 0 for 48 kHz, 1 for 44.1 kHz, 2 for 32 kHz,
    /// 3 reserved.
    pub const fn fscod(self) -> u8 {
        (self.word() >> 22) as u8
    }
    /// `bsid`, 5 bits; AC-3 uses 0 to 8.
    pub const fn bsid(self) -> u8 {
        ((self.word() >> 17) & 31) as u8
    }
    /// `bsmod`, the bit stream mode: 3 bits.
    pub const fn bsmod(self) -> u8 {
        ((self.word() >> 14) & 7) as u8
    }
    /// `acmod`, the audio coding mode: 3 bits.
    pub const fn acmod(self) -> u8 {
        ((self.word() >> 11) & 7) as u8
    }
    /// `lfeon`: whether the stream codes a low-frequency effects channel.
    pub const fn lfe_on(self) -> bool {
        self.word() & 1024 != 0
    }
    /// `bit_rate_code`, 5 bits: the index of the nominal bit rate, from 0 for
    /// 32 kbit/s to 18 for 640 kbit/s; 19 to 31 are reserved.
    pub const fn bit_rate_code(self) -> u8 {
        ((self.word() >> 5) & 31) as u8
    }
    /// The five reserved bits that end the record; 0 in a conforming record.
    pub const fn reserved_bits(self) -> u8 {
        (self.word() & 31) as u8
    }
    /// The sample rate that `fscod` names, in Hz. `None` for the reserved code and
    /// for a `bsid` above 8.
    pub fn sample_rate_hz(self) -> Option<u32> {
        if self.bsid() > 8 {
            return None;
        }
        [48000, 44100, 32000]
            .get(usize::from(self.fscod()))
            .copied()
    }
    /// The reserved and unsupported values among the fields, as
    /// [`Ac3ConfigIssues`] bits.
    pub fn syntax_issues(self) -> Ac3ConfigIssues {
        Ac3ConfigIssues(
            u8::from(self.reserved_bits() != 0)
                | (u8::from(self.fscod() == 3) << 1)
                | (u8::from(self.bsid() > 8) << 2)
                | (u8::from(self.bit_rate_code() > 18) << 3),
        )
    }
}

/// A `dac3` record: its bytes as supplied and the fields they code.
#[derive(Clone, Debug)]
pub struct Dac3Configuration {
    raw: Bytes,
    fields: Dac3Fields,
    source: SourceId,
    generation: u64,
}

impl Dac3Configuration {
    /// The record's three bytes, sharing the allocation the parser was given.
    pub fn raw_record(&self) -> &Bytes {
        &self.raw
    }
    /// The record's fields, as coded.
    pub const fn fields(&self) -> Dac3Fields {
        self.fields
    }
    /// The source the parser was created for.
    pub const fn source(&self) -> SourceId {
        self.source
    }
    /// The generation of the parser that read the record: a number its pool gives
    /// to no other parser or reader.
    pub const fn generation(&self) -> u64 {
        self.generation
    }
}

/// One independent substream entry of a `dec3` record: three bytes, or four when
/// it declares dependent substreams. Every field reads as coded, reserved values
/// included.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Dec3Substream {
    raw: [u8; 4],
    width: u8,
    offset: usize,
}

impl Dec3Substream {
    const EMPTY: Self = Self {
        raw: [0; 4],
        width: 3,
        offset: 0,
    };
    /// The entry's bytes: three, or four when `num_dep_sub` is not 0.
    pub fn raw_bytes(&self) -> &[u8] {
        &self.raw[..usize::from(self.width)]
    }
    /// `fscod`, the sample rate code: 0 for 48 kHz, 1 for 44.1 kHz, 2 for 32 kHz,
    /// 3 reserved.
    pub const fn fscod(self) -> u8 {
        self.raw[0] >> 6
    }
    /// `bsid`, 5 bits; E-AC-3 uses 11 to 16.
    pub const fn bsid(self) -> u8 {
        (self.raw[0] >> 1) & 31
    }
    /// The reserved bit after `bsid`; 0 in a conforming record.
    pub const fn reserved_one_bit(self) -> u8 {
        self.raw[0] & 1
    }
    /// `asvc`: whether the substream is an associated service.
    pub const fn asvc(self) -> bool {
        self.raw[1] & 128 != 0
    }
    /// `bsmod`, the bit stream mode: 3 bits.
    pub const fn bsmod(self) -> u8 {
        (self.raw[1] >> 4) & 7
    }
    /// `acmod`, the audio coding mode: 3 bits.
    pub const fn acmod(self) -> u8 {
        (self.raw[1] >> 1) & 7
    }
    /// `lfeon`: whether the substream codes a low-frequency effects channel.
    pub const fn lfe_on(self) -> bool {
        self.raw[1] & 1 != 0
    }
    /// The three reserved bits before `num_dep_sub`; 0 in a conforming record.
    pub const fn reserved_three_bits(self) -> u8 {
        self.raw[2] >> 5
    }
    /// Raw four-bit num_dep_sub, not an observed or validated stream count.
    /// ETSI F.6.2.12 defines it from a dependent substream ID.
    pub const fn num_dependent(self) -> u8 {
        (self.raw[2] >> 1) & 15
    }
    /// `chan_loc`, 9 bits: the channel locations of the dependent substreams.
    /// `None` when `num_dep_sub` is 0.
    pub const fn channel_location(self) -> Option<u16> {
        if self.num_dependent() == 0 {
            None
        } else {
            Some(((self.raw[2] & 1) as u16) << 8 | self.raw[3] as u16)
        }
    }
    /// The reserved bit that takes the place of `chan_loc` when `num_dep_sub` is
    /// 0; `None` otherwise.
    pub const fn no_dependent_reserved_bit(self) -> Option<u8> {
        if self.num_dependent() == 0 {
            Some(self.raw[2] & 1)
        } else {
            None
        }
    }
    /// The sample rate that `fscod` names, in Hz; `None` for the reserved code 3. The
    /// record has no `fscod2`, so the rate of a reduced-rate frame is not inferred.
    pub fn sample_rate_hz(self) -> Option<u32> {
        if !(11..=16).contains(&self.bsid()) {
            return None;
        }
        [48000, 44100, 32000]
            .get(usize::from(self.fscod()))
            .copied()
    }
    /// The reserved and unsupported values among the fields, as
    /// [`Ac3ConfigIssues`] bits.
    pub fn syntax_issues(self) -> Ac3ConfigIssues {
        Ac3ConfigIssues(
            u8::from(
                self.reserved_one_bit() != 0
                    || self.reserved_three_bits() != 0
                    || self
                        .no_dependent_reserved_bit()
                        .is_some_and(|value| value != 0),
            ) | (u8::from(self.fscod() == 3) << 1)
                | (u8::from(!(11..=16).contains(&self.bsid())) << 2),
        )
    }
}

/// A `dec3` record: its bytes as supplied, `data_rate` and one entry for each
/// independent substream.
#[derive(Clone, Debug)]
pub struct Dec3Configuration {
    raw: Bytes,
    data_rate: u16,
    entries: [Dec3Substream; 8],
    count: u8,
    tail_offset: usize,
    source: SourceId,
    generation: u64,
}

impl Dec3Configuration {
    /// The whole record, sharing the allocation the parser was given.
    pub fn raw_record(&self) -> &Bytes {
        &self.raw
    }
    /// `data_rate`, 13 bits: the data rate of the stream in kbit/s, as coded.
    pub const fn data_rate_kbps(&self) -> u16 {
        self.data_rate
    }
    /// The independent substream entries in record order: `num_ind_sub + 1` of
    /// them, 1 to 8.
    pub fn substreams(&self) -> &[Dec3Substream] {
        &self.entries[..usize::from(self.count)]
    }
    /// The source the parser was created for.
    pub const fn source(&self) -> SourceId {
        self.source
    }
    /// The generation of the parser that read the record: a number its pool gives
    /// to no other parser or reader.
    pub const fn generation(&self) -> u64 {
        self.generation
    }
    /// The bytes after the last entry, uninterpreted and sharing the record's
    /// allocation; empty when the record ends with its entries. Never fails: the range
    /// lies inside the record.
    pub fn trailing_reserved_bytes(&self) -> Result<Bytes> {
        self.raw.slice(self.tail_offset..self.raw.len())
    }
    /// The bytes of entry `index` of [`substreams`](Self::substreams), sharing the
    /// record's allocation. Fails when `index` is not below the number of entries.
    pub fn substream_bytes(&self, index: usize) -> Result<Bytes> {
        let entry = self
            .substreams()
            .get(index)
            .ok_or(Error::Invalid("dec3 substream index"))?;
        self.raw.slice(
            entry.offset
                ..entry
                    .offset
                    .checked_add(usize::from(entry.width))
                    .ok_or(Error::Overflow)?,
        )
    }
    /// The issues of all entries together, as [`Ac3ConfigIssues`] bits.
    pub fn syntax_issues(&self) -> Ac3ConfigIssues {
        Ac3ConfigIssues(
            self.substreams()
                .iter()
                .fold(0, |issues, entry| issues | entry.syntax_issues().bits()),
        )
    }
}

/// The record an [`Ac3ConfigParser`] read.
#[derive(Clone, Debug)]
pub enum Ac3Configuration {
    /// A `dac3` record.
    Dac3(Dac3Configuration),
    /// A `dec3` record.
    Dec3(Dec3Configuration),
}

impl Ac3Configuration {
    /// The whole record, sharing the allocation the parser was given.
    pub fn raw_record(&self) -> &Bytes {
        match self {
            Self::Dac3(value) => value.raw_record(),
            Self::Dec3(value) => value.raw_record(),
        }
    }
    /// The source the parser was created for.
    pub fn source(&self) -> SourceId {
        match self {
            Self::Dac3(value) => value.source(),
            Self::Dec3(value) => value.source(),
        }
    }
}

/// What the bytes being read are.
enum Phase {
    Dac3,
    /// `data_rate` and `num_ind_sub`.
    Dec3Header,
    /// The substream entries; the record is complete once `count` of them are read.
    Entries {
        data_rate: u16,
        count: u8,
        entries: [Dec3Substream; 8],
        completed: u8,
        offset: usize,
    },
}

/// Parses a complete `dac3` or `dec3` box payload charged to the parser's pool. The
/// result shares the record's bytes, stores at most eight substream entries inline,
/// and keeps the trailing reserved bytes of a `dec3` record uninterpreted.
pub struct Ac3ConfigParser {
    state: State,
    identity: SourceId,
    generation: u64,
    limits: Ac3ConfigLimits,
}

/// Where a parse stands. The record and cursor are dropped when parsing ends.
#[allow(
    clippy::large_enum_variant,
    reason = "one per parser, which holds it for its whole life"
)]
enum State {
    Reading(Read),
    Complete,
    Failed(Error),
}

/// The record, and the bytes of the current phase read so far.
struct Read {
    source: Bytes,
    cursor: InputCursor,
    phase: Phase,
    scratch: [u8; 4],
    used: usize,
}

impl Read {
    /// How many bytes the current phase takes, as far as those read show.
    fn need(&self) -> usize {
        match &self.phase {
            Phase::Dac3 => 3,
            Phase::Dec3Header => 2,
            Phase::Entries {
                count, completed, ..
            } if completed == count => 0,
            Phase::Entries { .. } => usize::from(self.entry().width),
        }
    }
    /// The entry in `scratch`, which has a fourth byte when its third declares
    /// dependent substreams.
    fn entry(&self) -> Dec3Substream {
        let mut entry = Dec3Substream {
            raw: self.scratch,
            width: 3,
            offset: 0,
        };
        if self.used >= 3 && entry.num_dependent() != 0 {
            entry.width = 4;
        }
        entry
    }
}

impl std::fmt::Debug for Ac3ConfigParser {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let failure = match self.state {
            State::Failed(error) => Some(error),
            State::Reading(_) | State::Complete => None,
        };
        formatter
            .debug_struct("Ac3ConfigParser")
            .field("source", &self.identity)
            .field("generation", &self.generation)
            .field("limits", &self.limits)
            .field("complete", &matches!(self.state, State::Complete))
            .field("failure", &failure)
            .finish_non_exhaustive()
    }
}

impl Ac3ConfigParser {
    /// A parser of `record`, the complete payload of the box that `kind` names.
    /// `source` only labels the result. Fails when `maximum_independent_substreams` is
    /// not 1 to 8 or another limit is zero; when `record` is not charged to `pool`, is
    /// longer than `maximum_record_bytes`, or is shorter than three bytes (`dac3`) or
    /// two (`dec3`).
    pub fn new(
        pool: &Budget,
        source: SourceId,
        record: Bytes,
        kind: Ac3ConfigKind,
        limits: Ac3ConfigLimits,
    ) -> Result<Self> {
        if !(1..=8).contains(&limits.maximum_independent_substreams) {
            return Err(Error::Invalid("audio independent substream policy"));
        }
        record_input::check_record(
            pool,
            &record,
            if kind == Ac3ConfigKind::Dac3 { 3 } else { 2 },
            limits.maximum_record_bytes,
        )?;
        let cursor = record_input::cursor(pool, source, &record, limits.maximum_input_window)?;
        let generation = cursor.generation();
        Ok(Self {
            state: State::Reading(Read {
                source: record,
                cursor,
                phase: match kind {
                    Ac3ConfigKind::Dac3 => Phase::Dac3,
                    Ac3ConfigKind::Dec3 => Phase::Dec3Header,
                },
                scratch: [0; 4],
                used: 0,
            }),
            identity: source,
            generation,
            limits,
        })
    }
    /// Advances by at most the work left in `work`, and returns the record once it is
    /// read. Fails when a `dac3` record is longer than three bytes, a `dec3` record
    /// declares more independent substreams than the limit or ends inside an entry, or
    /// `cancel` is set. Every later call returns the same error.
    pub fn step(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<BuildStep<Ac3Configuration>> {
        if let State::Failed(error) = self.state {
            return Err(error);
        }
        if cancel.load(Ordering::Relaxed) {
            self.state = State::Failed(Error::Cancelled);
            return Err(Error::Cancelled);
        }
        let result = self.read(work, cancel);
        if let Err(error) = result {
            self.state = State::Failed(error);
        }
        result
    }
    fn read(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<BuildStep<Ac3Configuration>> {
        let State::Reading(read) = &mut self.state else {
            return Ok(BuildStep::Complete);
        };
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            let need = read.need();
            if read.used < need {
                let target = &mut read.scratch[read.used..need];
                match read.cursor.read_into(target, work, cancel)? {
                    Step::Ready(count) => {
                        read.used = read.used.checked_add(count).ok_or(Error::Overflow)?;
                    }
                    Step::Yield => return Ok(BuildStep::Yield),
                    Step::End(_) => return Err(Error::Truncated),
                    Step::NeedInput(request) => {
                        match record_input::window(&read.source, &request)? {
                            Some(window) => read.cursor.provide(&window)?,
                            None => read.cursor.finish(request.source, request.token)?,
                        }
                    }
                }
                continue;
            }
            if !work.try_charge(1) {
                return Ok(BuildStep::Yield);
            }
            let [first, second, third, _] = read.scratch;
            let entry = read.entry();
            let configuration = match &mut read.phase {
                Phase::Dac3 => {
                    if read.source.len() != 3 {
                        return Err(Error::Invalid("extra dac3 record bytes"));
                    }
                    Ac3Configuration::Dac3(Dac3Configuration {
                        raw: read.source.clone(),
                        fields: Dac3Fields {
                            raw: [first, second, third],
                        },
                        source: self.identity,
                        generation: self.generation,
                    })
                }
                Phase::Dec3Header => {
                    let word = u16::from_be_bytes([first, second]);
                    let count = (word & 7) as u8 + 1;
                    if count > self.limits.maximum_independent_substreams {
                        return Err(Error::Policy("E-AC-3 independent substream count"));
                    }
                    read.phase = Phase::Entries {
                        data_rate: word >> 3,
                        count,
                        entries: [Dec3Substream::EMPTY; 8],
                        completed: 0,
                        offset: 2,
                    };
                    read.scratch = [0; 4];
                    read.used = 0;
                    continue;
                }
                Phase::Entries {
                    count,
                    entries,
                    completed,
                    offset,
                    ..
                } if *completed < *count => {
                    entries[usize::from(*completed)] = Dec3Substream {
                        offset: *offset,
                        ..entry
                    };
                    *completed += 1;
                    *offset += usize::from(entry.width);
                    read.scratch = [0; 4];
                    read.used = 0;
                    continue;
                }
                &mut Phase::Entries {
                    data_rate,
                    count,
                    entries,
                    offset,
                    ..
                } => Ac3Configuration::Dec3(Dec3Configuration {
                    raw: read.source.clone(),
                    data_rate,
                    entries,
                    count,
                    tail_offset: offset,
                    source: self.identity,
                    generation: self.generation,
                }),
            };
            self.state = State::Complete;
            return Ok(BuildStep::Ready(configuration));
        }
    }
}
