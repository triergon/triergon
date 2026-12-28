//! The naming table (OpenType `name`), decoded lazily.

use crate::cmap::CharEncoding;
use crate::read::{Reader, slice, u16_at};
use triergon_core::Result;

/// A naming-table record's name identifier (OpenType `name`, "Name IDs").
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum NameId {
    /// 0: the copyright notice.
    Copyright,
    /// 1: the family name.
    Family,
    /// 2: the subfamily (style) name.
    Subfamily,
    /// 3: the unique font identifier.
    UniqueId,
    /// 4: the full name.
    FullName,
    /// 5: the version string.
    Version,
    /// 6: the PostScript name.
    PostScript,
    /// 7: the trademark.
    Trademark,
    /// 8: the manufacturer.
    Manufacturer,
    /// 9: the designer.
    Designer,
    /// 10: the description.
    Description,
    /// 11: the vendor's URL.
    VendorUrl,
    /// 12: the designer's URL.
    DesignerUrl,
    /// 13: the licence description.
    License,
    /// 14: the licence URL.
    LicenseUrl,
    /// 16: the typographic family name.
    TypographicFamily,
    /// 17: the typographic subfamily name.
    TypographicSubfamily,
    /// 18: the compatible full name (Macintosh).
    CompatibleFull,
    /// 19: the sample text.
    SampleText,
    /// 20: the PostScript CID findfont name.
    PostScriptCid,
    /// 21: the WWS family name.
    WwsFamily,
    /// 22: the WWS subfamily name.
    WwsSubfamily,
    /// Any other identifier, including font-specific ones from 256.
    Other(u16),
}

impl NameId {
    /// The identifier a record stores as `id`.
    pub(crate) const fn from_id(id: u16) -> Self {
        match id {
            0 => Self::Copyright,
            1 => Self::Family,
            2 => Self::Subfamily,
            3 => Self::UniqueId,
            4 => Self::FullName,
            5 => Self::Version,
            6 => Self::PostScript,
            7 => Self::Trademark,
            8 => Self::Manufacturer,
            9 => Self::Designer,
            10 => Self::Description,
            11 => Self::VendorUrl,
            12 => Self::DesignerUrl,
            13 => Self::License,
            14 => Self::LicenseUrl,
            16 => Self::TypographicFamily,
            17 => Self::TypographicSubfamily,
            18 => Self::CompatibleFull,
            19 => Self::SampleText,
            20 => Self::PostScriptCid,
            21 => Self::WwsFamily,
            22 => Self::WwsSubfamily,
            other => Self::Other(other),
        }
    }

    /// The identifier the record stores.
    pub const fn id(self) -> u16 {
        match self {
            Self::Copyright => 0,
            Self::Family => 1,
            Self::Subfamily => 2,
            Self::UniqueId => 3,
            Self::FullName => 4,
            Self::Version => 5,
            Self::PostScript => 6,
            Self::Trademark => 7,
            Self::Manufacturer => 8,
            Self::Designer => 9,
            Self::Description => 10,
            Self::VendorUrl => 11,
            Self::DesignerUrl => 12,
            Self::License => 13,
            Self::LicenseUrl => 14,
            Self::TypographicFamily => 16,
            Self::TypographicSubfamily => 17,
            Self::CompatibleFull => 18,
            Self::SampleText => 19,
            Self::PostScriptCid => 20,
            Self::WwsFamily => 21,
            Self::WwsSubfamily => 22,
            Self::Other(id) => id,
        }
    }
}

/// The platform of a naming-table or `cmap` encoding record.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Platform {
    /// 0: Unicode.
    Unicode,
    /// 1: Macintosh.
    Macintosh,
    /// 2: ISO (deprecated); its records are UTF-16BE like Unicode-platform ones.
    Iso,
    /// 3: Windows.
    Windows,
    /// 4: custom.
    Custom,
    /// Any other platform number.
    Other(u16),
}

impl Platform {
    /// The platform a record stores as `id`.
    pub(crate) const fn from_id(id: u16) -> Self {
        match id {
            0 => Self::Unicode,
            1 => Self::Macintosh,
            2 => Self::Iso,
            3 => Self::Windows,
            4 => Self::Custom,
            other => Self::Other(other),
        }
    }

    /// The platform number a record stores.
    pub const fn id(self) -> u16 {
        match self {
            Self::Unicode => 0,
            Self::Macintosh => 1,
            Self::Iso => 2,
            Self::Windows => 3,
            Self::Custom => 4,
            Self::Other(id) => id,
        }
    }
}

const RECORD: usize = 12;

/// A validated naming table: records and string storage stay in the font bytes.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Names {
    records: usize,
    count: u16,
    storage: usize,
    end: usize,
}

impl Names {
    /// Reads the table header at `offset..offset + len` of the file.
    pub(crate) fn new(data: &[u8], offset: usize, len: usize) -> Result<Self> {
        let table = slice(data, offset, len)?;
        let mut r = Reader::new(table);
        // Any version reads as format 0, records first.
        r.u16()?;
        let count = r.u16()?;
        let storage = usize::from(r.u16()?);
        r.skip(usize::from(count) * RECORD)?;
        Ok(Self {
            records: offset + 6,
            count,
            storage: offset + storage,
            end: offset + len,
        })
    }

    #[cfg(test)]
    pub(crate) const fn len(self) -> u16 {
        self.count
    }

    /// Record `index`, or `None` past the end or when its string is empty or lies
    /// outside the string storage: [`crate::Font::names`] and the face's name
    /// selection skip such records.
    pub(crate) fn record(self, data: &[u8], index: u16) -> Option<NameRecord<'_>> {
        if index >= self.count {
            return None;
        }
        let at = self.records + RECORD * usize::from(index);
        let field = |n: usize| u16_at(data, at + 2 * n);
        let start = self.storage + usize::from(field(5)?);
        let end = start + usize::from(field(4)?);
        let records_end = self.records + RECORD * usize::from(self.count);
        if start == end || start < records_end || end > self.end {
            return None;
        }
        Some(NameRecord {
            platform: Platform::from_id(field(0)?),
            encoding_id: field(1)?,
            language: Language(field(2)?),
            name_id: NameId::from_id(field(3)?),
            bytes: data.get(start..end)?,
        })
    }

    /// The usable records, in table order.
    pub(crate) fn records(self, data: &[u8]) -> impl Iterator<Item = NameRecord<'_>> + '_ {
        (0..self.count).filter_map(move |i| self.record(data, i))
    }

    /// The preferred record for `name_id`: the last English Windows record,
    /// else the first Windows one, unless a Macintosh record exists and the Windows
    /// one is not English; then the last English (or Roman) Macintosh record; then
    /// the last Unicode-platform record.
    pub(crate) fn preferred(self, data: &[u8], name_id: NameId) -> Option<NameRecord<'_>> {
        let (mut windows, mut english) = (None, false);
        let (mut mac_english, mut mac_roman, mut unicode) = (None, None, None);
        for record in self.records(data).filter(|r| r.name_id == name_id) {
            match record.platform {
                Platform::Unicode | Platform::Iso => unicode = Some(record),
                Platform::Macintosh if record.language == Language::MACINTOSH_ENGLISH => {
                    mac_english = Some(record);
                }
                Platform::Macintosh if record.encoding() == CharEncoding::MacRoman => {
                    mac_roman = Some(record);
                }
                Platform::Windows
                    if (windows.is_none() || record.language.is_windows_english())
                        && matches!(
                            record.encoding(),
                            CharEncoding::Symbol
                                | CharEncoding::Unicode
                                | CharEncoding::UnicodeFull
                        ) =>
                {
                    english = record.language.is_windows_english();
                    windows = Some(record);
                }
                _ => {}
            }
        }
        let mac = mac_english.or(mac_roman);
        match windows {
            Some(windows) if mac.is_none() || english => Some(windows),
            _ => mac.or(unicode),
        }
    }
}

/// One naming-table record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NameRecord<'a> {
    /// The platform the encoding and language numbers belong to.
    pub platform: Platform,
    /// The platform-specific encoding number; [`NameRecord::encoding`] reads it.
    pub encoding_id: u16,
    /// The platform-specific language number.
    pub language: Language,
    /// What the string names.
    pub name_id: NameId,
    /// The encoded string.
    pub bytes: &'a [u8],
}

/// A name record's platform-specific language number: a Windows LCID, or a
/// Macintosh language code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Language(pub u16);

impl Language {
    /// Windows LCID 0x0409, English (United States).
    pub(crate) const WINDOWS_ENGLISH_US: Self = Self(0x0409);
    /// Macintosh language 0, English.
    pub(crate) const MACINTOSH_ENGLISH: Self = Self(0);

    /// Whether a Windows LCID's primary language (its low ten bits) is English.
    pub(crate) const fn is_windows_english(self) -> bool {
        self.0 & 0x3ff == 0x09
    }
}

impl<'a> NameRecord<'a> {
    /// What the platform and encoding number mean.
    pub const fn encoding(&self) -> CharEncoding {
        CharEncoding::of(self.platform, self.encoding_id)
    }

    /// Whether the record is UTF-16BE: the Unicode, ISO and Windows platforms.
    const fn is_utf16(&self) -> bool {
        matches!(
            self.platform,
            Platform::Unicode | Platform::Iso | Platform::Windows
        )
    }

    /// Whether this crate decodes the record: UTF-16BE platforms, and Macintosh
    /// Roman (encoding 0) as Mac OS Roman.
    fn is_decodable(&self) -> bool {
        self.is_utf16() || self.encoding() == CharEncoding::MacRoman
    }

    /// The decoded characters. Unpaired UTF-16 surrogates become U+FFFD; an odd
    /// final byte is dropped. Records other than UTF-16BE ones and Macintosh
    /// Roman ones (encoding 0) yield nothing.
    pub fn chars(&self) -> NameChars<'a> {
        NameChars {
            bytes: if self.is_decodable() { self.bytes } else { &[] },
            utf16: self.is_utf16(),
        }
    }

    /// The raw code units: 16-bit units for UTF-16BE platforms, bytes
    /// otherwise.
    pub(crate) fn code_units(&self) -> impl Iterator<Item = u16> + 'a {
        let width = if self.is_utf16() { 2 } else { 1 };
        self.bytes.chunks_exact(width).map(move |unit| match unit {
            [high, low] => u16::from_be_bytes([*high, *low]),
            [byte] => u16::from(*byte),
            _ => 0,
        })
    }

    /// The name in ASCII, as FreeType reports a face's family and style
    /// names: the code units up to a NUL, each outside 32..=127 as `?`.
    pub fn ascii(&self) -> impl Iterator<Item = char> + 'a {
        self.code_units().take_while(|&u| u != 0).map(|u| {
            u8::try_from(u)
                .ok()
                .filter(|b| (32..=127).contains(b))
                .map_or('?', char::from)
        })
    }

    /// The name as a PostScript name: its code units that are printable ASCII
    /// (33..=126) other than `[](){}<>/%`.
    pub fn postscript(&self) -> impl Iterator<Item = char> + 'a {
        self.code_units()
            .filter_map(|u| u8::try_from(u).ok())
            .filter(|&b| (33..=126).contains(&b) && !b"[](){}<>/%".contains(&b))
            .map(char::from)
    }

    /// Whether the decoded string equals `text` ignoring ASCII case.
    pub fn eq_ignore_ascii_case(&self, text: &str) -> bool {
        let mut chars = self.chars();
        text.chars()
            .all(|c| chars.next().is_some_and(|n| n.eq_ignore_ascii_case(&c)))
            && chars.next().is_none()
    }
}

/// Characters of a [`NameRecord`].
#[derive(Clone, Debug)]
pub struct NameChars<'a> {
    bytes: &'a [u8],
    utf16: bool,
}

impl Iterator for NameChars<'_> {
    type Item = char;

    fn next(&mut self) -> Option<char> {
        if !self.utf16 {
            let (&byte, rest) = self.bytes.split_first()?;
            self.bytes = rest;
            return Some(mac_roman(byte));
        }
        let unit = |bytes: &[u8]| Some(u16::from_be_bytes(*bytes.first_chunk()?));
        let first = unit(self.bytes)?;
        self.bytes = &self.bytes[2..];
        if !(0xd800..0xdc00).contains(&first) {
            return Some(char::from_u32(u32::from(first)).unwrap_or('\u{fffd}'));
        }
        match unit(self.bytes) {
            Some(second @ 0xdc00..0xe000) => {
                self.bytes = &self.bytes[2..];
                let scalar =
                    0x1_0000 + ((u32::from(first) - 0xd800) << 10) + u32::from(second) - 0xdc00;
                Some(char::from_u32(scalar).unwrap_or('\u{fffd}'))
            }
            _ => Some('\u{fffd}'),
        }
    }
}

/// Mac OS Roman, bytes 0x80 to 0xFF (Unicode's ROMAN.TXT mapping).
const MAC_ROMAN_HIGH: [char; 128] = [
    'Ä', 'Å', 'Ç', 'É', 'Ñ', 'Ö', 'Ü', 'á', 'à', 'â', 'ä', 'ã', 'å', 'ç', 'é', 'è', //
    'ê', 'ë', 'í', 'ì', 'î', 'ï', 'ñ', 'ó', 'ò', 'ô', 'ö', 'õ', 'ú', 'ù', 'û', 'ü', //
    '†', '°', '¢', '£', '§', '•', '¶', 'ß', '®', '©', '™', '´', '¨', '≠', 'Æ', 'Ø', //
    '∞', '±', '≤', '≥', '¥', 'µ', '∂', '∑', '∏', 'π', '∫', 'ª', 'º', 'Ω', 'æ', 'ø', //
    '¿', '¡', '¬', '√', 'ƒ', '≈', '∆', '«', '»', '…', '\u{a0}', 'À', 'Ã', 'Õ', 'Œ', 'œ', //
    '–', '—', '“', '”', '‘', '’', '÷', '◊', 'ÿ', 'Ÿ', '⁄', '€', '‹', '›', 'ﬁ', 'ﬂ', //
    '‡', '·', '‚', '„', '‰', 'Â', 'Ê', 'Á', 'Ë', 'È', 'Í', 'Î', 'Ï', 'Ì', 'Ó', 'Ô', //
    '\u{f8ff}', 'Ò', 'Ú', 'Û', 'Ù', 'ı', 'ˆ', '˜', '¯', '˘', '˙', '˚', '¸', '˝', '˛', 'ˇ', //
];

fn mac_roman(byte: u8) -> char {
    match byte.checked_sub(0x80) {
        Some(high) => MAC_ROMAN_HIGH[usize::from(high)],
        None => char::from(byte),
    }
}

#[cfg(test)]
mod tests {
    use super::{Language, NameId, NameRecord, Names, Platform};

    fn record(platform: u16, encoding: u16, bytes: &[u8]) -> NameRecord<'_> {
        NameRecord {
            platform: Platform::from_id(platform),
            encoding_id: encoding,
            language: Language(0),
            name_id: NameId::Family,
            bytes,
        }
    }

    #[test]
    fn utf16_surrogates_and_mac_roman_decode() {
        let windows = record(
            3,
            1,
            &[0, b'A', 0xd8, 0x3d, 0xde, 0x00, 0xd8, 0x00, 0, b'z', 1],
        );
        assert_eq!(windows.chars().collect::<String>(), "A😀\u{fffd}z");
        let mac = record(1, 0, b"Caf\x8e");
        assert_eq!(mac.chars().collect::<String>(), "Café");
        assert!(mac.eq_ignore_ascii_case("CAFé"));
        assert!(!mac.eq_ignore_ascii_case("Caf"));
        assert!(!mac.eq_ignore_ascii_case("Caféx"));
        assert_eq!(record(1, 1, b"x").chars().count(), 0);
    }

    #[test]
    fn records_outside_storage_are_empty() {
        // Two records; the second points past the table end.
        let mut table = vec![0, 0, 0, 2, 0, 30];
        for (offset, len) in [(0_u16, 2_u16), (2, 4)] {
            for field in [3_u16, 1, 0x409, 1, len, offset] {
                table.extend(field.to_be_bytes());
            }
        }
        table.extend([0, b'X', 0]);
        let names = Names::new(&table, 0, table.len()).unwrap();
        assert_eq!(names.len(), 2);
        assert_eq!(names.record(&table, 0).unwrap().bytes, [0, b'X']);
        assert_eq!(names.record(&table, 1), None);
        assert_eq!(names.records(&table).count(), 1);
        assert_eq!(
            names.preferred(&table, NameId::Family).unwrap().bytes,
            [0, b'X']
        );
        assert_eq!(
            (
                NameId::from_id(6),
                NameId::PostScript.id(),
                NameId::from_id(300).id()
            ),
            (NameId::PostScript, 6, 300)
        );
        assert!(Names::new(&table, 0, 20).is_err());
    }
}
