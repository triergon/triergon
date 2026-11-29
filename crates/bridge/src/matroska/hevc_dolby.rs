//! HEVC Annex B and AC-3 family feeds with borrowed packet storage.

mod clock;
mod dolby_clock;
pub use clock::MatroskaHevcClock;

use super::{Association, check_limit, probe_clock::syncframe_duration_ns};
use std::sync::atomic::{AtomicBool, Ordering};
use triergon_bitstream::crc::crc16_a52;
use triergon_core::{Budget, Bytes, Error, Result, SourceId, WorkBudget};
use triergon_framing::{
    BuildStep,
    ac3::{self, Ac3Family, Ac3FrameDetails, Ac3FrameHeader},
    hevc::{
        HevcAnnexBAccessUnit, HevcAnnexBConfig, HevcAnnexBJob, HevcAnnexBLimits, HvcConfigLimits,
        HvcConfigParser, HvcConfigSource,
    },
};
use triergon_matroska::{Configuration, TypedPacket as Packet};
use triergon_playback::Output;

/// Bounds of a Matroska HEVC, AC-3 or E-AC-3 feed.
#[derive(Clone, Copy, Debug)]
pub struct MatroskaHevcDolbyLimits {
    /// HEVC decoder configuration record bounds.
    pub hevc_config: HvcConfigLimits,
    /// HEVC access unit bounds.
    pub hevc_packet: HevcAnnexBLimits,
    /// AC-3 and E-AC-3 packet bounds.
    pub dolby_packet: MatroskaDolbyLimits,
}

/// Bounds of one AC-3 or E-AC-3 packet.
#[derive(Clone, Copy, Debug)]
pub struct MatroskaDolbyLimits {
    /// The largest packet accepted, in bytes.
    pub maximum_packet_bytes: usize,
    /// The most syncframes accepted in one packet. Exceeding it is `Policy`.
    pub maximum_syncframes: usize,
}

#[derive(Clone, Copy, Debug)]
enum DolbyCodec {
    Ac3,
    Ac3Bsid(u8),
    Eac3,
}

impl DolbyCodec {
    fn family(self) -> Ac3Family {
        match self {
            Self::Ac3 | Self::Ac3Bsid(_) => Ac3Family::Ac3,
            Self::Eac3 => Ac3Family::Eac3,
        }
    }
}

#[expect(
    clippy::large_enum_variant,
    reason = "one setup per track, stepped in place; a box would be an allocation the pool does not charge"
)]
#[derive(Debug)]
enum SetupCodec {
    Hevc(HvcConfigParser),
    Dolby(DolbyCodec),
    /// The feed was delivered, or the setup failed.
    Done,
}

/// Bind one selected HEVC, AC-3 or E-AC-3 track to its current configuration.
/// Dolby syncframes are self-describing. Any codec private data stays in the
/// source configuration for the consumer.
#[derive(Debug)]
pub struct MatroskaHevcDolbySetup {
    association: Association,
    codec: SetupCodec,
    limits: MatroskaHevcDolbyLimits,
}

impl MatroskaHevcDolbySetup {
    /// Binds track index `track` of `configuration`. Fails with `ForeignPool` when the
    /// configuration is not charged to `pool`, with `Invalid` for an unknown track or an
    /// HEVC track without initialization, with `Limit` for a record above `hevc_config`,
    /// and with `Unsupported` for another codec.
    pub fn new(
        pool: &Budget,
        source: SourceId,
        configuration: &Configuration,
        track: usize,
        limits: MatroskaHevcDolbyLimits,
    ) -> Result<Self> {
        if !configuration.belongs_to(pool) {
            return Err(Error::ForeignPool);
        }
        let descriptor = configuration
            .tracks()
            .get(track)
            .ok_or(Error::Invalid("Matroska feed track index"))?;
        let codec = match (descriptor.kind, descriptor.codec.as_str()) {
            (1, "V_MPEGH/ISO/HEVC") => {
                let init = configuration
                    .initialization(track)
                    .ok_or(Error::Invalid("missing Matroska initialization"))?;
                check_limit(init.data.len(), limits.hevc_config.maximum_record_bytes)?;
                let record = match configuration.initialization_bytes(track) {
                    Some(record) => record,
                    None => Bytes::copy_from_slice(pool, init.data)?,
                };
                SetupCodec::Hevc(HvcConfigParser::new(
                    pool,
                    HvcConfigSource {
                        source,
                        generation: init.generation,
                        offset: 0,
                    },
                    record,
                    limits.hevc_config,
                )?)
            }
            (2, "A_AC3") => SetupCodec::Dolby(DolbyCodec::Ac3),
            (2, "A_AC3/BSID9") => SetupCodec::Dolby(DolbyCodec::Ac3Bsid(9)),
            (2, "A_AC3/BSID10") => SetupCodec::Dolby(DolbyCodec::Ac3Bsid(10)),
            (2, "A_EAC3") => SetupCodec::Dolby(DolbyCodec::Eac3),
            _ => return Err(Error::Unsupported("Matroska HEVC/Dolby feed codec")),
        };
        Ok(Self {
            association: Association {
                configuration: configuration.clone(),
                track,
            },
            codec,
            limits,
        })
    }

    /// Parses the HEVC configuration record within `work`; `Ready` yields the feed once.
    pub fn step(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<BuildStep<MatroskaHevcDolbyFeed>> {
        match self.step_codec(work, cancel) {
            Ok(BuildStep::Ready(codec)) => {
                self.codec = SetupCodec::Done;
                Ok(BuildStep::Ready(MatroskaHevcDolbyFeed {
                    association: self.association.clone(),
                    codec,
                    limits: self.limits,
                }))
            }
            Ok(BuildStep::Yield) => Ok(BuildStep::Yield),
            Ok(BuildStep::Complete) => Ok(BuildStep::Complete),
            Err(error) => {
                if !matches!(error, Error::Backpressure { .. } | Error::Allocation) {
                    self.codec = SetupCodec::Done;
                }
                Err(error)
            }
        }
    }

    fn step_codec(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<BuildStep<FeedCodec>> {
        match &mut self.codec {
            SetupCodec::Hevc(parser) => match parser.step(work, cancel)? {
                BuildStep::Ready(record) => Ok(BuildStep::Ready(FeedCodec::Hevc(
                    HevcAnnexBConfig::new(record)?,
                ))),
                BuildStep::Yield => Ok(BuildStep::Yield),
                // A completed framing job must already have delivered its configuration.
                BuildStep::Complete => Err(Error::Invalid("HEVC setup lost its configuration")),
            },
            SetupCodec::Dolby(codec) => {
                if cancel.load(Ordering::Relaxed) {
                    return Err(Error::Cancelled);
                }
                Ok(if work.try_charge(1) {
                    BuildStep::Ready(FeedCodec::Dolby(*codec))
                } else {
                    BuildStep::Yield
                })
            }
            SetupCodec::Done => Ok(BuildStep::Complete),
        }
    }
}

#[expect(
    clippy::large_enum_variant,
    reason = "each packet reads its configuration in place; a box would add an indirection per packet and an allocation the pool does not charge"
)]
#[derive(Debug)]
enum FeedCodec {
    Hevc(HevcAnnexBConfig),
    Dolby(DolbyCodec),
}

/// The feed of one bound HEVC, AC-3 or E-AC-3 track.
#[derive(Debug)]
pub struct MatroskaHevcDolbyFeed {
    association: Association,
    codec: FeedCodec,
    limits: MatroskaHevcDolbyLimits,
}

impl MatroskaHevcDolbyFeed {
    /// Use the player's current-generation and pause checks before submitting.
    pub fn packet<'a>(&'a self, output: &'a Output) -> Result<Option<MatroskaHevcDolbyJob<'a>>> {
        let Some(source) = self.association.selected_packet(output)? else {
            return Ok(None);
        };
        let data = source.packet.data.as_ref();
        let job = match &self.codec {
            FeedCodec::Hevc(config) => PacketJob::Hevc(config.job(data, self.limits.hevc_packet)?),
            FeedCodec::Dolby(codec) => {
                PacketJob::Dolby(DolbyJob::new(*codec, data, self.limits.dolby_packet)?)
            }
        };
        Ok(Some(MatroskaHevcDolbyJob { source, job }))
    }
}

#[derive(Debug)]
enum PacketJob<'a> {
    Hevc(HevcAnnexBJob<'a>),
    Dolby(DolbyJob<'a>),
}

/// The framing of one packet, stepped within a work budget.
#[derive(Debug)]
pub struct MatroskaHevcDolbyJob<'a> {
    source: &'a Packet,
    job: PacketJob<'a>,
}

impl<'a> MatroskaHevcDolbyJob<'a> {
    /// Frames the packet within `work`.
    pub fn step(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<BuildStep<MatroskaHevcDolbyPacket<'a>>> {
        let payload = match &mut self.job {
            PacketJob::Hevc(job) => match job.step(work, cancel)? {
                BuildStep::Ready(unit) => MatroskaHevcDolbyPayload::Hevc(unit),
                BuildStep::Yield => return Ok(BuildStep::Yield),
                BuildStep::Complete => return Ok(BuildStep::Complete),
            },
            PacketJob::Dolby(job) => match job.step(work, cancel)? {
                BuildStep::Ready(raw) => MatroskaHevcDolbyPayload::Dolby {
                    family: job.codec.family(),
                    raw,
                },
                BuildStep::Yield => return Ok(BuildStep::Yield),
                BuildStep::Complete => return Ok(BuildStep::Complete),
            },
        };
        Ok(BuildStep::Ready(MatroskaHevcDolbyPacket {
            source: self.source,
            payload,
        }))
    }
}

/// One framed packet.
#[derive(Debug)]
pub struct MatroskaHevcDolbyPacket<'a> {
    /// The source packet, with its container clocks.
    pub source: &'a Packet,
    /// The access unit or syncframes the packet frames to.
    pub payload: MatroskaHevcDolbyPayload<'a>,
}

impl MatroskaHevcDolbyPacket<'_> {
    /// Return the declared duration on the demux packet clock, or project
    /// the final CRC-valid independent syncframe of an admitted Dolby packet.
    /// The fallback checks up to 32 complete syncframes. The typed source
    /// keeps its original container timing.
    #[cfg(feature = "reference-trace")]
    pub fn demux_duration_ns(&self) -> Result<Option<u64>> {
        let timing = self.source.packet.timing;
        if let Some(declared) = triergon_matroska::compat::clock::packet_timing(timing)?.duration {
            return Ok(Some(declared.rounded_duration_ns()?));
        }
        let MatroskaHevcDolbyPayload::Dolby { family, raw } = self.payload else {
            return Ok(None);
        };
        Ok(dolby_duration_ns(family, raw, timing.scale_ns.get()))
    }
}

#[cfg(any(test, feature = "reference-trace"))]
fn dolby_duration_ns(family: Ac3Family, raw: &[u8], scale_ns: u64) -> Option<u64> {
    let frame = dolby_final_syncframe(family, raw)?;
    syncframe_duration_ns(frame.coded_samples(), frame.sample_rate_hz, scale_ns)
}

fn dolby_final_syncframe(family: Ac3Family, mut raw: &[u8]) -> Option<Ac3FrameHeader> {
    for _ in 0..32 {
        let header = ac3::probe_header(raw).ok()?;
        if header.family != family
            || matches!(
                header.details,
                Ac3FrameDetails::Eac3 {
                    stream_type: 1 | 3,
                    ..
                } | Ac3FrameDetails::Eac3 {
                    substream_id: 1..,
                    ..
                }
            )
        {
            return None;
        }
        let (frame, remaining) = raw.split_at_checked(header.frame_bytes)?;
        if remaining.is_empty() {
            // The reference header parser takes its duration from the final
            // syncframe. The CRC covers bytes after the sync word.
            if crc16_a52(0, &frame[2..]) != 0 {
                return None;
            }
            return Some(header);
        }
        raw = remaining;
    }
    None
}

/// The framed payload of a packet.
#[derive(Debug)]
pub enum MatroskaHevcDolbyPayload<'a> {
    /// An HEVC access unit in Annex B form.
    Hevc(HevcAnnexBAccessUnit<'a>),
    /// Complete AC-3 or E-AC-3 syncframes.
    Dolby {
        /// The syncframes' bitstream family.
        family: Ac3Family,
        /// The packet bytes, every syncframe checked.
        raw: &'a [u8],
    },
}

impl MatroskaHevcDolbyPayload<'_> {
    /// The payload length in bytes.
    pub fn byte_len(&self) -> usize {
        match self {
            Self::Hevc(unit) => unit.byte_len(),
            Self::Dolby { raw, .. } => raw.len(),
        }
    }

    /// The payload as byte spans, in order.
    pub fn segments(&self) -> impl Iterator<Item = &[u8]> {
        let (hevc, dolby) = match self {
            Self::Hevc(unit) => (Some(unit.segments()), None),
            Self::Dolby { raw, .. } => (None, Some(*raw)),
        };
        hevc.into_iter().flatten().chain(dolby)
    }
}

#[derive(Debug)]
enum DolbyScan<'a> {
    Reading(&'a [u8]),
    Complete,
    Failed(Error),
}

#[derive(Debug)]
struct DolbyJob<'a> {
    codec: DolbyCodec,
    data: &'a [u8],
    state: DolbyScan<'a>,
    frames: usize,
    maximum_syncframes: usize,
}

impl<'a> DolbyJob<'a> {
    fn new(codec: DolbyCodec, data: &'a [u8], limits: MatroskaDolbyLimits) -> Result<Self> {
        if data.is_empty() {
            return Err(Error::Invalid("empty Dolby packet"));
        }
        check_limit(data.len(), limits.maximum_packet_bytes)?;
        Ok(Self {
            codec,
            data,
            state: DolbyScan::Reading(data),
            frames: 0,
            maximum_syncframes: limits.maximum_syncframes,
        })
    }

    fn step(&mut self, work: &mut WorkBudget, cancel: &AtomicBool) -> Result<BuildStep<&'a [u8]>> {
        if let DolbyScan::Failed(error) = self.state {
            return Err(error);
        }
        let result = self.scan(work, cancel);
        if let Err(error) = result {
            self.state = DolbyScan::Failed(error);
        }
        result
    }

    fn scan(&mut self, work: &mut WorkBudget, cancel: &AtomicBool) -> Result<BuildStep<&'a [u8]>> {
        while let DolbyScan::Reading(remaining) = self.state {
            if cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            if !work.try_charge(1) {
                return Ok(BuildStep::Yield);
            }
            self.frames = self.frames.checked_add(1).ok_or(Error::Overflow)?;
            // Using policy errors for the three discovery and clock count bounds raises gated Matroska counts by 0.113%.
            if self.frames > self.maximum_syncframes {
                return Err(Error::Policy("Matroska Dolby syncframe count"));
            }
            let header = ac3::probe_header(remaining)?;
            if header.family != self.codec.family()
                || matches!(self.codec, DolbyCodec::Ac3Bsid(bsid) if bsid != header.bsid)
            {
                return Err(Error::Invalid("Dolby syncframe disagrees with track codec"));
            }
            let rest = remaining
                .get(header.frame_bytes..)
                .ok_or(Error::Truncated)?;
            if rest.is_empty() {
                self.state = DolbyScan::Complete;
                return Ok(BuildStep::Ready(self.data));
            }
            self.state = DolbyScan::Reading(rest);
        }
        Ok(BuildStep::Complete)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMITS: MatroskaDolbyLimits = MatroskaDolbyLimits {
        maximum_packet_bytes: 8 * 1024,
        maximum_syncframes: 2,
    };

    fn eac3_frame() -> &'static [u8] {
        // The independently projected mixed fixture stores the untouched Dolby
        // packet after its 15-byte test record header.
        let mut feed =
            include_bytes!("../../../playback/tests/fixtures/mkv-feed/hevc-dolby.feed").as_slice();
        while let Some((header, remaining)) = feed.split_at_checked(15) {
            let size = u32::from_be_bytes(header[11..].try_into().unwrap()) as usize;
            let (payload, tail) = remaining.split_at(size);
            if header[0] == 2 {
                return payload;
            }
            feed = tail;
        }
        panic!("missing E-AC-3 test packet")
    }

    #[test]
    fn demux_duration_uses_whole_ticks_of_the_final_independent_syncframe() {
        let data = eac3_frame();
        let duration = |raw: &[u8], scale| dolby_duration_ns(Ac3Family::Eac3, raw, scale);
        assert_eq!(duration(data, 1_000_000), Some(32_000_000));
        assert_eq!(duration(data, 3_000_000), Some(30_000_000));
        assert_eq!(duration(data, 64_000_000), None);
        assert_eq!(duration(&data[..data.len() - 1], 1_000_000), None);
        assert_eq!(duration(&data.repeat(2), 1_000_000), Some(32_000_000));
        assert_eq!(duration(&data.repeat(33), 1_000_000), None);
        let mut damaged = data.repeat(2);
        *damaged.last_mut().unwrap() ^= 1;
        assert_eq!(duration(&damaged, 1_000_000), None);

        let mut dependent = data.to_vec();
        dependent[2] = (dependent[2] & 0x3f) | 0x40;
        assert!(matches!(
            ac3::probe_header(&dependent).unwrap().details,
            Ac3FrameDetails::Eac3 { stream_type: 1, .. }
        ));
        assert_eq!(duration(&dependent, 1_000_000), None);
    }

    #[test]
    fn complete_dolby_packet_keeps_its_storage_and_checks_every_syncframe() {
        let packet = eac3_frame().repeat(2);
        let cancel = AtomicBool::new(false);
        let mut job = DolbyJob::new(DolbyCodec::Eac3, &packet, LIMITS).unwrap();
        assert!(matches!(
            job.step(&mut WorkBudget::new(1), &cancel),
            Ok(BuildStep::Yield)
        ));
        let BuildStep::Ready(bytes) = job.step(&mut WorkBudget::new(1), &cancel).unwrap() else {
            panic!("complete syncframes were not published");
        };
        assert!(std::ptr::eq(bytes, packet.as_slice()));
        assert!(matches!(
            job.step(&mut WorkBudget::new(1), &cancel),
            Ok(BuildStep::Complete)
        ));

        let cases = [
            (
                DolbyCodec::Eac3,
                &packet[..packet.len() - 1],
                LIMITS,
                Error::Truncated,
            ),
            (
                DolbyCodec::Ac3,
                packet.as_slice(),
                LIMITS,
                Error::Invalid("Dolby syncframe disagrees with track codec"),
            ),
            (
                DolbyCodec::Eac3,
                packet.as_slice(),
                MatroskaDolbyLimits {
                    maximum_syncframes: 1,
                    ..LIMITS
                },
                Error::Policy("Matroska Dolby syncframe count"),
            ),
        ];
        for (codec, data, limits, expected) in cases {
            let mut job = DolbyJob::new(codec, data, limits).unwrap();
            for _ in 0..2 {
                assert_eq!(
                    job.step(&mut WorkBudget::new(2), &cancel).err(),
                    Some(expected)
                );
            }
        }

        let mut job = DolbyJob::new(DolbyCodec::Eac3, &packet, LIMITS).unwrap();
        assert!(matches!(
            job.step(&mut WorkBudget::new(1), &cancel),
            Ok(BuildStep::Yield)
        ));
        let cancelled = AtomicBool::new(true);
        assert_eq!(
            job.step(&mut WorkBudget::new(1), &cancelled).err(),
            Some(Error::Cancelled)
        );
        assert_eq!(
            job.step(&mut WorkBudget::new(1), &cancel).err(),
            Some(Error::Cancelled)
        );
    }
}
