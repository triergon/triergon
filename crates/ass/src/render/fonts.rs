//! Font selection and fallback as libass does it without a system font
//! provider: the attached and embedded fonts are matched by name, weight and
//! slant, then the default family, then the default font file; each
//! requested font keeps the faces it was given and adds one for a character
//! none of them maps, and each of its faces keeps the charmap the last such
//! lookup left it on.
//! Translated from libass 0.17.5 (see `docs/provenance.md`).

use std::collections::HashMap;
use std::sync::Arc;

use triergon_core::{Budget, BudgetVec, Bytes, Charged, Error, Reservation, Result, WorkBudget};
use triergon_font::compat::libass::{self, FaceInfo, Request, select};
use triergon_font::{Charmap, Font, GlyphId, Limits};

use super::cache::arc_bytes;
use crate::{EmbeddedFont, FontDesc, charge};

/// Faces libass keeps per requested font at most.
const MAX_FACES: usize = 10;

/// The fonts a renderer draws with, as a player configures libass without a
/// system font provider.
#[derive(Clone, Debug, Default)]
pub struct Fonts {
    /// Font files the player attaches, such as a Matroska file's attachments
    /// (`ass_add_font`), in order. Every face of each is matched by its names,
    /// before the fonts a script embeds.
    pub attached: Vec<Bytes>,
    /// The family tried when the requested one has no face for a character
    /// (`ass_set_fonts`' default family), as bytes for the font-name matcher.
    pub default_family: Option<Vec<u8>>,
    /// The font file whose first face is used when neither the requested nor
    /// the default family has one for a character (`ass_set_fonts`' default
    /// font).
    pub default_font: Option<Bytes>,
}

/// A face a requested font draws with, and libass's identity of it: a font
/// holds each face once.
///
/// libass opens a face anew for each font that adds it and looks characters
/// up through the charmap the face has selected, which a lookup can change,
/// so each font's copy keeps its own.
#[derive(Clone, Debug)]
pub(super) struct Face {
    pub(super) font: Arc<Charged<Font>>,
    pub(super) uid: u32,
    /// The selected charmap's index in [`Font::charmaps`]: the one libass
    /// selects on opening the face until a lookup leaves it on another.
    charmap: Option<usize>,
}

impl Face {
    fn new(font: Font, uid: u32, budget: &Budget) -> Result<Self> {
        let charmap = libass::text_charmap_index(&font);
        let font = Charged::try_new(budget, arc_bytes::<Charged<Font>>(), || font)?;
        Ok(Self {
            font: Arc::new(font),
            uid,
            charmap,
        })
    }

    /// The charmap the face has selected.
    pub(super) fn charmap(&self) -> Option<Charmap<'_>> {
        self.font.charmap(self.charmap?)
    }

    /// The glyph `symbol` maps to through the selected charmap, as libass
    /// looks it up ([`libass::text_lookup`]).
    fn glyph(&self, symbol: u32) -> Result<Option<GlyphId>> {
        match self.charmap() {
            Some(charmap) => Ok(libass::text_lookup(&self.font, charmap)?.glyph(symbol)),
            None => Ok(None),
        }
    }

    /// libass's last resort for a face selected for `symbol` that does not
    /// map it: each charmap is selected in turn, in FreeType's order, and
    /// `symbol` looked up through it. The face keeps the one that maps it, or
    /// the last one. A charmap is charged to `work` as it is tried.
    fn try_every_charmap(&mut self, symbol: u32, work: &mut WorkBudget) -> Result<Option<GlyphId>> {
        for (index, charmap) in self.font.charmaps().enumerate() {
            charge(work, 1)?;
            self.charmap = Some(index);
            if let Some(glyph) = libass::text_lookup(&self.font, charmap)?.glyph(symbol) {
                return Ok(Some(glyph));
            }
        }
        Ok(None)
    }
}

/// One requested font: its description and the faces it has gathered, first
/// the one selected for it, then one for each character none of the earlier
/// ones mapped.
#[derive(Debug)]
pub(super) struct RequestedFont {
    key: Key,
    faces: BudgetVec<Face>,
}

impl RequestedFont {
    pub(super) fn faces(&self) -> &[Face] {
        self.faces.as_slice()
    }

    pub(super) fn description(&self) -> FontDesc<'_> {
        FontDesc {
            family: &self.key.family,
            weight: self.key.weight,
            slant: self.key.slant,
            vertical: self.key.vertical,
        }
    }
}

/// A requested font, by an identity the [`Library`] never gives another
/// font, so what is keyed by it (outlines) cannot be taken for another font
/// once the font leaves the library.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct FontId(u64);

/// One description of a family the library was asked for: its weight, slant
/// and orientation, the font made for it (`None` when no face could be
/// found, which is remembered, as libass remembers it), and the frame it was
/// last asked for in.
#[derive(Debug)]
struct Requested {
    weight: u32,
    slant: u32,
    vertical: bool,
    font: Option<FontId>,
    used: u64,
}

impl Requested {
    fn is(&self, desc: &FontDesc<'_>) -> bool {
        self.weight == desc.weight && self.slant == desc.slant && self.vertical == desc.vertical
    }
}

/// A requested font's description: family, weight, slant and orientation.
#[derive(Debug)]
struct Key {
    family: Arc<[u8]>,
    weight: u32,
    slant: u32,
    vertical: bool,
}

/// What a selection picked: a registered face or the default font file.
#[derive(Clone, Copy, Debug)]
enum Choice {
    Registered(usize),
    Default,
}

/// The default font file, opened when first needed.
#[derive(Debug)]
enum DefaultFont {
    Unopened(Bytes),
    Opened(Face),
    None,
}

/// Bytes charged for each requested font, description and embedded registration
/// beyond the storage that charges itself and the family names, which are
/// charged by length: the map slots and handles.
const ENTRY_BYTES: usize = 128;

fn family_bytes(name: &[u8]) -> usize {
    (2 * size_of::<usize>() + name.len()).next_multiple_of(align_of::<usize>())
}

/// The faces fonts are selected from and the fonts requested so far, cut to
/// the font limit of the renderer's [`CacheLimits`](super::CacheLimits) at
/// each frame: the descriptions asked for least recently go first, never one
/// the last frame asked for. libass keeps every font it made; a font asked
/// for again after it left the library starts over from the face selected
/// for it, without the faces it had gathered for other characters.
#[derive(Debug)]
pub(super) struct Library {
    budget: Budget,
    limits: Limits,
    faces: BudgetVec<Face>,
    next_uid: u32,
    /// How many of each script's embedded fonts are registered, by the
    /// script's identity.
    embedded: HashMap<u64, usize>,
    default_family: Option<Charged<Box<[u8]>>>,
    default_font: DefaultFont,
    fonts: HashMap<FontId, RequestedFont>,
    next_font: u64,
    /// The descriptions asked for, by family name, so a lookup borrows the
    /// name it is given.
    by_family: HashMap<Arc<[u8]>, Vec<Requested>>,
    /// How many descriptions `by_family` holds.
    requested: usize,
    /// The bytes of the shared family names, including their reference counts.
    name_bytes: usize,
    /// The current frame, which descriptions are stamped with when asked for.
    frame: u64,
    charge: Reservation,
}

impl Library {
    /// Registers every face of every attached font, in order.
    pub(super) fn new(budget: &Budget, fonts: &Fonts) -> Result<Self> {
        let mut library = Self {
            budget: budget.clone(),
            limits: Limits::default(),
            faces: BudgetVec::new(budget),
            next_uid: 1,
            embedded: HashMap::new(),
            default_family: fonts
                .default_family
                .as_deref()
                .map(|name| Charged::try_new(budget, name.len(), || Box::from(name)))
                .transpose()?,
            default_font: fonts
                .default_font
                .clone()
                .map_or(DefaultFont::None, DefaultFont::Unopened),
            fonts: HashMap::new(),
            next_font: 0,
            by_family: HashMap::new(),
            requested: 0,
            name_bytes: 0,
            frame: 0,
            charge: Reservation::empty(budget),
        };
        for file in &fonts.attached {
            library.register(file)?;
        }
        Ok(library)
    }

    /// Registers the embedded fonts of `script` that are not yet, as libass
    /// does at the start of each frame. libass keeps every track's embedded
    /// fonts in the library the tracks share and registers those added since
    /// the last frame, whichever track the frame renders; here each script's
    /// are registered when a frame of it is rendered, after those of the
    /// scripts rendered before, which stay selectable as in libass.
    pub(super) fn register_embedded(&mut self, script: u64, fonts: &[EmbeddedFont]) -> Result<()> {
        let registered = self.embedded.get(&script).copied().unwrap_or(0);
        if registered >= fonts.len() {
            return Ok(());
        }
        let (faces, uid, charge) = (self.faces.len(), self.next_uid, self.charge.bytes());
        let result = (|| {
            for font in &fonts[registered..] {
                self.register(&font.data)?;
            }
            if registered == 0 {
                self.charge
                    .resize_to(self.charge.bytes().saturating_add(ENTRY_BYTES))?;
            }
            Ok(())
        })();
        if let Err(error) = result {
            self.faces.truncate(faces);
            self.next_uid = uid;
            self.charge.resize_to(charge)?;
            return Err(error);
        }
        self.embedded.insert(script, fonts.len());
        Ok(())
    }

    /// Every face of `file` that opens and has a family name.
    fn register(&mut self, file: &Bytes) -> Result<()> {
        let count = Font::face_count(file).unwrap_or(1);
        for index in 0..count {
            let font = match Font::new(file.clone(), index, &self.budget, self.limits) {
                Ok(font) => font,
                Err(error @ (Error::Allocation | Error::Backpressure(_) | Error::Limit { .. })) => {
                    return Err(error);
                }
                Err(_) => continue,
            };
            if !FaceInfo::new(&font).has_family_name() {
                continue;
            }
            let face = self.share(font)?;
            self.faces.try_push(face).map_err(|e| e.error)?;
        }
        Ok(())
    }

    fn share(&mut self, font: Font) -> Result<Face> {
        let face = Face::new(font, self.next_uid, &self.budget)?;
        self.next_uid = self.next_uid.wrapping_add(1);
        Ok(face)
    }

    fn charge_entries(&mut self) -> Result<()> {
        let entries = self.requested + self.fonts.len() + self.embedded.len();
        self.charge.resize_to(
            entries
                .saturating_mul(ENTRY_BYTES)
                .saturating_add(self.name_bytes),
        )
    }

    /// Starts a frame: cuts the fonts to `limit` descriptions, least recently
    /// asked for first, keeping those the last frame asked for.
    pub(super) fn begin_frame(&mut self, limit: usize) -> Result<()> {
        self.frame += 1;
        let excess = self.requested.saturating_sub(limit);
        if excess == 0 {
            return Ok(());
        }
        let last = self.frame - 1;
        let mut stamps = BudgetVec::new(&self.budget);
        stamps.try_reserve_exact(self.requested)?;
        for requested in self.by_family.values().flatten() {
            if requested.used < last {
                stamps.try_push(requested.used).map_err(|e| e.error)?;
            }
        }
        if stamps.is_empty() {
            return Ok(());
        }
        stamps.as_mut_slice().sort_unstable();
        // Frames stamp many descriptions alike: the oldest frames go whole.
        let oldest = stamps.as_slice()[excess.min(stamps.len()) - 1];
        let fonts = &mut self.fonts;
        let (mut removed, mut freed) = (0, 0);
        self.by_family.retain(|family, list| {
            list.retain(|requested| {
                let keep = requested.used > oldest;
                if !keep {
                    removed += 1;
                    if let Some(id) = requested.font {
                        fonts.remove(&id);
                    }
                }
                keep
            });
            if list.is_empty() {
                freed += family_bytes(family);
            }
            !list.is_empty()
        });
        self.requested -= removed;
        self.name_bytes -= freed;
        self.charge_entries()
    }

    /// The requested font for `desc`: built and given its first face on
    /// first request; `None` when no face can be found for it, which makes
    /// an event that uses it fail.
    pub(super) fn font(
        &mut self,
        desc: &FontDesc<'_>,
        work: &mut WorkBudget,
    ) -> Result<Option<FontId>> {
        let frame = self.frame;
        if let Some(requested) = self
            .by_family
            .get_mut(desc.family)
            .and_then(|list| list.iter_mut().find(|r| r.is(desc)))
        {
            requested.used = frame;
            return Ok(requested.font);
        }
        let choice = self.choose(desc, 0, work)?;
        let mut faces = BudgetVec::new(&self.budget);
        if let Some(face) = self.open(choice)? {
            faces.try_push(face).map_err(|e| e.error)?;
        }
        let has_font = !faces.is_empty();
        let family = self
            .by_family
            .get_key_value(desc.family)
            .map(|(key, _)| key);
        let names = if family.is_none() {
            family_bytes(desc.family)
        } else {
            0
        };
        let entries = ENTRY_BYTES * (1 + usize::from(has_font));
        self.charge.resize_to(
            self.charge
                .bytes()
                .saturating_add(entries)
                .saturating_add(names),
        )?;
        let family = family.cloned().unwrap_or_else(|| Arc::from(desc.family));
        let id = if has_font {
            let id = FontId(self.next_font);
            self.next_font += 1;
            let key = Key {
                family: Arc::clone(&family),
                weight: desc.weight,
                slant: desc.slant,
                vertical: desc.vertical,
            };
            self.fonts.insert(id, RequestedFont { key, faces });
            Some(id)
        } else {
            None
        };
        let requested = Requested {
            weight: desc.weight,
            slant: desc.slant,
            vertical: desc.vertical,
            font: id,
            used: frame,
        };
        self.by_family.entry(family).or_default().push(requested);
        self.name_bytes += names;
        self.requested += 1;
        Ok(id)
    }

    pub(super) fn get(&self, id: FontId) -> &RequestedFont {
        &self.fonts[&id]
    }

    /// The face and glyph of `symbol` in font `id`: the first face that maps
    /// it through the charmap it has selected, else a face selected for it
    /// and added to the font (or found there), which is tried through each of
    /// its charmaps if it does not, else glyph 0 of that face or of the first.
    ///
    /// # Errors
    ///
    /// `Unsupported` where libass would look `symbol` up in a way this crate
    /// does not: through a charmap whose codes libass converts
    /// ([`libass::text_lookup`]).
    pub(super) fn glyph(
        &mut self,
        id: FontId,
        symbol: u32,
        work: &mut WorkBudget,
    ) -> Result<(usize, GlyphId)> {
        if symbol < 0x20 {
            return Ok((0, GlyphId(0)));
        }
        let font = &self.fonts[&id];
        // Each face the font has gathered is tried.
        charge(work, font.faces.len())?;
        for (index, face) in font.faces().iter().enumerate() {
            if let Some(glyph) = face.glyph(symbol)? {
                return Ok((index, glyph));
            }
        }
        if font.faces.len() == MAX_FACES {
            return Ok((0, GlyphId(0)));
        }
        let choice = self.choose(&font.description(), symbol, work)?;
        let Some(face) = self.open(choice)? else {
            return Ok((0, GlyphId(0)));
        };
        let Some(font) = self.fonts.get_mut(&id) else {
            return Ok((0, GlyphId(0)));
        };
        let index = if let Some(index) = font.faces().iter().position(|f| f.uid == face.uid) {
            index
        } else {
            font.faces.try_push(face).map_err(|e| e.error)?;
            font.faces.len() - 1
        };
        let face = &mut font.faces[index];
        let glyph = match face.glyph(symbol)? {
            Some(glyph) => Some(glyph),
            None => face.try_every_charmap(symbol, work)?,
        };
        Ok((index, glyph.unwrap_or(GlyphId(0))))
    }

    fn open(&mut self, choice: Option<Choice>) -> Result<Option<Face>> {
        match choice {
            Some(Choice::Registered(index)) => Ok(Some(self.faces[index].clone())),
            Some(Choice::Default) => self.default_face(),
            None => Ok(None),
        }
    }

    /// The requested family, then the default family, each for a face that
    /// maps `code`, then the default font file.
    fn choose(
        &self,
        desc: &FontDesc<'_>,
        code: u32,
        work: &mut WorkBudget,
    ) -> Result<Option<Choice>> {
        charge(work, self.faces.len().saturating_mul(2))?;
        let character = (code != 0).then_some(code);
        // What matching reads of a face is three fields of the parsed font, so
        // each search reads them as it reaches the face, without storage.
        let infos = || self.faces.iter().map(|face| FaceInfo::new(&face.font));
        let by_family = |family: &[u8]| {
            let family = std::str::from_utf8(family).ok()?;
            let request = Request {
                family,
                weight: desc.weight,
                slant: desc.slant,
                character,
            };
            select(infos(), &request).map(Choice::Registered)
        };
        let requested = (!desc.family.is_empty())
            .then(|| by_family(desc.family))
            .flatten();
        let default = matches!(
            self.default_font,
            DefaultFont::Unopened(_) | DefaultFont::Opened(_)
        );
        Ok(requested
            .or_else(|| {
                self.default_family
                    .as_ref()
                    .and_then(|name| by_family(name))
            })
            .or_else(|| default.then_some(Choice::Default)))
    }

    /// The default font file's first face, opened once; `None` when it does
    /// not open.
    fn default_face(&mut self) -> Result<Option<Face>> {
        if let DefaultFont::Unopened(file) = &self.default_font {
            self.default_font = match Font::new(file.clone(), 0, &self.budget, self.limits) {
                Ok(font) => DefaultFont::Opened(self.share(font)?),
                Err(error @ (Error::Allocation | Error::Backpressure(_) | Error::Limit { .. })) => {
                    return Err(error);
                }
                Err(_) => DefaultFont::None,
            };
        }
        match &self.default_font {
            DefaultFont::Opened(face) => Ok(Some(face.clone())),
            _ => Ok(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Fonts, Library};
    use triergon_core::Budget;

    #[test]
    fn the_default_family_is_reserved_before_copying() {
        let fonts = Fonts {
            default_family: Some(b"Arial".to_vec()),
            ..Fonts::default()
        };
        let control = Budget::control_storage_bytes();
        let budget = Budget::new(control + 4).unwrap();
        assert!(Library::new(&budget, &fonts).is_err());
        let budget = Budget::new(control + 5).unwrap();
        let library = Library::new(&budget, &fonts).unwrap();
        assert_eq!(budget.used(), control + 5);
        drop(library);
        assert_eq!(budget.used(), control);
    }

    #[test]
    fn the_default_face_is_unopened_when_its_shared_storage_is_refused() {
        let (probe, data) = super::super::font_fixture::bytes(&super::super::font_fixture::font(
            b"\0\x01\0\0",
            &super::super::font_fixture::truetype_tables(400, 0x40, "Face", "Regular"),
        ));
        let with_input = probe.used();
        let font = super::Font::new(data.clone(), 0, &probe, super::Limits::default()).unwrap();
        let budget =
            Budget::new(Budget::control_storage_bytes() + probe.peak() - with_input).unwrap();
        drop(font);
        let fonts = Fonts {
            default_font: Some(data),
            ..Fonts::default()
        };
        let mut library = Library::new(&budget, &fonts).unwrap();
        let desc = crate::FontDesc {
            family: b"",
            vertical: false,
            weight: 400,
            slant: 0,
        };
        assert!(
            library
                .font(&desc, &mut triergon_core::WorkBudget::new(64))
                .is_err()
        );
        assert!(matches!(
            library.default_font,
            super::DefaultFont::Unopened(_)
        ));
        assert_eq!(budget.used(), Budget::control_storage_bytes());
    }

    #[test]
    fn a_refused_font_request_is_never_cached() {
        let budget = Budget::new(4096).unwrap();
        let mut library = Library::new(&budget, &Fonts::default()).unwrap();
        let desc = crate::FontDesc {
            family: b"Arial",
            vertical: false,
            weight: 400,
            slant: 0,
        };
        let blocker = budget.reserve(budget.available()).unwrap();
        let mut work = triergon_core::WorkBudget::new(4096);
        assert!(library.font(&desc, &mut work).is_err());
        assert!(!library.by_family.contains_key(desc.family));
        drop(blocker);
        let previous = budget.used();
        assert_eq!(library.font(&desc, &mut work), Ok(None));
        assert!(budget.used() > previous);
    }

    #[test]
    fn refused_embedded_registration_can_be_retried() {
        let budget = Budget::new(4096).unwrap();
        let mut library = Library::new(&budget, &Fonts::default()).unwrap();
        let bytes = triergon_core::Bytes::copy_from_slice(&budget, b"Invalid").unwrap();
        let fonts = [crate::EmbeddedFont {
            name: bytes.clone(),
            data: bytes,
        }];
        let blocker = budget.reserve(budget.available()).unwrap();
        assert!(library.register_embedded(5, &fonts).is_err());
        assert!(!library.embedded.contains_key(&5));

        drop(blocker);
        let previous = budget.used();
        library.register_embedded(5, &fonts).unwrap();
        assert_eq!(library.embedded.get(&5), Some(&1));
        assert!(budget.used() > previous);
    }

    #[test]
    fn without_fonts_nothing_is_selected() {
        let budget = Budget::new(1 << 20).unwrap();
        let mut library = Library::new(&budget, &Fonts::default()).unwrap();
        let desc = crate::FontDesc {
            family: b"Arial",
            vertical: false,
            weight: 400,
            slant: 0,
        };
        let mut work = triergon_core::WorkBudget::new(1 << 20);
        assert_eq!(library.font(&desc, &mut work), Ok(None));
        // The failure is remembered.
        assert_eq!(library.font(&desc, &mut work), Ok(None));
    }

    #[test]
    fn names_are_charged_and_the_least_recent_leave() {
        let budget = Budget::new(16 << 20).unwrap();
        let mut library = Library::new(&budget, &Fonts::default()).unwrap();
        let mut work = triergon_core::WorkBudget::new(1 << 20);
        let empty = budget.used();
        let names: Vec<Vec<u8>> = (0..20).map(|i| format!("{i:04000}").into_bytes()).collect();
        let desc = |family| crate::FontDesc {
            family,
            vertical: false,
            weight: 400,
            slant: 0,
        };
        for (frame, name) in names.iter().enumerate() {
            library.begin_frame(4).unwrap();
            // Each frame asks for a new name and the one before it again.
            library.font(&desc(name), &mut work).unwrap();
            if frame > 0 {
                library.font(&desc(&names[frame - 1]), &mut work).unwrap();
            }
            assert!(library.requested <= 5, "{}", library.requested);
            // The names are charged by length.
            assert!(budget.used() >= empty + library.requested * 4000);
        }
        // The last frame's names stay; the oldest went.
        let kept = |library: &Library, name: &[u8]| library.by_family.contains_key(name);
        assert!(kept(&library, &names[19]) && kept(&library, &names[18]));
        assert!(!kept(&library, &names[0]));
        // With no room, only what the last frame asked for stays.
        library.begin_frame(0).unwrap();
        assert!(kept(&library, &names[19]) && kept(&library, &names[18]));
        assert!(!kept(&library, &names[17]));
    }
}
