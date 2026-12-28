//! The packet clock FFmpeg's Ogg demuxer reports.
//!
//! [`Packet`] times each packet exactly: backwards from its page's granule position with
//! the samples every packet completes, the last page forwards with an end trim. FFmpeg's
//! clock differs as follows, and [`packet_timing`] reports it:
//!
//! - Inside a page, a packet's time is the page's granule position less the durations
//!   from it to the page end, where its own duration is the one it states alone. A
//!   short Vorbis block after a long one states a quarter of two short blocks, not its
//!   overlap with the long block, so that packet starts `(long - short) / 4` late and
//!   is as much shorter. The first packet after a page that ends a packet takes that
//!   page's granule position, even when pages were lost between them. The first packet
//!   of an Opus stream whose first pages were lost is timed from its own page instead.
//! - The first Vorbis audio packet lasts as long as it states instead of completing no
//!   samples, so the stream starts before zero.
//! - The last page is timed forwards from its first packet; the excess over its
//!   granule position is reported as discard padding on its last packet, whose duration
//!   shrinks accordingly (FFmpeg reports a negative result modulo 2^32; this clock keeps
//!   it negative). Opus pre-skip is reported as skip samples on the first packet.
//! - A chained link continues where the previous link's last packet ended, without
//!   its own start offset.
//! - Speex is timed like Vorbis and Opus, except that its first page is timed
//!   backwards from its granule position even when it is the last page, its last
//!   packet's duration shrinks without discard padding, and a duration that shrinks to
//!   nothing stays whole.
//!
//! Reference: the `ogg` demuxer of FFmpeg 9.0.2, observed through `ffprobe
//! -show_packets` on the FATE Vorbis and Theora samples and on generated Vorbis, Opus,
//! FLAC and Speex files (`cargo xtask codecs readers`).
use crate::mapping::Timeline;
use crate::timing::Slot;
use crate::{BlockingReader, Limits, Packet, Reader};
use std::io::{Read, Seek};
use triergon_core::{Budget, Result, SourceCapabilities, SourceId};

/// Construct a push reader with both the granule clock and the compatibility clock.
pub fn reader(
    pool: &Budget,
    source: SourceId,
    capabilities: SourceCapabilities,
    limits: Limits,
    window: usize,
) -> Result<Reader> {
    let mut reader = Reader::new(pool, source, capabilities, limits, window)?;
    reader.reference_clock = true;
    Ok(reader)
}

/// Open a sequential source with both the granule clock and the compatibility clock.
pub fn open<R: Read>(source: R, limits: Limits) -> Result<BlockingReader<R>> {
    let pool = Budget::new(limits.live_storage_bytes)?;
    BlockingReader::open_with(source, limits, &pool, true)
}

/// Open a seekable source with both the granule clock and the compatibility clock.
pub fn open_seekable<R: Read + Seek>(source: R, limits: Limits) -> Result<BlockingReader<R>> {
    let pool = Budget::new(limits.live_storage_bytes)?;
    BlockingReader::open_seekable_with(source, limits, &pool, true)
}

/// The compatibility timing retained when a link ends or is revisited.
#[derive(Debug, Default)]
pub(crate) struct ReferenceLink {
    pub(crate) end: Option<i64>,
    pub(crate) shift: i64,
}

/// A packet's time as FFmpeg's Ogg demuxer reports it, in the track time base.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct ReferenceTiming {
    /// Presentation and decode time; FFmpeg reports the same value for both.
    pub pts: Option<i64>,
    /// Duration; FFmpeg shortens the last packet by its discard padding.
    pub duration: Option<i64>,
    /// Samples to skip at the start of the decoded output (`AV_PKT_DATA_SKIP_SAMPLES`).
    pub skip_samples: u32,
    /// Samples to discard at the end (the same side data's discard padding).
    pub discard_padding: u32,
}

/// The compatibility clock of `packet`, if its reader was opened with this policy.
pub fn packet_timing(packet: &Packet) -> Option<ReferenceTiming> {
    packet.reference
}

/// The reference clock of one logical stream.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ReferenceClock {
    /// The previous page's granule position, which the next packet takes.
    anchor: Option<i64>,
    /// Where the previous packet ended, for packets the demuxer leaves untimed.
    end: Option<i64>,
    /// The first packet time of the last page and the durations since.
    last_page: Option<(i64, i64)>,
    started: bool,
    /// The previous link's end, which this link's first packet moves to.
    chain_end: Option<i64>,
    shift: i64,
}

impl ReferenceClock {
    pub(crate) fn new(chain_end: Option<i64>) -> ReferenceClock {
        ReferenceClock {
            chain_end,
            ..ReferenceClock::default()
        }
    }

    /// A clock resuming mid-stream with a link shift found earlier.
    pub(crate) fn resumed(shift: i64) -> ReferenceClock {
        ReferenceClock {
            started: true,
            shift,
            ..ReferenceClock::default()
        }
    }

    /// The shift that moves this link after the previous one.
    pub(crate) fn shift(&self) -> i64 {
        self.shift
    }

    /// Where the last packet ended, as the next link continues.
    pub(crate) fn end(&self) -> Option<i64> {
        self.end.and_then(|end| end.checked_add(self.shift))
    }

    /// A page with no media packets: its granule position still times the next packet.
    pub(crate) fn header_page(&mut self, granule: Option<i64>) {
        if granule.is_some() {
            self.anchor = granule;
        }
    }

    /// Time one page's packets. `granule` is in ticks; `raw_zero` says the page states
    /// granule position 0. A time out of the `i64` range is unknown.
    pub(crate) fn page<S: AsMut<Slot>>(
        &mut self,
        timeline: &Timeline,
        granule: Option<i64>,
        raw_zero: bool,
        end_of_stream: bool,
        slots: &mut [S],
    ) {
        let speex = matches!(timeline, Timeline::Speex { .. });
        let backwards =
            speex || matches!(timeline, Timeline::Vorbis { .. } | Timeline::Opus { .. });
        let trims = timeline.trims();
        let last = slots.len().saturating_sub(1);
        // Durations from each packet to the page end, the packet itself counted alone.
        let mut after = Some(0i64);
        let mut from_here = [None; 255];
        for (index, slot) in slots.iter_mut().map(AsMut::as_mut).enumerate().rev() {
            from_here[index] = after
                .zip(slot.durations.standalone)
                .map(|(rest, own)| rest + i64::from(own));
            after = after
                .zip(slot.durations.carried)
                .map(|(rest, own)| rest + i64::from(own));
        }
        for (index, slot) in slots.iter_mut().map(AsMut::as_mut).enumerate() {
            let mut duration = slot.durations.carried.map(i64::from);
            let mut pts = None;
            if backwards
                && (!end_of_stream || speex)
                && let Some(granule) = granule
                && self.anchor.is_none_or(|anchor| anchor == 0)
            {
                duration = slot.durations.standalone.map(i64::from);
                pts = from_here[index].and_then(|rest| granule.checked_sub(rest));
                if raw_zero && from_here[index].is_some_and(|rest| rest != 0) {
                    pts = None;
                }
                if end_of_stream && index == 0 {
                    self.last_page = Some((self.anchor.unwrap_or(0), 0));
                }
                self.anchor = None;
            } else if let Some(anchor) = self.anchor.take() {
                // The first packet starts later than the headers say when its page does,
                // as after lost pages (RFC 7845 section 4.5). A later link's first packet
                // starts where the link before ended: moving it would shift that link.
                let opening = !self.started && self.chain_end.is_none() && !end_of_stream;
                let start = granule
                    .zip(from_here[index])
                    .filter(|_| opening && matches!(timeline, Timeline::Opus { .. }))
                    .and_then(|(end, rest)| end.checked_sub(rest));
                pts = Some(start.map_or(anchor, |start| anchor.max(start)));
                if end_of_stream && trims {
                    self.last_page = Some((anchor, 0));
                }
            }
            let mut padding = 0;
            if end_of_stream && trims {
                if let (true, Some((first, sum)), Some(granule), Some(own)) =
                    (index == last, self.last_page, granule, duration)
                {
                    // Once per stream, so exact in i128 whatever the granule positions.
                    let end = i128::from(first) + i128::from(sum);
                    let excess = end + i128::from(own) - i128::from(granule);
                    padding = u32::try_from(excess.max(0)).unwrap_or(u32::MAX);
                    duration = i64::try_from(i128::from(granule) - end).ok();
                    if speex {
                        padding = 0;
                        duration = duration.filter(|&d| d > 0).or(Some(own));
                    }
                }
                if let (Some((first, sum)), Some(own)) = (self.last_page, duration) {
                    self.last_page = Some((first, sum.saturating_add(own)));
                }
            }
            let pts = pts.or(self.end);
            self.end = pts
                .zip(duration)
                .and_then(|(pts, d)| pts.checked_add(d))
                .or(self.end);
            let skip = match timeline {
                Timeline::Opus { pre_skip } if !self.started => u32::from(*pre_skip),
                _ => 0,
            };
            if !self.started {
                self.started = true;
                // A shift out of range leaves the link where it is.
                if let (Some(end), Some(pts)) = (self.chain_end, pts)
                    && let Some(shift) = end.checked_sub(pts)
                {
                    self.shift = shift;
                }
            }
            slot.reference = Some(ReferenceTiming {
                pts: pts.and_then(|pts| pts.checked_add(self.shift)),
                duration,
                skip_samples: skip,
                discard_padding: padding,
            });
        }
        if granule.is_some() {
            self.anchor = granule;
        }
    }
}
