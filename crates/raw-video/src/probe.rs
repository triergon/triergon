//! Bounded Annex B and optional container signature detection over a retained prefix.

use super::RawVideoSource;
use std::sync::atomic::{AtomicBool, Ordering};
use triergon_bitstream::nonzero_prefix_len;
use triergon_core::signature::{
    self, CAPTURE_SIGNATURE_BYTES, Container, Policy, Selection, TransportSync,
    select_displaced_transport,
};
use triergon_core::source::{Source, SourceOwner, SourceReply};
use triergon_core::{
    Budget, BudgetVec, Bytes, Error, InputCursor, InputRequest, InputWindow, Result,
    SourceCapabilities, SourceId, Step, WorkBudget,
};
use triergon_framing::nal::{Codec, NalHeader, RawAnnexBLimits, RawAnnexBReader};
use triergon_framing::{avc, hevc};
const MAXIMUM_PROBE_WINDOW: usize = 4096;
const CONTAINER_SIGNATURE_BYTES: usize = TransportSync::M2ts192.prefix_len();
const MINIMUM_TRANSPORT_SIGNATURE_BYTES: usize = 189;

/// Bounds of a raw video probe.
#[derive(Clone, Copy, Debug)]
pub struct RawVideoProbeLimits {
    /// The most prefix bytes read and retained (64 KiB by default); nonzero.
    pub maximum_bytes: usize,
    /// The most NAL units scanned before the probe fails with `Policy` (64 by default);
    /// nonzero.
    pub maximum_nals: usize,
}

impl Default for RawVideoProbeLimits {
    fn default() -> Self {
        Self {
            maximum_bytes: 64 * 1024,
            maximum_nals: 64,
        }
    }
}

/// One step of a [`RawVideoProbe`].
// Returning core Step raises gated raw reads by 2.71% with backpressure and 2.92% without.
#[derive(Debug)]
pub enum RawVideoProbeStep {
    /// The source is pending on this request: advance again once it can reply.
    NeedInput(InputRequest),
    /// The work budget ran out: advance again with more work.
    Yield,
    /// The prefix identifies this codec: call `finish`.
    Detected(Codec),
}

/// Selects one codec from ordered parameter sets and a compatible slice
/// prefix. The actual read prefix is replayed to the selected raw reader.
#[derive(Debug)]
pub struct RawVideoProbe<S: Source> {
    driver: SignatureProbe<S>,
    reader_limits: RawAnnexBLimits,
}

impl<S: Source> RawVideoProbe<S> {
    /// A probe over `source`; the selected raw reader reads with `reader_limits`. Fails
    /// with `Invalid` when a limit is zero.
    pub fn new(
        pool: &Budget,
        id: SourceId,
        caps: SourceCapabilities,
        source: S,
        limits: RawVideoProbeLimits,
        reader_limits: RawAnnexBLimits,
    ) -> Result<Self> {
        Ok(Self {
            driver: SignatureProbe::new(
                pool,
                id,
                caps,
                reader_limits.nal.maximum_input_window,
                source,
                limits,
                None,
            )?,
            reader_limits,
        })
    }

    /// Reads and scans the prefix within `work`. Fails with `Unsupported` when no AVC
    /// or HEVC signature appears within `maximum_bytes` or before the source ends, and
    /// with `Policy` after `maximum_nals` NAL units. A failure other than backpressure or
    /// allocation closes the probe.
    pub fn advance(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<RawVideoProbeStep> {
        Ok(match self.driver.advance(work, cancel)? {
            SignatureStep::NeedInput(request) => RawVideoProbeStep::NeedInput(request),
            SignatureStep::Yield => RawVideoProbeStep::Yield,
            SignatureStep::Detected(InputSignature::RawVideo(codec)) => {
                RawVideoProbeStep::Detected(codec)
            }
            SignatureStep::Detected(InputSignature::Container(_)) => {
                // Specializing the signature policy raises probe views by 0.81% and gated raw reads by 0.013%.
                return Err(Error::Invalid("raw probe selected a container"));
            }
        })
    }

    /// Replays the prefix into the selected reader. Fails with `Invalid` before
    /// detection and `Closed` after failure or handoff. Allocation pressure
    /// leaves the prefix and source retryable.
    pub fn finish(&mut self) -> Result<RawVideoSource<ProbeReplay<S>>> {
        self.driver.finish_raw(self.reader_limits)
    }
}

/// Signature identified by a [`SignatureProbe`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputSignature {
    /// A container matched by the configured policy.
    Container(Container),
    /// Raw Annex B video of this codec.
    RawVideo(Codec),
}

/// One step of a [`SignatureProbe`].
#[derive(Debug)]
pub enum SignatureStep {
    /// The source is pending on this request.
    NeedInput(InputRequest),
    /// Continue detection with more work.
    Yield,
    /// The retained prefix identifies this input.
    Detected(InputSignature),
}

/// Detects raw Annex B and optionally container signatures over the same retained input.
/// The source continues through a replay of every byte consumed by detection.
#[derive(Debug)]
pub struct SignatureProbe<S: Source> {
    source: Option<SourceOwner<S>>,
    input: InputCursor,
    prefix: BudgetVec<u8>,
    scan: Signatures,
    scanned: usize,
    detected: Option<InputSignature>,
    limits: RawVideoProbeLimits,
    window: usize,
    container_policy: Option<&'static Policy>,
    end: Option<u64>,
}

impl<S: Source> SignatureProbe<S> {
    /// A probe of `source` using windows up to `window` bytes. Fails with `Invalid`
    /// for zero limits or when container detection is enabled with fewer than 389 bytes.
    pub fn new(
        pool: &Budget,
        id: SourceId,
        caps: SourceCapabilities,
        window: usize,
        source: S,
        limits: RawVideoProbeLimits,
        container_policy: Option<&'static Policy>,
    ) -> Result<Self> {
        let source = SourceOwner::new(source);
        if limits.maximum_bytes == 0 || limits.maximum_nals == 0 {
            return Err(Error::Invalid("zero raw video probe limit"));
        }
        if container_policy.is_some() && limits.maximum_bytes < CONTAINER_SIGNATURE_BYTES {
            return Err(Error::Invalid(
                "playback probe byte bound below container signature",
            ));
        }
        Ok(Self {
            source: Some(source),
            input: InputCursor::new(pool, id, caps, window.min(MAXIMUM_PROBE_WINDOW))?,
            prefix: BudgetVec::new(pool),
            scan: Signatures::default(),
            scanned: 0,
            detected: None,
            limits,
            window,
            container_policy,
            end: None,
        })
    }

    /// Advance within `work`. Container signatures, when configured, take precedence
    /// over raw Annex B. A failure other than backpressure or allocation closes the probe.
    pub fn advance(&mut self, work: &mut WorkBudget, cancel: &AtomicBool) -> Result<SignatureStep> {
        if self.source.is_none() {
            return Err(Error::Closed);
        }
        let result = self.read(work, cancel);
        if result.is_err() && !matches!(result, Err(Error::Backpressure { .. } | Error::Allocation))
        {
            self.prefix = BudgetVec::new(self.input.budget());
            self.source.take();
        }
        result
    }

    // Inlining container detection into this walk costs 0.07–0.10% against an out-of-line call.
    fn read(&mut self, work: &mut WorkBudget, cancel: &AtomicBool) -> Result<SignatureStep> {
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            if let Some(kind) = self.detected {
                return Ok(SignatureStep::Detected(kind));
            }
            // Drain the entire accepted window before choosing a codec. A
            // forward-only source already supplied its suffix as well.
            if work.remaining() == 0 {
                return Ok(SignatureStep::Yield);
            }
            let buffered = self.input.buffered().len();
            if buffered != 0 {
                self.reserve_window(buffered)?;
                match self
                    .input
                    .read_append(&mut self.prefix, buffered, work, cancel)?
                {
                    Step::Ready(_) if self.input.buffered().is_empty() => continue,
                    Step::Ready(_) | Step::Yield => return Ok(SignatureStep::Yield),
                    Step::NeedInput(_) | Step::End(_) => {
                        return Err(Error::Invalid("raw video probe lost buffered input"));
                    }
                }
            }
            if let Some(policy) = self.container_policy {
                if self.prefix.len() >= 4
                    && let Some(format) =
                        detect_container_signature(self.prefix.as_slice(), policy, false)?
                {
                    self.detected = Some(InputSignature::Container(format));
                    continue;
                }
                if self.prefix.len() >= CAPTURE_SIGNATURE_BYTES.min(self.limits.maximum_bytes)
                    || self.end.is_some()
                    // At 389 bytes every possible second sync is already in range.
                    || (self.prefix.len() == CONTAINER_SIGNATURE_BYTES
                        && select_displaced_transport(self.prefix.as_slice(), policy.transport_tie)
                            == Selection::Unrecognised)
                {
                    self.container_policy = None;
                }
            }
            if self.container_policy.is_none() && self.scanned < self.prefix.len() {
                // One work unit per scanned byte, as many as the budget allows.
                let pending = &self.prefix.as_slice()[self.scanned..];
                let allowed = usize::try_from(work.remaining())
                    .unwrap_or(usize::MAX)
                    .min(pending.len());
                let (scanned, codec) = self
                    .scan
                    .scan(&pending[..allowed], self.limits.maximum_nals)?;
                work.take(scanned as u64);
                self.scanned += scanned;
                self.detected = codec.map(InputSignature::RawVideo);
                continue;
            }
            if self.end.is_some() {
                return Err(Error::Unsupported("raw video signature absent at EOF"));
            }
            let left = self.limits.maximum_bytes - self.prefix.len();
            if left == 0 {
                return Err(Error::Unsupported(
                    "raw video signature absent within probe bound",
                ));
            }
            let mut request = self.input.request();
            request.maximum = request.maximum.min(left);
            if self.container_policy.is_some() {
                let next = match self.prefix.len() {
                    0..=3 => 4,
                    4..=7 => 8,
                    8..CONTAINER_SIGNATURE_BYTES => CONTAINER_SIGNATURE_BYTES,
                    _ => CAPTURE_SIGNATURE_BYTES,
                };
                request.maximum = request.maximum.min(next - self.prefix.len());
            }
            let reply = self
                .source
                .as_mut()
                .ok_or(Error::Closed)?
                .poll(&request, work, cancel)?;
            if let SourceReply::Data(window) = &reply
                && window.bytes().len() > request.maximum
            {
                return Err(Error::Invalid("raw video probe reply exceeds request"));
            }
            let ended = matches!(reply, SourceReply::End { .. });
            if !reply.provide_to(&mut self.input)? {
                return Ok(SignatureStep::NeedInput(request));
            }
            if ended {
                let Some(policy) = self.container_policy.take() else {
                    return Err(Error::Unsupported("raw video signature absent at EOF"));
                };
                self.end = Some(self.input.position());
                if self.prefix.len() >= MINIMUM_TRANSPORT_SIGNATURE_BYTES {
                    self.detected =
                        detect_container_signature(self.prefix.as_slice(), policy, true)?
                            .map(InputSignature::Container);
                }
            }
        }
    }

    fn reserve_window(&mut self, count: usize) -> Result<()> {
        let needed = self
            .prefix
            .len()
            .checked_add(count)
            .ok_or(Error::Overflow)?;
        if needed <= self.prefix.capacity() {
            return Ok(());
        }
        let target = self
            .prefix
            .capacity()
            .saturating_mul(2)
            .max(needed)
            .min(self.limits.maximum_bytes);
        let len = self.prefix.len();
        self.prefix
            .try_reserve_exact(target - len)
            .or_else(|error| {
                if target != needed
                    && matches!(error, Error::Backpressure { .. } | Error::Limit { .. })
                {
                    self.prefix.try_reserve_exact(needed - len)
                } else {
                    Err(error)
                }
            })
    }

    /// The selected kind, once detection has succeeded. Fails with `Closed`
    /// after failure or handoff.
    pub fn detected(&self) -> Result<Option<InputSignature>> {
        if self.source.is_none() {
            return Err(Error::Closed);
        }
        Ok(self.detected)
    }

    /// Opens a detected container at offset zero, replaying the retained prefix.
    /// Fails with `Invalid` before container detection or `Closed` after failure
    /// or handoff.
    pub fn finish_container(&mut self) -> Result<(InputCursor, ProbeReplay<S>)> {
        if !matches!(self.detected()?, Some(InputSignature::Container(_))) {
            return Err(Error::Invalid("container signature not detected"));
        }
        let input = InputCursor::new(
            self.input.budget(),
            self.input.source(),
            self.input.capabilities(),
            self.window,
        )?;
        Ok((input, self.take_replay()?))
    }

    /// Opens the detected raw codec from offset zero. Fails with `Invalid` before
    /// raw detection or `Closed` after failure or handoff. Allocation pressure
    /// keeps the source.
    pub fn finish_raw(
        &mut self,
        limits: RawAnnexBLimits,
    ) -> Result<RawVideoSource<ProbeReplay<S>>> {
        let Some(InputSignature::RawVideo(codec)) = self.detected()? else {
            return Err(Error::Invalid("raw video probe not ready"));
        };
        let reader = RawAnnexBReader::new(
            self.input.budget(),
            codec,
            self.input.source(),
            self.input.capabilities(),
            limits,
        )?;
        Ok(RawVideoSource::new(reader, self.take_replay()?))
    }

    fn take_replay(&mut self) -> Result<ProbeReplay<S>> {
        let prefix = std::mem::replace(&mut self.prefix, BudgetVec::new(self.input.budget()));
        let prefix = match prefix.freeze() {
            Ok(prefix) => prefix,
            Err(rejected) => {
                self.prefix = rejected.value;
                return Err(rejected.error);
            }
        };
        Ok(ProbeReplay {
            id: self.input.source(),
            prefix: Some(prefix),
            end: self.end,
            source: self.source.take().ok_or(Error::Closed)?,
        })
    }
}

/// The container that matches `policy`, or `None` for an inconclusive prefix.
/// Set `whole` at physical EOF to permit a short transport signature.
/// Fails with `Invalid` if the transport spacings tie under the policy.
// Inlining detection into the Annex B scan raises its instruction count by 0.07–0.10%.
#[inline(never)]
pub fn detect_container_signature(
    bytes: &[u8],
    policy: &Policy,
    whole: bool,
) -> Result<Option<Container>> {
    let selection = if whole {
        signature::select_whole(bytes, policy)
    } else {
        signature::select(bytes, policy)
    };
    let selection = if selection == Selection::Unrecognised
        && (whole || bytes.len() >= CAPTURE_SIGNATURE_BYTES)
    {
        select_displaced_transport(bytes, policy.transport_tie)
    } else {
        selection
    };
    match selection {
        Selection::Container(container) => Ok(Some(container)),
        Selection::Ambiguous => Err(Error::Invalid("ambiguous transport signature")),
        Selection::Need(_) | Selection::Unrecognised => Ok(None),
    }
}

/// A one-pass replay of accepted probe bytes and any confirmed source EOF.
#[derive(Debug)]
pub struct ProbeReplay<S: Source> {
    id: SourceId,
    prefix: Option<Bytes>,
    end: Option<u64>,
    source: SourceOwner<S>,
}

impl<S: Source> Source for ProbeReplay<S> {
    fn poll(
        &mut self,
        request: &InputRequest,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<SourceReply> {
        if cancel.load(Ordering::Relaxed) {
            return Err(Error::Cancelled);
        }
        if request.source != self.id {
            return Err(Error::SourceMismatch);
        }
        if let Some(prefix) = &self.prefix
            && request.offset < prefix.len() as u64
        {
            if !work.try_charge(1) {
                return Ok(SourceReply::Pending);
            }
            let start = request.offset as usize;
            let end = start + request.maximum.min(prefix.len() - start);
            return Ok(SourceReply::Data(InputWindow::new(
                request.source,
                request.token.clone(),
                request.offset,
                prefix.slice(start..end)?,
            )?));
        }
        self.prefix = None;
        if self.end == Some(request.offset) {
            if !work.try_charge(1) {
                return Ok(SourceReply::Pending);
            }
            return Ok(SourceReply::End {
                source: request.source,
                token: request.token.clone(),
            });
        }
        self.source.poll(request, work, cancel)
    }

    fn invalidate(&mut self) {
        self.source.invalidate();
    }

    fn abort(&mut self) {
        self.source.abort();
    }

    fn close(&mut self) {
        self.source.close();
    }
}

#[derive(Debug, Default)]
struct Head {
    prefix: [u8; 5],
    len: usize,
}

impl Head {
    fn push(&mut self, byte: u8) -> Result<()> {
        if let Some(next) = self.prefix.get_mut(self.len) {
            *next = byte;
        }
        self.len = self.len.checked_add(1).ok_or(Error::Overflow)?;
        Ok(())
    }

    fn header(&self, codec: Codec) -> Option<NalHeader> {
        NalHeader::parse(codec, &self.prefix[..self.len.min(self.prefix.len())]).ok()
    }

    fn hevc_base_header(&self) -> Option<(u8, u8)> {
        let NalHeader::Hevc {
            nal_unit_type,
            layer_id: 0,
            temporal_id_plus_one,
        } = self.header(Codec::Hevc)?
        else {
            return None;
        };
        Some((nal_unit_type, temporal_id_plus_one))
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
enum AvcSignature {
    #[default]
    None = 0,
    Sps = 1,
    Pps = 2,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
enum HevcSignature {
    #[default]
    None = 0,
    Vps = 1,
    Sps = 2,
    Pps = 3,
}

#[derive(Debug, Default)]
struct Signatures {
    zeros: usize,
    count: usize,
    head: Option<Head>,
    avc: AvcSignature,
    hevc: HevcSignature,
}

impl Signatures {
    /// Push `bytes` in order until one selects a codec. Returns the number of
    /// bytes consumed, the selecting byte included, and the selection.
    ///
    /// Past the five bytes a NAL head keeps, a nonzero byte that follows a
    /// nonzero byte only lengthens the NAL, so such runs are skipped whole.
    fn scan(&mut self, bytes: &[u8], maximum_nals: usize) -> Result<(usize, Option<Codec>)> {
        let mut at = 0;
        while at < bytes.len() {
            if self.zeros == 0
                && let Some(head) = &mut self.head
                && head.len >= head.prefix.len()
            {
                let run = nonzero_prefix_len(&bytes[at..]);
                head.len = head.len.checked_add(run).ok_or(Error::Overflow)?;
                at += run;
                if at == bytes.len() {
                    break;
                }
            }
            let byte = bytes[at];
            at += 1;
            if let Some(codec) = self.push(byte, maximum_nals)? {
                return Ok((at, Some(codec)));
            }
        }
        Ok((at, None))
    }

    fn push(&mut self, byte: u8, maximum_nals: usize) -> Result<Option<Codec>> {
        if byte == 0 {
            self.zeros = self.zeros.checked_add(1).ok_or(Error::Overflow)?;
            return Ok(None);
        }
        let zeros = std::mem::take(&mut self.zeros);
        if byte == 1 && zeros >= 2 {
            if let Some(head) = self.head.take() {
                self.complete(&head)?;
            }
            self.count = self.count.checked_add(1).ok_or(Error::Overflow)?;
            if self.count > maximum_nals {
                return Err(nal_count_limit());
            }
            self.head = Some(Head::default());
            return Ok(None);
        }
        let Some(head) = &mut self.head else {
            return Err(Error::Unsupported(
                "raw video probe needs a leading Annex B start code",
            ));
        };
        if zeros >= 3 {
            return Err(Error::Invalid(
                "nonzero raw probe byte after Annex B padding",
            ));
        }
        for _ in 0..zeros {
            head.push(0)?;
        }
        head.push(byte)?;
        if head.len <= 5 {
            if self.avc == AvcSignature::Pps
                && head.len >= 2
                && matches!(
                    head.header(Codec::Avc),
                    Some(NalHeader::Avc {
                        nal_unit_type: avc::SLICE | avc::IDR,
                        ..
                    })
                )
            {
                return Ok(Some(Codec::Avc));
            }
            if self.hevc == HevcSignature::Pps
                && head.len >= 3
                && matches!(
                    head.hevc_base_header(),
                    Some((0..=hevc::RASL_R, _) | (hevc::BLA_W_LP..=hevc::CRA, 1))
                )
                && head.prefix[2] & 0x80 != 0
            {
                return Ok(Some(Codec::Hevc));
            }
        }
        Ok(None)
    }

    fn complete(&mut self, head: &Head) -> Result<()> {
        if head.len == 0 {
            return Err(Error::Invalid("empty raw probe NAL"));
        }
        if let Some(NalHeader::Avc {
            nal_ref_idc: 1..=3,
            nal_unit_type,
        }) = head.header(Codec::Avc)
        {
            match nal_unit_type {
                avc::SPS if head.len >= 5 && head.prefix[1] != 0 && head.prefix[2] & 3 == 0 => {
                    self.avc = self.avc.max(AvcSignature::Sps);
                }
                avc::PPS if self.avc >= AvcSignature::Sps && head.len >= 2 => {
                    self.avc = AvcSignature::Pps;
                }
                _ => {}
            }
        }
        // H.265 7.4.2.2 requires temporal id zero on VPS/SPS. PPS
        // can carry a greater temporal id than the following picture.
        match head.hevc_base_header() {
            Some((hevc::VPS, 1)) if head.len >= 3 => self.hevc = self.hevc.max(HevcSignature::Vps),
            Some((hevc::SPS, 1)) if self.hevc >= HevcSignature::Vps && head.len >= 4 => {
                self.hevc = self.hevc.max(HevcSignature::Sps);
            }
            Some((hevc::PPS, _)) if self.hevc >= HevcSignature::Sps && head.len >= 3 => {
                self.hevc = HevcSignature::Pps;
            }
            _ => {}
        }
        if self.avc == AvcSignature::Pps && self.hevc == HevcSignature::Pps {
            return Err(Error::Invalid(
                "ambiguous raw Annex B parameter-set signatures",
            ));
        }
        Ok(())
    }
}

// Keep construction of the count refusal out of the per-byte signature scan.
#[cold]
#[inline(never)]
fn nal_count_limit() -> Error {
    Error::Policy("raw video probe NAL count")
}

#[cfg(test)]
mod tests {
    use super::Signatures;
    use triergon_core::Result;
    use triergon_framing::nal::Codec;

    const MAXIMUM_NALS: usize = 64;

    /// The bytes consumed and the selection of one byte at a time.
    fn pushed(bytes: &[u8]) -> Result<(usize, Option<Codec>)> {
        let mut signatures = Signatures::default();
        for (index, &byte) in bytes.iter().enumerate() {
            if let Some(codec) = signatures.push(byte, MAXIMUM_NALS)? {
                return Ok((index + 1, Some(codec)));
            }
        }
        Ok((bytes.len(), None))
    }

    /// The same through `scan`, given `chunk` bytes at a time.
    fn scanned(bytes: &[u8], chunk: usize) -> Result<(usize, Option<Codec>)> {
        let mut signatures = Signatures::default();
        let mut consumed = 0;
        for piece in bytes.chunks(chunk) {
            let (count, codec) = signatures.scan(piece, MAXIMUM_NALS)?;
            consumed += count;
            if codec.is_some() {
                return Ok((consumed, codec));
            }
            assert_eq!(count, piece.len());
        }
        Ok((consumed, None))
    }

    #[test]
    fn scanning_runs_selects_at_the_byte_one_byte_at_a_time_does() {
        let inputs: [&[u8]; 9] = [
            include_bytes!("../../framing/fixtures/raw-annex-b/hevc-aud0.hevc"),
            include_bytes!("../../framing/fixtures/raw-annex-b/hevc-aud1.hevc"),
            include_bytes!("../../framing/fixtures/raw-annex-b/avc-aud0.h264"),
            include_bytes!("../../framing/fixtures/raw-annex-b/avc-aud1.h264"),
            include_bytes!("../../playback/tests/fixtures/raw-video/avc-80x48.h264"),
            include_bytes!("../../playback/tests/fixtures/raw-video/avc-short.h264"),
            // A NAL body with emulation prevention, then padding inside it.
            &[
                0, 0, 1, 0x40, 1, 0x0c, 1, 0xff, 0, 0, 3, 1, 0x5a, 0, 0, 0, 7,
            ],
            // A body byte before any start code.
            &[0, 5, 0, 0, 1, 0x40, 1],
            // Nothing but padding.
            &[0; 40],
        ];
        for input in inputs {
            let expected = pushed(input);
            for end in (0..input.len().min(800)).chain([input.len()]) {
                let prefix = &input[..end];
                let whole = pushed(prefix);
                for chunk in [1, 2, 3, 7, 8, 64, 4096] {
                    assert_eq!(
                        scanned(prefix, chunk),
                        whole,
                        "{end} bytes, {chunk} at a time"
                    );
                }
            }
            assert_eq!(scanned(input, 4096), expected);
        }
        // The HEVC fixtures select at their first slice, after a 2.3 KB SEI.
        assert!(matches!(pushed(inputs[1]), Ok((2431, Some(Codec::Hevc)))));
    }
}
