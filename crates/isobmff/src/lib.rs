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

pub mod boxes;
pub mod compat;
pub mod config;
pub mod fragment;
pub mod index;
pub mod interleave;
pub mod movie;
pub mod open;
pub mod payload;
pub mod quicktime;
#[cfg(feature = "reference-trace")]
pub mod reference_trace;
pub mod sample_groups;
pub mod seek;
pub mod table;

mod fields;
mod reader;
mod sample;
mod step;

pub use reader::{Packet, Reader, ReaderEvent, ReaderLimits, Track, media_kind};
pub use sample::{Access, CompositionOffset, Sample, SourceTimes};
pub use step::{BuildStatus, CursorStatus, Next};

use triergon_core::{Error, Result};

/// Count limits on what one parse may walk. Memory is bounded separately, by the shared
/// [`Budget`](triergon_core::Budget); a count past its limit is [`Error::Policy`].
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Most children one [`BoxChildren`](boxes::BoxChildren) walk visits, and most boxes
    /// one movie walk visits; default 1,000,000.
    pub max_boxes: u32,
    /// Most rows one table box (`stts`, `stsc`, `stco`, `elst`, `trun`, `sidx`, ...)
    /// declares, and most `trun` boxes in one `traf`; default 1,000,000.
    pub max_records: u32,
    /// Most entries in one `stsd`, and in one `dref` during open; default 256.
    pub max_descriptions: u32,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            max_boxes: 1_000_000,
            max_records: 1_000_000,
            max_descriptions: 256,
        }
    }
}

pub(crate) fn require_count(value: u64, maximum: u64, name: &'static str) -> Result<()> {
    if value > maximum {
        return Err(Error::Policy(name));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{Error, require_count};

    #[test]
    fn counts_larger_than_addressable_memory_report_the_named_policy() {
        assert_eq!(
            require_count(u64::MAX, 1, "test sample count"),
            Err(Error::Policy("test sample count"))
        );
    }
}
