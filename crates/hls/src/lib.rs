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
mod dolby;
mod hevc;
pub mod packet;
mod pes;
#[cfg(test)]
mod pes_fixture;
mod pmt;
pub mod progressive;
pub mod segment;

// Identity of the elementary bytes assembled from PES payloads.
const ELEMENTARY_SOURCE: triergon_core::SourceId = triergon_core::SourceId(0);

/// Progress of a source reader, with output `T` and completion payload `E`.
#[derive(Debug)]
pub enum ReaderStep<T, E = ()> {
    /// The work budget ran out. Advance again with more work.
    Yield,
    /// A source request is pending. Provide the reply or advance again.
    NeedInput(triergon_core::InputRequest),
    /// Release some output and advance again.
    // Carrying core Backpressure in both reader steps raises the HLS comparison total by 80 instructions.
    Backpressure {
        /// Bytes the step needed.
        requested: usize,
        /// Bytes the pool had free.
        available: usize,
    },
    /// A completed unit or a signal to take the completed segment.
    Ready(T),
    /// The source ended and the assemblers drained.
    End(E),
}
