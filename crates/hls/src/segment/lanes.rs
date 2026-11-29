use super::HlsSegmentLimits;
use crate::{
    aac::{HlsAac, HlsAacFrame, MAXIMUM_ADTS_BYTES},
    avc::{AvcRaster, AvcTsAccessUnit, AvcTsClock, AvcTsReader},
    dolby::HlsDolby,
    hevc::{HlsHevc, HlsHevcPicture},
};
use std::sync::atomic::AtomicBool;
use triergon_core::{Budget, Bytes, Error, Result, Time, WorkBudget};
use triergon_mpegts::{
    AssemblyStep,
    compat::pes::{Carriage, DemuxPacket, DemuxTimeView, RegisteredCarriage, SpentLists},
};
use triergon_playback::compat::pes::AdmittedCarriage;

#[derive(Debug)]
enum Picture {
    Avc(AvcTsAccessUnit),
    Hevc(HlsHevcPicture),
}

/// One AVC or HEVC picture of a media segment: an Annex B access unit, with any
/// parameter sets its decoder needs inserted. It has no `PacketInfo` view, because
/// an HEVC picture is several slices of the reader's input: [`Self::contiguous_feed`]
/// gives a decoder the unit as one buffer, and [`Self::clock`] its PES times.
#[derive(Debug)]
pub struct HlsMediaVideoUnit(Picture);

impl HlsMediaVideoUnit {
    /// The PES timestamps of the picture.
    pub fn clock(&self) -> Option<AvcTsClock> {
        match &self.0 {
            Picture::Avc(unit) => unit.clock,
            Picture::Hevc(unit) => unit.clock,
        }
    }

    /// Whether the picture is an AVC IDR or an HEVC random access point.
    pub fn random_access(&self) -> bool {
        match &self.0 {
            Picture::Avc(unit) => unit.idr,
            Picture::Hevc(unit) => unit.random_access,
        }
    }

    /// Borrow the complete Annex B feed, including inserted parameter sets.
    pub fn feed_spans(&self) -> impl Iterator<Item = &[u8]> {
        let (avc, hevc) = match &self.0 {
            Picture::Avc(unit) => (Some(unit), None),
            Picture::Hevc(unit) => (None, Some(unit)),
        };
        avc.into_iter()
            .flat_map(AvcTsAccessUnit::feed_spans)
            .chain(hevc.into_iter().flat_map(HlsHevcPicture::feed_spans))
    }

    /// The Annex B feed as one buffer, shared with the unit when nothing is inserted.
    /// Fails with `ForeignPool` when the unit is not charged to `pool`.
    pub fn contiguous_feed(&self, pool: &Budget) -> Result<Bytes> {
        match &self.0 {
            Picture::Avc(unit) => unit.contiguous_feed(pool),
            Picture::Hevc(unit) => unit.contiguous_feed(pool),
        }
    }
    /// The source AVC access unit, if this is an AVC picture.
    pub fn avc(&self) -> Option<&AvcTsAccessUnit> {
        match &self.0 {
            Picture::Avc(unit) => Some(unit),
            Picture::Hevc(_) => None,
        }
    }

    /// The decoded picture's raster.
    pub fn raster(&self) -> AvcRaster {
        match &self.0 {
            Picture::Avc(unit) => unit.raster,
            Picture::Hevc(unit) => unit.raster,
        }
    }

    pub(super) fn pts90(&self) -> Option<i64> {
        self.clock().and_then(|clock| clock.pts90)
    }

    pub(super) fn bytes(&self) -> usize {
        match &self.0 {
            Picture::Avc(unit) => unit.feed_spans().map(<[u8]>::len).sum(),
            Picture::Hevc(unit) => unit.feed_size(),
        }
    }
}

#[expect(
    clippy::large_enum_variant,
    reason = "the HEVC assembler is held inline: a segment reader owns one and boxing it adds an uncharged allocation"
)]
pub(super) enum VideoAssembler {
    Avc(AvcTsReader),
    Hevc(HlsHevc),
}

impl VideoAssembler {
    pub(super) fn bind(
        pool: &Budget,
        config: AdmittedCarriage,
        limits: HlsSegmentLimits,
    ) -> Result<Self> {
        match config.carriage {
            Carriage::Registered(RegisteredCarriage::Avc) => {
                AvcTsReader::new(pool, config, limits.avc).map(Self::Avc)
            }
            Carriage::Registered(RegisteredCarriage::Hevc) => {
                HlsHevc::new(pool, config, limits.avc).map(Self::Hevc)
            }
            _ => Err(Error::Unsupported("HLS video carriage")),
        }
    }

    pub(super) fn push(
        &mut self,
        packet: &mut Option<DemuxPacket>,
        clock: DemuxTimeView,
    ) -> Result<bool> {
        match self {
            Self::Avc(reader) => reader.push(packet, &clock),
            Self::Hevc(reader) => reader.push(packet, clock),
        }
    }

    pub(super) fn finish(&mut self) {
        match self {
            Self::Avc(reader) => reader.finish(),
            Self::Hevc(reader) => reader.finish(),
        }
    }

    pub(super) fn poll(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<AssemblyStep<HlsMediaVideoUnit>> {
        match self {
            Self::Avc(reader) => Ok(reader
                .step(work, cancel)?
                .map(|unit| HlsMediaVideoUnit(Picture::Avc(unit)))),
            Self::Hevc(reader) => Ok(reader
                .poll(work, cancel)?
                .map(|unit| HlsMediaVideoUnit(Picture::Hevc(unit)))),
        }
    }

    pub(super) fn take_spent(&mut self) -> SpentLists {
        match self {
            Self::Avc(reader) => reader.take_spent(),
            Self::Hevc(_) => SpentLists::default(),
        }
    }
}

/// Complete feed bytes and the exact audio frame clock before playlist mapping.
#[derive(Debug)]
pub struct HlsMediaAudioUnit {
    /// The complete ADTS frame or AC-3 or E-AC-3 syncframe.
    pub bytes: Bytes,
    /// The PES presentation time, on the first frame that starts after that PES's
    /// header.
    pub pts: Option<Time>,
    /// The PES decode time, on the same frame as `pts`.
    pub dts: Option<Time>,
    /// How long the frame plays: its sample count at the stream's sample rate.
    pub duration: Time,
}

/// One complete audio frame retained by a segment.
#[derive(Debug)]
pub enum HlsSegmentAudioUnit {
    /// An ADTS AAC frame.
    Aac(HlsAacFrame),
    /// An AC-3 or E-AC-3 syncframe.
    Dolby(HlsMediaAudioUnit),
}

impl HlsSegmentAudioUnit {
    /// Complete decoder feed bytes for this frame.
    pub fn bytes(&self) -> &Bytes {
        match self {
            Self::Aac(frame) => &frame.bytes,
            Self::Dolby(frame) => &frame.bytes,
        }
    }

    /// Original PES presentation and decode times, and the duration of this frame.
    pub fn clock_facts(&self) -> (Option<Time>, Option<Time>, Time) {
        match self {
            Self::Aac(frame) => (frame.pts, frame.dts, frame.duration),
            Self::Dolby(frame) => (frame.pts, frame.dts, frame.duration),
        }
    }
}

pub(super) enum AudioAssembler {
    Aac(HlsAac),
    Dolby(HlsDolby),
}

impl AudioAssembler {
    pub(super) fn bind(pool: &Budget, config: AdmittedCarriage) -> Result<Self> {
        match config.carriage {
            Carriage::Registered(RegisteredCarriage::AacAdts) => {
                HlsAac::new(pool, config, MAXIMUM_ADTS_BYTES).map(Self::Aac)
            }
            Carriage::PrivateAudio(_) => HlsDolby::new(pool, config).map(Self::Dolby),
            _ => Err(Error::Unsupported("HLS audio carriage")),
        }
    }

    pub(super) fn push(
        &mut self,
        packet: &mut Option<DemuxPacket>,
        clock: DemuxTimeView,
    ) -> Result<bool> {
        match self {
            Self::Aac(reader) => reader.push(packet, &clock),
            Self::Dolby(reader) => reader.push(packet, clock),
        }
    }

    pub(super) fn finish(&mut self) {
        match self {
            Self::Aac(reader) => reader.finish(),
            Self::Dolby(reader) => reader.finish(),
        }
    }

    pub(super) fn poll(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<AssemblyStep<HlsSegmentAudioUnit>> {
        match self {
            Self::Aac(reader) => Ok(reader.poll(work, cancel)?.map(HlsSegmentAudioUnit::Aac)),
            Self::Dolby(reader) => Ok(reader.poll(work, cancel)?.map(HlsSegmentAudioUnit::Dolby)),
        }
    }

    pub(super) fn take_spent(&mut self) -> SpentLists {
        match self {
            Self::Aac(reader) => reader.take_spent(),
            Self::Dolby(_) => SpentLists::default(),
        }
    }
}
