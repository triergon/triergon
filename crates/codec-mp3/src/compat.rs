//! Optional MPEG audio decoding conventions.

/// Alternative MPEG audio decoding conventions.
pub mod ffmpeg {
    /// How to interpret reserved Layer I allocations and MPEG-2 intensity positions.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    #[repr(u8)]
    pub enum Policy {
        /// Refuses the reserved Layer I allocation and applies the MPEG-2 reserved-position rule.
        #[default]
        Specification,
        /// Reads allocation 15 as 16 bits and decodes the reserved intensity position.
        Reference,
    }
}
