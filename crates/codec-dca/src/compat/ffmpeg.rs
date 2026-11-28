//! Synthesis conventions of the FFmpeg 9.0.2 DTS core decoder.

#[path = "../pr_table.rs"]
#[rustfmt::skip]
mod pr_table;

/// Synthesis and history conventions for DTS core and X96 frames.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Policy {
    /// Uses the Annex D.8 prototype and X96 LFE filter and preserves sample history.
    #[default]
    Specification,
    /// Selects the reference prototype, X96 LFE filter and history rules.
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
