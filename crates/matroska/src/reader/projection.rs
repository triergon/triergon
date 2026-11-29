//! Compile-time projection of the same typed demux/state jobs. The plain packet
//! API (`next_packet`) has no configuration snapshot in its return contract.
use super::*;
use std::num::NonZeroU64;

#[derive(Debug)]
pub(super) enum FrameEvent {
    Envelope(ElementEvent),
    Configuration(Configuration),
    Document(SharedDocument),
    Packet(crate::packet::Packet),
    FullPacket(TypedPacket),
    Seek(SeekReceipt),
}
pub(super) trait PacketProjection {
    type Event;
    fn event(event: Event) -> Result<Self::Event>;
    fn envelope(event: ElementEvent) -> Result<Self::Event> {
        Self::event(Event::Envelope(event))
    }
    fn configuration(value: Configuration) -> Result<Self::Event> {
        Self::event(Event::Configuration(value))
    }
    fn document(value: SharedDocument) -> Result<Self::Event> {
        Self::event(Event::Document(value))
    }
    fn packet(value: TypedPacket) -> Result<Self::Event> {
        Self::event(Event::Packet(value))
    }
    // The generic mapping is fallible and keeps the job's owner/error order.
    // Typed projection returns the progress value directly.
    #[inline(never)]
    fn progress(result: ReaderStep<Event>) -> ReaderStep<Self::Event> {
        Ok(match result? {
            Step::Ready(event) => Step::Ready(Self::event(event)?),
            Step::NeedInput(request) => Step::NeedInput(request),
            Step::Yield => Step::Yield,
            Step::Backpressure(pressure) => Step::Backpressure(pressure),
            Step::End(location) => Step::End(location),
        })
    }
    fn simple(
        source: SharedBytes,
        cluster_ticks: u64,
        scale: NonZeroU64,
        configuration: &Configuration,
        limits: Limits,
        pool: &Budget,
    ) -> Result<SimplePacketJob>;
    fn take_simple(job: &mut SimplePacketJob, configuration: &Configuration)
    -> Result<Self::Event>;
}
pub(super) struct TypedProjection;
impl PacketProjection for TypedProjection {
    type Event = Event;
    fn progress(result: ReaderStep<Event>) -> ReaderStep<Event> {
        result
    }
    fn event(event: Event) -> Result<Self::Event> {
        Ok(event)
    }
    fn simple(
        source: SharedBytes,
        cluster_ticks: u64,
        scale: NonZeroU64,
        configuration: &Configuration,
        limits: Limits,
        pool: &Budget,
    ) -> Result<SimplePacketJob> {
        SimplePacketJob::new(source, cluster_ticks, scale, configuration, limits, pool)
    }
    fn take_simple(
        job: &mut SimplePacketJob,
        configuration: &Configuration,
    ) -> Result<Self::Event> {
        Ok(Event::Packet(TypedPacket {
            packet: job.take_packet_ready()?,
            configuration: configuration.clone(),
            group: None,
        }))
    }
}
// Renaming the type removes six of the media worker's 215 trained symbols.
pub(super) struct LegacyProjection;
pub(super) use LegacyProjection as FrameProjection;
impl PacketProjection for LegacyProjection {
    type Event = FrameEvent;
    fn event(event: Event) -> Result<Self::Event> {
        Ok(match event {
            Event::Envelope(event) => FrameEvent::Envelope(event),
            Event::Configuration(configuration) => FrameEvent::Configuration(configuration),
            Event::Document(document) => FrameEvent::Document(document),
            Event::Seek(receipt) => FrameEvent::Seek(receipt),
            // Keep the complete fallback publication alive through Reader's
            // successful coverage commit. The frame-only refusal stays at the
            // blocking boundary, after that commit, with the same owners.
            Event::Packet(packet) => FrameEvent::FullPacket(packet),
        })
    }
    fn simple(
        source: SharedBytes,
        cluster_ticks: u64,
        scale: NonZeroU64,
        configuration: &Configuration,
        limits: Limits,
        pool: &Budget,
    ) -> Result<SimplePacketJob> {
        SimplePacketJob::new(source, cluster_ticks, scale, configuration, limits, pool)
    }
    // Keep frame publication out of the demux loop.
    #[inline(never)]
    fn take_simple(
        job: &mut SimplePacketJob,
        _configuration: &Configuration,
    ) -> Result<Self::Event> {
        Ok(FrameEvent::Packet(job.take_packet_ready()?))
    }
}
