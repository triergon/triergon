//! Decoder policies for reproducing reference output.

pub mod ffmpeg {
    //! FFmpeg PCM compatibility for SILK and mode transitions.

    /// Selects SILK arithmetic, delays and mode transitions.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub enum Policy {
        /// Applies the RFC 6716 channel delays and rate changes.
        #[default]
        Specification,
        /// Converts SILK coefficients with wrapping arithmetic and rounds
        /// bandwidth-expansion products. Uses the two-sample mono delay, clears
        /// the carried side sample, keeps SILK history across rate changes and
        /// omits the CELT overlap on a hybrid-to-wideband-SILK transition. An empty
        /// SILK frame uses the zero-input range decoder.
        Reference,
    }
}
