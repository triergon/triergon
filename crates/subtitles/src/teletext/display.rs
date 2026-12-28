//! Page presentation (EN 300 706 sections 12 and 13): the spacing attributes of
//! Level 1 and the X/26 enhancements of Levels 1.5 and 2.5, with the local
//! objects of Level 2.5, applied to a page.

mod enhancements;

use super::charset::CharacterSet;
use super::coding::odd_parity;
use super::packet::Control;
use super::page::Page;
use super::presentation::Remapping;
use enhancements::{Canvas, Placements};

/// Character rows of a page: the header row and rows 1 to 24.
pub(crate) const ROWS: usize = 25;
/// Character columns of a row.
pub(crate) const COLUMNS: usize = 40;

/// What a character position shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Glyph {
    Char(char),
    /// A G1 block mosaic, code 0x20-0x3F or 0x60-0x7F.
    Mosaic {
        code: u8,
        separated: bool,
    },
    /// A G3 smoothed mosaic or line drawing character, code 0x20-0x7F.
    Smooth(u8),
    /// A diacritical mark on a letter Unicode has no precomposed form for.
    Uncomposable,
}

impl Glyph {
    pub(crate) const SPACE: Self = Self::Char(' ');
}

/// A colour of the colour lookup tables 0 to 3, 0 to 31; the Level 1 colours
/// are 0 (black) to 7 (white) in the order of the alphanumeric colour codes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Colour(pub u8);

impl Colour {
    pub(crate) const BLACK: Self = Self(0);
    pub(crate) const WHITE: Self = Self(7);
}

/// One dimension of a character's size.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Part {
    #[default]
    Single,
    /// The upper (or left) half of a doubled character.
    First,
    /// The lower (or right) half of a doubled character.
    Second,
}

/// The size of a character and the part of it a position shows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Size {
    pub width: Part,
    pub height: Part,
}

impl Size {
    const NORMAL: Self = Self::new(Part::Single, Part::Single);

    const fn new(width: Part, height: Part) -> Self {
        Self { width, height }
    }

    fn is_double_height(self) -> bool {
        self.height != Part::Single
    }
}

/// One character position.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Cell {
    pub glyph: Glyph,
    pub foreground: Colour,
    pub background: Colour,
    pub size: Size,
    pub flash: bool,
    pub conceal: bool,
    /// Inside a box (start box ... end box).
    pub boxed: bool,
    /// Shown with foreground and background exchanged (X/26 invert, an odd
    /// number of times).
    pub inverted: bool,
}

impl Cell {
    /// A space, white on black.
    pub(crate) const BLANK: Self = Self {
        glyph: Glyph::SPACE,
        foreground: Colour::WHITE,
        background: Colour::BLACK,
        size: Size::NORMAL,
        flash: false,
        conceal: false,
        boxed: false,
        inverted: false,
    };

    /// The foreground and background colours the position shows.
    #[must_use]
    pub(crate) fn shown_colours(&self) -> (Colour, Colour) {
        if self.inverted {
            (self.background, self.foreground)
        } else {
            (self.foreground, self.background)
        }
    }

    /// The position below this one on a row following a double-height row:
    /// the lower half of a double-height character, else a space in its
    /// colours.
    fn lower_half(self) -> Self {
        if self.size.is_double_height() {
            Self {
                size: Size {
                    height: Part::Second,
                    ..self.size
                },
                ..self
            }
        } else {
            Self {
                glyph: Glyph::SPACE,
                size: Size::NORMAL,
                ..self
            }
        }
    }
}

/// The character sets a page is presented with: the default set and the
/// second G0 set the escape code switches to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Charsets {
    pub primary: CharacterSet,
    pub secondary: CharacterSet,
}

/// How a page is presented.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Style {
    pub charsets: Charsets,
    /// The tables the Level 1 colour codes select colours from.
    pub remapping: Remapping,
    /// Whether the X/26 enhancements apply; a Level 1 presentation ignores
    /// them.
    pub enhanced: bool,
}

/// A presented page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Display {
    pub rows: [[Cell; COLUMNS]; ROWS],
    pub control: Control,
    /// Whether the X/26 enhancements were presented: the style asked for
    /// them and the page did not fall back to Level 1.
    pub enhanced: bool,
    /// The positions whose boxing the enhancements set.
    enhanced_boxes: [[bool; COLUMNS]; ROWS],
}

/// The Level 1 codes of each row; the rows below double-height rows show
/// none of their own, but their codes still end enhancement attributes.
type Codes = [[u8; COLUMNS]; ROWS];

impl Display {
    /// Presents `page` in `style`. The transmission leaves columns 0 to 7 of
    /// the header row to the receiver, which supplies their codes in
    /// `header_start`, usually showing the page number.
    ///
    /// Enhancements that need what the page cannot supply, a DRCS character
    /// (mode 0x0D, characters 0 to 47) or an object of an object page, or
    /// that hold a row triplet of mode 0x0B, present the page at Level 1, as
    /// libzvbi does. Only the triplets presented count: those of the page up
    /// to its first object definition, and those of the objects it invokes.
    #[must_use]
    pub(crate) fn present(page: &Page, style: Style, header_start: &[u8; 8]) -> Self {
        let (mut display, mut codes) = Self::level_1(page, style, header_start);
        let mut placements = Placements::default();
        if style.enhanced {
            // The receiver's columns of the header row hold no codes that end
            // enhancement attributes.
            codes[0][..8].fill(0x20);
            let mut canvas = Canvas {
                rows: &mut display.rows,
                boxes: &mut display.enhanced_boxes,
                codes: &codes,
                placements: &mut placements,
                set: style.charsets.primary,
            };
            if canvas.enhance(page).is_some() {
                display.enhanced = true;
            } else {
                (display, _) = Self::level_1(page, style, header_start);
                placements = Placements::default();
            }
        }
        // Double-width and double-height characters, of Level 1 or sized by
        // the enhancements, cover their lower halves (rows 0 to 22), then
        // their right halves. The lower half of a mosaic the enhancements did
        // not size is not inverted.
        for row in 0..ROWS {
            if (1..ROWS - 1).contains(&row) {
                for column in 0..COLUMNS {
                    let above = display.rows[row - 1][column];
                    let lower = match placements.lowers[row - 1][column] {
                        Some(lower) => lower,
                        None if above.size.height == Part::First => {
                            let mosaic =
                                matches!(above.glyph, Glyph::Mosaic { .. } | Glyph::Smooth(_));
                            Cell {
                                inverted: above.inverted
                                    && (placements.sized[row - 1][column] || !mosaic),
                                ..above.lower_half()
                            }
                        }
                        None => continue,
                    };
                    display.rows[row][column] = lower;
                    display.enhanced_boxes[row][column] = display.enhanced_boxes[row - 1][column];
                }
            }
            display.cover_right_halves(row);
        }
        display
    }

    /// The page at Level 1 before double sizes cover their halves, and the
    /// codes of its rows.
    fn level_1(page: &Page, style: Style, header_start: &[u8; 8]) -> (Self, Codes) {
        let mut display = Self {
            rows: [[Cell::BLANK; COLUMNS]; ROWS],
            control: page.header.control,
            enhanced: false,
            enhanced_boxes: [[false; COLUMNS]; ROWS],
        };
        let mut codes: Codes = [[0x20; COLUMNS]; ROWS];
        codes[0][..8].copy_from_slice(header_start);
        for (code, &byte) in codes[0][8..].iter_mut().zip(&page.header.text) {
            *code = odd_parity(byte).unwrap_or(0x20);
        }
        // The rows below double-height rows (rows 1 to 22).
        let mut lower = [false; ROWS];
        for row in 0..ROWS {
            if let Some(transmitted) = page.row(row as u8) {
                codes[row] = *transmitted;
            }
            if lower[row] {
                display.rows[row] = display.rows[row - 1].map(Cell::lower_half);
                continue;
            }
            let doubled;
            (display.rows[row], doubled) =
                present_row(&codes[row], row, style.charsets, style.remapping);
            display.cover_right_halves(row);
            if doubled && (1..ROWS - 2).contains(&row) {
                lower[row + 1] = true;
            }
        }
        (display, codes)
    }

    /// Shows the left half of each double-width character of row `row` in the
    /// position to its right.
    fn cover_right_halves(&mut self, row: usize) {
        let (cells, boxes) = (&mut self.rows[row], &mut self.enhanced_boxes[row]);
        for column in 1..COLUMNS {
            let left = cells[column - 1];
            if left.size.width == Part::First {
                cells[column] = Cell {
                    size: Size {
                        width: Part::Second,
                        ..left.size
                    },
                    ..left
                };
                boxes[column] = boxes[column - 1];
            }
        }
    }

    /// Whether a position is shown: on subtitle and newsflash pages only boxed
    /// positions are; C7 hides the header row and C10 the whole page. On
    /// those pages neither hides the positions an enhancement box reaches, but
    /// C7 the header row of a subtitle page that is not a newsflash page.
    #[must_use]
    pub(crate) fn is_visible(&self, row: usize, column: usize) -> bool {
        let control = self.control;
        let header = row == 0 && control.suppress_header;
        let hidden_row = control.inhibit_display || header;
        if !(control.subtitle || control.newsflash) {
            return !hidden_row;
        }
        self.rows[row][column].boxed
            && if self.enhanced_boxes[row][column] {
                !header || control.newsflash
            } else {
                !hidden_row
            }
    }
}

/// The attributes in effect while a row is presented. The row starts white on
/// black as remapped. The held mosaic is the last mosaic of the row in the
/// form it was shown (a contiguous blank before the first); changes of mode
/// or size do not clear it.
#[derive(Clone, Copy)]
struct RowState {
    foreground: Colour,
    background: Colour,
    mosaics: bool,
    separated: bool,
    hold: bool,
    held: Glyph,
    flash: bool,
    conceal: bool,
    boxed: bool,
    size: Size,
    escaped: bool,
    /// Whether the row may hold double-height characters.
    double_height: bool,
    remapping: Remapping,
}

impl RowState {
    fn new(remapping: Remapping, double_height: bool) -> Self {
        Self {
            foreground: remapping.foreground(7),
            background: remapping.background(0),
            mosaics: false,
            separated: false,
            hold: false,
            held: Glyph::Mosaic {
                code: 0x20,
                separated: false,
            },
            flash: false,
            conceal: false,
            boxed: false,
            size: Size::NORMAL,
            escaped: false,
            double_height,
            remapping,
        }
    }

    /// Attributes that take effect at the position of their code; boxes start
    /// and end at the second of their two codes.
    fn set_at(&mut self, code: u8, previous: Option<u8>) {
        let doubled = previous == Some(code);
        match code {
            0x0A if doubled => self.boxed = false,
            0x0B if doubled => self.boxed = true,
            0x09 => self.flash = false,
            0x0C => self.size = Size::NORMAL,
            0x18 => self.conceal = true,
            0x19 => self.separated = false,
            0x1A => self.separated = true,
            0x1C => self.background = self.remapping.background(0),
            0x1D => self.background = self.remapping.background(self.foreground.0),
            0x1E => self.hold = true,
            _ => {}
        }
    }

    /// Attributes that take effect at the position after their code.
    fn set_after(&mut self, code: u8) {
        match code {
            0x00..=0x07 => self.colour(code, false),
            0x08 => self.flash = true,
            0x0D if self.double_height => self.size = Size::new(Part::Single, Part::First),
            0x0E => self.size = Size::new(Part::First, Part::Single),
            0x0F if self.double_height => self.size = Size::new(Part::First, Part::First),
            0x10..=0x17 => self.colour(code - 0x10, true),
            0x1B => self.escaped = !self.escaped,
            0x1F => self.hold = false,
            _ => {}
        }
    }

    fn colour(&mut self, code: u8, mosaics: bool) {
        self.foreground = self.remapping.foreground(code);
        self.conceal = false;
        self.mosaics = mosaics;
    }

    fn cell(&self, glyph: Glyph) -> Cell {
        Cell {
            glyph,
            foreground: self.foreground,
            background: self.background,
            size: self.size,
            flash: self.flash,
            conceal: self.conceal,
            boxed: self.boxed,
            inverted: false,
        }
    }
}

/// Presents row `row` of codes and reports whether it holds a double-height or
/// double-size code. Rows 23 and 24 have no double height: those codes do
/// nothing there.
fn present_row(
    codes: &[u8; COLUMNS],
    row: usize,
    charsets: Charsets,
    remapping: Remapping,
) -> ([Cell; COLUMNS], bool) {
    let mut cells = [Cell::BLANK; COLUMNS];
    let mut state = RowState::new(remapping, row < ROWS - 2);
    let mut previous = None;
    let doubled = state.double_height && codes.iter().any(|&c| matches!(c, 0x0D | 0x0F));
    for (column, &code) in codes.iter().enumerate() {
        state.set_at(code, previous);
        let glyph = if code < 0x20 {
            if state.hold && state.mosaics {
                state.held
            } else {
                Glyph::SPACE
            }
        } else if state.mosaics && code & 0x20 != 0 {
            let mosaic = Glyph::Mosaic {
                code,
                separated: state.separated,
            };
            state.held = mosaic;
            mosaic
        } else {
            let set = if state.escaped {
                charsets.secondary
            } else {
                charsets.primary
            };
            Glyph::Char(set.g0_char(code))
        };
        cells[column] = state.cell(glyph);
        state.set_after(code);
        previous = Some(code);
    }
    (cells, doubled)
}
