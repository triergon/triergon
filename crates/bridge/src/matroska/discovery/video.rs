//! Packet-clock readiness for startup with one active AVC or HEVC chain.
use super::super::video_clock::{avc_chain, picture_nal};
use super::Observed;
use std::sync::atomic::{AtomicBool, Ordering};
use triergon_core::{Error, Result, WorkBudget};
use triergon_framing::{
    BuildStep,
    avc::{AvcConfigLimits, AvcConfigParser, AvcConfigSource},
    hevc::{
        self as hevc_nal, HvcConfigLimits, HvcConfigParser, HvcConfigSource, HvcConfiguration,
        check_parameter_sets,
    },
    nal::{Codec, LengthSize},
};
use triergon_matroska::{Track, TypedPacket as Packet};
use triergon_playback::Output;
use triergon_raw_video::hevc_startup as hevc;

#[derive(Clone, Copy, Debug)]
enum TrackProbe {
    Unseen,
    Unresolved,
    Watching {
        chain: Chain,
        pictures: u8,
        last_pts: i64,
    },
}

#[derive(Clone, Copy, Debug)]
struct Chain {
    codec: Codec,
    length: LengthSize,
    pps: u8,
    minimum_pictures: u8,
    reorders: bool,
    hevc_parameter_sets: [u16; 3],
}

impl Chain {
    fn hevc_parameter_set<'a>(&self, record: &'a [u8], index: usize) -> Option<&'a [u8]> {
        let offset = usize::from(*self.hevc_parameter_sets.get(index)?);
        let (length, payload) = record.get(offset..)?.split_first_chunk::<2>()?;
        payload.get(..usize::from(u16::from_be_bytes(*length)))
    }
}

#[derive(Debug, Default)]
struct Sample {
    cursor: usize,
    nals: u8,
    picture: bool,
    hevc_repeats_checked: bool,
}

#[derive(Debug)]
enum Setup {
    Avc(AvcConfigParser),
    Hevc(HvcConfigParser),
}

#[derive(Debug)]
pub(super) struct VideoProbe {
    tracks: [TrackProbe; 64],
    setup: Option<Setup>,
    sample: Sample,
}

impl Default for VideoProbe {
    fn default() -> Self {
        Self {
            tracks: [TrackProbe::Unseen; 64],
            setup: None,
            sample: Sample::default(),
        }
    }
}

impl VideoProbe {
    pub(super) fn poll(
        &mut self,
        output: &Output,
        packet: &Packet,
        track: &Track,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Observed> {
        let index = packet.packet.track;
        if matches!(self.tracks[index], TrackProbe::Unseen) {
            if self.setup.is_none() {
                if !work.try_charge(1) {
                    return Ok(Observed::Pending);
                }
                self.setup = match Setup::new(output, packet, track) {
                    Ok(setup) => setup,
                    Err(error) if propagate(error) => return Err(error),
                    Err(_) => None,
                };
            }
            let chain = if let Some(setup) = &mut self.setup {
                match setup.poll(work, cancel) {
                    Ok(BuildStep::Yield) => return Ok(Observed::Pending),
                    Ok(BuildStep::Ready(chain)) => Some(chain),
                    Ok(BuildStep::Complete) => None,
                    Err(error) if propagate(error) => return Err(error),
                    Err(_) => None,
                }
            } else {
                None
            };
            self.setup = None;
            self.tracks[index] =
                chain.map_or(TrackProbe::Unresolved, |chain| TrackProbe::Watching {
                    chain,
                    pictures: 0,
                    last_pts: 0,
                });
        }
        let TrackProbe::Watching {
            chain,
            pictures,
            last_pts,
        } = self.tracks[index]
        else {
            return Ok(Observed::NotReady);
        };
        let pts = triergon_matroska::compat::clock::packet_timing(packet.packet.timing)?
            .pts
            .and_then(|pts| i64::try_from(pts.numerator()).ok());
        let Some(pts) = pts.filter(|pts| {
            packet.packet.timing.frames == 1 && (pictures == 0 || chain.reorders || *pts > last_pts)
        }) else {
            self.tracks[index] = TrackProbe::Unresolved;
            self.sample = Sample::default();
            return Ok(Observed::NotReady);
        };
        let ready = match self.sample.poll(packet, chain, pictures == 0, work, cancel) {
            Ok(Observed::Pending) => return Ok(Observed::Pending),
            Ok(Observed::Ready) => {
                self.tracks[index] = TrackProbe::Watching {
                    chain,
                    pictures: pictures + 1,
                    last_pts: pts,
                };
                pictures + 1 >= chain.minimum_pictures
            }
            Ok(Observed::NotReady) => {
                self.tracks[index] = TrackProbe::Unresolved;
                false
            }
            Err(error) if propagate(error) => return Err(error),
            Err(_) => {
                self.tracks[index] = TrackProbe::Unresolved;
                false
            }
        };
        self.sample = Sample::default();
        Ok(Observed::decided(ready))
    }
}

fn propagate(error: Error) -> bool {
    matches!(
        error,
        Error::Cancelled | Error::Allocation | Error::Backpressure { .. } | Error::ForeignPool
    )
}

impl Setup {
    fn new(output: &Output, packet: &Packet, track: &Track) -> Result<Option<Self>> {
        // The reference's Matroska probe has both frame rates at open for this range.
        // Keep away from the rounded endpoints of its rational reduction.
        if !track
            .default_duration_ns
            .is_some_and(|ns| (1_001_000..=199_000_000).contains(&ns))
        {
            return Ok(None);
        }
        let codec = match track.codec.as_str() {
            "V_MPEG4/ISO/AVC" => Codec::Avc,
            "V_MPEGH/ISO/HEVC" => Codec::Hevc,
            _ => return Ok(None),
        };
        let Some(raw) = packet
            .configuration
            .initialization_bytes(packet.packet.track)
        else {
            return Ok(None);
        };
        let pool = output.pool();
        let source = output.source_id();
        let generation = packet.configuration.generation();
        Ok(Some(match codec {
            Codec::Avc => Self::Avc(AvcConfigParser::new(
                pool,
                AvcConfigSource {
                    source,
                    generation,
                    offset: 0,
                },
                raw,
                AvcConfigLimits {
                    maximum_record_bytes: 8192,
                    maximum_nals: 2,
                    maximum_nal_bytes: 4096,
                },
            )?),
            Codec::Hevc => Self::Hevc(HvcConfigParser::new(
                pool,
                HvcConfigSource {
                    source,
                    generation,
                    offset: 0,
                },
                raw,
                HvcConfigLimits {
                    maximum_record_bytes: 8192,
                    maximum_arrays: 16,
                    maximum_nals: 16,
                    maximum_nal_bytes: 4096,
                },
            )?),
        }))
    }

    fn poll(&mut self, work: &mut WorkBudget, cancel: &AtomicBool) -> Result<BuildStep<Chain>> {
        match self {
            Self::Avc(parser) => match parser.step(work, cancel)? {
                BuildStep::Ready(view) => {
                    let (pps, reorder) = avc_chain(view.nals().map(|nal| nal.source_bytes()))?;
                    // Without delay, seven progressive pictures and a further
                    // timed packet establish the first decode timestamp.
                    let minimum_pictures = if reorder == 0 { 8 } else { reorder + 2 };
                    Ok(BuildStep::Ready(Chain {
                        codec: Codec::Avc,
                        length: view.sample_length_size(),
                        pps,
                        minimum_pictures,
                        reorders: reorder != 0,
                        hevc_parameter_sets: [0; 3],
                    }))
                }
                BuildStep::Yield => Ok(BuildStep::Yield),
                BuildStep::Complete => Ok(BuildStep::Complete),
            },
            Self::Hevc(parser) => match parser.step(work, cancel)? {
                BuildStep::Ready(view) => Ok(BuildStep::Ready(hevc_chain(&view)?)),
                BuildStep::Yield => Ok(BuildStep::Yield),
                BuildStep::Complete => Ok(BuildStep::Complete),
            },
        }
    }
}

fn hevc_chain(view: &HvcConfiguration) -> Result<Chain> {
    let mut hevc_parameter_sets = [0; 3];
    for nal in view.nals() {
        nal.check_parameter_set_declaration()?;
        let kind = nal.header().nal_unit_type();
        if (hevc_nal::VPS..=hevc_nal::PPS).contains(&kind) {
            let offset = nal.source_range().start - nal.length_field_bytes().len();
            hevc_parameter_sets[usize::from(kind - hevc_nal::VPS)] =
                u16::try_from(offset).map_err(|_| Error::Overflow)?;
        }
    }
    let chain = hevc::startup_chain(view.nals().map(|nal| nal.source_bytes()))?;
    Ok(Chain {
        codec: Codec::Hevc,
        length: view.sample_length_size(),
        pps: chain.pps_id,
        minimum_pictures: chain.reorder + 1,
        reorders: chain.reorder != 0,
        hevc_parameter_sets,
    })
}

impl Sample {
    fn repeats_parameter_set(&mut self, chain: &Chain, packet: &Packet, nal: &[u8]) -> bool {
        if chain.codec != Codec::Hevc {
            return false;
        }
        let Some((index, _)) = hevc::parameter_set_payload(nal) else {
            return false;
        };
        let Some(record) = packet.configuration.initialization(packet.packet.track) else {
            return false;
        };
        if chain.hevc_parameter_set(record.data, index) != Some(nal) {
            return false;
        }
        if !self.hevc_repeats_checked {
            let payloads =
                std::array::from_fn(|index| chain.hevc_parameter_set(record.data, index)?.get(2..));
            let [Some(vps), Some(sps), Some(pps)] = payloads else {
                return false;
            };
            self.hevc_repeats_checked = check_parameter_sets(vps, sps, pps).is_ok();
        }
        self.hevc_repeats_checked
    }

    fn poll(
        &mut self,
        packet: &Packet,
        chain: Chain,
        first_packet: bool,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Observed> {
        let raw = packet.packet.data.as_ref();
        while self.cursor != raw.len() {
            if cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            if self.nals == 128 {
                return Ok(Observed::NotReady);
            }
            if !work.try_charge(1) {
                return Ok(Observed::Pending);
            }
            let (nal, consumed) = split_nal(&raw[self.cursor..], chain.length)?;
            if (self.picture || !self.repeats_parameter_set(&chain, packet, nal))
                && let hevc::StartupNal::Picture {
                    first,
                    random_access,
                    pps,
                } = picture_nal(chain.codec, nal, chain.reorders)?
            {
                if pps != chain.pps || first == self.picture || (first_packet && !random_access) {
                    return Ok(Observed::NotReady);
                }
                self.picture = true;
            }
            self.cursor += consumed;
            self.nals += 1;
        }
        Ok(Observed::decided(self.picture))
    }
}

fn split_nal(raw: &[u8], width: LengthSize) -> Result<(&[u8], usize)> {
    let width = usize::from(width.bytes());
    let (prefix, rest) = raw.split_at_checked(width).ok_or(Error::Truncated)?;
    let size = prefix
        .iter()
        .fold(0, |size, &byte| (size << 8) | usize::from(byte));
    let nal = rest.get(..size).ok_or(Error::Truncated)?;
    Ok((nal, width + size))
}
