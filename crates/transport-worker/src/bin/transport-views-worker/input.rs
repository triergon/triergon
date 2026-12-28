//! What the views share: a whole input behind a cursor or reader, the arguments
//! more than one of them takes, and why an operation stops.

use std::ffi::OsString;
use std::sync::atomic::AtomicBool;

use triergon_core::source::InputReceiver;
use triergon_core::{
    Bytes, Error, InputCursor, InputRequest, InputWindow, SourceCapabilities, SourceId, WorkBudget,
};
use triergon_mpegts::PacketFormat;
use triergon_mpegts::compat::input::{InputBootstrap, InputContext, InputStep};

pub(super) const SOURCE: SourceId = SourceId(1);

pub(super) fn explain(error: impl std::fmt::Display) -> String {
    error.to_string()
}

/// Why an operation stopped before its end: a typed library refusal, which the
/// fold records, or a failure of the worker's own checks, which ends the worker.
pub(super) enum Stop {
    Refused(Error),
    Failed(String),
}

/// The detail a registered refusal names: an unsupported feature's own detail,
/// otherwise the refusal's text.
pub(super) fn refusal_detail(error: &Error) -> &'static str {
    match error {
        Error::Unsupported(detail) => detail,
        other => Box::leak(other.to_string().into_boxed_str()),
    }
}

impl From<Error> for Stop {
    fn from(error: Error) -> Self {
        Self::Refused(error)
    }
}

impl From<String> for Stop {
    fn from(failure: String) -> Self {
        Self::Failed(failure)
    }
}

impl From<std::io::Error> for Stop {
    fn from(error: std::io::Error) -> Self {
        Self::Failed(error.to_string())
    }
}

impl From<std::num::TryFromIntError> for Stop {
    fn from(error: std::num::TryFromIntError) -> Self {
        Self::Failed(error.to_string())
    }
}

impl From<&str> for Stop {
    fn from(failure: &str) -> Self {
        Self::Failed(failure.into())
    }
}

/// Splits off a trailing `--report-refusal`, with which the result line names the
/// detail of a registered refusal.
pub(super) fn report_refusal(arguments: &[OsString]) -> (bool, &[OsString]) {
    match arguments.split_last() {
        Some((last, rest)) if last == "--report-refusal" => (true, rest),
        _ => (false, arguments),
    }
}

pub(super) fn packet_format(size: Option<&str>) -> Result<PacketFormat, String> {
    match size {
        Some("188") => Ok(PacketFormat::Ts188),
        Some("192") => Ok(PacketFormat::M2ts192),
        _ => Err("expected transport packet size 188 or 192".into()),
    }
}

pub(super) fn capabilities(len: usize, random_access: bool) -> SourceCapabilities {
    SourceCapabilities {
        length: Some(len as u64),
        random_access,
    }
}

/// Answers `request` from the entity's `bytes`: the next window, or the end.
pub(super) fn supply(
    input: &mut impl InputReceiver,
    bytes: &Bytes,
    request: InputRequest,
) -> triergon_core::Result<()> {
    let start = usize::try_from(request.offset).map_err(|_| Error::Overflow)?;
    if start == bytes.len() {
        return input.finish(request.source, request.token);
    }
    let end = bytes.len().min(start.saturating_add(request.maximum));
    input.provide(&InputWindow::new(
        request.source,
        request.token,
        request.offset,
        bytes.slice(start..end)?,
    )?)
}

pub(super) fn probe_input(
    cursor: &mut InputCursor,
    bytes: &Bytes,
    format: PacketFormat,
    grant: u64,
    cancel: &AtomicBool,
) -> triergon_core::Result<Option<InputContext>> {
    let request = cursor.request();
    let window = InputWindow::new(request.source, request.token, 0, bytes.clone())?;
    cursor.provide(&window)?;
    let mut bootstrap = InputBootstrap::new(cursor, &window, format)?;
    bootstrap.observe_entity_eof(cursor, window.source, &window.token, bytes.len() as u64)?;
    loop {
        match bootstrap.poll(cursor, &mut WorkBudget::new(grant), cancel)? {
            InputStep::Ready(context) => return Ok(Some(context)),
            InputStep::Yield => {}
            InputStep::NeedEntityEof => return Ok(None),
        }
    }
}
