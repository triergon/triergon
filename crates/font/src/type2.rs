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

// One table supplies wire decoding and the spellings in comparison output.
macro_rules! operators {
    (
        |$cff2:ident|
        $( $plain:ident($byte:literal, $name:literal) => $public:ident $(if $allowed:expr)? ),+ ;
        $( $escape:ident($suffix:literal, $escaped_name:literal) $(=> $public_escape:ident)? ),+ $(,)?
    ) => {
        impl Opcode {
            $(
                #[doc = concat!("The one-byte encoding of `", $name, "`.")]
                pub const $public: Self = Self($byte);
            )+
            $($(
                #[doc = concat!("The two-byte escape encoding of `", $escaped_name, "`.")]
                pub const $public_escape: Self = Self(0x0c00 | $suffix);
            )?)+
        }

        #[repr(u8)]
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub(crate) enum Operator { $($plain,)+ $($escape,)+ }

        impl Operator {
            const fn one_byte(byte: u8, $cff2: bool) -> Option<Self> {
                Some(match byte {
                    $($byte $(if $allowed)? => Self::$plain,)+
                    _ => return None,
                })
            }

            const fn escaped(byte: u8) -> Option<Self> {
                Some(match byte {
                    $($suffix => Self::$escape,)+
                    _ => return None,
                })
            }

            #[cfg(feature = "reference-trace")]
            pub(crate) const ALL: &'static [Self] = &[$(Self::$plain,)+ $(Self::$escape,)+];

            #[cfg(feature = "reference-trace")]
            pub(crate) const fn name(self) -> &'static str {
                match self {
                    $(Self::$plain => $name,)+
                    $(Self::$escape => $escaped_name,)+
                }
            }
        }
    };
}

operators! {
    |cff2|
    HStem(1, "hstem") => HSTEM,
    VStem(3, "vstem") => VSTEM,
    HStemHm(18, "hstemhm") => HSTEMHM,
    VStemHm(23, "vstemhm") => VSTEMHM,
    HintMask(19, "hintmask") => HINTMASK,
    CntrMask(20, "cntrmask") => CNTRMASK,
    RMoveTo(21, "rmoveto") => RMOVETO,
    HMoveTo(22, "hmoveto") => HMOVETO,
    VMoveTo(4, "vmoveto") => VMOVETO,
    RLineTo(5, "rlineto") => RLINETO,
    HLineTo(6, "hlineto") => HLINETO,
    VLineTo(7, "vlineto") => VLINETO,
    RRCurveTo(8, "rrcurveto") => RRCURVETO,
    RCurveLine(24, "rcurveline") => RCURVELINE,
    RLineCurve(25, "rlinecurve") => RLINECURVE,
    VVCurveTo(26, "vvcurveto") => VVCURVETO,
    HHCurveTo(27, "hhcurveto") => HHCURVETO,
    VHCurveTo(30, "vhcurveto") => VHCURVETO,
    HVCurveTo(31, "hvcurveto") => HVCURVETO,
    CallSubr(10, "callsubr") => CALLSUBR,
    CallGSubr(29, "callgsubr") => CALLGSUBR,
    Return(11, "return") => RETURN if !cff2,
    EndChar(14, "endchar") => ENDCHAR if !cff2,
    VsIndex(15, "vsindex") => VSINDEX if cff2,
    Blend(16, "blend") => BLEND if cff2;
    Flex(35, "flex") => FLEX,
    HFlex(34, "hflex") => HFLEX,
    Flex1(37, "flex1") => FLEX1,
    HFlex1(36, "hflex1") => HFLEX1,
    DotSection(0, "dotsection"),
    And(3, "and"),
    Or(4, "or"),
    Not(5, "not"),
    Abs(9, "abs"),
    Add(10, "add"),
    Sub(11, "sub"),
    Div(12, "div"),
    Neg(14, "neg"),
    Eq(15, "eq"),
    Drop(18, "drop"),
    Put(20, "put"),
    Get(21, "get"),
    IfElse(22, "ifelse"),
    Random(23, "random"),
    Mul(24, "mul"),
    Sqrt(26, "sqrt"),
    Dup(27, "dup"),
    Exch(28, "exch"),
    Index(29, "index"),
    Roll(30, "roll"),
}

/// The result of reading an operand after its first byte.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Operand<T> {
    /// A complete signed integer or 16.16 operand, converted to the requested unit.
    Number(T),
    /// The byte does not begin an operand of this kind. No more bytes were read.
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

/// A signed 16.16 charstring number or character-space displacement.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Number(pub(crate) i32);

impl Number {
    pub(crate) const ZERO: Self = Self(0);

    pub(crate) const fn from_integer(value: i32) -> Self {
        Self(value.wrapping_shl(16))
    }

    pub(crate) const fn wrapping_abs(self) -> Self {
        Self(self.0.wrapping_abs())
    }

    pub(crate) const fn halved(self) -> Self {
        Self(self.0 / 2)
    }
}

/// A number, operator or reserved escape in a strict charstring.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Token {
    Number(Number),
    Operator(Operator),
    ReservedEscape,
}

/// Reads one element, leaving version-specific handling of reserved escapes
/// to the interpreter.
#[inline(always)]
pub(crate) fn decode(r: &mut Reader<'_>, cff2: bool) -> Result<Token> {
    let byte = r.u8()?;
    let (code, at) = r.cursor();
    match operand::<_, true>(byte, code, at, Number::from_integer, Number) {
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
