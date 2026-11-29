//! Demux clock projection for a bound AAC, AC-3 or E-AC-3 track.
use super::{
    Association, FeedCodec, MatroskaFeedPacket, MatroskaFeedPayload, MatroskaTrackFeed,
    check_limit,
    hevc_dolby::dolby_final_syncframe,
    probe_clock::{MatroskaClockProbe, MatroskaPacketTiming, syncframe_duration_ns},
};
use triergon_core::{Budget, Error, Result};
use triergon_framing::{aac, ac3::Ac3Family};
use triergon_matroska::TypedPacket as Packet;

#[derive(Clone, Copy, Debug)]
enum Codec {
    Aac {
        frequency_index: u8,
        infer_duration: bool,
    },
    Dolby(Ac3Family),
}

#[derive(Clone, Copy, Debug)]
pub(super) struct AudioBinding<'feed> {
    association: &'feed Association,
    codec: Codec,
    maximum_bytes: usize,
}

impl MatroskaTrackFeed {
    /// Prepare one bounded prefix in this feed's generation. Keep the original
    /// packets in playback order. Returns `None` for a video feed.
    pub fn demux_audio_clock_probe(
        &self,
        budget: &Budget,
        maximum_packets: usize,
    ) -> Result<Option<MatroskaClockProbe<'_>>> {
        let (codec, maximum_bytes) = match self.codec {
            FeedCodec::Aac {
                params,
                infer_duration,
            } => (
                Codec::Aac {
                    frequency_index: params.frequency_index,
                    infer_duration,
                },
                self.limits.aac_output_bytes,
            ),
            FeedCodec::Dolby(profile) => (
                Codec::Dolby(profile.family()),
                self.limits.dolby_packet.maximum_packet_bytes,
            ),
            _ => return Ok(None),
        };
        if !self.association.configuration.belongs_to(budget) {
            return Err(Error::ForeignPool);
        }
        let binding = AudioBinding {
            association: &self.association,
            codec,
            maximum_bytes,
        };
        MatroskaClockProbe::new(binding, budget, maximum_packets).map(Some)
    }
}

impl AudioBinding<'_> {
    pub(super) fn missing_ordinal(self) -> &'static str {
        match self.codec {
            Codec::Aac { .. } => "AAC clock prefix ordinal",
            Codec::Dolby(_) => "Dolby clock prefix ordinal",
        }
    }

    pub(super) fn timing(self, packet: &MatroskaFeedPacket<'_>) -> Result<MatroskaPacketTiming> {
        let source = packet.source;
        match (self.codec, &packet.payload) {
            (
                Codec::Aac {
                    frequency_index,
                    infer_duration,
                },
                MatroskaFeedPayload::Aac { raw, .. },
            ) => {
                if !self.association.matches(source)
                    || !std::ptr::eq(*raw, source.packet.data.as_ref())
                {
                    return Err(Error::Invalid(
                        "AAC packet belongs to a different feed or configuration",
                    ));
                }
                // A public packet can be supplied from a feed with a different byte limit.
                check_limit(
                    raw.len().checked_add(7).ok_or(Error::Overflow)?,
                    self.maximum_bytes,
                )?;
                let mut timing = MatroskaPacketTiming::demux(source)?;
                if timing.duration_ns.is_none() && infer_duration {
                    let rate = aac::indexed_frequency(frequency_index)
                        .ok_or(Error::Invalid("AAC clock frequency"))?;
                    timing.duration_ns =
                        syncframe_duration_ns(1024, rate, source.packet.timing.scale_ns.get());
                }
                Ok(timing)
            }
            (Codec::Dolby(codec_family), MatroskaFeedPayload::Dolby { family, raw }) => {
                if *family != codec_family || !std::ptr::eq(*raw, source.packet.data.as_ref()) {
                    return Err(Error::Invalid(
                        "Dolby packet belongs to a different feed or configuration",
                    ));
                }
                self.dolby_timing(codec_family, source)
            }
            (Codec::Aac { .. }, _) => Err(Error::Invalid("AAC demux clock requires an AAC packet")),
            (Codec::Dolby(_), _) => Err(DOLBY_SOURCE_REQUIRED),
        }
    }

    pub(super) fn source_timing(self, source: &Packet) -> Result<MatroskaPacketTiming> {
        let Codec::Dolby(family) = self.codec else {
            return Err(DOLBY_SOURCE_REQUIRED);
        };
        self.dolby_timing(family, source)
    }

    fn dolby_timing(self, family: Ac3Family, source: &Packet) -> Result<MatroskaPacketTiming> {
        if !self.association.matches(source) {
            return Err(Error::Invalid(
                "Dolby packet belongs to a different feed or configuration",
            ));
        }
        let raw = source.packet.data.as_ref();
        check_limit(raw.len(), self.maximum_bytes)?;
        let mut timing = MatroskaPacketTiming::demux(source)?;
        if timing.duration_ns.is_none() {
            let scale = source.packet.timing.scale_ns.get();
            timing.duration_ns = match dolby_final_syncframe(family, raw) {
                Some(frame) => {
                    syncframe_duration_ns(frame.coded_samples(), frame.sample_rate_hz, scale)
                }
                None if family == Ac3Family::Ac3 => {
                    let rate = source.configuration.tracks()[source.packet.track].sample_rate;
                    integral_nominal_ac3_duration(rate, scale)
                }
                None => None,
            };
        }
        Ok(timing)
    }
}

const DOLBY_SOURCE_REQUIRED: Error =
    Error::Invalid("Dolby demux clock requires an AC-3 or E-AC-3 packet");

fn integral_nominal_ac3_duration(rate: f64, scale: u64) -> Option<u64> {
    // Without a usable AC-3 header, use only a track-rate period integral on
    // the source clock.
    if !(1.0..=f64::from(i32::MAX)).contains(&rate) {
        return None;
    }
    const AC3_SAMPLES: u16 = 1536;
    let rate = rate as u32;
    let tick = u64::from(rate).checked_mul(scale)?;
    if !(u64::from(AC3_SAMPLES) * 1_000_000_000).is_multiple_of(tick) {
        return None;
    }
    syncframe_duration_ns(AC3_SAMPLES, rate, scale)
}
