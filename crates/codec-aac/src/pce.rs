//! program_config_element() (ISO/IEC 14496-3 4.4.1.1, Table 4.2) including the height
//! extension carried in its comment field (ISO/IEC 14496-3:2009/Amd.4, 4.5.1.3).

use crate::error::{DecodeError, Result};
use triergon_bitstream::CachedBitReader;
use triergon_bitstream::crc::Crc8;

/// Vertical layer in the program configuration element's height extension.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[repr(u8)]
pub(crate) enum Height {
    #[default]
    Normal,
    Top,
    Bottom,
}

impl Height {
    fn parse(code: u32) -> Option<Self> {
        match code {
            0 => Some(Self::Normal),
            1 => Some(Self::Top),
            2 => Some(Self::Bottom),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(crate) struct PceElement {
    pub(crate) is_cpe: bool,
    pub(crate) tag: u8,
    pub(crate) height: Height,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct CouplingElement {
    independent: bool,
    tag: u8,
}

/// A syntax list with its count bounded by the width of the count field.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct List<T, const N: usize> {
    entries: [T; N],
    len: usize,
}

impl<T: Copy + Default, const N: usize> Default for List<T, N> {
    fn default() -> Self {
        Self {
            entries: [T::default(); N],
            len: 0,
        }
    }
}

impl<T: Copy + Default, const N: usize> List<T, N> {
    pub(crate) fn read(len: usize, mut entry: impl FnMut() -> T) -> Self {
        let mut list = Self {
            len,
            ..Self::default()
        };
        list.entries[..len].fill_with(&mut entry);
        list
    }
}

impl<T, const N: usize> std::ops::Deref for List<T, N> {
    type Target = [T];

    fn deref(&self) -> &[T] {
        &self.entries[..self.len]
    }
}

impl<T, const N: usize> std::ops::DerefMut for List<T, N> {
    fn deref_mut(&mut self) -> &mut [T] {
        &mut self.entries[..self.len]
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub(crate) struct Pce {
    pub(crate) tag: u8,
    pub(crate) profile: u8,
    pub(crate) frequency_index: u8,
    pub(crate) front: List<PceElement, 15>,
    pub(crate) side: List<PceElement, 15>,
    pub(crate) back: List<PceElement, 15>,
    pub(crate) lfe: List<u8, 3>,
    pub(crate) assoc: List<u8, 7>,
    pub(crate) coupling: List<CouplingElement, 15>,
}

fn read_elements(br: &mut CachedBitReader<'_>, n: usize) -> List<PceElement, 15> {
    List::read(n, || PceElement {
        is_cpe: br.bit(),
        tag: br.read(4) as u8,
        height: Height::Normal,
    })
}

/// Parse a PCE. `align_base` is the bit position that byte_alignment() refers to.
pub(crate) fn parse_pce(br: &mut CachedBitReader<'_>, align_base: usize) -> Result<Pce> {
    let mut p = Pce {
        tag: br.read(4) as u8,
        profile: br.read(2) as u8,
        frequency_index: br.read(4) as u8,
        ..Default::default()
    };
    let nf = br.read(4) as usize;
    let ns = br.read(4) as usize;
    let nb = br.read(4) as usize;
    let nl = br.read(2) as usize;
    let na = br.read(3) as usize;
    let nc = br.read(4) as usize;
    if br.bit() {
        br.skip(4); // mono_mixdown_element_number
    }
    if br.bit() {
        br.skip(4); // stereo_mixdown_element_number
    }
    if br.bit() {
        br.skip(3); // matrix_mixdown_idx, pseudo_surround_enable
    }
    p.front = read_elements(br, nf);
    p.side = read_elements(br, ns);
    p.back = read_elements(br, nb);
    p.lfe = List::read(nl, || br.read(4) as u8);
    p.assoc = List::read(na, || br.read(4) as u8);
    p.coupling = List::read(nc, || CouplingElement {
        independent: br.bit(),
        tag: br.read(4) as u8,
    });
    // byte_alignment()
    let rel = br.position() - align_base;
    br.skip((8 - (rel & 7)) & 7);
    let comment_bytes = br.read(8) as usize;
    if br.left() < (comment_bytes * 8) as isize {
        return Err(DecodeError::Invalid("PCE comment field"));
    }
    apply_heights(&mut p, *br, comment_bytes);
    br.skip(comment_bytes * 8);
    if br.overrun() {
        return Err(DecodeError::Invalid("PCE overrun"));
    }
    Ok(p)
}

fn apply_heights(program: &mut Pce, mut comment: CachedBitReader<'_>, bytes: usize) {
    let count = program.front.len() + program.side.len() + program.back.len();
    let covered = 1 + (count * 2).div_ceil(8);
    if bytes <= covered || comment.peek(8) != 0xac {
        return;
    }
    // The sync byte, height fields and alignment bits are protected by CRC-8.
    let mut checksum = comment;
    let mut crc = Crc8::from_register(0xff);
    for _ in 0..covered {
        crc.update(&[checksum.read(8) as u8]);
    }
    if crc.remainder() != checksum.read(8) as u8 {
        return;
    }
    comment.skip(8);
    let elements = program
        .front
        .iter_mut()
        .chain(program.side.iter_mut())
        .chain(program.back.iter_mut());
    let mut check = comment;
    if (0..count).all(|_| Height::parse(check.read(2)).is_some()) {
        for element in elements {
            element.height = Height::parse(comment.read(2)).unwrap_or_default();
        }
    }
}
