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
