//! The demux clock of AC-3 and E-AC-3 packets in order.
use super::{check_limit, dolby_final_syncframe, syncframe_duration_ns};
use crate::matroska::probe_clock::{MatroskaClock, MatroskaClockProbe, MatroskaPacketTiming};
use crate::matroska::{FeedCodec, MatroskaFeedPacket, MatroskaFeedPayload, MatroskaTrackFeed};
use triergon_core::{Error, Result};
use triergon_framing::ac3::Ac3Family;
use triergon_matroska::TypedPacket as Packet;

impl MatroskaTrackFeed {
    pub(in crate::matroska) fn dolby_timing(
        &self,
        packet: &MatroskaFeedPacket<'_>,
    ) -> Result<MatroskaPacketTiming> {
        let (FeedCodec::Dolby(codec), MatroskaFeedPayload::Dolby { family, raw }) =
            (&self.codec, &packet.payload)
        else {
            return Err(Error::Invalid(
                "Dolby demux clock requires an AC-3 or E-AC-3 packet",
            ));
        };
        if *family != codec.family() || !std::ptr::eq(*raw, packet.source.packet.data.as_ref()) {
            return Err(Error::Invalid(
                "Dolby packet belongs to a different feed or configuration",
            ));
        }
        self.dolby_source_timing(packet.source)
    }

    fn dolby_source_timing(&self, packet: &Packet) -> Result<MatroskaPacketTiming> {
        let FeedCodec::Dolby(codec) = &self.codec else {
            return Err(Error::Invalid(
                "Dolby demux clock requires an AC-3 or E-AC-3 packet",
            ));
        };
        if !self.association.matches(packet) {
            return Err(Error::Invalid(
                "Dolby packet belongs to a different feed or configuration",
            ));
        }
        let raw = packet.packet.data.as_ref();
        check_limit(raw.len(), self.limits.dolby_packet.maximum_packet_bytes)?;
        let mut timing = MatroskaPacketTiming::demux(packet)?;
        if timing.duration_ns.is_none() {
            let scale = packet.packet.timing.scale_ns.get();
            timing.duration_ns = match dolby_final_syncframe(codec.family(), raw) {
                Some(frame) => {
                    syncframe_duration_ns(frame.coded_samples(), frame.sample_rate_hz, scale)
                }
                None if codec.family() == Ac3Family::Ac3 => {
                    let rate = packet.configuration.tracks()[packet.packet.track].sample_rate;
                    integral_nominal_ac3_duration(rate, scale)
                }
                None => None,
            };
        }
        Ok(timing)
    }
}

fn integral_nominal_ac3_duration(rate: f64, scale: u64) -> Option<u64> {
    // When the reference parser has no usable AC-3 header, the
    // demux clock can still use the track rate and fixed 1536-sample period.
    // This fallback admits only periods integral on the source clock.
    if !(1.0..=f64::from(i32::MAX)).contains(&rate) {
        return None;
    }
    let rate = rate as u32;
    let tick = u64::from(rate).checked_mul(scale)?;
    if !(1536 * 1_000_000_000_u64).is_multiple_of(tick) {
        return None;
    }
    syncframe_duration_ns(1536, rate, scale)
}

impl MatroskaClockProbe<'_, MatroskaTrackFeed> {
    /// Project the original demux packet even when syncframe validation
    /// would refuse it for the decoder. The bytes stay with the caller.
    pub fn push_source(&mut self, packet: &Packet) -> Result<usize> {
        self.push_timing(|feed| feed.dolby_source_timing(packet))
    }
}

impl MatroskaClock<'_, MatroskaTrackFeed> {
    /// Continue the source clock without requiring decoder admission.
    pub fn observe_source(&mut self, packet: &Packet) -> Result<MatroskaPacketTiming> {
        self.advance(|feed| feed.dolby_source_timing(packet))
    }
}
