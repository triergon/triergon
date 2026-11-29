//! Charge a comparison input to the pool that will retain it.

use triergon_core::{Budget, Bytes, Result};

pub(crate) fn retain(pool: &Budget, bytes: Vec<u8>) -> Result<Bytes> {
    Bytes::try_from_vec(pool, bytes).map_err(|error| error.error)
}
