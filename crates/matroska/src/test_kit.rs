//! Fixtures for the unit tests that need the crate's private jobs.
use crate::BlockingSource;
use crate::configuration::{Configuration, ConfigurationJob};
use crate::ebml_kit::{element, mkv, track};
use crate::element::{ClusterCheckpoint, ElementEvent, ElementReader};
use crate::storage::usage::Pressure;
use crate::{BlockingReader, Limits, Reader, Result, step::ParseStep};
use std::sync::atomic::AtomicBool;
use triergon_core::{
    Budget, BudgetVec, Bytes, Error, InputRequest, InputWindow, SourceCapabilities, SourceId,
    WorkBudget,
};

/// The configuration of one TrackEntry with `extra` fields, read by the blocking
/// reader, so packet-job tests do not depend on the Tracks job they may test.
pub(crate) fn seed_configuration(pool: &Budget, extra: &[u8]) -> Configuration {
    seed_configuration_tracks(pool, &track(1, 1, extra))
}

/// The configuration of the TrackEntry elements `entries`, read the same way.
pub(crate) fn seed_configuration_tracks(pool: &Budget, entries: &[u8]) -> Configuration {
    let raw = mkv(&[element(0x1654ae6b, entries), element(0x1f43b675, &[])].concat());
    let reader = BlockingReader::open_in(
        BlockingSource::stream(std::io::Cursor::new(raw)),
        Limits::default(),
        pool,
    )
    .unwrap();
    let mut tracks = BudgetVec::new(pool);
    for track in reader.tracks() {
        tracks.try_push(track.clone()).unwrap();
    }
    let mut seal = ConfigurationJob::from_validated_vec(tracks, pool, 7, 3);
    match seal
        .step(&mut WorkBudget::new(1), &AtomicBool::new(false))
        .unwrap()
    {
        ParseStep::Event(value) => value,
        _ => panic!("seal"),
    }
}

/// Supply the request at its original source offset and generation.
pub(crate) fn window(request: InputRequest, bytes: Bytes) -> InputWindow {
    InputWindow::new(request.source, request.token, request.offset, bytes).unwrap()
}

pub(crate) fn envelope(
    pool: &Budget,
    source: SourceId,
    length: Option<u64>,
    random_access: bool,
    window: usize,
) -> ElementReader {
    ElementReader::new(
        pool,
        source,
        SourceCapabilities {
            length,
            random_access,
        },
        Limits::default(),
        window,
    )
    .unwrap()
}

pub(crate) fn reader(
    pool: &Budget,
    source: SourceId,
    length: Option<u64>,
    random_access: bool,
    window: usize,
) -> Reader {
    Reader::new(
        pool,
        source,
        SourceCapabilities {
            length,
            random_access,
        },
        Limits::default(),
        window,
    )
    .unwrap()
}

/// Fulfils the requested range in deliveries of at most `chunk` bytes.
pub(crate) fn feed_envelope(
    reader: &mut ElementReader,
    source: &[u8],
    request: InputRequest,
    chunk: usize,
) -> Result<()> {
    let at = usize::try_from(request.offset).unwrap();
    if at == source.len() {
        return reader.finish(request.source, request.token);
    }
    let end = source.len().min(at + chunk.min(request.maximum));
    assert!(end > at);
    let bytes = Bytes::copy_from_slice(reader.budget(), &source[at..end])?;
    reader.provide(&window(request, bytes))
}

pub(crate) fn cluster_anchor(
    mut reader: ElementReader,
    source: Vec<u8>,
    quantum: u64,
    chunk: usize,
) -> (ElementReader, ClusterCheckpoint, Vec<u8>) {
    for _ in 0..100_000 {
        match reader
            .step(&mut WorkBudget::new(quantum), &AtomicBool::new(false))
            .unwrap()
        {
            ParseStep::NeedInput(request) => {
                feed_envelope(&mut reader, &source, request, chunk).unwrap();
            }
            ParseStep::Event(ElementEvent::Start(header)) if header.id == crate::ids::CLUSTER => {
                let checkpoint = reader.cluster_checkpoint().unwrap();
                return (reader, checkpoint, source);
            }
            ParseStep::Event(_) | ParseStep::Yield => (),
            other => panic!("authored Cluster anchor: {other:?}"),
        }
    }
    panic!("Cluster anchor missing");
}

/// Checks that the owners `reader` lists add up to what its pool has charged, no
/// one else holding anything; `adapter` names the adapter's capacity in failures.
pub(crate) fn exact_floor(reader: &Reader, adapter: usize) {
    let available = reader.budget().available();
    // No caller retains any pool allocation here. One byte beyond the observed
    // exact remaining capacity must be permanent; the exact boundary must fit.
    for (requested, permanent) in [(available, false), (available + 1, true)] {
        let mut proof = Pressure::new(requested);
        let mut done = false;
        for _ in 0..100_000 {
            let mut work = WorkBudget::new(7);
            let result = proof.step(reader, reader.budget(), &mut work, &AtomicBool::new(false));
            assert!(work.spent() <= 7);
            match result {
                Ok(ParseStep::Yield) => (),
                Ok(ParseStep::Event(())) => {
                    assert!(
                        !permanent,
                        "missing operation owner (adapter capacity {adapter})"
                    );
                    done = true;
                    break;
                }
                Err(Error::Limit { requested, maximum })
                    if maximum == reader.budget().limit() && requested > maximum =>
                {
                    assert!(
                        permanent,
                        "owner counted more than once (adapter capacity {adapter})"
                    );
                    done = true;
                    break;
                }
                other => panic!("unexpected exact-floor outcome: {other:?}"),
            }
        }
        assert!(done, "bounded owner comparison did not finish");
    }
}
