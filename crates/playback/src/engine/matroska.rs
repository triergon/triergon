//! The Matroska engine: the reader's own steps.

use crate::{Result, SeekIntent, TrackKey};
use std::sync::atomic::AtomicBool;
use triergon_core::container::{MediaKind, TrackInfo};
use triergon_core::source::InputReceiver;
use triergon_core::{
    Backpressure, Error, InputToken, InputWindow, SourceFailure, SourceId, Step, WorkBudget,
};
use triergon_matroska::{Event as MkvEvent, Reader};
/// The Matroska reader as an engine: the engine of
/// [`Engine::Matroska`](crate::Engine::Matroska).
#[derive(Debug)]
pub struct MkvEngine {
    pub(crate) reader: Reader,
    pub(crate) source: SourceId,
    video_start: VideoStart,
}

#[derive(Debug)]
enum VideoStart {
    Sequential,
    Seeking(usize),
    AwaitingKeyframe { track: usize, pts_ns: i64 },
}

impl MkvEngine {
    pub(crate) fn new(reader: Reader) -> Self {
        Self {
            source: reader.source(),
            reader,
            video_start: VideoStart::Sequential,
        }
    }

    pub(crate) fn step(
        &mut self,
        w: &mut WorkBudget,
        c: &AtomicBool,
    ) -> Result<Step<MkvEvent, Backpressure>> {
        self.reader.step(w, c)
    }
    /// Repositions the reader at the Cue of the video track before the target.
    pub(crate) fn begin_seek(&mut self, intent: &SeekIntent) -> Result<()> {
        let TrackKey::Matroska(number) = intent.track else {
            return Err(Error::Invalid("seek track format"));
        };
        let at = self
            .reader
            .tracks()
            .iter()
            .position(|t| t.number == number && t.kind() == MediaKind::Video)
            .ok_or(Error::Invalid("seek needs source video track"))?;
        self.reader.seek_for_playback(
            at,
            intent
                .target
                .to_nanoseconds(triergon_core::Rounding::Floor)?,
        )?;
        self.video_start = VideoStart::Seeking(at);
        Ok(())
    }

    // Keep landing checks off the ordinary packet publication path.
    #[inline(never)]
    pub(crate) fn observe_output(&mut self, event: &MkvEvent) {
        match (&self.video_start, event) {
            (VideoStart::Seeking(track), MkvEvent::Seek(receipt)) => {
                self.video_start = VideoStart::AwaitingKeyframe {
                    track: *track,
                    pts_ns: receipt.actual_ns,
                };
            }
            (VideoStart::AwaitingKeyframe { track, .. }, MkvEvent::Packet(packet))
                if packet.packet.track == *track =>
            {
                self.video_start = VideoStart::Sequential;
            }
            _ => {}
        }
    }

    pub(crate) fn skips_packet(&self, packet: &triergon_matroska::Packet) -> bool {
        matches!(
            self.video_start,
            VideoStart::AwaitingKeyframe { track, pts_ns }
                if packet.track == track && (!packet.keyframe || packet.pts_ns != Some(pts_ns))
        )
    }
}

impl InputReceiver for MkvEngine {
    #[inline]
    fn provide(&mut self, window: &InputWindow) -> Result<()> {
        self.reader.provide(window)
    }
    #[inline]
    fn finish(&mut self, source: SourceId, token: InputToken) -> Result<()> {
        self.reader.finish(source, token)
    }
    #[inline]
    fn fail(&mut self, source: SourceId, token: InputToken, failure: SourceFailure) -> Result<()> {
        self.reader.fail(source, token, failure)
    }
}
