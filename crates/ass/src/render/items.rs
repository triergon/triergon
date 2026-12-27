//! The script, face and shape run of each character of an event.
//! Translated from libass 0.17.5 (see `docs/provenance.md`).

use triergon_core::{BudgetVec, Result, WorkBudget};
use triergon_font::GlyphId;
use triergon_shape::Script as WritingScript;

use super::fonts::Library;
use super::text::Text;

/// What shaping needs of a character before it is shaped.
#[derive(Clone, Copy, Debug)]
pub(super) struct Itemised {
    pub(super) script: WritingScript,
    /// Its own glyph from the character map.
    pub(super) glyph: GlyphId,
    /// The face of its font that has the glyph.
    pub(super) face: u16,
    /// The shape run it belongs to.
    pub(super) run: u32,
}

/// Each character's script, face and shape run, into `items`.
pub(super) fn find_runs(
    text: &Text,
    library: &mut Library,
    whole_text: bool,
    work: &mut WorkBudget,
    items: &mut BudgetVec<Itemised>,
) -> Result<()> {
    let chars = text.chars();
    items.clear();
    items.try_reserve_exact(chars.len())?;
    for c in chars {
        // HarfBuzz gives no script to what is not a scalar value.
        let script = char::from_u32(c.symbol).map_or(WritingScript::UNKNOWN, WritingScript::of);
        items
            .try_push(Itemised {
                script,
                glyph: GlyphId(0),
                face: 0,
                run: 0,
            })
            .map_err(|e| e.error)?;
    }
    inherit_scripts(items);
    let items = items.as_mut_slice();
    let mut run = 0;
    for (i, c) in chars.iter().enumerate() {
        let ignorable = is_ignorable(c.symbol);
        if c.drawing.is_none() && !ignorable {
            let (face, glyph) = library.glyph(c.font, c.symbol, work)?;
            // A font holds at most `MAX_FACES` faces.
            items[i].face = face as u16;
            items[i].glyph = glyph;
        }
        if i > 0 {
            let (previous, last) = (&chars[i - 1], items[i - 1]);
            if previous.font != c.font
                || (!ignorable && last.face != items[i].face)
                || last.script != items[i].script
                || c.starts_run
                || (!whole_text && text.style(c).spacing != 0.0)
                || text.style(previous).decorations != text.style(c).decorations
            {
                run += 1;
            } else if ignorable {
                items[i].face = last.face;
            }
        }
        items[i].run = run;
    }
    Ok(())
}

/// Common and Inherited scripts take the script before them, or after them
/// at the start.
fn inherit_scripts(items: &mut [Itemised]) {
    let inherits = |s: WritingScript| s == WritingScript::COMMON || s == WritingScript::INHERITED;
    let mut last = WritingScript::UNKNOWN;
    let mut backwards = false;
    for item in items.iter_mut() {
        if inherits(item.script) {
            if last == WritingScript::UNKNOWN {
                backwards = true;
            } else {
                item.script = last;
            }
        } else {
            last = item.script;
        }
    }
    if !backwards {
        return;
    }
    let mut last = WritingScript::UNKNOWN;
    for item in items.iter_mut().rev() {
        if inherits(item.script) {
            if last != WritingScript::UNKNOWN {
                item.script = last;
            }
        } else {
            last = item.script;
        }
    }
}

/// Code points HarfBuzz replaces by an empty glyph whatever the font maps
/// them to.
const fn is_ignorable(symbol: u32) -> bool {
    match symbol >> 8 {
        0x00 => symbol == 0x00ad,
        0x03 => symbol == 0x034f,
        0x06 => symbol == 0x061c,
        0x17 => matches!(symbol, 0x17b4..=0x17b5),
        0x18 => matches!(symbol, 0x180b..=0x180e),
        0x20 => matches!(symbol, 0x200b..=0x200f | 0x202a..=0x202e | 0x2060..=0x206f),
        0xfe => matches!(symbol, 0xfe00..=0xfe0f | 0xfeff),
        0xff => matches!(symbol, 0xfff0..=0xfff8),
        0x1d1 => matches!(symbol, 0x1d173..=0x1d17a),
        _ => matches!(symbol, 0xe0000..=0xe0fff),
    }
}

/// The language libass shapes a script in when the script names none; `c`
/// for the rest, the C locale's default.
fn script_language(script: WritingScript) -> &'static str {
    match &script.to_bytes() {
        b"Arab" => "ar",
        b"Armn" => "hy",
        b"Beng" => "bn",
        b"Cans" => "iu",
        b"Cher" => "chr",
        b"Copt" => "cop",
        b"Cyrl" => "ru",
        b"Deva" => "hi",
        b"Geor" => "ka",
        b"Grek" => "el",
        b"Gujr" => "gu",
        b"Guru" => "pa",
        b"Hang" => "ko",
        b"Hebr" => "he",
        b"Hira" | b"Kana" => "ja",
        b"Knda" => "kn",
        b"Laoo" => "lo",
        b"Latn" => "en",
        b"Mlym" => "ml",
        b"Mong" => "mn",
        b"Orya" => "or",
        b"Syrc" => "syr",
        b"Taml" => "ta",
        b"Telu" => "te",
        b"Thai" => "th",
        b"Tibt" => "bo",
        b"Ethi" => "am",
        b"Khmr" => "km",
        b"Mymr" => "my",
        b"Sinh" => "si",
        b"Thaa" => "dv",
        b"Buhd" => "bku",
        b"Hano" => "hnn",
        b"Tglg" => "tl",
        b"Tagb" => "tbw",
        b"Ugar" => "uga",
        b"Bugi" => "bug",
        b"Xpeo" => "peo",
        b"Sylo" => "syl",
        b"Nkoo" => "nko",
        _ => "c",
    }
}

/// The language a run is shaped in, zero padded: the `Language` header,
/// else the script's own.
pub(super) fn language_code(header: Option<&[u8]>, script: WritingScript) -> [u8; 4] {
    let code = header.unwrap_or_else(|| script_language(script).as_bytes());
    let mut padded = [0; 4];
    for (to, from) in padded.iter_mut().zip(code) {
        *to = *from;
    }
    padded
}
