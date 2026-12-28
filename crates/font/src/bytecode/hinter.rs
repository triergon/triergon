//! The interpreter's state: what a face's programs define, and what its
//! control value program leaves each size's glyph programs.

use super::definitions::{Functions, Instructions, Program};
use super::exec::{GraphicsState, InstructControl, Machine, Size};
use super::zone::{ON_CURVE, Zone};
use super::{Programs, Tables, WORK_LIMIT, math};
use crate::outline::{Outline, Point, PointKind};
use triergon_core::{Budget, BudgetVec, Error, Result, WorkBudget};

/// Whether GETINFO reports symmetric rendering at `ppem`. Observed: as the
/// `gasp` range for the size asks for symmetric smoothing (bit 3), and
/// without `gasp` above 20 pixels per em (`getinfo`, `getinfo-gasp`).
fn symmetric_rendering(gasp: &[u8], ppem: u16) -> bool {
    let field = |at: usize| {
        gasp.get(at..at + 2)
            .map(|b| u16::from_be_bytes([b[0], b[1]]))
    };
    let Some(count) = field(2) else {
        return ppem > 20;
    };
    (0..usize::from(count))
        .filter_map(|i| Some((field(4 + 4 * i)?, field(6 + 4 * i)?)))
        .find(|&(largest, _)| ppem <= largest)
        .is_some_and(|(_, behaviour)| behaviour & 8 != 0)
}

/// The limits the programs run within.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Profile {
    /// `maxp`'s twilight points, storage locations, instruction definitions
    /// and stack values.
    twilight_points: u16,
    storage: u16,
    instruction_defs: u16,
    stack: u16,
    /// How many distinct function numbers may be defined.
    functions: usize,
}

impl Profile {
    /// Observed: the stack holds 128 values more than `maxp` asks for
    /// (`limits-stack`).
    fn stack_limit(self) -> usize {
        usize::from(self.stack) + 128
    }

    /// Observed: the twilight zone holds four points more than `maxp` asks
    /// for (`limits-twilight`).
    fn twilight_len(self) -> usize {
        usize::from(self.twilight_points) + 4
    }

    /// The limits a `maxp` table sets. Observed: up to `maxp`'s count of
    /// function definitions or 64, whichever is more, and none at all with a
    /// `maxp` other than version 1.0, which leaves every other limit at zero
    /// (`limits-functions-64`, `limits-functions-65`,
    /// `limits-functions-maxp-0`, `limits-functions-maxp-1`,
    /// `limits-maxp-0.5`, `limits-maxp-0.5-functions-64`).
    fn read(maxp: &[u8]) -> Self {
        let field = |at: usize| {
            maxp.get(at..at + 2)
                .map_or(0, |b| u16::from_be_bytes([b[0], b[1]]))
        };
        if maxp.get(..4) != Some(&[0, 1, 0, 0]) {
            return Self::default();
        }
        Self {
            twilight_points: field(16),
            storage: field(18),
            instruction_defs: field(22),
            stack: field(24),
            functions: usize::from(field(20)).max(64),
        }
    }
}

/// What a face's programs define, which every size keeps: the functions and
/// instruction definitions of the font program, run once for the face at the
/// first size it loads hinted at, and of the control value program at each
/// size since (observed, `sizes-definitions`, `sizes-control-definitions`).
#[derive(Debug)]
pub(crate) struct Definitions {
    functions: Functions,
    instructions: Instructions,
    /// Whether the font program stopped on an error, which fails every hinted
    /// load of the face at every size (observed, `errors-font-program`,
    /// `sizes-font-program-error`).
    failed: bool,
}

impl Definitions {
    /// Runs the font program at `ppem` and the 16.16 `scale`. Observed: it
    /// reads control values and storage as zero, and what it writes there,
    /// in the twilight zone or to the graphics state is not what the control
    /// value program or a glyph program find (`sizes-storage`,
    /// `sizes-font-program-reads`, `sizes-graphics-state`).
    pub(super) fn new(
        tables: Tables<'_>,
        ppem: u16,
        scale: i64,
        budget: &Budget,
        work: &mut WorkBudget,
    ) -> Result<Self> {
        let profile = Profile::read(tables.maxp);
        // A unit of work for each value the run fills.
        let filled =
            usize::from(profile.storage) + usize::from(profile.twilight_points) + profile.functions;
        work.charge(filled as u64, WORK_LIMIT)?;
        let mut definitions = Self {
            functions: Functions::new(budget, profile.functions)?,
            instructions: Instructions::new(budget, profile.instruction_defs)?,
            failed: false,
        };
        let mut stack = BudgetVec::new(budget);
        stack.try_reserve_exact(profile.stack_limit())?;
        let mut storage = BudgetVec::try_filled(budget, 0, usize::from(profile.storage))?;
        let mut twilight = Zone::new(budget);
        twilight.reset(profile.twilight_len())?;
        let mut glyph = Zone::new(budget);
        let mut machine = Machine {
            code: [tables.programs.font, tables.programs.control, &[]],
            stack: &mut stack,
            stack_limit: profile.stack_limit(),
            cvt: &mut [],
            storage: storage.as_mut_slice(),
            functions: &mut definitions.functions,
            instructions: &mut definitions.instructions,
            twilight: &mut twilight,
            glyph: &mut glyph,
            state: GraphicsState::default(),
            size: Size {
                ppem,
                scale,
                symmetric: symmetric_rendering(tables.gasp, ppem),
            },
            work,
            program: Program::Font,
            instruct_control: InstructControl::default(),
            interpolated: [false; 2],
        };
        definitions.failed = !machine.run()?;
        Ok(definitions)
    }
}

/// A face's interpreter state at one size, after its control value program.
#[derive(Debug)]
pub(crate) struct Hinter {
    ppem: u16,
    scale: i64,
    /// Whether GETINFO reports symmetric rendering at the size.
    symmetric: bool,
    pub(super) definitions: Box<Definitions>,
    pub(super) buffers: Buffers,
    state: GraphicsState,
    instruct_control: InstructControl,
    stack_limit: usize,
    /// Whether the control value program stopped on an error, which fails
    /// every hinted load at the size (observed, `errors-control-program`,
    /// `sizes-control-program-error`).
    failed: bool,
}

/// The storage a size's interpreter state lives in. A face keeps it from one
/// size or request to the next, which fills it again instead of allocating it.
#[derive(Debug)]
pub(super) struct Buffers {
    /// Control values and storage left by the control program, copied for each glyph.
    cvt: BudgetVec<i32>,
    storage: BudgetVec<i32>,
    /// The twilight zone also retains what each glyph leaves in it (probe `twilight`).
    twilight: Zone,
    /// Scratch for one glyph.
    stack: BudgetVec<i32>,
    glyph_cvt: BudgetVec<i32>,
    glyph_storage: BudgetVec<i32>,
    glyph: Zone,
}

impl Buffers {
    pub(super) fn new(budget: &Budget) -> Self {
        Self {
            cvt: BudgetVec::new(budget),
            storage: BudgetVec::new(budget),
            twilight: Zone::new(budget),
            stack: BudgetVec::new(budget),
            glyph_cvt: BudgetVec::new(budget),
            glyph_storage: BudgetVec::new(budget),
            glyph: Zone::new(budget),
        }
    }

    /// Fills the buffers with what each size starts from before its control
    /// value program: the control values `cvt` (font units) scaled by the
    /// 16.16 `scale`, zeroed storage, a twilight zone at the origin and an
    /// empty stack (observed, `sizes-storage`, `sizes-twilight`).
    fn fill(
        &mut self,
        cvt: &[u8],
        profile: Profile,
        scale: i64,
        work: &mut WorkBudget,
    ) -> Result<()> {
        // A unit of work for each value filled.
        let filled =
            cvt.len() / 2 + usize::from(profile.storage) + usize::from(profile.twilight_points);
        work.charge(filled as u64, WORK_LIMIT)?;
        self.cvt.clear();
        self.cvt.try_reserve_exact(cvt.len() / 2)?;
        for unit in cvt.chunks_exact(2) {
            let unit = i32::from(i16::from_be_bytes([unit[0], unit[1]]));
            self.cvt
                .try_push(math::scale(unit, scale))
                .map_err(|e| e.error)?;
        }
        self.storage.clear();
        self.storage.try_resize(usize::from(profile.storage), 0)?;
        self.twilight.reset(profile.twilight_len())?;
        self.stack.clear();
        self.stack.try_reserve_exact(profile.stack_limit())?;
        Ok(())
    }
}

impl Hinter {
    /// Runs the control value program at `ppem` and the 16.16 `scale`, with
    /// the control values `cvt` (font units) scaled by it, after the
    /// face's `definitions`, which it may add to, in `buffers`. A limit the
    /// program runs into is returned with the definitions, which the face
    /// keeps.
    pub(super) fn new(
        tables: Tables<'_>,
        ppem: u16,
        scale: i64,
        definitions: Box<Definitions>,
        mut buffers: Buffers,
        work: &mut WorkBudget,
    ) -> std::result::Result<Self, (Error, Box<Definitions>)> {
        let profile = Profile::read(tables.maxp);
        if let Err(e) = buffers.fill(tables.cvt, profile, scale, work) {
            return Err((e, definitions));
        }
        let symmetric = symmetric_rendering(tables.gasp, ppem);
        let mut hinter = Self {
            ppem,
            scale,
            symmetric,
            definitions,
            buffers,
            state: GraphicsState::default(),
            instruct_control: InstructControl::default(),
            stack_limit: profile.stack_limit(),
            failed: false,
        };
        let mut machine = hinter.machine(tables.programs, None, work);
        let ran = machine.run();
        let (state, instruct_control) = (machine.state, machine.instruct_control);
        match ran {
            Ok(ran) => {
                hinter.failed = !ran;
                hinter.state = state;
                hinter.instruct_control = instruct_control;
                hinter.buffers.stack.clear();
                Ok(hinter)
            }
            Err(e) => Err((e, hinter.definitions)),
        }
    }

    /// The control program uses the size's tables directly. Glyph programs
    /// start from its graphics state and modify their own copies of the tables.
    fn machine<'a>(
        &'a mut self,
        programs: Programs<'a>,
        glyph: Option<&'a [u8]>,
        work: &'a mut WorkBudget,
    ) -> Machine<'a> {
        let buffers = &mut self.buffers;
        let (program, cvt, storage, state) = if glyph.is_some() {
            let state = if self.instruct_control.ignore_control_state {
                GraphicsState::default()
            } else {
                GraphicsState::for_glyph(&self.state)
            };
            (
                Program::Glyph,
                &mut buffers.glyph_cvt,
                &mut buffers.glyph_storage,
                state,
            )
        } else {
            (
                Program::Control,
                &mut buffers.cvt,
                &mut buffers.storage,
                GraphicsState::default(),
            )
        };
        Machine {
            code: [programs.font, programs.control, glyph.unwrap_or_default()],
            stack: &mut buffers.stack,
            stack_limit: self.stack_limit,
            cvt: cvt.as_mut_slice(),
            storage: storage.as_mut_slice(),
            functions: &mut self.definitions.functions,
            instructions: &mut self.definitions.instructions,
            twilight: &mut buffers.twilight,
            glyph: &mut buffers.glyph,
            state,
            size: Size {
                ppem: self.ppem,
                scale: self.scale,
                symmetric: self.symmetric,
            },
            work,
            program,
            instruct_control: self.instruct_control,
            interpolated: [false; 2],
        }
    }

    /// Whether the size's glyphs load: the face's font program or the size's
    /// control value program stopping on an error fails every hinted load at
    /// the size, of a glyph without points too (observed,
    /// `errors-font-program-empty`, `errors-control-program-empty`).
    pub(crate) fn usable(&self) -> Result<()> {
        if self.failed || self.definitions.failed {
            return Err(Error::Invalid("TrueType font or control value program"));
        }
        Ok(())
    }

    /// The 16.16 scale the hinter was made for.
    pub(crate) const fn scale(&self) -> i64 {
        self.scale
    }

    /// Whether glyph programs run: the control value program can turn them
    /// off (INSTCTRL selector 1).
    pub(crate) const fn grid_fitting(&self) -> bool {
        !self.instruct_control.inhibit_grid_fitting
    }

    /// Whether the hinter was made for this size.
    pub(crate) fn is_for(&self, ppem: u16, scale: i64) -> bool {
        self.ppem == ppem && self.scale == scale
    }

    /// Runs a glyph program on the points of `outline` from `base` on, whose
    /// contours end at `ends` (relative to `base`) and that started at
    /// `units` in font units, with the glyph's four phantom points
    /// `phantoms`, and moves the outline's points as the program leaves
    /// them.
    pub(crate) fn hint(
        &mut self,
        programs: Programs<'_>,
        instructions: &[u8],
        glyph: GlyphPoints<'_>,
        work: &mut WorkBudget,
    ) -> Result<()> {
        self.usable()?;
        // Without a program to run the points stay as they are.
        if !self.grid_fitting() || instructions.is_empty() {
            return Ok(());
        }
        let GlyphPoints {
            outline,
            base,
            ends,
            units,
            phantoms,
        } = glyph;
        // A unit of work for each point, control value and storage location
        // the glyph starts from.
        let points = &outline.points()[base..];
        let buffers = &mut self.buffers;
        let copied = points.len() + buffers.cvt.len() + buffers.storage.len();
        work.charge(copied as u64, WORK_LIMIT)?;
        let zone = &mut buffers.glyph;
        zone.clear();
        // A composite's points start where its components left them.
        zone.font_units = units.is_some();
        for (i, p) in points.iter().enumerate() {
            let u = units.map_or(p.point, |u| u[i]);
            zone.push(p.point, p.point, u, p.kind == PointKind::On)?;
        }
        for i in 0..4 {
            let original = phantoms.original[i];
            let u = if units.is_some() {
                phantoms.units[i]
            } else {
                original
            };
            zone.push(phantoms.current[i], original, u, true)?;
        }
        zone.ends.try_extend_from_slice(ends)?;
        buffers.glyph_cvt.clear();
        buffers
            .glyph_cvt
            .try_extend_from_slice(buffers.cvt.as_slice())?;
        buffers.glyph_storage.clear();
        buffers
            .glyph_storage
            .try_extend_from_slice(buffers.storage.as_slice())?;
        let result = self.machine(programs, Some(instructions), work).run();
        self.buffers.stack.clear();
        result?;
        // The phantom points move nothing: the advances stay unhinted.
        let zone = &self.buffers.glyph;
        let flags = zone.flags.as_slice();
        for (i, p) in outline.points_mut()[base..].iter_mut().enumerate() {
            p.point = zone.current.as_slice()[i];
            p.kind = if flags[i] & ON_CURVE != 0 {
                PointKind::On
            } else {
                PointKind::Quadratic
            };
        }
        Ok(())
    }
}

/// A glyph's points as [`Hinter::hint`] takes them.
pub(crate) struct GlyphPoints<'o> {
    pub(crate) outline: &'o mut Outline,
    pub(crate) base: usize,
    pub(crate) ends: &'o [u32],
    /// The points' font-unit positions; none for a composite glyph.
    pub(crate) units: Option<&'o [Point]>,
    pub(crate) phantoms: Phantoms,
}

/// A glyph's four phantom points as its program starts from them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Phantoms {
    /// Their current positions, partly on the pixel grid.
    pub(crate) current: [Point; 4],
    /// Their original positions: scaled, off the grid (observed,
    /// `phantom-originals`).
    pub(crate) original: [Point; 4],
    /// Their positions in font units.
    pub(crate) units: [Point; 4],
}
