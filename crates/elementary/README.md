# triergon-elementary

Readers for audio elementary streams: native FLAC, MPEG audio (Layer I, II and III,
with ID3 and APE tags and Xing/Info/VBRI frames), AAC in ADTS, and AC-3/E-AC-3. Each
is a `triergon_core::container::ContainerReader` with one track and does no I/O;
`BlockingReader::open` drives one from a sequential `std::io::Read` and
`open_seekable` enables seeking on `Read + Seek`. The `probe` function selects the
format from a prefix.

## Usage

```rust
use std::sync::atomic::AtomicBool;
use triergon_core::container::{PacketInfo, TrackInfo};
use triergon_elementary::{BlockingReader, Limits, MpegAudio};

// Two MPEG-1 Layer III frames, 128 kbit/s, 44.1 kHz.
let mut frame = vec![0xff, 0xfb, 0x90, 0x64];
frame.resize(417, 0);
let file = [frame.clone(), frame].concat();

let cancel = AtomicBool::new(false);
let mut reader = BlockingReader::<MpegAudio, _>::open(file.as_slice(), Limits::default())?;
let first = reader.next_packet(&cancel)?.expect("a frame");
assert_eq!((first.pts(), first.duration()), (Some(0), Some(1152)));
let track = reader.reader().stream().expect("the track");
assert_eq!((track.codec_tag(), track.sample_rate()), (b"mp3".as_slice(), 44100));
# Ok::<(), triergon_core::Error>(())
```

## Behaviour and limits

The readers follow the packetization of FFmpeg 9.0.2's raw demuxers where the formats
leave room, including how bytes between frames and incomplete tails are delivered.
The public API exposes this single packetization policy. Frame headers, sample counts
and retained metadata follow the format syntax.

All four formats run one frame-stream engine: leading ID3v2 tags, the format's
opening, a sync confirmed by the frames after it, then access units until a trailing
ID3v1 or APEv2 tag or the end. Packet times normally count coded samples. The native
view leaves DTS absent. Every frame is a random-access point. Tags are kept as bounded
opaque bytes (`Reader::tags`).
Tags above the retention limit are kept by offset and length. When the source
length is unknown, a trailing tag above the limit is recorded at end of input,
once its length is known. Tag entries use the reader's pool, and a full pool
pauses the reader until it can retain the entry.

| Format | Frame end | Bytes between frames | Configuration | Codec tag |
|---|---|---|---|---|
| FLAC | next header with a valid CRC-8 that the frame's CRC-16 confirms, or that numbers on from a damaged frame | part of the frame before | `fLaC` + STREAMINFO + VORBIS_COMMENT (FFmpeg keeps STREAMINFO and honours the comment's `WAVEFORMATEXTENSIBLE_CHANNEL_MASK`) | `fLaC` |
| MPEG audio | header length; free format runs to the next header | prepended to the next packet | none | `mp1`, `mp2`, `mp3` |
| ADTS | `frame_length` | dropped | none (packets keep their ADTS header) | `adts` |
| AC-3, E-AC-3 | `frmsiz`; an access unit adds the dependent and further substreams after substream 0 | appended to the packet before | none | `ac-3`, `ec-3` |

A frame cut short by the end of the input is delivered with `Packet::is_complete`
false, and so are MPEG audio bytes after the last frame, as FFmpeg 9.0.2 delivers them.
A FLAC or free-format frame states no length, so it counts as cut short only without
room for a frame after its header.
A protected ADTS frame has room for its header CRC and any raw block positions.
ADTS can carry consecutive sequences (ISO/IEC 13818-7 section 6.2.1). A change
in coded sampling frequency, MPEG ID, profile or channel configuration produces
`ReaderEvent::SequenceChanged` before the first packet of the new sequence.
The same track ID now describes the new coded configuration. After the first
rate change, a 28,224,000 Hz packet clock preserves exact sample times at every
coded rate. Use each packet's own time base when converting its timestamps.

FLAC metadata blocks are kept up to the retention limit (PADDING by length only). A
paused metadata read resumes at the same block when the pool has room for it.
SEEKTABLE and STREAMINFO are read. A stream beginning with `fLaC` needs exactly
one STREAMINFO block before other metadata, with a 34-byte body. A shorter
body is truncated and a longer body is invalid. Metadata block type 127 is invalid.
Without the `fLaC` marker, the stream starts at the first frame header that a
CRC-16-confirmed frame follows. Its track comes from that header and its configuration
is empty.
A frame number counts frames of the first frame's block size (RFC 9639 section 9.1.5). A
stream whose STREAMINFO declares a range of block sizes while its frames leave the
blocking strategy bit clear was written before that bit existed, and numbers its frames
by their first sample, as RFC 9639 Appendix B.1 describes; its frames are timed so.
If damage obscures the end of a frame and the numbers skip, the reader
drops the unverified bytes before a later frame. Its header and footer checks
confirm the new start. When STREAMINFO gives a maximum frame size, two validated
headers that number on within that size can also locate a damaged frame for
the decoder to assess.

MPEG audio follows FFmpeg 9.0.2 where the specification leaves room: a first Layer III
frame with a Xing, Info or VBRI description is not delivered; a LAME tag written by
LAME or FFmpeg trims `delay + 529` samples from the first packet and `padding - 529`
from frame `frames - 1`; when the source holds more than a sixteenth more bytes than
the information frame states, its end trim, duration and table of contents are not used;
the reserved emphasis value is accepted.

Seeking reports a receipt and, through `Reader::last_seek`, whether the landing is
exact. FLAC bisects by frame header timestamps within the SEEKTABLE interval (or the
whole file) and reads forward to the frame holding the target. FLAC seek points
outside the source or its offset range are ignored when choosing the interval, and so
is a point with no frame starting by the target at its offset. MPEG audio estimates
from the Xing table of contents or the bit rate (`SeekBasis::Toc`, `SeekBasis::Bitrate`)
and counts from the start when the jump passes the last frame. After a bit-rate jump,
if the next confirmed frame estimates past the target, the reader counts from the
start to land on a complete packet. It keeps the estimated seek basis if the jump
was at that packet's start and its estimated time agrees with the count. ADTS and AC-3 count
frames from the start (`SeekMethod::Restart`). A playback seek lands
`Format::PREROLL` frames early (two for MPEG audio, one for ADTS and AC-3, none for
FLAC). The receipt sets `replays_from_start` when delivery starts at the first
audio packet. `BlockingReader::tracks()` is empty until the track is known. Blocking
seeks preserve the stream-opening event for `next_event`, reject a packet before the
receipt and report an end before the receipt as `Error::Truncated`. A seek cancelled
before it starts leaves the source at its current position.

`Limits` bounds the largest access unit (4 MiB: a verbatim FLAC frame of 65535 samples
of eight 32-bit channels is about 2.2 MB), retained tags and metadata (4 MiB in all),
sync search (1 MiB), SEEKTABLE points (65536) and bisection jumps (64); `Reader::new`
takes the largest input window (`BlockingReader` reads 64 KiB). The sync
search caps candidate start offsets even in a larger input window. Frame
confirmation grows its probe in chunks and accepts any nonzero frame limit. Every
input-dependent allocation is charged to the reader's `Budget`; exceeding a limit is a
typed error. A full pool is `Step::Backpressure`. The step resumes once output is
released. `BlockingReader` returns it as `Error::Backpressure`. Other step errors
persist until reset.

`probe` names the format a prefix starts, after any ID3v2 tag: native FLAC by its
marker, MPEG audio, ADTS and AC-3 by two frames from the first byte (the second needs
only its header), FLAC without its marker by a frame header the next one numbers on
from. After other bytes, MPEG audio, ADTS and AC-3 need three frames that agree on the
stream, and FLAC a first frame its CRC-16 confirms at the next header. The end of the
prefix is never taken as the end of the stream: one frame, or one and a second header
cut short, is `None`, and the readers, which confirm a first frame by the frame after
it, do not read such a source either.

## Conformance

Packets are compared with FFmpeg 9.0.2's (`ffprobe -show_packets`) and differ only
where FFmpeg:

- delivers a FLAC frame's duration rescaled to the first frame's rate when the rate
  changes, no duration at 768 kHz, and the last frame of a stream with varying block
  sizes under the fixed flag at the previous end;
- merges a damaged FLAC frame with the three after it into one packet without times;
- delivers the bytes before the first FLAC or AC-3 frame as a packet, and ID3v1 at the
  end of FLAC and AC-3 as part of the last packet (this crate keeps them as tags);
- accepts an MPEG audio frame of another version or sample rate, or a header in junk
  that no frame follows;
- reports ADTS positions after junk as if the junk were not there;
- rejects free-format MPEG audio;
- refuses to open a FLAC stream whose STREAMINFO declares a maximum block size below 16
  (a decoder decision; this reader still delivers the frames);
- declares the stream STREAMINFO describes on some inputs with an incorrect metadata
  length. The reader stops on a forbidden block type or truncated metadata before
  declaring the track.

The reviewed differences are in
[reader-differences.json](../../harness/codecs/reader-differences.json). The
[media probe comparison](../../harness/features/media-probe/contract.json) checks
`probe` over four prefix lengths, including ID3v2, marker-less FLAC and prefixes without
a recognised elementary stream. The
[track metadata comparison](../../harness/features/elementary-metadata/contract.json)
checks ADTS and E-AC-3 rates and channel counts against the first physical frame, and
the [wire comparison](../../harness/features/elementary-metadata-wire/contract.json)
original FLAC metadata, seek points, frame headers and tag envelopes. The
[seek comparison](../../harness/codecs/reader-seeks.json) checks each format's
receipt, landing basis, preroll and packets after the landing. Results are in
[docs/status.md](../../docs/status.md).
