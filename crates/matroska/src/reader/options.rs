use crate::configuration::Additions;
use crate::{Limits, PayloadOwnership};
use triergon_core::{Bytes, SourceCapabilities};

/// Input, retention and index options for an incremental Matroska reader.
///
/// The supplied pool bounds live storage. The other [Limits] bound input size
/// and work. By default, block payloads receive exact allocations.
#[derive(Debug)]
pub struct ReaderOptions {
    pub(super) capabilities: SourceCapabilities,
    pub(super) limits: Limits,
    pub(super) maximum_window: usize,
    pub(super) payload_ownership: PayloadOwnership,
    pub(super) immutable_source: Option<Bytes>,
    pub(super) additions: Additions,
}

impl ReaderOptions {
    /// Describe the input and bound its requested windows.
    pub const fn new(
        capabilities: SourceCapabilities,
        limits: Limits,
        maximum_window: usize,
    ) -> Self {
        Self {
            capabilities,
            limits,
            maximum_window,
            payload_ownership: PayloadOwnership::OwnedExact,
            immutable_source: None,
            additions: Additions::DECLARED,
        }
    }

    /// Select how a block retains the bytes supplied by the caller.
    #[must_use]
    pub const fn with_payload_ownership(mut self, policy: PayloadOwnership) -> Self {
        self.payload_ownership = policy;
        self
    }

    /// Build a bounded seek index during a complete sequential read of these
    /// immutable bytes. The reader takes the source length from the bytes and
    /// accepts random-access requests. Windows must be views of the same bytes
    /// at the requested offsets and share the reader's pool.
    pub fn for_immutable(bytes: Bytes, limits: Limits, maximum_window: usize) -> Self {
        Self {
            capabilities: SourceCapabilities {
                length: None,
                random_access: true,
            },
            limits,
            maximum_window,
            payload_ownership: PayloadOwnership::SharedBounded,
            immutable_source: Some(bytes),
            additions: Additions::DECLARED,
        }
    }

    pub(crate) const fn with_additions(mut self, additions: Additions) -> Self {
        self.additions = additions;
        self
    }
}
