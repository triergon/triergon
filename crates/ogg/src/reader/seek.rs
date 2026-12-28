//! Seeking: a bisection over pages by granule position, and the landing on the packet
//! delivery restarts from.
//!
//! A seek to `target` on a track lands on the packet whose output is needed first:
//!
//! - with [`SeekPolicy::PreviousRandomAccess`], the packet containing the target, or for
//!   Vorbis the packet before it, whose block the target packet overlaps, or for Theora
//!   the keyframe the target frame is decoded from;
//! - with [`SeekPolicy::PlaybackPreroll`], the same for `target` less the mapping's
//!   preroll (Opus 80 ms, RFC 7845 section 4.6), with output discarded up to the target.
//!
//! The target is on the physical stream's timeline. In a chained source the seek lands
//! in the link that holds it, on the track at the requested track's position among its
//! link's tracks: a known link that starts at or before the target, or, past the last
//! known link, the links that follow it as reading reaches them.
//!
//! On a random-access source of known length the reader bisects the link for the last
//! page of the track whose granule position is early enough, probing a bounded number
//! of bytes at each step, and reads forward from it; a Theora target that is not a
//! keyframe bisects again for the keyframe its page's granule positions name (Theora I
//! appendix A.2.3). Otherwise it reads the source again from its start.
//!
//! Until reading has reached the next link, a probe may find a page of a later link that
//! reuses the serial number. Such a link shows by a first page, by the granule position 0
//! of its header pages, or by a page sequence number or granule position that falls. The
//! search therefore reads the first pages of media one after the other, and then steps no
//! further past the last page it found than that page lies past the start of the media. A
//! page of a later link is then nearer to the start of its link than the page before it is
//! to the start of its own, and one of the two falls unless the later link packs both more
//! pages and more time into the same bytes.
use super::{Link, Phase, Reader, Stream};
use crate::compat::clock::ReferenceClock;
use crate::headers::Headers;
use crate::mapping::{Previous, Timeline};
use crate::page::{MAX_PAGE, Page};
use crate::queue::Queue;
use crate::track::{Packet, Track};
use triergon_core::container::{
    Event, RandomAccess, SeekMethod, SeekPolicy, SeekReceipt, SeekRequest, TrackId, TrackInfo,
};
use triergon_core::{Error, InputRequest, Result, Rounding, Time, TimeBase};

/// Search spans at most this long are read forward instead of probed.
const LINEAR: u64 = MAX_PAGE as u64;

/// A bisection over one link's pages for the last page of a serial whose packets end
/// at or before a tick.
#[derive(Debug)]
pub(super) struct Bisection {
    serial: u32,
    timeline: Timeline,
    /// In link-local ticks of the track time base.
    goal: i64,
    /// Delivery resumes here when no page is early enough.
    start: u64,
    /// Probes start at or after this offset: the pages before it hold headers, or none of
    /// them is the stream's.
    data: u64,
    /// The last page found whose granule position is at most the goal.
    lo: Option<Found>,
    /// No page at or after this offset is early enough.
    hi: u64,
    step: Step,
    probe: Option<ProbeWindow>,
    probe_limit: u64,
    pub(super) scanned: u64,
}

/// How the next probe is chosen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    /// The link may end before the span does: read its first [`LINEAR`] bytes of media.
    Walk,
    /// They hold no other link: go as far past the last page found as it lies past the
    /// start of the media.
    Reach,
    /// Halve the span.
    Halve,
}

/// A page of the sought stream.
#[derive(Clone, Copy, Debug)]
struct Found {
    offset: u64,
    sequence: u32,
    ticks: i64,
}

/// The source range that one probe may read.
#[derive(Clone, Copy, Debug)]
pub(super) struct ProbeWindow {
    pub(super) start: u64,
    pub(super) end: u64,
}

impl ProbeWindow {
    pub(super) fn limit(self, mut request: InputRequest) -> InputRequest {
        let remaining = self.end.saturating_sub(request.offset);
        request.maximum = request
            .maximum
            .min(usize::try_from(remaining).unwrap_or(usize::MAX));
        request
    }
}

impl Bisection {
    /// A bisection of `link`, which ends at `next` when that is known and otherwise by
    /// the source's `length`.
    pub(super) fn new(
        serial: u32,
        timeline: Timeline,
        goal: i64,
        link: Link,
        next: Option<u64>,
        length: u64,
        probe_limit: u64,
    ) -> Bisection {
        let hi = next.unwrap_or(length);
        Bisection {
            serial,
            timeline,
            goal,
            start: link.start,
            data: link.data.unwrap_or(hi),
            lo: None,
            hi,
            step: if next.is_none() && probe_limit >= LINEAR {
                Step::Walk
            } else {
                Step::Halve
            },
            probe: None,
            probe_limit,
            scanned: 0,
        }
    }

    /// The offset probes start from and the bytes from there to `hi`.
    fn span(&self) -> (u64, u64) {
        let floor = self.lo.map_or(self.data, |lo| lo.offset.max(self.data));
        (floor, self.hi.saturating_sub(floor))
    }

    /// The next offset to probe, or `None` when delivery should resume at
    /// [`Bisection::resume`].
    pub(super) fn next_probe(&mut self) -> Option<ProbeWindow> {
        let (floor, span) = self.span();
        if self.probe_limit == 0 || span <= LINEAR {
            return None;
        }
        let start = floor
            + match self.step {
                Step::Walk => 0,
                Step::Reach => (floor - self.data).max(LINEAR).min(span / 2),
                Step::Halve => span / 2,
            };
        let probe = ProbeWindow {
            start,
            end: start.saturating_add(self.probe_limit),
        };
        self.probe = Some(probe);
        Some(probe)
    }

    pub(super) fn resume(&self) -> u64 {
        self.lo.map_or(self.start, |lo| lo.offset)
    }

    /// Whether a probe is being read.
    pub(super) fn probe(&self) -> Option<ProbeWindow> {
        self.probe
    }

    /// A page read while probing, which starts after the link's headers.
    pub(super) fn page(&mut self, probe: ProbeWindow, page: &Page, position: u64) {
        let header = &page.header;
        let walk = self.step == Step::Walk;
        let granule = header.granule_position();
        // Every first page of a link comes before its other pages (RFC 3533 section 4).
        if page.offset >= self.hi || header.begin_of_stream() {
            self.hi = probe.start;
        } else if walk && page.offset - probe.start >= LINEAR {
            self.step = Step::Reach;
        } else if header.serial != self.serial {
            return;
        } else if !walk
            && (granule == Some(0) || self.lo.is_some_and(|lo| header.sequence <= lo.sequence))
        {
            // A later link. A page of this one that states granule position 0 is no
            // better a start than the link's own.
            self.hi = probe.start;
        } else if let Some(ticks) = granule.filter(|&g| g != 0).map(|g| self.timeline.ticks(g)) {
            if ticks > self.goal || !walk && self.lo.is_some_and(|lo| ticks < lo.ticks) {
                self.hi = probe.start;
            } else {
                self.lo = Some(Found {
                    offset: page.offset,
                    sequence: header.sequence,
                    ticks,
                });
                if walk {
                    return;
                }
            }
        } else {
            return;
        }
        self.settle(probe, position);
    }

    /// The probe found no page of the serial before the end or its limit. A stream whose
    /// pages lie that far apart is searched by halves from there.
    pub(super) fn exhausted(&mut self, probe: ProbeWindow, position: u64) {
        let (floor, span) = self.span();
        if self.step == Step::Halve || probe.start == floor + span / 2 {
            self.hi = probe.start;
        } else {
            self.step = Step::Halve;
            self.data = position;
        }
        self.settle(probe, position);
    }

    fn settle(&mut self, probe: ProbeWindow, position: u64) {
        self.scanned = self.scanned.saturating_add(position - probe.start);
        self.probe = None;
    }
}

/// Delivery output.
pub(super) type Output = Event<Packet, crate::ReaderEvent>;

/// Skips packets until the landing of a seek and then announces it.
#[derive(Debug)]
pub(super) struct Landing {
    pub(super) track: usize,
    pub(super) requested: Time,
    pub(super) policy: SeekPolicy,
    /// Packets ending at or before this tick are not needed.
    pub(super) threshold: i64,
    /// The track's timeline and link offset, for the keyframes its granule positions
    /// name.
    timeline: Timeline,
    offset: i64,
    /// Where the last keyframe of the track seen starts, for mappings with keyframes.
    keyframe: Option<i64>,
    pub(super) approach: Approach,
    pub(super) method: SeekMethod,
    pub(super) scanned: u64,
    pub(super) replays_from_start: bool,
    time_base: TimeBase,
    held: Option<Packet>,
    last_end: Option<i64>,
}

/// How a landing's current target track was reached.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Approach {
    Direct,
    /// The landing moved to a chain link being read: search it once the track's first
    /// page of media is.
    Followed,
    /// The threshold was moved back to the keyframe the target needs.
    Rewound,
}

/// What offering a packet did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Offer {
    /// The packet is not needed.
    Skipped,
    /// The seek has landed: the receipt and the packets from the landing are queued.
    Landed,
    /// The target is not a keyframe: delivery must restart before the keyframe it
    /// needs, which the threshold now names.
    Rewind,
}

impl Landing {
    /// A landing on track `index` for `requested`.
    pub(super) fn new(
        index: usize,
        track: &Track,
        requested: Time,
        policy: SeekPolicy,
        method: SeekMethod,
    ) -> Result<Landing> {
        let mut landing = Landing {
            track: index,
            requested,
            policy,
            threshold: 0,
            timeline: *track.timeline(),
            offset: 0,
            keyframe: None,
            approach: Approach::Direct,
            method,
            scanned: 0,
            replays_from_start: false,
            time_base: track.time_base,
            held: None,
            last_end: None,
        };
        landing.retarget(index, track)?;
        Ok(landing)
    }

    /// Land on another track instead: the one at the same position of the next chain
    /// link, when the seek did not land in the previous one.
    pub(super) fn retarget(&mut self, index: usize, track: &Track) -> Result<()> {
        let timeline = *track.timeline();
        let preroll = match self.policy {
            SeekPolicy::PlaybackPreroll => timeline.preroll(),
            SeekPolicy::PreviousRandomAccess => 0,
        };
        let target = self
            .requested
            .to_i64_ticks(track.time_base, Rounding::Floor)?;
        self.track = index;
        self.threshold = target.saturating_sub(preroll);
        self.timeline = timeline;
        self.offset = track.offset;
        self.keyframe = None;
        self.approach = Approach::Direct;
        self.time_base = track.time_base;
        self.held = None;
        self.last_end = None;
        Ok(())
    }

    /// Offer a packet of any track.
    pub(super) fn offer(&mut self, packet: Packet, out: &mut Queue<Output>) -> Result<Offer> {
        if packet.index != self.track {
            self.replays_from_start = false;
            return Ok(Offer::Skipped);
        }
        let end = packet.end();
        // The keyframe this packet is decoded from: the last keyframe packet, or the
        // one its page's granule position names when it ends the page.
        let keyframes = self.timeline.keyframes();
        if keyframes {
            if packet.random_access == RandomAccess::Sync {
                self.keyframe = packet.pts;
            }
            // A keyframe tick out of range names none.
            if let Some(named) = packet
                .granule
                .and_then(|g| self.timeline.keyframe(g))
                .and_then(|tick| tick.checked_add(self.offset))
            {
                self.keyframe = Some(named);
            }
        }
        if end.is_none_or(|end| end <= self.threshold) {
            self.last_end = end.or(self.last_end);
            if self.timeline.primes() {
                self.replays_from_start &= self.held.is_none();
                self.held = Some(packet);
            } else {
                self.replays_from_start = false;
            }
            return Ok(Offer::Skipped);
        }
        if keyframes
            && self.approach != Approach::Rewound
            && packet.random_access != RandomAccess::Sync
            && let Some(keyframe) = self.keyframe
        {
            // Packets ending at or before the keyframe's start are not needed.
            self.approach = Approach::Rewound;
            self.threshold = keyframe;
            self.last_end = None;
            return Ok(Offer::Rewind);
        }
        let first = self.held.take();
        self.announce(first.as_ref().unwrap_or(&packet), out)?;
        if let Some(first) = first {
            out.push(Event::Packet(first))?;
        }
        out.push(Event::Packet(packet))?;
        Ok(Offer::Landed)
    }

    /// The input ended before the landing: land on the last packet seen, or where the
    /// track's packets ended.
    pub(super) fn finish(mut self, out: &mut Queue<Output>) -> Result<()> {
        if let Some(packet) = self.held.take() {
            self.announce(&packet, out)?;
            out.push(Event::Packet(packet))?;
            return Ok(());
        }
        let landing = match self.last_end {
            Some(end) => Time::from_ticks(i128::from(end), self.time_base)?,
            None => self.requested,
        };
        self.replays_from_start = false;
        out.push(Event::Seek(
            self.receipt(landing, landing.max(self.requested)),
        ))
    }

    fn announce(&self, landing: &Packet, out: &mut Queue<Output>) -> Result<()> {
        // A Vorbis packet decoded first completes no samples; its output starts at its end.
        let ticks = landing.pts.or(landing.end()).unwrap_or(self.threshold);
        let time = Time::from_ticks(i128::from(ticks), self.time_base)?;
        let discard_until = match self.policy {
            SeekPolicy::PreviousRandomAccess => time,
            SeekPolicy::PlaybackPreroll => time.max(self.requested),
        };
        out.push(Event::Seek(self.receipt(time, discard_until)))
    }

    fn receipt(&self, landing: Time, discard_until: Time) -> SeekReceipt {
        SeekReceipt {
            requested: self.requested,
            landing,
            discard_until,
            method: self.method,
            scanned_bytes: self.scanned,
            replays_from_start: self.replays_from_start,
        }
    }
}

impl Reader {
    /// The configured, timed track a seek names.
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

    /// Plan the landing of a seek and start delivery toward it.
    pub(super) fn start_seek(&mut self, request: SeekRequest) -> Result<InputRequest> {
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

    /// Start delivery toward `landing`: bisect the link of its track for its threshold
    /// on a random-access source of known length, or read the source again from its
    /// start.
    pub(super) fn search(&mut self, landing: &mut Landing) -> Result<InputRequest> {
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
            start,
            self.links.get(link + 1).map(|next| next.start),
            length,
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

    /// Deliver from a page start of the current link: at the link start the headers are
    /// read again, elsewhere every stream continues mid-stream.
    pub(super) fn resume(&mut self, offset: u64) -> Result<InputRequest> {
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
                track.headers = if track.configured {
                    Headers::Done
                } else {
                    Headers::Invalid
                };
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

    /// Forget every stream and read again from the source start.
    pub(super) fn restart(&mut self) -> Result<InputRequest> {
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
}
