//! Byte-level decoding of Adobe Type 2 and CFF2 charstrings.
//! Operator decoding is translated from FreeType 2.15.0 (see `docs/provenance.md`).

use crate::read::{Reader, TRUNCATED, array_at};
use triergon_core::{Error, Result};

/// A Type 2 operator code, including reserved codes.
///
/// Each interpreter applies its charstring version's set of allowed operators.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Opcode(u16);

impl Opcode {
    /// The `hstem` operator.
    pub const HSTEM: Self = Self(1);
    /// The `vstem` operator.
    pub const VSTEM: Self = Self(3);
    /// The `vmoveto` operator.
    pub const VMOVETO: Self = Self(4);
    /// The `rlineto` operator.
    pub const RLINETO: Self = Self(5);
    /// The `hlineto` operator.
    pub const HLINETO: Self = Self(6);
    /// The `vlineto` operator.
    pub const VLINETO: Self = Self(7);
    /// The `rrcurveto` operator.
    pub const RRCURVETO: Self = Self(8);
    /// The `callsubr` operator.
    pub const CALLSUBR: Self = Self(10);
    /// The `return` operator.
    pub const RETURN: Self = Self(11);
    /// The `endchar` operator.
    pub const ENDCHAR: Self = Self(14);
    /// The `vsindex` operator.
    pub const VSINDEX: Self = Self(15);
    /// The `blend` operator.
    pub const BLEND: Self = Self(16);
    /// The `hstemhm` operator.
    pub const HSTEMHM: Self = Self(18);
    /// The `hintmask` operator.
    pub const HINTMASK: Self = Self(19);
    /// The `cntrmask` operator.
    pub const CNTRMASK: Self = Self(20);
    /// The `rmoveto` operator.
    pub const RMOVETO: Self = Self(21);
    /// The `hmoveto` operator.
    pub const HMOVETO: Self = Self(22);
    /// The `vstemhm` operator.
    pub const VSTEMHM: Self = Self(23);
    /// The `rcurveline` operator.
    pub const RCURVELINE: Self = Self(24);
    /// The `rlinecurve` operator.
    pub const RLINECURVE: Self = Self(25);
    /// The `vvcurveto` operator.
    pub const VVCURVETO: Self = Self(26);
    /// The `hhcurveto` operator.
    pub const HHCURVETO: Self = Self(27);
    /// The `callgsubr` operator.
    pub const CALLGSUBR: Self = Self(29);
    /// The `vhcurveto` operator.
    pub const VHCURVETO: Self = Self(30);
    /// The `hvcurveto` operator.
    pub const HVCURVETO: Self = Self(31);
    /// The `hflex` operator.
    pub const HFLEX: Self = Self(3106);
    /// The `flex` operator.
    pub const FLEX: Self = Self(3107);
    /// The `hflex1` operator.
    pub const HFLEX1: Self = Self(3108);
    /// The `flex1` operator.
    pub const FLEX1: Self = Self(3109);

    /// An operator encoded in a single byte.
    #[inline]
    pub const fn single(byte: u8) -> Self {
        Self(byte as u16)
    }

    /// An operator encoded by an escape byte followed by `byte`.
    #[inline]
    pub const fn escaped(byte: u8) -> Self {
        Self(0x0C00 | byte as u16)
    }
}

/// A charstring operator (TN 5177 Appendix A; CFF2 adds `vsindex` and `blend`
/// and drops `return` and `endchar`).
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Operator {
    HStem,
    VStem,
    HStemHm,
    VStemHm,
    HintMask,
    CntrMask,
    RMoveTo,
    HMoveTo,
    VMoveTo,
    RLineTo,
    HLineTo,
    VLineTo,
    RRCurveTo,
    RCurveLine,
    RLineCurve,
    VVCurveTo,
    HHCurveTo,
    VHCurveTo,
    HVCurveTo,
    CallSubr,
    CallGSubr,
    Return,
    EndChar,
    VsIndex,
    Blend,
    Flex,
    HFlex,
    Flex1,
    HFlex1,
    DotSection,
    And,
    Or,
    Not,
    Abs,
    Add,
    Sub,
    Div,
    Neg,
    Eq,
    Drop,
    Put,
    Get,
    IfElse,
    Random,
    Mul,
    Sqrt,
    Dup,
    Exch,
    Index,
    Roll,
}

impl Operator {
    /// The one-byte operator `byte`, or `None` for numbers, the escape byte and
    /// reserved values.
    const fn one_byte(byte: u8, cff2: bool) -> Option<Self> {
        Some(match Opcode::single(byte) {
            Opcode::HSTEM => Self::HStem,
            Opcode::VSTEM => Self::VStem,
            Opcode::VMOVETO => Self::VMoveTo,
            Opcode::RLINETO => Self::RLineTo,
            Opcode::HLINETO => Self::HLineTo,
            Opcode::VLINETO => Self::VLineTo,
            Opcode::RRCURVETO => Self::RRCurveTo,
            Opcode::CALLSUBR => Self::CallSubr,
            Opcode::RETURN if !cff2 => Self::Return,
            Opcode::ENDCHAR if !cff2 => Self::EndChar,
            Opcode::VSINDEX if cff2 => Self::VsIndex,
            Opcode::BLEND if cff2 => Self::Blend,
            Opcode::HSTEMHM => Self::HStemHm,
            Opcode::HINTMASK => Self::HintMask,
            Opcode::CNTRMASK => Self::CntrMask,
            Opcode::RMOVETO => Self::RMoveTo,
            Opcode::HMOVETO => Self::HMoveTo,
            Opcode::VSTEMHM => Self::VStemHm,
            Opcode::RCURVELINE => Self::RCurveLine,
            Opcode::RLINECURVE => Self::RLineCurve,
            Opcode::VVCURVETO => Self::VVCurveTo,
            Opcode::HHCURVETO => Self::HHCurveTo,
            Opcode::CALLGSUBR => Self::CallGSubr,
            Opcode::VHCURVETO => Self::VHCurveTo,
            Opcode::HVCURVETO => Self::HVCurveTo,
            _ => return None,
        })
    }

    /// The escaped operator `12 code`, or `None` for a reserved code.
    const fn escaped(code: u8) -> Option<Self> {
        Some(match code {
            0 => Self::DotSection,
            3 => Self::And,
            4 => Self::Or,
            5 => Self::Not,
            9 => Self::Abs,
            10 => Self::Add,
            11 => Self::Sub,
            12 => Self::Div,
            14 => Self::Neg,
            15 => Self::Eq,
            18 => Self::Drop,
            20 => Self::Put,
            21 => Self::Get,
            22 => Self::IfElse,
            23 => Self::Random,
            24 => Self::Mul,
            26 => Self::Sqrt,
            27 => Self::Dup,
            28 => Self::Exch,
            29 => Self::Index,
            30 => Self::Roll,
            34 => Self::HFlex,
            35 => Self::Flex,
            36 => Self::HFlex1,
            37 => Self::Flex1,
            _ => return None,
        })
    }
}

/// The result of reading an operand after its first byte.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Operand<T> {
    /// A complete signed integer or 16.16 operand, converted to the requested unit.
    Number(T),
    /// The byte begins an operator. No more bytes were read.
    Operator,
    /// The input ends inside a multibyte integer operand.
    ShortInteger,
    /// The input ends inside a 16.16 operand.
    ShortFixed,
}

/// Reads a Type 2 operand in font units. On entry, `at` is the offset just
/// after `byte`. Only a complete operand advances it.
#[inline(always)]
pub fn float_operand(byte: u8, code: &[u8], at: &mut usize) -> Operand<f64> {
    operand::<_, true>(byte, code, at, f64::from, |v| f64::from(v) / 65536.0)
}

#[inline(always)]
fn operand<T, const FIXED: bool>(
    byte: u8,
    code: &[u8],
    at: &mut usize,
    integer: impl FnOnce(i32) -> T,
    fixed: impl FnOnce(i32) -> T,
) -> Operand<T> {
    let value = match byte {
        28 => {
            let Some(value) = array_at(code, *at) else {
                return Operand::ShortInteger;
            };
            *at += 2;
            i32::from(i16::from_be_bytes(value))
        }
        29 if !FIXED => {
            let Some(value) = array_at(code, *at) else {
                return Operand::ShortInteger;
            };
            *at += 4;
            i32::from_be_bytes(value)
        }
        32..=246 => i32::from(byte) - 139,
        247..=254 => {
            let Some(&next) = code.get(*at) else {
                return Operand::ShortInteger;
            };
            *at += 1;
            let n = i32::from(byte);
            let trailing = i32::from(next) + 108;
            if byte < 251 {
                (n - 247) * 256 + trailing
            } else {
                -((n - 251) * 256 + trailing)
            }
        }
        255 if FIXED => {
            let Some(value) = array_at(code, *at) else {
                return Operand::ShortFixed;
            };
            *at += 4;
            return Operand::Number(fixed(i32::from_be_bytes(value)));
        }
        _ => return Operand::Operator,
    };
    Operand::Number(integer(value))
}

/// Reads a signed CFF DICT integer after its first byte. A real's marker,
/// an operator or a reserved byte yields `Operand::Operator`. Only a complete
/// integer advances `at`.
#[inline(always)]
pub fn dict_integer(byte: u8, code: &[u8], at: &mut usize) -> Operand<i32> {
    operand::<_, false>(byte, code, at, |v| v, |v| v)
}

/// A number, operator or reserved escape in a strict charstring.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Token {
    Number(i32),
    Operator(Operator),
    ReservedEscape,
}

/// Reads one element, leaving version-specific handling of reserved escapes
/// to the interpreter.
#[inline(always)]
pub(crate) fn decode(r: &mut Reader<'_>, cff2: bool) -> Result<Token> {
    let byte = r.u8()?;
    let (code, at) = r.cursor();
    match operand::<_, true>(byte, code, at, |v| v.wrapping_shl(16), |v| v) {
        Operand::Number(value) => return Ok(Token::Number(value)),
        Operand::ShortInteger | Operand::ShortFixed => return Err(TRUNCATED),
        Operand::Operator => {}
    }
    if byte == 12 {
        return Ok(Operator::escaped(r.u8()?).map_or(Token::ReservedEscape, Token::Operator));
    }
    Operator::one_byte(byte, cff2)
        .map(Token::Operator)
        .ok_or(Error::Invalid("reserved charstring operator"))
}

#[cfg(test)]
mod tests {
    use super::{Operand, dict_integer, float_operand};

    #[test]
    fn operand_encoding_controls_value_and_cursor() {
        for (bytes, value) in [
            (&[32][..], -107),
            (&[246], 107),
            (&[247, 0], 108),
            (&[250, 255], 1131),
            (&[251, 0], -108),
            (&[254, 255], -1131),
            (&[28, 0x80, 0], -32768),
        ] {
            let mut at = 1;
            assert_eq!(
                dict_integer(bytes[0], bytes, &mut at),
                Operand::Number(value)
            );
            assert_eq!(at, bytes.len());
            at = 1;
            assert_eq!(
                float_operand(bytes[0], bytes, &mut at),
                Operand::Number(f64::from(value))
            );
            assert_eq!(at, bytes.len());
        }

        let mut at = 0;
        let suffix = [0, 1, 0x80, 0];
        assert_eq!(float_operand(29, &suffix, &mut at), Operand::Operator);
        assert_eq!(dict_integer(255, &suffix, &mut at), Operand::Operator);
        assert_eq!(
            float_operand(255, &suffix[..3], &mut at),
            Operand::ShortFixed
        );
        assert_eq!(
            dict_integer(29, &suffix[..3], &mut at),
            Operand::ShortInteger
        );
        assert_eq!(at, 0);
        assert_eq!(float_operand(255, &suffix, &mut at), Operand::Number(1.5));
        assert_eq!(at, 4);
        at = 0;
        assert_eq!(
            dict_integer(29, &suffix, &mut at),
            Operand::Number(0x1_8000)
        );
        assert_eq!(at, 4);
    }
}
