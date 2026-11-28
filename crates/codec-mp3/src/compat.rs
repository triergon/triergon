//! Optional MPEG audio decoding conventions.

/// Intensity stereo conventions of the FFmpeg 9.0.2 decoder.
pub mod ffmpeg {
    /// How to interpret the largest coded MPEG-2 intensity stereo position.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    #[repr(u8)]
    pub enum Policy {
        /// Applies the reserved-position rule of ISO/IEC 13818-3 section 2.4.3.2.
        #[default]
        Specification,
        /// Decodes the reserved position as intensity coded.
        Reference,
    }
}
