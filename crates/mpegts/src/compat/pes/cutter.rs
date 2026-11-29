//! The PES packets the demuxer hands a decoder, for any stream type.
//!
//! A packet starts at a payload unit start and ends at its declared length, at
//! the next unit start or at the end of the input, whichever comes first. The
//! header is read as far as its timestamps; marker bits and the remaining
//! optional fields are not checked. Continuity counters are not checked either:
//! a repeated or missing transport packet changes the data as it arrives.
use super::observer::DemuxBoundary;
use crate::pes::{
    HEADER_MAX, HeaderStage, HeaderTarget, PacketPrefix, body_bytes, stream_id, timestamp_bits,
};
use crate::transport::TransportPacket;
use crate::{ParseLimits, checked_pid, limit};
use triergon_core::{Budget, BudgetVec, Bytes, Error, Result};

/// How far after the last PCR the demuxer lets a teletext PTS lie, in 90 kHz
/// ticks.
const PCR_LEAD: u64 = 12_654;

/// One PES packet as the demuxer emits it: its timestamps, the program clock
/// when it started and its data bytes, which are never empty.
#[derive(Debug)]
pub struct CutPes {
    /// The PES stream ID from the packet's header.
    pub stream_id: u8,
    /// The raw 33-bit PTS in 90 kHz ticks, when the header carries one.
    pub pts_raw33: Option<u64>,
    /// The raw 33-bit DTS in 90 kHz ticks, when the header carries one.
    pub dts_raw33: Option<u64>,
    /// The base of the last PCR on the program's PCR PID before the packet's
    /// unit start, if any.
    pub pcr_base: Option<u64>,
    /// [`DemuxBoundary::FiniteLength`] when the declared length was reached.
    pub boundary: DemuxBoundary,
    /// The PES payload bytes after the header; never empty.
    pub data: Bytes,
}

impl CutPes {
    /// The PTS the demuxer gives a teletext packet ([`pcr_bounded_pts`]).
    pub fn pcr_bounded_pts(&self) -> Option<u64> {
        pcr_bounded_pts(self.pts_raw33, self.pcr_base)
    }
}

/// The PTS the demuxer gives a teletext packet whose raw PTS is `pts_raw33`
/// and whose unit start followed the PCR base `pcr_base`: none before the
/// program's first PCR, otherwise the PTS kept within 12,654 ticks (about
/// 141 ms) after that PCR. The upper tick saturates at `u64::MAX`.
#[must_use]
pub fn pcr_bounded_pts(pts_raw33: Option<u64>, pcr_base: Option<u64>) -> Option<u64> {
    let pcr = pcr_base?;
    Some(pts_raw33?.clamp(pcr, pcr.saturating_add(PCR_LEAD)))
}

#[derive(Debug)]
enum State {
    /// Waiting for a unit start.
    Idle,
    /// Collecting header bytes into `PesCutter::header` up to `target`.
    Header(HeaderTarget),
    /// Collecting data: `remaining` bytes for a declared length.
    Data {
        head: Head,
        remaining: Option<usize>,
        data: BudgetVec<u8>,
    },
}

#[derive(Clone, Copy, Debug)]
struct Head {
    stream_id: u8,
    pts_raw33: Option<u64>,
    dts_raw33: Option<u64>,
    pcr_base: Option<u64>,
}

/// Cuts the transport packets of one PID into [`CutPes`] packets.
///
/// Push every transport packet of the program in source order (packets of
/// other PIDs only update the program clock), then take the packets the push
/// completed with [`Self::pop`]; [`Self::finish`] ends the input.
#[derive(Debug)]
pub struct PesCutter {
    pid: u16,
    pcr_pid: Option<u16>,
    pcr_base: Option<u64>,
    budget: Budget,
    limits: ParseLimits,
    state: State,
    // Sharing the staged header storage added 120,395 instructions to SCTE-20.
    header: [u8; HEADER_MAX],
    used: usize,
    /// At most the packet a unit start ends and the one it starts.
    ready: [Option<CutPes>; 2],
    ended: bool,
}

impl PesCutter {
    /// Data is allocated from `budget`; a packet longer than
    /// `limits.pes_bytes` is an error.
    pub fn new(pid: u16, budget: Budget, limits: ParseLimits) -> Result<Self> {
        checked_pid(pid)?;
        Ok(Self {
            pid,
            pcr_pid: None,
            pcr_base: None,
            budget,
            limits: limits.validate()?,
            state: State::Idle,
            header: [0; HEADER_MAX],
            used: 0,
            ready: [None, None],
            ended: false,
        })
    }

    /// The 13-bit PID this cutter cuts.
    pub fn pid(&self) -> u16 {
        self.pid
    }

    /// The program's PCR PID, as its current PMT names it.
    pub fn set_pcr_pid(&mut self, pid: Option<u16>) {
        self.pcr_pid = pid;
    }

    /// Feed a carrier. The selected PID contributes payload and the PCR PID can
    /// supply a clock. Pending output or a push after logical EOF returns `Invalid`.
    /// Malformed PES, an over-limit extent and allocation failures propagate.
    /// A finite PES charges its declared payload capacity and shared owner
    /// together before admitting its first payload bytes. If reserving the
    /// body fails, the carrier that completed the header can be retried.
    pub fn push(&mut self, packet: &TransportPacket) -> Result<()> {
        if self.ended {
            return Err(Error::Invalid("PES packet after the end"));
        }
        if self.ready.iter().any(Option::is_some) {
            return Err(Error::Invalid("PES output not taken"));
        }
        if Some(packet.pid) == self.pcr_pid
            && let Some(pcr) = packet.adaptation.as_ref().and_then(|a| a.pcr)
        {
            self.pcr_base = Some(pcr.base);
        }
        if packet.pid != self.pid {
            return Ok(());
        }
        let Some(payload) = packet.payload.as_ref() else {
            return Ok(());
        };
        if packet.payload_unit_start {
            self.end(DemuxBoundary::NextPesStart)?;
            self.used = 0;
            self.state = State::Header(HeaderTarget::PACKET_PREFIX);
        }
        self.consume(payload.as_ref())
    }

    /// The next packet the last push or [`Self::finish`] completed.
    pub fn pop(&mut self) -> Option<CutPes> {
        self.ready.iter_mut().find_map(Option::take)
    }

    /// Declare logical EOF and complete a nonempty pending packet, if any.
    /// A refused allocation leaves the pending PES available to finish.
    pub fn finish(&mut self) -> Result<()> {
        self.end_with::<true>(DemuxBoundary::LogicalEof)?;
        self.ended = true;
        Ok(())
    }

    fn consume(&mut self, mut bytes: &[u8]) -> Result<()> {
        let input_len = bytes.len();
        loop {
            match &mut self.state {
                State::Idle => return Ok(()),
                State::Header(boundary) => {
                    let boundary = *boundary;
                    let target = boundary.bytes();
                    let count = (target - self.used).min(bytes.len());
                    self.header[self.used..self.used + count].copy_from_slice(&bytes[..count]);
                    self.used += count;
                    bytes = &bytes[count..];
                    if self.used < target {
                        return Ok(());
                    }
                    self.state = self.after_header(boundary)?;
                }
                State::Data {
                    remaining, data, ..
                } => {
                    // Sharing completion and surplus with the other cutters added 24,948 SCTE-20 instructions.
                    let count = body_bytes(bytes.len(), *remaining);
                    let length = data.len() + count;
                    if length > self.limits.pes_bytes {
                        return Err(limit(length, self.limits.pes_bytes));
                    }
                    if length > data.capacity() {
                        let reservation = if let Some(remaining) = remaining {
                            // The first finite allocation admits the whole declared body.
                            // It also owns the charge required to publish the shared bytes.
                            let target = (*remaining).min(self.limits.pes_bytes);
                            BudgetVec::try_with_owner_capacity(data.budget(), target)
                                .map(|buffer| *data = buffer)
                        } else {
                            let wanted = (2 * data.capacity()).clamp(length, self.limits.pes_bytes);
                            data.try_reserve_exact(wanted - data.len())
                        };
                        if let Err(error) = reservation {
                            self.rewind_header(input_len - bytes.len());
                            return Err(error);
                        }
                    }
                    data.try_extend_from_slice(&bytes[..count])?;
                    if let Some(remaining) = remaining {
                        *remaining -= count;
                        if *remaining == 0 {
                            // Bytes after the declared length are not PES data.
                            return self.end(DemuxBoundary::FiniteLength);
                        }
                    }
                    return Ok(());
                }
            }
        }
    }

    // Restore only the header prefix admitted before the refused carrier.
    #[cold]
    #[inline(never)]
    fn rewind_header(&mut self, consumed: usize) {
        if consumed == 0 {
            return;
        }
        self.used -= consumed;
        let next = if self.used < HeaderTarget::PACKET_PREFIX.bytes() {
            HeaderTarget::PACKET_PREFIX
        } else if self.used < HeaderTarget::OPTIONAL_PREFIX.bytes() {
            HeaderTarget::OPTIONAL_PREFIX
        } else {
            HeaderTarget::with_optional_data(self.header[8])
        };
        self.state = State::Header(next);
    }

    /// The next state once `self.used` header bytes are in.
    fn after_header(&self, boundary: HeaderTarget) -> Result<State> {
        let header = &self.header[..self.used];
        if matches!(boundary.stage(), HeaderStage::PacketPrefix) {
            let Some(prefix) = PacketPrefix::read(header) else {
                return Ok(State::Idle);
            };
            if !has_optional_header(prefix.stream_id()) {
                return self.data(header, None, None);
            }
            return Ok(State::Header(HeaderTarget::OPTIONAL_PREFIX));
        }
        let target = HeaderTarget::with_optional_data(header[8]);
        if self.used < target.bytes() {
            return Ok(State::Header(target));
        }
        let flags = header[7] >> 6;
        let pts = (flags & 2 != 0)
            .then(|| header.get(9..14))
            .flatten()
            .map(timestamp_bits);
        let dts = (flags == 3)
            .then(|| header.get(14..19))
            .flatten()
            .map(timestamp_bits);
        self.data(header, pts, dts)
    }

    fn data(&self, header: &[u8], pts: Option<u64>, dts: Option<u64>) -> Result<State> {
        let prefix = PacketPrefix::read(header).ok_or(Error::Invalid("PES start code"))?;
        let remaining = prefix
            .declared_total()
            .map(|total| total.saturating_sub(header.len()));
        if remaining == Some(0) {
            return Ok(State::Idle);
        }
        Ok(State::Data {
            head: Head {
                stream_id: prefix.stream_id(),
                pts_raw33: pts,
                dts_raw33: dts,
                pcr_base: self.pcr_base,
            },
            remaining,
            data: BudgetVec::new(&self.budget),
        })
    }

    /// Ends the packet in progress at `boundary`; one with data becomes ready.
    // Retaining a refused publication with a separate buffer slot adds 9,058 instructions to the second MPEG-2 caption packet.
    fn end(&mut self, boundary: DemuxBoundary) -> Result<()> {
        self.end_with::<false>(boundary)
    }

    fn end_with<const KEEP_ON_REFUSAL: bool>(&mut self, boundary: DemuxBoundary) -> Result<()> {
        let State::Data {
            head,
            remaining,
            data,
        } = std::mem::replace(&mut self.state, State::Idle)
        else {
            return Ok(());
        };
        if data.is_empty() {
            return Ok(());
        }
        let data = data.freeze().map_err(|failure| {
            if KEEP_ON_REFUSAL {
                self.state = State::Data {
                    head,
                    remaining,
                    data: failure.value,
                };
            }
            failure.error
        })?;
        let slot = self
            .ready
            .iter_mut()
            .find(|slot| slot.is_none())
            .ok_or(Error::Invalid("PES output not taken"))?;
        *slot = Some(CutPes {
            stream_id: head.stream_id,
            pts_raw33: head.pts_raw33,
            dts_raw33: head.dts_raw33,
            pcr_base: head.pcr_base,
            boundary,
            data,
        });
        Ok(())
    }
}

/// Whether PES packets of `stream_id` carry the optional header with the
/// timestamps (H.222.0 2.4.3.7): all but the program stream map, padding,
/// private stream 2, ECM, EMM, DSM-CC, H.222.1 type E and the program stream
/// directory.
fn has_optional_header(stream_id: u8) -> bool {
    !matches!(
        stream_id,
        stream_id::PROGRAM_STREAM_MAP
            | stream_id::PADDING_STREAM
            | stream_id::PRIVATE_STREAM_2
            | stream_id::ECM_STREAM
            | stream_id::EMM_STREAM
            | stream_id::DSMCC_STREAM
            | stream_id::H222_1_TYPE_E
            | stream_id::PROGRAM_STREAM_DIRECTORY
    )
}
