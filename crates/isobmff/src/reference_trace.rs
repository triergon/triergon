//! Comparison-only projections, compiled with the `reference-trace` feature.
//!
//! These report values in the form FFmpeg's public API exposes them, or model how
//! FFmpeg's input layer reaches a result, so the harness can compare traces byte for
//! byte. They are not behaviour a consumer selects outside a comparison, and they are
//! absent from default builds.
//!
//! With the feature enabled,
//! [`DescriptionRecoveryTable`](crate::compat::mov::recovery::DescriptionRecoveryTable)'s
//! transport cursors,
//! [`DescriptionEvent::modeled_transport_read`](crate::compat::mov::recovery::DescriptionEvent::modeled_transport_read)
//! and [`RecoveryFacts::cause`](crate::compat::mov::encoded::RecoveryFacts::cause)
//! are also available.

pub mod mov {
    //! Projections of FFmpeg's MOV demuxer. The reference revision is the one named
    //! on [`compat::mov`](crate::compat::mov).

    pub(crate) mod fragment_open_clock;
    pub(crate) mod modeled_open;
    pub(crate) mod private_catalogue;
    pub(crate) mod private_diagnostics;
    pub(crate) mod raw_video_transport;
    pub(crate) mod receiver_clock;
    pub(crate) mod rejected_packet_seek;
    pub(crate) mod root_walk_transport;
    pub(crate) mod sample_entry_header;
    pub(crate) mod transport_window;

    /// FFmpeg's `AVERROR_INVALIDDATA`, the return code of an operation it refuses.
    const INVALID_DATA_RESULT: i32 = -1_094_995_529;

    pub mod transport {
        //! Models of FFmpeg's buffered reader during open.
        //!
        //! [`RawVideoTransportModel`] and [`RootWalkTransportModel`] work out the
        //! read windows FFmpeg can hold after walking a file's top-level boxes, as a
        //! set of possible states ([`ModeledOpenState`]). Passed to
        //! [`DescriptionRecoveryTable`](crate::compat::mov::recovery::DescriptionRecoveryTable),
        //! they let a recovered first packet past the physical end report the
        //! end-of-file FFmpeg reaches ([`ModeledInitialRead`]).
        pub use super::modeled_open::{EntryRevisit, ModeledInitialRead, ModeledOpenState};
        pub use super::raw_video_transport::{RawVideoTransportBuilder, RawVideoTransportModel};
        pub use super::root_walk_transport::{
            RootWalkAccess, RootWalkTransportBuilder, RootWalkTransportModel,
        };
    }

    pub mod operation {
        //! The failure of a first packet read.
        //!
        //! When every supported open window needs an absolute seek past the physical
        //! source, FFmpeg's read fails. [`InitialOperationJob`] detects that case and
        //! reports it as a [`RejectedPacketSeek`], with FFmpeg's return code.
        pub use super::rejected_packet_seek::{
            InitialOperation, InitialOperationJob, RejectedPacketSeek,
        };
    }

    pub mod sample_entry {
        //! Sample entry outcomes during open.
        //!
        //! [`SampleEntryHeaderJob`] reports the entries FFmpeg's open rejects, with its
        //! return code, and the configuration box it installs. [`RawVisualEntriesJob`]
        //! applies that to a track's raw visual entries and fails on a rejected one.
        //! [`PrivateConfigurationJob`] derives the private bytes FFmpeg publishes for a
        //! raw-video entry.
        pub use super::private_catalogue::{
            PrivateConfigCause, PrivateConfiguration, PrivateConfigurationJob,
        };
        pub use super::sample_entry_header::{
            RawVisualEntriesJob, SampleEntryHeader, SampleEntryHeaderJob,
        };
    }

    pub mod fragment_clock {
        //! The fragment start clock during open.
        //!
        //! [`FragmentClockJob`] folds a fragment's durations onto FFmpeg's signed clock
        //! and reports a fragment whose clock it refuses, with its return code.
        pub use super::fragment_open_clock::{FragmentClockJob, FragmentClockResult};
        pub use crate::compat::mov::clock::check_signed_decode_runs;
    }

    pub mod receiver {
        //! Packet times as FFmpeg's public API returns them.
        //!
        //! The API moves timestamps near the top of the signed range to a relative
        //! value. [`ReceiverClock`] reports that value beside the demuxer's field and
        //! [`ReceiverOrigin`] says which of the two it is.
        pub use super::receiver_clock::{ReceiverClock, ReceiverOrigin, ReceiverPacketTimes};
    }

    pub mod diagnostics {
        //! FFmpeg's log lines for a raw-video entry.
        //!
        //! [`PrivateDiagnosticJob`] reports the messages and return code FFmpeg produces
        //! while walking the entry's children.
        pub use super::private_diagnostics::{
            DiagnosticKind, PrivateDiagnosticJob, PrivateDiagnostics, ReceiverDiagnostic,
        };
    }

    pub mod encoded {
        //! The cause that
        //! [`cause`](crate::compat::mov::encoded::RecoveryFacts::cause)
        //! reports for an encoded track's recovery groups.
        pub use crate::compat::mov::encoded_recovery::RecoveryReceiverCause;
    }
}
