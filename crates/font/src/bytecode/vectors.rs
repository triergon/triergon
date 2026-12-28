//! The instructions that set and read the projection and freedom vectors.

use super::exec::{Machine, Run, Stop};
use super::math::Vector;
use super::opcode::{
    GFV, GPV, SDPVTL, SDPVTL_LAST, SFVFS, SFVTCA_X, SFVTCA_Y, SFVTL, SFVTL_LAST, SFVTPV, SPVFS,
    SPVTCA_X, SPVTCA_Y, SPVTL, SVTCA_Y,
};
use super::zone::ZonePointer::{Zp1, Zp2};

impl Machine<'_> {
    fn set_vector(&mut self, projection: bool, v: Vector) {
        if projection {
            self.state.projection = v;
            self.state.dual = None;
        } else {
            self.state.freedom = v;
        }
    }

    pub(super) fn vector_instruction(&mut self, op: u8) -> Run {
        match op {
            SVTCA_Y..=SFVTCA_X => self.set_axis_vectors(op),
            SPVTL..=SFVTL_LAST | SDPVTL | SDPVTL_LAST => self.set_line_vectors(op),
            SPVFS | SFVFS => {
                if let Some(v) = self.stack_vector() {
                    self.set_vector(op == SPVFS, v);
                }
            }
            GPV | GFV => {
                let v = if op == GPV {
                    self.state.projection
                } else {
                    self.state.freedom
                };
                self.push_value(v.x)?;
                self.push_value(v.y)?;
            }
            SFVTPV => self.state.freedom = self.state.projection,
            _ => return Err(Stop::Program),
        }
        Ok(())
    }

    fn set_axis_vectors(&mut self, op: u8) {
        let vector = if op & 1 == 0 { Vector::Y } else { Vector::X };
        // SVTCA sets both vectors, SPVTCA projection, and SFVTCA freedom.
        if op < SFVTCA_Y {
            self.set_vector(true, vector);
        }
        if !(SPVTCA_Y..=SPVTCA_X).contains(&op) {
            self.set_vector(false, vector);
        }
    }

    fn set_line_vectors(&mut self, op: u8) {
        let Some(line) = self.pop_line() else {
            return;
        };
        let perpendicular = op & 1 != 0;
        let vector = self.line_vector(line, perpendicular, false);
        if op >= SDPVTL {
            self.state.dual = Some(self.line_vector(line, perpendicular, true));
            self.state.projection = vector;
        } else {
            self.set_vector(op < SFVTL, vector);
        }
    }

    /// The two points of a line, as SPVTL, SFVTL and SDPVTL pop them: the
    /// first in the zone zp2 points to, the second in zp1's (OpenType, "The
    /// TrueType Instruction Set").
    fn pop_line(&mut self) -> Option<(usize, usize)> {
        let first = self.pop_point(Zp2);
        let second = self.pop_point(Zp1);
        Some((first?, second?))
    }

    /// The unit vector along a line, from the original or the current
    /// positions. Observed: it runs from the first point popped to the
    /// second, and `perpendicular` turns it a quarter counter-clockwise; a
    /// line of zero length gives the x axis either way (`vectors`).
    fn line_vector(
        &self,
        (first, second): (usize, usize),
        perpendicular: bool,
        original: bool,
    ) -> Vector {
        let (a, b) = if original {
            (self.original(Zp2, first), self.original(Zp1, second))
        } else {
            (self.current(Zp2, first), self.current(Zp1, second))
        };
        match Vector::along(b.x.wrapping_sub(a.x), b.y.wrapping_sub(a.y)) {
            Some(v) if perpendicular => v.perpendicular(),
            Some(v) => v,
            None => Vector::X,
        }
    }

    /// The vector SPVFS and SFVFS set: the stack's two 2.14 values,
    /// normalized; `None` for a zero vector, which leaves the vector as it
    /// was (observed, `vectors-from-stack`).
    fn stack_vector(&mut self) -> Option<Vector> {
        let y = self.pop();
        let x = self.pop();
        Vector::along(i32::from(x as i16), i32::from(y as i16))
    }
}
