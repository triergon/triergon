//! The blue zones of a Private DICT at a size, which stem edges align to.
//! Translated from FreeType 2.15.0 (see `docs/provenance.md`).

use super::{DeviceCoord, DeviceDelta, Edge, EdgeFlags, HintScale, StemEdges};
use crate::cff::path::CharCoord;
use crate::fixed::{div_fix, mul_div};
use crate::fixed_list::FixedList;
use crate::type2::Number;

/// Zones of BlueValues and OtherBlues: seven pairs and five.
const MAX_ZONES: usize = 12;
/// The em box of ideographic fonts, bottom and top.
const EM_BOX_BOTTOM: CharCoord = CharCoord(-120 << 16);
const EM_BOX_TOP: CharCoord = CharCoord(880 << 16);

/// A delta-encoded Private DICT array: 16.16 running sums, written over the
/// values of an earlier entry, and the count of the last entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::cff) struct Deltas<const N: usize> {
    values: [i64; N],
    count: usize,
}

impl<const N: usize> Deltas<N> {
    const EMPTY: Self = Self {
        values: [0; N],
        count: 0,
    };

    pub(in crate::cff) fn set(&mut self, deltas: impl Iterator<Item = i64>) {
        let mut sum = 0_i64;
        self.count = 0;
        for (slot, delta) in self.values.iter_mut().zip(deltas) {
            sum = sum.wrapping_add(delta);
            *slot = sum;
            self.count += 1;
        }
    }

    /// The pairs the zones are built from: from each even index, with the
    /// value after an odd count's last (left from an earlier entry, or zero).
    fn pairs(&self) -> impl Iterator<Item = (CharCoord, CharCoord)> + '_ {
        // `N` is even, so an odd count leaves room for the value after it.
        (0..self.count).step_by(2).map(|i| {
            (
                CharCoord(self.values[i] as i32),
                CharCoord(self.values[i + 1] as i32),
            )
        })
    }
}

/// The Private DICT values the hinter reads: the blue arrays in 16.16,
/// BlueScale in 16.16 times 1000.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::cff) struct HintDict {
    pub(in crate::cff) blue_values: Deltas<14>,
    pub(in crate::cff) other_blues: Deltas<10>,
    pub(in crate::cff) family_blues: Deltas<14>,
    pub(in crate::cff) family_other_blues: Deltas<10>,
    pub(in crate::cff) blue_scale: i64,
    pub(in crate::cff) blue_shift: i64,
    pub(in crate::cff) blue_fuzz: i64,
    pub(in crate::cff) language_group: i32,
}

impl HintDict {
    pub(in crate::cff) const ABSENT: Self = Self {
        blue_values: Deltas::EMPTY,
        other_blues: Deltas::EMPTY,
        family_blues: Deltas::EMPTY,
        family_other_blues: Deltas::EMPTY,
        blue_scale: 0,
        blue_shift: 0,
        blue_fuzz: 0,
        language_group: 0,
    };

    /// The defaults a Private DICT's entries replace: BlueScale 0.039625
    /// (39.625 in 16.16), BlueShift 7, BlueFuzz 1.
    pub(in crate::cff) const DEFAULTS: Self = Self {
        blue_scale: 2_596_864,
        blue_shift: 7,
        blue_fuzz: 1,
        ..Self::ABSENT
    };

    /// Corrects the values of a parsed DICT: an even number of BlueValues,
    /// and the defaults for BlueShift and BlueFuzz outside 0 to 1000.
    pub(in crate::cff) fn sanitize(&mut self) {
        self.blue_values.count &= !1;
        if !(0..=1000).contains(&self.blue_shift) {
            self.blue_shift = 7;
        }
        if !(0..=1000).contains(&self.blue_fuzz) {
            self.blue_fuzz = 1;
        }
    }

    /// Whether the em box takes the place of the zones: in ideographic fonts
    /// without BlueValues, or with two zones outside it.
    fn uses_em_box(&self) -> bool {
        let blue = &self.blue_values;
        let below = |i: usize| blue.values[i] < i64::from(EM_BOX_BOTTOM.0);
        let above = |i: usize| blue.values[i] > i64::from(EM_BOX_TOP.0);
        self.language_group == 1
            && (blue.count == 0
                || (blue.count == 4 && below(0) && below(1) && above(2) && above(3)))
    }

    /// The scale below which overshoot is suppressed: BlueScale, but no more
    /// than makes the highest zone a pixel high.
    fn blue_scale(&self, max_height: Number) -> HintScale {
        let blue_scale = HintScale(div_fix(self.blue_scale, 1000 << 16) as i32);
        if max_height > Number::ZERO {
            let most = div_fix(crate::fixed::ONE, i64::from(max_height.0));
            if i64::from(blue_scale.0) > most {
                return HintScale(most as i32);
            }
        }
        blue_scale
    }
}

/// The ghost edges at the em box, moved outward by one so that real hints at
/// the em box do not clash.
fn em_box(scale: HintScale) -> [Edge; 2] {
    let edge = |ghost, cs: CharCoord, outward| {
        let ds = scale.position(cs).rounded().shifted(outward);
        Edge::synthetic(ghost, cs, ds, scale)
    };
    [
        edge(
            EdgeFlags::GHOST_BOTTOM,
            EM_BOX_BOTTOM.shifted(Number(-1)),
            DeviceDelta::HALF_PIXEL.neg(),
        ),
        edge(
            EdgeFlags::GHOST_TOP,
            EM_BOX_TOP.shifted(Number(1)),
            DeviceDelta::HALF_PIXEL,
        ),
    ]
}

/// A blue zone: a range of heights whose stem edges align to its flat edge.
#[derive(Clone, Copy, Debug, Default)]
struct Zone {
    bottom: CharCoord,
    top: CharCoord,
    /// The edge hints align to, from this font or its family.
    flat: CharCoord,
    device_flat: DeviceCoord,
    is_bottom: bool,
}

impl Zone {
    /// Moves the flat edge to the family's nearest, if that is within a pixel.
    fn align_to_family(&mut self, dict: &HintDict, units_per_pixel: Number) {
        let flat = self.flat;
        let mut closest = units_per_pixel;
        // Whether `edge` is the flat edge already, which ends the search.
        let mut consider = |edge: CharCoord| {
            let distance = flat.distance_from(edge).wrapping_abs();
            if distance < closest {
                self.flat = edge;
                closest = distance;
            }
            closest == Number::ZERO
        };
        let family = &dict.family_blues;
        if self.is_bottom {
            dict.family_other_blues
                .pairs()
                .any(|(_, top)| consider(top));
            // The first FamilyBlues zone is a bottom zone.
            if family.count >= 2 {
                consider(CharCoord(family.values[1] as i32));
            }
        } else {
            family.pairs().skip(1).any(|(bottom, _)| consider(bottom));
        }
    }
}

#[derive(Clone, Debug)]
pub(in crate::cff) struct Blues {
    pub(super) scale: HintScale,
    zones: FixedList<Zone, MAX_ZONES>,
    suppress_overshoot: bool,
    shift: Number,
    fuzz: Number,
    /// Synthetic ghost hints at the em box, bottom and top, which replace the
    /// zones of ideographic fonts without real ones.
    pub(super) em_box: Option<[Edge; 2]>,
}

impl Blues {
    pub(in crate::cff) fn new(dict: &HintDict, scale: HintScale) -> Self {
        let mut blues = Self {
            scale,
            zones: FixedList::new(Zone::default()),
            suppress_overshoot: false,
            shift: Number::from_integer(dict.blue_shift as i32),
            fuzz: Number::from_integer(dict.blue_fuzz as i32),
            em_box: None,
        };
        if dict.uses_em_box() {
            blues.em_box = Some(em_box(scale));
            return blues;
        }
        let max_height = blues.add_zones(dict);
        let units_per_pixel = scale.character_units_per_pixel();
        for zone in blues.zones.as_mut_slice() {
            zone.align_to_family(dict, units_per_pixel);
        }
        let blue_scale = dict.blue_scale(max_height);
        blues.suppress_overshoot = scale < blue_scale;
        // Where overshoot is suppressed zones are boosted, by up to 0.6 of a
        // pixel (39322 in 16.16), kept below one half.
        let boost = if blues.suppress_overshoot {
            let six_tenths = 39322;
            let less = mul_div(six_tenths, i64::from(scale.0), i64::from(blue_scale.0));
            ((six_tenths - less) as i32).min(0x7fff)
        } else {
            0
        };
        for zone in blues.zones.as_mut_slice() {
            let device = scale.position_wide(zone.flat);
            let boosted = if zone.is_bottom {
                device - i64::from(boost)
            } else {
                device + i64::from(boost)
            };
            zone.device_flat = DeviceCoord(boosted as i32).rounded();
        }
        blues
    }

    /// Adds the zones of BlueValues, of which the first is a bottom zone and
    /// the others top zones, and of OtherBlues, all bottom zones, but for
    /// those of negative height. Returns the greatest height.
    fn add_zones(&mut self, dict: &HintDict) -> Number {
        let mut max_height = Number::ZERO;
        let blues = dict.blue_values.pairs().enumerate();
        let zones = blues
            .map(|(i, zone)| (zone, i == 0))
            .chain(dict.other_blues.pairs().map(|zone| (zone, true)));
        for ((bottom, top), is_bottom) in zones {
            let height = top.distance_from(bottom);
            if height < Number::ZERO {
                continue;
            }
            max_height = max_height.max(height);
            self.zones.push(Zone {
                bottom,
                top,
                flat: if is_bottom { top } else { bottom },
                device_flat: DeviceCoord::ZERO,
                is_bottom,
            });
        }
        max_height
    }

    /// Whether a zone captures the bottom edge of a stem, or its top edge,
    /// searched in one pass; a captured stem moves onto the zone's flat edge
    /// (overshoot suppressed), at least a pixel past it (BlueShift), or onto
    /// the nearest pixel, and both its edges lock.
    pub(super) fn capture(&self, stem: &mut StemEdges) -> bool {
        let fuzz = self.fuzz;
        for zone in self.zones.as_slice() {
            let Some(edge) = stem.as_slice().iter().find(|edge| {
                zone.is_bottom == edge.is_bottom()
                    && zone.bottom.shifted(fuzz.wrapping_neg()) <= edge.cs
                    && edge.cs <= zone.top.shifted(fuzz)
            }) else {
                continue;
            };
            let rounded = edge.ds.rounded();
            let fitted = if self.suppress_overshoot {
                zone.device_flat
            } else if zone.is_bottom && zone.top.distance_from(edge.cs) >= self.shift {
                rounded.min(zone.device_flat.shifted(DeviceDelta::PIXEL.neg()))
            } else if !zone.is_bottom && edge.cs.distance_from(zone.bottom) >= self.shift {
                rounded.max(zone.device_flat.shifted(DeviceDelta::PIXEL))
            } else {
                rounded
            };
            let moved = fitted.distance_from(edge.ds);
            for edge in stem.as_mut_slice() {
                edge.ds = edge.ds.shifted(moved);
                edge.flags = edge.flags.with(EdgeFlags::LOCKED);
            }
            return true;
        }
        false
    }
}
