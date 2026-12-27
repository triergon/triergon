//! A container source decoded to pictures and PCM.
use crate::session::{
    AudioSession, PcmBlock, Published, QueueLimits, SessionState, VideoSession, audio_codec,
    video_codec,
};
use crate::{
    Blocking, Budget, ContainerReader, Error, PacketInfo, Result, SeekReceipt, SeekRequest,
    TrackFeed, TrackId, TrackInfo,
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
    /// An error was returned; every later call returns it until a seek succeeds.
    Failed(Error),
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
///
/// The tracks are chosen when the first packet arrives: the first listed of each
/// kind. A kind still without a track takes the first decodable track whose
/// packet arrives later, as a transport stream announces tracks. Once chosen, a
/// track is kept to the end.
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
    /// Whether the last read took a packet from the source before it failed.
    packet_taken: bool,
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
            packet_taken: false,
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
    ///
    /// A seek works at any time: before the first output, in mid-stream, after
    /// the end, and after an error, which a successful seek clears. A refused
    /// seek leaves a decoder that had not failed as it was.
    pub fn seek(&mut self, request: SeekRequest) -> Result<SeekReceipt> {
        let receipt = self.source.seek(request)?;
        self.pcm.samples.clear();
        self.video.reset();
        self.audio.reset();
        if let Some(feed) = &mut self.video_feed {
            feed.reset();
        }
        if let Some(feed) = &mut self.audio_feed {
            feed.reset();
        }
        if self.stage != Stage::Opening {
            self.stage = Stage::Reading;
        }
        Ok(receipt)
    }

    /// The next picture or PCM block, or `None` once the source has ended and both
    /// decoders are drained.
    ///
    /// Fails with the reader's error, with a decoder's as soon as its session has
    /// failed, and at the end with `Unsupported` when the source held no track that
    /// has a software decoder. Every later call returns the same error until a
    /// [`seek`](Self::seek) succeeds, except `Backpressure` from reading the
    /// source, which may be retried once the pool has room. After `None`, later
    /// calls return `None`.
    pub fn next_output(&mut self) -> Result<Option<Output<'_>>> {
        let ready = match self.stage {
            Stage::Failed(error) => Err(error),
            _ => self.advance(),
        };
        if let Err(error) = ready
            && !(matches!(error, Error::Backpressure(_)) && !self.packet_taken)
        {
            self.stage = Stage::Failed(error);
        }
        Ok(match ready? {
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
            if let Some(error) = self.failure() {
                return Err(error);
            }
            if self.stage != Stage::Ended {
                self.read()?;
            } else if self.audio.state() != SessionState::Running {
                // After end of stream a session leaves `Running` once drained;
                // the video session drained when its last `step` returned false.
                if self.video_feed.is_none() && self.audio_feed.is_none() {
                    return Err(Error::Unsupported("no decodable track"));
                }
                return Ok(None);
            }
        }
    }

    /// Reads one packet into the session of its track, or ends both sessions.
    fn read(&mut self) -> Result<()> {
        self.packet_taken = false;
        let Some(packet) = self.source.next_packet()? else {
            self.video.finish();
            self.audio.finish();
            self.stage = Stage::Ended;
            return Ok(());
        };
        self.packet_taken = true;
        let reader = self.source.reader();
        if self.stage == Stage::Opening {
            // The track list of a file is complete once its first packet arrives.
            self.video_feed = TrackFeed::first_video(&self.pool, reader, &mut self.video)?;
            self.audio_feed = TrackFeed::first_audio(&self.pool, reader, &mut self.audio)?;
            self.stage = Stage::Reading;
        }
        let late = (0..reader.track_count())
            .filter_map(|index| reader.track(index))
            .find(|track| track.id() == packet.track());
        if self.video_feed.is_none()
            && let Some(track) = late.filter(|track| video_codec(track.codec()).is_some())
        {
            self.video_feed = Some(TrackFeed::video(&self.pool, track, &mut self.video)?);
        }
        if self.audio_feed.is_none()
            && let Some(track) = late.filter(|track| audio_codec(track.codec()).is_some())
        {
            self.audio_feed = Some(TrackFeed::audio(&self.pool, track, &mut self.audio)?);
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
