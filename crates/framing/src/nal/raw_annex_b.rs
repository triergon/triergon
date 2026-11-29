//! Ordered access-unit bytes for an Annex B source, without a container clock.

use crate::retryable;
use crate::{
    avc::picture::AvcPictures,
    hevc,
    nal::{AnnexBPrefix, Codec, NalHeader, NalUnit, ReaderLimits, reader::AnnexBNalReader},
};
use crate::{check_count, check_limit};
use std::{
    ops::Range,
    sync::atomic::{AtomicBool, Ordering},
};
use triergon_core::{
    Budget, BudgetVec, Bytes, Error, InputRequest, InputToken, InputWindow, Result,
    SourceCapabilities, SourceFailure, SourceId, SourceLocation, Step, WorkBudget,
};

const ZEROS: [u8; 256] = [0; 256];
const START_3: &[u8] = &[0, 0, 1];
const START_4: &[u8] = &[0, 0, 0, 1];

/// Bounds of a [`RawAnnexBReader`].
///
/// The default allows NAL units of 4 MiB, 4096 padding bytes, 32 million NAL
/// units in the stream, input windows of 64 KiB, and access units of 8 MiB and
/// 1024 NAL units.
#[derive(Clone, Copy, Debug)]
pub struct RawAnnexBLimits {
    /// Bounds of each NAL unit, of zero padding, of the stream's NAL unit count
    /// and of input windows. This reader grows a unit's buffer as its bytes
    /// arrive; it does not reserve `maximum_nal_bytes`.
    pub nal: ReaderLimits,
    /// The most source bytes one access unit may span, start codes and padding
    /// included. Must not be zero.
    pub maximum_access_unit_bytes: usize,
    /// The most NAL units one access unit may hold. Must not be zero.
    pub maximum_access_unit_nals: usize,
}

impl Default for RawAnnexBLimits {
    fn default() -> Self {
        Self {
            nal: ReaderLimits {
                maximum_nal_bytes: 4 * 1024 * 1024,
                maximum_padding_bytes: 4096,
                maximum_nal_units: 32_000_000,
                maximum_input_window: 64 * 1024,
            },
            maximum_access_unit_bytes: 8 * 1024 * 1024,
            maximum_access_unit_nals: 1024,
        }
    }
}

/// One access unit of an Annex B elementary stream: where it lies in the source,
/// what it holds, and its NAL units, each with the buffer it was read into.
#[derive(Debug)]
pub struct RawAccessUnit {
    /// The source the access unit was read from.
    pub source: SourceId,
    /// The coding standard of the stream.
    pub codec: Codec,
    /// The source byte range of the access unit: from the zero padding or start
    /// code before its first NAL unit to the end of its last unit's trailing
    /// zeros.
    pub range: Range<u64>,
    /// At least one primary AVC slice or recognized base-layer HEVC slice.
    pub has_vcl: bool,
    /// Coded IDR or IRAP indication, before any decoder or seek policy.
    pub random_access: bool,
    nals: BudgetVec<NalUnit<AnnexBPrefix>>,
}

impl RawAccessUnit {
    /// The access unit's NAL units in source order, parameter sets, SEI and
    /// delimiters included.
    pub fn nals(&self) -> &[NalUnit<AnnexBPrefix>] {
        self.nals.as_slice()
    }

    /// Bytes charged for the NAL table, including its spare capacity. The
    /// individual NALs' byte allocations are accounted for separately.
    pub fn nal_table_bytes(&self) -> usize {
        self.nals.capacity() * size_of::<NalUnit<AnnexBPrefix>>()
    }

    /// The bytes of [`range`](Self::range) in order, as slices: all source
    /// bytes, including the original zero padding and prefix widths.
    pub fn segments(&self) -> impl Iterator<Item = &[u8]> {
        self.nals().iter().flat_map(|nal| {
            let facts = nal.facts();
            let prefix = if facts.framing.start_code_bytes == 4 {
                START_4
            } else {
                START_3
            };
            zeros(facts.framing.leading_zero_bytes)
                .chain([prefix, nal.bytes().as_ref()])
                .chain(zeros(facts.trailing_zero_bytes))
        })
    }
}

fn zeros<'a>(mut count: usize) -> impl Iterator<Item = &'a [u8]> {
    std::iter::from_fn(move || {
        let chunk = count.min(ZEROS.len());
        count -= chunk;
        (chunk != 0).then_some(&ZEROS[..chunk])
    })
}

#[derive(Clone, Copy)]
struct Role {
    vcl: bool,
    begins: bool,
    random_access: bool,
}

fn hevc_role(nal: &NalUnit<AnnexBPrefix>, reader: &AnnexBNalReader) -> Result<Role> {
    let header = nal.facts().header;
    debug_assert_eq!(header.codec(), Codec::Hevc);
    let nal_unit_type = header.nal_unit_type();
    let base_layer = matches!(header, NalHeader::Hevc { layer_id: 0, .. });
    // H.265 7.4.2.4.4. Only base-layer NALs choose the access-unit
    // boundary. Every other NAL retains its source bytes in order.
    let vcl = base_layer && hevc::is_slice(nal_unit_type);
    let first_slice = vcl && nal.bytes().get(2).ok_or(Error::Truncated)? & 0x80 != 0;
    // FFmpeg's parser looks at a NAL unit once a byte after its two-byte
    // header is in, so a header-only unit that ends the stream begins nothing.
    let leading = base_layer
        && hevc::begins_access_unit(nal_unit_type)
        && (nal.bytes().len() > 2 || nal.facts().trailing_zero_bytes > 0 || !reader.ended());
    Ok(Role {
        vcl,
        begins: first_slice || leading,
        random_access: first_slice && matches!(nal_unit_type, hevc::BLA_W_LP..=hevc::CRA),
    })
}

// Keep the internal diagnostic out of the access-unit assembly loop.
#[cold]
#[inline(never)]
fn missing_pending_nal() -> Error {
    Error::Internal("raw pending NAL")
}

fn avc_role(
    pictures: &mut AvcPictures,
    nal: &NalUnit<AnnexBPrefix>,
    has_vcl: bool,
) -> Result<Role> {
    let header = nal.facts().header;
    let kind = header.nal_unit_type();
    // H.264 7.4.1.2.3 distinguishes leading NALs from EOS/EOB suffixes.
    let leading = matches!(kind, 6..=9 | 14..=18);
    if (has_vcl && leading) || matches!(kind, 10 | 11) {
        pictures.reset_picture();
    }
    let fact = pictures.observe(nal.bytes().as_ref(), header)?;
    Ok(Role {
        vcl: fact.vcl,
        begins: leading || fact.new_picture,
        random_access: fact.random_access,
    })
}

struct PendingNal {
    nal: NalUnit<AnnexBPrefix>,
    role: Option<Role>,
}

/// Storage held by a [`RawAnnexBReader`] during an access-unit build.
#[derive(Debug)]
pub struct RawAnnexBStorage<'a> {
    /// Bytes charged for the current NAL's mutable buffer and the access-unit table.
    pub capacity_bytes: usize,
    nals: &'a [NalUnit<AnnexBPrefix>],
    lookahead: Option<&'a Bytes>,
    input: Option<&'a Bytes>,
}

impl<'a> RawAnnexBStorage<'a> {
    /// The charged byte views in contiguous index order: completed NALs in the
    /// access-unit table, then the staged lookahead NAL and the input window
    /// when present. Count shared allocations only once.
    pub fn backing(&self, index: usize) -> Option<&'a Bytes> {
        match index.checked_sub(self.nals.len()) {
            None => self.nals.get(index).map(NalUnit::bytes),
            Some(0) => self.lookahead.or(self.input),
            Some(1) if self.lookahead.is_some() => self.input,
            Some(_) => None,
        }
    }
}

/// Groups the NAL units of an Annex B elementary stream into access units. It
/// adds no timestamps.
///
/// Once an access unit holds a slice, it ends before the next NAL unit that
/// begins another one. For H.264 that is a unit of type 6 to 9 or 14 to 18
/// (7.4.1.2.3) and the first slice of another primary coded picture (7.4.1.2.4),
/// told apart with the parameter sets the stream carries. For H.265 it is a
/// base-layer unit for which [`hevc::begins_access_unit`] holds and a
/// base-layer slice with `first_slice_segment_in_pic_flag` set (7.4.2.4.4); a
/// unit of only its two header bytes that ends the stream begins nothing, as in
/// FFmpeg's parser. Every byte of the source belongs to one access unit, zero
/// padding included.
///
/// The reader is driven like a [`NalReader`](crate::nal::NalReader):
/// [`step`](Self::step) asks for input, and [`provide`](Self::provide),
/// [`finish`](Self::finish) or [`fail`](Self::fail) answers.
// `repr(C)`: the per-unit fields come before the picture tables, at small offsets.
#[cfg_attr(target_pointer_width = "64", repr(C))]
pub struct RawAnnexBReader {
    nal: AnnexBNalReader,
    end: Option<SourceLocation>,
    unit: BudgetVec<NalUnit<AnnexBPrefix>>,
    pending: Option<PendingNal>,
    // The NAL limits live in `nal`.
    maximum_access_unit_bytes: usize,
    maximum_access_unit_nals: usize,
    unit_start: u64,
    next_offset: u64,
    codec: Codec,
    has_vcl: bool,
    random_access: bool,
    avc: Option<AvcPictures>,
}

impl std::fmt::Debug for RawAnnexBReader {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RawAnnexBReader")
            .field("codec", &self.codec)
            .field(
                "limits",
                &RawAnnexBLimits {
                    nal: self.nal.limits(),
                    maximum_access_unit_bytes: self.maximum_access_unit_bytes,
                    maximum_access_unit_nals: self.maximum_access_unit_nals,
                },
            )
            .field("position", &self.nal.position())
            .field("published_bytes", &self.unit_start)
            .field("pending_nals", &self.unit.len())
            .field("end", &self.end)
            .field("failure", &self.nal.failure())
            .finish_non_exhaustive()
    }
}

impl RawAnnexBReader {
    /// A reader at offset zero of `source`, charged to `pool`. The caller provides the
    /// codec from a trusted route or separate probe. Fails with [`Error::Invalid`] when
    /// a limit other than `maximum_padding_bytes` is zero.
    pub fn new(
        pool: &Budget,
        codec: Codec,
        source: SourceId,
        caps: SourceCapabilities,
        limits: RawAnnexBLimits,
    ) -> Result<Self> {
        if limits.maximum_access_unit_bytes == 0 || limits.maximum_access_unit_nals == 0 {
            return Err(Error::Invalid("zero raw access-unit limit"));
        }
        Ok(Self {
            nal: AnnexBNalReader::new(pool, codec, source, caps, limits.nal, true)?,
            codec,
            avc: (codec == Codec::Avc).then(AvcPictures::default),
            maximum_access_unit_bytes: limits.maximum_access_unit_bytes,
            maximum_access_unit_nals: limits.maximum_access_unit_nals,
            unit: BudgetVec::new(pool),
            pending: None,
            unit_start: 0,
            next_offset: 0,
            has_vcl: false,
            random_access: false,
            end: None,
        })
    }

    /// A refused window leaves the request open. A failed reader returns its error.
    pub fn provide(&mut self, window: &InputWindow) -> Result<()> {
        self.healthy()?;
        self.nal.provide(window)
    }

    /// [`provide`](Self::provide) for a window the caller gives away; a refused window
    /// is dropped.
    pub fn provide_owned(&mut self, window: InputWindow) -> Result<()> {
        self.healthy()?;
        self.nal.provide_owned(window)
    }

    /// Start a fresh reader at an independently established access-unit boundary
    /// in the same elementary coordinate system. `preceding_nals` preserves the
    /// original NAL-count limit. No parameter sets or picture history are restored:
    /// the resumed bytes must supply all setup needed for framing and decoding.
    /// Refuses a reader which has consumed input or a count at its limit.
    #[doc(hidden)]
    pub fn resume_at(&mut self, offset: u64, preceding_nals: usize) -> Result<()> {
        self.healthy()?;
        if self.next_offset != 0 || self.pending.is_some() || !self.unit.is_empty() {
            return Err(Error::SourceMismatch);
        }
        self.nal.resume(offset, preceding_nals)?;
        self.unit_start = offset;
        self.next_offset = offset;
        Ok(())
    }

    /// Consume a borrowed slice that fits wholly inside the current NAL
    /// payload. If the reader needs to inspect a possible boundary, the caller
    /// can provide the same slice as a regular input window.
    ///
    /// `Ok(true)` when `bytes` was taken as the answer to `request`. `Ok(false)`,
    /// with no byte taken, when the reader is not in the middle of a NAL unit,
    /// when `bytes` is not 32 to 4096 bytes long, ends in a zero byte or holds
    /// two zero bytes in a row, and when the work left or the unit's buffer
    /// cannot take it.
    ///
    /// A `request` other than the current one is refused, as by
    /// [`provide`](Self::provide); [`Error::Cancelled`] when `cancel` is set.
    pub fn append_payload(
        &mut self,
        request: &InputRequest,
        bytes: &[u8],
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<bool> {
        self.healthy()?;
        if self.pending.is_some() || self.end.is_some() {
            return Ok(false);
        }
        self.nal.append_payload(request, bytes, work, cancel)
    }

    /// An end before the known source length fails the reader with [`Error::Truncated`].
    pub fn finish(&mut self, source: SourceId, token: InputToken) -> Result<()> {
        self.healthy()?;
        let result = self.nal.finish(source, token);
        if matches!(result, Err(Error::Truncated)) {
            self.stop(Error::Truncated);
        }
        result
    }

    /// Subsequent calls return [`Error::Transport`] or [`Error::Cancelled`].
    pub fn fail(
        &mut self,
        source: SourceId,
        token: InputToken,
        failure: SourceFailure,
    ) -> Result<()> {
        self.healthy()?;
        self.nal.fail(source, token, failure)?;
        self.stop(failure.into());
        Ok(())
    }

    /// Reads towards the next access unit. `Ready` carries one; `NeedInput`
    /// carries the request to answer; `End` follows the last access unit of a
    /// finished source. Work is charged per source byte and per NAL unit.
    ///
    /// Fails with [`Error::Unsupported`] for H.264 slice data partitioning, redundant
    /// coded pictures, NAL unit types 13 to 16 and 19 to 21, and an SPS `profile_idc`
    /// other than 44, 66, 77, 88, 100, 110, 122 and 244; [`Error::Invalid`] for an
    /// H.264 slice whose parameter sets the stream has not carried; the error of
    /// [`read_sps`](crate::avc::read_sps), [`read_pps`](crate::avc::read_pps) or
    /// [`read_slice_header`](crate::avc::read_slice_header) for an H.264 parameter set
    /// or slice header it refuses (emulation prevention is read strictly);
    /// [`Error::Truncated`] for an H.265 slice of only its header; [`Error::Limit`]
    /// past an access-unit byte limit, or [`Error::Policy`] past its NAL count; the errors of
    /// [`NalReader::step`](crate::nal::NalReader::step) for the framing.
    /// [`Error::Backpressure`] and [`Error::Allocation`] are retryable: the reader
    /// keeps its progress. Every other error is final and returned again by each later
    /// call.
    // Out of line: inlined into a caller's per-packet dispatch, it slows that
    // caller's other paths.
    #[inline(never)]
    pub fn step(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Step<RawAccessUnit>> {
        self.healthy()?;
        let result = self.advance(work, cancel);
        if let Err(error) = result
            && !retryable(error)
        {
            self.stop(error);
        }
        result
    }

    /// The reader's error is its NAL reader's: every stop goes through it.
    fn healthy(&self) -> Result<()> {
        self.nal.failure().map_or(Ok(()), Err)
    }

    fn stop(&mut self, error: Error) {
        self.nal.stop(error);
        self.pending = None;
        self.unit = BudgetVec::new(self.nal.budget());
    }

    fn advance(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Step<RawAccessUnit>> {
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            if let Some(location) = self.end {
                return Ok(if self.unit.is_empty() {
                    Step::End(location)
                } else {
                    Step::Ready(self.publish())
                });
            }
            if self.pending.is_none() {
                match self.nal.step(work, cancel)? {
                    Step::Ready(nal) => {
                        self.pending = Some(PendingNal { nal, role: None });
                    }
                    Step::NeedInput(request) => return Ok(Step::NeedInput(request)),
                    Step::Yield => return Ok(Step::Yield),
                    Step::End(location) => {
                        debug_assert_eq!(self.next_offset, location.offset);
                        self.end = Some(location);
                        continue;
                    }
                }
            }
            // Matching the optional stage directly adds 5 instructions on a protected DVB subtitle case.
            let pending = self.pending.as_mut().ok_or_else(missing_pending_nal)?;
            let role = if let Some(role) = pending.role {
                role
            } else {
                if !work.try_charge(1) {
                    return Ok(Step::Yield);
                }
                let role = match &mut self.avc {
                    Some(pictures) => avc_role(pictures, &pending.nal, self.has_vcl)?,
                    None => hevc_role(&pending.nal, &self.nal)?,
                };
                pending.role = Some(role);
                role
            };
            if self.has_vcl && role.begins {
                return Ok(Step::Ready(self.publish()));
            }
            if !work.try_charge(1) {
                return Ok(Step::Yield);
            }
            let facts = pending.nal.facts();
            let start = facts
                .framing
                .offset
                .checked_sub(facts.framing.leading_zero_bytes as u64)
                .ok_or(Error::Overflow)?;
            debug_assert_eq!(start, self.next_offset);
            let end = facts
                .payload_offset
                .checked_add(facts.payload_length as u64)
                .and_then(|end| end.checked_add(facts.trailing_zero_bytes as u64))
                .ok_or(Error::Overflow)?;
            let length = end.checked_sub(self.unit_start).ok_or(Error::Overflow)?;
            let extent = usize::try_from(length).map_err(|_| Error::Overflow)?;
            check_limit(extent, self.maximum_access_unit_bytes)?;
            check_count(
                self.unit.len() + 1,
                self.maximum_access_unit_nals,
                "raw Annex B access-unit NAL count",
            )?;

            self.append(role, end)?;
        }
    }

    fn append(&mut self, role: Role, end: u64) -> Result<()> {
        // Holding the staged NAL locally with one writeback measured +1.33% on transport.
        let pending = self.pending.take().ok_or_else(missing_pending_nal)?;
        if let Err(rejected) = self.unit.try_push(pending.nal) {
            self.pending = Some(PendingNal {
                nal: rejected.value,
                role: pending.role,
            });
            return Err(rejected.error);
        }
        self.next_offset = end;
        self.has_vcl |= role.vcl;
        self.random_access |= role.random_access;
        Ok(())
    }

    fn publish(&mut self) -> RawAccessUnit {
        let nals = std::mem::replace(&mut self.unit, BudgetVec::new(self.nal.budget()));
        let range = self.unit_start..self.next_offset;
        self.unit_start = self.next_offset;
        RawAccessUnit {
            source: self.nal.source(),
            codec: self.codec,
            range,
            has_vcl: std::mem::take(&mut self.has_vcl),
            random_access: std::mem::take(&mut self.random_access),
            nals,
        }
    }

    /// Mutable buffer capacity in bytes and completed NALs awaiting a picture
    /// boundary. Fails if input or an unprocessed NAL is buffered, or sizing overflows.
    #[doc(hidden)]
    pub fn input_wait_storage(&self) -> Result<(usize, &[NalUnit<AnnexBPrefix>])> {
        if self.pending.is_some() {
            return Err(Error::Invalid("Annex B reader has an unprocessed NAL"));
        }
        let nal_capacity = self.nal.input_wait_buffer_capacity()?;
        let capacity = self
            .unit
            .capacity()
            .checked_mul(size_of::<NalUnit<AnnexBPrefix>>())
            .and_then(|bytes| bytes.checked_add(nal_capacity))
            .ok_or(Error::Overflow)?;
        Ok((capacity, self.unit.as_slice()))
    }

    /// Takes a read-only inventory of charged storage, including buffered input
    /// and lookahead. Excludes the reader itself and any published access units.
    pub fn live_storage(&self) -> RawAnnexBStorage<'_> {
        let (nal_capacity, input) = self.nal.live_storage();
        RawAnnexBStorage {
            capacity_bytes: nal_capacity
                + self.unit.capacity() * size_of::<NalUnit<AnnexBPrefix>>(),
            nals: self.unit.as_slice(),
            lookahead: self.pending.as_ref().map(|pending| pending.nal.bytes()),
            input,
        }
    }

    /// The request for the bytes the reader takes next, as
    /// [`step`](Self::step) returns it with `NeedInput`.
    pub fn request(&self) -> InputRequest {
        self.nal.request()
    }

    /// The coding standard given at construction.
    pub const fn codec(&self) -> Codec {
        self.codec
    }

    /// The pool input windows, NAL units and access units are charged to.
    pub fn budget(&self) -> &Budget {
        self.nal.budget()
    }

    /// Source extent already handed to the consumer.
    pub const fn published_bytes(&self) -> u64 {
        self.unit_start
    }
}

impl triergon_core::source::InputReceiver for RawAnnexBReader {
    fn provide(&mut self, window: &InputWindow) -> Result<()> {
        RawAnnexBReader::provide(self, window)
    }

    fn finish(&mut self, source: SourceId, token: InputToken) -> Result<()> {
        RawAnnexBReader::finish(self, source, token)
    }

    fn fail(&mut self, source: SourceId, token: InputToken, failure: SourceFailure) -> Result<()> {
        RawAnnexBReader::fail(self, source, token, failure)
    }
}
