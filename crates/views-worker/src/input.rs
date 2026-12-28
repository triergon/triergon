//! How a view hands its input file to a reader.

use triergon::{
    Budget, Bytes, ContainerReader, InputRequest, InputWindow, Result, SourceCapabilities, TrackId,
    TrackInfo,
};

/// The capabilities of a source that holds exactly `data`.
pub fn capabilities(data: &[u8], random_access: bool) -> SourceCapabilities {
    SourceCapabilities {
        length: Some(data.len() as u64),
        random_access,
    }
}

/// The bytes of `input` that answer `request`, at most `maximum` of them, or `None` when
/// the request starts at or past the end.
///
/// # Errors
///
/// When `pool` cannot hold the window.
pub fn window(
    pool: &Budget,
    input: &[u8],
    request: &InputRequest,
    maximum: usize,
) -> Result<Option<InputWindow>> {
    let rest = usize::try_from(request.offset)
        .ok()
        .and_then(|at| input.get(at..))
        .unwrap_or_default();
    if rest.is_empty() {
        return Ok(None);
    }
    let length = rest.len().min(request.maximum).min(maximum);
    let bytes = Bytes::copy_from_slice(pool, &rest[..length])?;
    InputWindow::new(request.source, request.token, request.offset, bytes).map(Some)
}

/// The index `reader` gives the track `id`.
pub fn track_index(reader: &impl ContainerReader, id: TrackId) -> Option<usize> {
    (0..reader.track_count())
        .find(|&index| reader.track(index).is_some_and(|track| track.id() == id))
}
