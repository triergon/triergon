//! QuickTime sound descriptions and PCM samples. [`SoundDescriptionV0`] reads the
//! version 0 fields, [`PcmDescription`] holds a PCM layout from versions 0 to 2, and
//! [`PcmSampleReader`] reads one sample as whole PCM frames. FFmpeg's grouping of samples
//! into packets is in [`compat::mov::pcm`](crate::compat::mov::pcm).
//!
//! Specification: Apple QuickTime File Format (sound sample descriptions, sound data).
mod pcm;

pub use pcm::PcmDescription;

use crate::{
    Sample,
    boxes::BoxView,
    fields,
    movie::{SampleDescription, TrackHeader},
    payload::{SampleReader, SourcePacket},
};
use std::{
    ops::Range,
    sync::atomic::{AtomicBool, Ordering},
};
use triergon_core::{Budget, Error, InputCursor, InputToken, Result, SourceId, Step, WorkBudget};

/// The fields of a version 0 QuickTime sound description as stored, whatever format they
/// describe. Version 1 and 2 descriptions are refused.
#[derive(Clone, Debug)]
pub struct SoundDescriptionV0 {
    entry: SampleDescription,
    revision: u16,
    vendor: [u8; 4],
    channels: u16,
    sample_bits: u16,
    compression_id: i16,
    packet_size: u16,
    sample_rate_16_16: u32,
}
/// The four fields a QuickTime sound description version 1 adds, as stored. They
/// describe the codec's packets and never replace the sample table's durations,
/// timescale, sizes or sample boundaries.
#[derive(Clone, Debug)]
pub struct SoundV1Source {
    raw: BoxView,
    /// Uncompressed frames per compressed packet (`samplesPerPacket`).
    pub samples_per_packet: u32,
    /// Bytes per packet for a single channel (`bytesPerPacket`).
    pub bytes_per_packet: u32,
    /// Bytes per frame across all channels (`bytesPerFrame`).
    pub bytes_per_frame: u32,
    /// Bytes of one uncompressed sample (`bytesPerSample`).
    pub bytes_per_sample: u32,
}
impl SoundV1Source {
    pub(crate) fn parse(entry: &SampleDescription) -> Result<Self> {
        let b = sound_v1_payload(entry)?;
        Ok(Self {
            samples_per_packet: fields::u32_at(b, 28)?,
            bytes_per_packet: fields::u32_at(b, 32)?,
            bytes_per_frame: fields::u32_at(b, 36)?,
            bytes_per_sample: fields::u32_at(b, 40)?,
            raw: entry.raw().clone(),
        })
    }

    pub(crate) fn compression_id(&self) -> i16 {
        let b = self.raw.payload();
        i16::from_be_bytes([b[20], b[21]])
    }
}

pub(crate) const SOUND_V1_BYTES: usize = 44;

pub(crate) fn sound_v1_payload(entry: &SampleDescription) -> Result<&[u8]> {
    let body = entry.raw().payload();
    if fields::u16_at(body, 8)? != 1 {
        return Err(Error::Invalid("not sound description version1"));
    }
    fields::slice(body, 0, SOUND_V1_BYTES)
}

pub(crate) fn sound_v2_extensions(entry: &SampleDescription) -> Result<usize> {
    let raw = entry.raw();
    let body = raw.payload();
    fields::slice(body, 0, 64)?;
    // The version-2 sizeOfStructOnly includes the sample entry's box header.
    let extensions = usize::try_from(fields::u32_at(body, 28)?).map_err(|_| Error::Overflow)?;
    let offset = extensions
        .checked_sub(usize::from(raw.header().header_size))
        .filter(|&offset| offset >= 64)
        .ok_or(Error::Invalid("QuickTime sound extension offset"))?;
    fields::slice(body, 0, offset)?;
    let sample_rate = f64::from_bits(fields::u64_at(body, 32)?);
    if fields::u32_at(body, 16)? != 0x0003_0010
        || fields::u32_at(body, 20)? != 0xfffe_0000
        || fields::u32_at(body, 24)? != 65_536
        || fields::u32_at(body, 44)? != 0x7f00_0000
        || !sample_rate.is_finite()
        || sample_rate <= 0.0
        || fields::u32_at(body, 40)? == 0
    {
        return Err(Error::Invalid("QuickTime version-2 sound description"));
    }
    Ok(offset)
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum WaveChild {
    Format(Option<[u8; 4]>),
    Marker { zero: bool },
    Terminator { empty: bool },
    Other([u8; 4]),
}

impl WaveChild {
    pub(crate) fn read(raw: &BoxView) -> Self {
        match raw.header().kind {
            kind if kind == *b"frma" => Self::Format(raw.payload().try_into().ok()),
            kind if kind == *b"mp4a" => Self::Marker {
                zero: raw.payload() == [0; 4],
            },
            [0, 0, 0, 0] => Self::Terminator {
                empty: raw.payload().is_empty(),
            },
            kind => Self::Other(kind),
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct WaveFields {
    pub(crate) format: bool,
    pub(crate) marker: bool,
    pub(crate) terminator: bool,
}

/// A PCM sample format that [`PcmLayout`] supports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PcmEncoding {
    /// 8-bit unsigned samples, entry code `raw `.
    Unsigned8,
    /// 8-bit signed samples, entry code `twos`.
    Signed8,
    /// 16-bit signed big-endian samples, entry code `twos`.
    Signed16BigEndian,
}
/// A supported PCM layout; from [`SoundDescriptionV0::pcm_layout`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PcmLayout {
    encoding: PcmEncoding,
    channels: u16,
    frame_bytes: usize,
    sample_rate_16_16: u32,
}
impl PcmLayout {
    /// Byte encoding of each channel sample in an interleaved frame.
    pub fn encoding(self) -> PcmEncoding {
        self.encoding
    }
    /// Number of channels: 1 or 2.
    pub fn channels(self) -> u16 {
        self.channels
    }
    pub(crate) fn frame_bytes(self) -> usize {
        self.frame_bytes
    }
    /// Sample rate in Hz as a 16.16 fixed-point value; never zero.
    pub fn sample_rate_16_16(self) -> u32 {
        self.sample_rate_16_16
    }
}
impl SoundDescriptionV0 {
    /// Reads `entry` of the track whose header is `header`. The handler must be `soun`,
    /// since `raw ` is also a video entry code; `Error::Invalid` otherwise, and
    /// `Error::Unsupported` for a version 1 or 2 description.
    pub fn parse(header: &TrackHeader, entry: &SampleDescription) -> Result<Self> {
        Self::parse_prefix(header, entry, 0)
    }

    pub(crate) fn parse_prefix(
        header: &TrackHeader,
        entry: &SampleDescription,
        version: u16,
    ) -> Result<Self> {
        check_sound_description(header, entry)?;
        let body = entry.raw().payload();
        if fields::u16_at(body, 8)? != version {
            return Err(Error::Unsupported("QT sound description version1/2"));
        }
        fields::slice(body, 0, 28)?;
        Ok(Self {
            entry: entry.clone(),
            revision: fields::u16_at(body, 10)?,
            vendor: fields::fourcc(body, 12)?,
            channels: fields::u16_at(body, 16)?,
            sample_bits: fields::u16_at(body, 18)?,
            compression_id: i16::from_be_bytes(fields::u16_at(body, 20)?.to_be_bytes()),
            packet_size: fields::u16_at(body, 22)?,
            sample_rate_16_16: fields::u32_at(body, 24)?,
        })
    }
    /// The sample description it was read from.
    pub fn source(&self) -> &SampleDescription {
        &self.entry
    }
    /// Revision level field.
    pub fn revision(&self) -> u16 {
        self.revision
    }
    /// Four vendor bytes in wire order, including a possible all-zero code.
    pub fn vendor(&self) -> [u8; 4] {
        self.vendor
    }
    /// Number of channels, as stored.
    pub fn channels(&self) -> u16 {
        self.channels
    }
    /// Bits per sample, as stored.
    pub fn sample_bits(&self) -> u16 {
        self.sample_bits
    }
    /// Compression ID; 0 for uncompressed samples.
    pub fn compression_id(&self) -> i16 {
        self.compression_id
    }
    /// Packet size field; 0 for uncompressed samples.
    pub fn packet_size(&self) -> u16 {
        self.packet_size
    }
    /// Sample rate in Hz as a 16.16 fixed-point value, as stored.
    pub fn sample_rate_16_16(&self) -> u32 {
        self.sample_rate_16_16
    }
    /// Exact 16.16 numerator/denominator. It is not the track's media clock.
    pub fn sample_rate_fraction(&self) -> (u32, u32) {
        (self.sample_rate_16_16, 65536)
    }
    /// The PCM layout of an uncompressed mono or stereo entry of 8-bit `raw ` samples or
    /// of 8- or 16-bit `twos` samples. `Error::Unsupported` for anything else,
    /// `Error::Invalid` for a zero sample rate.
    pub fn pcm_layout(&self) -> Result<PcmLayout> {
        if self.compression_id != 0 || self.packet_size != 0 {
            return Err(Error::Unsupported("QT v0 compressed/nonzero packet layout"));
        }
        if !(1..=2).contains(&self.channels) {
            return Err(Error::Unsupported(
                "QT v0 PCM channel count other than 1 or 2",
            ));
        }
        if self.sample_rate_16_16 == 0 {
            return Err(Error::Invalid("QT PCM zero source sample rate"));
        }
        let (encoding, bytes) = match (&self.entry.format, self.sample_bits) {
            (b"raw ", 8) => (PcmEncoding::Unsigned8, 1_usize),
            (b"twos", 8) => (PcmEncoding::Signed8, 1_usize),
            (b"twos", 16) => (PcmEncoding::Signed16BigEndian, 2_usize),
            _ => {
                return Err(Error::Unsupported(
                    "QT v0 PCM other than 8-bit raw or 8- or 16-bit twos",
                ));
            }
        };
        Ok(PcmLayout {
            encoding,
            channels: self.channels,
            frame_bytes: usize::from(self.channels)
                .checked_mul(bytes)
                .ok_or(Error::Overflow)?,
            sample_rate_16_16: self.sample_rate_16_16,
        })
    }
}

pub(crate) fn check_sound_description(
    header: &TrackHeader,
    entry: &SampleDescription,
) -> Result<()> {
    if header.handler != *b"soun" || fields::fourcc(header.raw_hdlr.payload(), 8)? != header.handler
    {
        return Err(Error::Invalid("QT sound description needs sound handler"));
    }
    if entry.index == 0
        || entry.format != entry.raw().header().kind
        || entry.data_reference_index != fields::u16_at(entry.raw().payload(), 6)?
    {
        return Err(Error::Invalid(
            "QT sound entry fields differ from raw source",
        ));
    }
    Ok(())
}

/// One whole PCM sample with its description and layout; from [`PcmSampleReader`].
#[derive(Debug)]
pub struct PcmSourcePacket {
    packet: SourcePacket,
    description: SoundDescriptionV0,
    layout: PcmLayout,
    complete_frames: usize,
}
impl PcmSourcePacket {
    /// Source ordinal, absolute range and bytes of this sample's complete PCM frames.
    pub fn packet(&self) -> &SourcePacket {
        &self.packet
    }
    /// The version 0 description selected by this sample's `stsd` index.
    pub fn description(&self) -> &SoundDescriptionV0 {
        &self.description
    }
    /// Mono or stereo layout and the entry's sample rate in 16.16 fixed-point Hz.
    pub fn layout(&self) -> PcmLayout {
        self.layout
    }
    /// Number of PCM frames, one value per channel each, in the payload.
    pub fn complete_frames(&self) -> usize {
        self.complete_frames
    }
}

/// Reads one PCM sample of a [`SoundDescriptionV0`] track through [`SampleReader`]. A
/// failure other than backpressure is kept for later polls.
#[derive(Debug)]
pub struct PcmSampleReader {
    // A single read-state enum adds 0.138% on subtitle input.
    inner: Option<SampleReader>,
    description: Option<SoundDescriptionV0>,
    layout: PcmLayout,
    pool: Budget,
    source: SourceId,
    token: InputToken,
    position: u64,
    failed: Option<Error>,
}
impl PcmSampleReader {
    /// A reader for `sample`, inside `media`, as [`SampleReader::new`] checks it.
    /// `Error::Invalid` for a sample of another description or a size that is zero or not
    /// whole frames; `Error::ForeignPool` for a description stored in another budget.
    pub fn new(
        input: &mut InputCursor,
        description: SoundDescriptionV0,
        sample: Sample,
        media: Range<u64>,
        maximum_packet: usize,
    ) -> Result<Self> {
        if !description
            .source()
            .raw()
            .bytes()
            .belongs_to(input.budget())
        {
            return Err(Error::ForeignPool);
        }
        if sample.description_index != description.source().index {
            return Err(Error::Invalid("QT PCM source description mismatch"));
        }
        let layout = description.pcm_layout()?;
        let bytes = sample
            .range
            .end
            .checked_sub(sample.range.start)
            .ok_or(Error::Overflow)?;
        if bytes == 0
            || bytes % u64::try_from(layout.frame_bytes).map_err(|_| Error::Overflow)? != 0
        {
            return Err(Error::Invalid("QT PCM incomplete source frame"));
        }
        let inner = SampleReader::new(input, sample, media, maximum_packet)?;
        Ok(Self {
            inner: Some(inner),
            description: Some(description),
            layout,
            pool: input.budget().clone(),
            source: input.source(),
            token: input.token(),
            position: input.position(),
            failed: None,
        })
    }
    fn poison(&mut self, error: Error) -> Error {
        self.inner = None;
        self.description = None;
        self.failed = Some(error);
        error
    }
    /// One bounded step towards the [`PcmSourcePacket`]; `Error::Cancelled` once `cancel`
    /// is set.
    pub fn poll(
        &mut self,
        input: &mut InputCursor,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Step<PcmSourcePacket>> {
        if let Some(error) = self.failed {
            return Err(error);
        }
        match self.inner_poll(input, work, cancel) {
            Err(error @ Error::Backpressure { .. }) => Err(error),
            Err(error) => Err(self.poison(error)),
            step => step,
        }
    }
    fn inner_poll(
        &mut self,
        input: &mut InputCursor,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Step<PcmSourcePacket>> {
        if !input.budget().same_pool(&self.pool) {
            return Err(Error::ForeignPool);
        }
        if input.source() != self.source {
            return Err(Error::SourceMismatch);
        }
        let token = input.token();
        if token.generation() != self.token.generation() {
            return Err(Error::StaleGeneration {
                expected: self.token.generation(),
                received: token.generation(),
            });
        }
        if token != self.token {
            return Err(Error::StaleRequest {
                expected: self.token.request(),
                received: token.request(),
            });
        }
        if input.position() != self.position {
            return Err(Error::Invalid("QT PCM input moved outside reader"));
        }
        if cancel.load(Ordering::Relaxed) {
            return Err(Error::Cancelled);
        }
        input.read_into(&mut [], work, cancel)?;
        if work.remaining() == 0 {
            return Ok(Step::Yield);
        }
        let step = self
            .inner
            .as_mut()
            .ok_or(Error::Invalid("QT PCM source reader finished"))?
            .poll(input, work, cancel);
        self.position = input.position();
        match step? {
            Step::Ready(packet) => {
                let frames = packet.payload.len() / self.layout.frame_bytes;
                self.inner = None;
                Ok(Step::Ready(PcmSourcePacket {
                    packet,
                    layout: self.layout,
                    description: self
                        .description
                        .take()
                        .ok_or(Error::Invalid("QT PCM source description absent"))?,
                    complete_frames: frames,
                }))
            }
            Step::NeedInput(request) => Ok(Step::NeedInput(request)),
            Step::Yield => Ok(Step::Yield),
            Step::End(end) => Ok(Step::End(end)),
        }
    }
}
