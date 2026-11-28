#![doc = include_str!("../README.md")]
#![forbid(unsafe_code)]
#![warn(
    missing_docs,
    missing_debug_implementations,
    unreachable_pub,
    clippy::print_stdout,
    clippy::print_stderr,
    clippy::unwrap_used,
    clippy::expect_used
)]

mod error;
mod session;

pub use error::{CaptureError, Result, SinkError};
pub use session::{FrameReport, Session, SessionConfig, Sink};
pub use triergon_codec_mpeg1::{EncodedPicture, FrameRate};
pub use triergon_mpegts::mux::MuxConfig;
pub use triergon_pixel::Orientation;
#[cfg(feature = "reference-trace")]
pub use triergon_pixel::{PictureView, Plane};

/// Optional conversion policies.
pub mod compat {
    /// Chroma conversion matching FFmpeg 9.0.2.
    pub mod ffmpeg {
        use crate::{Result, Session, SessionConfig};
        use triergon_pixel::Converter;

        /// Open as [`Session::open`] does, with the platform's compatibility filter.
        /// Linux AArch64 always uses the centre-sited filter. Other targets select
        /// the chroma filter by width.
        pub fn open(config: &SessionConfig) -> Result<Session> {
            if cfg!(all(target_arch = "aarch64", target_os = "linux")) {
                Session::open(config)
            } else {
                Session::open_with_converter(config, Converter::new)
            }
        }
    }
}
