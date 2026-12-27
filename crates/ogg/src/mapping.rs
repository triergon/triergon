//! Codec mappings: what a logical stream's first packet identifies, how long each media
//! packet is, and what granule positions mean.
use triergon_core::container::{CodecId, MediaKind, RandomAccess};
use triergon_framing::{flac::FlacFrameHeader, opus, vorbis::VorbisModes};

/// The mapping a logical stream's first packet identifies.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Mapping {
    /// Vorbis I: the first packet is the identification header (`\x01vorbis`).
    Vorbis,
    /// Opus (RFC 7845): the first packet is `OpusHead`.
    Opus,
    /// FLAC (Ogg FLAC 1.0): the first packet is `\x7fFLAC` with the native stream header.
    Flac,
    /// Theora I: the first packet is the identification header (`\x80theora`).
    Theora,
    /// Speex: the first packet is the Speex header (`Speex   `).
    Speex,
    /// A mapping this reader does not interpret; [`Track::codec_tag`](crate::Track)
    /// holds the start of its first packet.
    Other(MediaKind),
}

/// Identification bytes and the mappings they select.
const IDENTIFICATION: &[(&[u8], Mapping)] = &[
    (b"\x01vorbis", Mapping::Vorbis),
    (b"OpusHead", Mapping::Opus),
    (b"\x7fFLAC", Mapping::Flac),
    (THEORA, Mapping::Theora),
    (SPEEX, Mapping::Speex),
    (b"\x80daala", Mapping::Other(MediaKind::Video)),
    (b"OVP80", Mapping::Other(MediaKind::Video)),
    (b"BBCD\0", Mapping::Other(MediaKind::Video)),
    (b"CELT    ", Mapping::Other(MediaKind::Audio)),
    (b"PCM     ", Mapping::Other(MediaKind::Audio)),
    (b"\x80kate\0\0\0", Mapping::Other(MediaKind::Subtitle)),
    (b"fishead\0", Mapping::Other(MediaKind::Data)),
    (b"fisbone\0", Mapping::Other(MediaKind::Data)),
    (b"\x01video\0\0\0", Mapping::Other(MediaKind::Video)),
    (b"\x01audio\0\0\0", Mapping::Other(MediaKind::Audio)),
    (b"\x01text\0\0\0\0", Mapping::Other(MediaKind::Subtitle)),
];

/// The Theora identification header's type and magic (Theora I section 6.1).
pub(crate) const THEORA: &[u8] = b"\x80theora";
/// The Speex header's `speex_string`.
pub(crate) const SPEEX: &[u8] = b"Speex   ";

/// Bytes of a first packet an unknown mapping keeps as its tag.
const UNKNOWN_TAG: usize = 8;

impl Mapping {
    /// The mapping and its identifying magic (the codec tag) of a first packet.
    pub(crate) fn identify(first: &[u8]) -> (Mapping, &[u8]) {
        for &(magic, mapping) in IDENTIFICATION {
            if first.starts_with(magic) {
                return (mapping, magic);
            }
        }
        (
            Mapping::Other(MediaKind::Unknown),
            &first[..first.len().min(UNKNOWN_TAG)],
        )
    }

    /// What the mapping codes.
    pub(crate) fn kind(self) -> MediaKind {
        match self {
            Mapping::Vorbis | Mapping::Opus | Mapping::Flac | Mapping::Speex => MediaKind::Audio,
            Mapping::Theora => MediaKind::Video,
            Mapping::Other(kind) => kind,
        }
    }

    /// The neutral codec.
    pub(crate) fn codec(self) -> CodecId {
        match self {
            Mapping::Vorbis => CodecId::Vorbis,
            Mapping::Opus => CodecId::Opus,
            Mapping::Flac => CodecId::Flac,
            Mapping::Theora => CodecId::Theora,
            Mapping::Speex => CodecId::Speex,
            Mapping::Other(_) => CodecId::Other,
        }
    }
}

/// What the headers say about packet durations and granule positions.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Timeline {
    Vorbis {
        blocksize: [u16; 2],
        modes: VorbisModes,
    },
    Opus {
        pre_skip: u16,
    },
    Flac,
    /// One frame per packet, at the identification header's frame rate. A granule
    /// position is split at `shift` bits into the frame count up to the last keyframe and
    /// the frames since (Theora I appendix A.2.3); `count` is 1 where it counts frame
    /// indices instead (bitstream versions before 3.2.1).
    Theora {
        shift: u8,
        count: u8,
    },
    /// `samples` per packet: the header's frame size times its frames per packet.
    Speex {
        samples: u32,
    },
    /// Packets have no known duration; granule positions are not interpreted.
    Opaque,
}

/// The block size of the previous Vorbis packet, which a packet's duration depends on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Previous {
    /// No audio packet yet: the first one completes no samples.
    Start,
    /// Reading resumed mid-stream.
    Unknown,
    Block(u16),
}

/// A media packet's duration, in samples.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Durations {
    /// The samples the packet completes.
    pub(crate) exact: Option<u32>,
    /// The duration the packet states on its own, without the previous packet: a short
    /// Vorbis block counts as following a short one.
    pub(crate) standalone: Option<u32>,
    /// The duration a parser carrying state from the start of reading gives: `exact`,
    /// except that the first packet takes `standalone`.
    pub(crate) carried: Option<u32>,
}

impl Durations {
    fn uniform(samples: Option<u32>) -> Durations {
        Durations {
            exact: samples,
            standalone: samples,
            carried: samples,
        }
    }
}

/// Opus decoders converge within 80 ms (RFC 7845 section 4.6).
const OPUS_PREROLL: i64 = 3840;

impl Timeline {
    pub(crate) fn durations(
        &self,
        packet: &[u8],
        previous: &mut Previous,
        reference: bool,
    ) -> Durations {
        match *self {
            Timeline::Vorbis { blocksize, modes } => {
                let Ok(block) = modes.block(packet) else {
                    *previous = Previous::Unknown;
                    return Durations::default();
                };
                let size = block.size(blocksize);
                let flagged = block.previous_long.map(|long| blocksize[usize::from(long)]);
                let after = |previous: u16| block.samples_after(previous, blocksize);
                let exact = match *previous {
                    Previous::Start => Some(0),
                    Previous::Unknown => flagged.map(after),
                    Previous::Block(last) => Some(after(last)),
                };
                let standalone = reference.then(|| after(flagged.unwrap_or(blocksize[0])));
                let carried = match *previous {
                    Previous::Start | Previous::Unknown => standalone,
                    Previous::Block(_) => exact,
                };
                *previous = Previous::Block(size);
                Durations {
                    exact,
                    standalone,
                    carried,
                }
            }
            Timeline::Opus { .. } => Durations::uniform(opus::packet_samples(packet).ok()),
            Timeline::Flac => {
                Durations::uniform(FlacFrameHeader::parse(packet).ok().map(|h| h.block_size))
            }
            Timeline::Theora { .. } => Durations::uniform(Some(1)),
            Timeline::Speex { samples } => Durations::uniform(Some(samples)),
            Timeline::Opaque => Durations::default(),
        }
    }

    /// Whether decoding can start at a media packet: a Theora frame whose type is intra
    /// (Theora I section 7.1; an empty packet repeats the previous frame), and every
    /// packet of the timed audio mappings.
    pub(crate) fn random_access(&self, packet: &[u8]) -> RandomAccess {
        match self {
            Timeline::Theora { .. } => match packet.first() {
                Some(&first) if first & 0x40 == 0 => RandomAccess::Sync,
                _ => RandomAccess::NotSync,
            },
            Timeline::Opaque => RandomAccess::Unknown,
            _ => RandomAccess::Sync,
        }
    }

    /// Whether only some packets are random-access points.
    pub(crate) fn keyframes(&self) -> bool {
        matches!(self, Timeline::Theora { .. })
    }

    /// The tick the last keyframe up to a granule position starts at, for mappings
    /// whose granule positions name it; `None` where that tick is out of range.
    pub(crate) fn keyframe(&self, granule: i64) -> Option<i64> {
        match *self {
            Timeline::Theora { shift, count } => (granule >> shift)
                .checked_add(i64::from(count))?
                .checked_sub(1),
            _ => None,
        }
    }

    /// Ticks of the track time base where the packets a granule position ends end:
    /// Opus granules count the pre-skip, which presentation time does not, and Theora's
    /// split granules add up to a frame count.
    pub(crate) fn ticks(&self, granule: i64) -> i64 {
        match *self {
            Timeline::Opus { pre_skip } => granule.saturating_sub(i64::from(pre_skip)),
            Timeline::Theora { shift, count } => (granule >> shift)
                .saturating_add(granule & ((1 << shift) - 1))
                .saturating_add(i64::from(count)),
            _ => granule,
        }
    }

    pub(crate) fn timed(&self) -> bool {
        !matches!(self, Timeline::Opaque)
    }

    /// Whether granule positions trim the start and end: Vorbis I section A.2, RFC 7845
    /// section 4, and Speex, whose granule position is the last sample a packet encodes
    /// (Speex manual, Ogg file format), so coded samples past the last one are not.
    pub(crate) fn trims(&self) -> bool {
        matches!(
            self,
            Timeline::Vorbis { .. } | Timeline::Opus { .. } | Timeline::Speex { .. }
        )
    }

    /// Samples to decode before a target for converged output.
    pub(crate) fn preroll(&self) -> i64 {
        match self {
            Timeline::Opus { .. } => OPUS_PREROLL,
            _ => 0,
        }
    }

    /// Whether a packet's output needs the previous packet decoded first (Vorbis
    /// overlaps each block with the one before).
    pub(crate) fn primes(&self) -> bool {
        matches!(self, Timeline::Vorbis { .. })
    }

    /// The longest packet duration, so a search lands early enough for [`Self::primes`].
    pub(crate) fn longest_overlap(&self) -> i64 {
        match self {
            Timeline::Vorbis { blocksize, .. } => i64::from(blocksize[1]) / 2,
            _ => 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_packets_name_their_mapping() {
        assert_eq!(Mapping::identify(b"\x01vorbis\0\0\0\0").0, Mapping::Vorbis);
        assert_eq!(Mapping::identify(b"OpusHead\x01").1, b"OpusHead");
        assert_eq!(Mapping::identify(b"\x7fFLAC\x01\0").0, Mapping::Flac);
        let (theora, tag) = Mapping::identify(b"\x80theora\x03\x02");
        assert_eq!((theora.kind(), tag), (MediaKind::Video, &b"\x80theora"[..]));
        assert_eq!(theora.codec(), CodecId::Theora);
        let (speex, _) = Mapping::identify(b"Speex   1.2");
        assert_eq!(
            (speex.kind(), speex.codec()),
            (MediaKind::Audio, CodecId::Speex)
        );
        let (daala, tag) = Mapping::identify(b"\x80daala\0");
        assert_eq!((daala.codec(), tag), (CodecId::Other, &b"\x80daala"[..]));
        let (unknown, tag) = Mapping::identify(b"abcdefghijkl");
        assert_eq!(
            (unknown, tag),
            (Mapping::Other(MediaKind::Unknown), &b"abcdefgh"[..])
        );
        assert_eq!(Mapping::identify(b"").1, b"");
    }
}
