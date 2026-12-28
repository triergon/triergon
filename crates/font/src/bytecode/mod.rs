//! The TrueType bytecode interpreter: a face's font program, control value
//! program and glyph programs, run as the reference's default load runs them
//! in backward compatibility mode.
//!
//! The font program runs once for a face, at the first size it loads hinted
//! at, and defines functions and instructions. At each size request the control
//! value program then scales and adjusts the control value table, fills the
//! storage area and the twilight zone and sets the graphics state glyphs start
//! from.
//! Each glyph program then runs on the glyph's scaled points and its four
//! phantom points. Behaviour the specifications leave open is reproduced as observed
//! by the probes under harness/fonts/probes, each rule naming its probe.

mod definitions;
mod exec;
mod hinter;
mod interpolation;
mod math;
mod opcode;
mod points;
mod vectors;
mod zone;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};

use crate::outline::Point;
use crate::work::may_clear;
use hinter::{Buffers, Definitions};
pub(crate) use hinter::{GlyphPoints, Hinter, Phantoms};
pub(crate) use opcode::{INSTCTRL, Push};
use triergon_core::{Budget, BudgetVec, Error, Result, WorkBudget};

const WORK_LIMIT: &str = "TrueType instructions";

/// The programs of a face: `fpgm` and `prep`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Programs<'a> {
    pub(crate) font: &'a [u8],
    pub(crate) control: &'a [u8],
}

/// The tables of a face the interpreter reads.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Tables<'a> {
    pub(crate) programs: Programs<'a>,
    pub(crate) cvt: &'a [u8],
    pub(crate) maxp: &'a [u8],
    pub(crate) gasp: &'a [u8],
}

/// A face's interpreter: the definitions its font program made at the first
/// hinted load, and the state of the size it last loaded hinted at, or why it
/// could not be made. A failure for want of memory the budget may later have
/// (`Backpressure`) is not kept.
#[derive(Debug)]
pub(crate) struct Bytecode {
    budget: Budget,
    setup: Mutex<Option<Setup>>,
    /// Whether the face has been requested at a size since the size's state
    /// was made.
    requested: AtomicBool,
}

/// What a face's interpreter keeps.
#[derive(Debug)]
enum Setup {
    /// The font program could not run within the face's limits, which fails
    /// every hinted load of the face.
    Unusable(Error),
    /// The interpreter at a size.
    Ready(Box<State>),
    /// A size whose control value program could not run within the face's
    /// limits; one that ran out of memory the budget may later have is made
    /// again.
    Failed {
        ppem: u16,
        scale: i64,
        error: Error,
        definitions: Box<Definitions>,
    },
}

impl Setup {
    fn is_for(&self, ppem: u16, scale: i64) -> bool {
        match self {
            Self::Unusable(_) => true,
            Self::Ready(state) => state.hinter.is_for(ppem, scale),
            Self::Failed {
                ppem: p,
                scale: s,
                error,
                ..
            } => (*p, *s) == (ppem, scale) && !may_clear(*error),
        }
    }

    /// The face's definitions and, from a size that was made, its storage.
    fn into_parts(self) -> (Option<Box<Definitions>>, Option<Storage>) {
        match self {
            Self::Unusable(_) => (None, None),
            Self::Failed { definitions, .. } => (Some(definitions), None),
            Self::Ready(state) => {
                let State {
                    hinter,
                    units,
                    ends,
                } = *state;
                let storage = Storage {
                    buffers: hinter.buffers,
                    units,
                    ends,
                };
                (Some(hinter.definitions), Some(storage))
            }
        }
    }
}

/// What a face's interpreter keeps between loads.
#[derive(Debug)]
pub(crate) struct State {
    pub(crate) hinter: Hinter,
    /// Scratch for one load: the font-unit positions of its points and one
    /// glyph's contour ends.
    pub(crate) units: BudgetVec<Point>,
    pub(crate) ends: BudgetVec<u32>,
}

/// The allocations of a [`State`], which the next size fills again.
struct Storage {
    buffers: Buffers,
    units: BudgetVec<Point>,
    ends: BudgetVec<u32>,
}

impl Storage {
    fn new(budget: &Budget) -> Self {
        Self {
            buffers: Buffers::new(budget),
            units: BudgetVec::new(budget),
            ends: BudgetVec::new(budget),
        }
    }
}

impl Bytecode {
    pub(crate) fn new(budget: Budget) -> Self {
        Self {
            budget,
            setup: Mutex::new(None),
            requested: AtomicBool::new(false),
        }
    }

    /// Records a request of the face at a size: the next hinted load makes
    /// its size's state afresh, even at the size the state is for (probe
    /// `sizes-same-size-request`).
    pub(crate) fn request(&self) {
        self.requested.store(true, Ordering::Relaxed);
    }

    /// Runs `load` with the interpreter at `ppem` and the 16.16 `scale` and the
    /// caller's `work`, unless the interpreter's setup for the size failed. The
    /// setup is made from `tables` (the face's) when the face is not at the
    /// size since the last request: the font program runs at the first size,
    /// the control value program at each size and request, in the storage the
    /// previous size leaves. It runs within its own `limit` units, so whichever
    /// load makes it, a size comes out the same and is kept; the units it used
    /// are then charged to `work`, which fails that load if it cannot pay them.
    pub(crate) fn with_size<'t, R>(
        &self,
        tables: impl FnOnce() -> Tables<'t>,
        (ppem, scale): (u16, i64),
        limit: u64,
        work: &mut WorkBudget,
        load: impl FnOnce(&mut State, &mut WorkBudget) -> Result<R>,
    ) -> Result<R> {
        let mut guard = self.setup.lock().unwrap_or_else(PoisonError::into_inner);
        let requested = self.requested.swap(false, Ordering::Relaxed);
        let mut spent = 0;
        let setup = match guard.take() {
            Some(setup @ Setup::Unusable(_)) => setup,
            Some(setup) if !requested && setup.is_for(ppem, scale) => setup,
            kept => {
                let mut budget = WorkBudget::new(limit);
                let setup = self.make(kept, tables(), (ppem, scale), &mut budget)?;
                spent = budget.spent();
                setup
            }
        };
        match guard.insert(setup) {
            Setup::Ready(state) => {
                work.charge(spent, WORK_LIMIT)?;
                load(state, work)
            }
            Setup::Unusable(error) | Setup::Failed { error, .. } => Err(*error),
        }
    }

    /// The interpreter at a size, from what the face `kept`. An error is one
    /// that memory freed later may clear, met before the face's definitions
    /// were made.
    fn make(
        &self,
        kept: Option<Setup>,
        tables: Tables<'_>,
        (ppem, scale): (u16, i64),
        work: &mut WorkBudget,
    ) -> Result<Setup> {
        let (definitions, storage) = kept.map_or((None, None), Setup::into_parts);
        let definitions = match definitions {
            Some(definitions) => definitions,
            None => match Definitions::new(tables, ppem, scale, &self.budget, work) {
                Ok(definitions) => Box::new(definitions),
                Err(error) if may_clear(error) => return Err(error),
                Err(error) => return Ok(Setup::Unusable(error)),
            },
        };
        let Storage {
            buffers,
            units,
            ends,
        } = storage.unwrap_or_else(|| Storage::new(&self.budget));
        Ok(
            match Hinter::new(tables, ppem, scale, definitions, buffers, work) {
                Ok(hinter) => Setup::Ready(Box::new(State {
                    hinter,
                    units,
                    ends,
                })),
                Err((error, definitions)) => Setup::Failed {
                    ppem,
                    scale,
                    error,
                    definitions,
                },
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{Buffers, Bytecode, Definitions, GlyphPoints, Hinter, Phantoms, Programs, Tables};
    use crate::outline::{Outline, Point, PointKind};
    use std::cell::Cell;
    use triergon_core::{Budget, Error, WorkBudget};

    /// A version 1.0 `maxp`: 4 twilight points, 8 storage locations, 8
    /// functions, 64 stack values.
    const MAXP: [u8; 32] = [
        0, 1, 0, 0, 0, 1, 0, 4, 0, 1, 0, 0, 0, 0, 0, 2, 0, 4, 0, 8, 0, 8, 0, 0, 0, 64, 0, 0, 0, 0,
        0, 0,
    ];

    /// `MAXP` with as many twilight points as a `maxp` can ask for.
    fn wide_twilight() -> [u8; 32] {
        let mut maxp = MAXP;
        maxp[16..18].copy_from_slice(&[0xFF, 0xFF]);
        maxp
    }

    /// The tables of a face with `maxp`, `fpgm` and `prep`, and one control
    /// value.
    fn tables<'a>(maxp: &'a [u8], fpgm: &'a [u8], prep: &'a [u8]) -> Tables<'a> {
        Tables {
            programs: Programs {
                font: fpgm,
                control: prep,
            },
            cvt: &[0, 100],
            maxp,
            gasp: &[],
        }
    }

    fn outline(budget: &Budget, points: impl IntoIterator<Item = Point>) -> Result<Outline, Error> {
        let mut outline = Outline::new(budget);
        outline.begin(usize::MAX);
        for point in points {
            outline.push_point(point, PointKind::On)?;
        }
        outline.end_contour()?;
        Ok(outline)
    }

    const NO_PHANTOMS: Phantoms = Phantoms {
        current: [Point::new(0, 0); 4],
        original: [Point::new(0, 0); 4],
        units: [Point::new(0, 0); 4],
    };

    /// Runs `program` at 16 pixels per em (font units halved) on a square
    /// glyph whose points are in font units, and returns its points.
    fn hint(fpgm: &[u8], prep: &[u8], program: &[u8], work: u64) -> Result<Vec<Point>, Error> {
        hint_in(tables(&MAXP, fpgm, prep), 1 << 16, program, work)
    }

    /// As [`hint`] for the face `tables`, its setup within `setup` units.
    fn hint_in(
        tables: Tables<'_>,
        setup: u64,
        program: &[u8],
        work: u64,
    ) -> Result<Vec<Point>, Error> {
        let budget = Budget::new(1 << 24)?;
        let programs = tables.programs;
        let mut setup = WorkBudget::new(setup);
        let definitions = Definitions::new(tables, 16, 0x8000, &budget, &mut setup)?;
        let mut hinter = Hinter::new(
            tables,
            16,
            0x8000,
            Box::new(definitions),
            Buffers::new(&budget),
            &mut setup,
        )
        .map_err(|(e, _)| e)?;
        let units = [(100, 3), (100, 703), (501, 703), (501, 3)].map(|(x, y)| Point::new(x, y));
        let mut outline = outline(&budget, units.map(|u| Point::new(u.x / 2, u.y / 2)))?;
        let points = GlyphPoints {
            outline: &mut outline,
            base: 0,
            ends: &[4],
            units: Some(&units),
            phantoms: NO_PHANTOMS,
        };
        hinter.hint(programs, program, points, &mut WorkBudget::new(work))?;
        Ok(outline.points().iter().map(|p| p.point).collect())
    }

    fn ys(points: &[Point]) -> Vec<i32> {
        points.iter().map(|p| p.y).collect()
    }

    #[test]
    fn programs_move_points_in_y_only() {
        // SVTCA[0]; PUSHB 1; MDAP[1]; SVTCA[1]; PUSHB 2; MDAP[1]
        let points = hint(&[], &[], &[0x00, 0xB0, 1, 0x2F, 0x01, 0xB0, 2, 0x2F], 100).unwrap();
        assert_eq!(ys(&points), [1, 320, 351, 1]);
        assert_eq!(points[2].x, 250);
    }

    #[test]
    fn functions_from_the_font_program_run_in_glyphs() {
        // fpgm: PUSHB 0; FDEF; SVTCA[0]; PUSHB 1; MDAP[1]; ENDF
        let fpgm = [0xB0, 0, 0x2C, 0x00, 0xB0, 1, 0x2F, 0x2D];
        // PUSHB 0; CALL; IUP[0]
        let points = hint(&fpgm, &[], &[0xB0, 0, 0x2B, 0x30], 100).unwrap();
        assert_eq!(ys(&points), [-30, 320, 320, -30]);
    }

    #[test]
    fn short_stacks_and_bad_points_do_not_stop_a_program() {
        // ADD on an empty stack; MDAP on point 9; then SVTCA[0]; PUSHB 1; MDAP[1]
        let points = hint(&[], &[], &[0x60, 0xB0, 9, 0x2F, 0x00, 0xB0, 1, 0x2F], 100).unwrap();
        assert_eq!(ys(&points), [1, 320, 351, 1]);
    }

    #[test]
    fn hostile_programs_end_within_the_work_budget() {
        // An endless loop: PUSHW 0; JMPR jumps back to the push.
        let looping = [0xB8, 0xFF, 0xFD, 0x1C];
        assert_eq!(
            hint(&[], &[], &looping, 1000),
            Err(Error::Policy("TrueType instructions"))
        );
        // A function calling itself without end runs out of call depth and
        // stops the program, keeping the points as they are.
        let fpgm = [0xB0, 0, 0x2C, 0xB0, 0, 0x2B, 0x2D];
        let points = hint(&fpgm, &[], &[0xB0, 0, 0x2B], 1000).unwrap();
        assert_eq!(ys(&points), [1, 351, 351, 1]);
    }

    #[test]
    fn instructions_are_charged_for_each_point_and_value_they_go_through() {
        // PUSHB 0; SHZ[0]; PUSHW -6; JMPR: shifts the 65,539 twilight points
        // over and over.
        let shifting = [0xB0, 0, 0x36, 0xB8, 0xFF, 0xFA, 0x1C];
        let maxp = wide_twilight();
        assert_eq!(
            hint_in(tables(&maxp, &[], &[]), 1 << 24, &shifting, 1 << 24),
            Err(Error::Policy("TrueType instructions"))
        );
        // The same in the control value program fails the setup.
        assert_eq!(
            hint_in(tables(&maxp, &[], &shifting), 1 << 24, &[], 1 << 24),
            Err(Error::Policy("TrueType instructions"))
        );
        // NPUSHB of 255 values costs 256 units.
        let mut npush = vec![0x40, 255];
        npush.extend([0; 255]);
        assert!(hint(&[], &[], &npush, 300).is_ok());
        assert_eq!(
            hint(&[], &[], &npush, 200),
            Err(Error::Policy("TrueType instructions"))
        );
        // A skipped IF body costs a unit a byte: PUSHB 0; IF; 250 x
        // (PUSHB 0); EIF.
        let mut skipped = vec![0xB0, 0, 0x58];
        skipped.extend([0xB0, 0].repeat(125));
        skipped.push(0x59);
        assert_eq!(
            hint(&[], &[], &skipped, 200),
            Err(Error::Policy("TrueType instructions"))
        );
    }

    #[test]
    fn calls_nest_32_deep() {
        // fpgm: function 0 calls itself while storage 0 counts down, then
        // rounds point 1: PUSHB 0; FDEF; PUSHB 0; RS; IF; PUSHB 0 0; RS;
        // PUSHB 1; SUB; WS; PUSHB 0; CALL; ELSE; SVTCA[0]; PUSHB 1; MDAP[1];
        // EIF; ENDF.
        let fpgm = [
            0xB0, 0, 0x2C, 0xB0, 0, 0x43, 0x58, 0xB1, 0, 0, 0x43, 0xB0, 1, 0x61, 0x42, 0xB0, 0,
            0x2B, 0x1B, 0x00, 0xB0, 1, 0x2F, 0x59, 0x2D,
        ];
        // PUSHB 0 n-1; WS; PUSHB 0; CALL: n calls in progress at the deepest.
        let calls = |n: u8| hint(&fpgm, &[], &[0xB1, 0, n - 1, 0x42, 0xB0, 0, 0x2B], 10_000);
        assert_eq!(ys(&calls(32).unwrap()), [1, 320, 351, 1]);
        assert_eq!(ys(&calls(33).unwrap()), [1, 351, 351, 1]);
    }

    #[test]
    fn delta_bases_keep_16_bits() {
        // 2^31 - 1 from words: PUSHW 32767 16384; MUL; PUSHW 16384; MUL;
        // PUSHW 32767; ADD; PUSHW 32767; ADD; PUSHB 1; ADD.
        let max = [
            0xB9, 0x7F, 0xFF, 0x40, 0x00, 0x63, 0xB8, 0x40, 0x00, 0x63, 0xB8, 0x7F, 0xFF, 0x60,
            0xB8, 0x7F, 0xFF, 0x60, 0xB0, 1, 0x60,
        ];
        // Then SDB; SVTCA[0]; PUSHB 1; MDAP[0]; PUSHB 0x6F 1 1; DELTAP1:
        // no ppem matches, and nothing overflows.
        let mut program = max.to_vec();
        program.extend([0x5E, 0x00, 0xB0, 1, 0x2E, 0xB2, 0x6F, 1, 1, 0x5D]);
        assert_eq!(
            ys(&hint(&[], &[], &program, 1000).unwrap()),
            [1, 351, 351, 1]
        );
        // 65536 + 10 acts as 10 (ppem 16 = 10 + 6): PUSHW 16384 256; MUL;
        // PUSHB 10; ADD; SDB; ...
        let mut program = vec![0xB9, 0x40, 0x00, 0x01, 0x00, 0x63, 0xB0, 10, 0x60];
        program.extend([0x5E, 0x00, 0xB0, 1, 0x2E, 0xB2, 0x6F, 1, 1, 0x5D]);
        assert_eq!(
            ys(&hint(&[], &[], &program, 1000).unwrap()),
            [1, 415, 351, 1]
        );
    }

    #[test]
    fn a_failed_setup_is_kept_for_its_size() {
        // prep: PUSHW -3; JMPR, without end.
        let looping = [0xB8, 0xFF, 0xFD, 0x1C];
        let bytecode = Bytecode::new(Budget::new(1 << 20).unwrap());
        let made = Cell::new(0);
        let at = |ppem| {
            bytecode.with_size(
                || {
                    made.set(made.get() + 1);
                    tables(&MAXP, &[], &looping)
                },
                (ppem, i64::from(ppem) << 11),
                1000,
                &mut WorkBudget::new(1000),
                |_, _| Ok(()),
            )
        };
        assert_eq!(at(16), Err(Error::Policy("TrueType instructions")));
        assert_eq!(at(16), Err(Error::Policy("TrueType instructions")));
        assert_eq!(made.get(), 1);
        assert_eq!(at(17), Err(Error::Policy("TrueType instructions")));
        assert_eq!(made.get(), 2);
    }

    #[test]
    fn a_request_remakes_the_size_it_is_at() {
        let bytecode = Bytecode::new(Budget::new(1 << 20).unwrap());
        let made = Cell::new(0);
        let at = |ppem| {
            bytecode.with_size(
                || {
                    made.set(made.get() + 1);
                    tables(&MAXP, &[], &[])
                },
                (ppem, i64::from(ppem) << 11),
                1000,
                &mut WorkBudget::new(1000),
                |_, _| Ok(()),
            )
        };
        at(16).unwrap();
        at(16).unwrap();
        assert_eq!(made.get(), 1);
        bytecode.request();
        at(16).unwrap();
        at(16).unwrap();
        assert_eq!(made.get(), 2);
    }

    #[test]
    fn the_caller_pays_for_the_setup_its_load_makes() {
        let bytecode = Bytecode::new(Budget::new(1 << 20).unwrap());
        let at = |work: &mut WorkBudget| {
            bytecode.with_size(
                || tables(&MAXP, &[], &[]),
                (16, 16 << 11),
                1000,
                work,
                |_, _| Ok(()),
            )
        };
        // Too little for the setup: the load fails, and the size is kept.
        assert_eq!(
            at(&mut WorkBudget::new(1)),
            Err(Error::Policy("TrueType instructions"))
        );
        let mut work = WorkBudget::new(1000);
        at(&mut work).unwrap();
        assert_eq!(work.spent(), 0);
        bytecode.request();
        at(&mut work).unwrap();
        assert!(work.spent() > 0);
    }

    #[test]
    fn an_error_in_the_control_value_program_fails_hinted_loads() {
        // prep: an undefined opcode.
        assert_eq!(
            hint(&[], &[0x28], &[], 100),
            Err(Error::Invalid("TrueType font or control value program"))
        );
    }

    #[test]
    fn the_control_value_program_can_turn_glyph_programs_off() {
        // prep: PUSHB 1 1; INSTCTRL
        let points = hint(&[], &[0xB1, 1, 1, 0x8E], &[0x00, 0xB0, 1, 0x2F], 100).unwrap();
        assert_eq!(ys(&points), [1, 351, 351, 1]);
    }

    /// Loads at `ppem` through `bytecode`, made from `tables`, and returns
    /// what `CALL 1` leaves on the stack of a glyph program, or the error.
    fn function_1_at(bytecode: &Bytecode, tables: Tables<'_>, ppem: u16) -> Result<i32, Error> {
        bytecode.with_size(
            || tables,
            (ppem, i64::from(ppem) << 11),
            10_000,
            &mut WorkBudget::new(10_000),
            |state, _| {
                let points = [Point::default(); 2];
                let mut outline = outline(&Budget::new(1 << 20)?, points)?;
                let glyph = GlyphPoints {
                    outline: &mut outline,
                    base: 0,
                    ends: &[2],
                    units: Some(&points),
                    phantoms: NO_PHANTOMS,
                };
                // SVTCA[0]; PUSHB 0 1; CALL; SCFS: function 1's value into
                // point 0's y.
                let program = [0x00, 0xB1, 0, 1, 0x2B, 0x48];
                state
                    .hinter
                    .hint(tables.programs, &program, glyph, &mut WorkBudget::new(1000))?;
                Ok(outline.points()[0].point.y)
            },
        )
    }

    #[test]
    fn the_font_program_runs_once_for_the_face() {
        // fpgm: MPPEM; PUSHB 12; LT; IF; PUSHB 1; FDEF; PUSHB 111; ENDF; ELSE;
        // PUSHB 1; FDEF; PUSHB 222; ENDF; EIF: function 1 by the first size.
        let fpgm = [
            0x4B, 0xB0, 12, 0x50, 0x58, 0xB0, 1, 0x2C, 0xB0, 111, 0x2D, 0x1B, 0xB0, 1, 0x2C, 0xB0,
            222, 0x2D, 0x59,
        ];
        let bytecode = Bytecode::new(Budget::new(1 << 20).unwrap());
        let face = tables(&MAXP, &fpgm, &[]);
        assert_eq!(function_1_at(&bytecode, face, 16), Ok(222));
        assert_eq!(function_1_at(&bytecode, face, 10), Ok(222));
        let bytecode = Bytecode::new(Budget::new(1 << 20).unwrap());
        assert_eq!(function_1_at(&bytecode, face, 10), Ok(111));
        assert_eq!(function_1_at(&bytecode, face, 16), Ok(111));
    }

    #[test]
    fn control_value_program_definitions_stay_with_the_face() {
        // prep: MPPEM; PUSHB 12; LT; IF; PUSHB 1; FDEF; PUSHB 111; ENDF; EIF:
        // function 1 only below 12 ppem.
        let prep = [
            0x4B, 0xB0, 12, 0x50, 0x58, 0xB0, 1, 0x2C, 0xB0, 111, 0x2D, 0x59,
        ];
        let bytecode = Bytecode::new(Budget::new(1 << 20).unwrap());
        let face = tables(&MAXP, &[], &prep);
        // An undefined function ends the program, leaving the point at 0.
        assert_eq!(function_1_at(&bytecode, face, 16), Ok(0));
        assert_eq!(function_1_at(&bytecode, face, 10), Ok(111));
        assert_eq!(function_1_at(&bytecode, face, 16), Ok(111));
    }

    #[test]
    fn a_failed_font_program_fails_every_size() {
        // fpgm: MPPEM; PUSHB 12; LT; IF; ELSE; an undefined opcode; EIF.
        let fpgm = [0x4B, 0xB0, 12, 0x50, 0x58, 0x1B, 0x28, 0x59];
        let face = tables(&MAXP, &fpgm, &[]);
        let failed = Err(Error::Invalid("TrueType font or control value program"));
        let bytecode = Bytecode::new(Budget::new(1 << 20).unwrap());
        assert_eq!(function_1_at(&bytecode, face, 16), failed);
        assert_eq!(function_1_at(&bytecode, face, 10), failed);
        let bytecode = Bytecode::new(Budget::new(1 << 20).unwrap());
        assert_eq!(function_1_at(&bytecode, face, 10), Ok(0));
        assert_eq!(function_1_at(&bytecode, face, 16), Ok(0));
    }
}
