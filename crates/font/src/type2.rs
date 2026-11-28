//! Byte-level decoding of Adobe Type 2 and CFF2 charstrings.
//! Operator decoding retains its FreeType 2.15.0 notice (see `docs/provenance.md`).

use crate::cff::shared_integer;
use crate::read::Reader;
use triergon_core::Result;

/// A Type 2 operator code, including reserved codes.
///
/// Constructing a code does not check whether its operator is available in a
/// particular charstring version.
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
    /// The `hstem` operator.
    HStem,
    /// The `vstem` operator.
    VStem,
    /// The `hstemhm` operator.
    HStemHm,
    /// The `vstemhm` operator.
    VStemHm,
    /// The `hintmask` operator.
    HintMask,
    /// The `cntrmask` operator.
    CntrMask,
    /// The `rmoveto` operator.
    RMoveTo,
    /// The `hmoveto` operator.
    HMoveTo,
    /// The `vmoveto` operator.
    VMoveTo,
    /// The `rlineto` operator.
    RLineTo,
    /// The `hlineto` operator.
    HLineTo,
    /// The `vlineto` operator.
    VLineTo,
    /// The `rrcurveto` operator.
    RRCurveTo,
    /// The `rcurveline` operator.
    RCurveLine,
    /// The `rlinecurve` operator.
    RLineCurve,
    /// The `vvcurveto` operator.
    VVCurveTo,
    /// The `hhcurveto` operator.
    HHCurveTo,
    /// The `vhcurveto` operator.
    VHCurveTo,
    /// The `hvcurveto` operator.
    HVCurveTo,
    /// The `callsubr` operator.
    CallSubr,
    /// The `callgsubr` operator.
    CallGSubr,
    /// The `return` operator.
    Return,
    /// The `endchar` operator.
    EndChar,
    /// The `vsindex` operator.
    VsIndex,
    /// The `blend` operator.
    Blend,
    /// The `flex` operator.
    Flex,
    /// The `hflex` operator.
    HFlex,
    /// The `flex1` operator.
    Flex1,
    /// The `hflex1` operator.
    HFlex1,
    /// The `dotsection` operator.
    DotSection,
    /// The `and` operator.
    And,
    /// The `or` operator.
    Or,
    /// The `not` operator.
    Not,
    /// The `abs` operator.
    Abs,
    /// The `add` operator.
    Add,
    /// The `sub` operator.
    Sub,
    /// The `div` operator.
    Div,
    /// The `neg` operator.
    Neg,
    /// The `eq` operator.
    Eq,
    /// The `drop` operator.
    Drop,
    /// The `put` operator.
    Put,
    /// The `get` operator.
    Get,
    /// The `ifelse` operator.
    IfElse,
    /// The `random` operator.
    Random,
    /// The `mul` operator.
    Mul,
    /// The `sqrt` operator.
    Sqrt,
    /// The `dup` operator.
    Dup,
    /// The `exch` operator.
    Exch,
    /// The `index` operator.
    Index,
    /// The `roll` operator.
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
    use triergon_core::Error;
    let byte = r.u8()?;
    if byte == 255 {
        return Ok(Token::Number(r.i32()?));
    }
    if let Some(value) = shared_integer(byte, r)? {
        return Ok(Token::Number(value.wrapping_shl(16)));
    }
    if byte == 12 {
        return Ok(Operator::escaped(r.u8()?).map_or(Token::ReservedEscape, Token::Operator));
    }
    Operator::one_byte(byte, cff2)
        .map(Token::Operator)
        .ok_or(Error::Invalid("reserved charstring operator"))
}
