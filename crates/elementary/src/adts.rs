//! AAC in ADTS (ISO/IEC 13818-7 section 6.2, ISO/IEC 14496-3 1.A.2).
//!
//! Packets are whole ADTS frames, header and CRC included, as FFmpeg's demuxer
//! delivers them; [`triergon_core::container::CodecId::Aac`] covers both raw and ADTS
//! access units. Bytes between frames are dropped and a frame cut short by the end of
//! the input is still delivered, also as FFmpeg does.
use crate::stream::Limits;
use crate::syntax::{Gap, Length, Probe, Syntax, TrackFacts};
use triergon_core::container::CodecId;
use triergon_core::{Budget, BudgetVec, Result};
use triergon_framing::aac::{self, AacAdtsHeader};

/// ADTS stream facts.
#[derive(Debug)]
pub struct Adts {
    first: Option<AacAdtsHeader>,
}

/// A frame's wire header and its validated sample rate.
#[derive(Clone, Copy, Debug)]
#[allow(
    unreachable_pub,
    reason = "The sealed format trait names the header type."
)]
pub struct FrameHeader {
    wire: AacAdtsHeader,
    sample_rate: u32,
}

impl Adts {
    /// The first frame's header.
    pub fn header(&self) -> Option<&AacAdtsHeader> {
        self.first.as_ref()
    }
}

impl Syntax for Adts {
    type Header = FrameHeader;
    type FrameClock = std::convert::Infallible;
    const PROBE: usize = 7;
    const SYNC: u8 = 0xff;
    const GAP: Gap = Gap::Drop;
    const CONFIRM: u8 = 1;
    /// The first frame of a decode overlaps with nothing.
    const PREROLL: u32 = 1;
    // The least common multiple of the indexed ADTS sampling frequencies.
    const SEQUENCE_CLOCK_HZ: u64 = 28_224_000;

    fn new(_budget: &Budget, _limits: &Limits) -> Adts {
        Adts { first: None }
    }

    fn probe(&self, bytes: &[u8]) -> Probe<FrameHeader> {
        if bytes.len() < 7 {
            let sync = bytes.first().is_none_or(|&b| b == 0xff)
                && bytes.get(1).is_none_or(|&b| b & 0xf6 == 0xf0);
            return if sync { Probe::Short } else { Probe::Invalid };
        }
        let Ok(header) = aac::inspect_adts_header(bytes) else {
            return Probe::Invalid;
        };
        let header_bytes = if header.protection_absent() { 7 } else { 9 };
        if header.syncword() == 0xfff
            && header.layer() == 0
            && let Some(sample_rate) = header.coded_frequency_hz()
            && usize::from(header.frame_length()) > header_bytes
        {
            return Probe::Header(FrameHeader {
                wire: header,
                sample_rate,
            });
        }
        Probe::Invalid
    }

    fn length(&self, header: &FrameHeader) -> Length {
        Length::Known(usize::from(header.wire.frame_length()))
    }

    fn continues(&self, reference: &FrameHeader, next: &FrameHeader) -> bool {
        reference.wire.frequency_index() == next.wire.frequency_index()
            && reference.wire.mpeg2_id() == next.wire.mpeg2_id()
            && reference.wire.profile_code() == next.wire.profile_code()
            && reference.wire.channel_configuration() == next.wire.channel_configuration()
    }

    fn samples(&self, header: &FrameHeader) -> u32 {
        1024 * (u32::from(header.wire.raw_blocks_minus_one()) + 1)
    }

    fn ticks_per_sample(&self, header: &FrameHeader, clock_hz: u64) -> u32 {
        if clock_hz == Self::SEQUENCE_CLOCK_HZ {
            Self::SEQUENCE_CLOCK_HZ as u32 / header.sample_rate
        } else {
            1
        }
    }

    fn adopt(&mut self, header: &FrameHeader, budget: &Budget) -> Result<TrackFacts> {
        self.first.get_or_insert(header.wire);
        Ok(TrackFacts {
            codec_tag: b"adts",
            codec: CodecId::Aac,
            sample_rate: header.sample_rate,
            channels: header.wire.coded_channel_count(),
            configuration: BudgetVec::new(budget),
            duration: None,
        })
    }

    fn reset(&mut self) {
        self.first = None;
    }
}

impl crate::Format for Adts {}
