//! The records an operation writes, and their two forms: the ordered work digest of
//! the harness protocol and the line format of the reference worker's dump.

use std::io::{self, Write};
use triergon_font::compat::libass::Band;
use triergon_font::{Charmap, Orientation, Outline, PointKind};
use triergon_harness_protocol::digest::{fold, fold_framed, signed};
use triergon_harness_runner::Totals;
use triergon_harness_runner::records::ABSENT;

/// libass's synthetic styles, in the order it applies them to a glyph, by the
/// value the digest folds.
#[derive(Clone, Copy)]
pub enum Style {
    Bold = 0,
    Oblique = 1,
    Both = 2,
}

impl Style {
    pub const ALL: [Self; 3] = [Self::Bold, Self::Oblique, Self::Both];
}

/// What a record reports: the tag the digest folds and the word that starts the
/// dump's line.
#[derive(Clone, Copy)]
pub struct Kind {
    tag: u64,
    /// The style of a styled glyph, which the digest folds after the tag.
    style: Option<Style>,
    word: &'static str,
}

impl Kind {
    pub const FACE: Self = Self::new(1, "face");
    /// A face the reader rejects.
    pub const FACE_ERROR: Self = Self::new(2, "face");
    pub const FAMILY: Self = Self::new(3, "family");
    pub const STYLE_NAME: Self = Self::new(4, "style");
    pub const POSTSCRIPT: Self = Self::new(5, "postscript");
    pub const WEIGHT: Self = Self::new(6, "weight");
    pub const NAME: Self = Self::new(7, "name");
    pub const CHARMAP: Self = Self::new(8, "charmap");
    pub const MAP: Self = Self::new(9, "map");
    pub const TEXT_CHARMAP: Self = Self::new(10, "textmap");
    pub const KERN: Self = Self::new(11, "kern");
    pub const GLYPH: Self = Self::new(12, "glyph");
    /// A glyph the reader rejects.
    pub const GLYPH_ERROR: Self = Self::new(13, "glyph");
    /// The mappings of a charmap ended with an error.
    pub const MAP_ERROR: Self = Self::new(14, "map");
    /// A face of the scaled and hinted operations.
    pub const SIZED_FACE: Self = Self::new(20, "face");
    pub const SIZE: Self = Self::new(21, "size");
    /// A size the face cannot be loaded at.
    pub const SIZE_ERROR: Self = Self::new(22, "size");
    pub const SCALED_GLYPH: Self = Self::new(23, "glyph");
    pub const HINTED: Self = Self::new(25, "hinted");
    pub const VERTICAL: Self = Self::new(26, "vertical");
    pub const DEFAULT: Self = Self::new(27, "default");
    /// The next of several heights a face is requested at in turn.
    pub const REQUEST: Self = Self::new(28, "request");

    const fn new(tag: u64, word: &'static str) -> Self {
        Self {
            tag,
            style: None,
            word,
        }
    }

    /// A synthetic style of the last scaled glyph.
    pub const fn styled(style: Style) -> Self {
        Self {
            tag: 24,
            style: Some(style),
            word: match style {
                Style::Bold => "bold",
                Style::Oblique => "oblique",
                Style::Both => "both",
            },
        }
    }
}

/// One form of the records of an operation: each a kind and its values, in the
/// order `harness/reference_font.h` produces them, then its end.
pub trait Sink {
    fn begin(&mut self, kind: Kind, values: &[i64]) -> io::Result<()>;
    fn numbers(&mut self, values: &[i64]) -> io::Result<()>;
    fn bytes(&mut self, bytes: &[u8]) -> io::Result<()>;
    /// A name, `None` where the face has none.
    fn text(&mut self, text: Option<&str>) -> io::Result<()>;
    /// A decoration band under its name, which the digest leaves out; `None` where
    /// the face has none.
    fn band(&mut self, name: &str, band: Option<Band>) -> io::Result<()>;
    /// `None` where the face has no charmap for text.
    fn charmap(&mut self, charmap: Option<Charmap<'_>>) -> io::Result<()>;
    /// `values` values that cannot be loaded, one word in the dump.
    fn error(&mut self, values: usize) -> io::Result<()>;
    /// Contours, points, contour ends, then x, y and tag of every point. The totals
    /// count the outline and its points.
    fn outline(&mut self, outline: &Outline) -> io::Result<()>;
    /// The outline's orientation, then the outline.
    fn oriented(&mut self, outline: &Outline) -> io::Result<()>;
    /// Counts a glyph recorded without an outline.
    fn count(&mut self);
    fn end(&mut self) -> io::Result<()>;

    /// A record of numbers alone.
    fn line(&mut self, kind: Kind, values: &[i64]) -> io::Result<()> {
        self.begin(kind, values)?;
        self.end()
    }

    /// A record of what the reader rejects.
    fn rejected(&mut self, kind: Kind, values: &[i64]) -> io::Result<()> {
        self.begin(kind, values)?;
        self.error(0)?;
        self.end()
    }
}

const fn point_tag(kind: PointKind) -> u8 {
    match kind {
        PointKind::Quadratic => 0,
        PointKind::On => 1,
        PointKind::Cubic => 2,
    }
}

/// An orientation's folded value and dump word, as the reference worker
/// maps them.
fn orientation(outline: &Outline) -> (u64, &'static str) {
    match outline.orientation() {
        Orientation::TrueType => (0, "truetype"),
        Orientation::PostScript => (1, "postscript"),
        Orientation::None => (2, "none"),
    }
}

/// A charmap's platform, encoding and subtable format, -1 for one that is not a
/// `cmap` subtable.
fn charmap_numbers(charmap: Charmap<'_>) -> [i64; 3] {
    [
        charmap.platform().id().into(),
        charmap.encoding_id().into(),
        charmap.kind().format_number().map_or(-1, i64::from),
    ]
}

/// The digest, in which an absent value folds as [`ABSENT`]. The totals count glyph
/// outlines (or advances) and their points.
impl Sink for Totals {
    #[inline]
    fn begin(&mut self, kind: Kind, values: &[i64]) -> io::Result<()> {
        fold(&mut self.digest, kind.tag);
        if let Some(style) = kind.style {
            fold(&mut self.digest, style as u64);
        }
        self.numbers(values)
    }

    #[inline]
    fn numbers(&mut self, values: &[i64]) -> io::Result<()> {
        for &value in values {
            fold(&mut self.digest, signed(value));
        }
        Ok(())
    }

    fn bytes(&mut self, bytes: &[u8]) -> io::Result<()> {
        fold_framed(&mut self.digest, bytes);
        Ok(())
    }

    fn text(&mut self, text: Option<&str>) -> io::Result<()> {
        match text {
            Some(text) => self.bytes(text.as_bytes()),
            None => self.error(1),
        }
    }

    fn band(&mut self, _: &str, band: Option<Band>) -> io::Result<()> {
        match band {
            Some(b) => self.numbers(&[b.y_min.into(), b.y_max.into()]),
            None => self.error(1),
        }
    }

    fn charmap(&mut self, charmap: Option<Charmap<'_>>) -> io::Result<()> {
        match charmap {
            Some(charmap) => self.numbers(&charmap_numbers(charmap)),
            None => self.error(1),
        }
    }

    fn error(&mut self, values: usize) -> io::Result<()> {
        for _ in 0..values {
            fold(&mut self.digest, ABSENT);
        }
        Ok(())
    }

    fn outline(&mut self, outline: &Outline) -> io::Result<()> {
        let (ends, points) = (outline.contour_ends(), outline.points());
        fold(&mut self.digest, ends.len() as u64);
        fold(&mut self.digest, points.len() as u64);
        for &end in ends {
            fold(&mut self.digest, end.into());
        }
        for p in points {
            let tag = point_tag(p.kind).into();
            self.numbers(&[p.point.x.into(), p.point.y.into(), tag])?;
        }
        self.packets += 1;
        self.bytes += points.len() as u64;
        Ok(())
    }

    fn oriented(&mut self, outline: &Outline) -> io::Result<()> {
        fold(&mut self.digest, orientation(outline).0);
        self.outline(outline)
    }

    fn count(&mut self) {
        self.packets += 1;
    }

    #[inline]
    fn end(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Writes each record as one line, for diffing against the reference's dump.
pub struct Dump<W>(pub W);

impl<W: Write> Sink for Dump<W> {
    fn begin(&mut self, kind: Kind, values: &[i64]) -> io::Result<()> {
        write!(self.0, "{}", kind.word)?;
        self.numbers(values)
    }

    fn numbers(&mut self, values: &[i64]) -> io::Result<()> {
        values.iter().try_for_each(|v| write!(self.0, " {v}"))
    }

    fn bytes(&mut self, bytes: &[u8]) -> io::Result<()> {
        write!(self.0, " ")?;
        triergon_harness_protocol::write_hex(&mut self.0, bytes)
    }

    fn text(&mut self, text: Option<&str>) -> io::Result<()> {
        write!(self.0, " {}", text.unwrap_or("-"))
    }

    fn band(&mut self, name: &str, band: Option<Band>) -> io::Result<()> {
        match band {
            Some(b) => write!(self.0, " {name} {} {}", b.y_min, b.y_max),
            None => write!(self.0, " {name} -"),
        }
    }

    fn charmap(&mut self, charmap: Option<Charmap<'_>>) -> io::Result<()> {
        match charmap {
            Some(charmap) => self.numbers(&charmap_numbers(charmap)),
            None => write!(self.0, " -"),
        }
    }

    fn error(&mut self, _: usize) -> io::Result<()> {
        write!(self.0, " error")
    }

    fn outline(&mut self, outline: &Outline) -> io::Result<()> {
        let ends = outline.contour_ends();
        write!(self.0, " {} |", ends.len())?;
        for end in ends {
            write!(self.0, " {end}")?;
        }
        write!(self.0, " |")?;
        for p in outline.points() {
            let (x, y, tag) = (p.point.x, p.point.y, point_tag(p.kind));
            write!(self.0, " {x} {y} {tag}")?;
        }
        Ok(())
    }

    fn oriented(&mut self, outline: &Outline) -> io::Result<()> {
        write!(self.0, " {}", orientation(outline).1)?;
        self.outline(outline)
    }

    fn count(&mut self) {}

    fn end(&mut self) -> io::Result<()> {
        writeln!(self.0)
    }
}
