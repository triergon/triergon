//! A container track bound to the session that decodes it.
use crate::session::{
    AudioSession, VideoSession, audio_codec, audio_configuration, audio_decoder_in, video_codec,
    video_decoder_in,
};
use crate::{Budget, BudgetVec, ContainerReader, Error, PacketInfo, Result, TrackId, TrackInfo};
use std::{marker::PhantomData, sync::atomic::AtomicBool};
use triergon_framing::compat::nal::access::{AccessUnit, AccessUnitLimits, AccessUnits};
use triergon_framing::run_build;

/// The feeds here run each framing job to its end; nothing cancels them.
static NEVER: AtomicBool = AtomicBool::new(false);

/// One container track feeding the session `S` that decodes it: a
/// [`VideoSession`] or an [`AudioSession`].
///
/// Creating a feed loads the track's software decoder into the session and reads
/// the track's configuration record. [`feed`](Self::feed) then frames each of the
/// track's packets as that decoder takes it and queues the result. The session
/// type is part of the feed's type, so a packet cannot reach the other kind of
/// session.
///
/// A feed runs every framing job to completion. Drive
/// [`AccessUnits`](crate::framing::compat::nal::access::AccessUnits) yourself to bound or cancel
/// that work.
#[derive(Debug)]
pub struct TrackFeed<S> {
    track: TrackId,
    units: AccessUnits,
    session: PhantomData<fn(&mut S)>,
}

impl<S> TrackFeed<S> {
    fn new(pool: &Budget, track: &(impl TrackInfo + ?Sized)) -> Result<Self> {
        let mut setup = AccessUnits::for_track(pool, track, AccessUnitLimits::default())?;
        let units = run_build(|work| setup.step(work, &NEVER))?
            .ok_or(Error::Internal("track framer setup"))?;
        Ok(Self {
            track: track.id(),
            units,
            session: PhantomData,
        })
    }

    /// The track whose packets this feed takes.
    pub fn track(&self) -> TrackId {
        self.track
    }

    /// Restarts framing after a seek or other discontinuity, keeping the track's
    /// configuration. Reset the session as well.
    pub fn reset(&mut self) {
        self.units.reset();
    }

    /// Frames `packet` and hands the access unit to `queue`; `Ok(false)` without
    /// framing for a packet of another track.
    fn framed<P: PacketInfo>(
        &mut self,
        packet: &P,
        queue: impl FnOnce(&AccessUnit<'_, P>) -> Result<()>,
    ) -> Result<bool> {
        if packet.track() != self.track {
            return Ok(false);
        }
        let mut job = self.units.packet(packet)?;
        let unit =
            run_build(|work| job.step(work, &NEVER))?.ok_or(Error::Internal("packet framing"))?;
        queue(&unit).map(|()| true)
    }
}

impl TrackFeed<VideoSession> {
    /// Loads the decoder of `track` into `session`, charging decoder and framing
    /// storage to `pool`. `Unsupported` for a codec without a software video
    /// decoder; the session is then left as it was.
    pub fn video(
        pool: &Budget,
        track: &(impl TrackInfo + ?Sized),
        session: &mut VideoSession,
    ) -> Result<Self> {
        let codec = video_codec(track.codec()).ok_or(Error::Unsupported("video track codec"))?;
        let feed = Self::new(pool, track)?;
        session.load(Some(video_decoder_in(codec, pool)));
        Ok(feed)
    }

    /// [`video`](Self::video) for the first track of `reader` that has a software
    /// video decoder, or `None` when the tracks known so far hold none.
    pub fn first_video(
        pool: &Budget,
        reader: &impl ContainerReader,
        session: &mut VideoSession,
    ) -> Result<Option<Self>> {
        tracks(reader)
            .find(|track| video_codec(track.codec()).is_some())
            .map(|track| Self::video(pool, track, session))
            .transpose()
    }

    /// Queues `packet` in `session` if it belongs to this feed's track, and says
    /// whether it did. Refusals are those of [`VideoSession::feed_packet`].
    pub fn feed(&mut self, packet: &impl PacketInfo, session: &mut VideoSession) -> Result<bool> {
        self.framed(packet, |unit| session.feed_packet(unit))
    }
}

impl TrackFeed<AudioSession> {
    /// Loads the decoder of `track` into `session`, charging decoder and framing
    /// storage to `pool`. `Unsupported` for a codec without a software audio
    /// decoder; a refused configuration is the decoder's error. Either way the
    /// session is left as it was.
    pub fn audio(
        pool: &Budget,
        track: &(impl TrackInfo + ?Sized),
        session: &mut AudioSession,
    ) -> Result<Self> {
        let codec = audio_codec(track.codec()).ok_or(Error::Unsupported("audio track codec"))?;
        let mut configuration = BudgetVec::new(pool);
        audio_configuration(codec, track.configuration(), &mut configuration)?;
        let decoder = audio_decoder_in(codec, &configuration, pool)?;
        let feed = Self::new(pool, track)?;
        session.load(Some(decoder));
        Ok(feed)
    }

    /// [`audio`](Self::audio) for the first track of `reader` that has a software
    /// audio decoder, or `None` when the tracks known so far hold none.
    pub fn first_audio(
        pool: &Budget,
        reader: &impl ContainerReader,
        session: &mut AudioSession,
    ) -> Result<Option<Self>> {
        tracks(reader)
            .find(|track| audio_codec(track.codec()).is_some())
            .map(|track| Self::audio(pool, track, session))
            .transpose()
    }

    /// Queues `packet` in `session`, with the container's trim, if it belongs to
    /// this feed's track, and says whether it did. Refusals are those of
    /// [`AudioSession::feed_packet`].
    pub fn feed(&mut self, packet: &impl PacketInfo, session: &mut AudioSession) -> Result<bool> {
        self.framed(packet, |unit| session.feed_packet(unit))
    }
}

fn tracks<R: ContainerReader>(reader: &R) -> impl Iterator<Item = &R::Track> {
    (0..reader.track_count()).filter_map(|index| reader.track(index))
}
