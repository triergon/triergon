//! The decoder options and the pages they select.
use crate::dvb::Service;

/// When a region's palette is replaced by the automatic one (`compute_clut`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AutomaticPalette {
    /// Never: regions keep their CLUT, or the default CLUT.
    Never,
    /// For regions whose CLUT was never defined (`compute_clut` −1).
    #[default]
    WithoutClut,
    /// For every region.
    Always,
    /// For regions whose CLUT was never defined, computed when such a region
    /// is first presented and kept while the region lasts: drawing, filling,
    /// resizing or changing its depth leaves the palette as it was, and only
    /// a new epoch (an acquisition point or a mode change) starts it afresh
    /// (`compute_clut` −2).
    WithoutClutOnce,
}

/// The decoder options that change its output.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Options {
    /// Present each display set at the next page composition, ending where
    /// that one starts (`compute_edt`).
    pub end_from_next: bool,
    /// When regions take the automatic palette (`compute_clut`).
    pub automatic_palette: AutomaticPalette,
    /// Decode only the composition and ancillary pages of this service of the
    /// stream configuration, or of its first service when it has fewer
    /// (`dvb_substream`). `None` decodes every page.
    pub service: Option<usize>,
}

/// The pages whose segments are decoded.
#[derive(Clone, Copy, Debug)]
pub(super) enum Pages {
    All,
    Service { composition: u16, ancillary: u16 },
}

impl Pages {
    /// The configuration holds five bytes per service: composition page,
    /// ancillary page, subtitling type.
    pub(super) fn select(configuration: &[u8], service: Option<usize>) -> Self {
        let Some(service) = service else {
            return Self::All;
        };
        // A service past the last record selects the first.
        let record = configuration.chunks_exact(5).nth(service);
        match record.or(configuration.get(..4)) {
            Some(&[c0, c1, a0, a1, ..]) => {
                let (composition, ancillary) = Service::private_pages([c0, c1, a0, a1]);
                Self::Service {
                    composition,
                    ancillary,
                }
            }
            _ => Self::All,
        }
    }

    pub(super) fn admit(self, page: u16) -> bool {
        match self {
            Self::All => true,
            Self::Service {
                composition,
                ancillary,
            } => page == composition || page == ancillary,
        }
    }
}
