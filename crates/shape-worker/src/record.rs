//! The records the shaping operations produce, in the order
//! `harness/reference_shape.h` produces them.

use std::io;
use triergon_harness_runner::records::{self, Sink};

/// One group of values, in the order `harness/reference_shape.h` produces them.
#[derive(Clone, Copy)]
pub enum Record {
    /// A face of the font file.
    Face(u32),
    /// A face the reader rejects.
    FaceError(u32),
    /// A text argument that does not parse.
    TextError(usize),
    /// A shaped text: its glyph count, then its glyphs.
    Text(usize),
    Glyph {
        id: u16,
        cluster: u32,
        x_advance: i32,
        y_advance: i32,
        x_offset: i32,
        y_offset: i32,
    },
    /// A face or text the candidate cannot shape; the reference always can.
    ShapeError(usize),
    /// A face's glyph count, then each glyph's extents.
    Glyphs(u16),
    /// Whether a glyph has extents, and its x and y bearing, width and height
    /// (zero without).
    Extents {
        id: u16,
        extents: Option<[i32; 4]>,
    },
    /// A glyph whose extents the candidate cannot read; the reference always
    /// can.
    ExtentsError(u16),
    /// A resolved line: its length, then directions, levels and the map.
    BidiLine(usize),
    Paragraph(bool),
    Level(u8),
    Map(usize),
    BidiLineError(usize),
    /// A simply shaped line: its length, then its characters.
    SimpleLine(usize),
    Char(u32),
    SimpleLineError(usize),
    Range(u32, u32),
    /// A code point's properties, in the reference's numbering.
    Point([i64; 11]),
    RangeError(usize),
}

/// A record's tag and the name the dump prints; the operations count their
/// packets and bytes themselves.
#[derive(Clone, Copy)]
pub struct Tag(u64, &'static str);

impl records::Kind for Tag {
    fn tag(self) -> u64 {
        self.0
    }

    fn name(self) -> &'static str {
        self.1
    }

    fn counted(self) -> bool {
        false
    }
}

/// Consumes the records of one operation.
pub trait Records: Sink<Tag> {
    /// One record: its tag, then its values, as the reference folds and
    /// prints them.
    #[inline]
    fn record(&mut self, record: Record) -> io::Result<()> {
        let mut row = |tag, name, values: &[i64]| {
            self.begin(Tag(tag, name))?;
            self.ints(values)?;
            self.end()
        };
        match record {
            Record::Face(i) => row(1, "face", &[i.into()]),
            Record::FaceError(i) => row(2, "face-error", &[i.into()]),
            Record::Text(n) => row(3, "text", &[n as i64]),
            Record::Glyph {
                id,
                cluster,
                x_advance,
                y_advance,
                x_offset,
                y_offset,
            } => row(
                4,
                "glyph",
                &[
                    id.into(),
                    cluster.into(),
                    x_advance.into(),
                    y_advance.into(),
                    x_offset.into(),
                    y_offset.into(),
                ],
            ),
            Record::TextError(i) => row(5, "text-error", &[i as i64]),
            Record::ShapeError(i) => row(6, "shape-error", &[i as i64]),
            Record::Glyphs(n) => row(7, "glyphs", &[n.into()]),
            Record::Extents { id, extents } => {
                let [x, y, w, h] = extents.unwrap_or_default().map(i64::from);
                let found = extents.is_some().into();
                row(8, "extents", &[id.into(), found, x, y, w, h])
            }
            Record::ExtentsError(id) => row(9, "extents-error", &[id.into()]),
            Record::BidiLine(n) => row(10, "line", &[n as i64]),
            Record::Paragraph(rtl) => row(11, "paragraph", &[rtl.into()]),
            Record::Level(l) => row(12, "level", &[l.into()]),
            Record::Map(i) => row(13, "map", &[i as i64]),
            Record::BidiLineError(i) => row(14, "line-error", &[i as i64]),
            Record::SimpleLine(n) => row(20, "line", &[n as i64]),
            Record::Char(c) => row(21, "char", &[c.into()]),
            Record::SimpleLineError(i) => row(22, "line-error", &[i as i64]),
            Record::Range(first, last) => row(30, "range", &[first.into(), last.into()]),
            Record::Point(values) => row(31, "point", &values),
            Record::RangeError(i) => row(32, "range-error", &[i as i64]),
        }
    }
}

impl<S: Sink<Tag>> Records for S {}
