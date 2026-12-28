//! The event text: the characters of a sample as they are, and the tags where
//! a style or the highlight starts or ends.
use super::{PacketJob, Phase, is_valid_text};
use crate::text::mov_text::{
    Funding, Limits,
    config::{Configuration, Style},
    write::Fixed,
};
use triergon_core::{Result, WorkBudget};

/// The emission stages at a character where a style or the highlight starts or
/// ends, in the order the reference writes them; each is one unit of work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Stage {
    /// The end of the selected style; also the stage between characters.
    Reset,
    Face,
    Size,
    Font,
    Colour,
    Highlight,
    Text,
}

impl PacketJob {
    /// The first character from the current one at which a style or the
    /// highlight starts or ends.
    pub(super) fn next_boundary(&self) -> usize {
        let style = self
            .styles
            .as_slice()
            .get(self.selected)
            .map(|s| [s.start, s.end]);
        let highlight = self.highlight.map(|(start, end)| [start, end]);
        style
            .into_iter()
            .chain(highlight)
            .flatten()
            .map(usize::from)
            .filter(|&at| at >= self.character)
            .min()
            .unwrap_or(usize::MAX)
    }
    /// Writes the characters before `boundary`, where no tag changes: one
    /// unit for each emission stage and output byte of every character. A
    /// line break is one step; the characters between line breaks are copied
    /// as they are, up to [`RUN_BYTES`] bytes a step.
    pub(super) fn render_run(
        &mut self,
        boundary: usize,
        limits: Limits,
        funding: &mut Funding,
        caller: &mut WorkBudget,
    ) -> Result<bool> {
        let bytes = self.input.payload.as_ref();
        while self.character < boundary && self.text_at < self.visible_end {
            let rest = &bytes[self.text_at..self.visible_end];
            let (output, length, count) = if let Some(output) = line_break(rest[0]) {
                (output, 1, 1)
            } else {
                let most = boundary - self.character;
                let (mut length, mut count) = (0, 0);
                for &b in rest {
                    // Each character ends the step at its first byte; the
                    // visible text is UTF-8, so none is split.
                    if b & 0xc0 != 0x80 {
                        if count == most || line_break(b).is_some() || length >= RUN_BYTES {
                            break;
                        }
                        count += 1;
                    }
                    length += 1;
                }
                (&rest[..length], length, count)
            };
            if !funding.pay(7 * count + output.len(), caller)? {
                return Ok(false);
            }
            self.writer.push(output, limits.max_ass_bytes)?;
            funding.commit();
            self.text_at += length;
            self.character += count;
        }
        Ok(true)
    }
    fn at_start(&self) -> Option<Style> {
        self.styles
            .as_slice()
            .get(self.selected)
            .filter(|s| usize::from(s.start) == self.character)
            .map(|s| s.style)
    }
    /// Writes the [`Stage`]s at a character where a style or the highlight
    /// starts or ends, in this order, each tag in its own braces, then the
    /// character:
    ///
    /// - `{\r}` where the selected style ends. The colour a highlight end
    ///   restores returns to the default's.
    /// - Where a style starts, a tag for each property that differs from the
    ///   default style (the sample description's, or all zeros without one):
    ///   `{\b1}` or `{\b0}`, then `{\i…}` and `{\u…}`, for each face flag that
    ///   differs; `{\fs22}`; `{\fnName}` for every font table entry with the
    ///   style's font ID, in table order (`{\fnC}{\fnD}` for two entries with
    ///   one ID, `{\fn}` for an empty name, nothing for an ID the table lacks,
    ///   the name's bytes up to a NUL, unescaped); `{\1c&H563412&}` for RGB
    ///   12 34 56, BGR in uppercase hex without leading zeros (`&HA&`,
    ///   `&H0&`); `{\1a&H87&}` for alpha 0x78, 255 − alpha in two uppercase
    ///   digits (`&H00&`, `&H0F&`).
    /// - Where the highlight starts, `{\2c&Hccbbaa&}` for a highlight colour
    ///   AA BB CC (BGR in six lowercase digits, its alpha unused), or else
    ///   `{\1c&H000000&}{\2c&HFFFFFF&}`. Where it ends, `{\2c&HFFFFFF&}` with
    ///   the default colour, or else `{\1c&H332211&}{\2c&HFFFFFF&}` with the
    ///   colour of the style in effect and the default colour, both as `\1c`
    ///   writes them. An inverted range ends at its end offset and starts at
    ///   its start offset; an empty one starts and ends at the same character.
    /// - The character itself, unless it is the NUL that ends the visible
    ///   text, where the rendering ends.
    ///
    /// A font name that is not UTF-8 or holds U+FFFE refuses the sample as
    /// such text does; the call still takes a read order.
    /// U+FFFF is written. Each stage, and each font table entry it writes, is
    /// funded on its own: one unit and one per byte it writes.
    // Extracting the render-state update costs up to 1.87% more instructions.
    pub(super) fn render_transition(
        &mut self,
        config: &Configuration,
        limits: Limits,
        funding: &mut Funding,
        caller: &mut WorkBudget,
    ) -> Result<bool> {
        let default = config.style;
        let mut tags = Fixed::<64>::new();
        loop {
            let starting = self.at_start();
            let ends = self
                .styles
                .as_slice()
                .get(self.selected)
                .is_some_and(|span| usize::from(span.end) == self.character);
            tags.clear();
            // In the font stage, the name of the next entry with the starting
            // style's font ID.
            let mut name = None;
            let mut width = 0;
            match self.stage {
                Stage::Reset => {
                    if ends {
                        tags.append(b"{\\r}")?;
                    }
                }
                Stage::Face => {
                    if let Some(style) = starting {
                        for (flag, tag) in [(1, b'b'), (2, b'i'), (4, b'u')] {
                            if (style.face ^ default.face) & flag != 0 {
                                let on = b'0' + u8::from(style.face & flag != 0);
                                tags.append(&[b'{', b'\\', tag, on, b'}'])?;
                            }
                        }
                    }
                }
                Stage::Size => {
                    if let Some(style) = starting.filter(|style| style.size != default.size) {
                        tags.append(b"{\\fs")?;
                        decimal(&mut tags, style.size)?;
                        tags.append(b"}")?;
                    }
                }
                Stage::Font => {
                    name = starting
                        .filter(|style| style.font != default.font)
                        .zip(config.fonts.as_slice().get(self.font_at))
                        .filter(|(style, font)| font.id == style.font)
                        .map(|(_, font)| config.font_name(font));
                }
                Stage::Colour => {
                    if let Some(style) = starting {
                        if style.color != default.color {
                            hex_tag(&mut tags, b"{\\1c&H", style.color, 1, UPPER)?;
                        }
                        if style.alpha != default.alpha {
                            let alpha = u32::from(255 - style.alpha);
                            hex_tag(&mut tags, b"{\\1a&H", alpha, 2, UPPER)?;
                        }
                    }
                }
                Stage::Highlight => {
                    if let Some((start, end)) = self.highlight {
                        if usize::from(start) == self.character {
                            match self.highlight_color {
                                Some([r, g, b, _]) => {
                                    let bgr = u32::from_le_bytes([r, g, b, 0]);
                                    hex_tag(&mut tags, b"{\\2c&H", bgr, 6, LOWER)?;
                                }
                                None => tags.append(b"{\\1c&H000000&}{\\2c&HFFFFFF&}")?,
                            }
                        }
                        if usize::from(end) == self.character {
                            if self.highlight_color.is_none() {
                                hex_tag(&mut tags, b"{\\1c&H", self.color, 1, UPPER)?;
                            }
                            hex_tag(&mut tags, b"{\\2c&H", default.color, 1, UPPER)?;
                        }
                    }
                }
                Stage::Text => {
                    if self.text_at < self.visible_end {
                        let output;
                        (output, width) = written(self.input.payload.as_ref(), self.text_at);
                        tags.append(output)?;
                    }
                }
            }
            let parts: [&[u8]; 4] = match name {
                Some(name) => [tags.as_bytes(), b"{\\fn", name, b"}"],
                None => [tags.as_bytes(), &[], &[], &[]],
            };
            let size = parts.iter().map(|part| part.len()).sum::<usize>();
            if !funding.pay(1 + size, caller)? {
                return Ok(false);
            }
            if name.is_some_and(|name| !is_valid_text(name)) {
                funding.commit();
                self.phase = Phase::Refused(true);
                return Ok(true);
            }
            self.writer.push_parts(&parts, limits.max_ass_bytes)?;
            self.stage = match self.stage {
                Stage::Reset => {
                    if ends {
                        self.color = default.color;
                        self.selected += 1;
                    }
                    Stage::Face
                }
                Stage::Face => Stage::Size,
                Stage::Size => {
                    if let Some(style) = starting {
                        self.font_at = config.first_font(style.font);
                    }
                    Stage::Font
                }
                Stage::Font if name.is_some() => {
                    self.font_at += 1;
                    Stage::Font
                }
                Stage::Font => Stage::Colour,
                Stage::Colour => {
                    if let Some(style) = starting {
                        self.color = style.color;
                    }
                    Stage::Highlight
                }
                Stage::Highlight => Stage::Text,
                Stage::Text => {
                    if self.text_at == self.visible_end {
                        self.phase = Phase::Freeze;
                    } else {
                        self.text_at += width;
                        self.character += 1;
                    }
                    Stage::Reset
                }
            };
            funding.commit();
            if self.stage == Stage::Reset {
                return Ok(true);
            }
        }
    }
}
/// The most text bytes [`PacketJob::render_run`] copies in one funded step.
const RUN_BYTES: usize = 4096;
const UPPER: &[u8; 16] = b"0123456789ABCDEF";
const LOWER: &[u8; 16] = b"0123456789abcdef";
/// Appends `prefix`, `value` in hexadecimal with at least `width` digits, and
/// `&}`.
fn hex_tag(
    tags: &mut Fixed<64>,
    prefix: &[u8],
    value: u32,
    width: u32,
    digits: &[u8; 16],
) -> Result<()> {
    tags.append(prefix)?;
    let count = (u32::BITS - value.leading_zeros()).div_ceil(4).max(width);
    for shift in (0..count).rev() {
        tags.append(&[digits[(value >> (4 * shift) & 0xf) as usize]])?;
    }
    tags.append(b"&}")
}
/// Appends `value` in decimal, a byte at a time. Through the receivers'
/// [`decimal`](crate::decimal::decimal), a `u32` loop handing over a slice, a
/// size tag cost a library copy call (17 instructions) and a sample up to 23.
fn decimal(tags: &mut Fixed<64>, value: u8) -> Result<()> {
    if value >= 100 {
        tags.append(&[b'0' + value / 100])?;
    }
    if value >= 10 {
        tags.append(&[b'0' + value / 10 % 10])?;
    }
    tags.append(&[b'0' + value % 10])
}
/// What a line break writes: `\N` for a line feed and nothing for a carriage
/// return; `None` for any other byte.
fn line_break(b: u8) -> Option<&'static [u8]> {
    match b {
        b'\n' => Some(b"\\N"),
        b'\r' => Some(b""),
        _ => None,
    }
}
/// The output of the character at `at` and its width in bytes.
fn written(bytes: &[u8], at: usize) -> (&[u8], usize) {
    let width = utf8_width(bytes[at]);
    (
        line_break(bytes[at]).unwrap_or(&bytes[at..at + width]),
        width,
    )
}
fn utf8_width(b: u8) -> usize {
    match b {
        0..=0x7f => 1,
        0xc2..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf4 => 4,
        _ => 1,
    }
}
