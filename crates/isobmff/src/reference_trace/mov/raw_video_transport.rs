//! A model of FFmpeg's buffered reader during the open of a small QuickTime raw-video file.
//!
//! [`RawVideoTransportBuilder`] walks the file's top-level boxes and movie metadata and works
//! out the buffer states FFmpeg's reader can be in when open returns, for a read callback
//! that returns at most
//! [`custom_read_maximum`](crate::compat::mov::recovery::DescriptionContext::custom_read_maximum)
//! bytes per call. The model reads no media and never repairs a source range, clock or end
//! of file.
use super::{
    modeled_open::{ModeledOpen, ModeledOpenState, OpenReplay},
    transport_window::WalkKind,
};
use crate::{
    BuildStatus,
    boxes::{BoxHeader, BoxView},
    compat::mov::recovery::{DescriptionContext, DescriptionRecoveryTable},
};
use std::{
    ops::Range,
    sync::atomic::{AtomicBool, Ordering},
};
use triergon_core::{Budget, Error, Result, WorkBudget};

/// The buffer states FFmpeg's reader can be in after opening a small QuickTime raw-video
/// file, built by [`RawVideoTransportBuilder`].
///
/// Passed to [`DescriptionRecoveryTable::description_packet_cursor_with_transport`], it
/// lets a recovered first packet past the physical end report the end of file FFmpeg
/// reaches.
#[derive(Debug)]
pub struct RawVideoTransportModel {
    open: ModeledOpen,
}
impl RawVideoTransportModel {
    pub(crate) fn open(&self) -> &ModeledOpen {
        &self.open
    }
    /// The buffer states when open returns.
    pub fn modeled_open_state(&self) -> ModeledOpenState {
        self.open.state
    }
    /// The `moov` box the model was built from.
    pub fn source_movie(&self) -> &BoxView {
        &self.open.movie
    }
    /// The `ftyp` box the model was built from.
    pub fn source_file_type(&self) -> &BoxView {
        &self.open.ftyp
    }
    /// Whether a buffer state FFmpeg reports after open is exactly one of the possible
    /// states. `source_position` is the absolute file offset just past the buffered bytes;
    /// `ptr_offset` and `end_offset` are the offsets of the read position and of the buffer
    /// end from the buffer start.
    pub fn includes_open_window(
        &self,
        source_position: u64,
        ptr_offset: u64,
        end_offset: u64,
    ) -> bool {
        self.open
            .includes_window(source_position, ptr_offset, end_offset)
    }
    /// Whether FFmpeg reaches end of file, rather than seeking, when it reads a first packet
    /// at the given absolute byte range. The model covers packets of 1 byte to 16 MiB
    /// starting at or beyond EOF and at most 32 KiB beyond every possible buffer end.
    pub fn models_initial_eof(&self, range: Range<u64>) -> bool {
        self.open.initial_read_plan(range).is_some()
    }
}

/// Builds a [`RawVideoTransportModel`] from a file's top-level box headers and movie
/// metadata.
///
/// It accepts only a small QuickTime raw-video file: `ftyp`, `moov` and a final `mdat`,
/// with `free` boxes between them, plain 8-byte box headers, and one video track whose
/// boxes come in a fixed order and whose one entry is a 78-byte RGB24 `raw ` entry. Any
/// other file is `Error::Unsupported`. Source boxes stay views of their original bytes,
/// and the builder holds at most 64 buffer states.
#[derive(Debug)]
pub struct RawVideoTransportBuilder<'a> {
    open: OpenReplay<'a>,
}
impl<'a> RawVideoTransportBuilder<'a> {
    /// Starts a model of the file with these `ftyp` and `moov` boxes, `roots` its top-level
    /// box headers in file order and `table` its track's recovered sample table. Fails with
    /// `Error::ForeignPool` when a box's bytes do not belong to `pool`, and with
    /// `Error::Unsupported` for a source longer than 32768 bytes, a `context` read size
    /// other than 1, 2, 3, 4, 7, 64 or 65536 bytes, or a file outside the accepted set.
    pub fn new(
        ftyp: BoxView,
        movie: BoxView,
        roots: &'a [BoxHeader],
        table: &DescriptionRecoveryTable,
        pool: &Budget,
        context: DescriptionContext,
    ) -> Result<Self> {
        let kind = WalkKind::TerminalMedia;
        let open = OpenReplay::new(kind, ftyp, movie, roots, table, pool, context)?;
        Ok(Self { open })
    }
    /// Checks further box headers and metadata boxes, then works out the buffer states.
    /// Fails with `Error::Unsupported` where the file leaves the accepted set.
    pub fn poll(&mut self, work: &mut WorkBudget, cancel: &AtomicBool) -> Result<BuildStatus> {
        self.open.healthy()?;
        let result = self.poll_inner(work, cancel);
        self.open.settle(result)
    }
    fn poll_inner(&mut self, work: &mut WorkBudget, cancel: &AtomicBool) -> Result<BuildStatus> {
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            if self.open.is_complete() {
                return Ok(BuildStatus::Ready);
            }
            if self.open.poll_entry(work, cancel)? == BuildStatus::Yield || !work.try_charge(1) {
                return Ok(BuildStatus::Yield);
            }
            let mut window = self.open.next_window();
            self.open.read(&mut window, self.open.media.start)?;
            self.open.record(window)?;
        }
    }
    /// Returns the model after [`poll`](Self::poll) returned `Ready`; `Error::Invalid`
    /// before then.
    pub fn finish(self) -> Result<RawVideoTransportModel> {
        Ok(RawVideoTransportModel {
            open: self.open.finish()?,
        })
    }
}
