//! Decoder policies for reproducing reference output.

pub mod ffmpeg {
    //! FFmpeg PCM compatibility for SILK prediction, delays and mode transitions.

    /// Selects SILK arithmetic, delay and mode-transition behavior.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    #[repr(u8)]
    pub enum Policy {
        /// Apply the channel delays and rate changes described in RFC 6716 sections 4.2.8 and 4.5.
        #[default]
        Specification,
        /// Convert SILK coefficients with wrapping arithmetic and round
        /// bandwidth-expansion products. Use the two-sample mono delay, clear
        /// the carried side sample, keep SILK history across rate changes and
        /// omit the CELT overlap on a hybrid-to-wideband-SILK transition. An empty
        /// SILK frame uses the zero-input range decoder.
        Reference,
    }
}
