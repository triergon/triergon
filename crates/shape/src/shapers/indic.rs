//! The Indic scripts (Bengali, Devanagari, Gujarati, Gurmukhi, Kannada,
//! Malayalam, Oriya, Tamil, Telugu): syllables, reordering into visual order
//! around the base consonant, reph and pre-base forms, as HarfBuzz's Indic
//! shaper does it for both the old (`deva`) and new (`dev2`) OpenType script
//! specifications.
//! Translated from HarfBuzz 14.6.0 (see `docs/provenance.md`).

mod initial;
mod last;

use super::Pause;
use super::syllabic::{
    self, ANY, DottedCircle, Machine, for_each_syllable, indic_category as category,
    indic_position as position, indic_set_position as set_position, syllable_type,
};
use crate::buffer::{Buffer, Info, ShaperProps};
use crate::face::Face;
use crate::metrics::Scaled;
use crate::ot::would_apply::would_substitute;
use crate::plan::{Builder, FeatureFlags, LookupMap, Plan};
use crate::tag::Script;
use crate::unicode::{self, IndicCategory as Cat, IndicPosition as Pos};
use initial::initial_reordering;
use last::final_reordering;
use triergon_core::{Result, WorkBudget};

/// How reph is written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RephMode {
    /// An initial Ra and halant.
    Implicit,
    /// An initial Ra, halant and ZWJ.
    Explicit,
    /// A repha character in logical order.
    Logical,
}

/// What each script does differently.
#[derive(Clone, Copy, Debug)]
struct Config {
    /// Whether the script has an old-specification OpenType tag (`deva`) besides
    /// the new one (`dev2`).
    has_old_spec: bool,
    virama: u32,
    /// Where reph goes: after main, before or after sub-base forms, or before or
    /// after post-base forms.
    reph_position: Pos,
    reph_mode: RephMode,
    /// Whether below-base forms apply before the base too.
    below_forms_before_base: bool,
}

impl Config {
    fn of(script: Script) -> Self {
        let (virama, reph_position, reph_mode) = match &script.to_bytes() {
            b"Deva" => (0x094D, Pos::BeforePost, RephMode::Implicit),
            b"Beng" => (0x09CD, Pos::AfterSub, RephMode::Implicit),
            b"Guru" => (0x0A4D, Pos::BeforeSub, RephMode::Implicit),
            b"Gujr" => (0x0ACD, Pos::BeforePost, RephMode::Implicit),
            b"Orya" => (0x0B4D, Pos::AfterMain, RephMode::Implicit),
            b"Taml" => (0x0BCD, Pos::AfterPost, RephMode::Implicit),
            b"Telu" => (0x0C4D, Pos::AfterPost, RephMode::Explicit),
            b"Knda" => (0x0CCD, Pos::AfterPost, RephMode::Implicit),
            b"Mlym" => (0x0D4D, Pos::AfterMain, RephMode::Logical),
            _ => {
                return Self {
                    has_old_spec: false,
                    virama: 0,
                    reph_position: Pos::BeforePost,
                    reph_mode: RephMode::Implicit,
                    below_forms_before_base: true,
                };
            }
        };
        Self {
            has_old_spec: true,
            virama,
            reph_position,
            reph_mode,
            below_forms_before_base: !matches!(&script.to_bytes(), b"Telu" | b"Knda"),
        }
    }
}

/// The features applied one at a time between the reorderings, then those
/// applied together after the final one, all within syllables; each with
/// whether it applies to every glyph (the others go where the reorderings put
/// their masks).
const FEATURES: [(&[u8; 4], bool); 17] = [
    (b"nukt", true),
    (b"akhn", true),
    (b"rphf", false),
    (b"rkrf", true),
    (b"pref", false),
    (b"blwf", false),
    (b"abvf", false),
    (b"half", false),
    (b"pstf", false),
    (b"vatu", true),
    (b"cjct", true),
    (b"init", false),
    (b"pres", true),
    (b"abvs", true),
    (b"blws", true),
    (b"psts", true),
    (b"haln", true),
];
const BASIC_FEATURES: usize = 11;

/// The masks of the features the reorderings give to some glyphs only.
#[derive(Clone, Copy, Debug)]
struct Masks {
    rphf: u32,
    pref: u32,
    blwf: u32,
    abvf: u32,
    half: u32,
    pstf: u32,
    init: u32,
}

impl Masks {
    fn of(plan: &Plan) -> Self {
        Self {
            rphf: plan.one_mask(b"rphf"),
            pref: plan.one_mask(b"pref"),
            blwf: plan.one_mask(b"blwf"),
            abvf: plan.one_mask(b"abvf"),
            half: plan.one_mask(b"half"),
            pstf: plan.one_mask(b"pstf"),
            init: plan.one_mask(b"init"),
        }
    }
}

/// The steps this shaper takes between lookup stages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    /// Finds the syllables.
    SetupSyllables,
    /// Puts each syllable in visual order before the basic forms.
    InitialReordering,
    /// Moves reph, pre-base forms and left matras after the basic forms.
    FinalReordering,
}

pub(super) fn collect_features(b: &mut Builder<'_>) {
    let per_syllable = |global| FeatureFlags {
        global,
        manual_zwnj: true,
        manual_zwj: true,
        per_syllable: true,
        ..FeatureFlags::NONE
    };
    b.add_gsub_pause(Some(Pause::Indic(Step::SetupSyllables)));
    let early = FeatureFlags {
        per_syllable: true,
        ..FeatureFlags::GLOBAL
    };
    b.add_feature(b"locl", early, 1);
    b.add_feature(b"ccmp", early, 1);
    b.add_gsub_pause(Some(Pause::Indic(Step::InitialReordering)));
    for &(tag, global) in &FEATURES[..BASIC_FEATURES] {
        b.add_feature(tag, per_syllable(global), 1);
        b.add_gsub_pause(None);
    }
    b.add_gsub_pause(Some(Pause::Indic(Step::FinalReordering)));
    for &(tag, global) in &FEATURES[BASIC_FEATURES..] {
        b.add_feature(tag, per_syllable(global), 1);
    }
}

pub(super) fn override_features(b: &mut Builder<'_>) {
    b.disable_feature(b"liga");
    // Syllables are not needed after this.
    b.add_gsub_pause(None);
}

/// The syllable types, in the order of the grammar's rules.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum Syllable {
    Consonant,
    Vowel,
    Standalone,
    Symbol,
    Broken,
    NonIndic,
}

/// The syllable grammar, from the OpenType Indic script specifications as
/// HarfBuzz refines them.
mod grammar {
    use super::super::syllabic::{Expr, class};
    use super::Cat;
    use Expr::{Alt, Opt, Seq, Star};

    pub(super) const C: Expr = class(&[Cat::C as u8, Cat::Ra as u8]);
    const N: Expr = class(&[Cat::N as u8]);
    const H: Expr = class(&[Cat::H as u8]);
    const ZWJ: Expr = class(&[Cat::Zwj as u8]);
    const ZWNJ: Expr = class(&[Cat::Zwnj as u8]);
    const RS: Expr = class(&[Cat::RS as u8]);
    const V: Expr = class(&[Cat::V as u8]);
    const M: Expr = class(&[Cat::M as u8]);
    const MPST: Expr = class(&[Cat::MPst as u8]);
    const CM: Expr = class(&[Cat::CM as u8]);
    pub(super) const A: Expr = class(&[Cat::A as u8]);
    pub(super) const SM: Expr = class(&[Cat::SM as u8, Cat::SMPst as u8]);
    pub(super) const SMPST: Expr = class(&[Cat::SMPst as u8]);
    const REPHA: Expr = class(&[Cat::Repha as u8]);
    const CS: Expr = class(&[Cat::CS as u8]);
    const PLACEHOLDER: Expr = class(&[Cat::Placeholder as u8]);
    const DOTTED_CIRCLE: Expr = class(&[Cat::DottedCircle as u8]);
    const SYMBOL: Expr = class(&[Cat::Symbol as u8]);
    const JOINER: Expr = class(&[Cat::Zwj as u8, Cat::Zwnj as u8]);
    const RA: Expr = class(&[Cat::Ra as u8]);

    /// Consonant modifiers: an optional register shifter, then nuktas.
    const MODIFIERS: Expr = Seq(&[Opt(&Seq(&[Opt(&ZWNJ), RS])), Opt(&Seq(&[N, Opt(&N)]))]);
    const REPH: Expr = Alt(&[Seq(&[RA, H]), REPHA]);
    const CONSONANT: Expr = Seq(&[C, Opt(&ZWJ), Opt(&MODIFIERS)]);
    const SYMBOL_GROUP: Expr = Seq(&[SYMBOL, Opt(&N)]);
    const MATRA_GROUP: Expr = Seq(&[
        Star(&JOINER),
        Alt(&[M, Seq(&[Opt(&SM), MPST])]),
        Opt(&N),
        Opt(&H),
    ]);
    const SYLLABLE_TAIL: Expr = Seq(&[
        Opt(&Seq(&[Opt(&JOINER), SM, Opt(&SM), Opt(&ZWNJ)])),
        Star(&A),
    ]);
    const HALANT_GROUP: Expr = Seq(&[Opt(&JOINER), H, Opt(&Seq(&[ZWJ, Opt(&N)]))]);
    const FINAL_HALANT_GROUP: Expr = Alt(&[HALANT_GROUP, Seq(&[H, ZWNJ])]);
    const COMPLEX_TAIL: Expr = Seq(&[
        Star(&Seq(&[HALANT_GROUP, CONSONANT])),
        Opt(&CM),
        Alt(&[FINAL_HALANT_GROUP, Star(&MATRA_GROUP)]),
        SYLLABLE_TAIL,
    ]);

    pub(super) const CONSONANT_SYLLABLE: Expr =
        Seq(&[Opt(&Alt(&[REPHA, CS])), CONSONANT, COMPLEX_TAIL]);
    pub(super) const VOWEL_SYLLABLE: Expr =
        Seq(&[Opt(&REPH), V, Opt(&MODIFIERS), Alt(&[ZWJ, COMPLEX_TAIL])]);
    pub(super) const STANDALONE_CLUSTER: Expr = Seq(&[
        Alt(&[
            Seq(&[Opt(&Alt(&[REPHA, CS])), PLACEHOLDER]),
            Seq(&[Opt(&REPH), DOTTED_CIRCLE]),
        ]),
        Opt(&MODIFIERS),
        COMPLEX_TAIL,
    ]);
    pub(super) const SYMBOL_CLUSTER: Expr = Seq(&[SYMBOL_GROUP, SYLLABLE_TAIL]);
    pub(super) const BROKEN_CLUSTER: Expr = Seq(&[Opt(&REPH), Opt(&MODIFIERS), COMPLEX_TAIL]);
}

/// The scanner: its rules and the syllable type each finds.
static MACHINE: Machine = Machine::new(&[
    (grammar::CONSONANT_SYLLABLE, Syllable::Consonant as u8),
    (grammar::VOWEL_SYLLABLE, Syllable::Vowel as u8),
    (grammar::STANDALONE_CLUSTER, Syllable::Standalone as u8),
    (grammar::SYMBOL_CLUSTER, Syllable::Symbol as u8),
    (grammar::SMPST, Syllable::NonIndic as u8),
    (grammar::BROKEN_CLUSTER, Syllable::Broken as u8),
    (ANY, Syllable::NonIndic as u8),
]);

/// Whether the glyph is of one of `categories` and has not ligated (after
/// which its category says nothing).
fn is_one_of(info: &Info, categories: &[Cat]) -> bool {
    !info.ligated() && categories.contains(&category(info))
}

/// Consonants, with vowels and placeholders, which take a syllable's base the
/// same way.
fn is_consonant(info: &Info) -> bool {
    is_one_of(
        info,
        &[
            Cat::C,
            Cat::CS,
            Cat::Ra,
            Cat::CM,
            Cat::V,
            Cat::Placeholder,
            Cat::DottedCircle,
        ],
    )
}

fn is_joiner(info: &Info) -> bool {
    is_one_of(info, &[Cat::Zwj, Cat::Zwnj])
}

fn is_halant(info: &Info) -> bool {
    is_one_of(info, &[Cat::H])
}

fn ligated_and_didnt_multiply(info: &Info) -> bool {
    info.ligated() && !info.multiplied()
}

/// Gives every character its Indic category and position.
pub(super) fn setup_masks(buffer: &mut Buffer) {
    for info in buffer.infos_mut() {
        let (category, position) = unicode::indic_properties(info.glyph);
        info.shaper = ShaperProps::Indic(category, position);
    }
}

/// What the reorderings need from the plan and the face.
struct IndicPlan<'a, 'f> {
    face: &'a Face<'f>,
    script: Script,
    config: Config,
    /// Whether the font uses the old specification (`deva` rather than `dev2`).
    old_spec: bool,
    masks: Masks,
    /// Whether the forms below need no context in the font to substitute.
    zero_context: bool,
    rphf: &'a [LookupMap],
    pref: &'a [LookupMap],
    blwf: &'a [LookupMap],
    pstf: &'a [LookupMap],
    vatu: &'a [LookupMap],
}

impl<'a, 'f> IndicPlan<'a, 'f> {
    fn new(plan: &'a Plan, face: &'a Face<'f>) -> Self {
        let script = plan.script;
        let config = Config::of(script);
        let old_spec = config.has_old_spec
            && plan.chosen_script[0].is_none_or(|tag| tag.to_u32().to_be_bytes()[3] != b'2');
        Self {
            face,
            script,
            config,
            old_spec,
            masks: Masks::of(plan),
            zero_context: !old_spec && &script.to_bytes() != b"Mlym",
            rphf: plan.gsub_stage_lookups(b"rphf"),
            pref: plan.gsub_stage_lookups(b"pref"),
            blwf: plan.gsub_stage_lookups(b"blwf"),
            pstf: plan.gsub_stage_lookups(b"pstf"),
            vatu: plan.gsub_stage_lookups(b"vatu"),
        }
    }

    fn is(&self, script: &[u8; 4]) -> bool {
        &self.script.to_bytes() == script
    }

    /// Whether one of `lookups` would substitute `glyphs`, charged to `work`.
    fn would_substitute(
        &self,
        lookups: &[LookupMap],
        glyphs: &[u32],
        work: &mut WorkBudget,
    ) -> Result<bool> {
        for lookup in lookups {
            let gsub = &self.face.gsub;
            if would_substitute(
                gsub,
                lookup.index,
                &lookup.digest,
                glyphs,
                self.zero_context,
                work,
            )? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Where a consonant's form goes, by the forms the font has for it with a
    /// virama on either side (fonts copied from the old specification put the
    /// virama after).
    fn consonant_position(
        &self,
        consonant: u32,
        virama: u32,
        work: &mut WorkBudget,
    ) -> Result<Pos> {
        let glyphs = [virama, consonant, virama];
        let mut either = |lookups| -> Result<bool> {
            Ok(self.would_substitute(lookups, &glyphs[..2], work)?
                || self.would_substitute(lookups, &glyphs[1..], work)?)
        };
        Ok(if either(self.blwf)? || either(self.vatu)? {
            Pos::BelowC
        } else if either(self.pstf)? || either(self.pref)? {
            Pos::PostC
        } else {
            Pos::BaseC
        })
    }
}

pub(super) fn pause(
    step: Step,
    plan: &Plan,
    face: &Face<'_>,
    buffer: &mut Buffer,
    font: &Scaled<'_>,
) -> Result<()> {
    let indic = IndicPlan::new(plan, face);
    match step {
        Step::SetupSyllables => {
            syllabic::find_syllables(&MACHINE, buffer, |_, _| false)?;
        }
        Step::InitialReordering => {
            let virama = virama_glyph(&indic, font);
            if virama != 0 {
                let (infos, work) = buffer.infos_and_work();
                for info in infos {
                    if position(info) == Pos::BaseC {
                        let position = indic.consonant_position(info.glyph, virama, work)?;
                        set_position(info, position);
                    }
                }
            }
            let circle = DottedCircle {
                broken: Syllable::Broken as u8,
                shaper: ShaperProps::Indic(Cat::DottedCircle, Pos::End),
                after: Some(Cat::Repha as u8),
            };
            syllabic::insert_dotted_circles(buffer, font, circle)?;
            for_each_syllable(buffer, |buffer, range| {
                let kind = syllable_type(&buffer.infos()[range.start]);
                if kind == Syllable::Symbol as u8 || kind == Syllable::NonIndic as u8 {
                    return Ok(());
                }
                initial_reordering(&indic, buffer, range)
            })?;
        }
        Step::FinalReordering => {
            let virama = virama_glyph(&indic, font);
            for_each_syllable(buffer, |buffer, range| {
                final_reordering(&indic, buffer, range, virama)
            })?;
        }
    }
    Ok(())
}

/// The glyph of the script's virama, zero if it has none or the font lacks it.
fn virama_glyph(indic: &IndicPlan<'_, '_>, font: &Scaled<'_>) -> u32 {
    if indic.config.virama == 0 {
        return 0;
    }
    font.glyph(indic.config.virama).unwrap_or(0)
}

/// Indic decomposition: Unicode's, except for letters fonts expect whole.
pub(super) fn decompose(ab: u32) -> Option<(u32, u32)> {
    match ab {
        // Devanagari RRA, Bengali RRA and RHA, Tamil AU.
        0x0931 | 0x09DC | 0x09DD | 0x0B94 => None,
        _ => unicode::code_point::decompose(ab),
    }
}

/// Indic composition: Unicode's, but never of a mark with what follows (split
/// matras stay split), and Bengali YYA despite its composition exclusion.
pub(super) fn compose(a: u32, b: u32) -> Option<u32> {
    if unicode::code_point::general_category(a).is_mark() {
        return None;
    }
    if (a, b) == (0x09AF, 0x09BC) {
        return Some(0x09DF);
    }
    unicode::code_point::compose(a, b)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(text: &[Cat]) -> Vec<(usize, Syllable)> {
        const ALL: [Syllable; 6] = [
            Syllable::Consonant,
            Syllable::Vowel,
            Syllable::Standalone,
            Syllable::Symbol,
            Syllable::Broken,
            Syllable::NonIndic,
        ];
        super::super::testing::syllables(&MACHINE, text, |category| category as u8, &ALL)
    }

    #[test]
    fn syllables_follow_the_grammar() {
        use Cat::*;
        // Ka, virama, Ssa, vowel sign I: one consonant syllable.
        assert_eq!(kinds(&[C, H, C, M]), [(4, Syllable::Consonant)]);
        // Ra, virama, Ka, anusvara.
        assert_eq!(kinds(&[Ra, H, C, SM]), [(4, Syllable::Consonant)]);
        // A matra alone is broken; a ZWNJ after a halant ends the syllable.
        assert_eq!(
            kinds(&[M, C, H, Zwnj, C]),
            [
                (1, Syllable::Broken),
                (3, Syllable::Consonant),
                (1, Syllable::Consonant)
            ]
        );
        // Independent vowel with a nukta, then a symbol with a tail.
        assert_eq!(
            kinds(&[V, N, Symbol, SM]),
            [(2, Syllable::Vowel), (2, Syllable::Symbol)]
        );
        assert_eq!(
            kinds(&[X, SMPst]),
            [(1, Syllable::NonIndic), (1, Syllable::NonIndic)]
        );
        assert_eq!(
            kinds(&[DottedCircle, M, Placeholder]),
            [(2, Syllable::Standalone), (1, Syllable::Standalone)]
        );
    }

    #[test]
    fn configs_match_the_scripts() {
        let telugu = Config::of(Script::from_code(*b"Telu"));
        assert_eq!(telugu.reph_mode, RephMode::Explicit);
        assert!(!telugu.below_forms_before_base);
        assert_eq!(
            Config::of(Script::from_code(*b"Mlym")).reph_mode,
            RephMode::Logical
        );
        assert!(!Config::of(Script::from_code(*b"Latn")).has_old_spec);
    }

    #[test]
    fn decomposition_keeps_whole_letters() {
        assert_eq!(decompose(0x0931), None);
        assert_eq!(decompose(0x0929), Some((0x0928, 0x093C)));
        assert_eq!(compose(0x09AF, 0x09BC), Some(0x09DF));
        assert_eq!(compose(0x093F, 0x0902), None);
    }
}
