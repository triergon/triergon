//! Compatibility paths for FLAC decoding options.

/// Re-exports the shared CRC policy.
pub mod ffmpeg {
    pub use triergon_codec::CrcPolicy;
}
