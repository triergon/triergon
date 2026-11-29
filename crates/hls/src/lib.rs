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
pub mod avc;
pub mod clock;
pub mod compat;
mod dolby;
mod hevc;
pub mod packet;
mod pes;
#[cfg(test)]
mod pes_fixture;
mod pmt;
pub mod progressive;
pub mod segment;
mod transport;

// Identity of the elementary bytes assembled from PES payloads.
const ELEMENTARY_SOURCE: triergon_core::SourceId = triergon_core::SourceId(0);

#[derive(Clone, Copy, Debug)]
#[repr(u8)]
enum Life {
    Open,
    Ending,
    Failed(triergon_core::Error),
}

impl Life {
    #[inline]
    fn require_open(self, closed: &'static str) -> triergon_core::Result<()> {
        match self {
            Self::Open => Ok(()),
            Self::Ending => Err(triergon_core::Error::Invalid(closed)),
            Self::Failed(error) => Err(error),
        }
    }
}

/// Progress of a source reader, with output `T` and completion payload `E`.
#[derive(Debug)]
pub enum ReaderStep<T, E = ()> {
    /// The work budget ran out. Advance again with more work.
    Yield,
    /// A source request is pending. Provide the reply or advance again.
    NeedInput(triergon_core::InputRequest),
    /// Release some output and advance again.
    Backpressure(triergon_core::Backpressure),
    /// A completed unit or a signal to take the completed segment.
    Ready(T),
    /// The source ended and the assemblers drained.
    End(E),
}
