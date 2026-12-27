//! The stack machine: control flow, the graphics state and the instructions on
//! values, as the TrueType instruction set describes them (OpenType, "The
//! TrueType Instruction Set"; Apple's TrueType Reference Manual, chapter 5)
//! and as the reference runs them in backward compatibility mode (observed
//! rules, each naming its probe under harness/fonts/probes). The instructions
//! on vectors and points are in their own modules.

use super::WORK_LIMIT;
use super::definitions::{Code, Functions, Instructions, Program};
use super::math::{self, Round, Vector};
#[allow(clippy::wildcard_imports, reason = "the dispatch names every opcode")]
use super::opcode::*;
use super::points::DeltaTarget;
use super::zone::{Zone, ZoneId};
use crate::fixed_list::FixedList;
use triergon_core::{BudgetVec, Error, Result, WorkBudget};

/// The deepest nesting of function calls. Observed: 32 calls may be in
/// progress, and a 33rd ends the program (`call-depth`).
const MAX_CALL_DEPTH: usize = 32;

/// The graphics state (OpenType, "Graphics State Summary").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct GraphicsState {
    pub(super) projection: Vector,
    pub(super) freedom: Vector,
    /// The dual projection vector, set by SDPVTL until the projection vector
    /// is next set.
    pub(super) dual: Option<Vector>,
    pub(super) rp: [usize; 3],
    /// The zones zp0, zp1 and zp2 point to, by [`ZonePointer`](super::zone::ZonePointer).
    pub(super) zp: [ZoneId; 3],
    pub(super) loop_count: i32,
    pub(super) round: Round,
    pub(super) minimum_distance: i32,
    pub(super) cut_in: i32,
    pub(super) single_width: i32,
    pub(super) single_width_cut_in: i32,
    pub(super) delta_base: i32,
    pub(super) delta_shift: i32,
    pub(super) auto_flip: bool,
}

impl Default for GraphicsState {
    fn default() -> Self {
        Self {
            projection: Vector::X,
            freedom: Vector::X,
            dual: None,
            rp: [0; 3],
            zp: [ZoneId::Glyph; 3],
            loop_count: 1,
            round: Round::Grid,
            minimum_distance: 64,
            cut_in: 68,
            single_width: 0,
            single_width_cut_in: 0,
            delta_base: 9,
            delta_shift: 3,
            auto_flip: true,
        }
    }
}

impl GraphicsState {
    /// The state a glyph program starts in after the control value program
    /// left `prep`: observed, glyphs inherit the control program's minimum
    /// distance, cut-ins, single width, delta base and shift and auto flip,
    /// and start from the defaults for the rest (`prep-state-*`).
    pub(super) fn for_glyph(prep: &Self) -> Self {
        Self {
            minimum_distance: prep.minimum_distance,
            cut_in: prep.cut_in,
            single_width: prep.single_width,
            single_width_cut_in: prep.single_width_cut_in,
            delta_base: prep.delta_base,
            delta_shift: prep.delta_shift,
            auto_flip: prep.auto_flip,
            ..Self::default()
        }
    }
}

/// The size the programs run at.
#[derive(Clone, Copy, Debug)]
pub(super) struct Size {
    pub(super) ppem: u16,
    /// 16.16, font units to 26.6.
    pub(super) scale: i64,
    /// Whether GETINFO reports symmetric rendering.
    pub(super) symmetric: bool,
}

/// Why a program stopped early: an error in the program, which ends it with
/// what it did so far, or a limit of the caller's, which fails the load.
#[derive(Debug)]
pub(super) enum Stop {
    Program,
    Limit(Error),
}

impl From<Error> for Stop {
    fn from(e: Error) -> Self {
        Self::Limit(e)
    }
}

pub(super) type Run<T = ()> = std::result::Result<T, Stop>;

/// A call in progress: where to return, and how many more times to run the
/// body of a LOOPCALL.
#[derive(Clone, Copy, Debug)]
struct Frame {
    program: Program,
    ip: usize,
    end: usize,
    restart: u32,
    remaining: i32,
}

/// The destination and input unit of a value-writing instruction.
enum ValueWrite {
    Storage,
    ControlPixels,
    ControlFontUnits,
}

/// What the control value program sets with INSTCTRL.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct InstructControl {
    /// Selector 1: glyph programs do not run.
    pub(super) inhibit_grid_fitting: bool,
    /// Selector 2: glyphs start from the default graphics state.
    pub(super) ignore_control_state: bool,
}

/// Everything a program runs against.
pub(super) struct Machine<'a> {
    pub(super) code: [&'a [u8]; 3],
    pub(super) stack: &'a mut BudgetVec<i32>,
    pub(super) stack_limit: usize,
    pub(super) cvt: &'a mut [i32],
    pub(super) storage: &'a mut [i32],
    pub(super) functions: &'a mut Functions,
    pub(super) instructions: &'a mut Instructions,
    pub(super) twilight: &'a mut Zone,
    pub(super) glyph: &'a mut Zone,
    pub(super) state: GraphicsState,
    pub(super) size: Size,
    pub(super) work: &'a mut WorkBudget,
    /// The program running at the top level.
    pub(super) program: Program,
    /// What INSTCTRL set in the control value program.
    pub(super) instruct_control: InstructControl,
    /// Whether IUP has run in x and in y: once both have, glyph points no
    /// longer move (observed, `backward-compatibility`).
    pub(super) interpolated: [bool; 2],
}

impl Machine<'_> {
    /// Runs the top-level program, returning whether it ran to its end:
    /// an error in it ends it early, keeping what it did (observed,
    /// `errors`).
    pub(super) fn run(&mut self) -> Result<bool> {
        let program = self.program;
        let end = self.code[program as usize].len();
        match self.execute(program, 0, end) {
            Ok(()) => Ok(true),
            Err(Stop::Program) => Ok(false),
            Err(Stop::Limit(e)) => Err(e),
        }
    }

    fn execute(&mut self, program: Program, mut ip: usize, mut end: usize) -> Run {
        let mut program = program;
        let mut calls = FixedList::<_, MAX_CALL_DEPTH>::new(Frame {
            program: Program::Font,
            ip: 0,
            end: 0,
            restart: 0,
            remaining: 0,
        });
        loop {
            if ip >= end {
                if calls.is_empty() {
                    return Ok(());
                }
                // A function without ENDF ends with its program.
                return Err(Stop::Program);
            }
            self.charge(1)?;
            let code = self.code[program as usize];
            let op = code[ip];
            let mut next = ip + 1;
            // Observed: an instruction short of arguments takes what the
            // stack holds and runs with zeros (`stack-underflow`).
            let needed = arity(op);
            if self.stack.len() < needed {
                self.stack.clear();
                for _ in 0..needed {
                    self.push_value(0)?;
                }
            }
            let mut call = None;
            match op {
                NPUSHB | NPUSHW | PUSHB..=PUSHW_LAST => next = self.push(code, ip)?,
                ELSE => next = self.skip(code, next, end, Skip::Eif)?,
                JMPR | JROT | JROF => {
                    if let Some(offset) = self.jump(op) {
                        let target = usize::try_from(ip as i64 + i64::from(offset)).ok();
                        next = target.filter(|&at| at <= end).ok_or(Stop::Program)?;
                    }
                }
                IF => {
                    if self.pop() == 0 {
                        next = self.skip(code, next, end, Skip::ElseOrEif)?;
                    }
                }
                EIF => {}
                FDEF | IDEF => next = self.define(op, program, code, next, end)?,
                ENDF => {
                    let Some(frame) = calls.as_mut_slice().last_mut() else {
                        return Err(Stop::Program);
                    };
                    if frame.remaining > 1 {
                        frame.remaining -= 1;
                        next = frame.restart as usize;
                    } else {
                        let frame = *frame;
                        calls.pop();
                        program = frame.program;
                        next = frame.ip;
                        end = frame.end;
                    }
                }
                LOOPCALL | CALL => {
                    let f = self.pop();
                    let count = if op == LOOPCALL { self.pop() } else { 1 };
                    let body = self.functions.get(f).ok_or(Stop::Program)?;
                    call = Some((body, count));
                }
                _ => {
                    if let Some(body) = self.defined_instruction(op) {
                        call = Some((body, 1));
                    } else {
                        self.instruction(op)?;
                    }
                }
            }
            if let Some((body, count)) = call.filter(|&(_, count)| count > 0) {
                if !calls.try_push(Frame {
                    program,
                    ip: next,
                    end,
                    restart: body.start,
                    remaining: count,
                }) {
                    return Err(Stop::Program);
                }
                program = body.program;
                next = body.start as usize;
                end = body.end as usize;
            }
            ip = next;
        }
    }

    /// The offset a jump at `op` takes, if it is taken.
    fn jump(&mut self, op: u8) -> Option<i32> {
        if op == JMPR {
            return Some(self.pop());
        }
        let condition = self.pop() != 0;
        let offset = self.pop();
        (condition == (op == JROT)).then_some(offset)
    }

    /// Charges `units` against the work budget: one for each instruction,
    /// and one for each value, point, flag or byte of code an instruction
    /// goes through.
    pub(super) fn charge(&mut self, units: usize) -> Run {
        self.work
            .charge(units as u64, WORK_LIMIT)
            .map_err(Stop::Limit)
    }

    /// The position after the end of the skipped run at `ip` that `target`
    /// names, charging a unit per byte skipped; an error if the code ends
    /// first.
    fn skip(&mut self, code: &[u8], ip: usize, end: usize, target: Skip) -> Run<usize> {
        let next = skip(code, ip, end, target);
        self.charge(next.unwrap_or(end).saturating_sub(ip))?;
        next.ok_or(Stop::Program)
    }

    /// The instruction definition for `op`, where the instruction set leaves
    /// it undefined.
    fn defined_instruction(&self, op: u8) -> Option<Code> {
        if !is_undefined(op) {
            return None;
        }
        self.instructions.get(op)
    }

    /// FDEF or IDEF at `ip`: records the body up to its ENDF and returns the
    /// position after it.
    fn define(
        &mut self,
        op: u8,
        program: Program,
        code: &[u8],
        ip: usize,
        end: usize,
    ) -> Run<usize> {
        if program == Program::Glyph || self.program == Program::Glyph {
            return Err(Stop::Program);
        }
        let id = self.pop();
        let close = self.skip(code, ip, end, Skip::Endf)?;
        let body = Code {
            program,
            start: ip as u32,
            end: close as u32,
        };
        if op == FDEF {
            let moved = self.functions.define(id, body)?.ok_or(Stop::Program)?;
            self.charge(moved)?;
        } else if !self.instructions.define(id, body) {
            return Err(Stop::Program);
        }
        Ok(close)
    }

    fn push(&mut self, code: &[u8], ip: usize) -> Run<usize> {
        let push = Push::read(code, ip, code[ip]).ok_or(Stop::Program)?;
        self.charge(push.count)?;
        for v in push.values(code).ok_or(Stop::Program)? {
            self.push_value(v)?;
        }
        Ok(push.end())
    }

    pub(super) fn push_value(&mut self, v: i32) -> Run {
        if self.stack.len() >= self.stack_limit {
            return Err(Stop::Program);
        }
        self.stack.try_push(v).map_err(|e| Stop::Limit(e.error))
    }

    fn push_all<const N: usize>(&mut self, values: [i32; N]) -> Run {
        values.into_iter().try_for_each(|v| self.push_value(v))
    }

    pub(super) fn pop(&mut self) -> i32 {
        self.stack.pop().unwrap_or(0)
    }

    /// The zone the stack's value names. Observed: another value than 0 or 1
    /// is ignored (`stack-underflow`).
    pub(super) fn pop_zone(&mut self) -> Option<ZoneId> {
        match self.pop() {
            0 => Some(ZoneId::Twilight),
            1 => Some(ZoneId::Glyph),
            _ => None,
        }
    }

    fn instruction(&mut self, op: u8) -> Run {
        match op {
            SVTCA_Y..=SFVTPV | SDPVTL | SDPVTL_LAST => return self.vector_instruction(op),
            ISECT => self.intersect(),
            SRP0..=SRP2 => self.state.rp[usize::from(op - SRP0)] = self.pop().max(0) as usize,
            SZP0..=SZPS => {
                if let Some(zone) = self.pop_zone() {
                    match op {
                        SZPS => self.state.zp = [zone; 3],
                        _ => self.state.zp[usize::from(op - SZP0)] = zone,
                    }
                }
            }
            // Observed: a negative loop count ends the program
            // (`stack-underflow`).
            SLOOP => match self.pop() {
                n if n < 0 => return Err(Stop::Program),
                n => self.state.loop_count = n,
            },
            RTG => self.state.round = Round::Grid,
            RTHG => self.state.round = Round::HalfGrid,
            SMD => self.state.minimum_distance = self.pop(),
            SCVTCI => self.state.cut_in = self.pop(),
            SSWCI => self.state.single_width_cut_in = self.pop(),
            SSW => {
                let units = self.pop();
                self.state.single_width = math::scale(units, self.size.scale);
            }
            DUP => {
                let v = self.pop();
                self.push_all([v, v])?;
            }
            POP | DEBUG | SANGW | AA | SCANCTRL | SCANTYPE => {
                self.pop();
            }
            CLEAR => self.stack.clear(),
            SWAP => {
                let [b, a] = [self.pop(), self.pop()];
                self.push_all([b, a])?;
            }
            DEPTH => self.push_value(self.stack.len() as i32)?,
            CINDEX | MINDEX => self.index_stack(op == MINDEX)?,
            ROLL => {
                let [a, b, c] = [self.pop(), self.pop(), self.pop()];
                self.push_all([b, a, c])?;
            }
            ALIGNPTS => self.align_points(),
            UTP => self.untouch(),
            MDAP | MDAP_ROUND => self.move_direct_absolute(op == MDAP_ROUND),
            IUP_Y | IUP_X => self.interpolate_untouched(op == IUP_X)?,
            SHP | SHP_LAST => self.shift_points(op)?,
            SHC | SHC_LAST => self.shift_contour(op)?,
            SHZ | SHZ_LAST => self.shift_zone(op)?,
            SHPIX => self.shift_by_pixels()?,
            IP => self.interpolate()?,
            MSIRP | MSIRP_SET_RP0 => self.move_stack_indirect_relative(op == MSIRP_SET_RP0),
            ALIGNRP => self.align_to_reference()?,
            RTDG => self.state.round = Round::DoubleGrid,
            MIAP | MIAP_ROUND => self.move_indirect_absolute(op == MIAP_ROUND),
            WS => self.write_value(ValueWrite::Storage),
            RS => {
                let v = value_at(self.pop(), self.storage);
                self.push_value(v)?;
            }
            WCVTP => self.write_value(ValueWrite::ControlPixels),
            RCVT => {
                let v = value_at(self.pop(), self.cvt);
                self.push_value(v)?;
            }
            GC | GC_ORIGINAL => self.get_coordinate(op == GC_ORIGINAL)?,
            SCFS => self.set_coordinate(),
            MD | MD_ORIGINAL => self.measure_distance(op == MD_ORIGINAL)?,
            MPPEM => self.push_value(i32::from(self.size.ppem))?,
            MPS => self.push_value(i32::from(self.size.ppem) << 6)?,
            FLIPON => self.state.auto_flip = true,
            FLIPOFF => self.state.auto_flip = false,
            LT..=NEQ | AND | OR | ADD..=MUL | MAX | MIN => self.arithmetic(op)?,
            ODD | EVEN | NOT | ABS..=CEILING | ROUND..=ROUND_LAST => self.unary(op)?,
            DELTAP1 => self.delta_pairs(DeltaTarget::Point, 0)?,
            DELTAP2 => self.delta_pairs(DeltaTarget::Point, 16)?,
            DELTAP3 => self.delta_pairs(DeltaTarget::Point, 32)?,
            DELTAC1 => self.delta_pairs(DeltaTarget::ControlValue, 0)?,
            DELTAC2 => self.delta_pairs(DeltaTarget::ControlValue, 16)?,
            DELTAC3 => self.delta_pairs(DeltaTarget::ControlValue, 32)?,
            // Observed: the delta base keeps the low 16 bits of SDB's value,
            // and an SDS outside 0 to 6 is an error (`delta-base-extremes`,
            // `delta-base-wide`, `delta-shift`).
            SDB => self.state.delta_base = i32::from(self.pop() as u16),
            SDS => match self.pop() {
                shift @ 0..=6 => self.state.delta_shift = shift,
                _ => return Err(Stop::Program),
            },
            NROUND..=NROUND_LAST => {}
            WCVTF => self.write_value(ValueWrite::ControlFontUnits),
            SROUND | S45ROUND => self.state.round = Round::custom(self.pop(), op == S45ROUND),
            ROFF => self.state.round = Round::Off,
            RUTG => self.state.round = Round::UpToGrid,
            RDTG => self.state.round = Round::DownToGrid,
            FLIPPT => self.flip_points()?,
            FLIPRGON | FLIPRGOFF => self.set_point_flags(op)?,
            GETINFO => {
                let selector = self.pop();
                self.push_value(get_info(selector, self.size.symmetric))?;
            }
            INSTCTRL => self.set_instruct_control(),
            MDRP..=MDRP_LAST => self.move_direct_relative(op),
            MIRP..=MIRP_LAST => self.move_indirect_relative(op),
            _ => return Err(Stop::Program),
        }
        Ok(())
    }

    /// INSTCTRL, which only the control value program can use.
    fn set_instruct_control(&mut self) {
        let selector = self.pop();
        let value = self.pop();
        if self.program == Program::Control {
            match selector {
                1 => self.instruct_control.inhibit_grid_fitting = value & 1 != 0,
                2 => self.instruct_control.ignore_control_state = value & 2 != 0,
                _ => {}
            }
        }
    }

    fn arithmetic(&mut self, op: u8) -> Run {
        let b = self.pop();
        let a = self.pop();
        let v = match op {
            LT => i32::from(a < b),
            LTEQ => i32::from(a <= b),
            GT => i32::from(a > b),
            GTEQ => i32::from(a >= b),
            EQ => i32::from(a == b),
            NEQ => i32::from(a != b),
            AND => i32::from(a != 0 && b != 0),
            OR => i32::from(a != 0 || b != 0),
            ADD => a.wrapping_add(b),
            SUB => a.wrapping_sub(b),
            DIV => math::div(a, b).ok_or(Stop::Program)?,
            MUL => math::mul(a, b),
            MAX => a.max(b),
            _ => a.min(b),
        };
        self.push_value(v)
    }

    fn unary(&mut self, op: u8) -> Run {
        let v = self.pop();
        let round = self.state.round;
        self.push_value(match op {
            ODD | EVEN => {
                let odd = (round.apply(v) >> 6) & 1 == 1;
                i32::from(odd == (op == ODD))
            }
            NOT => i32::from(v == 0),
            ABS => v.wrapping_abs(),
            NEG => v.wrapping_neg(),
            FLOOR => v & !63,
            CEILING => v.wrapping_add(63) & !63,
            _ => round.apply(v),
        })
    }

    fn index_stack(&mut self, move_to_top: bool) -> Run {
        // An index outside the stack has CINDEX push zero and MINDEX do
        // nothing (stack-underflow).
        let depth = self.pop();
        let len = self.stack.len();
        let index = usize::try_from(depth)
            .ok()
            .filter(|&depth| depth >= 1 && depth <= len)
            .map(|depth| len - depth);
        if move_to_top {
            if let Some(index) = index {
                self.charge(len - index)?;
                self.stack.as_mut_slice()[index..].rotate_left(1);
            }
            return Ok(());
        }
        let value = index.map_or(0, |index| self.stack.as_slice()[index]);
        self.push_value(value)
    }

    fn write_value(&mut self, target: ValueWrite) {
        let value = self.pop();
        let index = self.pop();
        let (values, value) = match target {
            ValueWrite::Storage => (&mut *self.storage, value),
            ValueWrite::ControlPixels => (&mut *self.cvt, value),
            ValueWrite::ControlFontUnits => (&mut *self.cvt, math::scale(value, self.size.scale)),
        };
        if let Some(slot) = usize::try_from(index).ok().and_then(|i| values.get_mut(i)) {
            *slot = value;
        }
    }

    /// The loop variable, reset to one for the next instruction, if the
    /// stack holds that many values and `extra` more; observed, a looped
    /// instruction short of them is skipped (`stack-underflow`).
    pub(super) fn looped(&mut self, extra: usize) -> Run<Option<usize>> {
        let count = std::mem::replace(&mut self.state.loop_count, 1).max(0) as usize;
        if self.stack.len() < count + extra {
            return Ok(None);
        }
        self.charge(count)?;
        Ok(Some(count))
    }
}

/// The value at `index`, or zero outside `values`.
pub(super) fn value_at(index: i32, values: &[i32]) -> i32 {
    usize::try_from(index)
        .ok()
        .and_then(|i| values.get(i).copied())
        .unwrap_or(0)
}

/// GETINFO's result for `selector`. Observed: the reference reports
/// version 40 and a ClearType rasterizer with sub-pixel positioning and gray
/// rendering, symmetric rendering where `symmetric`, and nothing else
/// (`getinfo`).
fn get_info(selector: i32, symmetric: bool) -> i32 {
    let symmetric = if symmetric { 0x4_0000 } else { 0 };
    [
        (0x1, 40),
        (0x40, 0x2000),
        (0x400, 0x2_0000),
        (0x800, symmetric),
        (0x1000, 0x8_0000),
    ]
    .into_iter()
    .filter(|&(bit, _)| selector & bit != 0)
    .fold(0, |result, (_, value)| result | value)
}
