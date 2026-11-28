//! Optional Vorbis decoding conventions.

/// Inverse coupling and truncated packet conventions of the reference decoder.
pub mod ffmpeg {
    /// Selects zero-magnitude coupling and how decoding handles an exhausted packet.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    #[repr(u8)]
    pub enum Policy {
        /// Uses the positive branch only for positive magnitudes and treats every
        /// floor as unused when the floor data runs out. An exhausted residue retains
        /// the values already decoded (Vorbis I sections 4.3.5, 4.3.2 and 8.6.2).
        #[default]
        Specification,
        /// Uses the positive branch for either sign of zero as well, and continues
        /// from zero-extended bit reads when the floor or residue data runs out.
        Reference,
    }
}
