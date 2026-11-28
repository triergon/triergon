//! Container probing: [`Probe`] selects Matroska, MP4, TS188 or M2TS192 from a bounded
//! prefix, and the selected input replays that prefix.
use crate::{Format, Result};
use std::sync::atomic::{AtomicBool, Ordering};
use triergon_core::signature::{
    self, CAPTURE_SIGNATURE_BYTES, Container, Selection,
    TransportSync::{M2ts192, Ts188},
    TransportTie,
};
use triergon_core::source::{Source, SourceOwner, SourceReply};
use triergon_core::{
    Budget, BudgetVec, Bytes, Error, InputCursor, InputRequest, InputWindow, SourceCapabilities,
    SourceId, Step, WorkBudget,
};
use triergon_framing::nal::{Codec, RawAnnexBLimits};
use triergon_raw_video::{
    InputSignature, ProbeReplay, RawVideoProbeLimits, RawVideoSource, SignatureProbe, SignatureStep,
};

/// An input whose container format is known, with its source.
#[derive(Debug)]
pub struct SelectedInput<S: Source> {
    /// The input cursor, at offset zero.
    pub input: InputCursor,
    /// The source, replaying the probed prefix before it reads on.
    pub source: SourceOwner<S>,
    /// The container format the prefix selected.
    pub format: Format,
}
/// One step of a [`Probe`].
#[derive(Debug)]
pub enum ProbeProgress {
    /// The work budget ran out: advance again.
    Yield,
    /// The source is pending on this request: advance again once it can reply.
    NeedInput(InputRequest),
    /// The format is known: call `finish`.
    Selected(Format),
}
/// Selects the container format of a source from its first bytes alone, within
/// work budgets. Three sync bytes one packet apart tell TS188 from M2TS192; a source
/// that ends first is decided by the bytes it holds ([`detect_container_whole`]).
#[derive(Debug)]
pub struct Probe<S: Source> {
    // Putting the input and source in a probe phase raises the facade pipeline comparison total by 0.000020%.
    input: Option<InputCursor>,
    source: Option<SourceOwner<S>>,
    prefix: [u8; MAXIMUM_CACHED_PREFIX_BYTES],
    used: usize,
    request: Option<InputRequest>,
    pending_reply: Option<SourceReply>,
    chosen: Option<Format>,
    failed: bool,
    window: usize,
    cache: BudgetVec<CachedWindow>,
}
impl<S: Source> Probe<S> {
    /// A probe of `source`; `window` is the input window of the selected input.
    pub fn new(
        pool: &Budget,
        id: SourceId,
        caps: SourceCapabilities,
        window: usize,
        source: S,
    ) -> Result<Self> {
        let owner = SourceOwner::new(source);
        let input = InputCursor::new(pool, id, caps, window)?;
        Ok(Self {
            input: Some(input),
            source: Some(owner),
            prefix: [0; MAXIMUM_CACHED_PREFIX_BYTES],
            used: 0,
            request: None,
            pending_reply: None,
            chosen: None,
            failed: false,
            window,
            cache: BudgetVec::new(pool),
        })
    }
    /// Reads and checks the prefix within `w`. Fails with `Unsupported` when no
    /// signature matches and with `Invalid` when both TS packet sizes match. A failure
    /// other than backpressure closes the source and is final.
    pub fn advance(&mut self, w: &mut WorkBudget, c: &AtomicBool) -> Result<ProbeProgress> {
        if self.failed {
            return Err(Error::Closed);
        }
        let result = self.advance_inner(w, c);
        if result.is_err() && !matches!(&result, Err(Error::Backpressure { .. })) {
            self.failed = true;
            if let Some(source) = self.source.as_mut() {
                source.close();
            }
        }
        result
    }
    fn advance_inner(&mut self, w: &mut WorkBudget, c: &AtomicBool) -> Result<ProbeProgress> {
        if c.load(Ordering::Relaxed) {
            self.source
                .as_mut()
                .ok_or(Error::Invalid("closed probe"))?
                .close();
            return Err(Error::Cancelled);
        }
        if let Some(f) = self.chosen {
            return Ok(ProbeProgress::Selected(f));
        }
        if w.remaining() == 0 {
            return Ok(ProbeProgress::Yield);
        }
        let input = self
            .input
            .as_mut()
            .ok_or(Error::Invalid("finished probe"))?;
        if let Some(r) = self.request.clone() {
            // A transport reply has already consumed the producer operation.
            // Keep its exact owner/request across retryable cache pressure.
            if self.pending_reply.is_none() {
                self.pending_reply = Some(
                    self.source
                        .as_mut()
                        .ok_or(Error::Invalid("closed probe"))?
                        .poll(&r, w, c)?,
                );
            }
            let reply = self
                .pending_reply
                .as_ref()
                .ok_or(Error::Invalid("missing probe reply"))?;
            if let SourceReply::Data(window) = reply
                && !window.bytes().is_empty()
            {
                if self.cache.len() >= MAXIMUM_REPLAY_REPLIES {
                    return Err(Error::Limit {
                        requested: self.cache.len() + 1,
                        maximum: MAXIMUM_REPLAY_REPLIES,
                    });
                }
                self.cache
                    .try_push(CachedWindow {
                        offset: window.offset,
                        bytes: window.bytes().clone(),
                    })
                    .map_err(|e| e.error)?;
            }
            if reply.provide_to(input)? {
                self.request = None;
            }
            self.pending_reply = None;
            return Ok(ProbeProgress::Yield);
        }
        // Only these boundaries can decide a new signature. A large ISO BMFF
        // box may become conclusive at any read that supplies its full header.
        if (matches!(
            self.used,
            4 | 8 | CONTAINER_SIGNATURE_BYTES | CAPTURE_SIGNATURE_BYTES
        ) || ((16..CONTAINER_SIGNATURE_BYTES).contains(&self.used)
            && self.prefix.starts_with(b"\0\0\0\x01")))
            && let Some(f) = detect_container(&self.prefix[..self.used])?
        {
            self.chosen = Some(f);
            return Ok(ProbeProgress::Selected(f));
        }
        if self.used == self.prefix.len() {
            return Err(Error::Unsupported(
                "source signatures do not select MKV, MP4 or TS",
            ));
        }
        // Four/eight initial bytes can select MKV/MP4 without reading a whole TS probe.
        let end = if self.used < 4 {
            4
        } else if self.used < 8 {
            8
        } else if self.used < CONTAINER_SIGNATURE_BYTES {
            CONTAINER_SIGNATURE_BYTES
        } else {
            self.prefix.len()
        };
        match input.read_into(&mut self.prefix[self.used..end], w, c)? {
            Step::Ready(n) => {
                self.used += n;
                Ok(ProbeProgress::Yield)
            }
            Step::NeedInput(r) => {
                self.request = Some(r.clone());
                Ok(ProbeProgress::NeedInput(r))
            }
            Step::Yield => Ok(ProbeProgress::Yield),
            Step::End(_) => match if self.used < MINIMUM_TRANSPORT_SIGNATURE_BYTES {
                None
            } else {
                detect_container_whole(&self.prefix[..self.used])?
            } {
                Some(f) => {
                    self.chosen = Some(f);
                    Ok(ProbeProgress::Selected(f))
                }
                None => Err(Error::Unsupported(
                    "short or unknown source signature; explicit format required",
                )),
            },
        }
    }
    /// The selected input, replaying the probed prefix. Fails with `Closed` after a
    /// failure and with `Invalid` before selection.
    pub fn finish(mut self) -> Result<SelectedInput<ReplaySource<S>>> {
        if self.failed {
            return Err(Error::Closed);
        }
        let format = self.chosen.ok_or(Error::Invalid("format not selected"))?;
        let old = self.input.take().ok_or(Error::Invalid("probe consumed"))?;
        let input = InputCursor::new(old.budget(), old.source(), old.capabilities(), self.window)?;
        let mut source = self
            .source
            .take()
            .ok_or(Error::Invalid("probe source consumed"))?;
        source.invalidate();
        let source = SourceOwner::new(ReplaySource {
            source: input.source(),
            inner: source,
            cache: std::mem::replace(&mut self.cache, BudgetVec::new(input.budget())),
        });
        Ok(SelectedInput {
            input,
            source,
            format,
        })
    }
}
// The cache also retains windows read beyond the decisive signature.
const MAXIMUM_CACHED_PREFIX_BYTES: usize = CAPTURE_SIGNATURE_BYTES;
const MAXIMUM_REPLAY_REPLIES: usize = MAXIMUM_CACHED_PREFIX_BYTES + 1;

/// Prefix bytes needed to decide the aligned container signatures.
pub const CONTAINER_SIGNATURE_BYTES: usize = M2ts192.prefix_len();

/// Shortest whole source that can hold the first two transport sync bytes.
pub const MINIMUM_TRANSPORT_SIGNATURE_BYTES: usize = 189;

/// What playback selects where the signatures leave a choice. An MP4 or QuickTime
/// file opens with `ftyp`, `styp`, `moov`, `free`, `wide` or `mdat`; a `moof`,
/// `sidx` or `skip` first, which `triergon`'s reader probe also accepts, is not a
/// file a player opens. A transport packet size is chosen on the whole
/// [`CONTAINER_SIGNATURE_BYTES`], or on a whole source that ends first, and never
/// for bytes that fit both, where that probe takes TS188 at its third sync byte.
pub const SELECTION: signature::Policy = signature::Policy {
    opening_boxes: &[*b"ftyp", *b"styp", *b"moov", *b"free", *b"wide", *b"mdat"],
    ogg: false,
    short_audio_prefix: false,
    transport_tie: TransportTie::Refuse,
};

/// The container format a prefix starts with under [`SELECTION`]; `None` when it
/// matches none or is too short to say. If none match after 580 bytes, check for
/// a displaced transport grid. Fails with `Invalid` if both transport spacings fit.
// Out of line: a probe calls it for its first few windows only, and inlined into
// the raw video probe's loop it cost that loop 0.07 to 0.10% of its instructions.
#[inline(never)]
pub fn detect_container(prefix: &[u8]) -> Result<Option<Format>> {
    let selection = signature::select(prefix, &SELECTION);
    if selection == Selection::Unrecognised && prefix.len() >= CAPTURE_SIGNATURE_BYTES {
        return format(signature::select_displaced_transport(
            prefix,
            SELECTION.transport_tie,
        ));
    }
    format(selection)
}

/// [`detect_container`] for a whole source, which no more bytes follow: a cut-short
/// signature is none, and a transport packet size is chosen from the sync bytes the
/// source holds, two at least (one packet and all or part of a second). Fails with
/// `Invalid` for a source both packet sizes fit. A displaced grid is checked
/// after the aligned signatures fail.
#[inline(never)]
pub fn detect_container_whole(source: &[u8]) -> Result<Option<Format>> {
    match signature::select_whole(source, &SELECTION) {
        Selection::Unrecognised => format(signature::select_displaced_transport(
            source,
            SELECTION.transport_tie,
        )),
        selection => format(selection),
    }
}

#[inline(always)]
fn format(selection: Selection) -> Result<Option<Format>> {
    match selection {
        Selection::Container(Container::Matroska) => Ok(Some(Format::Matroska)),
        Selection::Container(Container::Isobmff) => Ok(Some(Format::Mp4)),
        Selection::Container(Container::Transport(Ts188)) => {
            Ok(Some(Format::Ts(triergon_mpegts::PacketFormat::Ts188)))
        }
        Selection::Container(Container::Transport(M2ts192)) => {
            Ok(Some(Format::Ts(triergon_mpegts::PacketFormat::M2ts192)))
        }
        Selection::Ambiguous => Err(Error::Invalid("ambiguous transport signature")),
        Selection::Container(Container::Ogg) | Selection::Need(_) | Selection::Unrecognised => {
            Ok(None)
        }
    }
}

/// The kind of input a [`PlaybackProbe`] found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlaybackInputKind {
    /// A Matroska, MP4 or transport stream container.
    Container(Format),
    /// Raw Annex B video of this codec.
    RawVideo(Codec),
}

/// One step of a [`PlaybackProbe`].
#[derive(Debug)]
pub enum PlaybackProbeStep {
    /// The source is pending on this request: advance again once it can reply.
    NeedInput(InputRequest),
    /// The work budget ran out: advance again with more work.
    Yield,
    /// The input kind is known: call `finish`.
    Detected(PlaybackInputKind),
}

/// The selected input. It replays the probed prefix, then reads on from the source.
#[expect(
    clippy::large_enum_variant,
    reason = "the selected reader is held inline: boxing it adds an uncharged allocation"
)]
#[derive(Debug)]
pub enum PlaybackInput<S: Source> {
    /// A container input for the playback engine.
    Container(SelectedInput<ProbeReplay<S>>),
    /// A raw Annex B input.
    RawVideo {
        /// The codec its first parameter sets and slice belong to.
        codec: Codec,
        /// The raw source, from byte zero.
        source: RawVideoSource<ProbeReplay<S>>,
    },
}

/// Detects container or Annex B input within a retained prefix.
#[derive(Debug)]
pub struct PlaybackProbe<S: Source> {
    driver: SignatureProbe<S>,
}

impl<S: Source> PlaybackProbe<S> {
    /// A probe over `source`; `window` is the input window of a selected container
    /// input. Fails with `Invalid` when a limit is zero or `limits.maximum_bytes` is
    /// below `CONTAINER_SIGNATURE_BYTES`.
    pub fn new(
        pool: &Budget,
        id: SourceId,
        caps: SourceCapabilities,
        window: usize,
        source: S,
        limits: RawVideoProbeLimits,
    ) -> Result<Self> {
        Ok(Self {
            driver: SignatureProbe::new(pool, id, caps, window, source, limits, Some(&SELECTION))?,
        })
    }

    /// Reads and scans the prefix within `work`: container signatures first, then raw
    /// Annex B parameter sets. Fails as [`RawVideoProbe::advance`](triergon_raw_video::RawVideoProbe::advance) does.
    pub fn advance(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<PlaybackProbeStep> {
        Ok(match self.driver.advance(work, cancel)? {
            SignatureStep::Yield => PlaybackProbeStep::Yield,
            SignatureStep::NeedInput(request) => PlaybackProbeStep::NeedInput(request),
            SignatureStep::Detected(input) => PlaybackProbeStep::Detected(playback_kind(input)?),
        })
    }

    /// Hands over the source with the probed prefix replayed, as a container input or
    /// as a raw source read with `raw_limits`. Fails with `Invalid` before detection
    /// and with `Closed` after a failure or an earlier `finish`.
    pub fn finish(&mut self, raw_limits: RawAnnexBLimits) -> Result<PlaybackInput<S>> {
        let selection = self
            .driver
            .detected()
            .ok_or(Error::Invalid("playback probe not ready"))?;
        match playback_kind(selection)? {
            PlaybackInputKind::Container(format) => {
                let (input, source) = self.driver.finish_container()?;
                Ok(PlaybackInput::Container(SelectedInput {
                    input,
                    source: SourceOwner::new(source),
                    format,
                }))
            }
            PlaybackInputKind::RawVideo(codec) => Ok(PlaybackInput::RawVideo {
                codec,
                source: self.driver.finish_raw(raw_limits)?,
            }),
        }
    }
}

fn playback_kind(input: InputSignature) -> Result<PlaybackInputKind> {
    match input {
        InputSignature::RawVideo(codec) => Ok(PlaybackInputKind::RawVideo(codec)),
        InputSignature::Container(container) => format(Selection::Container(container))?
            .map(PlaybackInputKind::Container)
            .ok_or(Error::Unsupported("playback container format")),
    }
}

#[derive(Debug)]
struct CachedWindow {
    offset: u64,
    bytes: Bytes,
}
/// The source of a selected input: replays the windows the probe read, then
/// continues with the caller's source at the next offset, so a sequential
/// transport is neither reopened nor rewound.
#[derive(Debug)]
pub struct ReplaySource<S: Source> {
    source: SourceId,
    inner: SourceOwner<S>,
    cache: BudgetVec<CachedWindow>,
}
impl<S: Source> Source for ReplaySource<S> {
    fn poll(
        &mut self,
        r: &InputRequest,
        w: &mut WorkBudget,
        c: &AtomicBool,
    ) -> Result<SourceReply> {
        if c.load(Ordering::Relaxed) {
            return Err(Error::Cancelled);
        }
        if r.source != self.source {
            return Err(Error::SourceMismatch);
        }
        if w.remaining() == 0 {
            return Ok(SourceReply::Pending);
        }
        let entries = self.cache.as_slice();
        let at = entries.partition_point(|v| v.offset <= r.offset);
        if let Some(cached) = at.checked_sub(1).and_then(|i| entries.get(i)) {
            let end = cached
                .offset
                .checked_add(cached.bytes.len() as u64)
                .ok_or(Error::Overflow)?;
            if r.offset < end {
                if !w.try_charge(1) {
                    return Ok(SourceReply::Pending);
                }
                let offset =
                    usize::try_from(r.offset - cached.offset).map_err(|_| Error::Overflow)?;
                let n = (cached.bytes.len() - offset).min(r.maximum);
                return Ok(SourceReply::Data(InputWindow::new(
                    r.source,
                    r.token.clone(),
                    r.offset,
                    cached.bytes.slice(offset..offset + n)?,
                )?));
            }
        }
        self.inner.poll(r, w, c)
    }
    fn invalidate(&mut self) {
        self.inner.invalidate();
    }
    fn abort(&mut self) {
        self.inner.abort();
    }
    fn close(&mut self) {
        self.inner.close();
    }
}

#[cfg(test)]
mod tests {
    use super::{Format, detect_container, detect_container_whole};
    use triergon_core::Error;
    use triergon_mpegts::PacketFormat;

    #[test]
    fn detection_takes_playback_boxes_and_one_transport_spacing_on_the_whole_window() {
        for kind in [b"ftyp", b"styp", b"moov", b"mdat", b"free", b"wide"] {
            let bytes = [b"\0\0\0\x10".as_slice(), kind].concat();
            assert_eq!(detect_container(&bytes), Ok(Some(Format::Mp4)));
        }
        for kind in [b"moof", b"skip", b"sidx"] {
            let bytes = [b"\0\0\0\x10".as_slice(), kind].concat();
            assert_eq!(detect_container(&bytes), Ok(None));
        }
        let mut bytes = [0; 389];
        for at in [0, 188, 376] {
            bytes[at] = 0x47;
        }
        assert_eq!(detect_container(&bytes[..388]), Ok(None));
        assert_eq!(
            detect_container(&bytes),
            Ok(Some(Format::Ts(PacketFormat::Ts188)))
        );
        for at in [4, 196, 388] {
            bytes[at] = 0x47;
        }
        assert_eq!(
            detect_container(&bytes),
            Err(Error::Invalid("ambiguous transport signature"))
        );
        for at in [0, 188, 376] {
            bytes[at] = 0;
        }
        assert_eq!(
            detect_container(&bytes),
            Ok(Some(Format::Ts(PacketFormat::M2ts192)))
        );
        assert_eq!(
            detect_container(&[0x1a, 0x45, 0xdf, 0xa3]),
            Ok(Some(Format::Matroska))
        );
        assert_eq!(detect_container(b"OggS\0"), Ok(None));
    }

    #[test]
    fn a_whole_source_shorter_than_the_signature_takes_the_packet_size_its_sync_bytes_fit() {
        let ts188 = Ok(Some(Format::Ts(PacketFormat::Ts188)));
        let mut bytes = [0; 388];
        for at in [0, 188, 376] {
            bytes[at] = 0x47;
        }
        for len in [189, 376, 377, 388] {
            assert_eq!(
                detect_container(&bytes[..len]),
                Ok(None),
                "{len}-byte prefix"
            );
            assert_eq!(
                detect_container_whole(&bytes[..len]),
                ts188,
                "{len}-byte source"
            );
        }
        assert_eq!(detect_container_whole(&bytes[..188]), Ok(None));
        bytes[4] = 0x47;
        assert_eq!(detect_container_whole(&bytes[..196]), ts188);
        bytes[196] = 0x47;
        assert_eq!(
            detect_container_whole(&bytes),
            Err(Error::Invalid("ambiguous transport signature"))
        );
        for at in [0, 188, 376] {
            bytes[at] = 0;
        }
        assert_eq!(
            detect_container_whole(&bytes),
            Ok(Some(Format::Ts(PacketFormat::M2ts192)))
        );
        assert_eq!(detect_container_whole(b"\0\0\0\x10ft"), Ok(None));
        assert_eq!(
            detect_container_whole(b"\0\0\0\x10ftyp"),
            Ok(Some(Format::Mp4))
        );
    }
}
