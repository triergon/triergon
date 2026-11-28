//! Optional Vorbis decoding conventions.

/// Inverse coupling conventions of the FFmpeg 9.0.2 decoder.
pub mod ffmpeg {
    /// Selects which branch of square-polar coupling uses zero magnitudes.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    #[repr(u8)]
    pub enum Policy {
        /// Uses the positive branch only for positive magnitudes (Vorbis I section 4.3.5).
        #[default]
        Specification,
        /// Uses the positive branch for either sign of zero as well.
        Reference,
    }
}
