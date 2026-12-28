//! Optional AC-3 and E-AC-3 output conventions.

/// Output conventions of the FFmpeg 9.0.2 decoder.
pub mod ffmpeg {
    /// How to interpret syntax where the reference and A/52 differ.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub enum Policy {
        /// Uses the reference's synthesis, downmix and recovery conventions.
        /// Decodes AC-3 bitstream IDs 9 and 10 and refuses E-AC-3 reduced rates.
        Reference,
        /// Follows A/52, including Annex D downmix metadata and Annex E reduced rates.
        #[default]
        Specification,
    }
}
