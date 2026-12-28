//! Parser for a tx3g sample description (the ETSI TS 126 245 text sample
//! entry): display defaults, default style, font table and child boxes. The
//! caller names the layout; nothing is inferred and no inherited style is
//! guessed.
use super::Modifier;
use std::ops::Range;
use triergon_core::{BudgetVec, Bytes};

mod job;
pub use job::{ConfigJob, ConfigStatus};

/// How the description bytes are laid out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfigLayout {
    /// The sample entry body after its box header: 6 reserved zero bytes and
    /// the data reference index, then the defaults record and child boxes.
    SampleEntryBody,
    /// The 30-byte defaults record, from the display flags on, then child
    /// boxes.
    DefaultsRecord,
}
/// Resource bounds of one [`ConfigJob`].
#[derive(Clone, Copy, Debug)]
pub struct ConfigLimits {
    /// Description bytes; more is `Error::Limit` from [`ConfigJob::new`].
    /// Default 1 MiB.
    pub max_bytes: usize,
    /// `ftab` entries; more is `Error::Policy`. Default 4096.
    pub max_fonts: usize,
    /// Child boxes, `ftab` included; more is `Error::Policy`. Default 4096.
    pub max_boxes: usize,
}
impl Default for ConfigLimits {
    fn default() -> Self {
        Self {
            max_bytes: 1024 * 1024,
            max_fonts: 4096,
            max_boxes: 4096,
        }
    }
}
/// A style record: the style of a character range.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StyleRecord {
    /// Start offset in characters.
    pub start: u16,
    /// Exclusive end offset in characters.
    pub end: u16,
    /// Font identifier, an entry of the `ftab`.
    pub font_id: u16,
    /// Face style flags: bit 0 bold, bit 1 italic, bit 2 underline.
    pub face_flags: u8,
    /// Font size in pixels.
    pub font_size: u8,
    /// Text colour as red, green, blue and alpha bytes.
    pub rgba: [u8; 4],
}
/// The fixed fields of the sample description.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Defaults {
    /// The sample entry's data reference index; `None` for
    /// [`ConfigLayout::DefaultsRecord`].
    pub data_reference_index: Option<u16>,
    /// Display flags as written.
    pub display_flags: u32,
    /// Horizontal justification, −1 to 1: 0 left, 1 centred, −1 right.
    pub horizontal: i8,
    /// Vertical justification, −1 to 1: 0 top, 1 centred, −1 bottom.
    pub vertical: i8,
    /// Background colour as red, green, blue and alpha bytes.
    pub background: [u8; 4],
    /// Default text box: top, left, bottom and right as written.
    pub text_box: [i16; 4],
    /// Default style; its character range is always `0..0`.
    pub style: StyleRecord,
}
/// One `ftab` entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FontRecord {
    /// Font identifier.
    pub id: u16,
    /// Byte range of the font name in `Configuration::raw`.
    pub name_range: Range<usize>,
}
/// A parsed sample description.
#[derive(Debug)]
pub struct Configuration {
    /// The description bytes; every range points into them.
    pub raw: Bytes,
    /// The layout the bytes were read in.
    pub layout: ConfigLayout,
    /// The fixed fields.
    pub defaults: Defaults,
    /// `ftab` entries in order.
    pub fonts: BudgetVec<FontRecord>,
    /// Child boxes after the fixed fields in order, `ftab` and unknown boxes
    /// included, each with its whole byte range in `raw`.
    pub boxes: BudgetVec<Modifier>,
}
