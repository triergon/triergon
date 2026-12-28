//! Exercise the facade's source-side contract independently of native seeks.

use std::sync::atomic::AtomicBool;

use triergon::source::InputReceiver;
use triergon::{
    AnyReader, Budget, ContainerReader, Error, InputRequest, SourceCapabilities, SourceFailure,
    SourceFormat, SourceId, Step, WorkBudget,
};
use triergon_harness_runner::Operation;
use views_worker::{Result, require, view, words};

use super::require_format;

const SOURCE: SourceId = SourceId(1);

fn expect_request(reader: &mut AnyReader, expected: &InputRequest) -> Result {
    let step = reader.step(&mut WorkBudget::new(1 << 16), &AtomicBool::new(false))?;
    match step {
        Step::NeedInput(request)
            if request.source == SOURCE
                && request.source == expected.source
                && request.token == expected.token
                && request.offset == 0
                && request.offset == expected.offset
                && request.maximum != 0
                && request.maximum <= expected.maximum =>
        {
            Ok(())
        }
        other => {
            Err(format!("restart request {expected:?} disagrees with first step: {other:?}").into())
        }
    }
}

fn respond_with_failure(
    reader: &mut AnyReader,
    request: &InputRequest,
    failure: SourceFailure,
    error: Error,
) -> Result {
    require(
        reader.fail(SourceId(2), request.token, failure) == Err(Error::SourceMismatch),
        "a failure from a different source was not refused",
    )?;
    reader.fail(SOURCE, request.token, failure)?;
    for _ in 0..2 {
        let step = reader.step(&mut WorkBudget::new(1 << 16), &AtomicBool::new(false));
        if !matches!(step, Err(actual) if actual == error) {
            return Err(format!("source failure {failure:?} returned {step:?}").into());
        }
    }
    Ok(())
}

pub(crate) fn prepare<'a>(input: &'a [u8], args: &[&str]) -> Result<Operation<'a>> {
    let format = match args {
        ["mkv"] => SourceFormat::Matroska,
        ["mp4"] => SourceFormat::Isobmff,
        ["188"] => SourceFormat::Ts,
        ["192"] => SourceFormat::M2ts,
        _ => return Err("expected mkv, mp4, 188 or 192".into()),
    };
    require_format(input, format)?;
    let pool = Budget::new(16 << 20)?;
    view("facade-source-control", move |rows| {
        for length in [None, Some(input.len() as u64)] {
            for random_access in [false, true] {
                let caps = SourceCapabilities {
                    length,
                    random_access,
                };
                let mut reader = AnyReader::open(input, &pool, SOURCE, caps)?;
                let mut request = reader.reset()?;
                for (kind, failure, error) in [
                    (1, SourceFailure::Transport, Error::Transport),
                    (2, SourceFailure::Cancelled, Error::Cancelled),
                ] {
                    require(
                        reader.capabilities() == caps,
                        "facade changed its source capabilities",
                    )?;
                    expect_request(&mut reader, &request)?;
                    respond_with_failure(&mut reader, &request, failure, error)?;
                    let old = request;
                    request = reader.reset()?;
                    let stale = Error::StaleGeneration {
                        expected: request.token.generation(),
                        received: old.token.generation(),
                    };
                    require(
                        request.token.generation() != old.token.generation()
                            && reader.fail(SOURCE, old.token, failure) == Err(stale),
                        "a restarted reader accepted the previous generation",
                    )?;
                    let observed = reader.capabilities();
                    rows.row(
                        kind,
                        &words![observed.length.unwrap_or(0), observed.random_access],
                    )?;
                }
                expect_request(&mut reader, &request)?;
            }
        }
        Ok(())
    })
}
