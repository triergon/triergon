//! Optional MPEG audio decoding conventions.

/// Conventions of the FFmpeg 9.0.2 MPEG audio decoders.
pub mod ffmpeg {
    /// How to treat reserved codes and spectra that run past their granule.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    #[repr(u8)]
    pub enum Policy {
        /// Refuses the reserved Layer I allocation, discards a Layer III spectrum that
        /// overruns its granule or uses a reserved table, and leaves bands at the reserved
        /// MPEG-2 intensity position uncoded.
        #[default]
        Specification,
        /// Reads allocation 15 as 16 bits, keeps overrunning spectra, decodes reserved
        /// tables as zeros and applies the reserved intensity position.
        Reference,
    }
}
