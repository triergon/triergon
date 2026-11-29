//! Input ownership and capabilities for finite comparison fixtures.

use triergon_core::{Budget, Bytes, Result, SourceCapabilities};

pub(crate) fn retain(pool: &Budget, bytes: Vec<u8>) -> Result<Bytes> {
    Bytes::try_from_vec(pool, bytes).map_err(|error| error.error)
}

pub(crate) fn capabilities(data: &[u8], random_access: bool) -> SourceCapabilities {
    SourceCapabilities {
        length: Some(data.len() as u64),
        random_access,
    }
}
