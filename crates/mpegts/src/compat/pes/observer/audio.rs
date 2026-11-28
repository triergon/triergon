//! Admission of finite private-audio PES in the compatible demux.
use super::{DemuxObserver, DemuxScope};
use crate::pes::stream_id;
use crate::{ParseLimits, checked_pid};
use triergon_core::{Budget, Error, Result};

pub use crate::psi::{PrivateAudioCarriage, PrivateAudioDescriptors};

impl DemuxObserver {
    /// Observe finite private-audio PES with an explicitly identified carriage.
    /// The scope and PES ID must agree with the PMT signalling. Invalid limits,
    /// unsupported signalling and a mismatched declared carriage are refused.
    pub fn new_private_audio(
        scope: DemuxScope,
        carriage: PrivateAudioCarriage,
        source: PrivateAudioDescriptors<'_>,
        budget: Budget,
        limits: ParseLimits,
    ) -> Result<Self> {
        Self::with_private_audio(scope, carriage, budget, limits, || {
            PrivateAudioCarriage::from_observed_pmt(scope.stream_type, source, limits)
        })
    }

    /// As [`new_private_audio`](Self::new_private_audio), for an independent media segment: an
    /// elementary registration descriptor (`AC-3` or `EAC3`) may confirm the carriage and is
    /// required for stream type 0x06.
    ///
    /// Fails as [`new_private_audio`](Self::new_private_audio) does, and with `Unsupported` for
    /// another registration or a missing one on stream type 0x06.
    pub fn new_hls_private_audio(
        scope: DemuxScope,
        carriage: PrivateAudioCarriage,
        source: PrivateAudioDescriptors<'_>,
        budget: Budget,
        limits: ParseLimits,
    ) -> Result<Self> {
        Self::with_private_audio(scope, carriage, budget, limits, || {
            PrivateAudioCarriage::from_hls_pmt(scope.stream_type, source, limits)
        })
    }

    fn with_private_audio(
        scope: DemuxScope,
        carriage: PrivateAudioCarriage,
        budget: Budget,
        limits: ParseLimits,
        observe: impl FnOnce() -> Result<PrivateAudioCarriage>,
    ) -> Result<Self> {
        if scope.program == 0 {
            return Err(Error::Invalid(
                "PES observer requires a nonzero program number",
            ));
        }
        checked_pid(scope.pid)?;
        limits.validate()?;
        if scope.stream_type != carriage.stream_type() {
            return Err(Error::Invalid(
                "selected private audio carriage disagrees with the PMT",
            ));
        }
        if scope.stream_id != stream_id::PRIVATE_STREAM_1 {
            return Err(Error::Unsupported(
                "private audio requires PES stream ID 0xbd",
            ));
        }
        if observe()? != carriage {
            return Err(Error::Invalid(
                "selected private audio carriage disagrees with the PMT",
            ));
        }
        let mut observer = Self::admitted(scope, budget, limits)?;
        observer.private_audio = Some(carriage);
        Ok(observer)
    }
}
