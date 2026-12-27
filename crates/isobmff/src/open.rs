//! Bounded composition of the box, table and fragment readers into one movie.
//!
//! [`MovieOpen`] retains `ftyp`, `moov` and `moof` and indexes their tracks and
//! fragments. The caller supplies each [`OpenStep::NeedInput`] through the
//! [`InputCursor`]. [`Movie::read_scope`] records whether the open stopped at the
//! first media box after a front movie or scanned the whole source.
use crate::{
    Limits, Next,
    boxes::{BoxChildren, BoxEvent, BoxHeader, BoxReader, BoxView},
    fields,
    fragment::{
        FragmentBuilder, FragmentContext, FragmentIndex, ImplicitBase, SampleSizePolicy, Trex,
    },
    movie::{EditList, MovieHeader, TrackHeader},
    payload::TerminalMdat,
    table::{SampleTable, SampleTableBuilder, TimingRunPolicy},
};
use std::{
    ops::Range,
    sync::atomic::{AtomicBool, Ordering},
};
use triergon_core::{
    Budget, BudgetVec, Bytes, Error, InputCursor, InputRequest, Result, Step, WorkBudget,
};

fn push<T>(v: &mut BudgetVec<T>, x: T) -> Result<()> {
    v.try_push(x).map_err(|e| e.error)
}

// Keep allocations exact for short indexes; grow long indexes in a cold path.
#[cold]
#[inline(never)]
fn grow_fragmented_index<T>(items: &mut BudgetVec<T>) -> Result<()> {
    items.try_reserve(1)
}

#[inline(always)]
fn reserve_index_entry<T>(items: &mut BudgetVec<T>) -> Result<()> {
    if items.len() >= 16 && items.len() == items.capacity() {
        grow_fragmented_index(items)
    } else {
        items.try_reserve_exact(1)
    }
}
/// A [`BoxReader`] at the cursor's position that reads root boxes of at most
/// `metadata_bytes` into memory, as [`MovieOpen`] reads them: for the roots a caller
/// reads itself after an open that stopped at the first media box. With `recovery` a
/// terminal `mdat` may declare more bytes than the known source length holds.
pub fn box_reader(input: &InputCursor, metadata_bytes: usize, recovery: bool) -> Result<BoxReader> {
    if recovery {
        BoxReader::new_recovery(input, metadata_bytes)
    } else {
        BoxReader::new(input, metadata_bytes)
    }
}
fn required<T>(v: Option<T>, s: &'static str) -> Result<T> {
    v.ok_or(Error::Invalid(s))
}
fn unique(slot: &mut Option<BoxView>, raw: BoxView) -> Result<()> {
    if slot.is_some() {
        return Err(Error::Invalid("duplicate structural movie box"));
    }
    *slot = Some(raw);
    Ok(())
}
fn validate_quicktime_data_handler(raw: &BoxView) -> Result<()> {
    // QTFF Handler reference atom with a counted component name.
    let (fields, name) = raw.payload().split_at_checked(24).ok_or(Error::Truncated)?;
    let (&name_length, name) = name.split_first().ok_or(Error::Truncated)?;
    if fields[..4] != [0; 4]
        || fields[4..8] != *b"dhlr"
        || fields[12..24] != [0; 12]
        || name.len() != usize::from(name_length)
    {
        return Err(Error::Invalid("QuickTime data handler"));
    }
    // Only self-contained URL data references are supported by this opener.
    if fields[8..12] != *b"url " {
        return Err(Error::Unsupported("QuickTime data handler reference type"));
    }
    Ok(())
}
/// Limits for one [`MovieOpen`], in addition to the input cursor's memory budget. A count
/// past its limit is `Error::Policy`; a root box over `metadata_bytes` is `Error::Limit`.
#[derive(Clone, Copy, Debug)]
pub struct OpenLimits {
    /// Largest root box read into memory (`ftyp`, `moov`, `moof`), in bytes; default
    /// 16 MiB.
    pub metadata_bytes: usize,
    /// Most root boxes in the source; default 4096.
    pub roots: usize,
    /// Most tracks, and most `trex` boxes; 1 to 64, default 64.
    pub tracks: usize,
    /// Deepest nesting of container boxes walked in `moov`, which counts as 1; 1 to 32,
    /// default 12.
    pub depth: usize,
    /// Most `moof` boxes during opening and undelivered fragments per track
    /// during forward delivery. The default is 4096.
    pub fragments: usize,
    /// Count limits for every box, table and description walk.
    pub format: Limits,
}
impl Default for OpenLimits {
    fn default() -> Self {
        Self {
            metadata_bytes: 16 * 1024 * 1024,
            roots: 4096,
            tracks: 64,
            depth: 12,
            fragments: 4096,
            format: Limits::default(),
        }
    }
}
#[derive(Debug, Default)]
struct Parts {
    tkhd: Option<BoxView>,
    mdhd: Option<BoxView>,
    hdlr: Option<BoxView>,
    stbl: Option<BoxView>,
    elst: Option<BoxView>,
    dref: Option<BoxView>,
    data_handler_seen: bool,
}
#[derive(Debug)]
struct Frame {
    children: BoxChildren,
    track: Option<usize>,
    kind: [u8; 4],
    data_info_seen: bool,
}
#[derive(Debug)]
struct Walk {
    frames: BudgetVec<Frame>,
    quicktime: bool,
    recover_legacy_data_handler: bool,
    parts: BudgetVec<Parts>,
    movie: Option<MovieHeader>,
    trex: BudgetVec<Trex>,
    seen: u32,
    pending: Option<(BoxView, Option<usize>)>,
}
impl Walk {
    fn new(
        root: &BoxView,
        b: &Budget,
        l: OpenLimits,
        major_brand: Option<[u8; 4]>,
        recover_legacy_data_handler: bool,
    ) -> Result<Self> {
        let mut frames = BudgetVec::new(b);
        frames.try_reserve_exact(l.depth)?;
        push(
            &mut frames,
            Frame {
                children: root.children(0, l.format)?,
                track: None,
                kind: root.header().kind,
                data_info_seen: false,
            },
        )?;
        Ok(Self {
            frames,
            quicktime: major_brand == Some(*b"qt  "),
            recover_legacy_data_handler,
            parts: BudgetVec::new(b),
            movie: None,
            trex: BudgetVec::new(b),
            seen: 0,
            pending: None,
        })
    }
    fn poll(&mut self, w: &mut WorkBudget, c: &AtomicBool, l: OpenLimits) -> Result<bool> {
        if c.load(Ordering::Relaxed) {
            return Err(Error::Cancelled);
        }
        if let Some((raw, track)) = self.pending.as_ref() {
            if !w.try_charge(1) {
                return Ok(false);
            }
            // Keep the exact consumed box until all fallible work has succeeded.
            let (raw, track) = (raw.clone(), *track);
            self.accept(raw, track, l)?;
            self.pending = None;
            return Ok(false);
        }
        let Some(frame) = self.frames.as_mut_slice().last_mut() else {
            return Ok(true);
        };
        let track = frame.track;
        match frame.children.poll(w)? {
            Next::Yield => Ok(false),
            Next::End => {
                self.frames.pop();
                Ok(self.frames.is_empty())
            }
            Next::Item(raw) => {
                self.seen = self.seen.checked_add(1).ok_or(Error::Overflow)?;
                if self.seen > l.format.max_boxes {
                    return Err(Error::Policy("movie boxes"));
                }
                self.pending = Some((raw, track));
                Ok(false)
            }
        }
    }
    fn accept(&mut self, raw: BoxView, track: Option<usize>, l: OpenLimits) -> Result<()> {
        let kind = raw.header().kind;
        if kind == *b"trak" {
            if self.parts.len() == l.tracks {
                return Err(Error::Policy("tracks"));
            }
            let index = self.parts.len();
            self.parts.try_reserve_exact(1)?;
            // Descend validates the depth/child header before the part is published.
            self.descend(raw, Some(index), l)?;
            push(&mut self.parts, Parts::default())?;
        } else if [*b"mdia", *b"minf", *b"dinf", *b"edts", *b"mvex"].contains(&kind) {
            self.descend(raw, track, l)?;
            if self.quicktime
                && kind == *b"dinf"
                && let [.., parent, _] = self.frames.as_mut_slice()
            {
                parent.data_info_seen = true;
            }
        } else if kind == *b"mvhd" {
            if self.movie.is_some() {
                return Err(Error::Invalid("duplicate movie header"));
            }
            self.movie = Some(MovieHeader::parse(&raw)?);
        } else if kind == *b"trex" {
            if self.trex.len() == l.tracks {
                return Err(Error::Policy("trex boxes"));
            }
            let trex = Trex::parse(&raw)?;
            if self.trex.iter().any(|seen| seen.track_id == trex.track_id) {
                return Err(Error::Invalid("duplicate trex for one track"));
            }
            push(&mut self.trex, trex)?;
        } else if let (Some(t), frames @ [.., parent]) = (track, self.frames.as_slice()) {
            let p = &mut self.parts.as_mut_slice()[t];
            match &kind {
                b"tkhd" => unique(&mut p.tkhd, raw)?,
                b"mdhd" => unique(&mut p.mdhd, raw)?,
                b"hdlr" if parent.kind == *b"mdia" => unique(&mut p.hdlr, raw)?,
                b"hdlr" => {
                    let legacy = self.recover_legacy_data_handler
                        && raw.payload().get(..12) == Some(b"\0\0\0\0dhlrcios");
                    if !(self.quicktime || legacy)
                        || !matches!(
                            frames,
                            [_, trak, mdia, minf]
                                if [trak.kind, mdia.kind, minf.kind] == [*b"trak", *b"mdia", *b"minf"]
                        )
                    {
                        return Err(Error::Invalid("unexpected track handler box"));
                    }
                    if p.data_handler_seen {
                        return Err(Error::Invalid("duplicate QuickTime data handler"));
                    }
                    if (!legacy && parent.data_info_seen)
                        || p.hdlr
                            .as_ref()
                            .is_none_or(|handler| handler.payload().get(4..8) != Some(b"mhlr"))
                    {
                        return Err(Error::Invalid("QuickTime data handler placement"));
                    }
                    if legacy {
                        // Data source selection still uses the checked data references.
                        let name = raw.payload().get(24..).ok_or(Error::Truncated)?;
                        let (&length, name) = name.split_first().ok_or(Error::Truncated)?;
                        if name.len() != usize::from(length) {
                            return Err(Error::Invalid("legacy QuickTime data handler"));
                        }
                    } else {
                        validate_quicktime_data_handler(&raw)?;
                    }
                    p.data_handler_seen = true;
                }
                b"stbl" => unique(&mut p.stbl, raw)?,
                b"elst" => unique(&mut p.elst, raw)?,
                b"dref" => unique(&mut p.dref, raw)?,
                _ => {}
            }
        }
        Ok(())
    }
    fn descend(&mut self, raw: BoxView, track: Option<usize>, l: OpenLimits) -> Result<()> {
        if self.frames.len() == l.depth {
            return Err(Error::Policy("movie box depth"));
        }
        push(
            &mut self.frames,
            Frame {
                children: raw.children(0, l.format)?,
                track,
                kind: raw.header().kind,
                data_info_seen: false,
            },
        )
    }
}
/// How much of the source an open read; see [`Movie::read_scope`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MetadataReadScope {
    /// Every root box, to the end of the source.
    CompleteEntity,
    /// The movie came first and the open stopped at this first `mdat` header; later root
    /// boxes, fragments included, were not read.
    FrontMetadataBeforeMdat(BoxHeader),
}
/// One opened track: its headers, checked sample table, edit list and fragment indexes.
#[derive(Debug)]
pub struct MovieTrack {
    pub(crate) header: TrackHeader,
    pub(crate) table: SampleTable,
    pub(crate) edits: Option<EditList>,
    pub(crate) fragments: BudgetVec<FragmentIndex>,
    pub(crate) raw_dref: BoxView,
    pub(crate) next_ordinal: u64,
}

/// Most payload bytes of `mdat` boxes that precede `moov` an open keeps
/// ([`Movie::media_cache`]) when its source cannot go back to them.
pub const RETAINED_MEDIA_BYTES: usize = 32 * 1024;

/// The payload of one `mdat` kept in memory, because its source cannot be read again.
#[derive(Clone, Debug)]
pub struct CachedMedia {
    pub(crate) start: u64,
    pub(crate) bytes: Bytes,
}

/// A [`CachedMedia`] being read from the input cursor.
#[derive(Debug)]
pub struct PendingMedia {
    start: u64,
    length: usize,
    buffer: BudgetVec<u8>,
}

impl CachedMedia {
    /// Absolute offset of the first retained byte.
    pub fn start(&self) -> u64 {
        self.start
    }
    /// The original contiguous media bytes, charged to the input budget.
    pub fn bytes(&self) -> &Bytes {
        &self.bytes
    }
}

impl PendingMedia {
    /// Reserves `length` bytes in `pool` for media starting at absolute offset `start`.
    /// Returns a budget or allocation error if the reservation fails.
    pub fn new(start: u64, length: usize, pool: &Budget) -> Result<Self> {
        let mut buffer = BudgetVec::new(pool);
        buffer.try_reserve_exact(length)?;
        Ok(Self {
            start,
            length,
            buffer,
        })
    }

    /// Reads exactly the reserved byte count from the caller-positioned cursor.
    /// Propagates input requests, cancellation and premature end. A ready result
    /// owns the pooled bytes.
    pub fn poll(
        &mut self,
        input: &mut InputCursor,
        w: &mut WorkBudget,
        c: &AtomicBool,
    ) -> Result<Step<CachedMedia>> {
        let remaining = self.length - self.buffer.len();
        if remaining != 0 {
            return match input.read_append(&mut self.buffer, remaining, w, c)? {
                Step::Ready(_) | Step::Yield => Ok(Step::Yield),
                Step::NeedInput(r) => Ok(Step::NeedInput(r)),
                Step::End(at) => Ok(Step::End(at)),
            };
        }
        input.read_into(&mut [], w, c)?;
        if !w.try_charge(1) {
            return Ok(Step::Yield);
        }
        let buffer = std::mem::replace(&mut self.buffer, BudgetVec::new(input.budget()));
        match buffer.freeze() {
            Ok(bytes) => Ok(Step::Ready(CachedMedia {
                start: self.start,
                bytes,
            })),
            Err(failure) => {
                self.buffer = failure.value;
                Err(failure.error)
            }
        }
    }
}

/// An opened movie: its header, its tracks with their indexes, the `mdat` extents and
/// the retained root boxes, as far into the source as [`Self::read_scope`] says the
/// open read.
#[derive(Debug)]
pub struct Movie {
    pub(crate) read_scope: MetadataReadScope,
    pub(crate) recovery: bool,
    pub(crate) source: triergon_core::SourceId,
    pub(crate) generation: u64,
    pub(crate) source_length: Option<u64>,
    pub(crate) movie: MovieHeader,
    pub(crate) trex: BudgetVec<Trex>,
    pub(crate) tracks: BudgetVec<MovieTrack>,
    pub(crate) media: BudgetVec<Range<u64>>,
    pub(crate) media_cache: BudgetVec<CachedMedia>,
    pub(crate) terminal_mdat: Option<TerminalMdat>,
    pub(crate) raw_roots: BudgetVec<BoxView>,
    pub(crate) major_brand: Option<[u8; 4]>,
    pub(crate) pool: Budget,
}
impl Movie {
    /// The major brand from the first `ftyp` read.
    pub fn major_brand(&self) -> Option<[u8; 4]> {
        self.major_brand
    }
    /// Whether the open indexed the whole source or stopped at the first media header.
    pub fn read_scope(&self) -> MetadataReadScope {
        self.read_scope
    }
    /// The terminal size-zero `mdat` of a metadata-first open, if one was encountered.
    pub fn terminal_mdat(&self) -> Option<TerminalMdat> {
        self.terminal_mdat
    }
    /// The tracks, in `moov` order.
    pub fn tracks(&self) -> &[MovieTrack] {
        self.tracks.as_slice()
    }
    /// The root boxes read into memory (`ftyp`, `moov`, `moof`), in file order.
    pub fn raw_roots(&self) -> &[BoxView] {
        self.raw_roots.as_slice()
    }
    /// Clock and duration from `mvhd`.
    pub fn header(&self) -> &MovieHeader {
        &self.movie
    }
    /// The source the movie was read from.
    pub fn source(&self) -> triergon_core::SourceId {
        self.source
    }
    /// Source generation captured by [`MovieOpen::finish`], for matching later reads.
    pub fn generation(&self) -> u64 {
        self.generation
    }
    /// The source length in bytes, if the source stated one.
    pub fn source_length(&self) -> Option<u64> {
        self.source_length
    }
    /// Whether the recovery opener produced this movie.
    pub fn recovery(&self) -> bool {
        self.recovery
    }
    /// Payload extents of the `mdat` boxes, in source order.
    pub fn media(&self) -> &[Range<u64>] {
        self.media.as_slice()
    }
    /// The fragment defaults of the `trex` boxes in `mvex`.
    pub fn trex(&self) -> &[Trex] {
        self.trex.as_slice()
    }
    /// The `mdat` payloads kept in memory, in file order: those that preceded `moov` on
    /// a source without random access, within [`RETAINED_MEDIA_BYTES`] in all.
    pub fn media_cache(&self) -> &[CachedMedia] {
        self.media_cache.as_slice()
    }
    /// The budget the movie's boxes, indexes and kept media are charged to.
    pub fn pool(&self) -> &Budget {
        &self.pool
    }
}
impl MovieTrack {
    /// The track's edit list, if it has an `elst`.
    pub fn edits(&self) -> Option<&EditList> {
        self.edits.as_ref()
    }
    /// The track's `tkhd`, `mdhd` and `hdlr` facts.
    pub fn header(&self) -> &TrackHeader {
        &self.header
    }
    /// Checked `stbl`, including the track's sample descriptions.
    pub fn table(&self) -> &SampleTable {
        &self.table
    }
    /// The track's fragment indexes, in file order.
    pub fn fragments(&self) -> &[FragmentIndex] {
        self.fragments.as_slice()
    }
    /// The track's `dref` box as read; every sample entry refers to a self-contained
    /// entry in it.
    pub fn raw_dref(&self) -> &BoxView {
        &self.raw_dref
    }
    /// 1-based ordinal after the last regular or fragment sample.
    pub fn next_ordinal(&self) -> u64 {
        self.next_ordinal
    }
    /// Decode time just after the last regular or fragment sample, in media ticks: where
    /// a following fragment without `tfdt` starts (ISO/IEC 14496-12 §8.8.12.1). The last
    /// fragment's end, `None` when its times are unknown, or else the `stts` total, zero
    /// for an empty table. `Error::Overflow` when that total does not fit.
    pub fn decode_end(&self) -> Result<Option<i128>> {
        match self.fragments().last() {
            Some(fragment) => Ok(fragment.decode_end()),
            None => self.table.decode_end().map(Some),
        }
    }
}
/// What one [`MovieOpen::advance`] did.
#[derive(Debug)]
pub enum OpenStep {
    /// Call `advance` again, with a new work budget if this one is spent.
    Yield,
    /// Answer this request through the input cursor, then call `advance` again.
    NeedInput(InputRequest),
    /// A root box was passed or retained.
    Root(BoxHeader),
    /// The movie is complete: call [`MovieOpen::finish`].
    Ready,
}

#[derive(Debug)]
enum TrackBuildPhase {
    References {
        children: BoxChildren,
        pending: Option<bool>,
    },
    Descriptions(usize),
}

#[derive(Debug)]
struct TrackBuild {
    builder: SampleTableBuilder,
    phase: TrackBuildPhase,
}

type TrackHeaderReader = fn(&BoxView, &BoxView, &BoxView) -> Result<TrackHeader>;

#[derive(Debug)]
#[expect(
    clippy::large_enum_variant,
    reason = "Keep the track build inline without allocating for each track"
)]
enum TrackPosition {
    Next,
    Building(TrackBuild),
}

struct TrackIndexing<'a> {
    part: &'a mut Parts,
    tracks: &'a mut BudgetVec<MovieTrack>,
    position: &'a mut TrackPosition,
    references: &'a mut BudgetVec<bool>,
    pool: &'a Budget,
    limits: Limits,
    timing_policy: TimingRunPolicy,
    recovery: Option<TrackHeaderReader>,
}

impl TrackIndexing<'_> {
    // A separate track-building frame increases open instructions by about 10%.
    #[inline(always)]
    fn poll(self, w: &mut WorkBudget) -> Result<OpenStep> {
        let p = self.part;
        let build = loop {
            match self.position {
                TrackPosition::Building(build) => break build,
                TrackPosition::Next => {
                    if !w.try_charge(1) {
                        return Ok(OpenStep::Yield);
                    }
                    let raw = required(p.stbl.clone(), "missing sample table")?;
                    let mut builder = SampleTableBuilder::with_timing_policy(
                        raw,
                        self.pool.clone(),
                        self.limits,
                        self.timing_policy,
                    )?;
                    if self.recovery.is_some() {
                        builder.allow_legacy_dependency_flags();
                    }
                    let dref = p
                        .dref
                        .as_ref()
                        .ok_or(Error::Invalid("missing source data references"))?;
                    if fields::u32_at(dref.payload(), 0)? != 0 {
                        return Err(Error::Unsupported("data reference flags"));
                    }
                    let children = dref.children(8, self.limits)?;
                    p.stbl = None;
                    *self.position = TrackPosition::Building(TrackBuild {
                        builder,
                        phase: TrackBuildPhase::References {
                            children,
                            pending: None,
                        },
                    });
                }
            }
        };
        if let TrackBuildPhase::References { children, pending } = &mut build.phase {
            if let Some(value) = *pending {
                if !w.try_charge(1) {
                    return Ok(OpenStep::Yield);
                }
                push(self.references, value)?;
                *pending = None;
                return Ok(OpenStep::Yield);
            }
            match children.poll(w)? {
                Next::Yield => return Ok(OpenStep::Yield),
                Next::Item(raw) => {
                    if self.references.len() >= self.limits.max_descriptions as usize {
                        return Err(Error::Policy("data references"));
                    }
                    *pending = Some(raw.header().kind == *b"url " && raw.payload() == [0, 0, 0, 1]);
                    return Ok(OpenStep::Yield);
                }
                Next::End => {
                    if fields::u32_at(children.parent().payload(), 4)? as usize
                        != self.references.len()
                    {
                        return Err(Error::Invalid("data reference count"));
                    }
                    build.phase = TrackBuildPhase::Descriptions(0);
                }
            }
        }
        let TrackBuildPhase::Descriptions(description_at) = &mut build.phase else {
            return Err(Error::Internal(
                "description validation before data references",
            ));
        };
        build.builder.poll(w)?;
        let Some(table) = build.builder.built() else {
            return Ok(OpenStep::Yield);
        };
        if let Some(desc) = table.descriptions().get(*description_at) {
            if !w.try_charge(1) {
                return Ok(OpenStep::Yield);
            }
            let at = usize::from(desc.data_reference_index)
                .checked_sub(1)
                .ok_or(Error::Invalid("zero reference"))?;
            match self.references.as_slice().get(at) {
                Some(true) => {}
                Some(false) => {
                    return Err(Error::Unsupported("external source data reference"));
                }
                None => return Err(Error::Invalid("dangling source data reference")),
            }
            *description_at += 1;
            return Ok(OpenStep::Yield);
        }
        if !w.try_charge(1) {
            return Ok(OpenStep::Yield);
        }
        let tkhd = p.tkhd.as_ref().ok_or(Error::Invalid("missing tkhd"))?;
        let mdhd = p.mdhd.as_ref().ok_or(Error::Invalid("missing mdhd"))?;
        let hdlr = p.hdlr.as_ref().ok_or(Error::Invalid("missing hdlr"))?;
        let header = if let Some(read) = self.recovery {
            read(tkhd, mdhd, hdlr)?
        } else {
            TrackHeader::parse(tkhd, mdhd, hdlr)?
        };
        if self
            .tracks
            .as_slice()
            .iter()
            .any(|t| t.header.track_id == header.track_id)
        {
            return Err(Error::Invalid("duplicate source track ID"));
        }
        let edits = p
            .elst
            .clone()
            .map(|b| EditList::parse(b, self.limits))
            .transpose()?;
        self.tracks.try_reserve_exact(1)?;
        let next_ordinal = table.sample_count().checked_add(1).ok_or(Error::Overflow)?;
        let TrackPosition::Building(build) = std::mem::replace(self.position, TrackPosition::Next)
        else {
            return Err(Error::Internal("track build missing"));
        };
        push(
            self.tracks,
            MovieTrack {
                header,
                next_ordinal,
                table: build.builder.finish()?,
                edits,
                fragments: BudgetVec::new(self.pool),
                // Moving the reference into the child walk costs 0.15% on a playback open.
                raw_dref: required(p.dref.take(), "missing dref")?,
            },
        )?;
        p.elst = None;
        self.references.clear();
        Ok(OpenStep::Yield)
    }
}

/// An opened track as a fragment's admission sees it: the opener holds one bare, the
/// neutral reader inside its reading state.
pub(crate) trait FragmentTrack {
    fn opened(&self) -> &MovieTrack;
    fn opened_mut(&mut self) -> &mut MovieTrack;
}
impl FragmentTrack for MovieTrack {
    fn opened(&self) -> &MovieTrack {
        self
    }
    fn opened_mut(&mut self) -> &mut MovieTrack {
        self
    }
}

/// The fragment defaults of the track `id` among a movie's `trex` boxes.
pub(crate) fn fragment_defaults(trex: &[Trex], id: u32) -> Result<Trex> {
    trex.iter()
        .find(|defaults| defaults.track_id == id)
        .copied()
        .ok_or(Error::Invalid("fragment missing trex"))
}

/// Admits the `traf` boxes of one `moof` to their tracks, in file order: each becomes
/// the next [`FragmentIndex`] of its track and moves the track's next ordinal past its
/// samples.
#[derive(Debug)]
pub(crate) struct MoofWalk {
    children: BoxChildren,
    previous_traf: Option<u64>,
    traf: TrafStage,
}
impl MoofWalk {
    pub(crate) fn new(moof: &BoxView, limits: Limits) -> Result<Self> {
        Ok(Self {
            children: moof.children(0, limits)?,
            previous_traf: None,
            traf: TrafStage::Next,
        })
    }
    /// One bounded step; `true` once the `moof` holds no further box. `defaults` gives a
    /// track's `trex` by its `track_ID`. `sample_sizes` controls zero-length samples.
    #[inline(always)]
    pub(crate) fn poll<T: FragmentTrack>(
        &mut self,
        tracks: &mut [T],
        defaults: impl FnOnce(u32) -> Result<Trex>,
        pool: &Budget,
        limits: Limits,
        sample_sizes: SampleSizePolicy,
        w: &mut WorkBudget,
    ) -> Result<bool> {
        match &mut self.traf {
            TrafStage::Next => match self.children.poll(w)? {
                Next::Yield => {}
                Next::Item(raw) if raw.header().kind == *b"traf" => {
                    self.traf = TrafStage::Scan {
                        children: raw.children(0, limits)?,
                        raw,
                    };
                }
                Next::Item(_) => {}
                Next::End => return Ok(true),
            },
            TrafStage::Scan { raw, children } => match children.poll(w)? {
                Next::Yield => {}
                Next::Item(header) if header.header().kind == *b"tfhd" => {
                    let id = fields::u32_at(header.payload(), 4)?;
                    let track = tracks
                        .iter()
                        .position(|t| t.opened().header.track_id == id)
                        .ok_or(Error::Invalid("fragment unknown source track"))?;
                    let t = tracks[track].opened();
                    let defaults = defaults(id)?;
                    let first = t.next_ordinal;
                    let context = FragmentContext {
                        moof_start: self.children.parent().header().start,
                        implicit_base: self
                            .previous_traf
                            .map_or(ImplicitBase::FirstTraf, ImplicitBase::PreviousTraf),
                        decode_origin: None,
                        first_ordinal: first,
                        description_count: u32::try_from(t.table.descriptions().len())
                            .map_err(|_| Error::Overflow)?,
                    };
                    let inherited = t.decode_end()?;
                    self.traf = TrafStage::Build {
                        track,
                        builder: FragmentBuilder::with_sample_size_policy(
                            raw.clone(),
                            defaults,
                            context,
                            pool.clone(),
                            limits,
                            inherited,
                            sample_sizes,
                        )?,
                    };
                }
                Next::Item(_) => {}
                Next::End => return Err(Error::Invalid("traf missing tfhd")),
            },
            TrafStage::Build { track, builder } => {
                if !builder.is_ready() {
                    builder.poll(w)?;
                    return Ok(false);
                }
                if !w.try_charge(1) {
                    return Ok(false);
                }
                let (count, end) = builder.opening_extent()?;
                let track = tracks[*track].opened_mut();
                let next = track
                    .next_ordinal
                    .checked_add(count)
                    .ok_or(Error::Overflow)?;
                reserve_index_entry(&mut track.fragments)?;
                let TrafStage::Build { builder, .. } =
                    std::mem::replace(&mut self.traf, TrafStage::Next)
                else {
                    return Err(Error::Internal("fragment builder left its stage"));
                };
                push(&mut track.fragments, builder.finish()?)?;
                track.next_ordinal = next;
                self.previous_traf = Some(end);
            }
        }
        Ok(false)
    }
}

#[derive(Debug)]
#[repr(u8)]
#[expect(
    clippy::large_enum_variant,
    reason = "Keep the builder inline without a per-fragment allocation"
)]
enum TrafStage {
    Next,
    Scan {
        raw: BoxView,
        children: BoxChildren,
    },
    Build {
        track: usize,
        builder: FragmentBuilder,
    },
}

#[derive(Clone, Copy, Debug)]
#[repr(u8)]
enum OpenMode {
    Complete,
    Progressive,
    Recovery {
        read_header: TrackHeaderReader,
        sample_sizes: SampleSizePolicy,
    },
}

#[derive(Debug)]
enum PendingRoot {
    Next,
    Header(BoxHeader),
    Metadata(BoxView),
    Media(PendingMedia),
}

#[derive(Debug)]
struct MovieMetadata {
    header: Option<MovieHeader>,
    trex: BudgetVec<Trex>,
}

#[derive(Debug)]
#[expect(
    clippy::large_enum_variant,
    reason = "Keep the fragment walk inline without allocating for each root box"
)]
enum FragmentPosition {
    Next(usize),
    Walking { index: usize, walk: MoofWalk },
}

#[derive(Debug)]
#[expect(
    clippy::large_enum_variant,
    reason = "Hold each bounded opening stage inline"
)]
enum OpenStage {
    Roots {
        reader: BoxReader,
        pending: PendingRoot,
    },
    Indexing {
        walk: Walk,
        position: TrackPosition,
    },
    Fragments {
        metadata: MovieMetadata,
        position: FragmentPosition,
    },
    Ready(MovieMetadata),
    Taken,
}

/// The resumable opener over a caller-driven [`InputCursor`]: it walks the root
/// boxes, the movie and every fragment, and validates each track.
#[derive(Debug)]
pub struct MovieOpen {
    stage: OpenStage,
    data: OpenData,
}

#[derive(Debug)]
struct OpenData {
    read_scope: MetadataReadScope,
    terminal_mdat: Option<TerminalMdat>,
    moov: Option<BoxView>,
    roots: BudgetVec<BoxView>,
    media: BudgetVec<Range<u64>>,
    media_cache: BudgetVec<CachedMedia>,
    moofs: BudgetVec<BoxView>,
    tracks: BudgetVec<MovieTrack>,
    references: BudgetVec<bool>,
    pool: Budget,
    source: triergon_core::SourceId,
    limits: OpenLimits,
    remaining_cache_bytes: usize,
    top_count: usize,
    mode: OpenMode,
    timing_policy: TimingRunPolicy,
    brand: Option<[u8; 4]>,
}
impl MovieOpen {
    /// An opener reading every root box from the cursor's position; `Error::Invalid` for
    /// limits outside the ranges [`OpenLimits`] states.
    pub fn new(input: &InputCursor, limits: OpenLimits) -> Result<Self> {
        Self::new_inner(input, limits, OpenMode::Complete)
    }

    /// Sets the surplus timing policy for tables whose build has yet to start.
    pub fn set_timing_policy(&mut self, policy: TimingRunPolicy) {
        self.data.timing_policy = policy;
    }

    /// Opens a metadata-first movie through the first media header, even on a
    /// seekable source. The caller reads later fragments. Limits are as in [`Self::new`].
    pub fn new_progressive(input: &InputCursor, limits: OpenLimits) -> Result<Self> {
        Self::new_inner(input, limits, OpenMode::Progressive)
    }

    /// The open a source's capabilities call for: [`new`](Self::new) with random
    /// access, [`new_progressive`](Self::new_progressive) without.
    pub(crate) fn for_source(input: &InputCursor, limits: OpenLimits) -> Result<Self> {
        if input.capabilities().random_access {
            Self::new(input, limits)
        } else {
            Self::new_progressive(input, limits)
        }
    }

    pub(crate) fn with_recovery(
        input: &InputCursor,
        limits: OpenLimits,
        read_header: TrackHeaderReader,
        sample_sizes: SampleSizePolicy,
    ) -> Result<Self> {
        Self::new_inner(
            input,
            limits,
            OpenMode::Recovery {
                read_header,
                sample_sizes,
            },
        )
    }

    fn new_inner(input: &InputCursor, limits: OpenLimits, mode: OpenMode) -> Result<Self> {
        if limits.tracks == 0
            || limits.tracks > 64
            || limits.depth == 0
            || limits.depth > 32
            || limits.roots == 0
        {
            return Err(Error::Invalid("movie open limits"));
        }
        let pool = input.budget().clone();
        let reader = box_reader(
            input,
            limits.metadata_bytes,
            matches!(mode, OpenMode::Recovery { .. }),
        )?;
        Ok(Self {
            stage: OpenStage::Roots {
                reader,
                pending: PendingRoot::Next,
            },
            data: OpenData {
                mode,
                timing_policy: TimingRunPolicy::default(),
                limits,
                pool: pool.clone(),
                source: input.source(),
                roots: BudgetVec::new(&pool),
                media: BudgetVec::new(&pool),
                media_cache: BudgetVec::new(&pool),
                remaining_cache_bytes: RETAINED_MEDIA_BYTES,
                terminal_mdat: None,
                moofs: BudgetVec::new(&pool),
                moov: None,
                brand: None,
                read_scope: MetadataReadScope::CompleteEntity,
                top_count: 0,
                tracks: BudgetVec::new(&pool),
                references: BudgetVec::new(&pool),
            },
        })
    }

    /// `true` once [`MovieOpen::advance`] has returned [`OpenStep::Ready`].
    pub fn is_ready(&self) -> bool {
        matches!(self.stage, OpenStage::Ready(_) | OpenStage::Taken)
    }

    /// One bounded step. Cancellation is checked during input reads and the `moov` walk.
    pub fn advance(
        &mut self,
        input: &mut InputCursor,
        w: &mut WorkBudget,
        c: &AtomicBool,
    ) -> Result<OpenStep> {
        if self.is_ready() {
            return Ok(OpenStep::Ready);
        }
        if w.remaining() == 0 {
            return Ok(OpenStep::Yield);
        }
        let data = &mut self.data;
        loop {
            match &mut self.stage {
                OpenStage::Roots { reader, pending } => {
                    let walk = match pending {
                        PendingRoot::Next => match reader.poll(input, w, c)? {
                            Step::NeedInput(request) => return Ok(OpenStep::NeedInput(request)),
                            Step::Yield => return Ok(OpenStep::Yield),
                            Step::End(_) => data.index_walk()?,
                            Step::Ready(BoxEvent::Header(header)) => {
                                data.top_count =
                                    data.top_count.checked_add(1).ok_or(Error::Overflow)?;
                                if data.top_count > data.limits.roots {
                                    return Err(Error::Policy("root boxes"));
                                }
                                *pending = PendingRoot::Header(header);
                                return Ok(OpenStep::Yield);
                            }
                            Step::Ready(BoxEvent::Metadata(raw)) => {
                                *pending = PendingRoot::Metadata(raw);
                                return Ok(OpenStep::Yield);
                            }
                            Step::Ready(BoxEvent::Skipped(header)) => {
                                return Ok(OpenStep::Root(header));
                            }
                        },
                        PendingRoot::Header(header) => {
                            let h = *header;
                            if !w.try_charge(1) {
                                return Ok(OpenStep::Yield);
                            }
                            if h.kind == *b"mdat" {
                                if data.media.len() >= data.limits.roots {
                                    return Err(Error::Policy("media boxes"));
                                }
                                if matches!(data.mode, OpenMode::Progressive) && data.moov.is_none()
                                {
                                    return Err(Error::Unsupported(
                                        "progressive MP4 needs front metadata",
                                    ));
                                }
                                if let Some(moov) = data.moov.as_ref().filter(|_| {
                                    matches!(data.mode, OpenMode::Progressive)
                                        || !input.capabilities().random_access
                                }) {
                                    let terminal = if h.size.is_none() {
                                        if !data.media.is_empty() {
                                            return Err(Error::Unsupported(
                                                "open MDAT startup needs front movie before media",
                                            ));
                                        }
                                        Some(TerminalMdat::new(h)?)
                                    } else {
                                        None
                                    };
                                    let walk = data.walk(moov)?;
                                    if terminal.is_none() {
                                        push(&mut data.media, h.payload_range()?)?;
                                    }
                                    data.terminal_mdat = terminal;
                                    data.read_scope = MetadataReadScope::FrontMetadataBeforeMdat(h);
                                    walk
                                } else {
                                    *pending = data.pass_media(reader, h, input)?;
                                    return Ok(OpenStep::Yield);
                                }
                            } else {
                                if [*b"moov", *b"moof", *b"ftyp"].contains(&h.kind) {
                                    reader.read_metadata(input)?;
                                } else {
                                    reader.skip(input)?;
                                }
                                *pending = PendingRoot::Next;
                                return Ok(OpenStep::Yield);
                            }
                        }
                        PendingRoot::Metadata(raw) => {
                            if !w.try_charge(1) {
                                return Ok(OpenStep::Yield);
                            }
                            let header = data.accept_metadata(raw)?;
                            *pending = PendingRoot::Next;
                            return Ok(OpenStep::Root(header));
                        }
                        PendingRoot::Media(media) => {
                            return match media.poll(input, w, c)? {
                                Step::Ready(cached) => {
                                    data.remaining_cache_bytes -= cached.bytes.len();
                                    push(&mut data.media_cache, cached)?;
                                    *pending = PendingRoot::Next;
                                    *reader = box_reader(
                                        input,
                                        data.limits.metadata_bytes,
                                        matches!(data.mode, OpenMode::Recovery { .. }),
                                    )?;
                                    Ok(OpenStep::Yield)
                                }
                                Step::NeedInput(request) => Ok(OpenStep::NeedInput(request)),
                                Step::Yield => Ok(OpenStep::Yield),
                                Step::End(_) => Err(Error::Truncated),
                            };
                        }
                    };
                    self.stage = OpenStage::Indexing {
                        walk,
                        position: TrackPosition::Next,
                    };
                    return Ok(OpenStep::Yield);
                }
                OpenStage::Indexing { walk, position } => {
                    if !walk.frames.is_empty() {
                        walk.poll(w, c, data.limits)?;
                        return Ok(OpenStep::Yield);
                    }
                    if let Some(part) = walk.parts.as_mut_slice().get_mut(data.tracks.len()) {
                        return TrackIndexing {
                            part,
                            position,
                            tracks: &mut data.tracks,
                            references: &mut data.references,
                            pool: &data.pool,
                            limits: data.limits.format,
                            timing_policy: data.timing_policy,
                            recovery: match data.mode {
                                OpenMode::Recovery { read_header, .. } => Some(read_header),
                                _ => None,
                            },
                        }
                        .poll(w);
                    }
                    let metadata = MovieMetadata {
                        header: walk.movie.take(),
                        trex: std::mem::replace(&mut walk.trex, BudgetVec::new(&data.pool)),
                    };
                    self.stage = OpenStage::Fragments {
                        metadata,
                        position: FragmentPosition::Next(0),
                    };
                }
                OpenStage::Fragments { metadata, position } => {
                    match position {
                        FragmentPosition::Next(index) => {
                            if let Some(moof) = data.moofs.as_slice().get(*index) {
                                *position = FragmentPosition::Walking {
                                    index: *index,
                                    walk: MoofWalk::new(moof, data.limits.format)?,
                                };
                                continue;
                            }
                        }
                        FragmentPosition::Walking { index, walk } => {
                            let trex = metadata.trex.as_slice();
                            if walk.poll(
                                data.tracks.as_mut_slice(),
                                |id| fragment_defaults(trex, id),
                                &data.pool,
                                data.limits.format,
                                match data.mode {
                                    OpenMode::Recovery { sample_sizes, .. } => sample_sizes,
                                    _ => SampleSizePolicy::AllowEmpty,
                                },
                                w,
                            )? {
                                *position = FragmentPosition::Next(*index + 1);
                            }
                            return Ok(OpenStep::Yield);
                        }
                    }
                    let movie = MovieMetadata {
                        header: metadata.header.take(),
                        trex: std::mem::replace(&mut metadata.trex, BudgetVec::new(&data.pool)),
                    };
                    self.stage = OpenStage::Ready(movie);
                    return Ok(OpenStep::Ready);
                }
                OpenStage::Ready(_) | OpenStage::Taken => return Ok(OpenStep::Ready),
            }
        }
    }

    /// Takes the opened movie from the opener, binding it to the generation of `input`,
    /// which must be the cursor the movie was read from: another pool is
    /// `Error::ForeignPool` and another source `Error::SourceMismatch`, and the movie stays
    /// with the opener. Returns `Error::Invalid` before [`OpenStep::Ready`] or after the
    /// movie has been taken.
    pub fn finish(&mut self, input: &InputCursor) -> Result<Movie> {
        let data = &mut self.data;
        match self.stage {
            OpenStage::Ready(_) => {}
            OpenStage::Taken => return Err(Error::Invalid("movie already taken")),
            _ => return Err(Error::Invalid("movie not ready")),
        }
        crate::require_input_generation(input, &data.pool, data.source, input.generation())?;
        let OpenStage::Ready(metadata) = std::mem::replace(&mut self.stage, OpenStage::Taken)
        else {
            return Err(Error::Internal(
                "opener stage changed while taking the movie",
            ));
        };
        Ok(Movie {
            read_scope: data.read_scope,
            recovery: matches!(data.mode, OpenMode::Recovery { .. }),
            source: input.source(),
            generation: input.generation(),
            source_length: input.capabilities().length,
            movie: required(metadata.header, "missing movie header")?,
            trex: metadata.trex,
            tracks: std::mem::replace(&mut data.tracks, BudgetVec::new(&data.pool)),
            media: std::mem::replace(&mut data.media, BudgetVec::new(&data.pool)),
            media_cache: std::mem::replace(&mut data.media_cache, BudgetVec::new(&data.pool)),
            terminal_mdat: data.terminal_mdat,
            raw_roots: std::mem::replace(&mut data.roots, BudgetVec::new(&data.pool)),
            major_brand: data.brand,
            pool: data.pool.clone(),
        })
    }
}

impl OpenData {
    fn index_walk(&self) -> Result<Walk> {
        self.walk(required(self.moov.as_ref(), "MP4 missing moov")?)
    }

    fn walk(&self, moov: &BoxView) -> Result<Walk> {
        Walk::new(
            moov,
            &self.pool,
            self.limits,
            self.brand,
            matches!(self.mode, OpenMode::Recovery { .. }),
        )
    }

    fn accept_metadata(&mut self, raw: &BoxView) -> Result<BoxHeader> {
        if self.roots.len() >= self.limits.roots {
            return Err(Error::Policy("root boxes"));
        }
        let brand = match &raw.header().kind {
            b"moov" if self.moov.is_some() => {
                return Err(Error::Invalid("duplicate structural movie box"));
            }
            b"moof" => {
                if self.moofs.len() >= self.limits.fragments {
                    return Err(Error::Policy("movie fragments"));
                }
                reserve_index_entry(&mut self.moofs)?;
                None
            }
            b"ftyp" => Some(
                raw.payload()
                    .get(..4)
                    .ok_or(Error::Truncated)?
                    .try_into()
                    .map_err(|_| Error::Truncated)?,
            ),
            _ => None,
        };
        reserve_index_entry(&mut self.roots)?;
        // Both destination capacities are present before changing source facts.
        match &raw.header().kind {
            b"moov" => self.moov = Some(raw.clone()),
            b"moof" => push(&mut self.moofs, raw.clone())?,
            b"ftyp" => self.brand = self.brand.or(brand),
            _ => {}
        }
        // Taking the pending box before reserving adds up to 0.141% seek instructions.
        push(&mut self.roots, raw.clone())?;
        Ok(*raw.header())
    }

    fn pass_media(
        &mut self,
        reader: &mut BoxReader,
        header: BoxHeader,
        input: &mut InputCursor,
    ) -> Result<PendingRoot> {
        if header.size.is_none() {
            return Err(Error::Unsupported(
                "open MDAT startup needs front movie before media",
            ));
        }
        let end = if matches!(self.mode, OpenMode::Recovery { .. })
            && input.capabilities().random_access
            && self.moov.is_some()
        {
            header
                .end()?
                .zip(input.capabilities().length)
                .and_then(|(declared, physical)| (declared > physical).then_some(physical))
        } else {
            None
        };
        let range = header.payload_range()?;
        let length = range.end - range.start;
        let retain = !input.capabilities().random_access
            && (1..=self.remaining_cache_bytes as u64).contains(&length);
        let pending = if retain {
            let media = PendingMedia::new(range.start, length as usize, &self.pool)?;
            self.media_cache.try_reserve_exact(1)?;
            PendingRoot::Media(media)
        } else {
            PendingRoot::Next
        };
        push(&mut self.media, range)?;
        if !retain {
            if let Some(end) = end {
                // Obtain a matching End for the physical end of the declared entity.
                input.request_range(end)?;
                *reader = box_reader(input, self.limits.metadata_bytes, true)?;
            } else {
                reader.skip(input)?;
            }
        }
        Ok(pending)
    }
}

impl MoofWalk {
    /// The track about to receive an index.
    pub(crate) fn publishing_track(&self) -> Option<usize> {
        match &self.traf {
            TrafStage::Build { track, builder } if builder.is_ready() => Some(*track),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use triergon_core::{InputWindow, SourceCapabilities, SourceId};

    #[test]
    fn opening_indexes_grow_geometrically_after_the_compact_prefix() -> Result<()> {
        let fixture = include_bytes!("../tests/fixtures/f-trex-defaults.mp4");
        let (front, pair) = (&fixture[..607], &fixture[607..763]);
        let mut file = front.to_vec();
        for _ in 0..20 {
            file.extend_from_slice(pair);
        }
        let pool = Budget::new(1 << 20)?;
        let (mut opener, input) = open(&file, &pool, SourceId(1))?;
        let movie = opener.finish(&input)?;
        assert_eq!(movie.raw_roots.len(), 22);
        assert_eq!(movie.raw_roots.capacity(), 32);
        let fragments = &movie.tracks.as_slice()[0].fragments;
        assert_eq!(fragments.len(), 20);
        assert_eq!(fragments.capacity(), 32);
        Ok(())
    }

    fn open(file: &[u8], pool: &Budget, source: SourceId) -> Result<(MovieOpen, InputCursor)> {
        open_within(file, pool, source, OpenLimits::default())
    }

    fn open_within(
        file: &[u8],
        pool: &Budget,
        source: SourceId,
        limits: OpenLimits,
    ) -> Result<(MovieOpen, InputCursor)> {
        let caps = SourceCapabilities {
            length: Some(file.len() as u64),
            random_access: true,
        };
        let mut input = InputCursor::new(pool, source, caps, 4096)?;
        let mut opener = MovieOpen::new(&input, limits)?;
        let cancel = AtomicBool::new(false);
        loop {
            match opener.advance(&mut input, &mut WorkBudget::new(256), &cancel)? {
                OpenStep::NeedInput(request) => {
                    let start = usize::try_from(request.offset).map_err(|_| Error::Overflow)?;
                    let rest = &file[start..];
                    if rest.is_empty() {
                        input.finish(request.source, request.token)?;
                    } else {
                        let payload =
                            Bytes::copy_from_slice(pool, &rest[..rest.len().min(request.maximum)])?;
                        input.provide_owned(InputWindow::new(
                            request.source,
                            request.token,
                            request.offset,
                            payload,
                        )?)?;
                    }
                }
                OpenStep::Yield | OpenStep::Root(_) => {}
                OpenStep::Ready => return Ok((opener, input)),
            }
        }
    }

    #[test]
    fn a_movie_is_taken_only_with_the_cursor_of_its_own_source() -> Result<()> {
        let file = include_bytes!("../tests/fixtures/f-trex-defaults.mp4");
        let pool = Budget::new(1 << 20)?;
        let (mut opener, input) = open(file, &pool, SourceId(1))?;
        let caps = input.capabilities();
        let other = InputCursor::new(&pool, SourceId(2), caps, 4096)?;
        assert_eq!(opener.finish(&other).unwrap_err(), Error::SourceMismatch);
        let foreign = InputCursor::new(&Budget::new(1 << 16)?, SourceId(1), caps, 4096)?;
        assert_eq!(opener.finish(&foreign).unwrap_err(), Error::ForeignPool);
        let movie = opener.finish(&input)?;
        assert_eq!(movie.source(), SourceId(1));
        assert_eq!(
            opener.finish(&input).unwrap_err(),
            Error::Invalid("movie already taken")
        );
        Ok(())
    }

    #[test]
    fn a_count_past_an_open_limit_is_a_policy_error() -> Result<()> {
        let file = include_bytes!("../tests/fixtures/f-trex-defaults.mp4");
        let pool = Budget::new(1 << 20)?;
        let refused = |limits| open_within(file, &pool, SourceId(1), limits).unwrap_err();
        let limits = OpenLimits::default();
        assert_eq!(
            refused(OpenLimits { roots: 1, ..limits }),
            Error::Policy("root boxes")
        );
        assert_eq!(
            refused(OpenLimits { depth: 1, ..limits }),
            Error::Policy("movie box depth")
        );
        assert_eq!(
            refused(OpenLimits {
                fragments: 0,
                ..limits
            }),
            Error::Policy("movie fragments")
        );
        Ok(())
    }

    #[test]
    fn a_second_trex_for_one_track_is_refused() -> Result<()> {
        let fixture = include_bytes!("../tests/fixtures/f-trex-defaults.mp4");
        let at = fixture
            .windows(4)
            .position(|kind| kind == b"trex")
            .ok_or(Error::Invalid("fixture without trex"))?
            - 4;
        let size = u32::from_be_bytes([
            fixture[at],
            fixture[at + 1],
            fixture[at + 2],
            fixture[at + 3],
        ]);
        let trex = &fixture[at..at + size as usize];
        let mut file = fixture[..at].to_vec();
        file.extend_from_slice(trex);
        file.extend_from_slice(&fixture[at..]);
        // The copy lengthens `mvex` and `moov`, the two boxes that hold it.
        for parent in [&b"mvex"[..], b"moov"] {
            let header = file
                .windows(4)
                .position(|kind| kind == parent)
                .ok_or(Error::Invalid("fixture without parent"))?
                - 4;
            let grown = u32::from_be_bytes([
                file[header],
                file[header + 1],
                file[header + 2],
                file[header + 3],
            ]) + size;
            file[header..header + 4].copy_from_slice(&grown.to_be_bytes());
        }
        let pool = Budget::new(1 << 20)?;
        assert_eq!(
            open(&file, &pool, SourceId(1)).unwrap_err(),
            Error::Invalid("duplicate trex for one track")
        );
        Ok(())
    }
}
