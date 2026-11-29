//! The packets the demuxer still cuts from a finite PES that the source view refuses: a
//! carrier with the transport error indicator or scrambling set, a timing-header fault,
//! a rejected clock field, or a final partial carrier.
//!
//! H.222.0 (08/2023) §2.4.3.3: the transport error indicator marks an uncorrectable error and
//! scrambling a payload that is not clear. The packets keep both flags and the source's
//! diagnostic; nothing is repaired.
use crate::compat::pes::observer::{
    DemuxObserver, DemuxPacket, DemuxScope, DemuxSpan, SourceContext,
};
use crate::pes::{FORBIDDEN_TIME_FLAGS, TIMESTAMP_MARKERS, stream_id};
use crate::stream::{FaultKind, TraceFault};
use crate::transport::carrier::TS188_BYTES;
use crate::transport::{
    CarrierHeader, OPCR_WITHOUT_PCR, PCR_ENCODING, SCRAMBLED_PAYLOAD, TRANSPORT_ERROR_INDICATOR,
    TransportPacket,
};
use crate::{AssemblyStep, SourceEpochs, SourceRange};
use std::sync::atomic::{AtomicBool, Ordering};
use triergon_core::{BudgetVec, Bytes, Error, Refused, Result, SourceLocation, WorkBudget};

mod boundaries;
pub use boundaries::TransportTailConfirmation;
mod malformed;
pub use malformed::{
    MalformedInputCompletion, MalformedInputFact, MalformedInputKind, MalformedSourceDisposition,
    MalformedSourceEvent, NoPacketsConfirmation,
};

/// Which further source faults [`TransportFaultRecovery`] extracts a finite PES across; the
/// default extracts across a transport error or scrambling only.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PesFaultPolicy {
    /// Admit a finite PES whose PTS has bad marker bits or whose timing flags are forbidden, after
    /// its matching source diagnostic.
    pub timing_headers: bool,
    /// Admit a carrier rejected only for its PCR or OPCR encoding, once fully checked.
    pub rejected_clock_fields: bool,
    /// The PCR PID from the active source PMT. Only a selected AVC PID is admitted.
    pub source_pcr_pid: Option<u16>,
    /// Keep completed finite AVC packets across one unusable final TS188 carrier.
    /// Actual physical EOF and source Finished are mandatory.
    pub terminal_transport: bool,
}

/// A source fault retained by finite-PES extraction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PesFaultKind {
    /// The carrier has its transport error indicator set.
    TransportError,
    /// The carrier's transport scrambling control is nonzero.
    Scrambling,
    /// The PES PTS has invalid marker bits.
    TimestampMarkers,
    /// The PES header's timing flags take the forbidden value.
    ForbiddenTimeFlags,
    /// The PCR's reserved bits or extension are invalid.
    PcrEncoding,
    /// The adaptation field carries an OPCR without a PCR.
    OpcrWithoutPcr,
}
impl PesFaultKind {
    /// The error the source view reports for this fault.
    pub const fn source_error(self) -> Error {
        match self {
            Self::TransportError => Error::Invalid(TRANSPORT_ERROR_INDICATOR),
            Self::Scrambling => Error::Unsupported(SCRAMBLED_PAYLOAD),
            Self::TimestampMarkers => Error::Invalid(TIMESTAMP_MARKERS),
            Self::ForbiddenTimeFlags => Error::Invalid(FORBIDDEN_TIME_FLAGS),
            Self::PcrEncoding => Error::Invalid(PCR_ENCODING),
            Self::OpcrWithoutPcr => Error::Invalid(OPCR_WITHOUT_PCR),
        }
    }
    /// The layer the source view reports this fault in.
    pub fn source_layer(self) -> FaultKind {
        if matches!(self, Self::TimestampMarkers | Self::ForbiddenTimeFlags) {
            FaultKind::Pes
        } else {
            FaultKind::Transport
        }
    }
}

/// The faulted carrier as the source view saw it: accepted, or rejected by transport checks.
#[derive(Debug)]
pub enum PesFaultCarrier {
    /// An accepted transport packet.
    Transport(TransportPacket),
    /// A carrier the transport inspector rejected.
    Rejected(crate::transport::RejectedTransport),
}
impl PesFaultCarrier {
    /// The carrier's original bytes, prefix included.
    pub fn backing_bytes(&self) -> &Bytes {
        match self {
            Self::Transport(packet) => &packet.source,
            Self::Rejected(packet) => packet.bytes(),
        }
    }
    fn source_offset(&self) -> u64 {
        match self {
            Self::Transport(packet) => packet.source_offset,
            Self::Rejected(packet) => packet.source_offset(),
        }
    }
    fn source_id(&self) -> Option<triergon_core::SourceId> {
        match self {
            Self::Transport(packet) => packet.source_id,
            Self::Rejected(packet) => packet.source_id(),
        }
    }
    fn retained_storage(&self) -> [Option<&Bytes>; 6] {
        match self {
            Self::Transport(packet) => {
                let adaptation = packet.adaptation.as_ref();
                [
                    Some(&packet.source),
                    packet.prefix.as_ref(),
                    packet.payload.as_ref(),
                    adaptation.map(|field| &field.source),
                    adaptation.and_then(|field| field.private_data.as_ref()),
                    adaptation.and_then(|field| field.extension.as_ref()),
                ]
            }
            Self::Rejected(packet) => [Some(packet.bytes()), None, None, None, None, None],
        }
    }
}

/// The PES header bytes of a [`PesFaultPacket`] as encoded, with the PTS the demuxer reads from
/// them.
#[derive(Debug)]
pub struct PesFaultHeader {
    bytes: Bytes,
    pts: Option<u64>,
    markers_valid: Option<bool>,
    time_flags: u8,
}
impl PesFaultHeader {
    /// The raw PES header bytes, as encoded in the carrier.
    pub fn as_bytes(&self) -> &[u8] {
        self.bytes.as_ref()
    }
    /// The charged byte range for the encoded header, sharing the original backing.
    pub fn backing_bytes(&self) -> &Bytes {
        &self.bytes
    }
    /// The encoded 33-bit PTS, when the timing flags make it applicable.
    pub fn encoded_pts_raw33(&self) -> Option<u64> {
        self.pts
    }
    /// Always `None`: an encoded DTS is never used.
    pub fn encoded_dts_raw33(&self) -> Option<u64> {
        None
    }
    /// Marker validity for an applicable PTS field; forbidden flags leave it unknown.
    pub fn markers_valid(&self) -> Option<bool> {
        self.markers_valid
    }
    /// The 2-bit `PTS_DTS_flags` value of the header.
    pub fn time_flags(&self) -> u8 {
        self.time_flags
    }
}

/// A finite PES the demuxer cuts from a carrier the source view refused for a timing-header or
/// clock-field fault, with that refusal. Its header and clocks are not validated source
/// facts.
#[derive(Debug)]
pub struct PesFaultPacket {
    /// The program number of the observed scope.
    pub program: u16,
    /// The 13-bit PID of the observed scope.
    pub pid: u16,
    /// Where the faulted carrier begins in the source.
    pub source_origin: SourceLocation,
    /// The clock and configuration epochs of the carrier's input.
    pub source_epochs: SourceEpochs,
    /// The demuxer's byte position of the packet.
    pub position: i64,
    /// The demuxer's packet flags, as in [`DemuxPacket::flags`]; 0 for these packets.
    #[cfg(feature = "reference-trace")]
    pub flags: u32,
    /// The demuxer's duration in 90 kHz ticks; 0, its unknown sentinel.
    #[cfg(feature = "reference-trace")]
    pub duration90_raw: i64,
    /// The PES stream ID of the observed scope.
    pub stream_id: u8,
    /// The source fault the packet was extracted despite.
    pub kind: PesFaultKind,
    /// The source's own diagnostic for the fault.
    pub source_fault: TraceFault,
    /// Original carrier bytes and fields, including the rejection when transport refused it.
    pub carrier: PesFaultCarrier,
    /// The source context the carrier was pushed with.
    pub input_context: SourceContext,
    /// Event ordinal and epochs at the diagnostic that confirmed the fault.
    pub diagnostic_context: SourceContext,
    /// Original bytes from the PES start code through the declared optional-header extent.
    pub encoded_header: PesFaultHeader,
    /// Where the header bytes lie in the source.
    pub header_source_ranges: BudgetVec<SourceRange>,
    /// Payload bytes after the header.
    pub payload_len: usize,
    /// Ordered spans aliasing the original carrier payload after the PES header.
    pub spans: BudgetVec<DemuxSpan>,
}
impl PesFaultPacket {
    /// The payload bytes, one slice per span.
    pub fn payload(&self) -> impl Iterator<Item = &[u8]> {
        self.spans.as_slice().iter().map(AsRef::as_ref)
    }
}
/// One output of [`TransportFaultRecovery::poll`].
#[derive(Debug)]
#[expect(
    clippy::large_enum_variant,
    reason = "return a recovered carrier and its diagnostic without a second allocation"
)]
pub enum RecoveredPes {
    /// A packet of ordinary input, from the wrapped observer.
    Accepted(DemuxPacket),
    /// A finite PES recovered from a carrier qualified by its source diagnostic.
    Faulted(PesFaultPacket),
}

/// The selected stream recovery requires a program outside its single-stream scope.
pub const PROGRAM_LEVEL_READER_REQUIRED: Error = Error::Unsupported("needs a program-level reader");

/// A [`DemuxObserver`] that also cuts the demuxer's packet from a finite AVC PES in a TS188
/// carrier with a transport error or scrambling, and with [`PesFaultPolicy`] from the further
/// faults it names.
///
/// Ordinary carriers go to the wrapped observer. A faulted carrier must start a payload unit
/// and hold one complete nonempty finite PES with a PTS only and no other fault; its packet
/// waits for the source's own diagnostic of the fault ([`Self::confirm_source_fault`]). Other
/// faulted input is `Unsupported`. Drain [`Self::poll`] after each input: `NeedPayload` while
/// a diagnostic is awaited keeps the carrier. A clock boundary waits for the source's
/// `Timeline` ([`Self::confirm_source_timeline`]).
#[derive(Debug)]
pub struct TransportFaultRecovery {
    inner: DemuxObserver,
    pending: Option<TransportFaultJob>,
    fault: Option<Error>,
    policy: PesFaultPolicy,
    boundaries: boundaries::Boundaries,
}
impl TransportFaultRecovery {
    /// Wrap a drained, unbound observer. No storage is allocated.
    /// Rejection returns the original observer with its pending state intact.
    #[expect(
        clippy::result_large_err,
        reason = "return the original observer inline"
    )]
    pub fn new(inner: DemuxObserver) -> std::result::Result<Self, Refused<DemuxObserver>> {
        Self::with_policy(inner, PesFaultPolicy::default())
    }
    /// Enable explicit recovery policies for finite AVC in TS188. An input-bound
    /// or undrained observer is refused and returned intact.
    #[expect(
        clippy::result_large_err,
        reason = "return the original observer inline"
    )]
    pub fn with_policy(
        inner: DemuxObserver,
        policy: PesFaultPolicy,
    ) -> std::result::Result<Self, Refused<DemuxObserver>> {
        let error = inner.validate_input(None).err().or_else(|| {
            (!inner.recovery_idle()).then_some(Error::Invalid(
                "transport recovery requires drained observer",
            ))
        });
        if let Some(error) = error {
            return Err(Refused {
                error,
                value: inner,
            });
        }
        Ok(Self {
            inner,
            pending: None,
            fault: None,
            policy,
            boundaries: boundaries::Boundaries::default(),
        })
    }
    /// Bind recovery to the only elementary stream of the active PMT. Registered
    /// AVC, HEVC and AAC, DVB subtitles and signalled private audio are admitted.
    /// The observer follows the map's PCR PID and allows isolated timing and
    /// terminal transport faults under their source confirmations.
    ///
    /// Returns [`PROGRAM_LEVEL_READER_REQUIRED`] when the PMT does not describe
    /// exactly one supported stream in the selected program.
    // An out-of-line binding adds 28,750 instructions to the finite-surplus PES read.
    #[inline(always)]
    pub fn for_selected_program(
        input: &triergon_core::InputCursor,
        program: u16,
        map: &crate::psi::ProgramMap,
        epochs: SourceEpochs,
        limits: crate::ParseLimits,
    ) -> Result<Self> {
        use super::{
            DvbSubtitlesDescriptors, PrivateAudioCarriage, PrivateAudioDescriptors,
            RegisteredCarriage,
        };
        use crate::psi::{DescriptorNamespace, Descriptors, descriptor_tag, stream_type};

        let unrouted = PROGRAM_LEVEL_READER_REQUIRED;
        let [stream] = map.streams.as_slice() else {
            return Err(unrouted);
        };
        if map.header.extension != program {
            return Err(unrouted);
        }
        let descriptors = PrivateAudioDescriptors {
            program: map.program_descriptors.as_ref(),
            elementary: stream.descriptor_bytes.as_ref(),
        };
        let has_tag = |tags: &[u8]| {
            Descriptors::new(descriptors.elementary)
                .any(|entry| entry.is_ok_and(|view| tags.contains(&view.tag)))
        };
        let registered = match stream.stream_type {
            stream_type::H264 => Some(RegisteredCarriage::Avc),
            stream_type::HEVC => Some(RegisteredCarriage::Hevc),
            stream_type::AAC_ADTS => Some(RegisteredCarriage::AacAdts),
            stream_type::AAC_LATM => Some(RegisteredCarriage::AacLatm),
            _ => None,
        };
        // DVB subtitles need the declared namespace and a subtitling descriptor; AC-3
        // and E-AC-3 a DVB tag or their ATSC stream type. Nothing else is inferred.
        let dvb_subtitles = stream.stream_type == stream_type::PES_PRIVATE_DATA
            && matches!(map.descriptor_namespace, DescriptorNamespace::Dvb)
            && has_tag(&[descriptor_tag::DVB_SUBTITLING]);
        let private_audio = matches!(
            stream.stream_type,
            stream_type::ATSC_AC3 | stream_type::ATSC_EAC3
        ) || (stream.stream_type == stream_type::PES_PRIVATE_DATA
            && !dvb_subtitles
            && has_tag(&[descriptor_tag::DVB_AC3, descriptor_tag::DVB_EAC3]));
        let scope = DemuxScope {
            program,
            pid: stream.pid,
            stream_type: stream.stream_type,
            stream_id: registered
                .map_or(stream_id::PRIVATE_STREAM_1, RegisteredCarriage::stream_id),
            entity: input.source(),
            epochs,
        };
        let budget = input.budget().clone();
        let observer = if let Some(carriage) = registered {
            DemuxObserver::new_registered(scope, carriage, budget, limits)
        } else if dvb_subtitles {
            DemuxObserver::new_dvb_subtitles(
                scope,
                map.descriptor_namespace,
                DvbSubtitlesDescriptors {
                    program: descriptors.program,
                    elementary: descriptors.elementary,
                },
                budget,
                limits,
            )
        } else if private_audio {
            let carriage =
                PrivateAudioCarriage::from_observed_pmt(stream.stream_type, descriptors, limits)?;
            DemuxObserver::new_private_audio(scope, carriage, descriptors, budget, limits)
        } else {
            Err(unrouted)
        }?;
        let mut recovery = Self::with_policy(
            observer,
            PesFaultPolicy {
                timing_headers: true,
                rejected_clock_fields: true,
                source_pcr_pid: Some(map.pcr_pid),
                terminal_transport: true,
            },
        )
        .map_err(|rejected| rejected.error)?;
        recovery.bind_source_input(input)?;
        Ok(recovery)
    }

    /// The program, elementary PID, input entity and epochs accepted for recovery.
    pub fn scope(&self) -> DemuxScope {
        self.inner.scope()
    }
    /// Whether the pending original carrier still needs its source diagnostic.
    pub fn awaiting_source_fault(&self) -> bool {
        self.pending
            .as_ref()
            .is_some_and(|job| job.diagnostic.is_none())
    }
    /// Pushes the next carrier of the selected PID. A carrier with a fault this policy admits is
    /// held
    /// until its source diagnostic arrives; any other carrier goes to the wrapped observer.
    ///
    /// Refuses the carrier intact while a pushed carrier is not drained, after a terminal boundary,
    /// or once the recovery has failed.
    #[expect(
        clippy::result_large_err,
        reason = "return the original charged carrier inline"
    )]
    pub fn push(
        &mut self,
        packet: TransportPacket,
        context: SourceContext,
    ) -> std::result::Result<(), Refused<TransportPacket>> {
        let error = self
            .fault
            .or_else(|| self.boundaries.input_error())
            .or_else(|| {
                self.pending
                    .as_ref()
                    .map(|_| Error::Invalid("transport recovery input not drained"))
            });
        if let Some(error) = error {
            return Err(Refused {
                error,
                value: packet,
            });
        }
        if packet.transport_error || packet.scrambling != 0 {
            self.pending = Some(TransportFaultJob::new(packet, context, &self.inner, None)?);
            Ok(())
        } else if self.policy.timing_headers && video_timing_hint(&packet) {
            self.pending = Some(TransportFaultJob::new_header(packet, context, &self.inner)?);
            Ok(())
        } else {
            self.push_ordinary(packet, context)
        }
    }
    /// Seal the source diagnosis of the pending carrier. An absent staged carrier
    /// or a mismatch in the diagnostic, source range or event context is refused.
    /// A mismatch leaves the original carrier available for retry.
    pub fn confirm_source_fault(
        &mut self,
        fault: &TraceFault,
        context: SourceContext,
    ) -> Result<()> {
        if let Some(error) = self.fault {
            return Err(error);
        }
        self.pending
            .as_mut()
            .ok_or(Error::Invalid("no transport fault awaiting diagnostic"))?
            .confirm(fault, context)
    }
    /// Declares logical end of the source.
    ///
    /// Fails with `Invalid` while a pushed carrier is not drained, and with the recovery's stopping
    /// error once it has failed.
    pub fn end_of_source(&mut self) -> Result<()> {
        if let Some(error) = self.fault {
            return Err(error);
        }
        if self.pending.is_some() {
            return Err(Error::Invalid("transport recovery input not drained"));
        }
        self.boundaries.check_end()?;
        self.inner.end_of_source()
    }
    /// Stage an opaque carrier whose sole transport rejection is its PCR or OPCR field.
    /// The policy must enable this case, and the preceding carrier must be drained.
    /// A refusal returns the original diagnostic intact.
    #[expect(
        clippy::result_large_err,
        reason = "return the original charged diagnostic inline"
    )]
    pub fn push_rejected_fault(
        &mut self,
        fault: TraceFault,
        context: SourceContext,
    ) -> std::result::Result<(), Refused<TraceFault>> {
        let error = self
            .fault
            .or_else(|| self.boundaries.input_error())
            .or_else(|| {
                self.pending
                    .as_ref()
                    .map(|_| Error::Invalid("transport recovery input not drained"))
            })
            .or_else(|| {
                (!self.policy.rejected_clock_fields)
                    .then_some(Error::Unsupported("rejected clock recovery disabled"))
            });
        if let Some(error) = error {
            return Err(Refused {
                error,
                value: fault,
            });
        }
        self.pending = Some(TransportFaultJob::new_rejected(
            fault,
            context,
            &self.inner,
        )?);
        Ok(())
    }
    /// Advances within `work`: returns an accepted or recovered packet, `NeedPayload` when more
    /// input
    /// or the pending carrier's diagnostic is needed, `Yield` when `work` is spent, or `Finished`.
    ///
    /// Fails with `Unsupported` for a fault outside the admitted contexts and with the wrapped
    /// observer's errors. Any error other than `Backpressure`, `Allocation` or `Cancelled` is
    /// returned by every later call.
    pub fn poll(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<AssemblyStep<RecoveredPes>> {
        if let Some(error) = self.fault {
            return Err(error);
        }
        let result = self.poll_inner(work, cancel);
        if let Ok(AssemblyStep::Output(RecoveredPes::Accepted(packet))) = &result {
            self.boundaries.note_packet(packet);
        }
        if let Err(error) = result
            && !crate::retryable(error)
        {
            self.fault = Some(error);
        }
        result
    }
    fn poll_inner(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<AssemblyStep<RecoveredPes>> {
        let Some(job) = self.pending.as_mut() else {
            return self
                .inner
                .poll(work, cancel)
                .map(|step| step.map(RecoveredPes::Accepted));
        };
        Ok(match job.poll(&self.inner, work, cancel)? {
            AssemblyStep::Output(publication) => {
                let job = self
                    .pending
                    .take()
                    .ok_or(Error::Internal("transport fault input missing"))?;
                AssemblyStep::Output(RecoveredPes::Faulted(
                    job.finish(publication, &mut self.inner),
                ))
            }
            AssemblyStep::Yield => AssemblyStep::Yield,
            AssemblyStep::NeedPayload => AssemblyStep::NeedPayload,
            AssemblyStep::Finished => {
                return Err(Error::Internal("transport fault ended before output"));
            }
        })
    }
}

/// Whether `packet` starts a PES on video stream 0xE0 whose `PTS_DTS_flags` take the
/// forbidden value `01`, or whose lone PTS has a wrong prefix or marker bit.
pub(crate) fn video_timing_hint(packet: &TransportPacket) -> bool {
    let Some(body) = packet.payload.as_ref().map(AsRef::as_ref) else {
        return false;
    };
    packet.payload_unit_start
        && body.len() >= 9
        && body[..4] == [0, 0, 1, stream_id::VIDEO_FIRST]
        && (body[7] >> 6 == 1
            || (body[7] >> 6 == 2
                && body.len() >= 14
                && (body[9] >> 4 != 2
                    || body[9] & 1 == 0
                    || body[11] & 1 == 0
                    || body[13] & 1 == 0)))
}

/// The header of a selected diagnostic's carrier `raw`: one that starts a payload unit on
/// `pid` with an adaptation field and a payload, the payload at `start`, after an
/// adaptation field of at least one byte.
// Inlined into `TransportFaultRecovery::poll` it measured +0.084% on a PES fault workload.
#[inline(never)]
fn diagnostic_header(raw: &[u8], pid: u16, start: usize) -> Option<CarrierHeader> {
    let header = CarrierHeader::parse(raw).ok()?;
    let payload_start = 5 + usize::from(*raw.get(4)?);
    (header.pusi
        && header.pid == pid
        && header.afc == 3
        && start == payload_start
        && (6..=TS188_BYTES).contains(&start))
    .then_some(header)
}

#[derive(Clone, Copy, Debug)]
#[repr(u8)]
enum FaultPhase {
    CheckEnvelope = 0,
    CheckPrefix = 1,
    CheckLength(u16) = 2,
    CheckFlags = 3,
    CheckTimestamp = 4,
    ReserveHeaderRange = 5,
    RecordHeaderRange = 6,
    ReservePayloadSpan = 7,
    RecordPayloadSpan = 8,
    RecordHeader(u8) = 9,
    Complete = 10,
}

pub(crate) struct FaultPublication {
    source_fault: TraceFault,
    diagnostic_context: SourceContext,
    header: PesFaultHeader,
    payload_len: u8,
}

/// One damaged carrier being checked and cut into a packet, phase by phase. The
/// comparison-only selected-AVC view stages its carriers as these jobs too.
#[derive(Debug)]
pub(crate) struct TransportFaultJob {
    carrier: PesFaultCarrier,
    kind: PesFaultKind,
    input: SourceContext,
    diagnostic: Option<(TraceFault, SourceContext)>,
    start: usize,
    phase: FaultPhase,
    pts: Option<u64>,
    header_len: usize,
    position: i64,
    header_ranges: BudgetVec<SourceRange>,
    spans: BudgetVec<DemuxSpan>,
}
impl TransportFaultJob {
    #[expect(
        clippy::result_large_err,
        reason = "recover original charged input without allocating"
    )]
    pub(crate) fn new(
        packet: TransportPacket,
        input: SourceContext,
        inner: &DemuxObserver,
        cursor: Option<&triergon_core::InputCursor>,
    ) -> std::result::Result<Self, Refused<TransportPacket>> {
        Self::from_transport(packet, input, inner, cursor, false)
    }
    /// The job for an accepted carrier whose PES header has a timing fault.
    #[expect(
        clippy::result_large_err,
        reason = "return the original charged transport inline"
    )]
    fn new_header(
        packet: TransportPacket,
        input: SourceContext,
        inner: &DemuxObserver,
    ) -> std::result::Result<Self, Refused<TransportPacket>> {
        Self::from_transport(packet, input, inner, None, true)
    }
    #[expect(
        clippy::result_large_err,
        reason = "return the original charged transport inline"
    )]
    fn from_transport(
        packet: TransportPacket,
        input: SourceContext,
        inner: &DemuxObserver,
        cursor: Option<&triergon_core::InputCursor>,
        header_fault: bool,
    ) -> std::result::Result<Self, Refused<TransportPacket>> {
        let admission = (|| {
            let budget = inner.transport_fault_input(&packet, input, cursor)?;
            if packet.source.len() != TS188_BYTES
                || packet.prefix.is_some()
                || !packet.payload_unit_start
            {
                return Err(Error::Unsupported(
                    "selected diagnostic envelope unobserved",
                ));
            }
            let body = packet
                .payload
                .as_ref()
                .ok_or(Error::Unsupported("selected diagnostic no payload"))?;
            let start = usize::try_from(
                packet
                    .payload_source_offset
                    .checked_sub(packet.source_offset)
                    .ok_or(Error::Overflow)?,
            )
            .map_err(|_| Error::Overflow)?;
            if start.checked_add(body.len()) != Some(TS188_BYTES) {
                return Err(Error::Invalid("selected diagnostic payload extent"));
            }
            let kind = match (packet.transport_error, packet.scrambling, header_fault) {
                (false, 0, true) => {
                    if body.as_ref().get(7).is_some_and(|flags| flags >> 6 == 1) {
                        PesFaultKind::ForbiddenTimeFlags
                    } else {
                        PesFaultKind::TimestampMarkers
                    }
                }
                (true, 0, false) => PesFaultKind::TransportError,
                (false, 1..=3, false) => PesFaultKind::Scrambling,
                _ => {
                    return Err(Error::Unsupported(
                        "selected diagnostic additional transport fault/context",
                    ));
                }
            };
            Ok((
                kind,
                start,
                inner.media_position(packet.source_offset)?,
                BudgetVec::new(budget),
                BudgetVec::new(budget),
            ))
        })();
        let (kind, start, position, header_ranges, spans) = match admission {
            Ok(value) => value,
            Err(error) => {
                return Err(Refused {
                    error,
                    value: packet,
                });
            }
        };
        Ok(Self {
            carrier: PesFaultCarrier::Transport(packet),
            kind,
            input,
            diagnostic: None,
            start,
            phase: FaultPhase::CheckEnvelope,
            pts: None,
            header_len: 0,
            position,
            header_ranges,
            spans,
        })
    }
    /// The job for a carrier the source view rejected only for its PCR or OPCR field.
    #[expect(
        clippy::result_large_err,
        reason = "return the original charged diagnostic inline"
    )]
    fn new_rejected(
        fault: TraceFault,
        input: SourceContext,
        inner: &DemuxObserver,
    ) -> std::result::Result<Self, Refused<TraceFault>> {
        let admission = (|| {
            let rejected = fault
                .rejected
                .as_ref()
                .ok_or(Error::Invalid("rejected carrier missing"))?;
            let budget = inner.rejected_fault_input(rejected, input)?;
            let kind = match rejected.error() {
                Error::Invalid(PCR_ENCODING) => PesFaultKind::PcrEncoding,
                Error::Invalid(OPCR_WITHOUT_PCR) => PesFaultKind::OpcrWithoutPcr,
                _ => return Err(Error::Unsupported("rejected clock source fault unobserved")),
            };
            let envelope = rejected.envelope();
            if fault.kind != FaultKind::Transport
                || fault.pid.is_some()
                || fault.error != kind.source_error()
                || fault.location.source != inner.scope().entity
                || fault.location.offset != rejected.source_offset()
                || !rejected.fully_checked()
                || rejected.secondary_error().is_some()
                || rejected.format() != crate::PacketFormat::Ts188
                || rejected.bytes().len() != TS188_BYTES
                || envelope.header.pid != inner.scope().pid
                || !envelope.header.pusi
                || envelope.header.tei
                || envelope.header.scrambling != 0
                || envelope.header.afc != 3
                || envelope.flags
                    != (if kind == PesFaultKind::PcrEncoding {
                        16
                    } else {
                        8
                    })
            {
                return Err(Error::Unsupported(
                    "rejected clock is not the sole checked source fault",
                ));
            }
            Ok((
                rejected.clone(),
                kind,
                envelope.payload_start,
                inner.media_position(rejected.source_offset())?,
                BudgetVec::new(budget),
                BudgetVec::new(budget),
            ))
        })();
        let (rejected, kind, start, position, header_ranges, spans) = match admission {
            Ok(value) => value,
            Err(error) => {
                return Err(Refused {
                    error,
                    value: fault,
                });
            }
        };
        Ok(Self {
            carrier: PesFaultCarrier::Rejected(rejected),
            kind,
            input,
            diagnostic: Some((fault, input)),
            start,
            phase: FaultPhase::CheckEnvelope,
            pts: None,
            header_len: 0,
            position,
            header_ranges,
            spans,
        })
    }
    pub(crate) fn confirm(&mut self, fault: &TraceFault, context: SourceContext) -> Result<()> {
        if self.diagnostic.is_some()
            || fault.rejected.is_some()
            || fault.kind != self.kind.source_layer()
            || fault.error != self.kind.source_error()
            || fault.pid
                != Some(
                    u16::from(self.carrier.backing_bytes().as_ref()[1] & 31) << 8
                        | u16::from(self.carrier.backing_bytes().as_ref()[2]),
                )
            || fault.location.source
                != self
                    .carrier
                    .source_id()
                    .ok_or(Error::Invalid("transport fault source missing"))?
            || fault.location.offset != self.carrier.source_offset()
            || context.epochs != self.input.epochs
            || context.byte_run_epoch.is_some()
            || context.source_event_ordinal <= self.input.source_event_ordinal
        {
            return Err(Error::Invalid(
                "selected source diagnostic context mismatch",
            ));
        }
        self.diagnostic = Some((fault.clone(), context));
        Ok(())
    }
    /// Only turn pressure into a limit when storage retained by this operation
    /// cannot fit even after every external reservation/output is released.
    fn check_reservation(&self, inner: &DemuxObserver, result: Result<()>) -> Result<()> {
        if matches!(result, Err(Error::Backpressure { .. })) {
            let budget = self.header_ranges.budget();
            let storage = self.carrier.retained_storage();
            let mut minimum = triergon_core::Budget::control_storage_bytes()
                .checked_add(inner.recovery_storage_bytes()?)
                .ok_or(Error::Overflow)?;
            for (index, bytes) in storage.iter().enumerate() {
                if let Some(bytes) = bytes
                    && bytes.belongs_to(budget)
                    && !storage[..index]
                        .iter()
                        .flatten()
                        .any(|prior| prior.shares_storage_with(bytes))
                {
                    minimum = minimum
                        .checked_add(bytes.retained_storage_bytes())
                        .ok_or(Error::Overflow)?;
                }
            }
            minimum = self
                .header_ranges
                .capacity()
                .max(1)
                .checked_mul(size_of::<SourceRange>())
                .and_then(|bytes| minimum.checked_add(bytes))
                .and_then(|bytes| {
                    self.spans
                        .capacity()
                        .max(1)
                        .checked_mul(size_of::<DemuxSpan>())
                        .and_then(|spans| bytes.checked_add(spans))
                })
                .ok_or(Error::Overflow)?;
            if minimum > budget.limit() {
                return Err(Error::Limit {
                    requested: minimum,
                    maximum: budget.limit(),
                });
            }
        }
        result
    }
    /// Each phase checks at most a fixed six-byte field or commits one span action.
    pub(crate) fn poll(
        &mut self,
        inner: &DemuxObserver,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<AssemblyStep<FaultPublication>> {
        self.poll_qualified::<false>(inner, work, cancel)
    }

    fn poll_qualified<const OPCR_VIEW: bool>(
        &mut self,
        inner: &DemuxObserver,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<AssemblyStep<FaultPublication>> {
        if cancel.load(Ordering::Relaxed) {
            return Err(Error::Cancelled);
        }
        if work.remaining() == 0 {
            return Ok(AssemblyStep::Yield);
        }
        let Some((source_fault, diagnostic_context)) = self.diagnostic.take() else {
            return Ok(AssemblyStep::NeedPayload);
        };
        let checked = self.poll_confirmed::<OPCR_VIEW>(inner, work, cancel);
        if let Ok(Some((header, payload_len))) = checked {
            return Ok(AssemblyStep::Output(FaultPublication {
                source_fault,
                diagnostic_context,
                header,
                payload_len,
            }));
        }
        self.diagnostic = Some((source_fault, diagnostic_context));
        checked.map(|_| AssemblyStep::Yield)
    }

    fn poll_confirmed<const OPCR_VIEW: bool>(
        &mut self,
        inner: &DemuxObserver,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Option<(PesFaultHeader, u8)>> {
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            if !work.try_charge(1) {
                return Ok(None);
            }
            let raw = self.carrier.backing_bytes().as_ref();
            let body = raw
                .get(self.start..)
                .ok_or(Error::Invalid("selected diagnostic payload offset"))?;
            self.phase = match self.phase {
                FaultPhase::CheckEnvelope => {
                    let Some(header) = diagnostic_header(raw, inner.scope().pid, self.start) else {
                        return Err(Error::Unsupported(
                            "selected diagnostic raw envelope unobserved",
                        ));
                    };
                    if matches!(self.carrier, PesFaultCarrier::Transport(_))
                        && inner
                            .recovery_counter()
                            .is_some_and(|cc| ((cc + 1) & 15) != header.cc)
                    {
                        return Err(Error::Unsupported(
                            "selected diagnostic counter damage unobserved",
                        ));
                    }
                    let (tei, scrambling) = (header.tei, header.scrambling);
                    let flags = match self.kind {
                        PesFaultKind::PcrEncoding => 16,
                        PesFaultKind::OpcrWithoutPcr => 8,
                        _ => 0,
                    };
                    let envelope = match self.kind {
                        PesFaultKind::TransportError => tei && scrambling == 0,
                        PesFaultKind::Scrambling => !tei && scrambling != 0,
                        _ => !tei && scrambling == 0,
                    };
                    if !envelope || raw[5] != flags {
                        return Err(Error::Unsupported(
                            "selected diagnostic additional transport fault/context",
                        ));
                    }
                    if let PesFaultCarrier::Transport(packet) = &self.carrier
                        && (tei != packet.transport_error
                            || scrambling != packet.scrambling
                            || header.cc != packet.continuity_counter)
                    {
                        return Err(Error::Unsupported(
                            "selected diagnostic additional transport fault/context",
                        ));
                    }
                    FaultPhase::CheckPrefix
                }
                FaultPhase::CheckPrefix => {
                    let minimum = if OPCR_VIEW { 14 } else { 9 };
                    let unusable = Error::Unsupported(if OPCR_VIEW {
                        "rejected carrier lacks a complete AVC PES header"
                    } else {
                        "selected diagnostic PES prefix unobserved"
                    });
                    let prefix = crate::pes::PacketPrefix::read(body)
                        .filter(|prefix| prefix.stream_id() == stream_id::VIDEO_FIRST)
                        .ok_or(unusable)?;
                    if body.len() < minimum {
                        return Err(unusable);
                    }
                    FaultPhase::CheckLength(prefix.packet_length())
                }
                FaultPhase::CheckLength(length) => {
                    let cut =
                        crate::pes::BodyCut::new(body.len(), crate::pes::declared_total(length));
                    if !cut.complete || cut.surplus {
                        return Err(Error::Unsupported(if OPCR_VIEW {
                            "rejected carrier does not contain one complete finite PES"
                        } else {
                            "selected incomplete/unbounded finite PES unobserved"
                        }));
                    }
                    if body.len() > inner.limits().pes_bytes {
                        return Err(crate::limit(body.len(), inner.limits().pes_bytes));
                    }
                    FaultPhase::CheckFlags
                }
                FaultPhase::CheckFlags => {
                    let forbidden = self.kind == PesFaultKind::ForbiddenTimeFlags;
                    if body[6] != 0x80
                        || body[7] != (if forbidden { 0x40 } else { 0x80 })
                        || (!forbidden && body[8] != 5)
                        || (forbidden && !matches!(body[8], 0 | 5))
                    {
                        return Err(Error::Unsupported(if OPCR_VIEW {
                            "rejected PES requires an MPEG-2 PTS-only header with no extra flags"
                        } else {
                            "selected diagnostic additional header fault/context"
                        }));
                    }
                    self.header_len = crate::pes::HeaderTarget::with_optional_data(body[8]).bytes();
                    if !OPCR_VIEW && body.len() <= self.header_len {
                        return Err(Error::Unsupported(
                            "selected diagnostic empty/truncated PES unobserved",
                        ));
                    }
                    FaultPhase::CheckTimestamp
                }
                FaultPhase::CheckTimestamp => {
                    if self.header_len == 14 {
                        let time = &body[9..14];
                        let markers = crate::pes::timestamp_markers(time);
                        if time[0] >> 4 != 2
                            || markers == (self.kind == PesFaultKind::TimestampMarkers)
                        {
                            return Err(if OPCR_VIEW {
                                Error::Invalid("invalid PTS prefix or marker bits in rejected PES")
                            } else {
                                Error::Unsupported(
                                    "selected diagnostic additional timestamp fault/prefix",
                                )
                            });
                        }
                        if self.kind != PesFaultKind::ForbiddenTimeFlags {
                            self.pts = Some(crate::pes::timestamp_bits(time));
                        }
                    }
                    FaultPhase::ReserveHeaderRange
                }
                FaultPhase::ReserveHeaderRange => {
                    let result = self.header_ranges.try_reserve_exact(1);
                    if OPCR_VIEW {
                        result?;
                    } else {
                        self.check_reservation(inner, result)?;
                    }
                    FaultPhase::RecordHeaderRange
                }
                FaultPhase::RecordHeaderRange => {
                    self.header_ranges
                        .try_push(SourceRange {
                            entity: inner.scope().entity,
                            offset: self.carrier.source_offset() + self.start as u64,
                            bytes: self.header_len,
                        })
                        .map_err(|failure| failure.error)?;
                    FaultPhase::ReservePayloadSpan
                }
                FaultPhase::ReservePayloadSpan => {
                    let result = self.spans.try_reserve_exact(1);
                    if OPCR_VIEW {
                        result?;
                    } else {
                        self.check_reservation(inner, result)?;
                    }
                    FaultPhase::RecordPayloadSpan
                }
                FaultPhase::RecordPayloadSpan => {
                    if OPCR_VIEW && body.len() == self.header_len {
                        return Err(Error::Unsupported(
                            "rejected carrier has an empty PES payload",
                        ));
                    }
                    let payload_len = body.len() - self.header_len;
                    self.spans
                        .try_push(DemuxSpan {
                            bytes: self
                                .carrier
                                .backing_bytes()
                                .slice(self.start + self.header_len..TS188_BYTES)?,
                            source: SourceRange {
                                entity: inner.scope().entity,
                                offset: self.carrier.source_offset()
                                    + (self.start + self.header_len) as u64,
                                bytes: payload_len,
                            },
                            transport: SourceRange {
                                entity: inner.scope().entity,
                                offset: self.carrier.source_offset(),
                                bytes: TS188_BYTES,
                            },
                            context: self.input,
                        })
                        .map_err(|failure| failure.error)?;
                    FaultPhase::RecordHeader(payload_len as u8)
                }
                FaultPhase::RecordHeader(payload_len) => {
                    let header = PesFaultHeader {
                        bytes: self
                            .carrier
                            .backing_bytes()
                            .slice(self.start..self.start + self.header_len)?,
                        pts: self.pts,
                        markers_valid: self
                            .pts
                            .map(|_| self.kind != PesFaultKind::TimestampMarkers),
                        time_flags: body[7] >> 6,
                    };
                    if OPCR_VIEW {
                        self.position = inner.media_position(self.carrier.source_offset())?;
                    }
                    self.phase = FaultPhase::Complete;
                    return Ok(Some((header, payload_len)));
                }
                FaultPhase::Complete => return Err(Error::Internal("transport fault phase")),
            };
        }
    }
    pub(crate) fn finish(
        self,
        publication: FaultPublication,
        inner: &mut DemuxObserver,
    ) -> PesFaultPacket {
        let FaultPublication {
            source_fault,
            diagnostic_context,
            header,
            payload_len,
        } = publication;
        let scope = inner.scope();
        let offset = self.carrier.source_offset();
        inner.note_recovered(
            self.carrier.backing_bytes().as_ref()[3] & 15,
            offset,
            diagnostic_context.source_event_ordinal,
        );
        PesFaultPacket {
            program: scope.program,
            pid: scope.pid,
            source_origin: SourceLocation {
                source: scope.entity,
                offset,
            },
            source_epochs: self.input.epochs,
            position: self.position,
            #[cfg(feature = "reference-trace")]
            flags: 0,
            #[cfg(feature = "reference-trace")]
            duration90_raw: 0,
            stream_id: scope.stream_id,
            kind: self.kind,
            source_fault,
            carrier: self.carrier,
            input_context: self.input,
            diagnostic_context,
            encoded_header: header,
            payload_len: usize::from(payload_len),
            header_source_ranges: self.header_ranges,
            spans: self.spans,
        }
    }
}

/// The entry points of the comparison-only selected-AVC view.
#[cfg(feature = "reference-trace")]
impl TransportFaultJob {
    /// A fully checked rejected OPCR carrier whose envelope was admitted by the source view.
    pub(crate) fn comparison_opcr(
        rejection: crate::transport::RejectedTransport,
        input: SourceContext,
        scope: DemuxScope,
        budget: &triergon_core::Budget,
    ) -> Self {
        let start = rejection.envelope().payload_start;
        let diagnostic = TraceFault {
            kind: FaultKind::Transport,
            pid: None,
            location: SourceLocation {
                source: scope.entity,
                offset: rejection.source_offset(),
            },
            error: rejection.error(),
            rejected: Some(rejection.clone()),
        };
        Self {
            carrier: PesFaultCarrier::Rejected(rejection),
            kind: PesFaultKind::OpcrWithoutPcr,
            input,
            diagnostic: Some((diagnostic, input)),
            start,
            phase: FaultPhase::CheckPrefix,
            pts: None,
            header_len: 0,
            position: 0,
            header_ranges: BudgetVec::new(budget),
            spans: BudgetVec::new(budget),
        }
    }

    pub(crate) fn poll_comparison_opcr(
        &mut self,
        inner: &DemuxObserver,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<AssemblyStep<FaultPublication>> {
        self.poll_qualified::<true>(inner, work, cancel)
    }

    /// The job for an accepted carrier whose PES header has a timing fault, positioned by
    /// `cursor`.
    #[expect(
        clippy::result_large_err,
        reason = "return the original charged transport inline"
    )]
    pub(crate) fn staged_header(
        packet: TransportPacket,
        input: SourceContext,
        inner: &DemuxObserver,
        cursor: Option<&triergon_core::InputCursor>,
    ) -> std::result::Result<Self, Refused<TransportPacket>> {
        Self::from_transport(packet, input, inner, cursor, true)
    }
    /// The job for a carrier the source view rejected only for its PCR or OPCR field.
    #[expect(
        clippy::result_large_err,
        reason = "return the original charged diagnostic inline"
    )]
    pub(crate) fn staged_rejected(
        fault: TraceFault,
        input: SourceContext,
        inner: &DemuxObserver,
    ) -> std::result::Result<Self, Refused<TraceFault>> {
        Self::new_rejected(fault, input, inner)
    }
    /// The rejected carrier the job holds, when it was staged from a rejection.
    pub(crate) fn rejection(&self) -> Option<&crate::transport::RejectedTransport> {
        match &self.carrier {
            PesFaultCarrier::Rejected(rejection) => Some(rejection),
            PesFaultCarrier::Transport(_) => None,
        }
    }
}
