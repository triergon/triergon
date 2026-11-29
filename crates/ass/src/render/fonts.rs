//! Font selection and fallback as libass does it without a system font
//! provider: the attached and embedded fonts are matched by name, weight and
//! slant, then the default family, then the default font file; each
//! requested font keeps the faces it was given and adds one for a character
//! none of them maps, and each of its faces keeps the charmap the last such
//! lookup left it on.
//! Translated from libass 0.17.5 (see `docs/provenance.md`).

use std::hash::{BuildHasher, RandomState};
use std::sync::Arc;

use triergon_core::{Budget, BudgetVec, Bytes, Charged, Error, Result, WorkBudget};
use triergon_font::compat::libass::{self, FaceInfo, Request, select};
use triergon_font::{Charmap, Font, GlyphId, Limits};

use super::cache::{Table, arc_bytes};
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
    family: Bytes,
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

#[derive(Debug)]
struct Family {
    name: Bytes,
    requests: BudgetVec<Requested>,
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
    embedded: Table<(u64, usize)>,
    default_family: Option<Charged<Box<[u8]>>>,
    default_font: DefaultFont,
    fonts: Table<(FontId, RequestedFont)>,
    next_font: u64,
    /// The descriptions asked for, by family name, so a lookup borrows the
    /// name it is given.
    by_family: Table<Family>,
    family_hasher: RandomState,
    /// How many descriptions `by_family` holds.
    requested: usize,
    /// The current frame, which descriptions are stamped with when asked for.
    frame: u64,
}

impl Library {
    /// Registers every face of every attached font, in order.
    pub(super) fn new(budget: &Budget, fonts: &Fonts) -> Result<Self> {
        let mut library = Self {
            budget: budget.clone(),
            limits: Limits::default(),
            faces: BudgetVec::new(budget),
            next_uid: 1,
            embedded: Table::new(budget),
            default_family: fonts
                .default_family
                .as_deref()
                .map(|name| Charged::try_new(budget, name.len(), || Box::from(name)))
                .transpose()?,
            default_font: fonts
                .default_font
                .clone()
                .map_or(DefaultFont::None, DefaultFont::Unopened),
            fonts: Table::new(budget),
            next_font: 0,
            by_family: Table::new(budget),
            family_hasher: RandomState::new(),
            requested: 0,
            frame: 0,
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
        let progress = |entry: &(u64, usize)| entry.0 == script;
        let registered = self
            .embedded
            .get(script, progress)
            .map_or(0, |entry| entry.1);
        if registered >= fonts.len() {
            return Ok(());
        }
        let (faces, uid) = (self.faces.len(), self.next_uid);
        let result = (|| {
            for font in &fonts[registered..] {
                self.register(&font.data)?;
            }
            if registered == 0 {
                self.embedded.reserve()?;
            }
            Ok(())
        })();
        if let Err(error) = result {
            self.faces.truncate(faces);
            self.next_uid = uid;
            return Err(error);
        }
        if let Some(entry) = self.embedded.get_mut(script, progress) {
            entry.1 = fonts.len();
        } else {
            self.embedded.insert(script, (script, fonts.len()));
        }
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
        for requested in self
            .by_family
            .values()
            .flat_map(|family| family.requests.iter())
        {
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
        self.by_family.retain(|family| {
            let mut kept = 0;
            for at in 0..family.requests.len() {
                let requested = &family.requests[at];
                if requested.used > oldest {
                    family.requests.swap(kept, at);
                    kept += 1;
                } else if let Some(id) = requested.font {
                    fonts.remove(id.0, |entry| entry.0 == id);
                }
            }
            self.requested -= family.requests.len() - kept;
            family.requests.truncate(kept);
            kept != 0
        });
        Ok(())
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
        let hash = self.family_hasher.hash_one(desc.family);
        let matches = |family: &Family| family.name.as_ref() == desc.family;
        if let Some(requested) = self
            .by_family
            .get_mut(hash, matches)
            .and_then(|family| family.requests.iter_mut().find(|r| r.is(desc)))
        {
            requested.used = frame;
            return Ok(requested.font);
        }
        let choice = self.choose(desc, 0, work)?;
        let mut faces = BudgetVec::new(&self.budget);
        if let Some(face) = self.open(choice)? {
            faces.try_push(face).map_err(|e| e.error)?;
        }
        let id = if faces.is_empty() {
            None
        } else {
            self.fonts.reserve()?;
            Some(FontId(self.next_font))
        };
        let requested = Requested {
            weight: desc.weight,
            slant: desc.slant,
            vertical: desc.vertical,
            font: id,
            used: frame,
        };
        let name = if let Some(family) = self.by_family.get_mut(hash, matches) {
            family.requests.try_push(requested).map_err(|e| e.error)?;
            family.name.clone()
        } else {
            let name = Bytes::copy_from_slice(&self.budget, desc.family)?;
            let mut requests = BudgetVec::new(&self.budget);
            requests.try_push(requested).map_err(|e| e.error)?;
            self.by_family.reserve()?;
            self.by_family.insert(
                hash,
                Family {
                    name: name.clone(),
                    requests,
                },
            );
            name
        };
        if let Some(id) = id {
            let key = Key {
                family: name,
                weight: desc.weight,
                slant: desc.slant,
                vertical: desc.vertical,
            };
            self.fonts.insert(id.0, (id, RequestedFont { key, faces }));
            self.next_font += 1;
        }
        self.requested += 1;
        Ok(id)
    }

    pub(super) fn get(&self, id: FontId) -> &RequestedFont {
        match self.fonts.get(id.0, |entry| entry.0 == id) {
            Some((_, font)) => font,
            None => unreachable!("a requested font id from the current frame"),
        }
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
        let font = self.get(id);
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
        let Some((_, font)) = self.fonts.get_mut(id.0, |entry| entry.0 == id) else {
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
    use super::{Family, Fonts, Library};
    use std::hash::BuildHasher;
    use triergon_core::Budget;

    fn has_family(library: &Library, name: &[u8]) -> bool {
        let hash = library.family_hasher.hash_one(name);
        library
            .by_family
            .get(hash, |family: &Family| family.name.as_ref() == name)
            .is_some()
    }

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
        assert!(!has_family(&library, desc.family));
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
        assert!(library.embedded.get(5, |entry| entry.0 == 5).is_none());

        drop(blocker);
        let previous = budget.used();
        library.register_embedded(5, &fonts).unwrap();
        assert_eq!(library.embedded.get(5, |entry| entry.0 == 5), Some(&(5, 1)));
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
    fn evicted_families_leave_their_cached_buckets_charged() {
        let budget = Budget::new(1 << 20).unwrap();
        let empty = budget.used();
        let mut library = Library::new(&budget, &Fonts::default()).unwrap();
        let desc = crate::FontDesc {
            family: b"Arial",
            vertical: false,
            weight: 400,
            slant: 0,
        };
        library
            .font(&desc, &mut triergon_core::WorkBudget::new(64))
            .unwrap();
        library.begin_frame(0).unwrap();
        library.begin_frame(0).unwrap();
        assert_eq!(library.requested, 0);
        assert!(budget.used() > empty);
        drop(library);
        assert_eq!(budget.used(), empty);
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
        assert!(has_family(&library, &names[19]) && has_family(&library, &names[18]));
        assert!(!has_family(&library, &names[0]));
        // With no room, only what the last frame asked for stays.
        library.begin_frame(0).unwrap();
        assert!(has_family(&library, &names[19]) && has_family(&library, &names[18]));
        assert!(!has_family(&library, &names[17]));
    }
}
