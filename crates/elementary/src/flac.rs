//! Native FLAC (RFC 9639): the `fLaC` marker, metadata blocks, then frames.
//!
//! A frame runs to the next frame header whose CRC-8 holds and that continues the
//! stream; the frame's CRC-16 confirms the end, and a damaged frame ends at the next
//! header that numbers on from it. Metadata blocks are kept as opaque bytes up to the
//! retention limit, PADDING by its length only; STREAMINFO and SEEKTABLE are also
//! read. A stream without the marker starts at its first frame.
use crate::stream::Limits;
use crate::syntax::{
    FrameClock, Gap, Length, Plan, Prelude, Probe, SeekContext, Syntax, TrackFacts,
};
use triergon_bitstream::crc::Crc16A52;
use triergon_core::container::{CodecId, SeekMethod};
use triergon_core::{Budget, BudgetVec, Bytes, Error, Result};
use triergon_framing::flac::{self, FlacBlocking, FlacFrameHeader, FlacStreamInfo};

const SEEK_POINT_BYTES: usize = 18;

/// The kind of a metadata block (RFC 9639 section 8.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FlacBlockKind {
    /// STREAMINFO (type 0).
    StreamInfo,
    /// PADDING (type 1).
    Padding,
    /// APPLICATION (type 2).
    Application,
    /// SEEKTABLE (type 3).
    SeekTable,
    /// VORBIS_COMMENT (type 4).
    VorbisComment,
    /// CUESHEET (type 5).
    CueSheet,
    /// PICTURE (type 6).
    Picture,
    /// Types 7 to 126.
    Reserved(u8),
}

impl FlacBlockKind {
    fn from_code(code: u8) -> FlacBlockKind {
        match code {
            0 => FlacBlockKind::StreamInfo,
            1 => FlacBlockKind::Padding,
            2 => FlacBlockKind::Application,
            3 => FlacBlockKind::SeekTable,
            4 => FlacBlockKind::VorbisComment,
            5 => FlacBlockKind::CueSheet,
            6 => FlacBlockKind::Picture,
            other => FlacBlockKind::Reserved(other),
        }
    }
}

/// One metadata block.
#[derive(Clone, Debug)]
pub struct FlacMetadata {
    /// The block type.
    pub kind: FlacBlockKind,
    /// Body length in bytes.
    pub len: u32,
    /// The body, or `None` for PADDING and for blocks beyond the retention limit.
    pub body: Option<Bytes>,
}

/// A SEEKTABLE point.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FlacSeekPoint {
    /// First sample of the target frame.
    pub sample: u64,
    /// Offset of the target frame from the first frame.
    pub offset: u64,
    /// Samples in the target frame.
    pub samples: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Expect {
    Marker,
    Block,
    Body {
        kind: FlacBlockKind,
        len: u32,
        last: bool,
    },
    Frames,
}

/// Converts a coded frame or sample number to the first sample of its frame.
#[derive(Clone, Copy, Debug)]
#[allow(
    unreachable_pub,
    reason = "The sealed format trait names the FLAC clock type."
)]
pub struct FlacClock(u32);

impl FrameClock<FlacFrameHeader> for FlacClock {
    fn first_sample(self, header: &FlacFrameHeader) -> u64 {
        // The coded number is at most 36 bits and the block size at most 65536.
        header.number * u64::from(self.0)
    }
}

/// FLAC stream facts.
#[derive(Debug)]
pub struct Flac {
    expect: Expect,
    stream_info: Option<FlacStreamInfo>,
    first: Option<FlacFrameHeader>,
    metadata: BudgetVec<FlacMetadata>,
    seek_points: BudgetVec<FlacSeekPoint>,
    seek_point_limit: usize,
}

impl Flac {
    /// The STREAMINFO block, once read; `None` for a stream without the `fLaC` marker.
    pub fn stream_info(&self) -> Option<&FlacStreamInfo> {
        self.stream_info.as_ref()
    }
    /// The metadata blocks in source order.
    pub fn metadata(&self) -> &[FlacMetadata] {
        &self.metadata
    }
    /// SEEKTABLE points in order, placeholders left out.
    pub fn seek_points(&self) -> &[FlacSeekPoint] {
        &self.seek_points
    }

    fn finish_block(&mut self, body: Option<Bytes>) -> Result<()> {
        let Expect::Body { kind, len, last } = self.expect else {
            return Err(Error::Internal("FLAC metadata body out of place"));
        };
        match (kind, body.as_ref()) {
            (FlacBlockKind::StreamInfo, Some(bytes)) => {
                self.stream_info = Some(FlacStreamInfo::parse(bytes)?);
            }
            (FlacBlockKind::StreamInfo, None) => {
                return Err(Error::Invalid("FLAC STREAMINFO beyond the retention limit"));
            }
            (FlacBlockKind::SeekTable, Some(bytes)) if self.seek_points.is_empty() => {
                self.read_seek_table(bytes)?;
            }
            _ => {}
        }
        self.metadata
            .try_push(FlacMetadata { kind, len, body })
            .map_err(|pushed| pushed.error)?;
        self.expect = if last { Expect::Frames } else { Expect::Block };
        Ok(())
    }

    fn read_seek_table(&mut self, body: &[u8]) -> Result<()> {
        let points = body.chunks_exact(SEEK_POINT_BYTES);
        if points.len() > self.seek_point_limit {
            return Ok(());
        }
        for point in points {
            let sample = u64::from_be_bytes(point[..8].try_into().map_err(|_| Error::Truncated)?);
            if sample == u64::MAX {
                continue;
            }
            let entry = FlacSeekPoint {
                sample,
                offset: u64::from_be_bytes(point[8..16].try_into().map_err(|_| Error::Truncated)?),
                samples: u16::from_be_bytes([point[16], point[17]]),
            };
            self.seek_points
                .try_push(entry)
                .map_err(|pushed| pushed.error)?;
        }
        Ok(())
    }

    /// Whether a frame's coded number counts samples rather than frames (RFC 9639
    /// section 9.1.5): when the frame sets the blocking strategy bit, and in a stream
    /// written before that bit existed, whose STREAMINFO declares a range of block sizes
    /// while its frames leave the bit clear (Appendix B.1).
    fn numbers_samples(&self, header: &FlacFrameHeader) -> bool {
        header.blocking == FlacBlocking::Variable
            || self
                .stream_info
                .is_some_and(|info| info.min_block_size != info.max_block_size)
    }

    /// A fixed-block stream numbers its frames by the size of its first block.
    fn frame_samples(&self, header: &FlacFrameHeader) -> u64 {
        u64::from(
            self.first
                .map_or(header.block_size, |first| first.block_size),
        )
    }

    fn successor_number(&self, header: &FlacFrameHeader) -> u64 {
        header.number
            + if self.numbers_samples(header) {
                u64::from(header.block_size)
            } else {
                1
            }
    }
}

impl Syntax for Flac {
    type Header = FlacFrameHeader;
    type FrameClock = FlacClock;
    /// The longest frame header: sync and codes, a seven-byte number, two bytes each of
    /// block size and sample rate, and the CRC-8.
    const PROBE: usize = 16;
    const SYNC: u8 = 0xff;
    const GAP: Gap = Gap::AppendToPrevious;
    const CONFIRM: u8 = 1;
    const PREROLL: u32 = 0;

    fn new(budget: &Budget, limits: &Limits) -> Flac {
        Flac {
            expect: Expect::Marker,
            stream_info: None,
            first: None,
            metadata: BudgetVec::new(budget),
            seek_points: BudgetVec::new(budget),
            seek_point_limit: limits.seek_points,
        }
    }

    fn probe(&self, bytes: &[u8]) -> Probe<FlacFrameHeader> {
        match FlacFrameHeader::parse(bytes) {
            Ok(header) => Probe::Header(header),
            Err(Error::Truncated) => Probe::Short,
            Err(_) => Probe::Invalid,
        }
    }

    fn length(&self, header: &FlacFrameHeader) -> Length {
        // At least one byte of subframe and the CRC-16.
        Length::Search {
            minimum: header.len + 3,
        }
    }

    fn continues(&self, reference: &FlacFrameHeader, next: &FlacFrameHeader) -> bool {
        reference.blocking == next.blocking
    }

    fn numbers_on(&self, header: &FlacFrameHeader, next: &FlacFrameHeader) -> bool {
        next.number == self.successor_number(header)
    }

    fn follows_gap(&self, header: &FlacFrameHeader, next: &FlacFrameHeader) -> bool {
        next.number > self.successor_number(header)
    }

    fn max_frame_size(&self) -> Option<usize> {
        let size = self.stream_info?.max_frame_size as usize;
        (size != 0).then_some(size)
    }

    /// The CRC-16 of the whole frame, its footer included, leaves zero.
    fn checks(&self, frame: &[u8]) -> bool {
        Crc16A52::of(frame) == 0
    }

    fn samples(&self, header: &FlacFrameHeader) -> u32 {
        header.block_size
    }

    fn first_sample(&self, header: &FlacFrameHeader) -> Option<u64> {
        if self.numbers_samples(header) {
            Some(header.number)
        } else {
            header.number.checked_mul(self.frame_samples(header))
        }
    }

    fn prelude(&mut self, view: &[u8], at_end: bool) -> Result<Prelude> {
        Ok(match self.expect {
            Expect::Marker => match view.get(..4) {
                None if !at_end && b"fLaC".starts_with(view) => Prelude::Need(4),
                Some(b"fLaC") => {
                    self.expect = Expect::Block;
                    Prelude::Skip(4)
                }
                _ => {
                    self.expect = Expect::Frames;
                    Prelude::Done
                }
            },
            Expect::Block => {
                let Some(header) = view.get(..4) else {
                    return Ok(Prelude::Need(4));
                };
                let kind = FlacBlockKind::from_code(header[0] & 0x7f);
                let len = u32::from_be_bytes([0, header[1], header[2], header[3]]);
                let first = self.metadata.is_empty();
                match kind {
                    FlacBlockKind::Reserved(127) => {
                        return Err(Error::Invalid("forbidden FLAC metadata block type"));
                    }
                    FlacBlockKind::StreamInfo if !first => {
                        return Err(Error::Invalid("duplicate FLAC STREAMINFO"));
                    }
                    FlacBlockKind::StreamInfo if len != FlacStreamInfo::BYTES as u32 => {
                        return Err(if len < FlacStreamInfo::BYTES as u32 {
                            Error::Truncated
                        } else {
                            Error::Invalid("FLAC STREAMINFO block length")
                        });
                    }
                    FlacBlockKind::StreamInfo => {}
                    _ if first => {
                        return Err(Error::Invalid(
                            "FLAC first metadata block is not STREAMINFO",
                        ));
                    }
                    _ => {}
                }
                self.expect = Expect::Body {
                    kind,
                    len,
                    last: header[0] & 0x80 != 0,
                };
                Prelude::Skip(4)
            }
            Expect::Body { kind, len, .. } => {
                if kind == FlacBlockKind::Padding || len == 0 {
                    self.finish_block(None)?;
                    Prelude::Skip(u64::from(len))
                } else {
                    Prelude::Keep(u64::from(len))
                }
            }
            Expect::Frames => Prelude::Done,
        })
    }

    fn reserve_metadata(&mut self, len: usize) -> Result<()> {
        self.metadata.try_reserve(1)?;
        let points = len / SEEK_POINT_BYTES;
        if matches!(
            self.expect,
            Expect::Body {
                kind: FlacBlockKind::SeekTable,
                ..
            }
        ) && self.seek_points.is_empty()
            && points <= self.seek_point_limit
        {
            self.seek_points.try_reserve_exact(points)?;
        }
        Ok(())
    }

    fn keep(&mut self, bytes: Bytes) -> Result<()> {
        self.finish_block(Some(bytes))
    }

    fn omit(&mut self) -> Result<()> {
        self.finish_block(None)
    }

    fn adopt(&mut self, header: &FlacFrameHeader, budget: &Budget) -> Result<TrackFacts> {
        self.first = Some(*header);
        let mut configuration = BudgetVec::new(budget);
        let (sample_rate, channels, duration) = match self.stream_info {
            Some(info) => {
                let Some(body) = self.metadata.first().and_then(|block| block.body.as_ref()) else {
                    return Err(Error::Internal("FLAC STREAMINFO not kept"));
                };
                // The decoder reads the channel mask from the Vorbis comment, as FFmpeg's
                // demuxer does.
                let comment = self
                    .metadata
                    .iter()
                    .find(|block| block.kind == FlacBlockKind::VorbisComment)
                    .and_then(|block| block.body.as_ref());
                let last = if comment.is_some() { 0 } else { 0x80 };
                configuration.try_extend_from_slice(b"fLaC")?;
                configuration.try_extend_from_slice(&[last | flac::STREAMINFO, 0, 0, 34])?;
                configuration.try_extend_from_slice(body)?;
                if let Some(comment) = comment {
                    let len = u32::try_from(comment.len()).map_err(|_| Error::Overflow)?;
                    let [_, a, b, c] = len.to_be_bytes();
                    configuration.try_extend_from_slice(&[0x80 | flac::VORBIS_COMMENT, a, b, c])?;
                    configuration.try_extend_from_slice(comment)?;
                }
                (
                    info.sample_rate,
                    info.channels,
                    (info.total_samples != 0).then_some(info.total_samples),
                )
            }
            None => (
                header.sample_rate.ok_or(Error::Invalid(
                    "FLAC frame defers its rate to an absent STREAMINFO",
                ))?,
                header.channels.channels(),
                None,
            ),
        };
        if sample_rate == 0 {
            return Err(Error::Invalid("FLAC sample rate zero"));
        }
        Ok(TrackFacts {
            codec_tag: b"fLaC",
            codec: CodecId::Flac,
            sample_rate,
            channels: Some(channels),
            configuration,
            duration,
        })
    }

    fn plan_seek(&self, target: u64, context: SeekContext) -> Plan<Self::FrameClock> {
        let Some(first) = &self.first else {
            return Plan::Scan(context.audio_start);
        };
        let clock = FlacClock(if self.numbers_samples(first) {
            1
        } else {
            first.block_size
        });
        let points = self.seek_points();
        let offset = |point: &FlacSeekPoint| {
            context
                .audio_start
                .checked_add(point.offset)
                .filter(|&absolute| context.audio_end.is_none_or(|end| absolute < end))
        };
        let below = points.iter().enumerate().rev().find_map(|(index, point)| {
            if point.sample <= target {
                offset(point).map(|at| (index, (at, point.sample)))
            } else {
                None
            }
        });
        let low = below.map_or((context.audio_start, 0), |(_, low)| low);
        let next = below.map_or(0, |(index, _)| index + 1);
        let high = points[next..].iter().find_map(offset).or(context.audio_end);
        // Without an upper offset, read forward from the last usable seek point.
        let Some(high) = high.or_else(|| below.map(|_| low.0)) else {
            return Plan::Scan(context.audio_start);
        };
        Plan::Bisect {
            low,
            high,
            clock,
            method: if below.is_some() {
                SeekMethod::Index
            } else {
                SeekMethod::BoundedScan
            },
        }
    }

    fn reset(&mut self) {
        self.expect = Expect::Marker;
        self.stream_info = None;
        self.first = None;
        self.metadata.clear();
        self.seek_points.clear();
    }
}
