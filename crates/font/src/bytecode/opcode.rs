//! The instructions' encoding: opcodes by the names the TrueType instruction
//! set gives them, how many values each pops, and the operands and blocks in
//! the code. Where an instruction's low opcode bits are flags, its name is the
//! opcode without them, and `_LAST` the one with all.

pub(super) const SVTCA_Y: u8 = 0x00;
pub(super) const SPVTCA_Y: u8 = 0x02;
pub(super) const SPVTCA_X: u8 = 0x03;
pub(super) const SFVTCA_Y: u8 = 0x04;
pub(super) const SFVTCA_X: u8 = 0x05;
pub(super) const SPVTL: u8 = 0x06;
pub(super) const SFVTL: u8 = 0x08;
pub(super) const SFVTL_LAST: u8 = 0x09;
pub(super) const SPVFS: u8 = 0x0A;
pub(super) const SFVFS: u8 = 0x0B;
pub(super) const GPV: u8 = 0x0C;
pub(super) const GFV: u8 = 0x0D;
pub(super) const SFVTPV: u8 = 0x0E;
pub(super) const ISECT: u8 = 0x0F;
pub(super) const SRP0: u8 = 0x10;
pub(super) const SRP2: u8 = 0x12;
pub(super) const SZP0: u8 = 0x13;
pub(super) const SZPS: u8 = 0x16;
pub(super) const SLOOP: u8 = 0x17;
pub(super) const RTG: u8 = 0x18;
pub(super) const RTHG: u8 = 0x19;
pub(super) const SMD: u8 = 0x1A;
pub(super) const ELSE: u8 = 0x1B;
pub(super) const JMPR: u8 = 0x1C;
pub(super) const SCVTCI: u8 = 0x1D;
pub(super) const SSWCI: u8 = 0x1E;
pub(super) const SSW: u8 = 0x1F;
pub(super) const DUP: u8 = 0x20;
pub(super) const POP: u8 = 0x21;
pub(super) const CLEAR: u8 = 0x22;
pub(super) const SWAP: u8 = 0x23;
pub(super) const DEPTH: u8 = 0x24;
pub(super) const CINDEX: u8 = 0x25;
pub(super) const MINDEX: u8 = 0x26;
pub(super) const ALIGNPTS: u8 = 0x27;
pub(super) const UTP: u8 = 0x29;
pub(super) const LOOPCALL: u8 = 0x2A;
pub(super) const CALL: u8 = 0x2B;
pub(super) const FDEF: u8 = 0x2C;
pub(super) const ENDF: u8 = 0x2D;
pub(super) const MDAP: u8 = 0x2E;
pub(super) const MDAP_ROUND: u8 = 0x2F;
pub(super) const IUP_Y: u8 = 0x30;
pub(super) const IUP_X: u8 = 0x31;
pub(super) const SHP: u8 = 0x32;
pub(super) const SHP_LAST: u8 = 0x33;
pub(super) const SHC: u8 = 0x34;
pub(super) const SHC_LAST: u8 = 0x35;
pub(super) const SHZ: u8 = 0x36;
pub(super) const SHZ_LAST: u8 = 0x37;
pub(super) const SHPIX: u8 = 0x38;
pub(super) const IP: u8 = 0x39;
pub(super) const MSIRP: u8 = 0x3A;
pub(super) const MSIRP_SET_RP0: u8 = 0x3B;
pub(super) const ALIGNRP: u8 = 0x3C;
pub(super) const RTDG: u8 = 0x3D;
pub(super) const MIAP: u8 = 0x3E;
pub(super) const MIAP_ROUND: u8 = 0x3F;
pub(super) const NPUSHB: u8 = 0x40;
pub(super) const NPUSHW: u8 = 0x41;
pub(super) const WS: u8 = 0x42;
pub(super) const RS: u8 = 0x43;
pub(super) const WCVTP: u8 = 0x44;
pub(super) const RCVT: u8 = 0x45;
pub(super) const GC: u8 = 0x46;
pub(super) const GC_ORIGINAL: u8 = 0x47;
pub(super) const SCFS: u8 = 0x48;
pub(super) const MD: u8 = 0x49;
pub(super) const MD_ORIGINAL: u8 = 0x4A;
pub(super) const MPPEM: u8 = 0x4B;
pub(super) const MPS: u8 = 0x4C;
pub(super) const FLIPON: u8 = 0x4D;
pub(super) const FLIPOFF: u8 = 0x4E;
pub(super) const DEBUG: u8 = 0x4F;
pub(super) const LT: u8 = 0x50;
pub(super) const LTEQ: u8 = 0x51;
pub(super) const GT: u8 = 0x52;
pub(super) const GTEQ: u8 = 0x53;
pub(super) const EQ: u8 = 0x54;
pub(super) const NEQ: u8 = 0x55;
pub(super) const ODD: u8 = 0x56;
pub(super) const EVEN: u8 = 0x57;
pub(super) const IF: u8 = 0x58;
pub(super) const EIF: u8 = 0x59;
pub(super) const AND: u8 = 0x5A;
pub(super) const OR: u8 = 0x5B;
pub(super) const NOT: u8 = 0x5C;
pub(super) const DELTAP1: u8 = 0x5D;
pub(super) const SDB: u8 = 0x5E;
pub(super) const SDS: u8 = 0x5F;
pub(super) const ADD: u8 = 0x60;
pub(super) const SUB: u8 = 0x61;
pub(super) const DIV: u8 = 0x62;
pub(super) const MUL: u8 = 0x63;
pub(super) const ABS: u8 = 0x64;
pub(super) const NEG: u8 = 0x65;
pub(super) const FLOOR: u8 = 0x66;
pub(super) const CEILING: u8 = 0x67;
pub(super) const ROUND: u8 = 0x68;
pub(super) const ROUND_LAST: u8 = 0x6B;
pub(super) const NROUND: u8 = 0x6C;
pub(super) const NROUND_LAST: u8 = 0x6F;
pub(super) const WCVTF: u8 = 0x70;
pub(super) const DELTAP2: u8 = 0x71;
pub(super) const DELTAP3: u8 = 0x72;
pub(super) const DELTAC1: u8 = 0x73;
pub(super) const DELTAC2: u8 = 0x74;
pub(super) const DELTAC3: u8 = 0x75;
pub(super) const SROUND: u8 = 0x76;
pub(super) const S45ROUND: u8 = 0x77;
pub(super) const JROT: u8 = 0x78;
pub(super) const JROF: u8 = 0x79;
pub(super) const ROFF: u8 = 0x7A;
pub(super) const RUTG: u8 = 0x7C;
pub(super) const RDTG: u8 = 0x7D;
pub(super) const SANGW: u8 = 0x7E;
pub(super) const AA: u8 = 0x7F;
pub(super) const FLIPPT: u8 = 0x80;
pub(super) const FLIPRGON: u8 = 0x81;
pub(super) const FLIPRGOFF: u8 = 0x82;
pub(super) const SCANCTRL: u8 = 0x85;
pub(super) const SDPVTL: u8 = 0x86;
pub(super) const SDPVTL_LAST: u8 = 0x87;
pub(super) const GETINFO: u8 = 0x88;
pub(super) const IDEF: u8 = 0x89;
pub(super) const ROLL: u8 = 0x8A;
pub(super) const MAX: u8 = 0x8B;
pub(super) const MIN: u8 = 0x8C;
pub(super) const SCANTYPE: u8 = 0x8D;
pub(crate) const INSTCTRL: u8 = 0x8E;
pub(super) const PUSHB: u8 = 0xB0;
pub(super) const PUSHB_LAST: u8 = 0xB7;
pub(super) const PUSHW: u8 = 0xB8;
pub(super) const PUSHW_LAST: u8 = 0xBF;
pub(super) const MDRP: u8 = 0xC0;
pub(super) const MDRP_LAST: u8 = 0xDF;
pub(super) const MIRP: u8 = 0xE0;
pub(super) const MIRP_LAST: u8 = 0xFF;

/// A push instruction's operands in the code.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Push {
    pub(crate) count: usize,
    start: usize,
    width: usize,
}

impl Push {
    /// Whether the opcode is a variable or fixed length byte or word push.
    pub(crate) const fn matches(op: u8) -> bool {
        matches!(op, NPUSHB | NPUSHW | PUSHB..=PUSHW_LAST)
    }

    /// Reads the operands' count, width and position without reading the values.
    pub(crate) fn read(code: &[u8], at: usize, op: u8) -> Option<Self> {
        let (count, width, start) = match op {
            NPUSHB => (*code.get(at + 1)?, 1, at + 2),
            NPUSHW => (*code.get(at + 1)?, 2, at + 2),
            PUSHB..=PUSHB_LAST => (op - PUSHB + 1, 1, at + 1),
            PUSHW..=PUSHW_LAST => (op - PUSHW + 1, 2, at + 1),
            _ => return None,
        };
        Some(Self {
            count: usize::from(count),
            start,
            width,
        })
    }

    pub(crate) fn end(self) -> usize {
        self.start + self.count * self.width
    }

    /// The pushed values, or `None` when the operand data is incomplete.
    pub(crate) fn values(self, code: &[u8]) -> Option<impl DoubleEndedIterator<Item = i32> + '_> {
        Some(
            code.get(self.start..self.end())?
                .chunks_exact(self.width)
                .map(move |value| {
                    if self.width == 2 {
                        i32::from(i16::from_be_bytes([value[0], value[1]]))
                    } else {
                        i32::from(value[0])
                    }
                }),
        )
    }
}

/// How many values an instruction pops, apart from those its loop count or
/// a count on the stack ask for.
pub(super) const fn arity(op: u8) -> usize {
    match op {
        ISECT => 5,
        ROLL => 3,
        SPVTL..=SFVFS
        | SWAP
        | ALIGNPTS
        | LOOPCALL
        | MSIRP
        | MSIRP_SET_RP0
        | MIAP
        | MIAP_ROUND
        | WS
        | WCVTP
        | SCFS..=MD_ORIGINAL
        | LT..=NEQ
        | AND
        | OR
        | ADD..=MUL
        | WCVTF
        | JROT
        | JROF
        | FLIPRGON
        | FLIPRGOFF
        | SDPVTL
        | SDPVTL_LAST
        | MAX
        | MIN
        | INSTCTRL
        | MIRP..=MIRP_LAST => 2,
        SRP0..=SLOOP
        | SMD
        | JMPR..=POP
        | CINDEX
        | MINDEX
        | UTP
        | CALL
        | FDEF
        | MDAP
        | MDAP_ROUND
        | SHC..=SHZ_LAST
        | RS
        | RCVT..=GC_ORIGINAL
        | DEBUG
        | ODD..=IF
        | NOT..=SDS
        | ABS..=NROUND_LAST
        | DELTAP2..=S45ROUND
        | SANGW
        | AA
        | SCANCTRL
        | GETINFO
        | IDEF
        | SCANTYPE
        | MDRP..=MDRP_LAST => 1,
        _ => 0,
    }
}

/// Opcodes the instruction set leaves undefined.
pub(super) const fn is_undefined(op: u8) -> bool {
    matches!(op, 0x28 | 0x7B | 0x83 | 0x84 | 0x8F | 0x90 | 0x91..=0xAF)
}

/// What [`skip`] looks for.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Skip {
    ElseOrEif,
    Eif,
    Endf,
}

/// The position after the instruction ending a skipped run that starts at
/// `ip`: the ELSE or EIF of the current IF (nested ones skipped), or the ENDF
/// of a definition; `None` if the program ends first.
pub(super) fn skip(code: &[u8], mut ip: usize, end: usize, target: Skip) -> Option<usize> {
    let mut nesting = 0_u32;
    while ip < end {
        let op = code[ip];
        ip = if Push::matches(op) {
            Push::read(code, ip, op)?.end()
        } else {
            ip + 1
        };
        match (op, target) {
            (IF, Skip::ElseOrEif | Skip::Eif) => nesting += 1,
            (ELSE, Skip::ElseOrEif) if nesting == 0 => return Some(ip),
            (EIF, Skip::ElseOrEif | Skip::Eif) => {
                if nesting == 0 {
                    return Some(ip);
                }
                nesting -= 1;
            }
            (ENDF, Skip::Endf) => return Some(ip),
            (FDEF | IDEF, Skip::Endf) => return None,
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::arity;

    #[test]
    fn instructions_pop_the_values_the_instruction_set_gives_them() {
        let popping =
            |count: usize| -> Vec<u8> { (0..=u8::MAX).filter(|&op| arity(op) == count).collect() };
        let of = |ranges: &[(u8, u8)]| -> Vec<u8> {
            ranges.iter().flat_map(|&(from, to)| from..=to).collect()
        };
        assert_eq!(popping(5), [0x0F]);
        assert_eq!(popping(3), [0x8A]);
        assert_eq!(
            popping(2),
            of(&[
                (0x06, 0x0B),
                (0x23, 0x23),
                (0x27, 0x27),
                (0x2A, 0x2A),
                (0x3A, 0x3B),
                (0x3E, 0x3F),
                (0x42, 0x42),
                (0x44, 0x44),
                (0x48, 0x4A),
                (0x50, 0x55),
                (0x5A, 0x5B),
                (0x60, 0x63),
                (0x70, 0x70),
                (0x78, 0x79),
                (0x81, 0x82),
                (0x86, 0x87),
                (0x8B, 0x8C),
                (0x8E, 0x8E),
                (0xE0, 0xFF),
            ])
        );
        assert_eq!(
            popping(1),
            of(&[
                (0x10, 0x17),
                (0x1A, 0x1A),
                (0x1C, 0x21),
                (0x25, 0x26),
                (0x29, 0x29),
                (0x2B, 0x2C),
                (0x2E, 0x2F),
                (0x34, 0x37),
                (0x43, 0x43),
                (0x45, 0x47),
                (0x4F, 0x4F),
                (0x56, 0x58),
                (0x5C, 0x5F),
                (0x64, 0x6F),
                (0x71, 0x77),
                (0x7E, 0x7F),
                (0x85, 0x85),
                (0x88, 0x89),
                (0x8D, 0x8D),
                (0xC0, 0xDF),
            ])
        );
    }
}
