//! A container source decoded to pictures and PCM.
use crate::session::{AudioSession, PcmBlock, Published, QueueLimits, SessionState, VideoSession};
use crate::{
    Blocking, Budget, ContainerReader, Error, Result, SeekReceipt, SeekRequest, TrackFeed, TrackId,
};
use std::io::Read;

/// One decoded output of a [`MediaDecoder`], borrowed until the next call.
#[derive(Debug)]
pub enum Output<'a> {
    /// The next picture in presentation order, scaled to the video session's canvas.
    Picture(&'a Published),
    /// The next block of PCM, in the audio session's form.
    Pcm(&'a PcmBlock),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    /// No packet read yet: the track list may be incomplete.
    Opening,
    Reading,
    /// The source has ended and both sessions were told so.
    Ended,
}

enum Ready {
    Picture,
    Pcm,
}

/// Decodes the first video and the first audio track of an opened source that
/// have software decoders, as fast as the outputs are taken.
///
/// ```no_run
/// # #[cfg(feature = "matroska")]
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// use triergon::{Budget, MediaDecoder, Output, open_seekable};
///
/// let pool = Budget::new(128 << 20)?;
/// let source = open_seekable(std::fs::File::open("movie.mkv")?, &pool)?;
/// let mut media = MediaDecoder::new(source, &pool);
/// while let Some(output) = media.next_output()? {
///     match output {
///         Output::Picture(picture) => println!("{} RGBA bytes", picture.rgba.len()),
///         Output::Pcm(block) => println!("{} samples", block.samples.len()),
///     }
/// }
/// # Ok(())
/// # }
/// # #[cfg(not(feature = "matroska"))]
/// # fn main() {}
/// ```
///
/// Outputs are not paced: each call returns the next picture or PCM block that
/// can be decoded from the packets read so far, and reads another packet only
/// when there is none. Drive [`TrackFeed`] and the sessions yourself to follow
/// a clock, choose other tracks or bound the work of one call.
#[derive(Debug)]
pub struct MediaDecoder<R, S> {
    source: Blocking<R, S>,
    pool: Budget,
    video: VideoSession,
    audio: AudioSession,
    video_feed: Option<TrackFeed<VideoSession>>,
    audio_feed: Option<TrackFeed<AudioSession>>,
    pcm: PcmBlock,
    stage: Stage,
}

impl<R: ContainerReader, S: Read> MediaDecoder<R, S> {
    /// Decodes `source` with the default queue limits and video canvas, charging
    /// decoders and framing to `pool`.
    pub fn new(source: Blocking<R, S>, pool: &Budget) -> Self {
        Self::with_sessions(
            source,
            pool,
            VideoSession::new(QueueLimits::VIDEO),
            AudioSession::new(QueueLimits::AUDIO),
        )
    }

    /// [`new`](Self::new) with sessions the caller configured: a canvas size, queue
    /// limits or a refusal policy. Decoders already loaded are replaced.
    pub fn with_sessions(
        source: Blocking<R, S>,
        pool: &Budget,
        video: VideoSession,
        audio: AudioSession,
    ) -> Self {
        Self {
            source,
            pool: pool.clone(),
            video,
            audio,
            video_feed: None,
            audio_feed: None,
            pcm: PcmBlock::default(),
            stage: Stage::Opening,
        }
    }

    /// The reader, for track and format metadata.
    pub fn reader(&self) -> &R {
        self.source.reader()
    }

    /// The video track being decoded: `None` before the first output, or when the
    /// source has no video track with a software decoder.
    pub fn video_track(&self) -> Option<TrackId> {
        self.video_feed.as_ref().map(TrackFeed::track)
    }

    /// The audio track being decoded, as [`video_track`](Self::video_track).
    pub fn audio_track(&self) -> Option<TrackId> {
        self.audio_feed.as_ref().map(TrackFeed::track)
    }

    /// Seeks the source and restarts both decoders at the landing point the
    /// receipt names. Queued input and undelivered output are dropped; the next
    /// outputs are decoded from the landing point, which can precede the target.
    /// Take the track from [`video_track`](Self::video_track) or
    /// [`audio_track`](Self::audio_track), known after the first output.
    pub fn seek(&mut self, request: SeekRequest) -> Result<SeekReceipt> {
        let receipt = self.source.seek(request)?;
        self.video.flush();
        self.audio.flush();
        if let Some(feed) = &mut self.video_feed {
            feed.reset();
        }
        if let Some(feed) = &mut self.audio_feed {
            feed.reset();
        }
        if self.stage == Stage::Ended {
            self.stage = Stage::Reading;
        }
        Ok(receipt)
    }

    /// The next picture or PCM block, or `None` once the source has ended and both
    /// decoders are drained.
    ///
    /// Fails with the reader's or a decoder's error, and with `Unsupported` when
    /// the source holds no track that has a software decoder. After an error the
    /// decoder is not usable.
    pub fn next_output(&mut self) -> Result<Option<Output<'_>>> {
        Ok(match self.advance()? {
            Some(Ready::Picture) => self.video.latest().map(Output::Picture),
            Some(Ready::Pcm) => Some(Output::Pcm(&self.pcm)),
            None => None,
        })
    }

    fn advance(&mut self) -> Result<Option<Ready>> {
        loop {
            if self.video.step(None) {
                return Ok(Some(Ready::Picture));
            }
            // A pull appends, so hand it an empty block that keeps its allocation.
            let mut samples = std::mem::take(&mut self.pcm.samples);
            samples.clear();
            self.pcm = PcmBlock {
                samples,
                ..PcmBlock::default()
            };
            self.audio.pull(None, 0, &mut self.pcm);
            if !self.pcm.samples.is_empty() {
                return Ok(Some(Ready::Pcm));
            }
            if self.stage != Stage::Ended {
                self.read()
                    .map_err(|error| self.failure().unwrap_or(error))?;
            } else if self.audio.state() != SessionState::Running {
                // After end of stream a session leaves `Running` once drained.
                return self.failure().map_or(Ok(None), Err);
            }
        }
    }

    /// Reads one packet into the session of its track, or ends both sessions.
    fn read(&mut self) -> Result<()> {
        let Some(packet) = self.source.next_packet()? else {
            self.video.end_of_stream();
            self.audio.end_of_stream();
            self.stage = Stage::Ended;
            return Ok(());
        };
        if self.stage == Stage::Opening {
            // The track list is complete once the first packet arrives.
            let reader = self.source.reader();
            self.video_feed = TrackFeed::first_video(&self.pool, reader, &mut self.video)?;
            self.audio_feed = TrackFeed::first_audio(&self.pool, reader, &mut self.audio)?;
            if self.video_feed.is_none() && self.audio_feed.is_none() {
                return Err(Error::Unsupported("no decodable track"));
            }
            self.stage = Stage::Reading;
        }
        if let Some(feed) = &mut self.video_feed
            && feed.feed(&packet, &mut self.video)?
        {
        } else if let Some(feed) = &mut self.audio_feed {
            feed.feed(&packet, &mut self.audio)?;
        }
        Ok(())
    }

    /// The error a decoder refused input with, which a later feed reports only
    /// as `Closed`.
    fn failure(&self) -> Option<Error> {
        [self.video.state(), self.audio.state()]
            .into_iter()
            .find_map(|state| match state {
                SessionState::Failed(error) => Some(error),
                _ => None,
            })
    }
}
