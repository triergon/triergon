# triergon-bitstream

Bit-level primitives shared by the format, framing and codec crates. It sits in the
foundation layer, depends only on `std`, and knows nothing about containers, codecs or
any crate above it. Errors a parser reports stay in that parser: everything here returns
plain values, so a caller chooses its own error type and text.

## Decode loops

`nonzero_prefix_len` counts the bytes before the first zero byte of a slice,
the step a start-code scan repeats.

[`BitReader`] and [`CachedBitReader`] read MSB-first bits of a slice and yield zeros past
what they can reach, so a decoder polls [`Reader::overrun`] at syntax boundaries instead
of branching on every field. They share every method and differ in how they reach the
bits:

- `BitReader` does one unaligned eight-byte load per read and keeps no state. Use it for
  fixed-width fields and short tables, as AC-3 and H.264 do. A load that does not fit in
  the slice reads as zero, so the slice carries eight bytes of padding after its last
  field, and [`Reader::with_end`] says where the fields end.
- `CachedBitReader` keeps eight bytes in a register, so a read is a shift and consecutive
  codewords do not wait for a load. Use it for Huffman codes, as AAC does. It reads every
  byte of the slice and needs no padding.

```rust
use triergon_bitstream::CachedBitReader;

let mut reader = CachedBitReader::new(&[0b1010_1100, 0xff]);
assert_eq!(reader.read(4), 0b1010);
assert_eq!(reader.read_signed(4), -4);
assert_eq!(reader.peek32(), 0xff00_0000);
reader.skip(16);
assert_eq!(reader.read(8), 0);
assert!(reader.overrun());
```

[`RiceReader::rice`] checks the exclusive bit limit for each code. A failed
read leaves the reader at the start of that code. A decoder validating a whole
partition can use [`RiceReader::rice_in_partition`] and call [`RiceReader::past_end`]
once before accepting any of its values.

[`LsbReader`] reads LSB-first fields, as Vorbis I packs them. A read of an
incomplete field returns zero and sets [`LsbReader::overrun`]; a field of more than 32
bits that ends in its high word keeps its low one. [`LsbWindow`] lends its next 32 bits
to a run of short reads, such as consecutive codewords, which then cost a shift and a
mask each.
Position and remaining-bit counts saturate at `usize::MAX`.

`Reader::more_rbsp_data` looks for the stop bit within the reader's logical end,
including the valid high bits of a partial final byte.

## Checked reads

[`BitCursor`] reads MSB-first bits of a slice and fails at its end. Headers and parameter
sets use it, or [`bits_at`] where a parser keeps its own position. Reads and skips
cannot advance beyond the largest representable bit position. Alignment stops at that
limit if the next byte boundary is beyond it. The [`BitSource`] trait adds Exp-Golomb
codes over any such source.

```rust
use triergon_bitstream::{BitCursor, BitError, BitSource};

// 1 | 010 | 011 | 00100 | 00101
let mut bits = BitCursor::new(&[0b1010_0110, 0b0100_0010, 0b1000_0000]);
assert_eq!(bits.ue(), Ok(0));
assert_eq!(bits.read(3), Ok(0b010));
assert_eq!(bits.ue(), Ok(2));
assert_eq!(bits.ue(), Ok(3));
assert_eq!(bits.se(), Ok(-2));
assert_eq!(bits.read(8), Err(BitError::End));
```

[`Rbsp`] is the same trait over a NAL unit payload: it removes emulation prevention bytes
as it reads, so parsing a prefix copies nothing. [`runs`] yields the pieces between
emulation prevention bytes, for a decoder that copies a whole payload into its own buffer.

```rust
use triergon_bitstream::{BitSource, Rbsp};

let mut rbsp = Rbsp::new(&[0, 0, 3, 1]);
assert_eq!(rbsp.read(24), Ok(1));
```

## Arithmetic decoding

[`cabac::Engine`] is the CABAC engine of H.264 and H.265, which differ only in their
binarizations and context tables. A context is one state byte; `decision_unfilled` and
`refill` let a hot loop decode two bins per refill on a local copy of the engine.
`Engine::new` and `restart` refuse an initial offset of 510 or 511 (`InvalidOffset`),
which the specifications forbid. Every decoding process then keeps the offset below the
range, so `bypass_bits(n)` returns at most `n` bits on any input. Choose `FullRegister` or
`WithHeadroom` for the register layout. Both decode every stream the same.

The [CABAC engine comparison](../../harness/features/cabac-engine/contract.json) checks
both layouts against serial arithmetic decoding, including context updates, bypass
reads through 32 bins, offset refusals and cursor values. A capped unary read
leaves every bin after the cap for the next read, as in H.264 §9.3.2.2 and
H.265 §9.3.3.2 with a Rice parameter of zero.

```rust
use triergon_bitstream::cabac::{Engine, InvalidOffset, WithHeadroom, init_state};

let mut state = init_state(0, 64, 26);
let mut engine = Engine::<WithHeadroom>::new(&[0; 16], 0)?;
assert_eq!(engine.decision(&mut state), 1); // the most probable symbol of this context
assert_eq!(engine.bypass(), 0);
assert_eq!(engine.terminate(), 0);
assert_eq!(Engine::<WithHeadroom>::new(&[0xff, 0x80], 0).err(), Some(InvalidOffset));
# Ok::<(), InvalidOffset>(())
```

## Checksums

[`crc`] holds the A/52, FLAC, MPEG-2, EBML and CRC-16/CCITT (DTS-HD header)
checksums. A register accepts a whole message with `of` or
successive slices with `update`. CRC-8, A/52 and CCITT also accept a custom
initial value with `from_register` or `of_seeded`.

```rust
use triergon_bitstream::crc::{Crc16A52, Crc32Ieee, Crc32Mpeg};

// ATSC A/52 frames: a message followed by its CRC leaves a zero register.
let mut frame = b"payload".to_vec();
let crc = Crc16A52::of(&frame);
frame.extend_from_slice(&crc.to_be_bytes());
assert_eq!(Crc16A52::of(&frame), 0);

// MPEG-2 PSI sections, whole or byte by byte.
assert_eq!(Crc32Mpeg::of(b"123456789"), 0x0376_e6e7);
let mut section = Crc32Mpeg::default();
b"123456789".iter().for_each(|&byte| section.update_byte(byte));
assert_eq!(section.remainder(), 0x0376_e6e7);

// EBML CRC-32 elements.
assert_eq!(Crc32Ieee::of(b"123456789"), 0xcbf4_3926);
```

## Conformance

The [CRC comparison](../../harness/features/crc-values/contract.json) checks the MPEG-2, Ogg,
EBML, FLAC, AC-3 and MPEG audio registers against FFmpeg's. It covers whole inputs,
incremental updates across seeded splits and lengths from zero through 64 bytes.

The [bit reader comparison](../../harness/features/bit-readers/contract.json) checks
field values, refusals, positions and overruns against independent MSB, LSB and Rice
models. The [RBSP comparison](../../harness/features/rbsp-unescape/contract.json)
checks strict and lenient output, prevention errors and run boundaries against
the H.264 payload rules.
