//! What the comparison binaries share: the commands they serve, how a view reads its
//! case and where it reports its rows.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod input;
mod rows;

pub use rows::{Rows, Word};

use std::ffi::OsString;
use std::fmt::{Debug, Display};
use std::process::ExitCode;
use std::str::FromStr;

use triergon_harness_runner::{Operation, Prepare, dispatch, failed, smoke};

/// Why a command ended without its result, as stderr shows it.
///
/// It has no `Display` of its own, which lets every error that has one convert to it.
pub struct Failure(String);

impl<E: Display> From<E> for Failure {
    fn from(error: E) -> Self {
        Self(error.to_string())
    }
}

impl Failure {
    /// A failure that shows the `Debug` form of `error`.
    pub fn debug(error: impl Debug) -> Self {
        Self(format!("{error:?}"))
    }
}

impl Debug for Failure {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str(&self.0)
    }
}

/// The result of a view or of one of its steps.
pub type Result<T = ()> = std::result::Result<T, Failure>;

/// Prepares a view from its input file and the words after it.
pub type View = for<'a> fn(&'a [u8], &[&str]) -> Result<Operation<'a>>;

/// Runs a command that has its own protocol, from its name and the words after it.
pub type Command = fn(&str, &[&str]) -> Result;

/// The commands of one comparison binary.
pub trait Worker {
    /// Each view, with the prefix of its fold, trace, bench and memory commands.
    const VIEWS: &'static [(&'static str, View)];

    /// The command `name` when it has its own protocol.
    fn command(name: &str) -> Option<Command>;
}

/// The view `name`, whose every run reports to the rows it is given.
///
/// # Errors
///
/// Never; the result lets a view end with this call.
pub fn view<'a>(
    name: &'static str,
    mut run: impl FnMut(&mut Rows<'_>) -> Result + 'a,
) -> Result<Operation<'a>> {
    Ok(Operation {
        name,
        run: Box::new(move |outcome, trace| {
            run(&mut Rows::new(outcome, trace)).map_err(|Failure(text)| text)
        }),
    })
}

/// Parse a numeric operand.
///
/// # Errors
///
/// When the operand is not a number of the wanted type.
pub fn number<T: FromStr>(operand: &str) -> Result<T> {
    operand
        .parse()
        .map_err(|_| "invalid numeric operand".into())
}

/// Refuse the words after the input file of a view that takes none.
///
/// # Errors
///
/// When there are any.
pub fn no_arguments(arguments: &[&str]) -> Result {
    require(arguments.is_empty(), "unexpected operation arguments")
}

/// Fail with `what` unless `condition` holds.
///
/// # Errors
///
/// When the condition does not hold.
pub fn require(condition: bool, what: &'static str) -> Result {
    if condition { Ok(()) } else { Err(what.into()) }
}

fn utf8(arguments: &[OsString]) -> Result<Vec<&str>> {
    arguments
        .iter()
        .map(|argument| {
            argument
                .to_str()
                .ok_or_else(|| "arguments must be UTF-8".into())
        })
        .collect()
}

fn prepare<'a, W: Worker>(
    prefix: &str,
    input: &'a [u8],
    arguments: &[OsString],
) -> std::result::Result<Operation<'a>, String> {
    let (_, view) = W::VIEWS
        .iter()
        .find(|(name, _)| *name == prefix)
        .ok_or("unknown view")?;
    utf8(arguments)
        .and_then(|arguments| view(input, &arguments))
        .map_err(|Failure(text)| text)
}

/// Serve the process arguments with the commands of `W`.
pub fn run<W: Worker>() -> ExitCode {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let command = args
        .split_first()
        .and_then(|(name, rest)| Some((name.to_str()?, rest)))
        .and_then(|(name, rest)| Some((name, W::command(name)?, rest)));
    let result = if let Some((name, command, rest)) = command {
        utf8(rest).and_then(|arguments| command(name, &arguments))
    } else {
        let views = W::VIEWS
            .iter()
            .map(|&(prefix, _)| (prefix, prepare::<W> as Prepare));
        let operations: Vec<_> = std::iter::once(("views-smoke-", smoke as Prepare))
            .chain(views)
            .collect();
        dispatch(&args, &operations).map_err(Failure::from)
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(Failure(text)) => failed(None, 2, text),
    }
}
