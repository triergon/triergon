//! The CFF hinter, without stem darkening: the stem hints and hint masks a
//! charstring declares (TN 5177 4.3), the blue zones of its Private DICT at a
//! size, and the hint maps that move horizontal stem edges onto pixel
//! boundaries. Vertical stems only count towards the length of masks.
//! Translated from FreeType 2.15.0 (see `docs/provenance.md`).
//!
//! The arithmetic is 16.16 in 32 bits: sums and differences wrap, and
//! products, quotients and scaled ratios are narrowed to 32 bits.

use super::path::CharCoord;
use crate::fixed::{div_fix, mul_div, mul_fix};
use crate::fixed_list::FixedList;
use crate::read::Reader;
use crate::type2::Number;
use crate::work::charge;
use triergon_core::{Error, Result, WorkBudget};

/// The stem hints a mask can select (TN 5177 Appendix B).
const MAX_HINTS: usize = 96;
/// Edges of a hint map: two for each stem hint.
const MAX_EDGES: usize = 2 * MAX_HINTS;
/// Zones of BlueValues and OtherBlues: seven pairs and five.
const MAX_ZONES: usize = 12;
/// The em box of ideographic fonts, bottom and top.
const EM_BOX_BOTTOM: CharCoord = CharCoord(-120 << 16);
const EM_BOX_TOP: CharCoord = CharCoord(880 << 16);

/// A signed 16.16 ratio between character space and device space.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct HintScale(pub(super) i32);

impl HintScale {
    fn ratio(numerator: DeviceDelta, denominator: Number) -> Self {
        Self(div_fix(i64::from(numerator.0), i64::from(denominator.0)) as i32)
    }

    pub(super) fn position(self, value: CharCoord) -> DeviceCoord {
        DeviceCoord(self.position_wide(value) as i32)
    }

    fn character_units_per_pixel(self) -> Number {
        Number(div_fix(crate::fixed::ONE, i64::from(self.0)) as i32)
    }

    fn position_wide(self, value: CharCoord) -> i64 {
        self.scale(value.0)
    }

    fn displacement(self, value: Number) -> DeviceDelta {
        DeviceDelta(self.scale(value.0) as i32)
    }

    fn scale(self, value: i32) -> i64 {
        mul_fix(i64::from(value), i64::from(self.0))
    }
}

/// A position in device space, in signed 16.16 pixels.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct DeviceCoord(pub(super) i32);

impl DeviceCoord {
    pub(super) const ZERO: Self = Self(0);

    const fn shifted(self, pixels: DeviceDelta) -> Self {
        Self(self.0.wrapping_add(pixels.0))
    }

    const fn distance_from(self, other: Self) -> DeviceDelta {
        DeviceDelta(self.0.wrapping_sub(other.0))
    }

    /// Rounds to the nearest pixel, with halves rounded up.
    const fn rounded(self) -> Self {
        Self((self.0.cast_unsigned().wrapping_add(0x8000) & 0xffff_0000).cast_signed())
    }

    /// The fraction of a pixel above the whole number at or below it.
    const fn fraction(self) -> DeviceDelta {
        DeviceDelta(self.0 & 0xffff)
    }
}

/// A signed displacement in 16.16 device pixels.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct DeviceDelta(i32);

impl DeviceDelta {
    const ZERO: Self = Self(0);
    const PIXEL: Self = Self(0x1_0000);
    const HALF_PIXEL: Self = Self(0x8000);

    const fn add(self, other: Self) -> Self {
        Self(self.0.wrapping_add(other.0))
    }

    const fn sub(self, other: Self) -> Self {
        self.add(other.neg())
    }

    const fn neg(self) -> Self {
        Self(self.0.wrapping_neg())
    }

    /// The distance up to the next pixel boundary from an edge's fraction.
    fn up_to_pixel(self) -> Self {
        if self == Self::ZERO {
            self
        } else {
            Self::PIXEL.sub(self)
        }
    }
}

/// The kinds and states of a hint edge.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default)]
struct EdgeFlags(u8);

impl EdgeFlags {
    const GHOST_BOTTOM: Self = Self(0x1);
    const GHOST_TOP: Self = Self(0x2);
    const PAIR_BOTTOM: Self = Self(0x4);
    const PAIR_TOP: Self = Self(0x8);
    const LOCKED: Self = Self(0x10);
    const SYNTHETIC: Self = Self(0x20);

    #[inline]
    const fn intersects(self, flags: Self) -> bool {
        self.0 & flags.0 != 0
    }

    #[inline]
    const fn with(self, flags: Self) -> Self {
        Self(self.0 | flags.0)
    }
}

/// A hint edge: a character space coordinate, its device space position and
/// the scale from it to the next edge.
#[derive(Clone, Copy, Debug, Default)]
struct Edge {
    flags: EdgeFlags,
    /// The stem hint the edge comes from.
    index: u8,
    cs: CharCoord,
    ds: DeviceCoord,
    scale: HintScale,
}

impl Edge {
    /// The bottom or top edge of horizontal stem `index`, moved by the accent
    /// offset `origin`. A stem placed by an earlier hint map keeps its place,
    /// locked.
    fn new(stem: Stem, index: usize, cs: CharCoord, scale: HintScale, flags: EdgeFlags) -> Self {
        let mut edge = Self {
            flags,
            // Stems beyond 96 never reach a hint map.
            index: index as u8,
            cs,
            ds: DeviceCoord::ZERO,
            scale,
        };
        if stem.used {
            edge.ds = if edge.is_top() {
                stem.max_ds
            } else {
                stem.min_ds
            };
            edge.flags = edge.flags.with(EdgeFlags::LOCKED);
        } else {
            edge.ds = scale.position(edge.cs);
        }
        edge
    }

    const fn is_pair(self) -> bool {
        self.flags
            .intersects(EdgeFlags::PAIR_BOTTOM.with(EdgeFlags::PAIR_TOP))
    }

    const fn is_pair_top(self) -> bool {
        self.flags.intersects(EdgeFlags::PAIR_TOP)
    }

    const fn is_top(self) -> bool {
        self.flags
            .intersects(EdgeFlags::PAIR_TOP.with(EdgeFlags::GHOST_TOP))
    }

    const fn is_bottom(self) -> bool {
        self.flags
            .intersects(EdgeFlags::PAIR_BOTTOM.with(EdgeFlags::GHOST_BOTTOM))
    }

    const fn is_locked(self) -> bool {
        self.flags.intersects(EdgeFlags::LOCKED)
    }

    const fn is_synthetic(self) -> bool {
        self.flags.intersects(EdgeFlags::SYNTHETIC)
    }

    /// A locked, synthetic ghost edge (the em box's and the baseline's).
    const fn synthetic(ghost: EdgeFlags, cs: CharCoord, ds: DeviceCoord, scale: HintScale) -> Self {
        Self {
            flags: ghost.with(EdgeFlags::LOCKED).with(EdgeFlags::SYNTHETIC),
            index: 0,
            cs,
            ds,
            scale,
        }
    }
}

/// A stem hint: its edges in character space and, once a hint map has placed
/// them, in device space.
#[derive(Clone, Copy, Debug, Default)]
struct Stem {
    min: CharCoord,
    max: CharCoord,
    min_ds: DeviceCoord,
    max_ds: DeviceCoord,
    used: bool,
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum MaskPhase {
    #[default]
    Unset,
    PendingFirst,
    Applied,
    PendingReplacement,
}

impl MaskPhase {
    const fn has_map(self) -> bool {
        matches!(self, Self::Applied | Self::PendingReplacement)
    }
}

/// A hint mask: one bit per stem, horizontal stems first.
#[derive(Clone, Copy, Debug, Default)]
struct Mask {
    bits: [u8; MAX_HINTS / 8],
    phase: MaskPhase,
}

impl Mask {
    /// Starts a new mask for `count` stems; more than 96 fail the glyph.
    fn begin(&mut self, count: usize) -> Result<()> {
        if count > MAX_HINTS {
            return Err(Error::Invalid("more than 96 stem hints"));
        }
        self.phase = if self.phase.has_map() {
            MaskPhase::PendingReplacement
        } else {
            MaskPhase::PendingFirst
        };
        Ok(())
    }

    /// Reads the mask bytes after a `hintmask` or `cntrmask`.
    fn read(&mut self, r: &mut Reader<'_>, count: usize) -> Result<()> {
        self.begin(count)?;
        let bytes = r.take(count.div_ceil(8))?;
        self.bits[..bytes.len()].copy_from_slice(bytes);
        Ok(())
    }

    /// Selects all `count` stems.
    fn set_all(&mut self, count: usize) -> Result<()> {
        self.begin(count)?;
        let bytes = &mut self.bits[..count.div_ceil(8)];
        bytes.fill(0xff);
        if let Some(last) = bytes.last_mut() {
            *last &= !((1_u8 << (count.wrapping_neg() & 7)) - 1);
        }
        Ok(())
    }

    const fn bit(&self, i: usize) -> bool {
        self.bits[i / 8] & (0x80 >> (i % 8)) != 0
    }

    const fn clear(&mut self, i: usize) {
        self.bits[i / 8] &= !(0x80 >> (i % 8));
    }
}

/// A delta-encoded Private DICT array: 16.16 running sums, written over the
/// values of an earlier entry, and the count of the last entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Deltas<const N: usize> {
    values: [i64; N],
    count: usize,
}

impl<const N: usize> Deltas<N> {
    const EMPTY: Self = Self {
        values: [0; N],
        count: 0,
    };

    /// Stores the running sums of the first `N` deltas.
    pub(super) fn set(&mut self, deltas: impl Iterator<Item = i64>) {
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
pub(super) struct HintDict {
    pub(super) blue_values: Deltas<14>,
    pub(super) other_blues: Deltas<10>,
    pub(super) family_blues: Deltas<14>,
    pub(super) family_other_blues: Deltas<10>,
    pub(super) blue_scale: i64,
    pub(super) blue_shift: i64,
    pub(super) blue_fuzz: i64,
    pub(super) language_group: i32,
}

impl HintDict {
    /// The values of a Font DICT without a Private DICT: zeros.
    pub(super) const ABSENT: Self = Self {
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
    pub(super) const DEFAULTS: Self = Self {
        blue_scale: 2_596_864,
        blue_shift: 7,
        blue_fuzz: 1,
        ..Self::ABSENT
    };

    /// Corrects the values of a parsed DICT: an even number of BlueValues,
    /// and the defaults for BlueShift and BlueFuzz outside 0 to 1000.
    pub(super) fn sanitize(&mut self) {
        self.blue_values.count &= !1;
        if !(0..=1000).contains(&self.blue_shift) {
            self.blue_shift = 7;
        }
        if !(0..=1000).contains(&self.blue_fuzz) {
            self.blue_fuzz = 1;
        }
    }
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

/// The blue zones of a Private DICT at a scale.
#[derive(Clone, Debug)]
pub(super) struct Blues {
    scale: HintScale,
    zones: FixedList<Zone, MAX_ZONES>,
    suppress_overshoot: bool,
    shift: Number,
    fuzz: Number,
    /// Synthetic ghost hints at the em box, bottom and top, which replace the
    /// zones of ideographic fonts without real ones.
    em_box: Option<[Edge; 2]>,
}

impl Blues {
    /// The zones of `dict` at the 16.16 vertical `scale`, without darkening.
    pub(super) fn new(dict: &HintDict, scale: HintScale) -> Self {
        let mut blues = Self {
            scale,
            zones: FixedList::new(Zone::default()),
            suppress_overshoot: false,
            shift: Number::from_integer(dict.blue_shift as i32),
            fuzz: Number::from_integer(dict.blue_fuzz as i32),
            em_box: None,
        };
        let blue = &dict.blue_values;
        let below = |i: usize| blue.values[i] < i64::from(EM_BOX_BOTTOM.0);
        let above = |i: usize| blue.values[i] > i64::from(EM_BOX_TOP.0);
        if dict.language_group == 1
            && (blue.count == 0
                || (blue.count == 4 && below(0) && below(1) && above(2) && above(3)))
        {
            // Outward by one so that real hints at the em box do not clash.
            let (bottom, top) = (
                EM_BOX_BOTTOM.shifted(Number(-1)),
                EM_BOX_TOP.shifted(Number(1)),
            );
            blues.em_box = Some([
                Edge::synthetic(
                    EdgeFlags::GHOST_BOTTOM,
                    bottom,
                    scale
                        .position(bottom)
                        .rounded()
                        .shifted(DeviceDelta::HALF_PIXEL.neg()),
                    scale,
                ),
                Edge::synthetic(
                    EdgeFlags::GHOST_TOP,
                    top,
                    scale
                        .position(top)
                        .rounded()
                        .shifted(DeviceDelta::HALF_PIXEL),
                    scale,
                ),
            ]);
            return blues;
        }
        // The first BlueValues zone is a bottom zone, the others top zones;
        // all OtherBlues are bottom zones. Zones of negative height are dropped.
        let mut max_height = Number::ZERO;
        let zones = blue
            .pairs()
            .enumerate()
            .map(|(i, zone)| (zone, i == 0))
            .chain(dict.other_blues.pairs().map(|zone| (zone, true)));
        for ((bottom, top), is_bottom) in zones {
            let height = top.distance_from(bottom);
            if height < Number::ZERO {
                continue;
            }
            max_height = max_height.max(height);
            blues.zones.push(Zone {
                bottom,
                top,
                flat: if is_bottom { top } else { bottom },
                device_flat: DeviceCoord::ZERO,
                is_bottom,
            });
        }
        // A family edge within a pixel replaces a zone's flat edge.
        let units_per_pixel = scale.character_units_per_pixel();
        let family = &dict.family_blues;
        for zone in blues.zones.as_mut_slice() {
            let flat = zone.flat;
            let mut closest = Number(i32::MAX);
            let mut consider = |edge: CharCoord, zone: &mut Zone| {
                let diff = flat.distance_from(edge).wrapping_abs();
                let closer = diff < closest && diff < units_per_pixel;
                if closer {
                    zone.flat = edge;
                    closest = diff;
                }
                closer && diff == Number::ZERO
            };
            if zone.is_bottom {
                for (_, edge) in dict.family_other_blues.pairs() {
                    if consider(edge, zone) {
                        break;
                    }
                }
                // The first FamilyBlues zone is a bottom zone.
                if family.count >= 2 {
                    consider(CharCoord(family.values[1] as i32), zone);
                }
            } else {
                for (edge, _) in family.pairs().skip(1) {
                    if consider(edge, zone) {
                        break;
                    }
                }
            }
        }
        let mut blue_scale = HintScale(div_fix(dict.blue_scale, 1000 << 16) as i32);
        if max_height > Number::ZERO {
            let most = div_fix(crate::fixed::ONE, i64::from(max_height.0));
            if i64::from(blue_scale.0) > most {
                blue_scale = HintScale(most as i32);
            }
        }
        // Below BlueScale, overshoot is suppressed and zones are boosted, by
        // up to 0.6 of a pixel (39322 in 16.16), kept below one half.
        let mut boost = 0;
        if scale < blue_scale {
            blues.suppress_overshoot = true;
            let six_tenths = 39322;
            boost = (six_tenths - mul_div(six_tenths, i64::from(scale.0), i64::from(blue_scale.0)))
                as i32;
            boost = boost.min(0x7fff);
        }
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

    /// Whether a zone captures the bottom edge of a stem, or its top edge,
    /// searched in one pass; a captured stem moves onto the zone's flat edge
    /// (overshoot suppressed), at least a pixel past it (BlueShift), or onto
    /// the nearest pixel, and both its edges lock.
    fn capture(&self, stem: &mut StemEdges) -> bool {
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

/// A hint map: edges sorted by character space coordinate, between which
/// device space coordinates are interpolated.
#[derive(Clone, Debug)]
pub(super) struct HintMap {
    edges: [Edge; MAX_EDGES],
    count: usize,
}

impl HintMap {
    fn new() -> Self {
        Self {
            edges: [Edge::default(); MAX_EDGES],
            count: 0,
        }
    }

    /// Copies the edges of `other`.
    fn copy_from(&mut self, other: &Self) {
        self.edges[..other.count].copy_from_slice(&other.edges[..other.count]);
        self.count = other.count;
    }

    /// The device space coordinate of `cs`: uniformly scaled by `scale`
    /// without edges, else placed from the highest edge at or below `cs` at
    /// that edge's scale, or below them all from the first at `scale`.
    pub(super) fn map(&self, cs: CharCoord, scale: HintScale) -> DeviceCoord {
        let edges = &self.edges[..self.count];
        let Some(&lowest) = edges.first() else {
            return scale.position(cs);
        };
        let (edge, scale) = match edges.partition_point(|e| e.cs <= cs) {
            0 => (lowest, scale),
            n => (edges[n - 1], edges[n - 1].scale),
        };
        edge.ds
            .shifted(scale.displacement(cs.distance_from(edge.cs)))
    }

    /// Inserts a stem's edges, either of which may be absent, unless they
    /// overlap the map's in character space or, placed through the `initial`
    /// map, in device space.
    fn insert(
        &mut self,
        stem: StemEdges,
        initial: Option<&Self>,
        scale: HintScale,
        work: &mut WorkBudget,
    ) -> Result<()> {
        charge(work, self.count + 1)?;
        let (mut first, mut second, pair) = match stem {
            StemEdges::Ghost(edge) => (edge, edge, false),
            StemEdges::Pair([bottom, top]) => (bottom, top, true),
        };
        if pair && second.cs < first.cs {
            return Ok(());
        }
        let edges = &self.edges[..self.count];
        let at = edges
            .iter()
            .position(|e| e.cs >= first.cs)
            .unwrap_or(self.count);
        if let Some(next) = edges.get(at)
            && (next.cs == first.cs || (pair && next.cs <= second.cs) || next.is_pair_top())
        {
            return Ok(());
        }
        if let Some(initial) = initial
            && !first.is_locked()
        {
            if pair {
                // The initial map places the stem's middle; the stem keeps its
                // width at the nominal scale.
                let half = second.cs.distance_from(first.cs).halved();
                let middle = initial.map(first.cs.shifted(half), scale);
                let half = scale.displacement(half);
                first.ds = middle.shifted(half.neg());
                second.ds = middle.shifted(half);
            } else {
                first.ds = initial.map(first.cs, scale);
            }
        }
        if at > 0 && first.ds < edges[at - 1].ds {
            return Ok(());
        }
        if let Some(next) = edges.get(at) {
            let upper = if pair { second.ds } else { first.ds };
            if upper > next.ds {
                return Ok(());
            }
        }
        let added = if pair { 2 } else { 1 };
        if self.count + added > MAX_EDGES {
            return Ok(());
        }
        self.edges.copy_within(at..self.count, at + added);
        self.edges[at] = first;
        if pair {
            self.edges[at + 1] = second;
        }
        self.count += added;
        Ok(())
    }

    /// Moves each unlocked edge or pair the least distance that puts one of
    /// its edges on a pixel boundary, keeping half a pixel from its
    /// neighbours, bottom up; a second pass, top down, retries the edges that
    /// could not move up. Scales are set by the first pass.
    fn adjust(&mut self, work: &mut WorkBudget) -> Result<()> {
        let count = self.count;
        charge(work, count)?;
        let edges = &mut self.edges;
        let mut retries = FixedList::<_, MAX_EDGES>::new((0_usize, DeviceDelta::ZERO));
        let mut i = 0;
        while i < count {
            // Pairs are inserted together, so a pair's top edge follows.
            let pair = edges[i].is_pair() && i + 1 < count;
            let j = if pair { i + 1 } else { i };
            let (ds_i, ds_j) = (edges[i].ds, edges[j].ds);
            if !edges[i].is_locked() {
                let (down, up) = (ds_i.fraction(), ds_j.fraction());
                let move_up = down.up_to_pixel().min(up.up_to_pixel());
                let move_down = down.neg().max(up.neg());
                let room_up = j + 1 >= count
                    || edges[j + 1].ds >= ds_j.shifted(move_up.add(DeviceDelta::HALF_PIXEL));
                let room_down = i == 0
                    || edges[i - 1].ds <= ds_i.shifted(move_down.sub(DeviceDelta::HALF_PIXEL));
                let (moved, retry) = match (room_up, room_down) {
                    (true, true) if move_down.neg() < move_up => (move_down, false),
                    (true, _) => (move_up, false),
                    (false, true) => (move_down, move_up < move_down.neg()),
                    (false, false) => (DeviceDelta::ZERO, true),
                };
                if retry && j + 1 < count && !edges[j + 1].is_locked() {
                    retries.push((j, move_up.sub(moved)));
                }
                edges[i].ds = ds_i.shifted(moved);
                if pair {
                    edges[j].ds = ds_j.shifted(moved);
                }
            }
            for k in i..=j {
                if k > 0 && edges[k].cs != edges[k - 1].cs {
                    edges[k - 1].scale = HintScale::ratio(
                        edges[k].ds.distance_from(edges[k - 1].ds),
                        edges[k].cs.distance_from(edges[k - 1].cs),
                    );
                }
            }
            i = j + 1;
        }
        for &(j, move_up) in retries.as_slice().iter().rev() {
            if edges[j + 1].ds >= edges[j].ds.shifted(move_up.add(DeviceDelta::HALF_PIXEL)) {
                edges[j].ds = edges[j].ds.shifted(move_up);
                if edges[j].is_pair() && j > 0 {
                    edges[j - 1].ds = edges[j - 1].ds.shifted(move_up);
                }
            }
        }
        Ok(())
    }
}

/// The horizontal stem hints: the first 96, since a mask over more fails.
type Stems = [Stem; MAX_HINTS];

/// The bottom and top edges of horizontal stem `i`.
enum StemEdges {
    Ghost(Edge),
    Pair([Edge; 2]),
}

impl StemEdges {
    fn as_slice(&self) -> &[Edge] {
        match self {
            Self::Ghost(edge) => std::slice::from_ref(edge),
            Self::Pair(edges) => edges,
        }
    }

    fn as_mut_slice(&mut self) -> &mut [Edge] {
        match self {
            Self::Ghost(edge) => std::slice::from_mut(edge),
            Self::Pair(edges) => edges,
        }
    }

    fn edges(stems: &Stems, i: usize, origin: CharCoord, scale: HintScale) -> Self {
        let stem = stems[i];
        let edge = |position: CharCoord, flags| {
            Edge::new(stem, i, position.shifted(Number(origin.0)), scale, flags)
        };
        let width = stem.max.distance_from(stem.min);
        match width {
            Number(-0x15_0000) => Self::Ghost(edge(stem.max, EdgeFlags::GHOST_BOTTOM)),
            Number(-0x14_0000) => Self::Ghost(edge(stem.min, EdgeFlags::GHOST_TOP)),
            width => {
                let (bottom, top) = if width < Number::ZERO {
                    (stem.max, stem.min)
                } else {
                    (stem.min, stem.max)
                };
                Self::Pair([
                    edge(bottom, EdgeFlags::PAIR_BOTTOM),
                    edge(top, EdgeFlags::PAIR_TOP),
                ])
            }
        }
    }
}

/// What only hinting keeps: the horizontal stems' edges and the glyph path's
/// hint maps.
#[derive(Debug)]
struct Hinted<'b> {
    blues: &'b Blues,
    stems: Stems,
    /// The edges blue zones capture from all stems, which place the others.
    initial: HintMap,
    /// The map of the current mask.
    current: HintMap,
    /// The map at the current subpath's first point.
    first: HintMap,
    /// The map of a counter mask, built only to place and lock its stems.
    counters: HintMap,
}

/// Which of [`Hinted`]'s maps [`Hinted::place`] builds.
#[derive(Clone, Copy)]
enum Map {
    Initial,
    Current,
    Counters,
}

impl Hinted<'_> {
    /// Places the edges of the `horizontal` stems `mask` selects into the
    /// `target` map: the em box's, then those captured or placed by an
    /// earlier map, then the rest, adjusted. The initial map holds the
    /// captured edges alone and one at zero below or above them all; the
    /// others are placed through it, and record where their stems went, so
    /// that later maps keep them there.
    fn place(
        &mut self,
        target: Map,
        horizontal: usize,
        mask: &Mask,
        origin: CharCoord,
        work: &mut WorkBudget,
    ) -> Result<()> {
        let (map, initial) = match target {
            Map::Initial => (&mut self.initial, None),
            Map::Current => (&mut self.current, Some(&self.initial)),
            Map::Counters => (&mut self.counters, Some(&self.initial)),
        };
        let (blues, stems) = (self.blues, &mut self.stems);
        map.count = 0;
        let scale = blues.scale;
        if let Some([bottom, top]) = blues.em_box {
            map.insert(StemEdges::Ghost(bottom), initial, scale, work)?;
            map.insert(StemEdges::Ghost(top), initial, scale, work)?;
        }
        // The mask covers the horizontal stems, so there are at most 96.
        let mut pending = *mask;
        for i in 0..horizontal {
            if pending.bit(i) {
                let mut stem = StemEdges::edges(stems, i, origin, scale);
                if stem.as_slice().iter().any(|edge| edge.is_locked()) || blues.capture(&mut stem) {
                    map.insert(stem, initial, scale, work)?;
                    pending.clear(i);
                }
            }
        }
        if initial.is_some() {
            for i in (0..horizontal).filter(|&i| pending.bit(i)) {
                let stem = StemEdges::edges(stems, i, origin, scale);
                map.insert(stem, initial, scale, work)?;
            }
        } else if map.count == 0
            || map.edges[0].cs > CharCoord::ZERO
            || map.edges[map.count - 1].cs < CharCoord::ZERO
        {
            // Locks the baseline of glyphs without hints there.
            let zero = Edge::synthetic(
                EdgeFlags::GHOST_BOTTOM,
                CharCoord::ZERO,
                DeviceCoord::ZERO,
                scale,
            );
            map.insert(StemEdges::Ghost(zero), initial, scale, work)?;
        }
        map.adjust(work)?;
        if initial.is_some() {
            for edge in map.edges[..map.count].iter().filter(|e| !e.is_synthetic()) {
                let stem = &mut stems[usize::from(edge.index)];
                if edge.is_top() {
                    stem.max_ds = edge.ds;
                } else {
                    stem.min_ds = edge.ds;
                }
                stem.used = true;
            }
        }
        Ok(())
    }

    /// The initial map, once: from all `count` stems, of which `horizontal`
    /// are horizontal, at the origin of the map that needs it first.
    fn build_initial(
        &mut self,
        count: usize,
        horizontal: usize,
        origin: CharCoord,
        work: &mut WorkBudget,
    ) -> Result<()> {
        // The initial map always gets an edge, including the synthetic baseline.
        if self.initial.count != 0 {
            return Ok(());
        }
        let mut all = Mask::default();
        all.set_all(count)?;
        self.place(Map::Initial, horizontal, &all, origin, work)
    }
}

/// The hints of one charstring: the number of its stem hints and its hint
/// mask, which decide how the charstring reads, and, hinting, the stems'
/// edges and the hint maps of its glyph path. Unhinted, the hint maps hold no
/// edges, so points scale uniformly; only whether the current one is built is
/// kept.
#[derive(Debug)]
pub(super) struct Hints<'b> {
    horizontal: usize,
    vertical: usize,
    mask: Mask,
    /// The vertical offset of a `seac` accent, which moves its stems.
    origin: CharCoord,
    hinted: Option<Hinted<'b>>,
}

impl<'b> Hints<'b> {
    /// The hints of a charstring placed by `blues`, or unhinted without.
    pub(super) fn new(blues: Option<&'b Blues>, origin: CharCoord) -> Self {
        Self {
            horizontal: 0,
            vertical: 0,
            mask: Mask::default(),
            origin,
            hinted: blues.map(|blues| Hinted {
                blues,
                stems: [Stem::default(); MAX_HINTS],
                initial: HintMap::new(),
                current: HintMap::new(),
                first: HintMap::new(),
                counters: HintMap::new(),
            }),
        }
    }

    const fn count(&self) -> usize {
        self.horizontal.saturating_add(self.vertical)
    }

    /// Whether the stems are fixed: stem operators are ignored once a hint
    /// mask is read or, at the first move, set.
    pub(super) const fn are_fixed(&self) -> bool {
        !matches!(self.mask.phase, MaskPhase::Unset)
    }

    /// Whether a hint mask was read since the last hint map was built.
    pub(super) const fn mask_is_new(&self) -> bool {
        matches!(
            self.mask.phase,
            MaskPhase::PendingFirst | MaskPhase::PendingReplacement
        )
    }

    /// The current hint map; `None` unhinted.
    pub(super) fn current(&self) -> Option<&HintMap> {
        self.hinted.as_ref().map(|h| &h.current)
    }

    /// The hint map of the subpath's first point; `None` unhinted.
    pub(super) fn first(&self) -> Option<&HintMap> {
        self.hinted.as_ref().map(|h| &h.first)
    }

    pub(super) const fn current_is_valid(&self) -> bool {
        self.mask.phase.has_map()
    }

    /// Declares the stems of an operator's operands, past an odd first one,
    /// as running sums.
    pub(super) fn add_stems(&mut self, horizontal: bool, operands: &[Number]) {
        let count = operands.len() / 2;
        if !horizontal {
            self.vertical = self.vertical.saturating_add(count);
            return;
        }
        let first = self.horizontal;
        self.horizontal = first.saturating_add(count);
        let Some(stems) = self.hinted.as_mut().and_then(|h| h.stems.get_mut(first..)) else {
            return;
        };
        let mut position = CharCoord::ZERO;
        for (stem, pair) in stems
            .iter_mut()
            .zip(operands[operands.len() % 2..].chunks_exact(2))
        {
            let min = position.shifted(pair[0]);
            position = min.shifted(pair[1]);
            *stem = Stem {
                min,
                max: position,
                ..Stem::default()
            };
        }
    }

    /// The mask after a `hintmask`.
    pub(super) fn read_mask(&mut self, r: &mut Reader<'_>) -> Result<()> {
        self.mask.read(r, self.count())
    }

    /// The mask after a `cntrmask`. Hinting, a hint map is built from it and
    /// discarded, which places and locks the stems it selects.
    pub(super) fn read_counter_mask(
        &mut self,
        r: &mut Reader<'_>,
        work: &mut WorkBudget,
    ) -> Result<()> {
        let (count, horizontal) = (self.count(), self.horizontal);
        let mut mask = Mask::default();
        mask.read(r, count)?;
        if let Some(h) = &mut self.hinted {
            // Counter hints, and an initial map built for them, are placed
            // without the accent offset.
            h.build_initial(count, horizontal, CharCoord::ZERO, work)?;
            h.place(Map::Counters, horizontal, &mask, CharCoord::ZERO, work)?;
        }
        Ok(())
    }

    /// Builds the map from the current mask, selecting all stems if there is
    /// no mask yet. The first mask fixes the stem count for subsequent maps.
    pub(super) fn build_current(&mut self, work: &mut WorkBudget) -> Result<()> {
        let (count, horizontal, origin) = (self.count(), self.horizontal, self.origin);
        if let Some(h) = &mut self.hinted {
            h.build_initial(count, horizontal, origin, work)?;
        }
        if !self.are_fixed() {
            self.mask.set_all(count)?;
        }
        if let Some(h) = &mut self.hinted {
            h.place(Map::Current, horizontal, &self.mask, origin, work)?;
        }
        self.mask.phase = MaskPhase::Applied;
        Ok(())
    }

    /// Keeps the current map for the subpath's first point.
    pub(super) fn save_first(&mut self) {
        if let Some(h) = &mut self.hinted {
            h.first.copy_from(&h.current);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hint_mapping_wraps_coordinate_differences_and_scaled_results() {
        let mut map = HintMap::new();
        let double = HintScale(0x2_0000);
        let coordinate = CharCoord(0x4000_0000);
        assert_eq!(double.position_wide(coordinate), 1_i64 << 31);
        assert_eq!(map.map(coordinate, double), DeviceCoord(i32::MIN));

        let identity = HintScale(0x1_0000);
        map.edges[0] = Edge::synthetic(
            EdgeFlags::GHOST_BOTTOM,
            CharCoord(i32::MAX),
            DeviceCoord::ZERO,
            identity,
        );
        map.count = 1;
        assert_eq!(map.map(CharCoord(i32::MIN), identity), DeviceCoord(1));
    }
}
