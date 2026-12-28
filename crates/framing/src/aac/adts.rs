//! ADTS: the header, complete AAC LC frames of one raw data block, and the writer
//! that wraps a raw access unit. Payload and CRC are kept as bytes, neither decoded
//! nor checked. No timing is derived.
use crate::retryable;
use crate::{
    BuildStep,
    aac::{AacAscFacts, AacSource, indexed_frequency},
};
use std::sync::atomic::{AtomicBool, Ordering};
use triergon_core::{Budget, BudgetVec, Bytes, Error, Result, WorkBudget};

mod carrier;
mod stream;
pub use carrier::{
    AacAdtsCarrier, AacAdtsCarrierBoundary, AacAdtsCarrierLimits, AacAdtsCarrierReader,
};
pub use stream::{AacAdtsStreamLimits, AacAdtsStreamReader};

fn validate_selected_header(h: AacAdtsHeader) -> Result<()> {
    if h.syncword() != 0xfff || h.layer() != 0 {
        return Err(Error::Invalid("ADTS sync/layer"));
    }
    if h.coded_frequency_hz().is_none() {
        return Err(Error::Invalid("ADTS sampling index"));
    }
    if h.profile_code() != 1 {
        return Err(Error::Unsupported("ADTS non-LC profile"));
    }
    if h.raw_blocks_minus_one() != 0 {
        return Err(Error::Unsupported("ADTS multiple raw-data-block layout"));
    }
    Ok(())
}

/// The seven bytes of `adts_fixed_header()` and `adts_variable_header()`. Nothing is
/// validated: every field reads as coded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AacAdtsHeader {
    prefix: [u8; 7],
}

impl AacAdtsHeader {
    /// The seven fixed and variable header bytes as coded, before any CRC.
    pub const fn raw_prefix(self) -> [u8; 7] {
        self.prefix
    }
    /// `syncword`, 12 bits; `0xfff` in a valid header.
    pub const fn syncword(self) -> u16 {
        ((self.prefix[0] as u16) << 4) | ((self.prefix[1] >> 4) as u16)
    }
    /// `ID`: set for MPEG-2 AAC, clear for MPEG-4.
    pub const fn mpeg2_id(self) -> bool {
        self.prefix[1] & 8 != 0
    }
    /// `layer`, 2 bits; 0 in a valid header.
    pub const fn layer(self) -> u8 {
        (self.prefix[1] >> 1) & 3
    }
    /// `protection_absent`: set when no CRC follows the header.
    pub const fn protection_absent(self) -> bool {
        self.prefix[1] & 1 != 0
    }
    /// `profile_ObjectType`, 2 bits: the audio object type minus one, so 1 for
    /// AAC LC.
    pub const fn profile_code(self) -> u8 {
        self.prefix[2] >> 6
    }
    /// The four-bit sampling frequency index, including reserved codes.
    pub const fn frequency_index(self) -> u8 {
        (self.prefix[2] >> 2) & 15
    }
    /// The private-use bit as coded. It has no effect on framing.
    pub const fn private_bit(self) -> bool {
        self.prefix[2] & 2 != 0
    }
    /// `channel_configuration`, 3 bits; 0 when the payload gives the layout in a
    /// program config element.
    pub const fn channel_configuration(self) -> u8 {
        ((self.prefix[2] & 1) << 2) | (self.prefix[3] >> 6)
    }
    /// Set when the header marks the stream as an original copy.
    pub const fn original_copy(self) -> bool {
        self.prefix[3] & 32 != 0
    }
    /// The coded home-use flag.
    pub const fn home(self) -> bool {
        self.prefix[3] & 16 != 0
    }
    /// This frame's one bit of the serial copyright identifier.
    pub const fn copyright_id_bit(self) -> bool {
        self.prefix[3] & 8 != 0
    }
    /// Set when this frame carries the first bit of the copyright identifier.
    pub const fn copyright_id_start(self) -> bool {
        self.prefix[3] & 4 != 0
    }
    /// `aac_frame_length`, 13 bits: bytes in the frame, header and CRC included.
    pub const fn frame_length(self) -> u16 {
        (((self.prefix[3] & 3) as u16) << 11)
            | ((self.prefix[4] as u16) << 3)
            | ((self.prefix[5] >> 5) as u16)
    }
    /// `adts_buffer_fullness`, 11 bits; `0x7ff` signals a variable bit rate.
    pub const fn buffer_fullness(self) -> u16 {
        (((self.prefix[5] & 31) as u16) << 6) | ((self.prefix[6] >> 2) as u16)
    }
    /// `number_of_raw_data_blocks_in_frame`, 2 bits: the raw data blocks in the
    /// frame minus one.
    pub const fn raw_blocks_minus_one(self) -> u8 {
        self.prefix[6] & 3
    }
    /// Bytes before the first raw data block. A protected frame carries a header
    /// CRC and, for each additional block, a two-byte block position.
    pub const fn header_bytes(self) -> usize {
        if self.protection_absent() {
            7
        } else {
            9 + 2 * self.raw_blocks_minus_one() as usize
        }
    }
    /// Bytes before the raw data block of a frame that holds one block: 7, or 9 when
    /// a CRC follows the header. `None` for a frame of several blocks: with a CRC
    /// such a frame has further error-check syntax, and no size is guessed for it.
    pub const fn single_block_header_bytes(self) -> Option<usize> {
        if self.raw_blocks_minus_one() != 0 {
            None
        } else if self.protection_absent() {
            Some(7)
        } else {
            Some(9)
        }
    }
    /// The sampling frequency in Hz that the index names; `None` for the indices 13
    /// to 15, which name none.
    pub fn coded_frequency_hz(self) -> Option<u32> {
        indexed_frequency(self.frequency_index())
    }
    /// Channels of the channel configuration: 1 to 6, and 8 for configuration 7.
    /// None for the PCE escape. SBR/PS/channel layout is not inferred.
    pub fn coded_channel_count(self) -> Option<u8> {
        match self.channel_configuration() {
            0 => None,
            1..=6 => Some(self.channel_configuration()),
            7 => Some(8),
            _ => None,
        }
    }
    /// Why the header is not that of an AAC LC frame of one raw data block with a
    /// payload, as a bit set; 0 when it is one. Bit 0: `syncword` is not `0xfff`.
    /// Bit 1: `layer` is not 0. Bit 2: the sampling frequency index names no
    /// frequency. Bit 3: the profile is not AAC LC. Bit 4: the frame holds several
    /// raw data blocks. Bit 5: `aac_frame_length` leaves no byte after the header
    /// and CRC of a single-block frame.
    pub fn selected_wire_issues(self) -> u32 {
        u32::from(self.syncword() != 0xfff)
            | (u32::from(self.layer() != 0) << 1)
            | (u32::from(self.coded_frequency_hz().is_none()) << 2)
            | (u32::from(self.profile_code() != 1) << 3)
            | (u32::from(self.raw_blocks_minus_one() != 0) << 4)
            | (u32::from(
                self.single_block_header_bytes()
                    .is_some_and(|n| usize::from(self.frame_length()) <= n),
            ) << 5)
    }
}

/// The ADTS header in the first seven bytes of `raw`, without validation: the fields of
/// a malformed header, or of one the frame readers refuse, stay readable. Fails when
/// `raw` holds fewer than seven bytes.
pub fn inspect_adts_header(raw: &[u8]) -> Result<AacAdtsHeader> {
    Ok(AacAdtsHeader {
        prefix: raw
            .get(..7)
            .ok_or(Error::Truncated)?
            .try_into()
            .map_err(|_| Error::Truncated)?,
    })
}

/// Reads and validates a seven-byte ADTS prefix. All profiles and block counts
/// are retained, including reserved sampling indices. Fails with `Truncated` for
/// a short prefix or `Invalid` for a wrong sync word, layer, or declared frame
/// length smaller than the header. The frame body may be absent.
#[inline]
pub fn parse_adts_header(raw: &[u8]) -> Result<AacAdtsHeader> {
    let header = inspect_adts_header(raw)?;
    if header.syncword() != 0xfff {
        return Err(Error::Invalid("ADTS syncword"));
    }
    if header.layer() != 0 {
        return Err(Error::Invalid("ADTS layer"));
    }
    if usize::from(header.frame_length()) < header.header_bytes() {
        return Err(Error::Invalid("ADTS frame length"));
    }
    Ok(header)
}

/// Finds the next plausible ADTS frame starting at or after `from`, returning
/// its offset and header. A candidate has an indexed rate. A complete frame
/// found after other bytes must end at another sync word, a recognized tag,
/// or within one byte of the end. A frame extending past the available bytes
/// is returned so its caller can report truncation.
pub fn find_adts_frame(data: &[u8], from: usize) -> Option<(usize, AacAdtsHeader)> {
    let suffix = data.get(from..)?;
    for (offset, prefix) in suffix.windows(7).enumerate() {
        let Ok(header) = parse_adts_header(prefix) else {
            continue;
        };
        if header.frequency_index() >= 13 {
            continue;
        }
        let end = offset.checked_add(usize::from(header.frame_length()));
        let tail = end.and_then(|end| suffix.get(end..));
        if offset == 0
            || tail.is_none_or(|tail| {
                tail.len() < 2
                    || (tail[0] == 0xff && tail[1] & 0xf6 == 0xf0)
                    || [b"TAG".as_slice(), b"ID3", b"APETAGEX"]
                        .into_iter()
                        .any(|tag| tail.starts_with(tag))
            })
        {
            return Some((from + offset, header));
        }
    }
    None
}

/// One complete ADTS frame of a single AAC LC raw data block, with the bytes it was
/// read from. The CRC and the payload are carried, not checked.
#[derive(Clone, Debug)]
pub struct AacAdtsFrame {
    raw: Bytes,
    payload: Bytes,
    source: AacSource,
    header: AacAdtsHeader,
    crc: Option<u16>,
}
impl AacAdtsFrame {
    fn from_envelope(raw: Bytes, source: AacSource, header: AacAdtsHeader) -> Result<Self> {
        let header_bytes = header
            .single_block_header_bytes()
            .ok_or(Error::Unsupported("ADTS block layout"))?;
        let crc = if header.protection_absent() {
            None
        } else {
            let bytes = raw.get(7..9).ok_or(Error::Truncated)?;
            Some(u16::from_be_bytes([bytes[0], bytes[1]]))
        };
        let payload = raw.slice(header_bytes..raw.len())?;
        Ok(Self {
            raw,
            payload,
            source,
            header,
            crc,
        })
    }

    /// The whole frame: header, CRC when present, and payload.
    pub fn source_bytes(&self) -> &Bytes {
        &self.raw
    }
    /// The raw data block: the bytes after the header and CRC, sharing the frame's
    /// allocation. It may be empty.
    pub fn payload_bytes(&self) -> &Bytes {
        &self.payload
    }
    /// Where the frame's header starts in its source.
    pub const fn source(&self) -> AacSource {
        self.source
    }
    /// The frame's header.
    pub const fn header(&self) -> AacAdtsHeader {
        self.header
    }
    /// The 16-bit `crc_check` that follows the header, as coded and not verified;
    /// `None` when `protection_absent` is set.
    pub const fn crc_word(&self) -> Option<u16> {
        self.crc
    }
}

enum ParsePhase {
    Header,
    Extent(AacAdtsHeader),
    Publish(AacAdtsHeader),
}

/// The buffer is held until the frame is returned.
enum ParseState {
    Parsing { raw: Bytes, phase: ParsePhase },
    Complete,
    Failed(Error),
}

/// Parses a buffer that holds exactly one ADTS frame of a single AAC LC raw data
/// block. The frame shares the buffer's bytes.
pub struct AacAdtsParser {
    source: AacSource,
    state: ParseState,
}
impl std::fmt::Debug for AacAdtsParser {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (header, failure) = match &self.state {
            ParseState::Parsing {
                phase: ParsePhase::Extent(header) | ParsePhase::Publish(header),
                ..
            } => (Some(*header), None),
            ParseState::Parsing { .. } | ParseState::Complete => (None, None),
            &ParseState::Failed(error) => (None, Some(error)),
        };
        formatter
            .debug_struct("AacAdtsParser")
            .field("source", &self.source)
            .field("header", &header)
            .field("failure", &failure)
            .finish_non_exhaustive()
    }
}
impl AacAdtsParser {
    /// A parser of `raw`, the frame that starts at `source`. Fails when `raw` is empty,
    /// longer than `maximum_frame_bytes` or charged to another pool than `pool`, when
    /// that limit is zero, or when the frame's end offset does not fit `u64`.
    pub fn new(
        pool: &Budget,
        source: AacSource,
        raw: Bytes,
        maximum_frame_bytes: usize,
    ) -> Result<Self> {
        crate::record_input::check_record(pool, &raw, 1, maximum_frame_bytes)?;
        source
            .offset
            .checked_add(u64::try_from(raw.len()).map_err(|_| Error::Overflow)?)
            .ok_or(Error::Overflow)?;
        Ok(Self {
            source,
            state: ParseState::Parsing {
                raw,
                phase: ParsePhase::Header,
            },
        })
    }
    /// Parses for as long as `work` lasts; the frame costs three units.
    ///
    /// Fails when the buffer ends before the header, the CRC or the declared frame
    /// length; when the syncword is not `0xfff`, the layer is not 0, the sampling
    /// frequency index names no frequency, the frame length is shorter than the header
    /// and CRC, or bytes follow the frame; when the profile is not AAC LC or the frame
    /// holds several raw data blocks; when `cancel` is set. The parser then returns the
    /// same error from every later call.
    pub fn step(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<BuildStep<AacAdtsFrame>> {
        if let ParseState::Failed(e) = self.state {
            return Err(e);
        }
        let result = self.advance(work, cancel);
        if let Err(e) = result {
            self.state = ParseState::Failed(e);
        }
        result
    }
    fn advance(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<BuildStep<AacAdtsFrame>> {
        loop {
            let ParseState::Parsing { raw, phase } = &mut self.state else {
                return Ok(BuildStep::Complete);
            };
            if cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            if !work.try_charge(1) {
                return Ok(BuildStep::Yield);
            }
            match *phase {
                ParsePhase::Header => {
                    let h = inspect_adts_header(raw.as_ref())?;
                    validate_selected_header(h)?;
                    *phase = ParsePhase::Extent(h);
                }
                ParsePhase::Extent(h) => {
                    let size = usize::from(h.frame_length());
                    let header_size = h
                        .single_block_header_bytes()
                        .ok_or(Error::Unsupported("ADTS block layout"))?;
                    if raw.len() < header_size {
                        return Err(Error::Truncated);
                    }
                    if size < header_size {
                        return Err(Error::Invalid("ADTS declared extent smaller than header"));
                    }
                    if size > raw.len() {
                        return Err(Error::Truncated);
                    }
                    if size < raw.len() {
                        return Err(Error::Invalid("trailing bytes after one ADTS frame"));
                    }
                    *phase = ParsePhase::Publish(h);
                }
                ParsePhase::Publish(header) => {
                    let frame = AacAdtsFrame::from_envelope(raw.clone(), self.source, header)?;
                    self.state = ParseState::Complete;
                    return Ok(BuildStep::Ready(frame));
                }
            }
        }
    }
}

/// The fields that [`AacAdtsWriter`] and
/// [`header_for_payload`](Self::header_for_payload) write into an ADTS header beside
/// the frame length. The others are fixed: layer 0, no CRC, profile AAC LC and one
/// raw data block in the frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AacAdtsParameters {
    /// `ID`: set for MPEG-2 AAC, clear for MPEG-4.
    pub mpeg2_id: bool,
    /// `sampling_frequency_index`: 0 to 12, an index that names a frequency.
    pub frequency_index: u8,
    /// Three-bit channel configuration. Zero signals an in-band program config element.
    pub channel_configuration: u8,
    /// `adts_buffer_fullness`, at most `0x7ff`, which signals a variable bit rate.
    pub buffer_fullness: u16,
    /// Application-defined bit copied to the header.
    pub private_bit: bool,
    /// Whether to mark the stream as an original copy.
    pub original_copy: bool,
    /// Home-use flag to write to the header.
    pub home: bool,
    /// One bit of the copyright identifier carried by this frame.
    pub copyright_id_bit: bool,
    /// Whether that bit starts the copyright identifier.
    pub copyright_id_start: bool,
}
impl AacAdtsParameters {
    /// MPEG-4 AAC LC parameters for an indexed sample rate and one to six channels.
    /// The buffer fullness is set for variable bitrate and optional flags are clear.
    /// An unknown sampling index or a channel count without an inferred layout is
    /// unsupported. Supply an explicit layout for channel configuration seven.
    pub fn from_lc_channels(frequency_index: u8, channels: u8) -> Result<Self> {
        if indexed_frequency(frequency_index).is_none() {
            return Err(Error::Unsupported("AAC-LC ADTS sampling frequency"));
        }
        if !(1..=6).contains(&channels) {
            return Err(Error::Unsupported("AAC-LC ADTS channel layout"));
        }
        Ok(Self::lc(frequency_index, channels))
    }

    /// The parameters for the AAC LC core of the configuration `f`: an MPEG-4 header
    /// with its sampling frequency index and channel configuration, buffer fullness
    /// `0x7ff` and the other bits clear.
    ///
    /// An ADTS header has no field for the SBR and PS signalling of the
    /// configuration, which is not carried over. Nothing checks that the access
    /// units carry SBR data, or the program config element that channel
    /// configuration 0 needs, in band.
    ///
    /// Fails when the core is not AAC LC, its frequency is coded as a 24-bit value, the
    /// channel configuration exceeds 7, `frameLengthFlag` is set or a `coreCoderDelay`
    /// is present.
    pub fn from_asc(f: AacAscFacts) -> Result<Self> {
        if f.core_object_type.code != 2 || f.core_frequency.index == 15 {
            return Err(Error::Unsupported(
                "ASC cannot be represented by selected indexed ADTS core",
            ));
        }
        if f.channel_configuration > 7 {
            return Err(Error::Unsupported(
                "ASC channel configuration does not fit ADTS",
            ));
        }
        if f.ga.frame_length_flag || f.ga.core_coder_delay.is_some() {
            return Err(Error::Unsupported(
                "ASC frame/core-dependency fields not advertised by ADTS header",
            ));
        }
        Ok(Self::lc(f.core_frequency.index, f.channel_configuration))
    }

    fn lc(frequency_index: u8, channel_configuration: u8) -> Self {
        Self {
            mpeg2_id: false,
            frequency_index,
            channel_configuration,
            buffer_fullness: 0x7ff,
            private_bit: false,
            original_copy: false,
            home: false,
            copyright_id_bit: false,
            copyright_id_start: false,
        }
    }

    /// Builds a header for an access unit the consumer already owns. The payload stays
    /// in its original storage. Fails when `frequency_index`, `channel_configuration`
    /// or `buffer_fullness` is out of range, or the frame of `payload_bytes` and the
    /// seven header bytes exceeds the 8191 bytes `aac_frame_length` can declare.
    pub fn header_for_payload(self, payload_bytes: usize) -> Result<[u8; 7]> {
        self.header(payload_bytes.checked_add(7).ok_or(Error::Overflow)?)
    }

    fn header(self, size: usize) -> Result<[u8; 7]> {
        if indexed_frequency(self.frequency_index).is_none()
            || self.channel_configuration > 7
            || self.buffer_fullness > 0x7ff
        {
            return Err(Error::Invalid(
                "ADTS output field does not fit selected wire contract",
            ));
        }
        if size > 8191 {
            return Err(Error::Limit {
                requested: size,
                maximum: 8191,
            });
        }
        Ok([
            0xff,
            0xf1 | (u8::from(self.mpeg2_id) << 3),
            0x40 | (self.frequency_index << 2)
                | (u8::from(self.private_bit) << 1)
                | (self.channel_configuration >> 2),
            ((self.channel_configuration & 3) << 6)
                | (u8::from(self.original_copy) << 5)
                | (u8::from(self.home) << 4)
                | (u8::from(self.copyright_id_bit) << 3)
                | (u8::from(self.copyright_id_start) << 2)
                | ((size >> 11) as u8),
            (size >> 3) as u8,
            ((size as u8 & 7) << 5) | ((self.buffer_fullness >> 6) as u8),
            (self.buffer_fullness as u8 & 63) << 2,
        ])
    }
}

/// One access unit wrapped in an ADTS frame by [`AacAdtsWriter`].
#[derive(Clone, Debug)]
pub struct AacAdtsOutput {
    bytes: Bytes,
    payload: Bytes,
    source: AacSource,
    header: AacAdtsHeader,
}
impl AacAdtsOutput {
    /// The frame: the seven header bytes, then the payload, in one allocation.
    pub fn bytes(&self) -> &Bytes {
        &self.bytes
    }
    /// Provenance of the original compressed access-unit payload. The emitted
    /// seven-byte header was constructed and is not a physical source header.
    pub const fn payload_source(&self) -> AacSource {
        self.source
    }
    /// The header the frame starts with.
    pub const fn constructed_header(&self) -> AacAdtsHeader {
        self.header
    }
    /// The payload after the seven-byte header, sharing the frame's allocation.
    pub fn payload_bytes(&self) -> &Bytes {
        &self.payload
    }
}

/// Wraps one raw AAC access unit in an ADTS frame: a seven-byte header, then a copy
/// of the payload, in a pool allocation of its own. The payload is a `Bytes` the writer
/// keeps, or a slice it borrows ([`from_slice`](Self::from_slice)).
#[derive(Debug)]
pub struct AacAdtsWriter<P = Bytes> {
    source: AacSource,
    header: [u8; 7],
    total: usize,
    state: WriteState<P>,
}

#[derive(Debug)]
enum WriteState<P> {
    Writing {
        output: BudgetVec<u8>,
        phase: WritePhase<P>,
    },
    Complete,
    Failed(Error),
}

#[derive(Debug)]
enum WritePhase<P> {
    Payload { input: P, progress: CopyProgress },
    Freeze,
}

#[derive(Debug)]
enum CopyProgress {
    Reserve,
    Copy,
}

impl AacAdtsWriter<Bytes> {
    /// A writer for `payload`, the access unit that starts at `source`, with a
    /// header of `params`.
    ///
    /// Fails when `payload` is charged to another pool than `pool`; when the frame,
    /// seven bytes longer than the payload, exceeds `maximum_output_bytes`, the 8191
    /// bytes `aac_frame_length` can declare, or what the pool can ever hold beside the
    /// payload; when a field of `params` is out of range; or when the payload's end
    /// offset does not fit `u64`.
    pub fn new(
        pool: &Budget,
        source: AacSource,
        payload: Bytes,
        params: AacAdtsParameters,
        maximum_output_bytes: usize,
    ) -> Result<Self> {
        if !payload.belongs_to(pool) {
            return Err(Error::ForeignPool);
        }
        let retained = payload.retained_storage_bytes();
        Self::create(
            pool,
            source,
            payload,
            retained,
            params,
            maximum_output_bytes,
        )
    }
}
impl<'a> AacAdtsWriter<&'a [u8]> {
    /// A writer for a `payload` the caller owns, which is not charged to `pool`. Fails as
    /// [`new`](AacAdtsWriter::new) does, except that no pool owns the payload.
    pub fn from_slice(
        pool: &Budget,
        source: AacSource,
        payload: &'a [u8],
        params: AacAdtsParameters,
        maximum_output_bytes: usize,
    ) -> Result<Self> {
        Self::create(pool, source, payload, 0, params, maximum_output_bytes)
    }
}
impl<P: AsRef<[u8]>> AacAdtsWriter<P> {
    /// `retained` is what the pool holds for `payload` while it is copied.
    fn create(
        pool: &Budget,
        source: AacSource,
        payload: P,
        retained: usize,
        params: AacAdtsParameters,
        maximum_output_bytes: usize,
    ) -> Result<Self> {
        let length = payload.as_ref().len();
        source
            .offset
            .checked_add(u64::try_from(length).map_err(|_| Error::Overflow)?)
            .ok_or(Error::Overflow)?;
        let total = length.checked_add(7).ok_or(Error::Overflow)?;
        if total > maximum_output_bytes {
            return Err(Error::Limit {
                requested: total,
                maximum: maximum_output_bytes,
            });
        }
        let header = params.header(total)?;
        let minimum = Budget::control_storage_bytes()
            .checked_add(retained)
            .and_then(|n| n.checked_add(total))
            .ok_or(Error::Overflow)?;
        if minimum > pool.limit() {
            return Err(Error::Limit {
                requested: minimum,
                maximum: pool.limit(),
            });
        }
        Ok(Self {
            source,
            header,
            total,
            state: WriteState::Writing {
                output: BudgetVec::new(pool),
                phase: WritePhase::Payload {
                    input: payload,
                    progress: CopyProgress::Reserve,
                },
            },
        })
    }
    /// Writes for as long as `work` lasts: one unit for the allocation, one per
    /// byte copied and one for the output. `cancel` is checked at least every 4096
    /// bytes.
    ///
    /// Fails when `cancel` is set: the writer then returns the same error from every
    /// later call. [`Error::Backpressure`] and [`Error::Allocation`] keep what is
    /// written, to be stepped again.
    pub fn step(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<BuildStep<AacAdtsOutput>> {
        if let WriteState::Failed(e) = self.state {
            return Err(e);
        }
        let result = self.advance(work, cancel);
        if let Err(e) = result
            && !retryable(e)
        {
            self.state = WriteState::Failed(e);
        }
        result
    }
    fn advance(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<BuildStep<AacAdtsOutput>> {
        let (output, phase) = match &mut self.state {
            WriteState::Writing { output, phase } => (output, phase),
            WriteState::Complete => return Ok(BuildStep::Complete),
            WriteState::Failed(error) => return Err(*error),
        };
        if cancel.load(Ordering::Relaxed) {
            return Err(Error::Cancelled);
        }
        if let WritePhase::Payload { input, progress } = phase {
            if matches!(progress, CopyProgress::Reserve) {
                if !work.try_charge(1) {
                    return Ok(BuildStep::Yield);
                }
                output.try_reserve_exact(self.total)?;
                *progress = CopyProgress::Copy;
            }
            while output.len() < self.total {
                if cancel.load(Ordering::Relaxed) {
                    return Err(Error::Cancelled);
                }
                let copied = output.len();
                let available = if copied < 7 {
                    7 - copied
                } else {
                    (self.total - copied).min(4096)
                };
                let count = usize::try_from(
                    work.take(u64::try_from(available).map_err(|_| Error::Overflow)?),
                )
                .map_err(|_| Error::Overflow)?;
                if count == 0 {
                    return Ok(BuildStep::Yield);
                }
                let bytes = if copied < 7 {
                    &self.header[copied..copied + count]
                } else {
                    let start = copied - 7;
                    &input.as_ref()[start..start + count]
                };
                output.try_extend_from_slice(bytes)?;
            }
            *phase = WritePhase::Freeze;
        }
        if !work.try_charge(1) {
            return Ok(BuildStep::Yield);
        }
        let bytes = crate::freeze_whole(output)?;
        let payload = bytes.slice(7..self.total)?;
        self.state = WriteState::Complete;
        Ok(BuildStep::Ready(AacAdtsOutput {
            bytes,
            payload,
            source: self.source,
            header: AacAdtsHeader {
                prefix: self.header,
            },
        }))
    }
}
