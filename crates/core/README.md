# triergon-core

Shared vocabulary for every Triergon format and codec crate: exact rational
time, capacity-accounted byte storage, a poll-based input cursor, resumable
steps, per-step work budgets, one error type and the format-neutral container
model. It is the bottom layer of the workspace and depends only on `std`. Apart
from the `blocking` adapter, which reads a caller's `std::io` source, it performs
no I/O and owns no threads. Of the formats it knows only the opening
signatures that `signature` tells apart: packet boundaries, codec configuration
and clock epochs belong to the format crates built on it.

## Usage

```rust
use std::sync::atomic::AtomicBool;
use triergon_core::{
    Budget, Bytes, InputCursor, InputWindow, Rounding, SourceCapabilities, SourceId, Step,
    Time, TimeBase, WorkBudget,
};

// The caller owns the transport; here it is a byte slice.
let source: &[u8] = &[0x1a, 0x45, 0xdf, 0xa3, 0x01, 0x02];

// One pool charges every live allocation, including caller-retained aliases.
let pool = Budget::new(64 << 20)?;
let caps = SourceCapabilities { length: Some(source.len() as u64), random_access: true };
let mut cursor = InputCursor::new(&pool, SourceId(1), caps, 64 * 1024)?;
let cancel = AtomicBool::new(false);
let mut work = WorkBudget::new(1 << 20);

let mut header = [0u8; 4];
let mut filled = 0;
while filled < header.len() {
    match cursor.read_into(&mut header[filled..], &mut work, &cancel)? {
        Step::Ready(n) => filled += n,                    // n bytes copied
        // Supply 1..=req.maximum bytes at req.offset, or finish at end of source.
        Step::NeedInput(req) => match source.get(usize::try_from(req.offset)?..) {
            Some(rest) if !rest.is_empty() => {
                let bytes = Bytes::copy_from_slice(&pool, &rest[..rest.len().min(req.maximum)])?;
                cursor.provide_owned(InputWindow::new(req.source, req.token, req.offset, bytes)?)?;
            }
            _ => cursor.finish(req.source, req.token)?,
        },
        Step::Yield => work = WorkBudget::new(1 << 20),   // step budget spent; resume later
        Step::End(_) => break,                            // source ended first
    }
}
assert_eq!(header, [0x1a, 0x45, 0xdf, 0xa3]);

let base = TimeBase::new(1, 90_000)?;
let pts = Time::from_i64_ticks(183_003, base);             // exact, reduced
assert_eq!(pts.to_nanoseconds(Rounding::NearestAway)?, 2_033_366_667);
assert_eq!(base.rescale(183_003, TimeBase::MILLISECONDS, Rounding::Floor)?, 2033);
# Ok::<(), Box<dyn std::error::Error>>(())
```

## Exports

| Area | Items |
|---|---|
| Time | `Time` (reduced `i128`/`u128` seconds), `TimeBase` (reduced positive `u64` ratio), `TickScale`, `Rounding` |
| Storage | `Budget`, `Reservation`, `Charged<T>`, `Bytes`, `BytesWriter`, `BudgetVec<T>`, `BudgetVecIntoIter`, `BytesView`, `OwnedInputBytes`, `ByteStorageAddress` |
| Input | `InputCursor`, `InputRequest`, `InputWindow`, `InputToken`, `SourceId`, `SourceCapabilities`, `SourceLocation`, `SourceFailure` |
| Sources | module `source`: `Source` (a caller's transport, polled without blocking), `SourceReader` (drives a container reader), `SourceReply` and `provide_to`, `InputReceiver` (what takes replies: `InputCursor` or a reader), `SourceOwner`, `ByteSource` |
| Source signatures | Module `signature` exposes the EBML and Ogg markers, the opening box type and the three sync bytes for each transport packet spacing. Each caller chooses its accepted boxes, how to resolve ambiguous transport and whether four-byte audio markers request a fifth byte. |
| Steps | `Step<T, B>`, `Backpressure` |
| Blocking I/O | module `blocking`: `Blocking` drives a `ContainerReader` from a `std::io::Read` (and `Seek`) source, `Feed` supplies an `InputCursor`, `SINGLE_SOURCE` identifies the source in a single-source opener, `seekable_capabilities` finds the length |
| Work | `WorkBudget` accounts for bounded steps. `charge` returns a named policy refusal for an insufficient balance. |
| Checked lookup | `checked` provides checked big-endian reads and a floor-midpoint binary search. `ordered_max` selects the right operand on a tie or unordered comparison. |
| Container model | module `container`: `ContainerReader`, `ReaderStep`, `Event`, `PacketInfo`, `TrackInfo`, `TrackId`, `MediaKind`, `CodecId`, `RandomAccess`, `Trim`, seek and colour types |
| Errors | `Error`, `Result`, `Refused<T>` retains a value whose operation failed |

The blocking adapters provide cancellation checks for events, packets and
seek receipts between source calls. A seek that reports a different position
returns `Error::Io(InvalidData)` before accepting bytes. A response whose end
offset exceeds `u64::MAX` returns `Error::Overflow`. `blocking::read_retrying`
retries interrupted reads and returns other I/O errors unchanged.

A validated `BytesView` becomes an owned `Bytes` through `into_bytes()` without
copying, allocating or taking a new charge.

## Behaviour and limits

**Source signatures.** `signature::select_displaced_transport` is an opt-in
fallback for captures with a displaced first packet. It checks at most 580
prefix bytes, looking within the first packet width for three sync bytes at
one spacing, or two when the source ends before the third.

**Time.** `Time` is an exact, always-reduced rational number of seconds. Unknown
time is `Option<Time>`; no value is a sentinel. `checked_add`/`checked_sub`
reduce before range checks, so a wide intermediate alone never rejects a valid
result, and nothing allocates. Rounded views (`to_ticks`, `to_i64_ticks`,
`to_nanoseconds`, `TimeBase::rescale`) take an explicit `Rounding`:
`TowardZero`, `AwayFromZero`, `Floor`, `Ceil` or `NearestAway`. Results that do
not fit return `Error::Overflow`; a zero timebase or denominator is `Invalid`.
`TimeBase` provides constants for millisecond, microsecond and nanosecond clocks.
`TimeBase::ticks_before` compares a source clock tick with an exact `Time`
without rounding either operand.

**Budget and storage.** `Budget::new(limit)` creates one accounting pool; clones share
it, and its limit includes its own control block (`Budget::control_storage_bytes()`).
Every owned allocation holds a `Reservation` until it drops; a `Reservation` held apart
from its storage covers output a caller owns, such as a decoder's output frame
(`resize_to` charges before it grows). `Bytes` is an immutable shared span: slices and
clones share one backing allocation, and every alias keeps the whole capacity charged.
`BudgetVec<T>` is the charged mutable vector and `BytesWriter` a writer filled in place
across steps; growth charges old and new buffers together, and a refused charge returns
the original value unchanged. `BudgetVecIntoIter::reclaim()` and `Bytes::try_reclaim()`
hand an allocation back as an empty `BudgetVec` for reuse without allocating.
`OwnedInputBytes` adopts a caller `Vec<u8>` as immutable input. `used()` and `peak()`
report requested capacity, not RSS or allocator overhead.

[`Error`](src/error.rs) is a class with its detail:

| Class | At fault | Can the same call succeed later? |
|---|---|---|
| `Invalid`, `Truncated`, `Unsupported`, `Overflow` | the media | no |
| `Misuse`, `StaleGeneration`, `StaleRequest`, `ForeignPool`, `SourceMismatch` | the calling code | no; correct the call |
| `Limit` (bytes, with request and maximum), `Policy` (a named bound in another unit) | a configured bound | only with a larger bound |
| `Backpressure` | pool capacity now in use | yes, after charges are released |
| `Allocation`, `Transport`, `Io`, `Cancelled` | the environment | perhaps |
| `Closed` | an earlier failure or close | no |
| `Internal` | this library | no; it is a defect |

`Error::require(condition, "what")` checks a documented precondition and returns
`Misuse`. Readers can surface `Backpressure` as `Step::Backpressure`.

**Input cursor.** `InputCursor` holds at most one supplied window at a time
(at most `maximum_window` bytes, or 12 inline bytes via `provide_inline`
without a heap owner). Offsets are checked `u64`. A window is accepted only at
the requested offset and with the current `InputToken`. A token is copyable
and still binds the pool, parser generation and range request. A mismatch returns
`StaleGeneration`, `StaleRequest`, `ForeignPool` or `SourceMismatch` and leaves
the cursor unchanged. A short or empty response is starvation, never EOF: end of
source is the separate `finish` call, after which reads return
`Step::End(SourceLocation)`. A known-length source that ends early is a sticky
`Truncated`. `fail` records a sticky `Transport` or `Cancelled` failure.

`end_location` queries the confirmed, consumed end. Use `read_nonempty` for a
nonzero transfer and `take_buffered` for an exact, allocation-free span of shared
input. `BudgetVec::extend_reserved` appends within a reservation without growing it.

| Transition | Generation | Effect |
|---|---|---|
| `request_range(offset)` | kept | internal metadata/index jump; outstanding requests become stale |
| `request_range_reusing_window(offset)` | kept | internal jump that retains the current shared window if it covers the offset |
| `reset(offset)` | new | logical seek or recovery; the parser resets its own state too |
| `continue_source(id, caps)` | kept | next entity of the same logical stream (playlist segment) |

Reads come in four forms: `read_into` (copy into a slice), `read_append` (copy into a
`BudgetVec<u8>`), `read_discard` (skip without copy) and `read_span` (zero-copy `Bytes`
alias of the window); `buffered()` peeks without consuming. A read that yields, starves
or hits backpressure keeps its position, so the caller retries the same call.

**Work and cancellation.** Every read charges one `WorkBudget` unit per byte.
Format crates also charge parsing, decompression, indexing and pixel work before
doing it; an exhausted budget returns `Step::Yield` (or the format's equivalent)
at a resumable point. Cancellation is an `&AtomicBool` checked at every read;
once observed it is sticky until `reset`.

**Steps.** `Step<T, B = Infallible>` is the outcome of one bounded unit of
resumable work: `Ready(T)`, `NeedInput(InputRequest)`, `Yield` (work budget
spent), `Backpressure(B)` or `End(SourceLocation)` (end of this source entity; a
playlist or transport parser decides whether it is also the logical end). `B` is
the backpressure payload. Operations that retain no output storage, such as cursor
reads and most framers, keep the uninhabited default, so callers match without a
backpressure arm. Readers that own output storage return `Step<T, Backpressure>`;
`Backpressure { requested, available }` reports the requested bytes and the pool's
current free capacity. A retry may succeed when enough charges are released.

## Container model

`triergon_core::container` is the vocabulary every container reader shares.
Readers keep their own rich packet and track types and expose them through views,
so nothing is converted or copied per packet and format detail stays on the format
type.

| Item | Meaning |
|---|---|
| `ContainerReader` | The resumable reader interface: `reset`, `step`, `request_seek`, `track_count`, `track`, `capabilities`. Associated types `Packet: PacketInfo`, `Track: TrackInfo + ?Sized`, `Other` |
| `ReaderStep<R>` | What `step` returns: `Step<Event<R::Packet, R::Other>, Backpressure>` |
| `Event<P, X>` | `Packet(P)`, `Seek(SeekReceipt)` or `Other(X)` (configuration, documents, structure) |
| `PacketInfo` | `track`, `payload`, `time_base`, `pts`, `dts`, `duration` (ticks in `time_base`), `random_access`, `trim`, and `pts_time` as exact `Time` |
| `TrackInfo` | `id`, `kind`, `codec_tag` (the container's own identifier, unnormalised), `codec` (the `CodecId` the reader identifies from it), `configuration` (codec configuration bytes), `language`, `default_track`, `forced`, `colour` |
| `TrackId` | Matroska TrackNumber, ISO BMFF track_ID or MPEG-TS elementary PID |
| `MediaKind`, `RandomAccess`, `Trim` | `Video`/`Audio`/`Subtitle`/`Data`/`Unknown`; `Sync`/`NotSync`/`Unknown`; samples to discard at start and end |
| `SeekRequest`, `SeekPolicy` | track, target `Time`, `PreviousRandomAccess` or `PlaybackPreroll` |
| `SeekReceipt`, `SeekMethod` | `requested`, `landing`, `discard_until`, `scanned_bytes`, `replays_from_start`; `Index`, `BoundedScan` or `Restart` |
| `ColourDescription` | ITU-T H.273 primaries, transfer, matrix and `ColourRange`, chroma siting, `MasteringDisplay` (SMPTE ST 2086), `ContentLight` (CTA-861.3) |
| `Sourced<T>`, `Origin` | a value with its provenance: `Container`, `Bitstream` or `SpecificationDefault` |

Packet adapters can carry a `PacketScope` with the source, pool, input generation
and delivery epoch, and a `Delivery` decision that distinguishes preroll, selected
output and packets of an unselected track.

A `ContainerReader` implements `source::InputReceiver`. Import that trait to call
`provide`, `finish` or `fail` directly on a concrete reader. A `SourceReply`
can answer any reader through `provide_to`.

Every implementation follows the same rules: no fabricated values (`None` or
`RandomAccess::Unknown` unless the source or a documented rule supplies them), no
sentinels, and specification defaults only with `Origin::SpecificationDefault`.
`dts` is `None` where the container carries no decode time. H.273 codes stay
numeric, and a conflict between container and bitstream colour is reported as two
descriptions, never resolved. Readers are concrete types used through generics or
one closed enum; there is no registry and no dynamic dispatch on the packet path
(`Track` may be `dyn TrackInfo` for a closed enum). Implementations:
`triergon_matroska::Reader`, `triergon_isobmff::Reader`,
`triergon_mpegts::Reader`, `triergon_ogg::Reader`, `triergon_elementary::Reader` and
the facade's `triergon::AnyReader`. The
semantic contract is described in
[docs/architecture.md](../../docs/architecture.md#container-contract).

## Conformance

The arithmetic follows exact rational semantics; there is no external specification.
`cargo xtask core-time` compares the time arithmetic with an independent Python
`fractions.Fraction` oracle. The
[reader protocol comparison](../../harness/features/core-reader-protocol/contract.json)
checks input windows, refusals and restart transitions, checks `Feed` against the source
bytes, and compares the packets, clocks, failures and seeks of `Blocking` over an ADTS
reader. The [facade lifecycle comparison](../../harness/features/facade-source-control/contract.json)
checks the `ContainerReader` failure and reset contract in four container readers, and
the [source signature comparison](../../harness/features/source-signatures/contract.json)
checks caller-selected box types, Ogg recognition, both transport tie policies and
exact prefix requests against independent wire-field and policy observations. The gates
are in [docs/quality.md](../../docs/quality.md).
