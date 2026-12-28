# triergon-ass

ASS and SSA subtitle scripts as libass 0.17.5 reads and renders them: whole
scripts and Matroska packet streams, styles and events, typed override tags,
the state each glyph of an event has at a given time (animation, movement,
fades, clips, karaoke timing, transition effects), the drawing language, and
a `Renderer` that turns the events shown at a time into the positioned alpha
images libass's `ass_render_frame` gives. It depends on
[`triergon-core`](../core) for `Budget`, `Bytes`, `WorkBudget` and errors, on
[`triergon-font`](../font) for faces, [`triergon-shape`](../shape) for bidi and
OpenType shaping and [`triergon-raster`](../raster) for outlines and bitmaps.

## Usage

```rust
use triergon_ass::{Context, Drawing, Options, Placement, Script, Symbol};
use triergon_core::Budget;
use triergon_raster::Outline;

let text = b"[Script Info]\nScriptType: v4.00+\nPlayResX: 640\nPlayResY: 480\n\
    [Events]\nFormat: Layer, Start, End, Style, Text\n\
    Dialogue: 0,0:00:00.00,0:00:02.00,Default,{\\move(0,0,100,0)\\fad(200,0)}Hi{\\p1}m 0 0 l 8 0 8 8";
let budget = Budget::new(16 << 20)?;
let script = Script::parse(&budget, text, &Options::default())?;

// The first event one second in.
let event = &script.events()[0];
let layout = script.info().layout_res().unwrap_or(script.info().play_res());
let mut context = Context::new(&script, event, 1000, layout)?;
let mut outline = Outline::new(&budget); // reused for every drawing
while let Some(glyph) = context.next_glyph()? {
    match glyph.symbol {
        Symbol::Char(_code) => {
            // Shape the code with glyph.state.font(), its size, colours, ...
            assert_eq!(glyph.state.font().family, b"Arial");
        }
        Symbol::Drawing { text, .. } => {
            let drawing = Drawing::parse(text, &mut outline, script.limits())?;
            assert!(drawing.is_some_and(|d| d.outline.points().len() == 3));
        }
    }
}
assert_eq!(context.state().placement, Placement::Positioned(50.0, 0.0));
# Ok::<(), Box<dyn std::error::Error>>(())
```

A Matroska track starts with `Script::new`, then `process_codec_private` and one
`process_chunk` per packet, timed by the container; `flush_events` follows a seek
and `prune_events` drops what has been shown:

```rust
use triergon_ass::{Options, Script};
use triergon_core::Budget;

let budget = Budget::new(16 << 20)?;
let mut track = Script::new(&budget, &Options { extract_fonts: true, ..Options::default() })?;
track.process_codec_private(b"[Script Info]\nScriptType: v4.00+\n[Events]\n\
    Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n")?;
track.process_chunk(b"0,0,Default,,0,0,0,,Hello", 1000, 2000)?;
track.process_chunk(b"0,0,Default,,0,0,0,,the same ReadOrder is dropped", 1000, 2000)?;
assert_eq!(track.events().len(), 1);
track.prune_events(4000);
assert!(track.events().is_empty());
# Ok::<(), Box<dyn std::error::Error>>(())
```

A player renders frames with the fonts it attaches:

```rust,no_run
use triergon_ass::{Change, Fonts, Options, Renderer, Script, Settings, Size, Timestamp};
use triergon_core::{Budget, Bytes};

let budget = Budget::new(256 << 20)?;
let font = Bytes::try_from_vec(&budget, std::fs::read("Arimo-Regular.ttf")?)
    .map_err(|refused| refused.error)?;
let fonts = Fonts {
    attached: vec![font],
    default_family: Some("Arimo".into()),
    default_font: None,
};
let (width, height) = (1920, 1080);
let mut settings = Settings::new(Size::new(width as u32, height as u32));
settings.storage = Some(Size::new(1280, 720)); // the video's size
let mut renderer = Renderer::new(&budget, &settings, &fonts)?;
let options = Options { extract_fonts: true, ..Options::default() };
let script = Script::parse(&budget, &std::fs::read("episode.ass")?, &options)?;
let time = Timestamp::from_milliseconds(61_500);
let frame = renderer.render(&script, time)?;
if frame.change == Change::None {
    // Keep showing the previous frame's images.
}
let stride = width * 4;
let mut rgba = vec![0; height * stride];
for image in frame.images {
    image.blend_rgba(&mut rgba, width, height, stride)?;
}
# Ok::<(), Box<dyn std::error::Error>>(())
```

A player with an exact media `Time` can convert it with `Timestamp::try_from`.
The conversion rounds down to a whole millisecond.

## Reading scripts

**Lines.** Input ends at its first NUL byte and is split at CR and LF; UTF-8 byte
order marks are skipped at every line start, and leading blanks of a line are
ignored. Section headers match by prefix, ignoring ASCII case; `[V4 Styles]` and
`[V4+ Styles]` also set the dialect. Other keys are case-sensitive. Text is bytes:
nothing is validated as UTF-8. Convert other charsets to UTF-8 first.

**`[Script Info]`.** `ScriptType`, `PlayResX/Y`, `LayoutResX/Y`, `Timer`,
`WrapStyle`, `ScaledBorderAndShadow`, `Kerning`, `YCbCr Matrix` and `Language`
(its first two bytes). `Info::play_res` applies libass's defaults (384×288,
1280×1024, else 4:3 from the given side). `Script::parse` gives
`Script::NO_SCRIPT_TYPE` for a script with neither a script type nor a styles
section, for which libass returns no track.

**Styles.** `Format:` field names in any order and case (a missing format line
selects the dialect's standard one); missing trailing fields keep zero values.
Scripts start with libass's default style, and each `Default` style read becomes
the default. Colours are byte-swapped to `Rgba`, alignments converted to their
horizontal and vertical part, and SSA's `AlphaLevel` and back colour converted as
libass converts them. `Bold`, `Italic` and `BorderStyle` keep the integer written.
`Encoding::charset` returns no charset for `-1`, which determines bidi direction
by paragraph.

**Events.** `Dialogue:` lines with the event format (or the dialect's standard
one), up to `Text`, which takes the rest of the line; `Comment:` lines are
dropped. Times are `H:M:S.CC`, with the last field in centiseconds whatever its
length (so `.5` is 50 ms and `.500` is 5 s); a malformed time is 0. Events of a
whole script are numbered in file order.

**Streams.** `process_chunk` reads `ReadOrder, Layer`, then the event format after
its first three names, and drops a packet whose ReadOrder was seen. A packet that
returns an error can be sent again. `prune_events` frees the identifiers of the
events it removes. `process_styles` reads style lines as `ass_read_styles` does,
from memory.

**Embedded fonts.** `[Fonts]` with `fontname:` lines and SSA's uuencode variant.
Fonts are kept with `Options::extract_fonts`; one the budget refuses to decode
stays pending for the next text read.

**Style overrides.** `Options::style_overrides` are `[Style.]Field=Value` items as
`ass_process_force_style` applies them after a whole script or a codec private:
header fields by name, then style fields in the named style (ignoring case) or in
all styles.

## Evaluating events

`Tags` lexes a `{...}` block with VSFilter's argument rules and libass's own
decimal conversion. `Tag` covers `\b \i \u \s \bord \xbord \ybord \shad \xshad
\yshad \be \blur \fn \fs \fsp \fscx \fscy \fsc \frx \fry \frz \fr \fax \fay \an \a
\q \pos \move \org \fad \fade \t \k \kf \K \ko \kt \c \1c-\4c \alpha \1a-\4a \clip
\iclip \p \pbo \fe \r`, each with its argument validated as libass validates it;
`\N \n \h \{ \}` and tabs are text escapes.

`Context` walks an event's text at a time in milliseconds, applying blocks and
yielding glyphs with a copy of the state. The first `\pos`/`\move`, `\org`,
`\fad`/`\fade` and `\an`/`\a` win; `\t` animates with
`((t - t1) / (t2 - t1))^accel`; colours animate per channel; `\r` resets to the
event's or a named style; drawing mode turns the text up to the next `{` into one
drawing glyph. A seven-argument fade with both outer times set to `-1` is
`Fade::Relative`: its two ramps are measured from opposite ends of the event. The
`Banner` and `Scroll up/down` effects are read with VSFilter's delay rescaling.
`Syllables` gives karaoke syllables from laid-out positions.

`Drawing::parse` reads `m n l b s p c` into a `triergon_raster::Outline` of lines
and cubic splines in 26.6 fixed point (y down). A coordinate beyond ±(2^28 − 1) in
26.6 makes the drawing invalid (`None`). The `\p` level scales by `drawing_scale`.

## Rendering

`Renderer::render` draws the events shown at a time as `ass_render_frame` does with
its defaults (no hinting, complex shaping, no selective style overrides), and
returns a `Frame` of positioned alpha images in drawing order.

- **Settings.** The frame and storage size, margins, `use_margins`, a pixel aspect,
  font scale, line spacing and line position follow libass's formulas.
- **Fonts.** The `Fonts` a player gives (attached font files, a default family and a
  default font file) and the script's embedded fonts are matched by family, full or
  PostScript name, weight and slant, as libass matches fonts without a system font
  provider. A character no face maps is looked for in the requested family, the
  default family and the default font file, so the face depends on what was drawn
  before, as in libass. A lookup through a charmap `triergon-font` does not read, or
  whose codes libass converts, is `Error::Unsupported`. A font file that cannot be
  read is skipped.
- **Text.** Bidi levels are found per run, or per paragraph for `\fe-1`. Glyphs are
  drawn at 256 pixels and scaled, with libass's synthetic bold and oblique; those of
  `@` fonts from U+02F1 on are turned by 90°.
- **Collisions.** Events are taken in layer and read order. Within a layer, events
  placed by their margins move clear of each other and keep their place on later
  frames; a refused frame changes no place. Renderers can share a script, and each
  keeps its own placements.
- **Changes.** `Frame::change` is the value `ass_render_frame` reports:
  `Change::Content` when the image count, or an image's size, stride, colour or
  bitmap differs, `Change::Positions` when only places do, else `Change::None`. A
  frame of a script without events reports new content.

`Image::blend_rgba` composites an image over a caller-owned straight-alpha RGBA
frame, clipped to the frame. Draw the images in order, and use `Rgba::opacity` for
colour opacity when compositing in another format.

`Settings::cache` holds the cache limits: by default libass's (10,000 outlines,
128 MiB of glyph bitmaps, 64 MiB of composites), and
`compat::libass::cache_limits(glyphs, megabytes)` gives what `ass_set_cache_limits`
sets. Entries leave least recently used first, never one the previous frame's
images still hold, so eviction never changes a change value. Font descriptions are
kept up to `CacheLimits::fonts` (10,000 by default); libass keeps them all, as
`usize::MAX` does.

## Target-dependent results

Floating-point operations follow libass's C source in order, without fused
multiply-add; a compiler that contracts `a * b + c` would round some animated
values differently in the last bit. Where libass's result depends on the target,
the crate chooses as the
[reference-compatible behaviour](../../docs/architecture.md#reference-compatible-behaviour)
convention asks:

- Values libass reads through `strtol` (event times, a packet's ReadOrder,
  `Banner` and `Scroll` parameters, booleans) and the karaoke split's `lrint`
  follow each target's `long` width, through `core::ffi::c_long`.
- C leaves the result of converting an out-of-range `double` to `int` to the
  target, and the crate uses two rules, each the same on every target. The
  times of a `\t` with two of them, `\be`, the durations of `\k`, `\kf`, `\ko`
  and `\kt`, and animated colours and alphas give `INT_MIN`, also for NaN, as
  x86 converts. `\pbo`, an animated `\clip` or `\iclip`, `\fade`'s alpha, an
  effect's delay, a drawing coordinate in 26.6, and the renderer's `lrint`s,
  `lround`s and `(int)` casts saturate at `int`'s range with NaN as 0, as
  libass on 32-bit ARM with GCC converts. An out-of-range drawing coordinate
  therefore discards the drawing. A coordinate landing exactly on `INT_MIN` does
  too, which libass built with GCC accepts through `abs(INT_MIN)` overflow.
- Collision handling sorts the placed boxes as libass does on glibc (`qsort`,
  a stable merge sort), including the order its overflowing comparison of the
  tops gives for tops 2³¹ or more apart; another C library may order such
  boxes, or equal tops, differently.
- A `BorderStyle` 4 event whose doubled horizontal border overflows `int` loses
  its box, as in libass built with GCC; event box values outside the signed
  32-bit range saturate, as on 32-bit ARM, where libass for AArch64 keeps their
  low 32 bits.

## Limits and errors

A `Script`, an `Outline` and a `Renderer` charge all they store to the `Budget` each
was made with, and images stay charged when they outlive their renderer. An
exhausted budget is `Error::Limit` or `Error::Backpressure`.

`Limits` bounds a script's styles (`styles`, default 2¹⁶), the events it holds
(`events`, default 2²²) and the work of one call (`work`, default 2²⁸ units, spent on
input bytes, fields, lookups, tags, glyphs and drawing points; a `Context` takes one
call's work for its whole walk). `Settings::work` bounds the work of a whole frame
(default `Settings::DEFAULT_WORK`, 2²⁸ units), shared by every stage of every shown
event and by the parsing of a script's embedded fonts at its first frame;
`Renderer::new` parses the attached fonts within a bound of their own. The charge
grows linearly with the events and their text. Exceeding a bound is
`Error::Policy`, where libass would go on; raise it for libass's unbounded
behaviour. A glyph that exceeds the font crate's own work limit fails the frame.

Malformed input is read as libass reads it, skipping what it skips, and never
panics. After an error the same script can be rendered again. Evaluating an event
allocates nothing.

## Features

| Feature | Default | Effect |
|---|---|---|
| `work-probe` | off | `Renderer::work_spent`, the work the last frame spent |

## Not supported

libass's simple shaping level and hinting modes, its selective style override
(`ass_set_selective_style_override`; with libass's default settings it changes
nothing), track features (`ass_track_set_feature`), `ass_step_sub`,
`ass_configure_prune` (a player calls `prune_events`), system font providers,
reading files and charset conversion.

## Conformance

The comparison with libass 0.17.5 runs through [`ass-worker`](../ass-worker/README.md)
and the `harness/features/ass-*` features (`cargo xtask ass compare`). The
target-specific [parsing](../../harness/features/ass-parse-host/contract.json) and
[rendering](../../harness/features/ass-render-host/contract.json) comparisons check the
drawing-coordinate bounds, extreme event boxes and collision placement against libass
built for 32-bit ARM. Results are in [docs/status.md](../../docs/status.md).

## Licence

MIT or Apache-2.0, at your option, with libass 0.17.5's ISC licence: the script reader,
the tag parser and the renderer's stages are translated from libass. `LICENSE`
holds the notice, and [docs/provenance.md](../../docs/provenance.md#triergon-ass) lists
the modules.
