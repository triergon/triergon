//! Decoder policies for reproducing reference output.

pub mod ffmpeg {
    //! FFmpeg PCM compatibility for SILK delays and mode transitions.

    /// Selects SILK delay and mode-transition behavior.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    #[repr(u8)]
    pub enum Policy {
        /// Apply the channel delays and rate changes described in RFC 6716 sections 4.2.8 and 4.5.
        #[default]
        Specification,
        /// Reproduce the two-sample mono delay, clear the carried side sample,
        /// keep SILK history across rate changes, and omit the CELT overlap when
        /// transitioning from hybrid to wideband SILK.
        Reference,
    }
}
