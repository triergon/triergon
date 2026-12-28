//! The instructions that place points between others: IP, IUP and ISECT.

use super::exec::{Machine, Run};
use super::math;
use super::zone::ZonePointer::{self, Zp0, Zp1, Zp2};
use super::zone::{TOUCHED_X, TOUCHED_Y, Zone, ZoneId};
use crate::fixed;
use crate::outline::Point;
use std::ops::Range;
use triergon_core::BudgetVec;

impl Machine<'_> {
    pub(super) fn intersect(&mut self) {
        let b1 = self.pop_point(Zp0);
        let b0 = self.pop_point(Zp0);
        let a1 = self.pop_point(Zp1);
        let a0 = self.pop_point(Zp1);
        let p = self.pop_point(Zp2);
        let (Some(b1), Some(b0), Some(a1), Some(a0), Some(p)) = (b1, b0, a1, a0, p) else {
            return;
        };
        let target = intersection(
            [self.current(Zp1, a0), self.current(Zp1, a1)],
            [self.current(Zp0, b0), self.current(Zp0, b1)],
        );
        // Observed: ISECT moves glyph points in x too, and after IUP in both
        // directions (`intersections`).
        let z = self.zone_mut(Zp2);
        z.current.as_mut_slice()[p] = target;
        z.flags.as_mut_slice()[p] |= TOUCHED_X | TOUCHED_Y;
    }

    /// IP. Observed: between glyph points the original distances are
    /// measured in font units and left unscaled, so a point whose reference
    /// points share an original position moves to its font-unit distance
    /// from rp1 (`interpolation`, `interpolation-ip`).
    pub(super) fn interpolate(&mut self) -> Run {
        let Some(count) = self.looped(0)? else {
            return Ok(());
        };
        let (r1, r2) = (self.state.rp[1], self.state.rp[2]);
        let valid = r1 < self.zone(Zp0).len() && r2 < self.zone(Zp1).len();
        let units = self.state.zp.iter().all(|&z| z == ZoneId::Glyph);
        let original = |m: &Self, za: ZonePointer, a: usize, zb: ZonePointer, b: usize| {
            let v = m.dual_projection();
            let (pa, pb) = if units {
                (m.glyph.units.as_slice()[a], m.glyph.units.as_slice()[b])
            } else {
                (m.original(za, a), m.original(zb, b))
            };
            v.separation(pa, pb)
        };
        let (original_range, current_range) = if valid {
            (
                original(self, Zp1, r2, Zp0, r1),
                self.distance(Zp1, r2, Zp0, r1),
            )
        } else {
            (0, 0)
        };
        for _ in 0..count {
            let p = self.pop_point(Zp2);
            let Some(p) = p.filter(|_| valid) else {
                continue;
            };
            let from = original(self, Zp2, p, Zp0, r1);
            let current = self.distance(Zp2, p, Zp0, r1);
            let target = if original_range != 0 {
                math::mul_div(from, current_range, original_range)
            } else {
                from
            };
            self.move_point(Zp2, p, target.wrapping_sub(current), true);
        }
        Ok(())
    }

    /// IUP: interpolates the untouched points of each glyph contour between
    /// the touched ones, in x or y. Observed in backward compatibility mode:
    /// once IUP has run in both directions, glyph points no longer move
    /// (`backward-compatibility`).
    pub(super) fn interpolate_untouched(&mut self, x: bool) -> Run {
        let frozen = self.interpolated == [true; 2];
        self.interpolated[usize::from(!x)] = true;
        if frozen || self.zone_id(Zp2) == ZoneId::Twilight {
            return Ok(());
        }
        self.charge(self.glyph.len())?;
        let touched = if x { TOUCHED_X } else { TOUCHED_Y };
        let z = &mut *self.glyph;
        let mut start = 0;
        for i in 0..z.ends.len() {
            let end = (z.ends.as_slice()[i] as usize).min(z.len());
            let range = start..end;
            start = end;
            let is_touched = |z: &Zone, p: usize| z.flags.as_slice()[p] & touched != 0;
            let Some(first) = range.clone().find(|&p| is_touched(z, p)) else {
                continue;
            };
            let mut previous = first;
            let mut p = first + 1;
            loop {
                if p == range.end {
                    p = range.start;
                }
                if p == first {
                    break;
                }
                if is_touched(z, p) {
                    interpolate_run(z, x, previous, p, range.clone());
                    previous = p;
                }
                p += 1;
            }
            interpolate_run(z, x, previous, first, range);
        }
        Ok(())
    }
}

/// Moves the untouched points after `a` and before `b`, on the contour
/// `range`, between the touched points `a` and `b`, along x or y. Observed:
/// the touched point lower in font units is the low one; a point whose
/// scaled original position is at or below the low one's is shifted with
/// it, else one at or above the high one's is shifted with that, both from
/// its current position; a point between them is placed by a 16.16 ratio of
/// the touched points' current to font-unit distance, rounded
/// (`interpolation`, `interpolation-scaled-ends`).
fn interpolate_run(z: &mut Zone, x: bool, a: usize, b: usize, range: Range<usize>) {
    let at = |points: &BudgetVec<Point>, p: usize| {
        let point = points.as_slice()[p];
        if x { point.x } else { point.y }
    };
    let (ua, ub) = (at(&z.units, a), at(&z.units, b));
    let (low, high) = if ua <= ub { (a, b) } else { (b, a) };
    let (u_low, u_high) = (at(&z.units, low), at(&z.units, high));
    let (o_low, o_high) = (at(&z.original, low), at(&z.original, high));
    let (c_low, c_high) = (at(&z.current, low), at(&z.current, high));
    let ratio = (u_high > u_low).then(|| {
        fixed::div_fix(
            i64::from(c_high) - i64::from(c_low),
            i64::from(u_high) - i64::from(u_low),
        )
    });
    let mut p = a + 1;
    loop {
        if p == range.end {
            p = range.start;
        }
        if p == b {
            break;
        }
        let (u, o, c) = (at(&z.units, p), at(&z.original, p), at(&z.current, p));
        let v = match ratio {
            _ if o <= o_low => c.wrapping_add(c_low.wrapping_sub(o_low)),
            _ if o >= o_high => c.wrapping_add(c_high.wrapping_sub(o_high)),
            Some(ratio) => {
                let offset = fixed::mul_fix(i64::from(u) - i64::from(u_low), ratio);
                c_low.wrapping_add(offset as i32)
            }
            None => c,
        };
        let point = &mut z.current.as_mut_slice()[p];
        if x {
            point.x = v;
        } else {
            point.y = v;
        }
        p += 1;
    }
}

/// Where lines `a` and `b` cross, as ISECT places a point. Observed: the
/// products are taken in 26.6 and the crossing found from line `a`, each
/// quotient rounded; lines within about three degrees of parallel give the
/// average of the four points, truncated (`intersections`).
fn intersection(a: [Point; 2], b: [Point; 2]) -> Point {
    let product = math::mul;
    let (dax, day) = (a[1].x.wrapping_sub(a[0].x), a[1].y.wrapping_sub(a[0].y));
    let (dbx, dby) = (b[1].x.wrapping_sub(b[0].x), b[1].y.wrapping_sub(b[0].y));
    let (dx, dy) = (b[0].x.wrapping_sub(a[0].x), b[0].y.wrapping_sub(a[0].y));
    let discriminant = product(dax, dby).wrapping_sub(product(day, dbx));
    let dot = product(dax, dbx).wrapping_add(product(day, dby));
    if 19 * i64::from(discriminant).abs() > i64::from(dot).abs() {
        let t = product(dx, dby).wrapping_sub(product(dy, dbx));
        Point::new(
            a[0].x.wrapping_add(math::mul_div(t, dax, discriminant)),
            a[0].y.wrapping_add(math::mul_div(t, day, discriminant)),
        )
    } else {
        let average = |v: [i32; 4]| (v.iter().map(|&v| i64::from(v)).sum::<i64>() / 4) as i32;
        Point::new(
            average([a[0].x, a[1].x, b[0].x, b[1].x]),
            average([a[0].y, a[1].y, b[0].y, b[1].y]),
        )
    }
}
