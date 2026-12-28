# triergon-font

OpenType and TrueType faces for a subtitle renderer: the table directory and font
collections, face metrics and names, character mapping, unhinted glyph outlines in
font units with their advances, `kern` pair kerning, raw table bytes for other
readers, and choosing a face for an ASS font name, bold and italic value. At a
pixel size it gives what libass obtains from FreeType: scaled 26.6 outlines, size
metrics, advances, kerning, decoration lines and libass's synthetic oblique and
bold. It depends only on [`triergon-core`](../core) for `Bytes`, `Budget` and
errors. Shaping, rasterising and ASS parsing belong to other crates.

## Usage

```rust,no_run
use triergon_core::{Budget, Bytes};
use triergon_font::compat::libass::{self, FaceInfo, Request, select};
use triergon_font::{Font, Limits, Outline, Segment};

let pool = Budget::new(64 << 20)?;
let file = Bytes::copy_from_slice(&pool, &std::fs::read("Arimo-Regular.ttf")?)?;
let faces: Vec<Font> = (0..Font::face_count(&file)?)
    .map(|i| Font::new(file.clone(), i, &pool, Limits::default()))
    .collect::<Result<_, _>>()?;

// \fnArimo\b1: the face libass's scoring would pick.
let infos: Vec<FaceInfo<'_>> = faces.iter().map(FaceInfo::new).collect();
let request = Request { family: "Arimo", weight: 700, slant: 0, character: Some(u32::from('g')) };
let font = &faces[select(&infos, &request).ok_or("no matching face")?];

let charmap = font.unicode_charmap().ok_or("no Unicode charmap")?;
let glyph = charmap.glyph(u32::from('g')).ok_or("unmapped")?;
let mut outline = Outline::new(&pool); // reuse it for every glyph
let metrics = font.outline_into(glyph, &mut outline)?;
for segment in outline.segments() {
    if let Segment::QuadTo(_control, _end) = segment { /* font units, y up */ }
}
let em = f64::from(font.units_per_em());
let _advance = f64::from(metrics.advance) / em;

// The glyph as libass draws it with hinting off: 256 pixels (16384 in 26.6),
// then scaled.
let sized = libass::at_size(font, 16_384)?;
let mut scaled = Outline::new(&pool); // reuse it too
let glyph_metrics = sized.outline_into(glyph, &mut scaled)?; // 26.6 pixels, y up
let synthesis = libass::synthesis(font, request.weight, request.slant);
libass::synthesize(&sized, &mut scaled, synthesis)?;
let _shaping_advance = sized.default_advance(glyph)?; // the default load's
let _drawn_advance = glyph_metrics.advance;
# Ok::<(), Box<dyn std::error::Error>>(())
```

For custom table readers, `triergon_core::checked` provides bounded reads of
big-endian integers and binary search by table index.

## Supported

| Area | Supported |
|---|---|
| Containers | sfnt version `0x00010000`, `true` or `OTTO`; TrueType/OpenType collections (`ttcf`, any version) with an offset for each declared face |
| Required tables | `head` (unitsPerEm 16 to 16384), `hhea`, `maxp` (any version), `hmtx` |
| Other tables | `OS/2` (version 0 and later, at least 78 bytes), `name` (records read as format 0), `cmap`, `kern`, `post` (the underline), `vhea` with `vmtx`, and the extended `HHEA`, `HMTX`, `VHEA` and `VMTX` where the lower-case tables are missing |
| Outlines | `glyf` with short or long `loca`; `CFF ` version 1 (Type 2 charstrings, name-keyed or CID-keyed); `CFF2` at the default instance |
| Character maps | `cmap` formats 0, 2, 4, 6, 8, 10, 12 and 13; variation sequences (formats 14 and 15); the Unicode charmap FreeType builds from CFF glyph names; CFF encodings |
| Kerning | Microsoft `kern` version 0, format 0 |

Damaged files are read as FreeType reads them: a table that starts or ends beyond
the file is absent (`hmtx` keeps its whole records), the first record of a tag with
a nonzero length is used, an unreadable `name` or a short `OS/2` table is absent,
and broken `loca` data is repaired.

**Metrics and names.** `vertical_metrics` takes the typographic metrics when
`fsSelection` sets USE_TYPO_METRICS, else `hhea`, else (both zero) the typographic
and then the Windows metrics. `style` reads `fsSelection`, or `macStyle` without
`OS/2`. `names` decodes UTF-16BE and Mac OS Roman records; other encodings yield
nothing. `family_name`, `style_name` and `postscript_name` select one record each.

**Character mapping.** `charmaps` lists every `cmap` subtable that passes
validation, then for a CFF face without a Unicode subtable one built from its glyph
names, then for a name-keyed CFF face its encoding. `mappings` steps through a
charmap, `unicode_charmap` picks the one for Unicode text, and
`variation_sequences` reads formats 14 and 15. A glyph at or above the glyph count
is unmapped. Where several glyph names give one code point, the pointer width of
the target decides which of them the charmap of glyph names finds, as it does in
FreeType.

**Outlines.** `outline_into` gives a glyph's unhinted outline in whole font units,
y up, with its advances. Composites support offsets, point matching and every
scale form; charstrings support all path, hint, subroutine, arithmetic and `seac`
operators, in 16.16 fixed point, and go through the FontMatrix. `control_box` reads
a glyph's box without building its outline.

**At a size.** `at_height` scales a face to a 26.6 pixel height and returns a
`SizedFont`, a copyable view that allocates nothing:

- `outline_into` gives the scaled, unhinted outline and its `GlyphMetrics`.
- `load` with `Load::Default` hints as FreeType 2.15 does by default: CFF and CFF2
  through Adobe's CFF hinter, TrueType faces with bytecode through the interpreter
  in backward compatibility mode, and TrueType faces without it through the
  auto-hinter's latin and CJK writing systems. CFF sizes beyond 2000 pixels per em
  load unhinted.
- `default_advance` and `default_vertical_advance` give that load's advances alone.
- `metrics` and `kerning` give the size's metrics and pair kerning.

At zero pixels per em, glyphs load unscaled and unhinted, in font units.

**Kerning.** `kerning` sums the horizontal, non-minimum format 0 subtables, at most
32; one with the override bit replaces the sum. `kerning_pairs` lists the pairs.

**libass.** `compat::libass` reproduces libass 0.17.5's use of a face: `select`
scores faces for a `Request` of family, weight and slant; `at_size` requests a
size; `text_charmap` and `text_lookup` choose and read the charmap for text, a
Windows Symbol one included; `synthesis` and `synthesize` choose and apply
synthetic oblique and bold; `ascent_descent`, `scale_y`, `harfbuzz_scale`,
`underline` and `strikeout` give line metrics, the shaping scale and decorations.

**Readers and storage.** `type2` and `CffIndex` read Type 2 and DICT numbers and
CFF INDEXes for other table readers. `Store` caches built values, such as faces and
outlines, by typed key on a `Budget`. When a reservation fails it evicts the least
recently used values it holds exclusively; a value that still does not fit is
returned uncached.

## Not supported

- WOFF and WOFF2, bare CFF, Type 1 and Type 42; CFF Type 1 charstrings
  (CharstringType 1) and synthetic fonts.
- Bitmap and colour glyphs (`EBDT`, `CBDT`, `sbix`, `COLR`, `SVG `).
- Variation instances other than the default (`fvar`, `gvar`, `HVAR`, `avar`);
  vertical origins (`VORG`); `post` beyond the underline.
- Apple `kern` version 1 and `kern` formats other than 0; GPOS and GSUB, which
  `triergon-shape` reads.
- CFF stem darkening, and the auto-hinter's light mode, Indic writing systems and
  coverage through OpenType features. The default load of an auto-hinted glyph of
  an Indic style with points is `Unsupported`.
- TrueType hinting outside backward compatibility: for programs that may issue
  `INSTCTRL` with a selector other than a constant 1 or 2, and for tricky fonts
  known by family name, `default_advance` and the default load are `Unsupported`.
  Fonts FreeType finds tricky only by their table checksums are not recognised.
- `text_lookup` is `Unsupported` for charmaps whose codes libass converts (Windows
  encodings 2 to 6, and a Symbol charmap under a legacy Arabic character set).

Known differences from FreeType: a face without a usable `glyf` or CFF table is
`Error::Invalid`, where FreeType opens it and fails each glyph; a CFF2 face whose
`fvar` FreeType refuses opens here at its default instance; the `random` operator
does not follow FreeType's generator; and the TrueType interpreter's unit vectors
along lines and from the stack (SPVTL, SFVTL, SDPVTL, SPVFS, SFVFS) differ from
FreeType's by one unit in a component for some directions.

## Behaviour and limits

Parsing a face checks every structure a lookup depends on; glyph programs, cmap
entries, names and kerning pairs are read from the font bytes when asked for. A
face retains the shared `Bytes` and small tables charged to the `Budget` it was
created with. Its first hinted load adds the auto-hinter's metrics or the TrueType
interpreter's state, sized by `maxp`; a failure to set these up is kept and
returned by later loads, unless memory was refused, which the next load tries
again. An `Outline` charges its points to its own budget and keeps its capacity
across glyphs.

`Limits` bounds one parse and one glyph load: `work` (default 2²⁴ units, which
hinting instructions also count against; the font and control value programs run
within a `work` of their own), `depth`, the nested composites and subroutine calls
(default 16), and `points`, the points of one outline (default 2¹⁸). Errors are:

| Error | Cause |
|---|---|
| `Policy` | a limit of `Limits` exceeded |
| `Invalid` | malformed data; sizes beyond 65535 pixels per em; the formats' ceilings of 48 operands and 16 nested subroutine calls in CFF, 513 and 64 in CFF2, 96 stems, 64 nested composites and 32 nested TrueType function calls |
| `Unsupported` | files and features outside this crate |
| `Overflow` | a scaled coordinate beyond `i32` in an unhinted or CFF load |

No input panics.

## Conformance

`cargo test -p triergon-font` runs unit tests per table and a mutation test over
faces built in memory. The comparison with FreeType 2.15.0 runs through
[`font-worker`](../font-worker/README.md) and the `harness/features/font-*`
features; [docs/status.md](../../docs/status.md) has the results.

## Features

`reference-trace` adds diagnostic glyph-loading and hinting observations for comparisons.

## Licence

MIT or Apache-2.0, at your option, with FreeType 2.15.0's FreeType License,
HarfBuzz 14.6.0's "Old MIT" licence and libass 0.17.5's ISC licence for the modules
derived from them: most of the CFF hinter and the auto-hinter, the fixed-point
arithmetic, synthetic styles and glyph-name tables are translated from or generated
from FreeType, and face matching and the text charmap follow libass. `LICENSE`
holds all the notices, and [docs/provenance.md](../../docs/provenance.md#triergon-font)
lists the modules. Software that includes this crate credits FreeType in its
documentation:

> Portions of this software are copyright © 2026 The FreeType Project
> (<https://freetype.org>). All rights reserved.
