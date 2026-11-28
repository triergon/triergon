//! Byte-level decoding of Adobe Type 2 and CFF2 charstrings.
//! Operator decoding retains its FreeType 2.15.0 notice (see `docs/provenance.md`).

use crate::cff::shared_integer;
use crate::read::Reader;
use triergon_core::Result;

/// A charstring operator (TN 5177 Appendix A; CFF2 adds `vsindex` and `blend`
/// and drops `return` and `endchar`).
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Operator {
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
    const fn one_byte<const LENIENT: bool>(byte: u8, cff2: bool) -> Option<Self> {
        Some(match byte {
            1 => Self::HStem,
            3 => Self::VStem,
            4 => Self::VMoveTo,
            5 => Self::RLineTo,
            6 => Self::HLineTo,
            7 => Self::VLineTo,
            8 => Self::RRCurveTo,
            10 => Self::CallSubr,
            11 if LENIENT || !cff2 => Self::Return,
            14 if LENIENT || !cff2 => Self::EndChar,
            15 if LENIENT || cff2 => Self::VsIndex,
            16 if LENIENT || cff2 => Self::Blend,
            18 => Self::HStemHm,
            19 => Self::HintMask,
            20 => Self::CntrMask,
            21 => Self::RMoveTo,
            22 => Self::HMoveTo,
            23 => Self::VStemHm,
            24 => Self::RCurveLine,
            25 => Self::RLineCurve,
            26 => Self::VVCurveTo,
            27 => Self::HHCurveTo,
            29 => Self::CallGSubr,
            30 => Self::VHCurveTo,
            31 => Self::HVCurveTo,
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

/// One charstring element. The interpreter decides how to handle unknown
/// operators and short elements.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Token {
    /// A signed number in 16.16 units.
    Number(i32),
    /// An operator from the Type 2 or CFF2 tables.
    Operator(Operator),
    /// A reserved escaped operator.
    ReservedEscape,
    /// A reserved one-byte operator.
    Reserved,
    /// A short integer operand.
    ShortInteger,
    /// A short 16.16 operand.
    ShortFixed,
    /// An escape without an operator byte.
    ShortEscape,
}

/// A byte cursor through one charstring or subroutine.
#[derive(Clone, Copy, Debug)]
pub struct Tokens<'a>(Reader<'a>);

impl<'a> Tokens<'a> {
    /// A cursor at the first byte of the charstring.
    pub const fn new(bytes: &'a [u8]) -> Self {
        Self(Reader::new(bytes))
    }

    /// Reads one element, or returns `None` at the end of the charstring.
    /// A short element consumes the rest of its bytes.
    pub fn read(&mut self) -> Option<Token> {
        if self.0.at_end() {
            return None;
        }
        let token = decode::<true>(&mut self.0, false).ok()?;
        if matches!(
            token,
            Token::ShortInteger | Token::ShortFixed | Token::ShortEscape
        ) {
            self.0 = Reader::new(&[]);
        }
        Some(token)
    }

    /// Skips `bytes` mask bytes. Returns an invalid-data error if the mask
    /// extends past the end of the charstring.
    pub fn skip_mask(&mut self, bytes: usize) -> Result<()> {
        self.0.skip(bytes)
    }
}

/// Decodes strict CFF/CFF2 tokens or exposes short and reserved tokens to
/// a caller that must apply its own handling of them.
#[inline(always)]
pub(crate) fn decode<const LENIENT: bool>(r: &mut Reader<'_>, cff2: bool) -> Result<Token> {
    use triergon_core::Error;
    let byte = r.u8()?;
    if byte == 255 {
        let number = r.i32();
        return if LENIENT {
            Ok(number.map_or(Token::ShortFixed, Token::Number))
        } else {
            Ok(Token::Number(number?))
        };
    }
    let number = shared_integer(byte, r);
    if LENIENT && number.is_err() {
        return Ok(Token::ShortInteger);
    }
    if let Some(value) = number? {
        return Ok(Token::Number(value.wrapping_shl(16)));
    }
    if byte == 12 {
        let code = r.u8();
        if LENIENT && code.is_err() {
            return Ok(Token::ShortEscape);
        }
        return Ok(Operator::escaped(code?).map_or(Token::ReservedEscape, Token::Operator));
    }
    let operator = Operator::one_byte::<LENIENT>(byte, cff2).map(Token::Operator);
    if LENIENT {
        Ok(operator.unwrap_or(Token::Reserved))
    } else {
        operator.ok_or(Error::Invalid("reserved charstring operator"))
    }
}
