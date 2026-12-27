//! Tracks and packets, and their neutral views.
use crate::compat::clock::{ReferenceLink, ReferenceTiming};
use crate::headers::{Configuration, Headers, Rate};
use crate::mapping::{Mapping, Timeline};
use triergon_core::container::{
    CodecId, MediaKind, PacketInfo, RandomAccess, TrackId, TrackInfo, Trim,
};
use triergon_core::{Bytes, Error, Result, TimeBase};

/// One logical stream: a track of one link of the physical stream.
///
/// The track identity is the serial number in the low 32 bits and the chain link
/// (0 for the first) above them, so a link that reuses a serial is still a new track.
#[derive(Debug)]
#[cfg_attr(target_pointer_width = "64", repr(C))]
pub struct Track {
    pub(crate) config: Configuration,
    pub(crate) headers: HeaderState,
    pub(crate) end: Option<i64>,
    pub(crate) serial: u32,
    pub(crate) link: u32,
    /// Position among the tracks of its link.
    pub(crate) position: u32,
    pub(crate) mapping: Mapping,
    tag_len: u8,
    pub(crate) time_base: TimeBase,
    pub(crate) id: TrackId,
    tag: [u8; 8],
    /// Ticks from this link's time zero to the physical stream's.
    pub(crate) offset: i64,
    pub(crate) reference: Option<ReferenceLink>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum HeaderState {
    Opening {
        next: Headers,
        error: Option<Error>,
    },
    /// Published configuration stays readable while a seek reads the headers again.
    Ready {
        next: Headers,
        error: Option<Error>,
    },
}

impl HeaderState {
    pub(crate) fn expected(&self) -> Headers {
        match *self {
            Self::Opening { next, .. } | Self::Ready { next, .. } => next,
        }
    }

    pub(crate) fn expect(&mut self, headers: Headers) {
        match self {
            Self::Opening { next, .. } | Self::Ready { next, .. } => *next = headers,
        }
    }
}

impl Track {
    pub(crate) fn new(
        serial: u32,
        link: u32,
        position: u32,
        mapping: Mapping,
        tag: &[u8],
        config: Configuration,
        error: Option<Error>,
    ) -> Track {
        let mut bytes = [0; 8];
        let tag_len = tag.len().min(8);
        bytes[..tag_len].copy_from_slice(&tag[..tag_len]);
        Track {
            id: TrackId(u64::from(link) << 32 | u64::from(serial)),
            serial,
            link,
            position,
            mapping,
            tag: bytes,
            tag_len: tag_len as u8,
            time_base: config.time_base(),
            config,
            offset: 0,
            headers: HeaderState::Opening {
                next: Headers::Done,
                error,
            },
            end: None,
            reference: None,
        }
    }

    pub(crate) fn timeline(&self) -> &Timeline {
        &self.config.timeline
    }

    /// Take the next packet as a header; `false` when it is media and the headers ended
    /// before it. Fails without change, for want of memory only: any other failure is
    /// the track's [`Track::header_error`].
    pub(crate) fn read_header(&mut self, packet: &[u8]) -> Result<bool> {
        let expected = self.headers.expected();
        if expected == Headers::Invalid {
            return Ok(true);
        }
        let next = match expected.classify(packet) {
            Ok(Some(next)) => next,
            Ok(None) => {
                self.headers.expect(Headers::Done);
                return Ok(false);
            }
            // Not the header the mapping requires here: the stream is invalid (RFC 7845
            // section 5, Vorbis I section 4.2.1, Theora I section 6.1). The track keeps
            // its identification and the error; no packet follows.
            Err(failed) => {
                self.invalidate(failed);
                return Ok(true);
            }
        };
        if matches!(expected, Headers::SpeexExtra(_)) {
            if let Err(failed) = self.config.pass(packet) {
                self.invalidate(failed);
                return Ok(true);
            }
        } else if let HeaderState::Opening { error, .. } = &mut self.headers
            && error.is_none()
        {
            match self.config.header(expected, packet) {
                Ok(()) => {}
                Err(error @ Error::Backpressure { .. }) => return Err(error),
                Err(failed) => *error = Some(failed),
            }
        }
        self.headers.expect(next);
        Ok(true)
    }

    fn invalidate(&mut self, failed: Error) {
        if let HeaderState::Opening { error, .. } = &mut self.headers {
            *error = Some(failed);
        }
        self.headers.expect(Headers::Invalid);
    }

    /// The logical stream's serial number.
    pub fn serial(&self) -> u32 {
        self.serial
    }

    /// The chain link the track belongs to, 0 for the first.
    pub fn link(&self) -> u32 {
        self.link
    }

    /// Whether every header packet has been read (or the mapping has none).
    pub fn is_configured(&self) -> bool {
        matches!(self.headers, HeaderState::Ready { .. })
    }

    /// Why a header packet could not be read. A packet that is not the header its mapping
    /// requires there makes the stream invalid: the track stays unconfigured and delivers
    /// no packets. So do Speex extra headers that take the headers past
    /// [`Limits::opening_bytes`]. Any other header that does not parse or exceeds that
    /// limit leaves the track configured from the headers before it.
    ///
    /// [`Limits::opening_bytes`]: crate::Limits::opening_bytes
    pub fn header_error(&self) -> Option<Error> {
        match self.headers {
            HeaderState::Opening { error, .. } | HeaderState::Ready { error, .. } => error,
        }
    }

    /// The sample rate the identification header states.
    pub fn sample_rate(&self) -> Option<u32> {
        match self.config.rate {
            Rate::Samples(rate) => Some(rate),
            Rate::Frames(..) | Rate::None => None,
        }
    }

    /// The channel count the identification header states.
    pub fn channels(&self) -> Option<u8> {
        self.config.channels
    }

    /// The frame rate a video identification header states, as numerator and
    /// denominator (Theora: FRN and FRD); the track time base is its inverse.
    pub fn frame_rate(&self) -> Option<(u32, u32)> {
        match self.config.rate {
            Rate::Frames(numerator, denominator) => Some((numerator, denominator)),
            Rate::Samples(_) | Rate::None => None,
        }
    }

    /// The comment header: the Vorbis comment packet, the `OpusTags` packet or the
    /// body of FLAC's VORBIS_COMMENT block.
    pub fn comments(&self) -> Option<&[u8]> {
        self.config.comments()
    }

    /// Ticks this link's times are moved by: the end of the previous link, so chained
    /// links follow each other on one timeline.
    pub fn offset(&self) -> i64 {
        self.offset
    }

    /// Where the track ends, from the last granule position near the end of a seekable
    /// source, in the track time base; `None` when that scan did not run or found none.
    /// When a later link reuses the serial number and starts before the scanned bytes,
    /// this is that link's end.
    pub fn end(&self) -> Option<i64> {
        self.end
    }

    /// The tick of the track's packet times: 1/sample rate, one Theora frame, or
    /// nanoseconds for a mapping whose packets carry no time.
    pub fn time_base(&self) -> TimeBase {
        self.time_base
    }
}

impl TrackInfo for Track {
    fn id(&self) -> TrackId {
        self.id
    }
    fn kind(&self) -> MediaKind {
        self.mapping.kind()
    }
    /// The mapping's identifying magic: `"\x01vorbis"`, `"OpusHead"`, `"\x7fFLAC"`, a
    /// known magic of another mapping, or the first eight bytes of an unknown one.
    fn codec_tag(&self) -> &[u8] {
        &self.tag[..usize::from(self.tag_len)]
    }
    fn codec(&self) -> CodecId {
        self.mapping.codec()
    }
    /// The canonical configuration the header packets form (see the crate
    /// documentation's mapping table); for an unknown mapping, its first packet.
    fn configuration(&self) -> &[u8] {
        self.config.canonical()
    }
}

/// One media packet.
///
/// Times are ticks of the track time base, 1/sample rate (Opus 1/48000), on the
/// physical stream's timeline: a packet starts where the previous one's samples end,
/// the duration counts every sample the packet completes, and [`PacketInfo::trim`]
/// says how many of them are not presented. A Theora packet is one frame. Ogg carries
/// no distinct decode timestamp. A packet of an uninterpreted mapping has no time.
#[derive(Clone, Debug)]
pub struct Packet {
    pub(crate) track: TrackId,
    pub(crate) index: usize,
    pub(crate) payload: Bytes,
    pub(crate) time_base: TimeBase,
    pub(crate) pts: Option<i64>,
    pub(crate) duration: Option<i64>,
    pub(crate) trim: Trim,
    pub(crate) granule: Option<i64>,
    pub(crate) page: u64,
    pub(crate) random_access: RandomAccess,
    pub(crate) reference: Option<ReferenceTiming>,
}

impl Packet {
    /// The index of the packet's track.
    pub fn track_index(&self) -> usize {
        self.index
    }

    /// Shared payload storage, without copying.
    pub fn bytes(&self) -> &Bytes {
        &self.payload
    }

    /// The granule position of the page this packet ends, when it is the last packet
    /// completed there.
    pub fn granule(&self) -> Option<i64> {
        self.granule
    }

    /// Source offset of the page that completes the packet.
    pub fn page_offset(&self) -> u64 {
        self.page
    }

    /// Where the packet's samples end; `None` when that is out of the `i64` range.
    pub fn end(&self) -> Option<i64> {
        self.pts
            .zip(self.duration)
            .and_then(|(pts, duration)| pts.checked_add(duration))
    }
}

impl PacketInfo for Packet {
    fn track(&self) -> TrackId {
        self.track
    }
    fn payload(&self) -> &[u8] {
        self.payload.as_ref()
    }
    fn time_base(&self) -> TimeBase {
        self.time_base
    }
    fn pts(&self) -> Option<i64> {
        self.pts
    }
    fn dts(&self) -> Option<i64> {
        None
    }
    fn duration(&self) -> Option<i64> {
        self.duration
    }
    /// Every Vorbis, Opus, FLAC and Speex packet can start decoding (a seek receipt
    /// states the preroll their output needs); of Theora, the intra frames.
    fn random_access(&self) -> RandomAccess {
        self.random_access
    }
    fn trim(&self) -> Trim {
        self.trim
    }
}
