//! Decoder policies for reproducing reference output.

pub mod ffmpeg {
    //! FFmpeg PCM compatibility for SILK, mode transitions and CELT anti-collapse.

    /// Selects SILK arithmetic, delays, mode transitions and CELT noise order.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    #[repr(u8)]
    pub enum Policy {
        /// Applies the RFC 6716 channel delays and rate changes and draws CELT
        /// anti-collapse noise in band order.
        #[default]
        Specification,
        /// Converts SILK coefficients with wrapping arithmetic and rounds
        /// bandwidth-expansion products. Uses the two-sample mono delay, clears
        /// the carried side sample, keeps SILK history across rate changes and
        /// omits the CELT overlap on a hybrid-to-wideband-SILK transition. An empty
        /// SILK frame uses the zero-input range decoder. CELT draws anti-collapse noise
        /// in channel order.
        Reference,
    }
}
