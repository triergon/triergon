//! Opt-in policies that reproduce how FFmpeg orders, times and recovers MOV packets.
//! They work over the parsed tables and preserve source samples. Trace projections
//! are available with the `reference-trace` feature.

pub mod mov {
    //! FFmpeg MOV packet, seek and stream metadata policies. Each packet occurrence
    //! pairs the source sample with the demuxer's packet fields.
    //!
    //! Reference: the `mov` demuxer with `+noparse+nofillin`, FFmpeg git revision
    //! `d32b387f` on the 9.0 branch.

    pub(crate) mod clocks;
    pub(crate) mod cursor;
    pub(crate) mod demux_edits;
    pub(crate) mod edit_list;
    pub(crate) mod encoded_configs;
    pub(crate) mod encoded_contexts;
    pub(crate) mod encoded_edits;
    pub(crate) mod encoded_metadata;
    pub(crate) mod encoded_recovery;
    pub(crate) mod encoded_stream;
    pub(crate) mod field_recovery;
    pub(crate) mod front_movie;
    pub(crate) mod index;
    mod named_constructors;
    pub(crate) mod pcm_packets;
    pub(crate) mod physical_read;
    mod range_read;
    pub(crate) mod view;

    pub mod clock {
        //! Exact and stored packet times, track time bases and the clocks used
        //! by [`seekable_head_precedes`] to compare packets across tracks.
        pub use super::clocks::{
            ClockField, MediaClock, MediaClockCause, SchedulingClock, check_signed_decode_runs,
        };
        pub use super::cursor::{ClockOrigin, PredecessorClock, seekable_head_precedes};
        pub use crate::movie::SourceTimeBase;
    }

    pub mod packets {
        //! [`PacketCursor`] reproduces the demuxer's packet order across tracks; a
        //! [`PacketSource`] says what its tracks cover of their file.
        //! Use [`PacketProjector`] for a single sample and [`StreamView`] for stream metadata.
        pub use super::cursor::{
            CompleteSource, DemuxTrack, EditPlans, FrontMedia, PacketCursor, PacketLimits,
            PacketOccurrence, PacketSource, ResumePoint, TrackSelection,
        };
        pub use super::view::{PacketProjector, PacketView, StreamView};
    }

    pub mod edits {
        //! Edit-list clocks.
        //!
        //! [`EditCursor`] repeats, trims and shifts one track's samples as the demuxer
        //! applies its edit list. Encoded tracks go through [`EncodedEditJob`], which
        //! scans the track's metadata once and returns an [`EncodedEditPlan`] for
        //! a complete or forward-only [`PacketSource`](super::packets::PacketSource).
        pub use super::cursor::EditIdentity;
        pub use super::demux_edits::{DemuxEditsJob, DemuxMovie};
        pub use super::edit_list::{DurationBasis, EditCursor, EditLimits, EditOccurrence};
        pub use super::encoded_edits::{
            EncodedEditContext, EncodedEditJob, EncodedEditLimits, EncodedEditPlan,
            EncodedEditView, fragment_aac::FragmentAacTrimJob,
        };
        pub use crate::movie::ProjectedEdit;
    }

    pub mod seek {
        //! Demux index entries and seek plans for one track or all tracks.
        //! [`RangeSeekJob`] starts from a packet cursor's recorded checkpoints.
        pub use super::cursor::RangeSeekJob;
        pub use super::index::{
            GlobalSeekJob, GlobalSeekPlan, IndexCursor, IndexEntry, IndexLimits, SeekCursor,
            SeekJob, SeekLanding, SeekLimits, SeekPlan,
        };
    }

    pub mod front {
        //! Forward-only movies whose metadata comes first.
        //!
        //! A [`PacketCursor`](super::packets::PacketCursor) over a
        //! [`PacketSource::Front`](super::packets::PacketSource::Front) reads a
        //! nonseekable input from its start. [`FrontTrack`] keeps one track's
        //! clock across [`FrontFragment`]s, and a [`FrontSample`] names the
        //! [`FrontReadBoundary`] up to which its payload can be read.
        pub use super::front_movie::{FrontFragment, FrontReadBoundary, FrontSample, FrontTrack};
    }

    pub mod encoded {
        //! Admission of encoded sample entries.
        //!
        //! [`EncodedStreamJob`] reads one sample entry and returns an [`EncodedStream`]:
        //! the demuxer's stream view, the source description and the metadata it reads
        //! from the movie. An [`EncodedEntryView`] selects which entries it admits: ISO
        //! entries only, QuickTime sound entries and legacy metadata, the demuxer's reading
        //! of a faulty `wave` box, or everything range playback reads. The
        //! [`EncodedEditView`](super::edits::EncodedEditView) of an
        //! [`EncodedEditJob`](super::edits::EncodedEditJob) selects the side tables it
        //! reads, among them the `roll` and `prol` groups.
        //!
        //! [`EncodedInitial`] and [`EncodedConfigSequence`] follow the configuration of a
        //! track with more than one description.
        pub use super::encoded_configs::{
            EncodedConfigSequence, EncodedConfigStep, EncodedInitial,
        };
        pub use super::encoded_contexts::{SourceProfileFault, WaveObservation};
        pub use super::encoded_metadata::{
            EncodedCreationSource, EncodedSelection, EncodedSource, HandlerSource, LanguageCause,
            LanguageSource,
        };
        pub use super::encoded_recovery::{RecoveryFacts, RecoveryGroup, RecoveryObservation};
        pub use super::encoded_stream::{
            EncodedEntryKind, EncodedEntryView, EncodedStream, EncodedStreamJob,
        };
        pub use crate::quicktime::SoundV1Source;
    }

    pub mod recovery;

    pub mod pcm {
        //! [`PcmCursor`] groups QuickTime PCM samples into demux packets.
        //! [`PcmReader`] reads the grouped payloads.
        pub use super::pcm_packets::{
            PcmCursor, PcmLimits, PcmPacket, PcmPayload, PcmReader, PcmStream,
        };
        pub use crate::quicktime::PcmDescription;
    }
}
