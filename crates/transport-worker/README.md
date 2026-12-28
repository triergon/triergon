# transport-worker

Harness worker for the public MPEG-TS PES and access-unit readers. It reads the original
entities before measurement and emits their ordered packet counts, byte counts and
digests; the FFmpeg reference worker uses the same input and operation. It is tooling
(`publish = false`), not part of the library.

## Command line

```text
transport-worker PREFIXfold   FILE SIZE PROGRAM [--dvb|--atsc] [[--discontinuity] ENTITY]...
transport-worker PREFIXbench  FILE ITERATIONS SIZE PROGRAM [--dvb|--atsc] [[--discontinuity] ENTITY]...
transport-worker PREFIXmemory FILE SIZE PROGRAM [--dvb|--atsc] [[--discontinuity] ENTITY]...
```

SIZE is 188 or 192. Use `ts-` for PES packets
([contract](../../harness/features/mpegts-pes/contract.json)) and `ts-au-` for access
units ([contract](../../harness/features/mpegts-access-units/contract.json)). `ts-au-`
also accepts `--dts-core=PID` to read an unlabelled DTS core from that PID in one
entity. `--probe-dts-core` selects descriptor-free DTS core discovery on one TS188
entity with no explicit namespace. `--ignore-pcr-reserved-bits` can follow either
option. A contiguous entity carries
parser state across its boundary; an explicit discontinuity resets it and the final EOF
drains it. Input loading and result serialization are outside the timed loop and the
memory window.

| Prefix | Arguments after the mode's FILE [ITERATIONS] | Operation |
|---|---|---|
| `ts-seek-` | `SIZE PROGRAM PID PTS90 POLICY` (`previous` or `preroll`), then optional `REPEAT_PTS90` and `split=BYTES`, or `epoch=CLOCK:CONFIG epoch-start=BYTES` | a seek, replaying the landing and every following packet through EOF ([picture contract](../../harness/features/mpegts-previous-picture/contract.json)) |
| `ts-audio-seek-` | as `ts-seek-` without the epoch options, with an optional `--dvb` or `--atsc` after PROGRAM | a seek on an ADTS, LOAS, AC-3, MPEG audio or DTS PID ([contract](../../harness/features/mpegts-previous-audio/contract.json)) |
| `ts-free-audio-` | `SIZE PROGRAM PID [layer1-padding]` | free-format MPEG audio frames from the start ([contract](../../harness/features/mpegts-free-audio/contract.json)) |
| `ts-eac3-six-block-` (also `trace`) | `188 PROGRAM --atsc` | six-block ATSC E-AC-3 packet projection ([contract](../../harness/features/mpegts-atsc-eac3-six-block/contract.json)) |
| `ts-dts-hd-` (also `trace`) | `SIZE PROGRAM --dvb` | grouped single-extension DTS-HD against an explicit DTS parser applied to each aligned finite PES |

`ts-au-trace` prints the projected packet fields, original payload and side data
before the fold summary.

## Views worker

With the `views` feature the crate also builds `transport-views-worker`, the candidate
of the features that compare the public views of `triergon-mpegts`. The feature turns on
`reference-trace` of `triergon-mpegts`, which adds the views that only comparisons use;
`transport-worker` is built without it. The views worker has the same three modes, for the
catalogue, PSI and video descriptors (`ts-catalogue-`, `ts-psi-`,
`ts-video-descriptors-`), packet fields (`ts-packets-`), source polling, PES assembly and
observers (`ts-source-`, `ts-pes-assembler-`, `ts-observer-`), fault facts and recovery
(`ts-facts-`, `ts-recovery-`), the reader's views, container events and seeks
(`ts-reader-views-`, `ts-reader-container-`, `ts-epoch-index-seek-`,
`ts-bounded-time-`) and the writer (`ts-mux-`). Each prefix is the `worker_operation` of
one feature under `harness/features/`, such as `ts-psi-` of `ts-psi-readers`.

An operation that meets a library refusal ends its fold with one kind 8 record (the
source, assembler and observer forms put the error's text in it); a failed check of the
worker's own (a span that differs from its carrier, a binding with another scope) ends
the worker with status 2. A trailing `--report-refusal`, which the report adds for a
registered refusal, makes the result line name the refusal's detail as `unsupported`.
