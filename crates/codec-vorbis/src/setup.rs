//! The setup header (Vorbis I section 4.2.4).

use triergon_bitstream::LsbReader;
use triergon_codec::{Budget, BudgetVec, Charged};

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

#[derive(Debug)]
pub(crate) enum Floor {
    Lsp(Floor0),
    Linear(Charged<Box<Floor1>>),
}

/// Everything the setup header configures.
#[derive(Debug)]
pub(crate) struct Setup {
    pub(crate) codebooks: BudgetVec<Codebook>,
    pub(crate) floors: BudgetVec<Floor>,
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
        let floors = read_list(r, budget, 6, |r| match r.read(16) {
            0 => Ok(Floor::Lsp(Floor0::read(r, &codebooks, blocksizes, budget)?)),
            1 => Ok(Floor::Linear(Charged::boxed(
                budget,
                Floor1::read(r, &codebooks, budget)?,
            )?)),
            _ => Err(DecodeError::Invalid("floor type")),
        })?;
        let residues = read_list(r, budget, 6, |r| Residue::read(r, &codebooks, budget))?;
        let mappings = read_list(r, budget, 6, |r| {
            Mapping::read(r, channels, floors.len(), residues.len(), budget)
        })?;
        let modes = read_list(r, budget, 6, |r| Mode::read(r, mappings.len()))?;
        if !r.bit() || r.overrun() {
            return Err(DecodeError::Invalid("setup header framing"));
        }
        Ok(Setup {
            codebooks,
            floors,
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
