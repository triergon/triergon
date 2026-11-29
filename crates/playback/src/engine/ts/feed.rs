//! Project the steps a TS engine reports to its consumer.

use crate::compat::DemuxEvent;
use crate::compat::pes::{AdmittedCarriage, ProgramTrack};
use crate::event::{EngineStep, Event, TsEvent};
use crate::{Result, TrackKey};
use triergon_core::{Error, InputRequest};
use triergon_mpegts::stream::TraceEvent;
use triergon_mpegts::{
    self as ts,
    compat::pes::{DemuxTimeView, FeedPacket},
};

/// One event published by a PES feed.
#[derive(Debug)]
#[expect(
    clippy::large_enum_variant,
    reason = "a source event is returned whole; boxing it would allocate per event"
)]
pub enum FeedEvent {
    /// A source table, clock or fault event the feed delivers whole.
    Event(TsEvent),
    /// The carriage a track was admitted with under the active PMT.
    Configuration(AdmittedCarriage),
    /// A track stopped: its carriage or one of its packets was refused.
    Refusal {
        /// The program and PID of the refused track.
        track: ProgramTrack,
        /// Why it was refused.
        error: Error,
        /// Ordinal of the source event the refusal is attributed to.
        source_event_ordinal: u64,
    },
    /// A completed PES with its demux clock.
    Packet {
        /// The PES, with an owned or a compact payload as the feed was made.
        packet: FeedPacket,
        /// Its timestamps on the demux clock.
        clock: DemuxTimeView,
    },
}

impl FeedEvent {
    /// The number of payload bytes this event retains.
    pub fn payload_bytes(&self) -> usize {
        match self {
            Self::Packet { packet, .. } => match packet {
                FeedPacket::Owned(packet) => packet.payload_len,
                FeedPacket::Compact(packet) => packet.payload_len,
            },
            Self::Event(TsEvent {
                source: TraceEvent::Pes(packet),
                ..
            }) => packet.payload_len,
            Self::Event(_) | Self::Configuration(_) | Self::Refusal { .. } => 0,
        }
    }
}

// Projecting signals separately adds 1,386,300 instructions to the tightest AVC/AAC replay.
#[expect(
    clippy::large_enum_variant,
    reason = "the engine transfers its event without allocating"
)]
pub(crate) enum TsStep {
    Output(FeedEvent),
    EntityEnd(ts::stream::MediaEntityEnd),
    NeedInput(InputRequest),
    Yield,
    End,
    AwaitEntity,
}

// Each poller keeps the return layout of its consumer.
pub(crate) trait TsStepProjection: Sized {
    /// Whether this is the projection of a
    /// [`ProgressiveFeed`](crate::pes_feed::ProgressiveFeed), the one poller of a
    /// progressive engine.
    const PROGRESSIVE: bool;
    const SEGMENT: bool = false;
    type Storage;

    fn project(storage: &mut Self::Storage, step: TsStep) -> Result<Self>;

    #[inline(always)]
    fn packet(
        storage: &mut Self::Storage,
        packet: FeedPacket,
        clock: DemuxTimeView,
    ) -> Result<Self> {
        Self::project(storage, TsStep::Output(FeedEvent::Packet { packet, clock }))
    }
}

impl TsStepProjection for EngineStep {
    const PROGRESSIVE: bool = false;
    type Storage = ();

    #[inline(always)]
    fn project(storage: &mut (), step: TsStep) -> Result<Self> {
        Ok(match step {
            TsStep::Output(FeedEvent::Event(event)) => Self::Event(Event::Ts(event)),
            TsStep::Output(FeedEvent::Configuration(config)) => {
                Self::Event(Event::Demux(DemuxEvent::Carriage(config)))
            }
            TsStep::Output(FeedEvent::Refusal {
                track,
                error,
                source_event_ordinal,
            }) => Self::Event(Event::Demux(DemuxEvent::Refusal {
                track: TrackKey::Ts {
                    program: track.program,
                    pid: track.pid,
                },
                error,
                source_event_ordinal,
            })),
            TsStep::Output(FeedEvent::Packet { packet, clock }) => {
                return Self::packet(storage, packet, clock);
            }
            TsStep::EntityEnd(end) => Self::Event(Event::EntityEnd(end)),
            TsStep::NeedInput(request) => Self::NeedInput(request),
            TsStep::Yield => Self::Yield,
            TsStep::End => Self::End,
            TsStep::AwaitEntity => Self::AwaitEntity,
        })
    }
    #[inline(always)]
    fn packet((): &mut (), packet: FeedPacket, clock: DemuxTimeView) -> Result<Self> {
        let FeedPacket::Owned(packet) = packet else {
            return Err(Error::Invalid("compact TS payload polling required"));
        };
        Ok(Self::Event(Event::Demux(DemuxEvent::Pes { packet, clock })))
    }
}

/// One advance of a PES feed.
#[derive(Debug)]
pub enum FeedSignal {
    /// A source or PES event is ready in the caller's event slot.
    Event,
    /// The cursor needs this source reply.
    NeedInput(InputRequest),
    /// The work budget ran out or the feed paused before delivery.
    Yield,
    /// The feed finished draining at source EOF.
    End,
}

// Both feeds publish into the caller’s event slot.
pub(crate) struct InPlace<const PROGRESSIVE: bool>(pub FeedSignal);

impl<const PROGRESSIVE: bool> TsStepProjection for InPlace<PROGRESSIVE> {
    const PROGRESSIVE: bool = PROGRESSIVE;
    const SEGMENT: bool = !PROGRESSIVE;
    type Storage = Option<FeedEvent>;

    #[inline(always)]
    fn project(storage: &mut Self::Storage, step: TsStep) -> Result<Self> {
        Ok(Self(match step {
            TsStep::NeedInput(request) => FeedSignal::NeedInput(request),
            TsStep::Yield => FeedSignal::Yield,
            TsStep::End => FeedSignal::End,
            TsStep::AwaitEntity | TsStep::EntityEnd(_) => {
                return Err(Error::Invalid(if PROGRESSIVE {
                    "unexpected TS entity boundary"
                } else {
                    "unexpected HLS player state"
                }));
            }
            TsStep::Output(event) => {
                *storage = Some(event);
                FeedSignal::Event
            }
        }))
    }

    #[inline(always)]
    fn packet(
        storage: &mut Self::Storage,
        packet: FeedPacket,
        clock: DemuxTimeView,
    ) -> Result<Self> {
        *storage = Some(FeedEvent::Packet { packet, clock });
        Ok(Self(FeedSignal::Event))
    }
}
