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
pub mod compat;
mod engine;
mod event;
pub mod mp4;
pub mod pes_feed;
mod player;
pub mod probe;
pub mod pump;

pub use engine::{Engine, ProgramOptions, Track};
pub(crate) use event::EngineStep;
pub use event::{DemuxTimes, Event, Packet, TsEvent};
pub use player::{
    ClockChoice, Delivery, Output, OutputScope, Player, PlayerPolicy, Progress, SeekIntent,
    Selection, State, TrackKey,
};
pub use player::{Playback, queue};
pub use queue::QueuedPlayer;
pub use triergon_core::source::{ByteSource, Source, SourceOwner, SourceReply};
pub use triergon_core::{Error, Result};

/// The most tracks an engine works with. An MP4 plan holds at most this many
/// ([`mp4::PlanLimits::tracks`]); a program map with more streams fails with `Error::Policy`,
/// and so does a Matroska segment with more tracks where a selection or a seek needs them.
pub const MAXIMUM_TRACKS: usize = 64;

/// Matroska playback beside the reader's own events.
pub mod matroska {
    pub use crate::player::MatroskaReplayOutput as ReplayOutput;
}

/// The container format of an input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    /// Matroska or WebM.
    Matroska,
    /// MP4 or QuickTime.
    Mp4,
    /// An MPEG transport stream in this packet format.
    Ts(triergon_mpegts::PacketFormat),
}

impl From<Format> for triergon_core::signature::Container {
    fn from(format: Format) -> Self {
        match format {
            Format::Matroska => Self::Matroska,
            Format::Mp4 => Self::Isobmff,
            Format::Ts(spacing) => Self::Transport(spacing),
        }
    }
}
