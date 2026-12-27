//! Fonts embedded in `[Fonts]` with SSA's uuencode variant.
//! Translated from libass 0.17.5 (see `docs/provenance.md`).

use triergon_core::{BudgetVec, Bytes, Result};

use super::Script;

/// A decoded embedded font.
#[derive(Clone, Debug)]
pub struct EmbeddedFont {
    /// The name after `fontname:`.
    pub name: Bytes,
    /// The decoded font file.
    pub data: Bytes,
}

/// A `fontname:` line and the encoded lines collected after it.
#[derive(Debug)]
pub(super) struct PendingFont {
    name: Bytes,
    encoded: BudgetVec<u8>,
}

/// Decodes SSA's font encoding: each group of four characters carries 24 bits,
/// six per character as `c - 33`; a final group of two or three characters
/// carries one or two bytes, and a single character is malformed.
fn decode(encoded: &[u8], out: &mut BudgetVec<u8>) -> Result<bool> {
    if encoded.len() % 4 == 1 {
        return Ok(false);
    }
    out.try_reserve_exact(encoded.len() / 4 * 3 + (encoded.len() % 4).saturating_sub(1))?;
    for group in encoded.chunks(4) {
        let value = group.iter().enumerate().fold(0_u32, |v, (i, &c)| {
            v | (u32::from(c.wrapping_sub(33)) & 63) << (6 * (3 - i))
        });
        let bytes = value.to_be_bytes();
        out.try_extend_from_slice(&bytes[1..group.len()])?;
    }
    Ok(true)
}

impl Script {
    /// A `[Fonts]` line: a `fontname:` line starts a font and ends the
    /// previous one; other lines append to the current font, or are ignored
    /// before any.
    pub(super) fn fonts_line(&mut self, line: &[u8]) -> Result<()> {
        if let Some(name) = line.strip_prefix(b"fontname:") {
            self.decode_font()?;
            self.pending_font = Some(PendingFont {
                name: Bytes::copy_from_slice(&self.budget, crate::scan::trim_start(name))?,
                encoded: BudgetVec::new(&self.budget),
            });
        } else if let Some(font) = &mut self.pending_font
            && self.extract_fonts
        {
            // Without extraction the data would be decoded and dropped.
            font.encoded.try_extend_from_slice(line)?;
        }
        Ok(())
    }

    /// Decodes the pending font and, when fonts are extracted and the result
    /// is not empty, keeps it. It stays pending when the budget refuses it.
    pub(super) fn decode_font(&mut self) -> Result<()> {
        if let Some(font) = &self.pending_font
            && self.extract_fonts
        {
            let mut data = BudgetVec::new(&self.budget);
            if decode(font.encoded.as_slice(), &mut data)? && !data.is_empty() {
                let font = EmbeddedFont {
                    name: font.name.clone(),
                    data: data.freeze().map_err(|e| e.error)?,
                };
                self.fonts.try_push(font).map_err(|e| e.error)?;
            }
        }
        self.pending_font = None;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::decode;
    use crate::{Options, Script};
    use triergon_core::{Budget, BudgetVec};

    #[test]
    fn a_font_the_budget_refuses_is_decoded_by_the_next_text() {
        let budget = Budget::new(1 << 16).unwrap();
        let options = Options {
            extract_fonts: true,
            ..Options::default()
        };
        let mut script = Script::new(&budget, &options).unwrap();
        script
            .process_line(b"[Fonts]", &mut script.limits.work())
            .unwrap();
        script.fonts_line(b"fontname: a.ttf").unwrap();
        script.fonts_line(b"0000").unwrap();
        let blocker = budget.reserve(budget.available()).unwrap();
        assert!(script.process_data(b"").is_err());
        assert!(script.fonts().is_empty());
        drop(blocker);
        script.process_data(b"").unwrap();
        assert_eq!(script.fonts().len(), 1);
        assert_eq!(&*script.fonts()[0].name, b"a.ttf");
        script.process_data(b"").unwrap();
        assert_eq!(script.fonts().len(), 1);
    }

    #[test]
    fn groups_decode_to_bytes() {
        let budget = Budget::new(1 << 16).unwrap();
        // "Hi!" encodes as the four characters of 0x486921.
        let encode = |v: u32| (0..4).map(move |i| ((v >> (18 - 6 * i)) & 63) as u8 + 33);
        let text: Vec<u8> = encode(0x48_69_21).collect();
        let mut out = BudgetVec::new(&budget);
        assert_eq!(decode(&text, &mut out), Ok(true));
        assert_eq!(out.as_slice(), b"Hi!");
        let mut out = BudgetVec::new(&budget);
        assert_eq!(decode(&text[..2], &mut out), Ok(true));
        assert_eq!(out.as_slice(), b"H");
        assert_eq!(decode(&text[..1], &mut BudgetVec::new(&budget)), Ok(false));
    }
}
