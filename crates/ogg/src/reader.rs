//! The resumable Ogg reader.
use crate::compat::clock::{Policy, ReferenceClock, ReferenceLink};
use crate::mapping::{Configuration, Headers, Mapping, Previous};
use crate::packets::{Assembler, Completed, Continuity};
use crate::page::{CAPTURE_SCAN_LIMIT, MAX_PAGE, Page, PageHeader, PageReader, SEEK_PROBE_LIMIT};
use crate::queue::Queue;
use crate::seek::{Bisection, Landing, Offer, Output};
use crate::timing::{Clock, PageClock, Slot};
use crate::track::{HeaderState, Packet, Track};
use std::sync::atomic::{AtomicBool, Ordering};
use triergon_core::container::{
    ContainerReader, Event, ReaderStep, SeekMethod, SeekRequest, TrackId, TrackInfo,
};
use triergon_core::{
    Backpressure, Budget, BudgetVec, Bytes, Error, InputCursor, InputRequest, InputToken,
    InputWindow, Result, Rounding, SourceCapabilities, SourceFailure, SourceId, SourceLocation,
    Step, Time, WorkBudget,
};

/// Events a page adds besides its packets, at most: a resync, a lost page, a link, a
/// track, a seek receipt and the packet held for it. The end of the input adds fewer.
const PAGE_EVENTS: usize = 6;

/// Bounds of one [`Reader`], on top of the caller's memory [`Budget`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// The pool [`BlockingReader`](crate::BlockingReader) creates.
    pub live_storage_bytes: usize,
    /// Largest packet. Ogg allows any size; 16 MiB holds any audio packet and a
    /// comment header with cover art.
    pub packet_bytes: usize,
    /// Largest configuration of one track, its comment header included. Also the
    /// queued packet payload threshold at which blocking open returns.
    pub opening_bytes: usize,
    /// Logical streams in one link.
    pub streams: usize,
    /// Tracks across every link of a chained source.
    pub tracks: usize,
    /// Bytes skipped in a row looking for a page: garbage and pages with a bad CRC.
    pub sync_scan_bytes: u64,
    /// Bytes one seek probe reads looking for a page of the track.
    pub seek_probe_bytes: u64,
    /// Bytes read at the end of a random-access source of known length for the last
    /// granule positions ([`Track::end`]); 0 skips the scan.
    pub end_scan_bytes: u64,
}

impl Default for Limits {
    fn default() -> Limits {
        Limits {
            live_storage_bytes: 64 << 20,
            packet_bytes: 16 << 20,
            opening_bytes: 16 << 20,
            streams: 64,
            tracks: 1024,
            sync_scan_bytes: 2 * MAX_PAGE as u64,
            seek_probe_bytes: 4 * MAX_PAGE as u64,
            end_scan_bytes: 2 * MAX_PAGE as u64,
        }
    }
}

/// Reader events other than packets and seeks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReaderEvent {
    /// The track at this index has read its headers (or its mapping has none) and is
    /// configured; its packets follow.
    Track(usize),
    /// A chained link starts; its tracks follow.
    Link {
        /// The link's position in the chain; the first link is 0 and is not announced.
        index: u32,
        /// Source offset of the link's first page.
        offset: u64,
    },
    /// Bytes skipped before a page: garbage, pages with a bad CRC, or a partial page at
    /// the end of the input.
    Resync {
        /// Source offset of the first skipped byte.
        offset: u64,
        /// Bytes skipped; the next page, if any, starts at `offset + bytes`.
        bytes: u64,
    },
    /// Pages of a track were lost; the packet they carried is dropped.
    Lost {
        /// The index of the track.
        track: usize,
        /// Source offset of the first page after the loss.
        page: u64,
    },
}

/// The state of one logical stream of the current link.
#[derive(Debug)]
#[cfg_attr(target_pointer_width = "64", repr(C))]
struct Stream {
    track: Option<usize>,
    clock: Clock,
    reference: Option<ReferenceClock>,
    assembler: Assembler,
    previous: Previous,
    serial: u32,
}

impl Stream {
    fn new(pool: &Budget, serial: u32, limits: &Limits) -> Stream {
        Stream {
            serial,
            track: None,
            assembler: Assembler::new(pool, limits.packet_bytes),
            previous: Previous::Start,
            clock: Clock::at(None),
            reference: None,
        }
    }

    /// Whether the stream's headers are read, or ended in an invalid one.
    fn headers_read(&self, tracks: &[Track]) -> bool {
        self.track.is_some_and(|index| {
            matches!(
                tracks[index].headers.expected(),
                Headers::Done | Headers::Invalid
            )
        })
    }
}

/// Where a link of a chained source starts, and where its headers end.
#[derive(Clone, Copy, Debug)]
struct Link {
    start: u64,
    data: Option<u64>,
}

#[derive(Debug)]
enum Phase {
    Pages,
    Bisect(Bisection),
    /// Reading the last pages; then delivery resumes at the offset.
    EndScan {
        resume: u64,
        chained: bool,
        contiguous: bool,
    },
    Ended(SourceLocation),
}

/// A media packet of the page being processed.
#[derive(Debug)]
struct Media {
    payload: Bytes,
    slot: Slot,
    last_on_page: bool,
}

impl AsMut<Slot> for Media {
    fn as_mut(&mut self) -> &mut Slot {
        &mut self.slot
    }
}

/// The page being processed; kept until every packet is handled, so a step that
/// fails for want of memory resumes it.
#[derive(Debug)]
#[cfg_attr(target_pointer_width = "64", repr(C))]
struct Current {
    stage: Stage,
    page: Page,
}

#[derive(Debug)]
#[repr(u8)]
enum Stage {
    Unresolved,
    Resolved {
        stream: usize,
    },
    /// The page's packets are in `Reader::completed`. `next` is the first unhandled one.
    Assembled {
        stream: usize,
        next: usize,
    },
}

/// A resumable Ogg reader. Errors other than backpressure are sticky until
/// [`ContainerReader::reset`].
///
/// Tracks appear as their logical streams begin and are announced with
/// [`ReaderEvent::Track`] once configured; header packets are never delivered. A
/// chained source (a new group of logical streams after the previous ones) adds the
/// next link's tracks after [`ReaderEvent::Link`], timed to follow the previous link.
#[derive(Debug)]
pub struct Reader {
    input: InputCursor,
    pages: PageReader,
    limits: Limits,
    tracks: BudgetVec<Track>,
    streams: BudgetVec<Stream>,
    links: BudgetVec<Link>,
    link: usize,
    /// A media packet has been read in the current link: a new logical stream starts
    /// the next link.
    link_media: bool,
    /// Where the previous link ended, which the current link's tracks start from.
    link_start: Option<Time>,
    current: Option<Current>,
    /// Packets the current page completed (at most 255).
    completed: Vec<Completed>,
    /// Media packets of the current page (at most 255).
    media: Vec<Media>,
    /// Events to deliver. Room for what a page adds is charged before it is handled.
    pending: Queue<Output>,
    phase: Phase,
    landing: Option<Landing>,
    end_scanned: bool,
    reference_clock: Option<Policy>,
    failed: Option<Error>,
}

impl Reader {
    /// A reader for one source, requesting windows of at most `window` bytes.
    pub fn new(
        pool: &Budget,
        source: SourceId,
        capabilities: SourceCapabilities,
        limits: Limits,
        window: usize,
    ) -> Result<Reader> {
        Self::with_clock(pool, source, capabilities, limits, window, None)
    }

    pub(crate) fn with_clock(
        pool: &Budget,
        source: SourceId,
        capabilities: SourceCapabilities,
        limits: Limits,
        window: usize,
        reference_clock: Option<Policy>,
    ) -> Result<Reader> {
        let input = InputCursor::new(pool, source, capabilities, window)?;
        Ok(Reader {
            pages: PageReader::new(&input, limits.sync_scan_bytes),
            input,
            limits,
            tracks: BudgetVec::new(pool),
            streams: BudgetVec::new(pool),
            links: BudgetVec::new(pool),
            link: 0,
            link_media: false,
            link_start: None,
            current: None,
            // Fixed by the 255 lacing values of a page, allocated once.
            completed: Vec::with_capacity(255),
            media: Vec::with_capacity(255),
            pending: Queue::new(pool),
            phase: Phase::Pages,
            landing: None,
            end_scanned: false,
            reference_clock,
            failed: None,
        })
    }

    /// Every track seen so far, in the order their logical streams began.
    pub fn tracks(&self) -> &[Track] {
        &self.tracks
    }

    /// The request for the input the reader needs next.
    pub fn request(&self) -> InputRequest {
        let request = self.input.request();
        if let Phase::Bisect(bisection) = &self.phase
            && let Some(probe) = bisection.probe()
        {
            return probe.limit(request);
        }
        request
    }

    /// Whether every logical stream of the current link has read its headers.
    pub(crate) fn headers_read(&self) -> bool {
        !self.streams.is_empty() && self.streams.iter().all(|s| s.headers_read(&self.tracks))
    }

    fn advance(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Step<Output, Backpressure>> {
        loop {
            if let Some(output) = self.pending.pop() {
                return Ok(Step::Ready(output));
            }
            if cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            if let Some(current) = self.current.take() {
                self.process(current)?;
                continue;
            }
            self.pending.reserve(PAGE_EVENTS)?;
            let step = match &mut self.phase {
                Phase::Ended(location) => return Ok(Step::End(*location)),
                Phase::Pages => self.pages.next(&mut self.input, work, cancel)?,
                Phase::Bisect(bisection) => {
                    let Some(probe) = bisection.probe() else {
                        if let Some(next) = bisection.next_probe() {
                            self.input.request_range(next.start)?;
                            self.pages.clear();
                        } else {
                            let offset = bisection.resume();
                            if let Some(landing) = self.landing.as_mut() {
                                landing.scanned = landing.scanned.saturating_add(bisection.scanned);
                                landing.replays_from_start &= self
                                    .links
                                    .get(self.link)
                                    .is_some_and(|link| link.start == offset);
                            }
                            self.resume(offset)?;
                        }
                        continue;
                    };
                    match self.pages.probe(&mut self.input, work, cancel, probe.end) {
                        Ok(Step::Ready(page)) => {
                            let serial = page.header.serial;
                            let known = self.streams.iter().any(|s| s.serial == serial)
                                || self.tracks.iter().any(|track| {
                                    track.link as usize == self.link && track.serial == serial
                                });
                            bisection.page(probe, &page, known, self.input.position());
                            continue;
                        }
                        Ok(Step::End(_)) | Err(CAPTURE_SCAN_LIMIT | SEEK_PROBE_LIMIT) => {
                            bisection.exhausted(probe, self.input.position());
                            continue;
                        }
                        Ok(Step::NeedInput(request)) => Step::NeedInput(probe.limit(request)),
                        step => step?,
                    }
                }
                Phase::EndScan {
                    resume,
                    chained,
                    contiguous,
                } => {
                    match self.pages.next(&mut self.input, work, cancel) {
                        Ok(Step::Ready(page)) => {
                            Self::end_scan_page(
                                page.header,
                                chained,
                                *contiguous,
                                &self.streams,
                                self.tracks.as_mut_slice(),
                            );
                            continue;
                        }
                        Ok(Step::End(_)) | Err(CAPTURE_SCAN_LIMIT) => {
                            // A scan after a jump may have begun in a later link.
                            if *chained && !*contiguous {
                                for track in self.tracks.iter_mut() {
                                    track.end = None;
                                }
                            }
                            self.input.request_range(*resume)?;
                            self.pages.clear();
                            self.phase = Phase::Pages;
                            continue;
                        }
                        step => step?,
                    }
                }
            };
            match step {
                Step::Ready(page) => {
                    self.current = Some(Current {
                        page,
                        stage: Stage::Unresolved,
                    });
                }
                Step::NeedInput(request) => return Ok(Step::NeedInput(request)),
                Step::Yield => return Ok(Step::Yield),
                Step::Backpressure(never) => match never {},
                Step::End(location) => {
                    let skipped = self.pages.take_skipped();
                    if skipped > 0 {
                        self.pending.push(Event::Other(ReaderEvent::Resync {
                            offset: location.offset - skipped,
                            bytes: skipped,
                        }))?;
                    }
                    if let Some(landing) = self.landing.take() {
                        landing.finish(&mut self.pending)?;
                    }
                    self.phase = Phase::Ended(location);
                }
            }
        }
    }

    /// Handle the current page. A failure keeps it, so a step after backpressure
    /// resumes where it stopped.
    fn process(&mut self, mut current: Current) -> Result<()> {
        let page = &current.page;
        let events = page.header.completed_packets(&page.bytes) + PAGE_EVENTS;
        let result = self
            .pending
            .reserve(events)
            .and_then(|()| self.process_page(&mut current));
        if result.is_err() {
            self.current = Some(current);
        }
        result
    }

    fn process_page(&mut self, current: &mut Current) -> Result<()> {
        let header = current.page.header;
        let offset = current.page.offset;
        loop {
            match &mut current.stage {
                Stage::Unresolved => {
                    let Some(stream) = self.stream_for(&header, offset)? else {
                        return self.resync_event(&mut current.page);
                    };
                    current.stage = Stage::Resolved { stream };
                }
                Stage::Resolved { stream } => {
                    let s = &mut self.streams[*stream];
                    let continuity =
                        s.assembler
                            .push(&header, &current.page.bytes, &mut self.completed)?;
                    current.stage = Stage::Assembled {
                        stream: *stream,
                        next: 0,
                    };
                    if continuity == Continuity::Lost {
                        s.previous = Previous::Unknown;
                        s.clock = Clock::at(None);
                    }
                    let track = s.track;
                    self.resync_event(&mut current.page)?;
                    if let (Continuity::Lost, Some(track)) = (continuity, track) {
                        self.pending.push(Event::Other(ReaderEvent::Lost {
                            track,
                            page: offset,
                        }))?;
                    }
                }
                Stage::Assembled { stream, next } => {
                    while *next < self.completed.len() {
                        self.packet(*stream, *next)?;
                        *next += 1;
                    }
                    return self.finish_page(*stream, &current.page);
                }
            }
        }
    }

    /// Report the bytes skipped before a page, once.
    fn resync_event(&mut self, page: &mut Page) -> Result<()> {
        let bytes = std::mem::take(&mut page.skipped);
        if bytes == 0 {
            return Ok(());
        }
        self.pending.push(Event::Other(ReaderEvent::Resync {
            offset: page.offset - bytes,
            bytes,
        }))
    }

    /// The stream a page belongs to; a new one for a beginning-of-stream page, which
    /// after media starts the next link. `None` ignores the page.
    fn stream_for(&mut self, header: &PageHeader, offset: u64) -> Result<Option<usize>> {
        let found = self.streams.iter().position(|s| s.serial == header.serial);
        // A stream that begins again after media is a chained link reusing the serial.
        let restarted = header.begin_of_stream() && self.link_media;
        match found {
            Some(index) if !restarted => return Ok(Some(index)),
            None if !header.begin_of_stream() => return Ok(None),
            _ => {}
        }
        if self.link_media {
            self.next_link();
        }
        if self.streams.len() >= self.limits.streams {
            return Err(Error::Policy("Ogg logical streams in one link"));
        }
        if self.links.len() <= self.link {
            self.links
                .try_push(Link {
                    start: offset,
                    data: None,
                })
                .map_err(|e| e.error)?;
            if self.link > 0 {
                self.pending.push(Event::Other(ReaderEvent::Link {
                    index: u32::try_from(self.link).map_err(|_| Error::Overflow)?,
                    offset,
                }))?;
            }
        }
        let stream = Stream::new(self.input.budget(), header.serial, &self.limits);
        self.streams.try_push(stream).map_err(|e| e.error)?;
        Ok(Some(self.streams.len() - 1))
    }

    /// End the current link: its streams stop, and the next link's tracks start where
    /// its packets ended.
    fn next_link(&mut self) {
        let mut end: Option<Time> = None;
        for stream in self.streams.iter() {
            let Some(index) = stream.track else { continue };
            let track = &mut self.tracks[index];
            if let (Some(link), Some(clock)) = (&mut track.reference, &stream.reference) {
                link.end = clock.end();
            }
            let ticks = stream
                .clock
                .end()
                .and_then(|ticks| ticks.checked_add(track.offset));
            if let Some(time) =
                ticks.and_then(|t| Time::from_ticks(i128::from(t), track.time_base).ok())
                && track.timeline().timed()
            {
                end = Some(end.map_or(time, |end| end.max(time)));
            }
        }
        self.link_start = end.or(self.link_start);
        self.streams.clear();
        self.link += 1;
        self.link_media = false;
    }

    /// Handle one completed packet of the current page.
    fn packet(&mut self, stream: usize, index: usize) -> Result<()> {
        let completed = &self.completed[index];
        let payload = completed.payload.clone();
        let last_on_page = completed.last_on_page;
        let Some(track) = self.streams[stream].track else {
            return self.attach(stream, &payload);
        };
        let view = &mut self.tracks[track];
        let headers = view.headers.expected();
        if headers != Headers::Done {
            if headers == Headers::Invalid {
                return Ok(());
            }
            match headers.classify(&payload) {
                // The headers ended before this media packet (FLAC without a count).
                Ok(None) => {
                    view.headers.expect(Headers::Done);
                    self.configured(stream, track)?;
                }
                Ok(Some(next)) => {
                    if let HeaderState::Opening { error, .. } = &mut view.headers
                        && error.is_none()
                    {
                        match view.config.header(headers, &payload) {
                            Ok(()) => {}
                            Err(error @ Error::Backpressure { .. }) => return Err(error),
                            Err(failed) => *error = Some(failed),
                        }
                    }
                    view.headers.expect(next);
                    if next == Headers::Done {
                        self.configured(stream, track)?;
                    }
                    return Ok(());
                }
                // Not the header the mapping requires here: the stream is invalid (RFC
                // 7845 section 5, Vorbis I section 4.2.1, Theora I section 6.1). The
                // track keeps its identification and the error; no packet follows.
                Err(failed) => {
                    if let HeaderState::Opening { error, .. } = &mut view.headers {
                        *error = Some(failed);
                    }
                    view.headers.expect(Headers::Invalid);
                    return Ok(());
                }
            }
        }
        let s = &mut self.streams[stream];
        let durations = self.tracks[track].timeline().durations(
            &payload,
            &mut s.previous,
            s.reference.is_some(),
        );
        self.link_media = true;
        self.media.push(Media {
            payload,
            slot: Slot {
                durations,
                ..Slot::default()
            },
            last_on_page,
        });
        Ok(())
    }

    /// The first packet of a stream: identify it and find or make its track.
    fn attach(&mut self, stream: usize, first: &Bytes) -> Result<()> {
        let serial = self.streams[stream].serial;
        let link = u32::try_from(self.link).map_err(|_| Error::Overflow)?;
        let (mapping, tag) = Mapping::identify(first);
        let found = self
            .tracks
            .iter()
            .position(|track| track.link == link && track.serial == serial);
        let index = match found {
            Some(index) => index,
            None => self.new_track(serial, link, mapping, tag, first)?,
        };
        let track = &self.tracks[index];
        let reference = track.reference.as_ref().map(|_| {
            let chain_end = link
                .checked_sub(1)
                .and_then(|previous| {
                    self.tracks
                        .iter()
                        .find(|t| t.link == previous && t.position == track.position)
                })
                .and_then(|previous| previous.reference.as_ref()?.end);
            ReferenceClock::new(chain_end)
        });
        let headers = if track.header_error().is_some() {
            Headers::Done
        } else {
            Headers::after_first(mapping, first)
        };
        let s = &mut self.streams[stream];
        s.track = Some(index);
        self.tracks[index].headers.expect(headers);
        s.reference = reference;
        if headers == Headers::Done {
            self.configured(stream, index)?;
        }
        Ok(())
    }

    /// A track for a logical stream seen for the first time.
    fn new_track(
        &mut self,
        serial: u32,
        link: u32,
        mapping: Mapping,
        tag: &[u8],
        first: &[u8],
    ) -> Result<usize> {
        if self.tracks.len() >= self.limits.tracks {
            return Err(Error::Policy("Ogg tracks"));
        }
        let pool = self.input.budget();
        let (config, error) =
            match Configuration::first(pool, mapping, first, self.limits.opening_bytes) {
                Ok(config) => (config, None),
                Err(error @ Error::Backpressure { .. }) => return Err(error),
                Err(error) => (Configuration::opaque(pool, 0), Some(error)),
            };
        let position = self
            .tracks
            .iter()
            .filter(|track| track.link == link)
            .count();
        let mut track = Track::new(
            serial,
            link,
            u32::try_from(position).map_err(|_| Error::Overflow)?,
            mapping,
            tag,
            config,
            error,
        );
        track.reference = self.reference_clock.map(|_| ReferenceLink::default());
        self.tracks.try_push(track).map_err(|e| e.error)?;
        Ok(self.tracks.len() - 1)
    }

    /// A stream's headers are read: start its clock and announce a new configuration.
    fn configured(&mut self, stream: usize, index: usize) -> Result<()> {
        let track = &mut self.tracks[index];
        let start = track.timeline().timed().then(|| track.timeline().ticks(0));
        let s = &mut self.streams[stream];
        s.previous = Previous::Start;
        s.clock = Clock::at(start);
        let HeaderState::Opening { error, .. } = track.headers else {
            return Ok(());
        };
        track.headers = HeaderState::Ready {
            next: Headers::Done,
            error,
        };
        track.time_base = track.config.time_base();
        if let Some(start) = self.link_start
            && track.timeline().timed()
        {
            track.offset = start
                .to_i64_ticks(track.time_base, Rounding::NearestAway)
                .unwrap_or(0);
        }
        // A seek that has not landed by the end of its link continues in this one.
        let track = &self.tracks[index];
        if let Some(landing) = self.landing.as_mut()
            && track.timeline().timed()
            && let Some(previous) = self.tracks.get(landing.track)
            && previous.link + 1 == track.link
            && previous.position == track.position
        {
            landing.retarget(index, track)?;
            landing.followed = true;
        }
        self.pending.push(Event::Other(ReaderEvent::Track(index)))
    }

    /// Time the page's media packets and deliver them.
    fn finish_page(&mut self, stream: usize, page: &Page) -> Result<()> {
        // The landing needs delivery to start again: earlier, or in a later link.
        let mut again = false;
        let delivered = !self.media.is_empty();
        let s = &mut self.streams[stream];
        if let Some(index) = s.track {
            let track = &self.tracks[index];
            let timeline = *track.timeline();
            let header = &page.header;
            let granule = header
                .granule_position()
                .filter(|_| timeline.timed())
                .map(|granule| timeline.ticks(granule));
            let eos = header.end_of_stream();
            let clock = PageClock {
                granule,
                end_of_stream: eos,
            };
            if self.media.is_empty() {
                s.clock.pass(clock);
                if let Some(clock) = &mut s.reference {
                    clock.header_page(granule);
                }
            } else {
                s.clock.page(&timeline, clock, &mut self.media);
                if let Some(clock) = &mut s.reference {
                    clock.page(
                        &timeline,
                        granule,
                        header.granule == 0,
                        eos,
                        &mut self.media,
                    );
                }
                let offset = track.offset;
                // Only Theora's random access depends on the packet.
                let keyed = timeline.keyframes();
                let uniform = timeline.random_access(&[]);
                let template = |media: Media| Packet {
                    track: track.id(),
                    index,
                    random_access: if keyed {
                        timeline.random_access(&media.payload)
                    } else {
                        uniform
                    },
                    payload: media.payload,
                    time_base: track.time_base,
                    // A time out of range is unknown.
                    pts: media.slot.pts.and_then(|pts| pts.checked_add(offset)),
                    duration: media.slot.durations.exact.map(i64::from),
                    trim: media.slot.trim,
                    granule: media.last_on_page.then_some(header.granule),
                    page: page.offset,
                    reference: media.slot.reference,
                };
                for media in self.media.drain(..) {
                    let packet = template(media);
                    match self.landing.as_mut() {
                        Some(landing) => match landing.offer(packet, &mut self.pending)? {
                            Offer::Skipped => {}
                            Offer::Landed => self.landing = None,
                            Offer::Rewind => {
                                again = true;
                                break;
                            }
                        },
                        None => self.pending.push(Event::Packet(packet))?,
                    }
                }
            }
        }
        self.media.clear();
        if let Some(index) = s.track {
            if let (Some(link), Some(clock)) = (&mut self.tracks[index].reference, &s.reference) {
                link.shift = clock.shift();
            }
            // A landing followed into this link searches it after its first media page.
            if delivered
                && let Some(landing) = self.landing.as_mut()
                && landing.followed
                && landing.track == index
            {
                landing.followed = false;
                again = true;
            }
        }
        if let Some(link) = self.links.get_mut(self.link)
            && link.data.is_none()
            && self.streams.iter().all(|s| s.headers_read(&self.tracks))
        {
            link.data = Some(page.offset + page.bytes.len() as u64);
        }
        // A link's streams have all begun once a page begins none (RFC 3533 section 4),
        // so the end scan waits for one and finds every stream's track.
        if !self.end_scanned
            && self.link == 0
            && !page.header.begin_of_stream()
            && self.links.first().is_some_and(|link| link.data.is_some())
        {
            self.start_end_scan()?;
        }
        if again && let Some(mut landing) = self.landing.take() {
            let searched = self.search(&mut landing);
            self.landing = Some(landing);
            searched?;
        }
        Ok(())
    }

    /// Read the last pages of a seekable source of known length once, when the first
    /// link's headers are read and no seek is landing.
    fn start_end_scan(&mut self) -> Result<()> {
        self.end_scanned = true;
        let capabilities = self.input.capabilities();
        if !capabilities.random_access || self.limits.end_scan_bytes == 0 || self.landing.is_some()
        {
            return Ok(());
        }
        let Some(length) = capabilities.length else {
            return Ok(());
        };
        let resume = self.pages.position(&self.input);
        let from = length
            .saturating_sub(self.limits.end_scan_bytes)
            .max(resume);
        if from >= length {
            return Ok(());
        }
        self.input.request_range(from)?;
        self.pages.clear();
        self.phase = Phase::EndScan {
            resume,
            chained: false,
            contiguous: from == resume,
        };
        Ok(())
    }

    fn end_scan_page(
        header: PageHeader,
        chained: &mut bool,
        contiguous: bool,
        streams: &[Stream],
        tracks: &mut [Track],
    ) {
        if header.begin_of_stream()
            && (contiguous || !streams.iter().any(|s| s.serial == header.serial))
        {
            *chained = true;
        }
        if !*chained
            && let Some(granule) = header.granule_position()
            && let Some(track) = tracks
                .iter_mut()
                .find(|track| track.link == 0 && track.serial == header.serial)
            && track.timeline().timed()
        {
            track.end = track.timeline().ticks(granule).checked_add(track.offset);
        }
    }

    /// Deliver from a page start of the current link: at the link start the headers are
    /// read again, elsewhere every stream continues mid-stream.
    fn resume(&mut self, offset: u64) -> Result<InputRequest> {
        let request = self.input.request_range(offset)?;
        self.pages.clear();
        self.streams.clear();
        self.current = None;
        self.link_media = false;
        let at_start = self
            .links
            .get(self.link)
            .is_none_or(|link| link.start == offset);
        if !at_start {
            let link = self.link;
            for index in 0..self.tracks.len() {
                let track = &mut self.tracks[index];
                if track.link as usize != link {
                    continue;
                }
                let mut stream = Stream::new(self.input.budget(), track.serial, &self.limits);
                stream.track = Some(index);
                track.headers.expect(if track.is_configured() {
                    Headers::Done
                } else {
                    Headers::Invalid
                });
                stream.previous = Previous::Unknown;
                stream.reference = track
                    .reference
                    .as_ref()
                    .map(|link| ReferenceClock::resumed(link.shift));
                self.streams.try_push(stream).map_err(|e| e.error)?;
            }
            self.link_media = true;
        }
        self.phase = Phase::Pages;
        Ok(request)
    }

    /// Start delivery toward `landing`: bisect the link of its track for its threshold
    /// on a random-access source of known length, or read the source again from its
    /// start.
    fn search(&mut self, landing: &mut Landing) -> Result<InputRequest> {
        let track = &self.tracks[landing.track];
        let capabilities = self.input.capabilities();
        let link = track.link as usize;
        let bounds = capabilities
            .length
            .filter(|_| capabilities.random_access)
            .zip(self.links.get(link).copied());
        let Some((length, start)) = bounds else {
            landing.replays_from_start = true;
            return self.restart();
        };
        landing.replays_from_start = link == 0;
        let end = self.links.get(link + 1).map_or(length, |next| next.start);
        let timeline = *track.timeline();
        // The bisection's goal only bounds the search, so it saturates.
        let goal = landing
            .threshold
            .saturating_sub(track.offset)
            .saturating_sub(timeline.longest_overlap());
        let mut bisection = Bisection::new(
            track.serial,
            timeline,
            goal,
            start.start,
            start.data.unwrap_or(end),
            end,
            self.limits.seek_probe_bytes,
        );
        self.link = link;
        self.link_start = None;
        if let Some(probe) = bisection.next_probe() {
            let request = probe.limit(self.input.request_range(probe.start)?);
            self.pages.clear();
            self.phase = Phase::Bisect(bisection);
            Ok(request)
        } else {
            let offset = bisection.resume();
            landing.replays_from_start &= offset == start.start;
            self.resume(offset)
        }
    }

    /// Forget every stream and read again from the source start.
    fn restart(&mut self) -> Result<InputRequest> {
        let request = self.input.reset(0)?;
        self.pages.clear();
        self.streams.clear();
        self.current = None;
        self.link = 0;
        self.link_media = false;
        self.link_start = None;
        self.phase = Phase::Pages;
        Ok(request)
    }

    pub(crate) fn seek_track_index(&self, track: TrackId) -> Result<usize> {
        if let Some(error) = self.failed {
            return Err(error);
        }
        let index = self
            .tracks
            .iter()
            .position(|t| t.id() == track)
            .ok_or(Error::Invalid("seek track is not in the source"))?;
        let track = &self.tracks[index];
        if !track.is_configured() || !track.timeline().timed() {
            return Err(Error::Unsupported("seek on a track without packet times"));
        }
        Ok(index)
    }
}

impl triergon_core::source::InputReceiver for Reader {
    fn provide(&mut self, window: &InputWindow) -> Result<()> {
        self.input.provide(window)
    }
    fn finish(&mut self, source: SourceId, token: InputToken) -> Result<()> {
        self.input.finish(source, token)
    }
    fn fail(&mut self, source: SourceId, token: InputToken, failure: SourceFailure) -> Result<()> {
        self.input.fail(source, token, failure)
    }
}

impl ContainerReader for Reader {
    type Packet = Packet;
    type Track = Track;
    /// Track configuration, chain links, resynchronisation and lost pages.
    type Other = ReaderEvent;

    /// Keeps nothing: tracks are found again from the source start.
    fn reset(&mut self) -> Result<InputRequest> {
        let request = self.restart()?;
        self.tracks.clear();
        self.links.clear();
        self.pending.clear();
        self.landing = None;
        self.end_scanned = false;
        self.failed = None;
        Ok(request)
    }
    fn step(&mut self, work: &mut WorkBudget, cancel: &AtomicBool) -> Result<ReaderStep<Self>> {
        if let Some(error) = self.failed {
            return Err(error);
        }
        self.advance(work, cancel).or_else(|error| {
            error
                .into_step()
                .inspect_err(|error| self.failed = Some(*error))
        })
    }
    /// Seek a configured, timed track. The target is on the physical stream's timeline:
    /// the seek lands on the packet whose output is needed first, in the chain link that
    /// holds the target, on the track at the requested track's position in that link
    /// (see the crate documentation's Seeking section). Packets of other tracks resume
    /// after the landing in source order. The receipt arrives before the first packet.
    fn request_seek(&mut self, request: SeekRequest) -> Result<InputRequest> {
        let requested = self.seek_track_index(request.track)?;
        // The track at the same position of the last known link starting by the target.
        let position = self.tracks[requested].position;
        let index = self
            .tracks
            .iter()
            .enumerate()
            .rev()
            .find(|(_, t)| {
                t.position == position
                    && t.is_configured()
                    && t.timeline().timed()
                    && Time::from_ticks(i128::from(t.offset), t.time_base)
                        .is_ok_and(|start| start <= request.target)
            })
            .map_or(requested, |(index, _)| index);
        let track = &self.tracks[index];
        let capabilities = self.input.capabilities();
        let method = if capabilities.random_access && capabilities.length.is_some() {
            SeekMethod::BoundedScan
        } else {
            SeekMethod::Restart
        };
        let mut landing = Landing::new(index, track, request.target, request.policy, method)?;
        self.pending
            .retain(|output| matches!(output, Event::Other(_)));
        self.current = None;
        self.media.clear();
        let next = self.search(&mut landing)?;
        self.landing = Some(landing);
        Ok(next)
    }
    fn track_count(&self) -> usize {
        self.tracks.len()
    }
    fn track(&self, index: usize) -> Option<&Track> {
        self.tracks.get(index)
    }
    fn capabilities(&self) -> SourceCapabilities {
        self.input.capabilities()
    }
}
