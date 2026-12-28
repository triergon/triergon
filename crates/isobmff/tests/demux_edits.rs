//! Edit planning for every track of an opened movie.
use crate::common::roots;
use std::{io::Cursor, sync::atomic::AtomicBool};
use triergon_core::{
    Budget, Error, InputCursor, SourceId, WorkBudget,
    blocking::{Feed, seekable_capabilities},
};
use triergon_isobmff::{
    BuildStatus,
    compat::mov::edits::{DemuxEditsJob, DemuxMovie, EncodedEditLimits},
    open::{MovieOpen, OpenLimits, OpenStep},
};

const EDITED: &[u8] = include_bytes!("fixtures/range-encoded-edits/quicktime-avc.mov");

fn open(bytes: &[u8]) -> DemuxMovie {
    let pool = Budget::new(1 << 23).unwrap();
    let mut source = Cursor::new(bytes);
    let capabilities = seekable_capabilities(&mut source).unwrap();
    let mut feed = Feed::new(source, &pool).unwrap();
    let mut input = InputCursor::new(&pool, SourceId(1), capabilities, 1 << 16).unwrap();
    let mut opener = MovieOpen::new(&input, OpenLimits::default()).unwrap();
    let cancel = AtomicBool::new(false);
    loop {
        match opener
            .advance(&mut input, &mut WorkBudget::new(64), &cancel)
            .unwrap()
        {
            OpenStep::NeedInput(request) => feed.supply(&mut input, request).unwrap(),
            OpenStep::Ready => return DemuxMovie::new(opener.finish(&input).unwrap()),
            OpenStep::Root(_) | OpenStep::Yield => {}
        }
    }
}

/// Which tracks of `movie` have a plan.
fn planned(movie: &DemuxMovie) -> Result<Vec<bool>, Error> {
    let mut job = DemuxEditsJob::new(movie)?;
    while job.poll(&mut WorkBudget::new(16), &AtomicBool::new(false))? == BuildStatus::Yield {}
    Ok(job.finish()?.iter().map(Option::is_some).collect())
}

/// The payload offset of the first box of `kind` in `raw`.
fn payload(raw: &[u8], kind: &[u8; 4]) -> usize {
    raw.windows(4).position(|bytes| bytes == kind).unwrap() + 4
}

#[test]
fn an_edited_track_is_planned_and_a_refused_one_keeps_the_plain_edit() {
    assert_eq!(planned(&open(EDITED)), Ok(vec![true]));

    // The compressor name of a visual sample entry has at most 31 bytes.
    let mut refused = EDITED.to_vec();
    let entry = payload(&refused, b"avc1");
    refused[entry + 42] = 32;
    assert_eq!(planned(&open(&refused)), Ok(vec![false]));
}

#[test]
fn a_reached_limit_fails_the_job_instead_of_dropping_the_plan() {
    let mut raw = EDITED.to_vec();
    let at = payload(&raw, b"avcC");
    let grown = 1 << 20;
    for kind in [
        b"moov", b"trak", b"mdia", b"minf", b"stbl", b"stsd", b"avc1", b"avcC",
    ] {
        let size = payload(&raw, kind) - 8;
        let old = u32::from_be_bytes(raw[size..size + 4].try_into().unwrap());
        raw[size..size + 4].copy_from_slice(&(old + grown).to_be_bytes());
    }
    raw.splice(at..at, vec![0; grown as usize]);
    assert!(roots(&Budget::new(1 << 23).unwrap(), &raw).is_ok());

    let movie = open(&raw);
    let error = planned(&movie).unwrap_err();
    assert!(
        matches!(error, Error::Limit { requested, maximum: 0x10_0000 } if requested > 0x10_0000),
        "{error:?}"
    );
}

#[test]
fn the_callers_sample_limit_bounds_each_edited_track() {
    let limited = |max_samples| {
        let movie = open(EDITED);
        let mut job = DemuxEditsJob::with_limits(&movie, EncodedEditLimits { max_samples })?;
        while job.poll(&mut WorkBudget::new(16), &AtomicBool::new(false))? == BuildStatus::Yield {}
        Ok::<_, Error>(
            job.finish()?
                .iter()
                .map(Option::is_some)
                .collect::<Vec<_>>(),
        )
    };
    assert_eq!(limited(2_000_000), Ok(vec![true]));
    let error = limited(1).unwrap_err();
    assert!(
        matches!(error, Error::Policy(_) | Error::Limit { .. }),
        "{error:?}"
    );
}
