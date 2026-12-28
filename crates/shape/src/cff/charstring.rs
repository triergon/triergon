//! The charstring interpreter: the box of the points a glyph draws, its
//! operators those of Technical Note #5177.

use super::table::{Index, Program, charge};
use super::{Fault, Step, Version};
use triergon_core::{Error, WorkBudget};
use triergon_font::CFF_STANDARD_ENCODING;
use triergon_font::type2::{Opcode as Op, Operand, float_operand};

/// The argument stack's capacity, CFF2's limit, which HarfBuzz applies to CFF
/// too. probe: cff-stack, cff2-stack
const STACK: usize = 513;

/// The deepest subroutine nesting that runs: an eleventh nested call fails
/// the glyph, local and global calls counted together. probe:
/// cff-subr-depth, cff-gsubr-depth, cff2-subrs
const NESTING: u32 = 10;

/// A charstring fails at its 200000th operator or operand, the end of a
/// glyph's or subroutine's bytes counting as one; each component of an
/// accented glyph counts on its own. probe: cff-limits, cff2-limits
const OPERATIONS: u32 = 200_000;

/// One glyph's run: the box every component of it draws.
pub(super) struct Run<'p, 'a, 'w> {
    program: &'p Program<'a>,
    work: &'w mut WorkBudget,
    depth: u32,
    /// x min, y min, x max, y max.
    bounds: Option<[f64; 4]>,
}

/// The current point.
#[derive(Clone, Copy)]
struct Pen {
    x: f64,
    y: f64,
}

/// The state of one charstring, a glyph or a component of an accented one.
struct State {
    stack: [f64; STACK],
    len: usize,
    pen: Pen,
    /// Stems declared before the first hint or counter mask.
    stems: usize,
    /// Operators and operands run.
    operations: u32,
    masked: bool,
    /// The CFF2 regions `blend` reads.
    regions: usize,
    /// A variation index can only be selected before its first use.
    index_locked: bool,
}

/// How running a piece of charstring ended.
enum Flow {
    /// The bytes ran out.
    End,
    Return,
    Endchar,
}

impl<'p, 'a, 'w> Run<'p, 'a, 'w> {
    /// A run with nothing drawn, whose calls nest at most `depth` deep.
    pub(super) fn new(program: &'p Program<'a>, depth: u32, work: &'w mut WorkBudget) -> Self {
        Self {
            program,
            work,
            depth,
            bounds: None,
        }
    }

    /// The extents of the glyph `charstring` draws.
    pub(super) fn extents(mut self, charstring: &'a [u8]) -> Step<[i32; 4]> {
        self.glyph(charstring, (0.0, 0.0), true)?;
        Ok(self.rounded())
    }

    /// Runs a glyph's charstring from `origin`; `accents` allows the accented
    /// form of `endchar`, which a component of one may not use. probe:
    /// cff-endchar
    fn glyph(&mut self, charstring: &'a [u8], origin: (f64, f64), accents: bool) -> Step<()> {
        let mut s = State {
            stack: [0.0; STACK],
            len: 0,
            pen: Pen {
                x: origin.0,
                y: origin.1,
            },
            stems: 0,
            operations: 0,
            masked: false,
            regions: self.program.regions(self.program.vsindex),
            index_locked: false,
        };
        match self.code(&mut s, charstring, 0, accents)? {
            // CFF2 has no endchar; a CFF charstring must end with it, and a
            // number cut short ends it. probe: cff-box, cff-tail, cff2-tail
            Flow::End if self.program.version.is_cff2() => Ok(()),
            Flow::End | Flow::Return => Err(Fault::Glyph),
            Flow::Endchar => Ok(()),
        }
    }

    /// The extents of the box drawn so far.
    fn rounded(&self) -> [i32; 4] {
        let Some([x0, y0, x1, y1]) = self.bounds else {
            return [0; 4];
        };
        let side = |v: f64| (v + 0.5).floor();
        let (x, width) = if x0 < x1 {
            (side(x0) as i32, (side(x1) - side(x0)) as i32)
        } else {
            (0, 0)
        };
        let (y, height) = if y0 < y1 {
            (side(y1) as i32, (side(y0) - side(y1)) as i32)
        } else {
            (0, 0)
        };
        [x, y, width, height]
    }

    fn include(&mut self, x: f64, y: f64) {
        self.bounds = Some(match self.bounds {
            None => [x, y, x, y],
            Some([x0, y0, x1, y1]) => [x0.min(x), y0.min(y), x1.max(x), y1.max(y)],
        });
    }

    fn draw<const N: usize>(&mut self, pen: &mut Pen, deltas: [f64; N]) {
        self.include(pen.x, pen.y);
        for &[dx, dy] in deltas.as_chunks::<2>().0 {
            pen.x += dx;
            pen.y += dy;
            self.include(pen.x, pen.y);
        }
    }

    /// Runs `code`, a charstring or subroutine at call depth `depth`.
    fn code(&mut self, s: &mut State, code: &'a [u8], depth: u32, accents: bool) -> Step<Flow> {
        let mut at = 0;
        while let Some(&b0) = code.get(at) {
            self.count(s)?;
            at += 1;
            match float_operand(b0, code, &mut at) {
                Operand::Number(v) => {
                    let Some(top) = s.stack.get_mut(s.len) else {
                        return Err(Fault::Glyph);
                    };
                    *top = v;
                    s.len += 1;
                    continue;
                }
                Operand::ShortInteger => return Err(Fault::Glyph),
                // A short 16.16 operand ends this glyph or subroutine.
                Operand::ShortFixed => {
                    self.count(s)?;
                    return Ok(Flow::End);
                }
                Operand::Operator => {}
            }
            let op = if b0 == 12 {
                // An escape without its second byte ends the charstring, or
                // the subroutine it is in, after which the caller goes on.
                // probe: cff2-tail, cff2-subr-tail
                let Some(&b1) = code.get(at) else {
                    self.count(s)?;
                    return Ok(Flow::End);
                };
                at += 1;
                Op::escaped(b1)
            } else {
                Op::single(b0)
            };
            match op {
                Op::CALLSUBR | Op::CALLGSUBR => {
                    let subroutines = if op == Op::CALLSUBR {
                        self.program.local
                    } else {
                        Some(self.program.global)
                    };
                    let subroutines = subroutines.ok_or(Fault::Glyph)?;
                    let subroutine = self.call(s, &subroutines, depth)?;
                    match self.code(s, subroutine, depth + 1, accents)? {
                        Flow::Return => {}
                        // A CFF2 subroutine ends at its end; a CFF one must
                        // return. probe: cff-subrs, cff2-subrs
                        Flow::End if self.program.version.is_cff2() => {}
                        Flow::End => return Err(Fault::Glyph),
                        Flow::Endchar => return Ok(Flow::Endchar),
                    }
                }
                // return outside a subroutine fails. probe: cff-subrs,
                // cff2-tail
                Op::RETURN if depth == 0 => return Err(Fault::Glyph),
                Op::RETURN => return Ok(Flow::Return),
                // endchar ends the glyph, in CFF2 too, which does not define
                // it: what follows is not drawn. probe: cff-endchar,
                // cff2-subr-tail
                Op::ENDCHAR => {
                    self.endchar(s, accents)?;
                    return Ok(Flow::Endchar);
                }
                Op::VSINDEX if self.program.version.is_cff2() => self.vsindex(s)?,
                Op::BLEND if self.program.version.is_cff2() => self.blend(s)?,
                Op::HINTMASK | Op::CNTRMASK => {
                    // Operands left before the first mask are vstems; a mask
                    // is as many bytes as the stems declared before the first
                    // mask take. probe: cff-hints, cff-hint-counts, cff2-hints
                    if !s.masked {
                        s.stems += s.len / 2;
                        s.masked = true;
                    }
                    at += s.stems.div_ceil(8);
                    if at > code.len() {
                        return Err(Fault::Glyph);
                    }
                    s.len = 0;
                }
                _ => {
                    self.operator(s, op)?;
                    s.len = 0;
                }
            }
        }
        self.count(s)?;
        Ok(Flow::End)
    }

    /// Counts one operation against the work budget and [`OPERATIONS`].
    fn count(&mut self, s: &mut State) -> Step<()> {
        charge(self.work)?;
        s.operations += 1;
        if s.operations >= OPERATIONS {
            return Err(Fault::Glyph);
        }
        Ok(())
    }

    /// The subroutine a call's index names, popped off the stack: the index
    /// is truncated toward zero and biased; one outside the INDEX, or a call
    /// past the nesting limit, fails. probe: cff-subrs, cff-subr-depth
    fn call(&mut self, s: &mut State, subroutines: &Index<'a>, depth: u32) -> Step<&'a [u8]> {
        if s.len == 0 || depth >= NESTING {
            return Err(Fault::Glyph);
        }
        if depth >= self.depth {
            return Err(Fault::Limit(Error::Policy("charstring subroutine depth")));
        }
        s.len -= 1;
        let index =
            (s.stack[s.len].trunc() as i64).saturating_add(subroutines.index.subroutine_bias());
        u32::try_from(index)
            .ok()
            .and_then(|i| subroutines.get(i))
            .ok_or(Fault::Glyph)
    }

    /// `endchar`: with four operands, or five (a width first), the accented
    /// form, which draws the base glyph and then the accent offset by (adx,
    /// ady) into the same box; more fail. CFF2 has no accented form. probe:
    /// cff-endchar, cff2-tail
    fn endchar(&mut self, s: &mut State, accents: bool) -> Step<()> {
        if self.program.version.is_cff2() || s.len < 4 {
            return Ok(());
        }
        if s.len > 5 || !accents {
            return Err(Fault::Glyph);
        }
        let [adx, ady, base, accent] = [0, 1, 2, 3].map(|i| s.stack[s.len - 4 + i]);
        let base = self.component(base)?;
        let accent = self.component(accent)?;
        self.glyph(base, (0.0, 0.0), false)?;
        self.glyph(accent, (adx, ady), false)
    }

    /// The charstring of the glyph a standard encoding code names, through
    /// the charset; a code outside the encoding or a glyph the charset lacks
    /// fails.
    fn component(&mut self, code: f64) -> Step<&'a [u8]> {
        let code = usize::try_from(code.trunc() as i64).map_err(|_| Fault::Glyph)?;
        let sid = *CFF_STANDARD_ENCODING.get(code).ok_or(Fault::Glyph)?;
        let program = self.program;
        let Version::Cff {
            charset: Some(charset),
        } = &program.version
        else {
            return Err(Fault::Glyph);
        };
        let glyph = charset.glyph(sid, self.work)?.ok_or(Fault::Glyph)?;
        program.charstrings.get(glyph).ok_or(Fault::Glyph)
    }

    /// CFF2's `vsindex`: once, before any `blend`, with an index of at least
    /// zero, truncated. probe: cff2-blend, cff2-vsindex
    fn vsindex(&mut self, s: &mut State) -> Step<()> {
        if s.len == 0 || s.index_locked {
            return Err(Fault::Glyph);
        }
        let ivd = s.stack[s.len - 1].trunc();
        if ivd < 0.0 {
            return Err(Fault::Glyph);
        }
        s.regions = self.program.regions(ivd as i64);
        s.index_locked = true;
        s.len = 0;
        Ok(())
    }

    /// CFF2's `blend` at the default instance: of n defaults and their n × k
    /// deltas, the defaults stay. probe: cff2-blend
    fn blend(&mut self, s: &mut State) -> Step<()> {
        if s.len == 0 {
            return Err(Fault::Glyph);
        }
        let n = s.stack[s.len - 1].trunc();
        if n < 0.0 {
            return Err(Fault::Glyph);
        }
        let n = n as usize;
        let operands = n
            .checked_mul(s.regions + 1)
            .and_then(|v| v.checked_add(1))
            .filter(|&v| v <= s.len)
            .ok_or(Fault::Glyph)?;
        s.len = s.len - operands + n;
        s.index_locked = true;
        Ok(())
    }

    /// The other operators: stems, path construction and flex, and those
    /// that only clear the stack: every arithmetic, logic, storage, reserved
    /// or unknown one. Path operators use their operands as the counts allow
    /// and ignore what is left. probe: cff-operand-counts, cff-operators,
    /// cff2-operand-counts, cff2-operators
    fn operator(&mut self, s: &mut State, op: Op) -> Step<()> {
        let n = s.len;
        let State {
            stack,
            pen,
            stems,
            masked,
            ..
        } = s;
        let a = &stack[..n];
        match op {
            Op::HSTEM | Op::VSTEM | Op::HSTEMHM | Op::VSTEMHM => {
                if !*masked {
                    *stems += n / 2;
                }
            }
            Op::RMOVETO => {
                if n < 2 {
                    return Err(Fault::Glyph);
                }
                pen.x += a[n - 2];
                pen.y += a[n - 1];
            }
            Op::HMOVETO | Op::VMOVETO => {
                if n < 1 {
                    return Err(Fault::Glyph);
                }
                if op == Op::HMOVETO {
                    pen.x += a[n - 1];
                } else {
                    pen.y += a[n - 1];
                }
            }
            Op::RLINETO => {
                for i in (0..n / 2).map(|i| 2 * i) {
                    self.draw(pen, [a[i], a[i + 1]]);
                }
            }
            Op::HLINETO | Op::VLINETO => {
                for (i, &d) in a.iter().enumerate() {
                    if (i % 2 == 0) == (op == Op::HLINETO) {
                        self.draw(pen, [d, 0.0]);
                    } else {
                        self.draw(pen, [0.0, d]);
                    }
                }
            }
            Op::RRCURVETO => {
                for i in (0..n / 6).map(|i| 6 * i) {
                    self.draw(
                        pen,
                        [a[i], a[i + 1], a[i + 2], a[i + 3], a[i + 4], a[i + 5]],
                    );
                }
            }
            Op::HHCURVETO | Op::VVCURVETO => {
                // hhcurveto and vvcurveto: an odd count starts with the
                // first curve's other delta.
                let first = n % 2;
                let mut other = if first == 1 { a[0] } else { 0.0 };
                for i in (0..(n - first) / 4).map(|i| first + 4 * i) {
                    let d = if op == Op::HHCURVETO {
                        [a[i], other, a[i + 1], a[i + 2], a[i + 3], 0.0]
                    } else {
                        [other, a[i], a[i + 1], a[i + 2], 0.0, a[i + 3]]
                    };
                    self.draw(pen, d);
                    other = 0.0;
                }
            }
            Op::HVCURVETO | Op::VHCURVETO => {
                // hvcurveto and vhcurveto alternate; the last curve's final
                // delta is the operand after the last full curve, unless the
                // count is a multiple of four or two more than a multiple of
                // eight. probe: cff-operand-counts
                let curves = n / 4;
                let last = (!n.is_multiple_of(4) && n % 8 != 2).then(|| a[4 * curves]);
                for c in 0..curves {
                    let i = 4 * c;
                    let tail = if c + 1 == curves {
                        last.unwrap_or(0.0)
                    } else {
                        0.0
                    };
                    let horizontal = (c % 2 == 0) == (op == Op::HVCURVETO);
                    let d = if horizontal {
                        [a[i], 0.0, a[i + 1], a[i + 2], tail, a[i + 3]]
                    } else {
                        [0.0, a[i], a[i + 1], a[i + 2], a[i + 3], tail]
                    };
                    self.draw(pen, d);
                }
            }
            Op::RCURVELINE => {
                // rcurveline: curves while eight operands remain, then a line;
                // nothing with fewer than eight.
                if n >= 8 {
                    let mut i = 0;
                    while n - i >= 8 {
                        self.draw(
                            pen,
                            [a[i], a[i + 1], a[i + 2], a[i + 3], a[i + 4], a[i + 5]],
                        );
                        i += 6;
                    }
                    self.draw(pen, [a[i], a[i + 1]]);
                }
            }
            Op::RLINECURVE => {
                // rlinecurve: lines while eight operands remain, then a curve;
                // nothing with fewer than eight.
                if n >= 8 {
                    let mut i = 0;
                    while n - i >= 8 {
                        self.draw(pen, [a[i], a[i + 1]]);
                        i += 2;
                    }
                    self.draw(
                        pen,
                        [a[i], a[i + 1], a[i + 2], a[i + 3], a[i + 4], a[i + 5]],
                    );
                }
            }
            Op::HFLEX | Op::FLEX | Op::HFLEX1 | Op::FLEX1 => self.flex(pen, op, a)?,
            _ => {}
        }
        Ok(())
    }

    /// The flex operators, each with exactly the operands TN 5177 gives it;
    /// any other count fails. probe: cff-operand-counts
    fn flex(&mut self, pen: &mut Pen, op: Op, a: &[f64]) -> Step<()> {
        match (op, a.len()) {
            (Op::FLEX, 13) => {
                self.draw(pen, [a[0], a[1], a[2], a[3], a[4], a[5]]);
                self.draw(pen, [a[6], a[7], a[8], a[9], a[10], a[11]]);
            }
            (Op::HFLEX, 7) => {
                self.draw(pen, [a[0], 0.0, a[1], a[2], a[3], 0.0]);
                self.draw(pen, [a[4], 0.0, a[5], -a[2], a[6], 0.0]);
            }
            (Op::HFLEX1, 9) => {
                self.draw(pen, [a[0], a[1], a[2], a[3], a[4], 0.0]);
                let dy = -(a[1] + a[3] + a[7]);
                self.draw(pen, [a[5], 0.0, a[6], a[7], a[8], dy]);
            }
            (Op::FLEX1, 11) => {
                // The last point returns to the start's y or x, whichever
                // the larger of the summed deltas does not run along.
                let dx: f64 = a[..10].iter().step_by(2).sum();
                let dy: f64 = a[1..10].iter().step_by(2).sum();
                let (dx6, dy6) = if dx.abs() > dy.abs() {
                    (a[10], -dy)
                } else {
                    (-dx, a[10])
                };
                self.draw(pen, [a[0], a[1], a[2], a[3], a[4], a[5]]);
                self.draw(pen, [a[6], a[7], a[8], a[9], dx6, dy6]);
            }
            _ => return Err(Fault::Glyph),
        }
        Ok(())
    }
}
