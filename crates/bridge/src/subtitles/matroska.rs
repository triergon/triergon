//! Matroska bitmap subtitle tracks: their packets for the PGS, DVD and DVB
//! receivers, on the Matroska demux clock.
mod probe;

use crate::matroska::{Association, MatroskaPacketTiming};
use crate::subtitles::{
    BitmapQueueLimits,
    bitmap::{BitmapInput, BitmapScope},
    ts::dvb::{DvbQueueAction, microseconds},
};
pub use probe::{MatroskaBitmapClockProbe, MatroskaBitmapLiveClock};
use std::sync::atomic::AtomicBool;
use triergon_core::{Budget, Bytes, Error, Result, SourceLocation, TimeBase, WorkBudget};
use triergon_matroska::{Event as MkvEvent, TypedPacket as Packet};
use triergon_playback::{Delivery, Event, Output, TrackKey};
use triergon_subtitles::PacketClock;
use triergon_subtitles::compat::dvb::{Decoder, Options, Status};
use triergon_subtitles::{compat, dvb, pgs::Clock};

/// The bitmap subtitle codec of a Matroska track.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MatroskaBitmapCodec {
    /// `S_HDMV/PGS`.
    Pgs,
    /// `S_VOBSUB`.
    VobSub,
    /// `S_DVBSUB`.
    Dvb,
}

/// The Matroska packet behind a bitmap input, kept as its metadata.
#[derive(Debug)]
pub struct MatroskaBitmapSource {
    /// The Matroska packet, with its container clocks.
    pub packet: Packet,
    /// How the player delivered it.
    pub delivery: Delivery,
}

/// A DVB subtitle packet with its Matroska source.
#[derive(Debug)]
pub struct MatroskaDvbPacket {
    /// The packet for the DVB decoder.
    pub packet: dvb::DvbPacket,
    /// The Matroska packet.
    pub source: MatroskaBitmapSource,
}

impl MatroskaDvbPacket {
    /// Decode the packet with the track's receiver
    /// ([`MatroskaBitmapTrack::dvb_decoder`]) and project its subtitle onto
    /// the bitmap queue. A packet that presents nothing, and a preroll or
    /// unselected one, has no action; one the decoder refuses as malformed is
    /// [`MatroskaDvbStep::Refused`]. A packet refused for memory returns the
    /// error: `Error::Backpressure` may be offered again once the pool has
    /// room, `Error::Limit` never fits the pool and is dropped.
    pub fn decode<'d>(
        &self,
        decoder: &'d mut Decoder,
        limits: BitmapQueueLimits,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<MatroskaDvbStep<'d>> {
        let facts = self
            .packet
            .source
            .as_ref()
            .ok_or(Error::Internal("Matroska DVB packet source"))?;
        let pts = facts
            .timing()
            .pts
            .map(|value| microseconds(value.ticks, facts.configuration().clock()))
            .transpose()?;
        // The decoder keeps a packet it yielded, stalled or was cancelled on:
        // this one continues it, and another drops the rest of it.
        let status = if decoder.keeps(&self.packet.payload, pts) {
            decoder.resume(work, cancel)
        } else {
            decoder.abandon();
            decoder.decode(
                &self.packet.payload,
                PacketClock::from_microseconds(pts),
                work,
                cancel,
            )
        };
        let subtitle = match status {
            Ok(Status::Ready(subtitle)) => subtitle,
            Ok(Status::Yield) => return Ok(MatroskaDvbStep::Yield),
            Ok(Status::Nothing) => return Ok(MatroskaDvbStep::Decoded),
            Err(error @ Error::Invalid(_)) => return Ok(MatroskaDvbStep::Refused(error)),
            Ok(Status::NeedOutput(error)) | Err(error) => return Err(error),
        };
        if matches!(
            self.source.delivery,
            Delivery::DecodeOnly { .. } | Delivery::Unselected
        ) {
            return Ok(MatroskaDvbStep::Decoded);
        }
        Ok(MatroskaDvbStep::Action(DvbQueueAction::from_subtitle(
            subtitle, limits,
        )))
    }
}

/// What decoding a [`MatroskaDvbPacket`] did.
#[derive(Clone, Copy, Debug)]
pub enum MatroskaDvbStep<'a> {
    /// The packet is decoded and asks this of the bitmap queue.
    Action(DvbQueueAction<'a>),
    /// The packet is decoded with no action.
    Decoded,
    /// The decoder refused the packet as malformed; it presents nothing.
    Refused(Error),
    /// The work budget ran out. The decoder keeps the packet: decode the same
    /// packet again to resume it, or drop it with
    /// [`Decoder::abandon`]. A memory refusal after the packet was
    /// admitted ([`Status::NeedOutput`]) is returned as its error and keeps the
    /// packet the same way.
    Yield,
}

#[derive(Debug)]
enum Codec {
    Pgs,
    VobSub,
    Dvb(dvb::SourceConfiguration),
}

/// Binds a bitmap decoder to one source track and configuration revision.
#[derive(Debug)]
pub struct MatroskaBitmapTrack {
    association: Association,
    pool: Budget,
    scope: BitmapScope,
    epoch: u64,
    codec: Codec,
}

impl MatroskaBitmapTrack {
    /// Bind from a current player output, including a packet that restored
    /// configuration after seeking. `track` is the Matroska TrackNumber.
    pub fn new(output: &Output, track: u64) -> Result<Self> {
        let configuration = match output.event() {
            Event::Matroska(MkvEvent::Configuration(configuration)) => configuration,
            Event::Matroska(MkvEvent::Packet(packet)) => &packet.configuration,
            _ => return Err(Error::Invalid("Matroska bitmap configuration required")),
        };
        let (index, descriptor) = configuration
            .tracks()
            .iter()
            .enumerate()
            .find(|(_, descriptor)| descriptor.number == track && descriptor.enabled)
            .ok_or(Error::Invalid("Matroska bitmap track number"))?;
        let codec = match (descriptor.kind, descriptor.codec.as_str()) {
            (17, "S_HDMV/PGS") => Codec::Pgs,
            (17, "S_VOBSUB") => Codec::VobSub,
            (17, "S_DVBSUB") => {
                let raw = configuration
                    .initialization_bytes(index)
                    .ok_or(Error::Invalid(
                        "missing Matroska DVB subtitle initialization",
                    ))?;
                Codec::Dvb(dvb::SourceConfiguration::from_matroska_private(
                    output.pool(),
                    &raw,
                    TimeBase::NANOSECONDS,
                )?)
            }
            _ => return Err(Error::Unsupported("Matroska bitmap subtitle codec")),
        };
        Ok(Self {
            association: Association {
                configuration: configuration.clone(),
                track: index,
            },
            pool: output.pool().clone(),
            scope: BitmapScope {
                source: output.source_id(),
                track,
                generation: output.generation(),
                configuration: configuration.revision(),
            },
            epoch: output.epoch(),
            codec,
        })
    }

    /// The track's codec.
    pub fn codec(&self) -> MatroskaBitmapCodec {
        match self.codec {
            Codec::Pgs => MatroskaBitmapCodec::Pgs,
            Codec::VobSub => MatroskaBitmapCodec::VobSub,
            Codec::Dvb(_) => MatroskaBitmapCodec::Dvb,
        }
    }

    /// The scope every input of the track carries.
    pub fn scope(&self) -> BitmapScope {
        self.scope
    }

    pub(super) fn pool(&self) -> &Budget {
        &self.pool
    }

    /// The DVD receiver's settings from the track's VobSub `CodecPrivate`:
    /// its palette and canvas, read as the reference's decoder reads them. A
    /// track without `CodecPrivate` gets the receiver's default palette and
    /// canvas: the codec mapping says what the element holds, not that it is
    /// present.
    pub fn vobsub_settings(&self) -> Result<compat::dvd::Options> {
        if !matches!(self.codec, Codec::VobSub) {
            return Err(Error::Invalid("VobSub settings require a VobSub track"));
        }
        match self
            .association
            .configuration
            .initialization_bytes(self.association.track)
        {
            Some(raw) => compat::dvd::Options::from_configuration(&raw),
            None => Ok(compat::dvd::Options::default()),
        }
    }

    /// The selected service and the original five-byte CodecPrivate.
    pub fn dvb_configuration(&self) -> Option<&dvb::SourceConfiguration> {
        match &self.codec {
            Codec::Dvb(config) => Some(config),
            _ => None,
        }
    }

    /// The receiver for this track's [`MatroskaDvbPacket`]s, charged to the
    /// track's pool. Like FFmpeg's decoder it decodes every page.
    pub fn dvb_decoder(&self) -> Result<Decoder> {
        let config = self.check_dvb()?;
        Ok(Decoder::new(
            &self.pool,
            config.original(),
            Options::default(),
        ))
    }

    /// Bind bare Matroska segments for the DVB receiver and retain container
    /// timing, selection, preroll classification and BlockGroup metadata.
    pub fn dvb_packet(&self, output: &Output, sequence: u64) -> Result<Option<MatroskaDvbPacket>> {
        let config = self.check_dvb()?;
        self.packet(output, sequence)?
            .map(|input| self.bind_dvb(config, input))
            .transpose()
    }

    pub(super) fn check_dvb(&self) -> Result<&dvb::SourceConfiguration> {
        self.dvb_configuration()
            .ok_or(Error::Invalid("DVB packet requires a DVB track"))
    }

    pub(super) fn bind_dvb(
        &self,
        config: &dvb::SourceConfiguration,
        input: BitmapInput<MatroskaBitmapSource>,
    ) -> Result<MatroskaDvbPacket> {
        let position = input
            .metadata
            .packet
            .group
            .as_ref()
            .map(triergon_matroska::BlockGroupSource::position)
            .transpose()?
            .flatten();
        let clock = |ticks| dvb::ClockValue {
            ticks,
            origin: dvb::ClockOrigin::Inferred,
        };
        let packet = config.packet(
            &self.pool,
            &input.raw,
            dvb::PacketTiming {
                pts: input.clock.pts.map(i128::from).map(clock),
                dts: input.clock.dts.map(i128::from).map(clock),
                duration: input.duration.map(i128::from).map(clock),
            },
            dvb::PacketIdentity {
                generation: input.scope.generation,
                sequence: input.sequence,
                container_position: position.map(|position| SourceLocation {
                    source: position.source,
                    offset: position.header,
                }),
            },
        )?;
        Ok(MatroskaDvbPacket {
            packet,
            source: input.metadata,
        })
    }

    /// Use the player's delivery check before feeding the receiver. Unselected
    /// tracks are ignored and the original packet retains its exact clocks and
    /// block metadata. Delivery is carried through decode so the caller can
    /// keep preroll state without presenting it. The bitmap queue uses the
    /// Matroska demuxer's compatibility clock before generic stream probing.
    pub fn packet(
        &self,
        output: &Output,
        sequence: u64,
    ) -> Result<Option<BitmapInput<MatroskaBitmapSource>>> {
        let Some(packet) = self.selected_packet(output)? else {
            return Ok(None);
        };
        self.make_input(
            packet,
            output.delivery(),
            sequence,
            MatroskaPacketTiming::demux(packet)?,
        )
        .map(Some)
    }

    pub(super) fn selected_packet<'a>(&self, output: &'a Output) -> Result<Option<&'a Packet>> {
        if output.delivery() == Delivery::Unselected
            || output.event().track() != Some(TrackKey::Matroska(self.scope.track))
        {
            return Ok(None);
        }
        let Event::Matroska(MkvEvent::Packet(packet)) = output.event() else {
            return Ok(None);
        };
        if output.source_id() != self.scope.source {
            return Err(Error::SourceMismatch);
        }
        if !output.belongs_to(&self.pool) {
            return Err(Error::ForeignPool);
        }
        if output.generation() != self.scope.generation {
            return Err(Error::StaleGeneration {
                expected: self.scope.generation,
                received: output.generation(),
            });
        }
        if output.epoch() != self.epoch || !self.association.matches(packet) {
            return Err(Error::Invalid("Matroska bitmap configuration changed"));
        }
        Ok(Some(packet))
    }

    pub(super) fn make_input(
        &self,
        packet: &Packet,
        delivery: Delivery,
        sequence: u64,
        timing: MatroskaPacketTiming,
    ) -> Result<BitmapInput<MatroskaBitmapSource>> {
        let raw = match packet.packet.data.shared_bytes()? {
            Some(raw) => raw,
            None => Bytes::copy_from_slice(&self.pool, &packet.packet.data)?,
        };
        Ok(BitmapInput {
            scope: self.scope,
            sequence,
            raw,
            clock: Clock {
                pts: timing.pts_ns,
                dts: timing.dts_ns,
                timebase: TimeBase::NANOSECONDS,
            },
            duration: timing
                .duration_ns
                .map(i64::try_from)
                .transpose()
                .map_err(|_| Error::Overflow)?,
            metadata: MatroskaBitmapSource {
                packet: packet.clone(),
                delivery,
            },
        })
    }
}
