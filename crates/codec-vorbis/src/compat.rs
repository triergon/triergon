//! Optional Vorbis decoding conventions.

/// Inverse coupling and truncated floor conventions of the reference decoder.
pub mod ffmpeg {
    /// Selects zero-magnitude coupling and how decoding handles a truncated floor.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    #[repr(u8)]
    pub enum Policy {
        /// Uses the positive branch only for positive magnitudes and treats every
        /// floor as unused when the floor data runs out (Vorbis I sections 4.3.5 and 4.3.2).
        #[default]
        Specification,
        /// Uses the positive branch for either sign of zero as well, and continues
        /// from zero-extended bit reads when the floor data runs out.
        Reference,
    }
}
