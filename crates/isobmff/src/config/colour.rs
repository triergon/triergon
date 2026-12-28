//! Colour of a visual sample entry: its `colr`, `mdcv` and `clli` children.
//!
//! Specification: ISO/IEC 14496-12:2022 §§12.1.5–12.1.7; Apple QuickTime File Format
//! (`nclc` colour parameters).
use crate::fields;
use triergon_core::container::{
    ColourDescription, ColourRange, ContentLight, MasteringDisplay, Origin, Sourced,
};

/// What the colour boxes of one sample entry state. The first box of each kind counts,
/// and a box too short for its fields states nothing.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct EntryColour {
    /// Primaries, transfer and matrix codes with the range, from `nclx` or `nclc`.
    codes: Option<([u16; 3], ColourRange)>,
    mastering: Option<MasteringDisplay>,
    content_light: Option<ContentLight>,
}
impl EntryColour {
    /// Reads the child box `kind` with `payload`; other boxes are passed over.
    pub(super) fn read(&mut self, kind: [u8; 4], payload: &[u8]) {
        match &kind {
            b"colr" if self.codes.is_none() => self.codes = codes(payload),
            b"mdcv" if self.mastering.is_none() => self.mastering = mastering(payload),
            b"clli" if self.content_light.is_none() => {
                self.content_light = content_light(payload);
            }
            _ => {}
        }
    }
    /// The description, or `None` for an entry without any of the three boxes. Without
    /// `colr` the codes are 2, unspecified.
    pub(super) fn description(&self) -> Option<ColourDescription> {
        if self.codes.is_none() && self.mastering.is_none() && self.content_light.is_none() {
            return None;
        }
        let origin = if self.codes.is_some() {
            Origin::Container
        } else {
            Origin::SpecificationDefault
        };
        let ([primaries, transfer, matrix], range) =
            self.codes.unwrap_or(([2; 3], ColourRange::Unspecified));
        Some(ColourDescription {
            primaries: Sourced::new(primaries.into(), origin),
            transfer: Sourced::new(transfer.into(), origin),
            matrix: Sourced::new(matrix.into(), origin),
            range: Sourced::new(range, origin),
            chroma_siting: None,
            mastering: self.mastering,
            content_light: self.content_light,
        })
    }
}

/// The three codes of an `nclx` or `nclc` `colr`; `nclc` states no range. Other colour
/// types (ICC profiles) are not read.
fn codes(payload: &[u8]) -> Option<([u16; 3], ColourRange)> {
    let kind = fields::fourcc(payload, 0).ok()?;
    let code = |at| fields::u16_at(payload, at).ok();
    let codes = [code(4)?, code(6)?, code(8)?];
    let range = match &kind {
        b"nclx" if payload.get(10)? & 0x80 != 0 => ColourRange::Full,
        b"nclx" => ColourRange::Limited,
        b"nclc" => ColourRange::Unspecified,
        _ => return None,
    };
    Some((codes, range))
}

/// `mdcv`: green, blue and red primaries then the white point in units of 0.00002,
/// then the greatest and least luminance in units of 0.0001 cd/m².
fn mastering(payload: &[u8]) -> Option<MasteringDisplay> {
    let xy = |at| {
        let unit = |at| {
            fields::u16_at(payload, at)
                .ok()
                .map(|v| f64::from(v) / 50_000.0)
        };
        Some([unit(at)?, unit(at + 2)?])
    };
    let luminance = |at| {
        fields::u32_at(payload, at)
            .ok()
            .map(|v| f64::from(v) / 10_000.0)
    };
    Some(MasteringDisplay {
        primaries: [xy(8)?, xy(0)?, xy(4)?],
        white_point: xy(12)?,
        luminance_max: luminance(16)?,
        luminance_min: luminance(20)?,
    })
}

fn content_light(payload: &[u8]) -> Option<ContentLight> {
    Some(ContentLight {
        max_cll: fields::u16_at(payload, 0).ok()?.into(),
        max_fall: fields::u16_at(payload, 2).ok()?.into(),
    })
}
