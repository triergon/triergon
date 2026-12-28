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
pub mod aac;
pub mod av1;
/// Startup and clocks as FFmpeg reports them.
pub mod compat {
    /// Matroska: the packets FFmpeg's probe reads before it reports the
    /// streams, and the packet clocks its demuxer gives the feeds' output.
    pub mod matroska {
        pub use crate::matroska::discovery::{
            MatroskaCompactDiscovered, MatroskaCompactDiscovery, MatroskaDiscovered,
            MatroskaDiscovery, MatroskaDiscoveryCutoff, MatroskaDiscoveryLimits,
            MatroskaDiscoveryStep, MatroskaReplayPrefix, MatroskaStartupSource,
        };
        pub use crate::matroska::hevc_clock::MatroskaHevcClock;
        pub use crate::matroska::probe_clock::{
            MatroskaClock, MatroskaClockPrefix, MatroskaClockProbe,
        };
        pub use crate::matroska::video_clock::MatroskaAvcClock;
        pub use crate::timeline::MatroskaPacketTiming;
    }
}
pub mod matroska;
pub mod subtitles;
mod timeline;
