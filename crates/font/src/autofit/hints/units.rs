//! The positions, distances and scales of the auto-hinters: font units and 26.6
//! pixels. Scaled positions wrap at 32 bits.
//! Translated from FreeType 2.15.0 (see `docs/provenance.md`).

use super::Dimension;
use crate::fixed::wrap32::{div_fix, mul_div, mul_fix, pix_round};

/// A signed 26.6 position, with wraparound at 32 bits.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(in crate::autofit) struct PixelPosition(pub(super) i32);

impl PixelPosition {
    pub(in crate::autofit) const ZERO: Self = Self(0);
    pub(in crate::autofit) const EMPTY_EXTENT: (Self, Self) = (Self(i32::MAX), Self(i32::MIN));

    /// The position of the low 32 bits of `bits`.
    pub(in crate::autofit) const fn from_bits(bits: i64) -> Self {
        Self(bits as i32)
    }

    pub(in crate::autofit) const fn bits(self) -> i64 {
        self.0 as i64
    }

    pub(in crate::autofit) const fn shifted(self, delta: PixelDelta) -> Self {
        Self(self.0.wrapping_add(delta.0))
    }

    pub(in crate::autofit) const fn distance_from(self, other: Self) -> PixelDelta {
        PixelDelta(self.0.wrapping_sub(other.0))
    }

    pub(in crate::autofit) const fn rounded(self) -> Self {
        Self::from_bits(pix_round(self.bits()))
    }
}

/// A signed 26.6 displacement with two's-complement wrapping.
#[repr(transparent)]
#[derive(Clone, Copy, Debug)]
pub(in crate::autofit) struct PixelDelta(i32);

impl PixelDelta {
    pub(in crate::autofit) const ZERO: Self = Self(0);

    pub(in crate::autofit) const fn from_bits(bits: i64) -> Self {
        Self(bits as i32)
    }

    pub(in crate::autofit) const fn bits(self) -> i64 {
        self.0 as i64
    }
}

/// A signed 16.16 ratio for scaling and interpolation.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::autofit) struct HintScale(i32);

impl HintScale {
    pub(in crate::autofit) const ZERO: Self = Self(0);

    pub(in crate::autofit) const fn from_bits(bits: i64) -> Self {
        Self(bits as i32)
    }

    pub(in crate::autofit) const fn bits(self) -> i64 {
        self.0 as i64
    }

    pub(super) fn ratio(numerator: i64, denominator: i64) -> Self {
        Self::from_bits(div_fix(numerator, denominator))
    }

    pub(in crate::autofit) fn units(self, scaled: i64) -> i64 {
        div_fix(scaled, self.bits())
    }

    pub(in crate::autofit) const fn pixels(self, units: i64) -> i64 {
        mul_fix(units, self.bits())
    }

    pub(in crate::autofit) const fn position(self, units: i64) -> PixelPosition {
        PixelPosition::from_bits(self.pixels(units))
    }

    pub(in crate::autofit) fn adjusted(self, fitted: i64, original: i64) -> Self {
        Self::from_bits(mul_div(self.bits(), fitted, original))
    }

    pub(in crate::autofit) const fn difference(self, previous: Self) -> Self {
        Self(self.0.wrapping_sub(previous.0))
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(in crate::autofit) struct HintScales {
    pub(in crate::autofit) x: HintScale,
    pub(in crate::autofit) y: HintScale,
}

impl HintScales {
    pub(in crate::autofit) const fn new(x: i64, y: i64) -> Self {
        Self {
            x: HintScale::from_bits(x),
            y: HintScale::from_bits(y),
        }
    }

    pub(in crate::autofit) const fn along(self, dimension: Dimension) -> HintScale {
        match dimension {
            Dimension::Horizontal => self.x,
            Dimension::Vertical => self.y,
        }
    }
}

/// An unscaled position from a font outline.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(in crate::autofit) struct FontPosition(i32);

impl FontPosition {
    pub(in crate::autofit) const ZERO: Self = Self(0);

    pub(in crate::autofit) const fn from_units(units: i64) -> Self {
        Self(units as i32)
    }

    pub(in crate::autofit) const fn units(self) -> i64 {
        self.0 as i64
    }
}

/// A blue-zone position in font units and its scaled and fitted positions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::autofit) struct BluePosition {
    pub(in crate::autofit) org: FontPosition,
    pub(in crate::autofit) cur: PixelPosition,
    pub(in crate::autofit) fit: PixelPosition,
}

impl BluePosition {
    pub(in crate::autofit) const fn new(org: i64) -> Self {
        Self {
            org: FontPosition::from_units(org),
            cur: PixelPosition::ZERO,
            fit: PixelPosition::ZERO,
        }
    }

    /// Scales a blue zone and rounds its reference when its overshoot fits.
    pub(in crate::autofit) fn scale_blue(
        &mut self,
        shoot: &mut Self,
        scale: HintScale,
    ) -> Option<i64> {
        self.cur = scale.position(self.org.units());
        shoot.cur = scale.position(shoot.org.units());
        shoot.fit = shoot.cur;
        let distance = scale.pixels(self.org.units() - shoot.org.units());
        let overshoot = (-48..=48).contains(&distance).then_some(distance);
        self.fit = overshoot.map_or(self.cur, |_| self.cur.rounded());
        overshoot
    }
}
