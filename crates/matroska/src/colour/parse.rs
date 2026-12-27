//! Bounded Colour/MasteringMetadata fields over the original TrackEntry owner.
use crate::ebml::{ChildCursor, ChildStep, Occurrences};
use crate::step::check;
use crate::{
    Error, Result,
    colour::{Colour, MasteringMetadata},
    ebml,
    step::ParseStep,
    storage::SharedBytes,
};
use std::{ops::Range, sync::atomic::AtomicBool};
use triergon_core::WorkBudget;

/// The other children take one bit each, in ID order from MatrixCoefficients.
const MASTERING_SEEN: u16 = 1 << (MAX_FALL - MATRIX_COEFFICIENTS + 1);

pub(crate) use crate::ids::{
    BITS_PER_CHANNEL, CB_SUBSAMPLING_HORZ, CB_SUBSAMPLING_VERT, CHROMA_SITING_HORZ,
    CHROMA_SITING_VERT, CHROMA_SUBSAMPLING_HORZ, CHROMA_SUBSAMPLING_VERT, MATRIX_COEFFICIENTS,
    MAX_CLL, MAX_FALL, PRIMARIES, RANGE, TRANSFER_CHARACTERISTICS,
};
use crate::ids::{
    LUMINANCE_MAX, LUMINANCE_MIN, MASTERING_METADATA, PRIMARY_R_CHROMATICITY_X,
    WHITE_POINT_CHROMATICITY_Y,
};

#[derive(Debug)]
pub(crate) struct ColourJob {
    source: SharedBytes,
    cursor: ChildCursor,
    mastering: Option<(ChildCursor, MasteringMetadata)>,
    out: Colour,
    seen: Occurrences,
    master_seen: Occurrences,
    done: bool,
    failed: bool,
}
impl ColourJob {
    pub(crate) fn new(source: SharedBytes, range: Range<usize>) -> Self {
        Self {
            source,
            cursor: ChildCursor::new(range),
            mastering: None,
            out: Colour::default(),
            seen: Occurrences::default(),
            master_seen: Occurrences::default(),
            done: false,
            failed: false,
        }
    }
    pub(crate) fn step(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<ParseStep<Colour>> {
        if self.failed {
            return Err(Error::Closed);
        }
        let result = self.advance(work, cancel);
        if result.is_err() {
            self.failed = true;
        }
        result
    }
    fn advance(&mut self, work: &mut WorkBudget, cancel: &AtomicBool) -> Result<ParseStep<Colour>> {
        loop {
            check(cancel)?;
            if self.done {
                return Ok(ParseStep::Event(self.out));
            }
            if let Some((mastering, out)) = &mut self.mastering {
                match mastering.step(&self.source, work, cancel)? {
                    ChildStep::Yield => return Ok(ParseStep::Yield),
                    ChildStep::End => {
                        self.out.mastering = Some(*out);
                        self.mastering = None;
                        continue;
                    }
                    ChildStep::Child(child) => {
                        if !(PRIMARY_R_CHROMATICITY_X..=LUMINANCE_MIN).contains(&child.id) {
                            continue;
                        }
                        let index = (child.id - PRIMARY_R_CHROMATICITY_X) as usize;
                        if !self.master_seen.first(1 << index) {
                            continue;
                        }
                        let bytes = &self.source[child.payload];
                        let value = ebml::float(bytes, 0., "HDR float width")?;
                        match child.id {
                            PRIMARY_R_CHROMATICITY_X..=WHITE_POINT_CHROMATICITY_Y => {
                                out.chromaticity[index] = Some(value);
                            }
                            LUMINANCE_MAX => out.luminance_max = Some(value),
                            _ => out.luminance_min = Some(value),
                        }
                    }
                }
                continue;
            }
            match self.cursor.step(&self.source, work, cancel)? {
                ChildStep::Yield => return Ok(ParseStep::Yield),
                ChildStep::End => self.done = true,
                ChildStep::Child(child) => {
                    if child.id == MASTERING_METADATA {
                        if !self.seen.first(MASTERING_SEEN) {
                            continue;
                        }
                        self.mastering = Some((
                            ChildCursor::new(child.payload),
                            MasteringMetadata::default(),
                        ));
                        continue;
                    }
                    if !(MATRIX_COEFFICIENTS..=MAX_FALL).contains(&child.id) {
                        continue;
                    }
                    if !self
                        .seen
                        .first(1 << (child.id - MATRIX_COEFFICIENTS) as u16)
                    {
                        continue;
                    }
                    let bytes = &self.source[child.payload];
                    let v = if bytes.is_empty()
                        && matches!(
                            child.id,
                            MATRIX_COEFFICIENTS | TRANSFER_CHARACTERISTICS | PRIMARIES
                        ) {
                        2
                    } else {
                        ebml::uint(bytes)?
                    };
                    match child.id {
                        MATRIX_COEFFICIENTS => self.out.matrix_coefficients = v,
                        BITS_PER_CHANNEL => self.out.bits_per_channel = v,
                        CHROMA_SUBSAMPLING_HORZ..=CHROMA_SUBSAMPLING_VERT => {
                            self.out.chroma_subsampling
                                [(child.id - CHROMA_SUBSAMPLING_HORZ) as usize] = Some(v);
                        }
                        CB_SUBSAMPLING_HORZ..=CB_SUBSAMPLING_VERT => {
                            self.out.cb_subsampling[(child.id - CB_SUBSAMPLING_HORZ) as usize] =
                                Some(v);
                        }
                        CHROMA_SITING_HORZ..=CHROMA_SITING_VERT => {
                            self.out.chroma_siting[(child.id - CHROMA_SITING_HORZ) as usize] = v;
                        }
                        RANGE => self.out.range = v,
                        TRANSFER_CHARACTERISTICS => self.out.transfer_characteristics = v,
                        PRIMARIES => self.out.primaries = v,
                        MAX_CLL => self.out.max_cll = Some(v),
                        _ => self.out.max_fall = Some(v),
                    }
                }
            }
        }
    }
}

crate::storage::usage::storage!(ColourJob, |s| [s.source]);
