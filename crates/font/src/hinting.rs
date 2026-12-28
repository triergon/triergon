//! How the default load hints a TrueType face: by its own programs or with
//! the auto-hinter.
//!
//! The load-flag handling is translated from FreeType 2.15.0 (see
//! `docs/provenance.md`).

use crate::autofit::Autofit;
use crate::bytecode::{Bytecode, INSTCTRL, Push};
use crate::name::NameRecord;
use triergon_core::Budget;

/// How the default (hinted) load hints a TrueType face, with what that
/// hinting keeps between loads. CFF faces need nothing: their hinter keeps
/// no state, and their advances are the unhinted ones.
#[derive(Debug)]
#[allow(
    clippy::large_enum_variant,
    reason = "one per face, read in place by every load"
)]
pub(crate) enum TrueTypeHinting {
    /// Programs that keep the interpreter in backward compatibility mode,
    /// which leaves the advances unhinted: the interpreter.
    Instructed(Bytecode),
    /// No bytecode: the auto-hinter, which gives the advances too.
    Auto(Autofit),
    /// Advances that depend on what this crate does not run.
    Unsupported(&'static str),
}

impl TrueTypeHinting {
    /// How the default load hints a TrueType face whose font and control
    /// value programs are `fpgm` and `prep` and whose family name is
    /// `family`, decided once when the face is opened by reading every
    /// instruction of the two programs. The hinter's storage is charged to
    /// `budget`.
    pub(crate) fn new(
        fpgm: Option<&[u8]>,
        prep: Option<&[u8]>,
        family: Option<NameRecord<'_>>,
        budget: &Budget,
    ) -> Self {
        if family.is_some_and(is_tricky) {
            return Self::Unsupported("hinted advances of a tricky TrueType font");
        }
        // A TrueType face without bytecode is auto-hinted.
        if fpgm.is_none_or(<[u8]>::is_empty) && prep.is_none_or(|p| p.len() <= 7) {
            return Self::Auto(Autofit::new(budget.clone()));
        }
        if [fpgm, prep].into_iter().flatten().all(keeps_compatibility) {
            Self::Instructed(Bytecode::new(budget.clone()))
        } else {
            Self::Unsupported("hinted advances under a TrueType instruction control")
        }
    }
}

/// Whether a family name is one of the fonts FreeType knows to need their
/// bytecode to render at all.
fn is_tricky(name: NameRecord<'_>) -> bool {
    const NAMES: [&str; 20] = [
        "cpop",
        "DFGirl-W6-WIN-BF",
        "DFGothic-EB",
        "DFGyoSho-Lt",
        "DFHei",
        "DFHSGothic-W5",
        "DFHSMincho-W3",
        "DFHSMincho-W7",
        "DFKaiSho-SB",
        "DFKaiShu",
        "DFKai-SB",
        "DFMing",
        "DLC",
        "HuaTianKaiTi?",
        "HuaTianSongTi?",
        "Ming(for ISO10646)",
        "MingLiU",
        "MingMedium",
        "PMingLiU",
        "MingLi43",
    ];
    // The first 128 characters of the name's ASCII form are enough.
    let mut ascii = [0_u8; 128];
    let mut len = 0;
    for c in name.ascii().take(ascii.len()) {
        ascii[len] = c as u8;
        len += 1;
    }
    let mut family = &ascii[..len];
    // A PDF subset tag ("ABCDEF+") precedes the name in subsetted fonts.
    if family.len() > 7 && family[..6].iter().all(u8::is_ascii_uppercase) && family[6] == b'+' {
        family = &family[7..];
    }
    NAMES
        .iter()
        .any(|n| family.windows(n.len()).any(|w| w == n.as_bytes()))
}

/// Whether each `INSTCTRL` of a TrueType program comes right after a push
/// whose last value is a selector of 1 or 2: then the interpreter stays in
/// backward compatibility mode, where hinting never changes an advance. A
/// jump or call can still bring another selector to one, which this crate's
/// interpreter ignores.
pub(crate) fn keeps_compatibility(program: &[u8]) -> bool {
    let mut i = 0;
    let mut last = None;
    while let Some(&op) = program.get(i) {
        if op == INSTCTRL && !matches!(last, Some(1 | 2)) {
            return false;
        }
        if Push::matches(op) {
            let Some((push, mut values)) =
                Push::read(program, i, op).and_then(|push| Some((push, push.values(program)?)))
            else {
                // A short push ends the program.
                break;
            };
            last = values.next_back();
            i = push.end();
        } else {
            last = None;
            i += 1;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::keeps_compatibility;

    #[test]
    fn instruction_control_needs_a_constant_harmless_selector() {
        // PUSHB_2 1 1; INSTCTRL
        assert!(keeps_compatibility(&[0xB1, 1, 1, 0x8E]));
        // PUSHW_1 3; INSTCTRL
        assert!(!keeps_compatibility(&[0xB8, 0, 3, 0x8E]));
        // NPUSHB 2 4 3; INSTCTRL
        assert!(!keeps_compatibility(&[0x40, 2, 4, 3, 0x8E]));
        // A computed selector.
        assert!(!keeps_compatibility(&[0xB0, 1, 0x60, 0x8E]));
        assert!(keeps_compatibility(&[0x40, 200]));
    }
}
