//! Optional FLAC decoding conventions.

/// Frame CRC policies.
pub mod ffmpeg {
    /// What to do with the CRC-16 that ends every frame.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub enum CrcPolicy {
        /// Decodes without validating the frame footer's CRC-16.
        #[default]
        Ignore,
        /// Checks the frame footer and reports the result with the decoded samples.
        Report,
        /// Returns [`DecodeError::CrcMismatch`](crate::DecodeError::CrcMismatch) for a frame with a bad CRC-16.
        Reject,
    }
}
