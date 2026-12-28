# Quality: reference, gates and harness

Every module is measured against a pinned reference implementation doing the same
work: FFmpeg for containers, framing, subtitle decoding, codecs and capture, FreeType
for font tables and outlines, HarfBuzz and FriBidi for shaping and bidi, and libass
for rasterising and subtitle rendering. The gates and measurement rules below are the
same for every reference. A module is complete only when it passes all three gates on
every case in its corpus. Results are in [status](status.md).

## Gates

| Gate | Requirement |
|---|---|
| Parity | Every declared feature matches the reference on every required case. Missing inputs, crashes, unsupported declared cases and unexplained differences are failures, never omitted rows. |
| Runtime | `T_triergon / T_reference` at most **1.00** per case, using the upper bound of a paired 95% confidence interval ([early stop](#early-stop)). The optimisation target is **0.80**. Both values are defined in [`harness/policy.json`](../harness/policy.json) and nowhere else; `cargo xtask check` keeps this line and every status row in step with it. |
| Memory | Peak live heap and total resident peak RSS both strictly lower than the reference, each at the upper bound of a paired 95% interval ([early stop](#early-stop)). RSS growth from the start of the operation is reported separately when every pair has positive growth bounds. |

The work compared must be identical: the same selection, the same packets, the same
output. A gate is never passed by narrowing the work, dropping slow cases or weakening a
comparison. A failed result stays recorded against the exact source and binaries that
produced it. The reference is the compatibility reference, not the specification:
a disagreement is investigated against the standard and registered as the section
[when a result differs](#when-a-result-differs) describes.

## Feature contracts

A feature is one comparison: `harness/features/<feature>/contract.json` says what is
compared and how, and `corpus.json` beside it lists the cases, each with its input file,
SHA-256, `rights` and expected result. The contract names:

- the work: `operation`, and `contract`, the sentences that state what is compared;
- the two sides: `candidate`, the Triergon worker binary, which takes one input per
  operation through the `worker_operation` prefix (`PREFIXfold`, `PREFIXbench`,
  `PREFIXmemory`), and either a `reference` worker or an `oracle`, an independent model
  whose rows `cargo xtask oracle-compare` compares with the candidate's trace;
- the gate: `gate` is `"required"` (run by `cargo xtask check`), `"on-demand"` or
  `"diagnostic"`; `"runner": "cargo xtask report"` puts the feature in the gate plan,
  which takes the features other commands gate from `xtask/src/gate/plan.rs`;
  `required_profiles` and `required_targets` name the case profiles and the targets
  every case must pass on;
- the measurement: `iterations`, `minimum_pairs`, `confidence`, `timeout_seconds` (1 to
  3600, default 30) for one worker run and `parity_timeout_seconds` for the untimed
  parity runs; `measurement_reference` names the uninstrumented build an
  [instrumented reference](#reference-and-corpus) is timed against;
- `corpus_directory`, the input directory when the manifest omits one.

`cargo xtask check-design` checks every contract.

**Generated manifests and pins.** The font, shaping, rasterising and ASS features commit
no case rows: `cargo xtask fonts|shape|raster|ass manifest` generates them and takes each
case's expected work from `harness/features/<feature>/pins.json`, the reference's folds.
Re-record pins with `COMMAND manifest --record` after `build-workers`, never by hand.
With `"pinned_per_target": true` the file holds a fold per target (`unpinned_targets`
lists exceptions with a reason), and `--record --target TRIPLE --reference-worker PATH`
records another target's; `--record-candidate FEATURE --target TRIPLE --candidate-worker
PATH` records the candidate folds of listed cases. Subtitle manifests are recorded and
checked by `cargo xtask subtitle-fixtures` ([subtitle worker
guide](../crates/subtitle-worker/README.md#recording-and-verifying-subtitle-fixtures)).

**Views contracts.** Both workers take the same operation prefix, arguments and numbered
records unless the contract declares `reference_worker_operation`. After building the
named workers, record the manifest and compare:

```sh
cargo xtask framing-views manifest --record harness/features/FEATURE/contract.json
cargo xtask report --contract harness/features/FEATURE/contract.json \
    --manifest harness/features/FEATURE/corpus.json --output OUT
```

`--cases ID ...` records selected cases. `harness/view-corpora/generate.py FEATURE
--check` compares the rows of the probe grids with the recorded corpus.

**Input rights.** A case is measured only when its `rights` are `authored-synthetic`,
`reviewed-licence` with a `licence` under which a reviewed input manifest
(`harness/fonts/corpus.json`) records the file's hash, or `fetched-not-redistributed`
for an upstream regression sample (or a local remux of one) whose hash
`harness/fate/samples.json` records. Any other case fails as `rights-unreviewed`.

## When a result differs

A case whose result differs from its pin, a refusal, a bound that fails and a bound not
yet measured each fail the step until the difference is fixed or listed in the feature's
registry: the lists of its contract below. `report` and `grade` check every entry against
the run, so an entry must stay true. Only a refusal the specification justifies counts
toward acceptance; every other entry withholds acceptance of its feature until it is
gone. An entry lists the case ids it covers; with `targets` it applies on those of the
contract's `required_targets` only, and its cases must pass elsewhere.

| The difference | List | An entry states, one line each |
|---|---|---|
| Our defect, not yet fixed | `open_cases` | `id`, the `requirement` (one of the contract's `pending_module_requirements`) |
| The input is valid, and the crate README lists the feature as not implemented | `open_unimplemented` | the `feature`, the README section that lists it (`documented`), the `clause` that defines it, both observed results (`candidate`, `reference`), optionally the `detail` the candidate names |
| The reference departs from the specification, and Triergon keeps to it | `open_deviations` | the decided `reading`, the specification `clause`, both observed results (`candidate`, `reference`), optionally the `compat` policy a consumer needing the reference's result would use |
| No standard decides, and Triergon's rule differs from the reference's | `open_policies` | the `policy` at issue, the clauses that define the syntax and leave it open (`undecided`), our `rule`, where the crate states it (`documented`), the `reference_rule` as observed, and `compat` |
| A clause forbids the input or lets a reader refuse it, and Triergon refuses | `open_refusals` | the `reason`, the `clause`, the error `class` and the `detail` the candidate names |
| A runtime, heap or total RSS bound fails | `open_bounds` | `bound` (`runtime`, `heap` or `total_rss`), `cases`, the measured `cause` |
| A bound is not yet measured | `open_unmeasured` | `bound`, `cases`, `cause` |

- **Choosing the list.** A deviation needs a clause that says what its reading claims.
  Where the clause only defines the syntax and the two sides recover, select or project
  by rules of their own, the difference is a policy, and its rule is stated in the crate's
  README. A rule consumers depend on in the reference's form belongs in `compat`
  ([architecture](architecture.md#reference-compatible-behaviour)), and its cases are
  open cases until it exists. A refusal of valid input is a feature not implemented when
  the README states the limit, and an open case otherwise. A case with two causes is
  listed once in each of their lists.
- **What an entry cites.** `documented` names a section of a crate README, with a
  `states` phrase that appears in it, or a public item
  (`triergon_core::signature::select`). `compat` is optional for a deviation and required
  for a policy: it names the `compat::` item or the `triergon_…` setting that gives the
  reference's rule, or begins `none: ` and says why the crate offers none, naming no
  item. `cargo xtask check-design` fails on a section, phrase or item that does not
  exist, including the API names in an entry's other statements.
- **Pins.** A listed case pins both sides: the reference's fold as `expected` and the
  candidate's as `candidate_expected` (`expected_by_target` and
  `candidate_expected_by_target` where a contract pins per target), written by the
  recorder. The step passes only while both workers finish, each gives its pin and the
  two differ (`listed`). Anything else fails it (`listed-changed`, `listed-run-failed`,
  `listed-unpinned`), and so does a listed case that passes, so the lists only shrink.
  `open_unpinned` (`cases`, `cause`, optional `targets`) registers a candidate pin that
  can only be recorded on a host not at hand. A candidate fold with
  `refusal_diagnostics` also pins the class and detail of each recorded error.
- **Refusals.** A justified refusal pins what Triergon does and nothing of the
  reference, which is not run: its row carries `candidate_expected`, the fold up to the
  refusal, and no `expected`. The report requires the candidate to name exactly `detail`:
  the detail of an `Unsupported` error, or the whole text of an error of another class
  (`invalid data: …`), in its result line, or in its trace with `"evidence": "trace"`.
  `class` is `invalid`, `truncated`, `unsupported`, `limit` or `policy`. A refusal is
  never timed or measured. An unimplemented feature, or a policy whose rule is to refuse,
  may name its `detail` too; with `"not_comparable": true`, for a feature the reference
  does not implement either, it pins the candidate alone. Where both sides refuse an
  input, the ISO BMFF suites list it under `required_refusals`.
- **Bounds.** `grade` fails a case whose runtime bound is above the ceiling, whose heap
  or total RSS bound is not below 1, or whose measurement is not valid. A bound in
  `open_bounds` fails as `open as listed` without failing the step. A bound in
  `open_unmeasured` is not collected, and the status page shows the row as unmeasured.
- **Codecs and seeks.** The manifests and workload lists under `harness/codecs/` use the
  same lists with entry fields of their own, pinned in
  [open-pins.json](../harness/codecs/open-pins.json); `open_workloads` names a workload
  whose bound does not hold. Reader differences are in `reader-differences.json` there.
  The facade's container seeks pin both sides in
  [container-pins.json](../harness/features/facade-seek/container-pins.json), and each
  entry declares the kinds of `differences` its cases show.
- **Public features without a comparison.** [`harness/not-compared.json`](../harness/not-compared.json)
  lists, per library crate, each public feature no gated comparison compares directly,
  how near it comes to one and what a comparison would need.

[`harness/gate-exceptions.json`](../harness/gate-exceptions.json) counts what each gate
requires and every exception to it. `cargo xtask check-design` counts them again, so a
change that adds an exception or drops a requirement changes that file in the same
commit. The [status page](status.md#listed-differences) shows the counts per comparison.

## Reference and corpus

- **Pinned downloads.** Reference sources and corpus files are fixed by their SHA-256.
  With `TRIERGON_DOWNLOAD_CACHE` set, verified downloads are kept there and reused.
- **Reference builds.** Each prepare command builds its reference from a hash-checked
  source, records flags, compiler and library hashes in `build.json`, and keys the build
  by everything it depends on. A build whose key matches is kept, one packed in
  `.research/reference-cache` is unpacked, and only a miss builds; `cargo xtask
  references` moves packs to and from the archive. `cargo xtask build-workers` then links
  the reference workers (`harness/reference*.h`) of every prepared build.

  | Reference | Prepare | Builds | Features |
  |---|---|---|---|
  | FFmpeg git `d32b387f` (9.0 branch) | `prepare-ffmpeg --profile P` | `matroska` (container harness), `formats` (MOV, TS, HLS segments, playback; 12 demuxers), `framing-views` (codec configuration and parser views), `video` (Matroska with the H.264 and HEVC decoders), `transport-dts` (MPEG-TS demuxer and DTS parser), `transport-mpeg-video` (MPEG-TS demuxer and MPEG-1/2 video parser), `subtitles` (PGS, DVB, DVD, closed-caption and teletext decoders, with libzvbi 0.2.46) | containers, framing, playback, [DTS transport](../harness/features/mpegts-dts-core/contract.json), [MPEG picture carriage](../harness/features/mpegts-mpeg-video/contract.json), subtitles |
  | FFmpeg 9.0.2 release | `prepare-ffmpeg --profile P` | `decode` (its `ffmpeg` and `ffprobe` also decode capture output), `capture` (gating), `capture-small`; the capture builds link FFmpeg's libraries into the worker so the observer audits them | codecs, capture |
  | mpg123 1.33.7 | `prepare-mpg123` | static | MPEG-TS free-format audio |
  | FreeType 2.15.0 | `fonts prepare` | static, no optional dependencies | `font-outlines`, `font-hinting-none`, `font-hinting-default`; `font-hinting-modes` on demand |
  | FriBidi 1.0.17, HarfBuzz 14.6.0 | `shape prepare` | static, HarfBuzz from its amalgamation, `-O2 -ffp-contract=off` | `shape-libass`, `shape-text`, `shape-bidi`, `shape-simple`, `shape-unicode`, `shape-extents`; `shape-text-all` on demand |
  | libass 0.17.5 | `raster prepare` (`ass prepare` is the same) | static, against the builds above, `--disable-fontconfig --disable-coretext --disable-directwrite --disable-libunibreak --disable-require-system-font-provider`, `-O2 -ffp-contract=off -ftrivial-auto-var-init=zero` | `raster-glyphs`, `raster-outlines`, `raster-bitmaps`, `ass-parse-scripts`, `ass-parse-chunks`, `ass-parse-events`, `ass-render`, `ass-parse-host`, `ass-render-host`; `raster-sweep` on demand; `raster-simd` diagnostic |

  Acceptance of the shaper rests on `shape-libass`, `shape-bidi`, `shape-simple` and
  `shape-unicode`.
- **Instrumented references are never measured.** The `subtitles` worker wraps the C
  calls whose result can differ between targets for the same arguments, and the ASS
  reference compiles libass's rendering, drawing and parsing sources into itself with
  checks of its own. Their features name an uninstrumented `measurement_reference`
  (`ffmpeg-subtitles-plain-native`, `libass-player-native`), a build of the same pinned
  libraries, and runtime or memory against an instrumented reference is refused.
- **Results C leaves to the target.** The instrumented references flag a case that
  reached such a result. A flagged case fails every feature not pinned per target and
  belongs in one that is (`subtitle-dvd-host`, `ass-parse-host`, `ass-render-host`).
- **libass configuration.** The rasterising and rendering references use libass's plain
  C bitmap engine on every host, as libass runs on 32-bit ARMv7; `raster-simd` compares
  the host's own SIMD engine with those pins. Zeroed automatic variables give the value
  both targets agree with where the pinned source reads one uninitialised. `ass-render`
  renders as a player embeds libass (attached fonts, no system font provider, no hinting,
  caches of 1000 glyphs and 24 MiB), timed from the configured renderer to the last
  frame. The rasterising features are timed against a build without
  `-ftrivial-auto-var-init`, with libass's per-run cache reset outside the clock.
- **Font probes.** TrueType behaviour no specification settles is established by probes:
  `harness/fonts/probes/*.probe` describe small faces, `cargo xtask fonts probe` loads
  them through both workers, and each `.dump` records the reference's load on 32-bit
  ARMv7.
- **Corpus.** `cargo xtask fixtures` writes small authored streams, identical across
  encoder versions. `cargo xtask fetch-vectors` and `fonts fetch` fetch larger vectors
  and fonts by hash. FATE identities are indexed as data (`harness/fate/index.json`); a
  FATE name is not a test until its input, operation and expected result are mapped and
  run.

## Correctness by module family

| Family | Compared |
|---|---|
| Time | `cargo xtask core-time` compares exact rational arithmetic, rounding, overflow, signed extremes and wide arithmetic against independent Python integer and Fraction results in debug and release builds. Workspace tests also cover 32-bit narrowing. |
| Demux | Track identity and configuration; payload hashes in per-track decode order; signed PTS, DTS, duration and trim; random-access facts; side data, metadata, attachments and chapters |
| Seek | Landing point, preceding random-access point, preroll and the packets that follow; fresh, repeated, backward and after-EOF seeks; missing indexes; changing input windows; cancellation |
| Packet framing | Equivalent access units after documented framing normalisation; configuration and payload preserved |
| Subtitles | Exact cue timing, text and flags; normalised bitmap rectangles, palettes and alpha |
| Decoders | Exact output where the standard guarantees it; otherwise predeclared per-format numeric tolerances |
| Encoders | Standards compliance, independent decode, quality at equal bitrate, throughput and memory |

## Harness

The harness runs the same operation through a Triergon worker and a reference worker and
compares canonical output. Workers speak one line protocol with `trace`, `bench` and
`memory` modes ([triergon-harness-protocol](../crates/harness-protocol/README.md)).

```sh
cargo xtask prepare-check   # build the pinned references, fixtures and workers
cargo xtask check           # every part below
cargo xtask report --contract harness/features/FEATURE/contract.json --output OUT
                            # one comparison; --benchmark and --memory measure it
cargo xtask help            # every command
```

`cargo xtask check PART` runs one part, after `cargo xtask prepare-check PART` prepares
what it reads: `lint` (format, lints, rustdoc and the repository checks), `test` (the
workspace tests), `variants` (the reference-trace tests, the release build, the nightly
SIMD tests and the core time oracle) and `parity` (the worker tests, the required
comparisons, the fuzz smoke rounds and the link orders). `parity` fails on any case that
neither passes nor differs exactly as its contract lists. It reports, without failing, a
case whose input only the gate hosts hold and one with no pin for a target the gate does
not run on.

[CI](../.github/workflows/check.yml) runs `lint`, `test` and `variants` as a job each.
For `parity` one job builds the references and workers, and eight shards (`check parity
--shard I/8`) each compare a disjoint share of the contracts with them, on x86_64; the
[gate](#running-the-gates) runs the comparisons on its own targets. Another job checks
every crate for 32-bit ARMv7, which evaluates the compile-time size bounds, and runs the
tests of `triergon-framing`, `triergon-isobmff` and `triergon-mpegts`, which pin storage
sizes, under QEMU. A pull request that changes only files the
documentation checks read ([tools/ci-scope.py](../tools/ci-scope.py)) runs `cargo xtask
check docs` instead.

Memory is measured under the native observers (`harness/allocations*.c`), which count
the C heap calls. On Linux a worker is measured only if every allocation entry
point it and its libraries import is counted, guarded or accounted for (`cargo xtask
memory-admission`). Inside the operation the observer admits read-only file mappings,
counted in total RSS; any other mapping voids the measurement.

`cargo xtask grade TIMING MEMORY --contract F --manifest F --output DIR` joins a timing
and a memory report and recomputes the bounds from their raw paired samples. Both must
hold every case with identical parity, inputs, contract, workers, source graphs, compiler
settings and instrumentation. Timing requires the RSS kernel module unloaded throughout;
kernel-backed memory follows the [kernel proof workflow](../harness/rss-bound/README.md)
after it.

## Measuring performance

- **Gate build.** Gate results come from workers compiled by the toolchain in
  `rust-toolchain.toml` with no extra compiler configuration; `build-workers` and the
  grader refuse any other. One exception is pinned: `codec-aac-worker` and the AAC decode
  example are built by the dated nightly (`NIGHTLY`) with the decoder's `simd` feature,
  because on 32-bit ARM its SBR QMF banks need explicit `std::simd`. A
  `--comparison-build` is for comparisons only, never a gate result.
- **Link policy** (`static-toolchain-runtime-trained-order-v1`). On GNU/Linux each side
  links its toolchain's runtime support libraries statically: `libgcc_eh` for the Rust
  workers; libgcc, libstdc++ and libatomic for the C and C++ references. libc with libm
  and third-party libraries such as zlib stay shared on both sides. Elsewhere both sides
  link as their toolchains do.
- **Entry point.** Every Rust worker enters through C's `main`, as the C references do,
  so a measurement leaves out the Rust runtime's start-up. That entry point, calling the
  safe [`triergon_worker_entry::enter`](../crates/worker-entry), is each worker binary's
  one allowed `unsafe` attribute.
- **Paired runner.** `report`, `external-vector`, `codecs time` and `capture qualify`
  time through one runner. It holds the host-wide benchmark lock, checks one warm-up of
  each worker, proves the RSS kernel module absent, and retries a contaminated session
  up to twice on the next seeds, keeping the rejected attempts.
- **Samples.** A sample is one worker run of the declared iterations, timed in-process
  from the first iteration to the last. Use 30 or more randomised A/B pairs per case
  after warm-up, keep every raw sample, and report p50, p95 and the confidence bound per
  case; an aggregate never hides a failing case.
- **Equivalent work.** For demuxing the timed operation is open, probe, the required
  reads and packet production for the same selection; process startup and serialisation
  are outside it.
- **Isolation.** Measure on an isolated machine. Never time while compiling, fuzzing or
  running another benchmark. On Linux a timing session refuses to start unless the
  process may use exactly one CPU (`taskset -c CPU`). Allocation tracking and timing are
  separate runs.
- **Executables.** Timing and memory measure freshly written copies of both workers at
  paths of equal length. Before every Linux memory run both copies' cached pages are
  dropped, and a failed eviction fails the run.
- **Comparing revisions.** Build both on the same machine and run `cargo xtask report
  --benchmark --baseline-worker W` from the changed tree, `W` being the same worker from
  the base tree. Such a report is never an acceptance run.
- **Instruction count first.** `cargo xtask count CANDIDATE REFERENCE ARGUMENT...` runs
  both workers under `perf stat` and fails when user-mode instructions rise more than
  0.25%. Passing it says nothing about speed; the timing pass decides.
- **Quick check.** A change not meant to affect speed runs `cargo xtask same-code` on
  both workers, then one round of 30 pairs against a main build for every contract the
  change reaches, graded by `cargo xtask screen`, which flags a case above 1.5% or a
  group median above 0.75%. A flagged case with unchanged functions and instruction
  counts is function placement. A screen never replaces a recorded result.
- **Targets and hosts.** Qualification runs natively on AArch64 Linux and on 32-bit
  ARMv7 Linux in an armhf user space ([below](#32-bit-armv7)); results on one platform
  do not establish another. Both targets qualify on one host class, the AWS c6g.4xlarge
  (Graviton2, 16 vCPUs, 32 GiB), and runtime from another class is not comparable.

### Trained link order

On GNU/Linux a Rust worker with a trained order for the target is linked by the pinned
toolchain's `lld` with the functions its order lists first, then every other function in
module order, so its result reflects the linker, the module order and the trained order
together. Other workers and every reference link as above. `cargo xtask link-order train`
records `harness/link-order/TARGET/WORKER.txt` from the functions each operation of
`harness/link-order/training.json` first runs under QEMU, after `link-order separate`
checks that no training file is a gate input. `build-workers` fails when a worker holds
fewer than 95% of its order's names, and `report` and `grade` refuse a build whose
workers disagree with the committed orders.

A program that depends on these crates matches the gate results only with the release
profile in the [README](../README.md#build-settings) and, on GNU/Linux, the playback
worker's order. Link once, write the ordering file for that binary, then link again with
it. With `TRIERGON` the checkout and `TARGET` `aarch64-unknown-linux-gnu` or
`thumbv7neon-unknown-linux-gnueabihf`, from your project's directory (a cross build puts
the binary under `target/$TARGET/release` instead):

```sh
LLD="-C link-arg=-B$(rustc --print sysroot)/lib/rustlib/$(rustc -vV | sed -n 's/^host: //p')/bin/gcc-ld -C link-arg=-fuse-ld=lld"
cargo rustc --release --bin PLAYER -- $LLD
(cd "$TRIERGON" && cargo xtask link-order "$OLDPWD/target/release/PLAYER" "$OLDPWD/order.txt" \
    --trained "harness/link-order/$TARGET/playback-worker.txt")
cargo rustc --release --bin PLAYER -- $LLD -C link-arg=-Wl,--symbol-ordering-file=$PWD/order.txt -C link-arg=-Wl,--no-warn-symbol-ordering
```

### Running the gates

`cargo xtask gate` holds the full gate as one plan of items, each the work for one
measured thing: a feature's timing, memory and grade, a suite, a codec workload list, a
capture case, the `checked` and release tests, a comparison family. Both targets run
every item. `cargo xtask gate plan --shards N` splits the items into N shards, one per
host.

`--items NAME,...`, given to every gate command of a run, narrows the plan; `gate
summary` then writes `"partial": true`. A change that reaches a few items gates them
alone, one host per target, from a checkout at its head:

```sh
tools/gate-aws.sh run aarch64 1 HEAD .research/gate-aarch64 --items matroska-startup-seek,matroska-audio-clocks
tools/gate-aws.sh run armv7 1 HEAD .research/gate-armv7 --items matroska-startup-seek,matroska-audio-clocks
```

A change reaches the items whose contract, corpus or inputs it changes and those whose
workers link a crate it changes (`cargo tree -i CRATE`).

A step that exits 0 with a case it did not measure fails, unless the contract lists that
bound in `open_unmeasured`. The codec gates fail on a workload whose bound does not hold
unless the list's `open_workloads` names it.

Prepare every reference first, in this order (libass links the FreeType, FriBidi and
HarfBuzz builds):

```sh
for profile in matroska formats framing-views transport-dts transport-mpeg-video video subtitles decode capture capture-small; do
    cargo xtask prepare-ffmpeg --jobs 8 --profile "$profile"
done
cargo xtask prepare-mpg123 --jobs 8
cargo xtask fonts prepare --jobs 8
cargo xtask shape prepare --jobs 8
cargo xtask ass prepare --jobs 8      # the libass build, as raster prepare makes it
cargo xtask build-workers --all-references
```

On one host, a shard's run is:

1. `tools/gate-host.sh ready I/N`: the prepare commands, `build-workers
   --all-references`, `cargo xtask gate preflight`, which checks workers, references,
   inputs and the [RSS module review](../harness/rss-bound/README.md#proof) and prints
   every failure at once, and one trial proof.
2. `tools/gate-host.sh run I/N OUT`: the parity steps, then timing alone on one CPU with
   the module unloaded; then the kernel proof, the workers rebuilt with it, memory on
   the remaining CPUs, and the grades with the module loaded.

Never time while memory, a build or anything else runs on the host. `cargo xtask gate
summary --output FILE DIR...` joins the shards into one result; it fails when a planned
step did not run exactly once, a step failed, or the shards measured different sources
or timing builds.

#### Early stop

A gate timing session may end after 20 of its 30 pairs, taken as two blocks of ten, when
every ratio `T_triergon / T_reference` of the second block and at least eight of the
first lie strictly below the ceiling and the lag-1 autocorrelation of the 20 ratios is at
most 0.42. A memory collection stops only when its peak heap and total resident ratios
each meet the same conditions under 1. Otherwise all 30 pairs run and the paired
bootstrap grades them. A stopped session records the rule (`early_stop`) and, as its
interval, the median of its 20 ratios bounded by their 3rd and 18th smallest. Packet
framing, comparisons with another build and gate runs with `--no-early-stop` collect
every pair. The rule is a sign test that keeps the one-sided 5% false-pass guarantee of a
95% bound for independent pairs (evidence sets `gate-early-stop-two-blocks`,
`gate-early-stop-runs-aarch64` and `gate-early-stop-runs-armv7`).

#### Memory in parallel

Memory collections run side by side, one slot per CPU the process may use (at most 32),
each slot's thread pinned to its CPU and measuring one case at a time from its own copies
of the worker executables. Cases that read a common file run in the same slot one after
another. The reference's memory is measured afresh in every pair. Parallel and serial
collections of the same worker bytes give the same verdicts (evidence sets
`gate-reference-memory-cross-host`, `gate-parallel-memory-*`, `gate-run-*-c82b4452-*` and
`gate-run-*-f7b1d8eb-*`). `preflight --kernel` refuses a host with less than 30 GiB of
`MemTotal`, because on smaller hosts another task's update of a worker's resident
counters can void pairs ([kernel bound](../harness/rss-bound/README.md#what-it-measures)).

#### Reuse

Every gate command derives a key before it measures and writes it, with its exit status,
to `gate-result.json`. The key covers everything that can change the result: the command,
cases, worker and library bytes, observer, build identity, tool sources and versions,
policy, target and host class. When a kept [evidence](#evidence) set lists a result with
the same key, the command takes it instead of measuring and names it as `reused`;
`--full` measures anyway. A reused collection beside a measured one cannot be graded;
measure both with `--full`.

### 32-bit ARMv7

The harness runs natively in a 32-bit ARM Linux user space on an AWS Graviton2 host
(Neoverse N1), whose AArch64 kernel runs 32-bit user spaces; later Graviton generations
cannot. The gate target is `thumbv7neon-unknown-linux-gnueabihf` (Thumb-2 with NEON, as
the armhf GCC that builds the references compiles by default), so its workers do not run
on an ARMv7 core without NEON. rustup's host toolchain there,
`armv7-unknown-linux-gnueabihf`, builds xtask only.

`tools/gate-host.sh setup armv7` unpacks the Ubuntu 24.04 armhf image of evidence set
`armv7-userland` at `/srv/armhf`, binds `/proc`, `/sys`, `/dev` and debugfs into it at
every boot, and installs Rust and the packages the references need; every command then
runs inside it under `setarch linux32`. The image is made with `debootstrap --arch=armhf
--variant=buildd --components=main,universe noble`, with `noble-updates` and
`noble-security` enabled, then `apt-get install build-essential pkg-config zlib1g-dev
python3 python3-numpy make git zstd curl ca-certificates sudo jq time`. Compare another
image's `dpkg-query -W` list before treating its results as comparable.

The kernel RSS bound works for a 32-bit process. Build and load the module on the host,
and run `prove.sh` on the host from the repository inside the user space, naming its
root:

```sh
cd /srv/armhf/home/ubuntu/triergon
harness/rss-bound/prove.sh .research/rss-bound /srv/armhf
```

### Gate hosts

`tools/gate-aws.sh` runs gate hosts on AWS from a workstation with the `aws` CLI and bash
4 or later; the opening comment of the script gives its commands and environment. `image
TARGET REVISION INPUT...` builds a target's gate image with every reference build,
fixture, vector, manifest and worker; rebuild it when reference keys or media inputs
change. Its inputs are the evidence sets `gate-media-inputs`,
`codec-file-workload-inputs`, `ogg-reader-inputs`, `subtitle-cc-inputs` and
`codec-derived-streams`. `run TARGET N REVISION OUT`, in a clean checkout at REVISION,
runs `gate check`, which fails on any input a prepared host would not have, then runs
shard I on host I, archives each shard's outputs for 90 days, writes its index entry to
`OUT/shard-I/entry.json` and terminates the host.

## Robustness

Malformed input must never panic, hang or escape its budget. Tests and fuzzing cover
truncation at every structural boundary, corrupted lengths, counts and timestamps,
deep nesting, decompression bombs, duplicate identifiers and conflicting indexes.
A transport simulator covers short reads, delayed ranges, changing length, exact end of
file, reconnect failure and cancellation. Results are reproducible from a saved seed
and edit recipe.

## Evidence

A result names its exact source revision, worker binaries, reference build, corpus and
input hashes, platform and all per-case outcomes. Summaries go in the pull request that
changes the result, and [status](status.md) shows them. Raw samples are archived by
content hash outside the repository;
[harness/evidence/sets/SET.json](../harness/evidence/sets/) indexes each set. Sets under
`qualification/` expire 90 days after upload; sets under `evidence/` are kept. With
`TRIERGON_EVIDENCE_ARCHIVE` set:

1. `cargo xtask evidence pack DIR OUT` writes the deterministic archive of a run.
2. `cargo xtask evidence upload SET OUT` uploads it under `qualification/SET/` and
   prints its index entry; with its reason filled in, it is
   `harness/evidence/sets/SET.json`.
3. `cargo xtask evidence promote SET` moves a set under `evidence/` and records it as
   kept. Promote a set in the pull request that first cites it; an uncited upload
   expires.
4. `cargo xtask evidence fetch SET` downloads, verifies and unpacks a set into
   `.research/evidence/SET/`.
5. `cargo xtask evidence measure [SET]...` records in each index entry the target of
   every gate result it holds and what that result measured: the largest valid upper
   bounds, the worst case, and how many cases hold.

A result key is listed by one kept set at most, so reuse finds one result for it.

[harness/status-rows.json](../harness/status-rows.json) maps each row of the status
tables to the gate results it shows. `cargo xtask status --write` renders the Runtime and
Memory cells from them, and the counts of listed cases from each comparison's registry;
`cargo xtask check-design` renders them again and fails on a difference, or on a cited
run that is not kept. `open_cells` lists the rows whose cells are written by hand, and
only shrinks.

Every revision status cites stays reachable from `main` (`cargo xtask check-revisions`),
so a pull request that cites its own commits merges with a merge commit. A cited commit
that is off `main` joins it through a merge that keeps `main`'s tree (`git merge -s
ours`).
