//! Packet clock projection shared by the selected AVC and HEVC feeds.
use super::{
    Association, FeedCodec, MatroskaFeedPacket, MatroskaFeedPayload, MatroskaPacketTiming,
    MatroskaTrackFeed,
};
use triergon_core::{Error, Result};
use triergon_framing::{
    avc::{self, AvcAnnexBConfig},
    nal::{Codec, NalHeader},
};
use triergon_matroska::TypedPacket as Packet;
use triergon_raw_video::hevc_startup as hevc;

/// One timing projection for an ordered progressive AVC feed, beginning at
/// an admitted IDR. Observe each checked sample once.
#[derive(Debug)]
pub struct MatroskaAvcClock<'feed> {
    association: &'feed Association,
    config: &'feed AvcAnnexBConfig,
    clock: DecodeClock,
}

impl MatroskaTrackFeed {
    /// Bind a demux packet clock to this feed's single AVC parameter-set
    /// chain. An AAC feed returns `None`.
    pub fn demux_avc_clock(&self) -> Result<Option<MatroskaAvcClock<'_>>> {
        let FeedCodec::Avc(config) = &self.codec else {
            return Ok(None);
        };
        let (pps, reorder) = avc_chain(config.record().nals().map(|nal| nal.source_bytes()))?;
        Ok(Some(MatroskaAvcClock {
            association: &self.association,
            config,
            clock: DecodeClock::new(Codec::Avc, pps, reorder),
        }))
    }
}

impl MatroskaAvcClock<'_> {
    /// Project the packet's demux presentation and decode clocks. Source
    /// timing remains available on the supplied packet.
    pub fn observe(&mut self, packet: &MatroskaFeedPacket<'_>) -> Result<MatroskaPacketTiming> {
        let MatroskaFeedPayload::Avc(unit) = &packet.payload else {
            return Err(Error::Invalid("AVC demux clock requires an AVC packet"));
        };
        if !self.association.matches(packet.source)
            || !std::ptr::eq(self.config, unit.configuration())
        {
            return Err(Error::Invalid(
                "AVC packet belongs to a different feed or configuration",
            ));
        }
        self.clock
            .observe(packet.source, unit.source_nals(), |_| Ok(false), |_| None)
    }
}

#[derive(Debug)]
pub(super) struct DecodeClock {
    codec: Codec,
    pps: u8,
    reorder: usize,
    pts: [Option<i64>; 17],
    started: bool,
    valid: bool,
}

impl DecodeClock {
    pub(super) fn new(codec: Codec, pps: u8, reorder: u8) -> Self {
        Self {
            codec,
            pps,
            reorder: usize::from(reorder),
            pts: [None; 17],
            started: false,
            valid: true,
        }
    }

    pub(super) fn observe<'a>(
        &mut self,
        source: &Packet,
        nals: impl Iterator<Item = &'a [u8]>,
        repeated_parameter_set: impl FnMut(&[u8]) -> Result<bool>,
        fallback_duration: impl FnOnce(u64) -> Option<u64>,
    ) -> Result<MatroskaPacketTiming> {
        if !self.valid {
            return Err(Error::Invalid(
                "video demux clock cannot continue after an invalid sample",
            ));
        }
        let timing = source.packet.timing;
        if timing.frames != 1 {
            self.valid = false;
            return Err(Error::Unsupported(
                "video demux clock requires one frame per packet",
            ));
        }
        if let Err(error) = self.validate_picture(nals, repeated_parameter_set) {
            self.valid = false;
            return Err(error);
        }
        let exact = triergon_matroska::compat::clock::packet_timing(timing)?;
        let pts_ns = exact
            .pts
            .map(triergon_matroska::timing::ExactTime::rounded_ns)
            .transpose()?;
        let duration_ns = match exact.duration {
            Some(duration) => Some(duration.rounded_duration_ns()?),
            None => fallback_duration(timing.scale_ns.get()),
        };
        self.started = true;
        let dts_ns = pts_ns.and_then(|pts| self.push_pts(pts));
        Ok(MatroskaPacketTiming {
            pts_ns,
            dts_ns,
            duration_ns,
        })
    }

    fn validate_picture<'a>(
        &self,
        nals: impl Iterator<Item = &'a [u8]>,
        mut repeated_parameter_set: impl FnMut(&[u8]) -> Result<bool>,
    ) -> Result<()> {
        let mut picture = false;
        for (index, nal) in nals.enumerate() {
            // Using policy errors for the three discovery and clock count bounds raises gated Matroska counts by 0.113%.
            if index == 128 {
                return Err(Error::Limit {
                    requested: index + 1,
                    maximum: 128,
                });
            }
            if !picture && repeated_parameter_set(nal)? {
                continue;
            }
            let Some((first, random_access, pps)) =
                picture_nal(self.codec, nal, self.reorder != 0)?
            else {
                continue;
            };
            if pps != self.pps || first == picture || (!self.started && !random_access) {
                return Err(Error::Unsupported(
                    "video demux clock needs one picture with the configured PPS and an initial random-access picture",
                ));
            }
            picture = true;
        }
        if !picture {
            return Err(Error::Unsupported(
                "video sample has no picture for the demux clock",
            ));
        }
        Ok(())
    }

    fn push_pts(&mut self, pts: i64) -> Option<i64> {
        self.pts[0] = Some(pts);
        for index in 0..self.reorder {
            if self.pts[index] <= self.pts[index + 1] {
                break;
            }
            self.pts.swap(index, index + 1);
        }
        self.pts[0]
    }
}

pub(super) fn avc_chain<'a>(nals: impl Iterator<Item = &'a [u8]>) -> Result<(u8, u8)> {
    let mut sps = None;
    let mut pps = None;
    for nal in nals {
        if nal.len() > 4096 {
            return Err(Error::Unsupported("AVC clock parameter-set extent"));
        }
        match NalHeader::parse(Codec::Avc, nal)? {
            NalHeader::Avc {
                nal_unit_type: avc::SPS,
                ..
            } if sps.is_none() => sps = Some(avc::read_sps_reorder(&nal[1..])?),
            NalHeader::Avc {
                nal_unit_type: avc::PPS,
                ..
            } if pps.is_none() => pps = Some(avc::read_pps_ids(&nal[1..])?),
            _ => return Err(Error::Unsupported("AVC clock parameter-set chain")),
        }
    }
    let (pps, reference) = pps.ok_or(Error::Invalid("AVC clock PPS"))?;
    let (sps, reorder) = sps.ok_or(Error::Invalid("AVC clock SPS"))?;
    if sps != reference {
        return Err(Error::Invalid("AVC clock SPS reference"));
    }
    Ok((pps, reorder))
}

/// The AVC NAL unit type of filler data (H.264 Table 7-1).
const FILLER_DATA: u8 = 12;

pub(super) fn picture_nal(
    codec: Codec,
    nal: &[u8],
    reorders: bool,
) -> Result<Option<(bool, bool, u8)>> {
    match NalHeader::parse(codec, nal)? {
        NalHeader::Avc {
            nal_unit_type: kind @ (avc::SLICE | avc::IDR),
            ..
        } => {
            let (address, slice_type, pps) = avc::read_slice_prefix(&nal[1..])?;
            if !(matches!(slice_type, 0 | 2) || reorders && slice_type == 1) {
                return Err(Error::Unsupported("AVC clock slice type"));
            }
            Ok(Some((address == 0, kind == avc::IDR, pps)))
        }
        NalHeader::Avc {
            nal_unit_type: avc::SEI | avc::AUD | FILLER_DATA,
            ..
        } => Ok(None),
        header @ NalHeader::Hevc { .. } => match hevc::startup_nal(nal, header)? {
            hevc::StartupNal::Picture {
                first,
                random_access,
                pps,
            } => Ok(Some((first, random_access, pps))),
            hevc::StartupNal::Supplemental => Ok(None),
        },
        _ => Err(Error::Unsupported("AVC clock sample NAL")),
    }
}
