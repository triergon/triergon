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

use std::sync::atomic::AtomicBool;
use triergon_core::source::{Source, SourceOwner, SourceReply};
use triergon_core::{Error, Result, SourceLocation, Step, WorkBudget};
use triergon_framing::nal::{RawAccessUnit, RawAnnexBReader};

mod config;
mod feed;
mod probe;
/// The HEVC parameter-set chain a feed starts from.
pub mod hevc_startup {
    pub use super::config::hevc::{
        StartupChain, StartupNal, parameter_set_payload, startup_chain, startup_nal,
    };
}
pub use config::{
    AvcVuiTiming, HevcVuiTiming, RawVideoConfigTracker, RawVideoConfiguration, RawVideoTiming,
};
pub use feed::{FeedConfiguration, RawFeedClock, RawVideoFeed, RawVideoFeedPacket};
pub use probe::{
    InputSignature, ProbeReplay, ProbeStep, RawVideoProbe, RawVideoProbeLimits, RawVideoProbeStep,
    SignatureProbe, SignatureStep, detect_container_signature,
};

#[derive(Debug)]
enum State<T> {
    Active(T),
    End(SourceLocation),
    Failed(Error),
}

impl<T> State<T> {
    fn poll<U>(&mut self, poll: impl FnOnce(&mut T) -> Result<Step<U>>) -> Result<Step<U>> {
        let result = match self {
            Self::Active(active) => poll(active),
            Self::End(at) => return Ok(Step::End(*at)),
            Self::Failed(error) => return Err(*error),
        };
        match &result {
            Ok(Step::End(at)) => *self = Self::End(*at),
            Err(error) if !matches!(error, Error::Backpressure { .. } | Error::Allocation) => {
                *self = Self::Failed(*error);
            }
            _ => {}
        }
        result
    }
}

#[derive(Debug)]
struct Reader<S: Source> {
    reader: RawAnnexBReader,
    source: SourceOwner<S>,
}

/// Owns one explicitly identified raw video source. Container timestamps are
/// absent. The caller may provide a presentation clock at the sink boundary.
#[derive(Debug)]
pub struct RawVideoSource<S: Source> {
    state: State<Reader<S>>,
}

impl<S: Source> RawVideoSource<S> {
    /// Takes ownership of the reader and source for one raw Annex B stream.
    /// Releases the source at EOF, on a terminal failure, or when dropped.
    pub fn new(reader: RawAnnexBReader, source: S) -> Self {
        Self {
            state: State::Active(Reader {
                reader,
                source: SourceOwner::new(source),
            }),
        }
    }

    /// Wait for actual transport EOF before the last packet can be delivered.
    /// A pending or empty read leaves the same request available for retry.
    pub fn poll(
        &mut self,
        work: &mut WorkBudget,
        cancel: &AtomicBool,
    ) -> Result<Step<RawAccessUnit>> {
        self.state
            .poll(|active| poll_source(&mut active.reader, &mut active.source, work, cancel))
    }
}

fn poll_source<S: Source>(
    reader: &mut RawAnnexBReader,
    source: &mut SourceOwner<S>,
    work: &mut WorkBudget,
    cancel: &AtomicBool,
) -> Result<Step<RawAccessUnit>> {
    loop {
        let request = match reader.step(work, cancel)? {
            Step::NeedInput(request) => request,
            step => return Ok(step),
        };
        // Matched by value, not handed to `SourceReply::provide_to`: borrowing the reply
        // changed the register allocation of the worker's inlined read loop (+0.15 to
        // +0.23% of the instructions of raw Annex B input).
        match source.poll(&request, work, cancel)? {
            SourceReply::Pending => return Ok(Step::NeedInput(request)),
            SourceReply::Data(window) => {
                reader.provide(&window)?;
                if window.bytes().is_empty() {
                    return Ok(Step::NeedInput(request));
                }
            }
            SourceReply::End { source, token } => reader.finish(source, token)?,
            SourceReply::Failed {
                source,
                token,
                failure,
            } => {
                reader.fail(source, token, failure)?;
                return Err(failure.into());
            }
        }
    }
}

#[cfg(test)]
fn fixture_source(
    pool: &triergon_core::Budget,
    codec: triergon_framing::nal::Codec,
    id: triergon_core::SourceId,
    input: &[u8],
    window: usize,
) -> RawVideoSource<triergon_core::source::ByteSource> {
    use triergon_core::{Bytes, SourceCapabilities, source::ByteSource};
    use triergon_framing::nal::RawAnnexBLimits;
    let caps = SourceCapabilities {
        length: Some(input.len() as u64),
        random_access: false,
    };
    let reader = RawAnnexBReader::new(pool, codec, id, caps, RawAnnexBLimits::default()).unwrap();
    let bytes = Bytes::copy_from_slice(pool, input).unwrap();
    RawVideoSource::new(reader, ByteSource::new(id, bytes, window).unwrap())
}
