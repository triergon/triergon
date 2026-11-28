//! The stream lifecycle the audio and video lanes share.
use crate::SessionState;
use triergon_core::{Error, Result};

/// Where a loaded lane is in its stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Phase {
    /// Taking input.
    Open,
    /// After end of stream: no more input, and the decoder is not drained yet.
    Ending,
    /// After end of stream, with the decoder drained.
    Drained,
    /// The decoder refused input with this error; the lane decodes nothing more until it
    /// restarts.
    Failed(Error),
}

impl Phase {
    /// Whether a lane in this phase takes another access unit; `loaded` is whether it has
    /// a decoder.
    pub(crate) fn admit(self, loaded: bool) -> Result<()> {
        match self {
            Phase::Open if loaded => Ok(()),
            Phase::Ending | Phase::Drained if loaded => {
                Err(Error::Invalid("decode lane has ended"))
            }
            _ => Err(Error::Closed),
        }
    }

    /// What a lane in this phase reports; `pending` is whether it still holds input or
    /// output.
    pub(crate) fn state(self, loaded: bool, pending: bool) -> SessionState {
        match self {
            _ if !loaded => SessionState::Idle,
            Phase::Failed(error) => SessionState::Failed(error),
            _ if pending => SessionState::Running,
            Phase::Drained => SessionState::Ended,
            Phase::Open | Phase::Ending => SessionState::Starved,
        }
    }
}

/// What a lane does when its decoder refuses an access unit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OnRefusal {
    /// The lane fails: it discards its queue, decodes nothing more and reports
    /// [`SessionState::Failed`] until it restarts.
    #[default]
    Fail,
    /// The lane drops the unit, counts it and decodes the next one. A refused end-of-stream
    /// drain ends the lane as a drained one does.
    Skip,
}

/// A lane's refusal policy and the refusals of its current stream.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Refusals {
    pub(crate) policy: OnRefusal,
    /// Refusals since the lane last restarted.
    pub(crate) count: u64,
    /// The latest of them.
    pub(crate) last: Option<Error>,
}

impl Refusals {
    /// Count `error`; what the lane does about it.
    pub(crate) fn refuse(&mut self, error: Error) -> OnRefusal {
        self.count += 1;
        self.last = Some(error);
        self.policy
    }

    /// A restart: no refusals yet, the same policy.
    pub(crate) fn clear(&mut self) {
        self.count = 0;
        self.last = None;
    }
}
