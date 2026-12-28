# triergon-ogg

An Ogg (RFC 3533) reader with the Vorbis, Opus (RFC 7845), FLAC, Theora and Speex
mappings, implementing the core `ContainerReader`. It reads multiplexed and chained
physical streams from incremental input, times packets from granule positions, and seeks
by bisection.

## Usage

```rust
use std::sync::atomic::AtomicBool;
use triergon_core::container::{PacketInfo, TrackInfo};
use triergon_ogg::{BlockingReader, Limits, page};

# fn main() -> Result<(), Box<dyn std::error::Error>> {
# let mut file = Vec::new();
# page::write_page(page::BEGIN_OF_STREAM, 0, 1, 0, &[4], b"head", &mut file);
let cancel = AtomicBool::new(false);
let mut reader = BlockingReader::open(file.as_slice(), Limits::default())?;
for track in reader.tracks() {
    let _ = (track.codec(), track.configuration(), track.sample_rate());
}
while let Some(packet) = reader.next_packet(&cancel)? {
    let _ = (packet.track(), packet.pts(), packet.duration(), packet.trim(), packet.payload());
}
# Ok(())
# }
```

`BlockingReader::open` takes a sequential `Read`. Use `open_seekable` with
`Read + Seek` to enable seeking. Both read through the first packet after the first
link's headers, or through the packet that takes the queued payload above
`Limits::opening_bytes`.
`Reader` is the push reader: it performs no I/O, accepts windows of any size down to one
byte, steps under a `WorkBudget` and a cancellation flag, and charges its storage to the
caller's `Budget`. `read_packets` reads every packet of a whole file in memory,
headers included, with a caller-supplied packet size limit.

## Supported

- **Pages**: capture-pattern search, CRC check, resynchronisation. A page with a bad
  CRC, garbage between pages and a trailing partial page are skipped and reported as
  `ReaderEvent::Resync`; a sequence gap drops the packet it broke (`ReaderEvent::Lost`).
  A page of a serial number no stream of the link began is ignored without an event.
  `page::write_page` writes a page.
- **Packets**: any length across any number of pages, empty packets and 255-multiple
  lengths. A packet inside one page shares that page's backing bytes. Split pages
  and packets that span pages are gathered in charged storage.
- **Logical streams**: interleaved serials of one link, each a track. A new group of
  beginning-of-stream pages after media, or the first page of a serial number the link
  already has, starts a chained link (`ReaderEvent::Link`) whose tracks follow the
  previous link on one timeline. Track ids are the serial in the
  low 32 bits and the link above them.
- **Mappings** (Ogg has no configuration field; the header packets form it):

  | Mapping | `codec_tag` | `configuration()` |
  |---|---|---|
  | Vorbis | `\x01vorbis` | identification, comment and setup headers, Xiph-laced |
  | Opus | `OpusHead` | the `OpusHead` packet (`OpusTags` is `Track::comments`) |
  | FLAC | `\x7fFLAC` | `fLaC` with STREAMINFO and every further metadata block |
  | Theora | `\x80theora` | identification, comment and setup headers, Xiph-laced |
  | Speex | `Speex   ` | the Speex header packet (the comment header is `Track::comments`) |
  | anything else | its known magic (Daala, VP8, Skeleton, ...) or first 8 bytes | the first packet |

  Header packets are never delivered as packets (Speex: the header, the comment header
  and as many more as its `extra_headers` says). A packet that is not the header its
  mapping requires there (an Opus comment header too short for its comment list, RFC
  7845 section 5.2) makes the stream invalid: its track keeps the identification and
  `Track::header_error`, stays unconfigured and delivers no packets. So do Speex extra
  headers past `Limits::opening_bytes`, a FLAC metadata block that does not fill its
  packet exactly, and a second STREAMINFO. An invalid identification header leaves the
  configuration empty and records the error. Where a FLAC block marked last contradicts
  the header count, the headers end at the first packet that is no metadata block.
  Other mappings are `CodecId::Other`; their packets carry no time.
  Vorbis chapter comments stay in the track's comment list.

## Timing

Packet times are ticks of 1/sample rate (Opus 1/48000), and for Theora of one frame
(FRD/FRN seconds, `Track::frame_rate`). Each page's packets are timed backwards from its
granule position with the samples each packet completes: Vorbis from the block sizes
the setup header's modes give (the first packet completes none), Opus from its TOC,
FLAC from its frame header, Speex from the header's frame size times its frames per
packet; a Theora packet is one frame, and its granule position is split at the
identification header's KFGSHIFT into the frame count up to the last keyframe and the
frames since (Theora I appendix A.2.3; bitstreams before 3.2.1 count from 0). The last
page is timed forwards; for Vorbis, Opus and Speex the samples its granule position
leaves out are the last packets' `Trim::end`, and samples before time zero (Opus
pre-skip, a start offset) are `Trim::start`. An Opus stream whose first audio page
states fewer samples than its packets hold is read as such a start offset, although RFC
7845 section 4.5 has a demuxer reject it. Every audio packet is a random-access
point; of Theora, the intra frames. The native view leaves DTS absent.
`Track::end` holds the last granule position, found by reading at most
`Limits::end_scan_bytes` at the end of a seekable source of known length; in a chained
source whose later link reuses the serial number it can be that link's.

`compat::clock::reader`, `open` and `open_seekable` also compute FFmpeg's clock
(skip samples, discard padding and FFmpeg's Vorbis durations).
`compat::clock::packet_timing` reads that clock from their packets. The standard
constructors compute the granule clock alone.

## Seeking

`request_seek` lands on the packet containing the target (Vorbis: the packet before
it; Theora: the keyframe the target frame is decoded from), or for `PlaybackPreroll` on
the one containing the target less the preroll (Opus 80 ms), discarding output up to
the target. The target is on the physical stream's timeline: in a chained source the
seek lands in the link holding it, on the track at the requested track's position in
that link, following into links reading has not reached yet. Seekable sources of known
length are bisected by granule position within that link, each probe reading at most
`Limits::seek_probe_bytes`. A page must fit entirely inside the probe to guide the
search. A zero limit skips bisection.

Before reading has reached the next link, a search can probe past the end of its own. A
page whose serial number no stream of the link has shows that. A later link that reuses
the serial numbers, against RFC 3533, shows by its first pages, its header pages, or a
page sequence number or granule position that falls. To make one fall, the search reads
the first 64 KiB of media and then steps at most twice as far into it. Neither falls when
the later link packs more pages and about as much time or more into each byte, and the
search cannot look when the stream's pages lie further apart than a probe reads. Once
reading has reached the next link, a search never leaves its own.

A Theora target between keyframes triggers a second search for its keyframe. Other
sources are read again from the start
(`SeekMethod::Restart`). The receipt sets `replays_from_start` when delivery
starts at the first media packet. Blocking seeks preserve format events for
`next_event`, reject a packet before the receipt and report an end before the receipt
as `Error::Truncated`. Cancellation before the seek or refusal of its track
leaves queued packets available.

## Behaviour and limits

`Limits::default()`: packets of up to 16 MiB in one or several pages, 16 MiB of
headers per track (cover art in a comment header), a 16 MiB queued-payload threshold during
blocking open, 64 logical streams per link, 1024 tracks, and
two maximum pages (`page::MAX_PAGE`, 65,307 bytes) of skipped bytes in a row, four per
seek probe and two for the end scan, in a 64 MiB pool. Charged to the budget: gathered
packets and split pages, track configurations, and the track, stream and link tables.
The scratch lists of one page are fixed at its 255 lacing values. A limit violation is an
error; a full pool is `Step::Backpressure`, and the step resumes once output is released.

## Conformance

Packets, clocks and seeks are compared with FFmpeg 9.0.2 (`ffprobe`) by the reader
comparison of [harness/codecs](../../harness/codecs/STATUS.md). The reader's own timing
differs from FFmpeg 9.0.2 where FFmpeg starts the first Vorbis
packet as many samples before zero as it states alone (this reader times the overlap it
primes as no output), starts a short Vorbis block after a long one late by the
difference of their quarter blocks, times chained links' starts and packets after a lost
page from the page rather than the granule position, and reports no Speex trims,
shortening the last packet instead. `compat::clock` reproduces those, and still differs
where FFmpeg:

- prints a negative last duration modulo 2^32;
- times the Vorbis packets of leading pages stating granule position 0 from the next
  page's;
- reads a chained link that reuses the previous link's serial number as the same stream,
  its headers as packets;
- seeks in a chained file within one link only.

The reviewed differences are in
[reader-differences.json](../../harness/codecs/reader-differences.json). The
[page comparison](../../harness/features/ogg-pages/contract.json) compares parsed
headers and the exact bytes of `write_page` with an independent RFC 3533 page reader,
and the [track properties comparison](../../harness/features/ogg-tracks/contract.json)
checks retained comment bytes against the original page lacing, along with
configuration, channel counts, frame rates, end clocks and typed header errors. Results
are in [docs/status.md](../../docs/status.md).
