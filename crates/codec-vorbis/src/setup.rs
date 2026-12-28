//! The setup header (Vorbis I section 4.2.4).

use triergon_bitstream::LsbReader;
use triergon_codec::{Budget, BudgetVec};

use crate::codebook::Codebook;
use crate::floor0::Floor0;
use crate::floor1::Floor1;
use crate::mapping::{Mapping, Mode};
use crate::residue::Residue;
use crate::{DecodeError, Error};

/// Position of the highest set bit (Vorbis I section 9.2.1).
pub(crate) fn ilog(x: u32) -> u32 {
    u32::BITS - x.leading_zeros()
}

/// Appends a setup entry and charges for storage unless the space is reserved.
pub(crate) fn push<T>(list: &mut BudgetVec<T>, value: T) -> Result<(), Error> {
    list.try_push(value).map_err(|refused| refused.error)
}

/// A validated floor index in the bank for its syntax.
#[derive(Clone, Copy, Debug)]
pub(crate) enum FloorIndex {
    Lsp(u8),
    Linear(u8),
}

/// Everything the setup header configures.
#[derive(Debug)]
pub(crate) struct Setup {
    pub(crate) codebooks: BudgetVec<Codebook>,
    pub(crate) lsp_floors: BudgetVec<Floor0>,
    pub(crate) linear_floors: BudgetVec<Floor1>,
    pub(crate) residues: BudgetVec<Residue>,
    pub(crate) mappings: BudgetVec<Mapping>,
    pub(crate) modes: BudgetVec<Mode>,
}

impl Setup {
    /// Parses a setup header packet for a stream of `channels` channels and the given
    /// block sizes, charging its tables to `budget`. The configuration lists are capped
    /// by their field widths (256 codebooks, 64 of everything else); the codebook tables
    /// and floor 0 maps are what scale with the stream.
    pub(crate) fn parse(
        packet: &[u8],
        channels: usize,
        blocksizes: [usize; 2],
        budget: &Budget,
    ) -> Result<Setup, DecodeError> {
        let body = packet
            .strip_prefix(b"\x05vorbis")
            .ok_or(DecodeError::Invalid("setup header"))?;
        let r = &mut LsbReader::new(body);
        let codebooks = read_list(r, budget, 8, |r| Codebook::read(r, budget))?;
        for _ in 0..=r.read(6) {
            if r.read(16) != 0 {
                return Err(DecodeError::Invalid("time domain transform"));
            }
        }
        let mut lsp_floors = BudgetVec::new(budget);
        let mut linear_floors = BudgetVec::new(budget);
        let floors = read_list(r, budget, 6, |r| match r.read(16) {
            0 => {
                let index = lsp_floors.len() as u8;
                push(
                    &mut lsp_floors,
                    Floor0::read(r, &codebooks, blocksizes, budget)?,
                )?;
                Ok(FloorIndex::Lsp(index))
            }
            1 => {
                let index = linear_floors.len() as u8;
                push(&mut linear_floors, Floor1::read(r, &codebooks, budget)?)?;
                Ok(FloorIndex::Linear(index))
            }
            _ => Err(DecodeError::Invalid("floor type")),
        })?;
        let residues = read_list(r, budget, 6, |r| Residue::read(r, &codebooks, budget))?;
        let mappings = read_list(r, budget, 6, |r| {
            Mapping::read(r, channels, &floors, residues.len(), budget)
        })?;
        let modes = read_list(r, budget, 6, |r| Mode::read(r, mappings.len()))?;
        if !r.bit() || r.overrun() {
            return Err(DecodeError::Invalid("setup header framing"));
        }
        Ok(Setup {
            codebooks,
            lsp_floors,
            linear_floors,
            residues,
            mappings,
            modes,
        })
    }
}

/// Reads a setup list after charging for its entries.
fn read_list<T>(
    r: &mut LsbReader<'_>,
    budget: &Budget,
    count_bits: u32,
    mut read: impl FnMut(&mut LsbReader<'_>) -> Result<T, DecodeError>,
) -> Result<BudgetVec<T>, DecodeError> {
    let count = r.read(count_bits) as usize + 1;
    let mut list = BudgetVec::new(budget);
    list.try_reserve_exact(count)?;
    for _ in 0..count {
        push(&mut list, read(r)?)?;
    }
    Ok(list)
}
