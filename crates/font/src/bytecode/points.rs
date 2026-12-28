//! The instructions that measure, move, align and shift points, and the access
//! to points they share.

use super::exec::{Machine, Run, value_at};
use super::math::{self, Vector};
use super::opcode::FLIPRGON;
use super::zone::ZonePointer::{self, Zp0, Zp1, Zp2};
use super::zone::{ON_CURVE, TOUCHED_X, TOUCHED_Y, Zone, ZoneId};
use crate::outline::Point;
use std::ops::Range;

/// What a DELTA instruction adjusts.
#[derive(Clone, Copy)]
pub(super) enum DeltaTarget {
    Point,
    ControlValue,
}

impl Machine<'_> {
    /// A point of the zone `zone` points to; `None` for one outside it, which
    /// the instruction then leaves alone (observed, `stack-underflow`).
    pub(super) fn pop_point(&mut self, zone: ZonePointer) -> Option<usize> {
        let p = self.pop();
        usize::try_from(p)
            .ok()
            .filter(|&p| p < self.zone(zone).len())
    }

    /// The zone `pointer` points to.
    pub(super) const fn zone_id(&self, pointer: ZonePointer) -> ZoneId {
        self.state.zp[pointer as usize]
    }

    pub(super) fn zone(&self, zone: ZonePointer) -> &Zone {
        match self.zone_id(zone) {
            ZoneId::Twilight => self.twilight,
            ZoneId::Glyph => self.glyph,
        }
    }

    pub(super) fn zone_mut(&mut self, zone: ZonePointer) -> &mut Zone {
        match self.zone_id(zone) {
            ZoneId::Twilight => self.twilight,
            ZoneId::Glyph => self.glyph,
        }
    }

    pub(super) fn current(&self, zone: ZonePointer, p: usize) -> Point {
        self.zone(zone).current.as_slice()[p]
    }

    pub(super) fn original(&self, zone: ZonePointer, p: usize) -> Point {
        self.zone(zone).original.as_slice()[p]
    }

    /// The vector original positions are measured along.
    pub(super) fn dual_projection(&self) -> Vector {
        self.state.dual.unwrap_or(self.state.projection)
    }

    /// The projection of the current position of `a` relative to `b`.
    pub(super) fn distance(&self, za: ZonePointer, a: usize, zb: ZonePointer, b: usize) -> i32 {
        self.state
            .projection
            .separation(self.current(za, a), self.current(zb, b))
    }

    /// The distance of `a` from `b` in the original outline, along the dual
    /// projection vector where one is set.
    ///
    /// Observed: between glyph points it is measured in font units, then
    /// scaled by the scale the points load at (`projections`,
    /// `original-distances`).
    pub(super) fn original_distance(
        &self,
        za: ZonePointer,
        a: usize,
        zb: ZonePointer,
        b: usize,
    ) -> i32 {
        let v = self.dual_projection();
        if self.zone_id(za) == ZoneId::Glyph
            && self.zone_id(zb) == ZoneId::Glyph
            && self.glyph.font_units
        {
            let units = self.glyph.units.as_slice();
            return math::scale(v.separation(units[a], units[b]), self.size.scale);
        }
        v.separation(self.original(za, a), self.original(zb, b))
    }

    pub(super) fn coordinate(&self, zone: ZonePointer, p: usize) -> i32 {
        let c = self.current(zone, p);
        self.state.projection.project(c.x, c.y)
    }

    /// Moves point `p` of the zone `zone` points to along the freedom vector
    /// until its projection has changed by `distance`, and touches it.
    pub(super) fn move_point(&mut self, zone: ZonePointer, p: usize, distance: i32, touch: bool) {
        if let Some((_, dy)) = self.displacement(distance) {
            self.shift_point(zone, p, dy, touch);
        }
    }

    /// The move along the freedom vector that changes a projection by
    /// `distance`; `None` where the vectors are perpendicular.
    pub(super) fn displacement(&self, distance: i32) -> Option<(i32, i32)> {
        let (f, pv) = (self.state.freedom, self.state.projection);
        if f == pv && (f == Vector::X || f == Vector::Y) {
            return Some((
                if f == Vector::X { distance } else { 0 },
                if f == Vector::Y { distance } else { 0 },
            ));
        }
        let dot = f.dot(pv);
        (dot != 0).then(|| {
            (
                math::mul_div(distance, f.x, dot),
                math::mul_div(distance, f.y, dot),
            )
        })
    }

    /// Moves point `p` by `dy` in y, touching it in the directions the
    /// freedom vector has. Observed in backward compatibility mode: no point
    /// moves in x, in the glyph zone or the twilight zone, and no glyph point
    /// moves once IUP has run in both directions (`backward-compatibility`,
    /// `twilight-moves`, `twilight-moves-more`); the instructions that place
    /// twilight points set their x.
    pub(super) fn shift_point(&mut self, zone: ZonePointer, p: usize, dy: i32, touch: bool) {
        let glyph = self.zone_id(zone) == ZoneId::Glyph;
        let frozen = glyph && self.interpolated == [true; 2];
        let z = self.zone_mut(zone);
        let point = &mut z.current.as_mut_slice()[p];
        if !frozen {
            point.y = point.y.wrapping_add(dy);
        }
        if touch {
            self.touch(zone, p);
        }
    }

    /// Touches point `p` in the directions the freedom vector has.
    fn touch(&mut self, zone: ZonePointer, p: usize) {
        let mask = self.touch_mask();
        self.zone_mut(zone).flags.as_mut_slice()[p] |= mask;
    }

    pub(super) fn touch_mask(&self) -> u8 {
        let freedom = self.state.freedom;
        (u8::from(freedom.x != 0) * TOUCHED_X) | (u8::from(freedom.y != 0) * TOUCHED_Y)
    }

    /// UTP.
    pub(super) fn untouch(&mut self) {
        if let Some(p) = self.pop_point(Zp0) {
            let mask = self.touch_mask();
            self.zone_mut(Zp0).flags.as_mut_slice()[p] &= !mask;
        }
    }

    /// MDAP.
    pub(super) fn move_direct_absolute(&mut self, round: bool) {
        let Some(p) = self.pop_point(Zp0) else {
            return;
        };
        let distance = if round {
            let c = self.coordinate(Zp0, p);
            self.state.round.apply(c).wrapping_sub(c)
        } else {
            0
        };
        self.move_point(Zp0, p, distance, true);
        self.state.rp[0] = p;
        self.state.rp[1] = p;
    }

    /// GC.
    pub(super) fn get_coordinate(&mut self, original: bool) -> Run {
        let coordinate = match self.pop_point(Zp2) {
            Some(p) if original => {
                let o = self.original(Zp2, p);
                self.dual_projection().project(o.x, o.y)
            }
            Some(p) => self.coordinate(Zp2, p),
            None => 0,
        };
        self.push_value(coordinate)
    }

    /// MD.
    pub(super) fn measure_distance(&mut self, original: bool) -> Run {
        let p2 = self.pop_point(Zp1);
        let p1 = self.pop_point(Zp0);
        let distance = match (p1, p2) {
            (Some(p1), Some(p2)) if original => self.original_distance(Zp0, p1, Zp1, p2),
            (Some(p1), Some(p2)) => self.distance(Zp0, p1, Zp1, p2),
            _ => 0,
        };
        self.push_value(distance)
    }

    pub(super) fn set_coordinate(&mut self) {
        let target = self.pop();
        let Some(point) = self.pop_point(Zp2) else {
            return;
        };
        let current = self.coordinate(Zp2, point);
        self.move_point(Zp2, point, target.wrapping_sub(current), true);
        // In the twilight zone SCFS moves the original position too.
        if self.zone_id(Zp2) == ZoneId::Twilight {
            let zone = self.zone_mut(Zp2);
            zone.original.as_mut_slice()[point] = zone.current.as_slice()[point];
        }
    }

    pub(super) fn flip_points(&mut self) -> Run {
        let count = self.looped(0)?.unwrap_or(0);
        for _ in 0..count {
            if let Some(p) = self.pop_point(Zp0) {
                self.zone_mut(Zp0).flags.as_mut_slice()[p] ^= ON_CURVE;
            }
        }
        Ok(())
    }

    pub(super) fn set_point_flags(&mut self, op: u8) -> Run {
        let high = self.pop();
        let low = self.pop();
        let len = self.zone(Zp0).len();
        let (Ok(low), Ok(high)) = (usize::try_from(low), usize::try_from(high)) else {
            return Ok(());
        };
        if low <= high && high < len {
            self.charge(high - low + 1)?;
            for f in &mut self.zone_mut(Zp0).flags.as_mut_slice()[low..=high] {
                if op == FLIPRGON {
                    *f |= ON_CURVE;
                } else {
                    *f &= !ON_CURVE;
                }
            }
        }
        Ok(())
    }

    pub(super) fn align_points(&mut self) {
        let p2 = self.pop_point(Zp0);
        let p1 = self.pop_point(Zp1);
        if let (Some(p1), Some(p2)) = (p1, p2) {
            let d = self.distance(Zp0, p2, Zp1, p1) / 2;
            self.move_point(Zp1, p1, d, true);
            self.move_point(Zp0, p2, -d, true);
        }
    }

    pub(super) fn align_to_reference(&mut self) -> Run {
        let r = self.state.rp[0];
        let Some(count) = self.looped(0)? else {
            return Ok(());
        };
        let valid = r < self.zone(Zp0).len();
        for _ in 0..count {
            if let Some(p) = self.pop_point(Zp1).filter(|_| valid) {
                let d = self.distance(Zp1, p, Zp0, r);
                self.move_point(Zp1, p, d.wrapping_neg(), true);
            }
        }
        Ok(())
    }

    pub(super) fn move_stack_indirect_relative(&mut self, set_reference: bool) {
        let distance = self.pop();
        let Some(point) = self.pop_point(Zp1) else {
            return;
        };
        let reference = self.state.rp[0];
        if reference >= self.zone(Zp0).len() {
            return;
        }
        // MSIRP starts a twilight point at the original reference position
        // plus the freedom-vector displacement, which vanishes for
        // perpendicular vectors. The move then uses the current reference.
        if self.zone_id(Zp1) == ZoneId::Twilight {
            let origin = self.original(Zp0, reference);
            let (dx, dy) = self.displacement(distance).unwrap_or_default();
            let at = Point::new(origin.x.wrapping_add(dx), origin.y.wrapping_add(dy));
            self.twilight.place(point, at);
        }
        self.move_relative(point, reference, distance, set_reference);
    }

    pub(super) fn move_indirect_absolute(&mut self, round: bool) {
        let n = self.pop();
        let Some(p) = self.pop_point(Zp0) else {
            return;
        };
        let mut distance = value_at(n, self.cvt);
        if self.zone_id(Zp0) == ZoneId::Twilight {
            // Observed: MIAP places a twilight point at the control value
            // along the projection vector (`twilight`).
            let v = self.state.projection;
            let at = Point::new(
                math::mul_div(distance, v.x, 0x4000),
                math::mul_div(distance, v.y, 0x4000),
            );
            self.twilight.place(p, at);
        }
        let current = self.coordinate(Zp0, p);
        if round {
            if (distance.wrapping_sub(current)).wrapping_abs() > self.state.cut_in {
                distance = current;
            }
            distance = self.state.round.apply(distance);
        }
        self.move_point(Zp0, p, distance.wrapping_sub(current), true);
        self.state.rp[0] = p;
        self.state.rp[1] = p;
    }

    pub(super) fn move_direct_relative(&mut self, op: u8) {
        let Some(p) = self.pop_point(Zp1) else {
            return;
        };
        let r = self.state.rp[0];
        if r >= self.zone(Zp0).len() {
            return;
        }
        let d = self.fit_single_width(self.original_distance(Zp1, p, Zp0, r));
        let d = self.finish_distance(op, d, d);
        self.move_relative(p, r, d, op & 16 != 0);
    }

    pub(super) fn move_indirect_relative(&mut self, op: u8) {
        let n = self.pop();
        let Some(p) = self.pop_point(Zp1) else {
            return;
        };
        let r = self.state.rp[0];
        if r >= self.zone(Zp0).len() {
            return;
        }
        let mut cvt = self.fit_single_width(value_at(n, self.cvt));
        if self.zone_id(Zp1) == ZoneId::Twilight {
            // Observed: a twilight point starts at rp0's original position
            // plus the control value along the freedom vector, x included,
            // then moves in y only (`twilight-relative`, `twilight-moves`).
            let o = self.original(Zp0, r);
            let f = self.state.freedom;
            let at = Point::new(
                o.x.wrapping_add(math::mul_div(cvt, f.x, 0x4000)),
                o.y.wrapping_add(math::mul_div(cvt, f.y, 0x4000)),
            );
            self.twilight.place(p, at);
        }
        // Observed: unlike MDRP, MIRP measures the original distance between
        // the scaled original positions (`original-distances-mirp`).
        let original = self
            .dual_projection()
            .separation(self.original(Zp1, p), self.original(Zp0, r));
        if self.state.auto_flip && (original ^ cvt) < 0 {
            cvt = cvt.wrapping_neg();
        }
        if op & 4 != 0 && (cvt.wrapping_sub(original)).wrapping_abs() > self.state.cut_in {
            cvt = original;
        }
        let d = self.finish_distance(op, cvt, original);
        self.move_relative(p, r, d, op & 16 != 0);
    }

    /// Applies the cut-in to the signed distance before auto flip. A
    /// negative distance within the cut-in takes the negated single width
    /// (probe `single-width-signed`).
    fn fit_single_width(&self, distance: i32) -> i32 {
        let width = self.state.single_width;
        if distance.wrapping_sub(width).wrapping_abs() >= self.state.single_width_cut_in {
            distance
        } else if distance < 0 {
            width.wrapping_neg()
        } else {
            width
        }
    }

    /// Rounds a relative move's distance when the flags ask for it and keeps
    /// it at least the minimum distance, in the direction of `original`.
    fn finish_distance(&self, op: u8, d: i32, original: i32) -> i32 {
        let mut d = if op & 4 != 0 {
            self.state.round.apply(d)
        } else {
            d
        };
        if op & 8 != 0 {
            let minimum = self.state.minimum_distance;
            if original >= 0 {
                if d < minimum {
                    d = minimum;
                }
            } else if d > minimum.wrapping_neg() {
                d = minimum.wrapping_neg();
            }
        }
        d
    }

    /// Places a relative move's point along the projection and updates its references.
    fn move_relative(
        &mut self,
        point: usize,
        reference: usize,
        distance: i32,
        set_reference: bool,
    ) {
        let current = self.distance(Zp1, point, Zp0, reference);
        self.move_point(Zp1, point, distance.wrapping_sub(current), true);
        self.state.rp[1] = reference;
        self.state.rp[2] = point;
        if set_reference {
            self.state.rp[0] = point;
        }
    }

    /// The reference point SHP, SHC and SHZ use, and how far it has moved
    /// along the projection vector.
    fn reference_shift(&self, op: u8) -> Option<(ZonePointer, usize, i32)> {
        let (zone, r) = if op & 1 == 1 {
            (Zp0, self.state.rp[1])
        } else {
            (Zp1, self.state.rp[2])
        };
        (r < self.zone(zone).len()).then(|| {
            let d = self
                .state
                .projection
                .separation(self.current(zone, r), self.original(zone, r));
            (zone, r, d)
        })
    }

    /// SHP.
    pub(super) fn shift_points(&mut self, op: u8) -> Run {
        let Some(count) = self.looped(0)? else {
            return Ok(());
        };
        let reference = self.reference_shift(op);
        for _ in 0..count {
            let p = self.pop_point(Zp2);
            if let (Some(p), Some((_, _, d))) = (p, reference) {
                self.move_point(Zp2, p, d, true);
            }
        }
        Ok(())
    }

    /// SHC. Observed: on a contour the glyph does not have it does nothing
    /// (`shifts-invalid-contour`), and it touches the points it moves, as
    /// SHZ does not (`shifts`).
    pub(super) fn shift_contour(&mut self, op: u8) -> Run {
        let c = self.pop();
        let ends = self.zone(Zp2).ends.as_slice();
        let range = usize::try_from(c).ok().and_then(|c| {
            let end = *ends.get(c)? as usize;
            let start = if c == 0 { 0 } else { ends[c - 1] as usize };
            Some(start..end)
        });
        match range {
            Some(range) => self.shift_range(op, range, true),
            None => Ok(()),
        }
    }

    /// SHZ.
    pub(super) fn shift_zone(&mut self, op: u8) -> Run {
        let Some(zone) = self.pop_zone() else {
            return Ok(());
        };
        let saved = std::mem::replace(&mut self.state.zp[Zp2 as usize], zone);
        let shifted = self.shift_range(op, 0..self.zone(Zp2).len(), false);
        self.state.zp[Zp2 as usize] = saved;
        shifted
    }

    /// Moves the points `range` of zp2's zone as far as the reference point
    /// has moved, but for that point itself.
    fn shift_range(&mut self, op: u8, range: Range<usize>, touch: bool) -> Run {
        let Some((zone, r, d)) = self.reference_shift(op) else {
            return Ok(());
        };
        self.charge(range.len())?;
        let same = self.zone_id(zone) == self.zone_id(Zp2);
        for p in range {
            if !(same && p == r) {
                self.move_point(Zp2, p, d, touch);
            }
        }
        Ok(())
    }

    pub(super) fn shift_by_pixels(&mut self) -> Run {
        let Some(count) = self.looped(1)? else {
            return Ok(());
        };
        let amount = self.pop();
        let dy = math::mul_div(amount, self.state.freedom.y, 0x4000);
        for _ in 0..count {
            if let Some(p) = self.pop_point(Zp2) {
                // Observed: in a simple glyph's zone SHPIX moves only points
                // already touched in y (`backward-compatibility`), in a
                // composite's any (`composites`).
                if self.untouched_simple(Zp2, p) {
                    continue;
                }
                self.shift_point(Zp2, p, dy, true);
            }
        }
        Ok(())
    }

    /// A DELTA instruction's amount for `arg` at this size, if it applies:
    /// `range` is 0, 16 or 32 for DELTA*1, *2 and *3.
    fn delta(&self, arg: i32, range: i32) -> Option<i32> {
        let ppem = self.state.delta_base + range + ((arg >> 4) & 15);
        if ppem != i32::from(self.size.ppem) {
            return None;
        }
        let steps = (arg & 15) - 8;
        let steps = if steps >= 0 { steps + 1 } else { steps };
        Some((steps * 64) >> self.state.delta_shift)
    }

    pub(super) fn delta_pairs(&mut self, target: DeltaTarget, range: i32) -> Run {
        let count = self.pop();
        // A DELTA instruction stops at the first pair the stack no longer holds.
        for _ in 0..count.max(0) {
            if self.stack.len() < 2 {
                break;
            }
            self.charge(1)?;
            let index = self.pop();
            let arg = self.pop();
            let (Ok(index), Some(amount)) = (usize::try_from(index), self.delta(arg, range)) else {
                continue;
            };
            match target {
                DeltaTarget::Point => {
                    if index < self.zone(Zp0).len() && !self.untouched_simple(Zp0, index) {
                        self.move_point(Zp0, index, amount, true);
                    }
                }
                DeltaTarget::ControlValue => {
                    if let Some(value) = self.cvt.get_mut(index) {
                        *value = value.wrapping_add(amount);
                    }
                }
            }
        }
        Ok(())
    }

    /// Whether point `p` of the zone `zone` points to is a point of a simple
    /// glyph not yet touched in y, which SHPIX and DELTAP leave alone
    /// (observed, `backward-compatibility`, `moves-delta`).
    fn untouched_simple(&self, zone: ZonePointer, p: usize) -> bool {
        self.zone_id(zone) == ZoneId::Glyph
            && self.glyph.font_units
            && self.glyph.flags.as_slice()[p] & TOUCHED_Y == 0
    }
}
