//! Decoder policies for reproducing reference output.

pub mod ffmpeg {
    //! FFmpeg PCM compatibility for SILK channel delays.

    /// Selects how the SILK mono and mid-only delays are handled.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    #[repr(u8)]
    pub enum Policy {
        /// Apply the SILK channel delays in RFC 6716 section 4.2.8.
        #[default]
        Specification,
        /// Reproduce the two-sample mono delay and clear the carried side sample.
        Reference,
    }
}
