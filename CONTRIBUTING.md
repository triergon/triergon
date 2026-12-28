# Contributing

## Setup

You need Rust (`rust-version` in `Cargo.toml`) and Python 3. Comparing with the
references also needs C and C++ compilers, `make`, `pkg-config`, zlib headers, `zstd` and,
on x86, NASM; `build-workers` and the full check install the pinned nightly toolchain
that builds the AAC worker.

```sh
cargo xtask fixtures              # generate the authored test corpus into .research/
cargo test --workspace            # library tests
cargo xtask prepare-check         # once: the pinned references, fixtures and workers
cargo xtask check                 # format, lints, tests and the reference comparisons
```

`cargo xtask help` lists every command, and [quality](docs/quality.md#harness) says what
each part of `check` and CI runs. Set `CARGO_INCREMENTAL=0` for direct cargo commands.

## Ground rules

- **Safe Rust only.** Every library crate forbids `unsafe_code` in its `lib.rs`, with no
  exception for performance. Each worker binary's C entry point is the workspace's one
  allowed exception ([quality](docs/quality.md#measuring-performance)).
- **No dependencies by default.** A third-party crate is admitted only if its whole
  dependency graph is safe Rust, it fits the exact contract (timing, bounds, errors,
  incremental input), it passes the same gates as our own code, and reusing it is
  clearly cheaper than owning the component. Open an issue with that comparison first.
  Tooling follows the same rule.
- **Specifications first.** Implement from the standard; the reference implementations
  Unicode publishes with its standards count as one. Every other reference (FFmpeg,
  FreeType, HarfBuzz, libass and the rest) is a black box, consulted through its inputs
  and outputs, and new code is written independently. Where no specification text is
  available, tables and behaviour may be recovered from reference output by scripted,
  reproducible probes; the code calls it observed behaviour and names the probe.
  [Provenance](docs/provenance.md) lists the existing translations and their licences.
- **Lints are policy.** Clippy (`all` and `pedantic`) and rustdoc run with
  `-D warnings`. The workspace `[lints]` table states the pedantic lints the code does
  not follow and why. Fix the cause; an `#[allow]` needs a one-line reason.
- **Bounded by construction.** Input-dependent allocation goes through a `Budget`;
  loops over input run under a `WorkBudget`. Malformed input must never panic or hang.
- **Rust first in tooling.** Repository tooling is `cargo xtask`. Python is for the
  independent oracles, numpy models and fixture authoring; C is only for workers that
  link a reference.

## Changing behaviour

1. Describe the feature and the reference operation it must match.
2. Add or extend its [feature contract](docs/quality.md#feature-contracts) and corpus.
3. Implement it. Keep worker traces byte-identical for everything you did not mean to
   change.
4. Compare it: `cargo xtask report --contract harness/features/<feature>/contract.json`
   (or the family's command: `fonts|shape|raster compare --all`, `ass compare`,
   `oracle-compare`, `codecs`, `capture`), and fuzz it with `cargo xtask fuzz --contract
   … --output DIR`. A change to a parsing or decoding hot path also
   [gates the items it reaches](docs/quality.md#running-the-gates) on both targets. When
   a reference or a fixture changes, re-record its pins; never edit them by hand.
5. Register every difference that remains as
   [when a result differs](docs/quality.md#when-a-result-differs) describes, never by
   weakening the comparison.
6. Put the per-case results in the pull request. Index the evidence set that holds
   cited results ([evidence](docs/quality.md#evidence)) and regenerate the status page
   with `cargo xtask status --write`.

[Architecture](docs/architecture.md) says where code belongs.

## Pull requests

- One topic per pull request, on a short descriptive branch (`matroska/lace-bounds`,
  `docs/quality`).
- The description says what changed, why, and how it was verified, with numbers for
  performance work.
- Docs change with the code they describe. A crate README describes the crate as it
  is.
- Commit messages are plain: a subject line that says what changes, and a body when the
  reason is not obvious.

## Licence

Contributions are dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE).
Media fixtures and specification texts keep their own terms; record the source,
licence and hash of any new input, and keep inputs without redistribution rights out
of the repository. The translated modules of `triergon-font`, `triergon-shape`,
`triergon-ass` and `triergon-raster` keep their projects' notices in each crate's
`LICENSE` ([provenance](docs/provenance.md)).

`xtask` (repository tooling, never linked into a library crate) contains a deflate
encoder derived from zlib, under the zlib licence, and an MT19937 generator seeded as
CPython's `random` module does, under the Mersenne Twister BSD licence and the PSF
licence. See [xtask/THIRD-PARTY.md](xtask/THIRD-PARTY.md).

[`harness/rss-bound/`](harness/rss-bound/README.md) is a Linux kernel module licensed
GPL-2.0-only, as the GPL-only kernel symbols it uses require. It is measurement tooling,
never linked into a library crate or shipped.
