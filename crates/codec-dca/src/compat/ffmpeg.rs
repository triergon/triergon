//! Synthesis conventions of the FFmpeg 9.0.2 DTS core decoder.

#[rustfmt::skip]
mod pr_table;

/// Synthesis, history and zero-bit band conventions for DTS core and X96 frames.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Policy {
    /// Uses the Annex D.8 prototype and the X96 LFE filter, fills zero-bit X96 bands with
    /// noise, and preserves history.
    #[default]
    Specification,
    /// Selects the reference prototype and history rules. The reference fills zero-bit X96
    /// bands with noise from a generator that is not reproduced here, so they stay silent.
    Reference,
}

impl Policy {
    pub(crate) fn prototype(self) -> &'static [f64; 512] {
        match self {
            Self::Specification => &crate::perfect_reconstruction::QMF_PERFECT,
            Self::Reference => &pr_table::QMF_PERFECT_REF,
        }
    }
}
