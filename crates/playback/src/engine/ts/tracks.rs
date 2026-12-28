//! The selected and discovered PES tracks of a TS engine and the observers
//! built for them.

use crate::Result;
use crate::compat::pes::{AdmittedCarriage, Carriage, PidSelection};
use crate::engine::ts::{Delivery, TsEngine};
use triergon_core::{BudgetVec, Error};
use triergon_mpegts::{self as ts};
use ts::compat::pes::{
    DemuxObserver, FeedObserver, PrivateAudioCarriage, ProgramAudio, RegisteredCarriage,
};
use ts::psi::{DescriptorNamespace, ProgramMap, stream_type};
#[derive(Debug)]
pub(crate) enum TrackUpdate {
    Configuration(AdmittedCarriage),
    Refusal(Error),
}

#[derive(Debug)]
pub(crate) struct PesTrack {
    pub(crate) selection: PidSelection,
    pub(crate) observer: Option<FeedObserver>,
    pub(crate) update: Option<TrackUpdate>,
}

impl PesTrack {
    pub(crate) fn new(selection: PidSelection) -> Self {
        Self {
            selection,
            observer: None,
            update: None,
        }
    }

    pub(crate) fn pid(&self) -> u16 {
        self.selection.pid
    }

    pub(crate) fn refuse(&mut self, error: Error) {
        self.observer = None;
        self.update = Some(TrackUpdate::Refusal(error));
    }
}

#[expect(
    clippy::large_enum_variant,
    reason = "one selected track holds its observer inline, so the common case allocates no list"
)]
#[derive(Debug)]
pub(crate) enum PesTracks {
    Inline(Option<PesTrack>),
    Multiple(BudgetVec<PesTrack>),
}

impl PesTracks {
    pub(crate) fn as_slice(&self) -> &[PesTrack] {
        match self {
            Self::Inline(track) => track.as_slice(),
            Self::Multiple(tracks) => tracks.as_slice(),
        }
    }

    pub(crate) fn as_mut_slice(&mut self) -> &mut [PesTrack] {
        match self {
            Self::Inline(track) => track.as_mut_slice(),
            Self::Multiple(tracks) => tracks.as_mut_slice(),
        }
    }

    pub(crate) fn index(&self, pid: u16) -> Option<usize> {
        self.as_slice()
            .binary_search_by_key(&pid, PesTrack::pid)
            .ok()
    }
}

impl TsEngine {
    pub(crate) fn discover_tracks(&self, map: &ProgramMap) -> Result<PesTracks> {
        let mut selections = map.streams.as_slice().iter().filter_map(|stream| {
            let carriage = match stream.stream_type {
                stream_type::H264 => Carriage::Registered(RegisteredCarriage::Avc),
                stream_type::HEVC => Carriage::Registered(RegisteredCarriage::Hevc),
                stream_type::AAC_ADTS
                | stream_type::AAC_LATM
                | stream_type::ATSC_AC3
                | stream_type::ATSC_EAC3 => Carriage::AudioFromPmt,
                stream_type::PES_PRIVATE_DATA
                    if (matches!(map.descriptor_namespace, DescriptorNamespace::Dvb)
                        || self.delivery == Delivery::MediaFeed)
                        && PrivateAudioCarriage::is_signalled_by_dvb_descriptor(stream) =>
                {
                    Carriage::AudioFromPmt
                }
                _ => return None,
            };
            Some(PidSelection {
                pid: stream.pid,
                carriage,
            })
        });
        let count = selections.clone().count();
        if count <= 1 {
            return Ok(PesTracks::Inline(selections.next().map(PesTrack::new)));
        }
        let mut tracks = BudgetVec::new(self.input.budget());
        tracks.try_reserve_exact(count)?;
        for selection in selections {
            tracks
                .try_push(PesTrack::new(selection))
                .map_err(|error| error.error)?;
        }
        tracks.as_mut_slice().sort_unstable_by_key(PesTrack::pid);
        Ok(PesTracks::Multiple(tracks))
    }

    pub(crate) fn observer_for(
        &self,
        spec: PidSelection,
        map: &ProgramMap,
        configuration_epoch: u64,
    ) -> Result<(FeedObserver, Carriage)> {
        let program = self.program_id()?;
        debug_assert_eq!(program, map.header.extension);
        let epochs = ts::SourceEpochs {
            clock: self.stream.source_epochs().clock,
            configuration: configuration_epoch,
        };
        let audio = if self.delivery == Delivery::MediaFeed {
            ProgramAudio::Segment
        } else {
            ProgramAudio::Signalled
        };
        let (observer, carriage) = DemuxObserver::for_program_map(
            &self.input,
            map,
            spec.pid,
            spec.carriage,
            epochs,
            self.limits,
            audio,
        )?;
        let feed = if self.delivery == Delivery::Progressive
            && matches!(carriage, Carriage::Registered(_))
        {
            observer
                .into_compact()
                .map_err(|refused| refused.error)?
                .into_feed()
        } else {
            observer.into_feed()
        };
        Ok((feed, carriage))
    }
}
