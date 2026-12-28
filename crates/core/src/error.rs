use crate::{Backpressure, Step};
use std::{fmt, io};

/// The error of every format, codec, playback and core operation.
///
/// It is `Copy` and small: a class, with the numbers or the `&'static str` that
/// tell one cause from another. Building one allocates and formats nothing.
///
/// | Class | At fault | Can the same call succeed later? |
/// |---|---|---|
/// | [`Invalid`](Self::Invalid), [`Truncated`](Self::Truncated), [`Unsupported`](Self::Unsupported) | the media | no |
/// | [`Overflow`](Self::Overflow) | the media: a size, offset or time it declares | no |
/// | [`Misuse`](Self::Misuse), the stale and foreign input responses | the calling code | no; correct the call |
/// | [`Limit`](Self::Limit) (bytes), [`Policy`](Self::Policy) (other units) | a configured bound | only with a larger bound |
/// | [`Backpressure`](Self::Backpressure) | pool capacity now in use | yes, after charges are released |
/// | [`Allocation`](Self::Allocation), [`Transport`](Self::Transport), [`Io`](Self::Io), [`Cancelled`](Self::Cancelled) | the environment | perhaps |
/// | [`Closed`](Self::Closed) | an earlier failure or close | no |
/// | [`Internal`](Self::Internal) | this library | no; it is a defect |
///
/// `Invalid` is for the bytes of the media only. An argument or call order the
/// documentation forbids is [`Misuse`](Self::Misuse); a state the library's own
/// code should have made impossible is [`Internal`](Self::Internal).
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// The media breaks its format's syntax; the text names what.
    Invalid(&'static str),
    /// The caller passed an argument, or called in an order, that the operation's
    /// documentation forbids; the text names the broken precondition. The media
    /// is not at fault.
    Misuse(&'static str),
    /// A request for more bytes than a permanent or configured byte bound allows.
    Limit {
        /// Bytes asked for.
        requested: usize,
        /// The most a single request may take.
        maximum: usize,
    },
    /// A named limit measured in units other than bytes.
    Policy(&'static str),
    /// The requested bytes and the space currently available for them.
    Backpressure(Backpressure),
    /// The allocator refused memory the pool had granted.
    Allocation,
    /// A size, offset or time does not fit its integer type.
    Overflow,
    /// The source ended inside a structure, or before the length declared for
    /// the source. A structure that declares more bytes than its parent holds,
    /// while the source continues, is [`Invalid`](Self::Invalid).
    Truncated,
    /// The caller reported a failed source ([`SourceFailure::Transport`](crate::SourceFailure)).
    Transport,
    /// The cancellation flag was set, or the caller reported
    /// [`SourceFailure::Cancelled`](crate::SourceFailure).
    Cancelled,
    /// An input response carries the token of an earlier
    /// [`InputCursor::reset`](crate::InputCursor::reset) or of another cursor of
    /// the same pool.
    StaleGeneration {
        /// The cursor's generation.
        expected: u64,
        /// The response's generation.
        received: u64,
    },
    /// An input response answers a range request the cursor has since replaced.
    StaleRequest {
        /// The cursor's request number.
        expected: u64,
        /// The response's request number.
        received: u64,
    },
    /// An input response's token or bytes belong to another [`Budget`](crate::Budget).
    ForeignPool,
    /// An input response names another [`SourceId`](crate::SourceId) than the
    /// cursor reads.
    SourceMismatch,
    /// Valid input that uses a feature this implementation does not have; the
    /// text names it.
    Unsupported(&'static str),
    /// A [`blocking`](crate::blocking) adapter's source failed. An unexpected
    /// end of file is [`Error::Truncated`] instead.
    Io(io::ErrorKind),
    /// The owner was closed, or an earlier failure left it unusable.
    Closed,
    /// A library invariant failed. The text names the affected operation.
    Internal(&'static str),
}

/// A result whose error is [`Error`].
pub type Result<T> = std::result::Result<T, Error>;

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(reason) => write!(f, "invalid data: {reason}"),
            Self::Misuse(precondition) => write!(f, "caller misuse: {precondition}"),
            Self::Limit { requested, maximum } => {
                write!(f, "capacity request {requested} exceeds limit {maximum}")
            }
            Self::Backpressure(Backpressure {
                requested,
                available,
            }) => {
                write!(
                    f,
                    "capacity request {requested} needs released output; {available} available"
                )
            }
            Self::Policy(policy) => write!(f, "resource policy: {policy}"),
            Self::Allocation => f.write_str("allocation failed"),
            Self::Overflow => f.write_str("arithmetic overflow"),
            Self::Truncated => f.write_str("truncated input"),
            Self::Transport => f.write_str("source transport failed"),
            Self::Cancelled => f.write_str("cancelled"),
            Self::StaleGeneration { expected, received } => {
                write!(f, "stale input generation {received}; expected {expected}")
            }
            Self::StaleRequest { expected, received } => {
                write!(f, "stale input request {received}; expected {expected}")
            }
            Self::ForeignPool => f.write_str("input belongs to another allocation pool"),
            Self::SourceMismatch => f.write_str("input belongs to another source"),
            Self::Unsupported(feature) => write!(f, "unsupported: {feature}"),
            Self::Io(kind) => write!(f, "I/O: {kind}"),
            Self::Closed => f.write_str("closed"),
            Self::Internal(detail) => write!(f, "internal error: {detail}"),
        }
    }
}

// Written out: a derived `Debug` is compiled into every crate that formats an
// error, this one once.
impl fmt::Debug for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Invalid(reason) => f.debug_tuple("Invalid").field(&reason).finish(),
            Self::Misuse(precondition) => f.debug_tuple("Misuse").field(&precondition).finish(),
            Self::Limit { requested, maximum } => f
                .debug_struct("Limit")
                .field("requested", &requested)
                .field("maximum", &maximum)
                .finish(),
            Self::Policy(name) => f.debug_tuple("Policy").field(&name).finish(),
            Self::Backpressure(Backpressure {
                requested,
                available,
            }) => f
                .debug_struct("Backpressure")
                .field("requested", &requested)
                .field("available", &available)
                .finish(),
            Self::Allocation => f.write_str("Allocation"),
            Self::Overflow => f.write_str("Overflow"),
            Self::Truncated => f.write_str("Truncated"),
            Self::Transport => f.write_str("Transport"),
            Self::Cancelled => f.write_str("Cancelled"),
            Self::StaleGeneration { expected, received } => f
                .debug_struct("StaleGeneration")
                .field("expected", &expected)
                .field("received", &received)
                .finish(),
            Self::StaleRequest { expected, received } => f
                .debug_struct("StaleRequest")
                .field("expected", &expected)
                .field("received", &received)
                .finish(),
            Self::ForeignPool => f.write_str("ForeignPool"),
            Self::SourceMismatch => f.write_str("SourceMismatch"),
            Self::Unsupported(feature) => f.debug_tuple("Unsupported").field(&feature).finish(),
            Self::Io(kind) => f.debug_tuple("Io").field(&kind).finish(),
            Self::Closed => f.write_str("Closed"),
            Self::Internal(detail) => f.debug_tuple("Internal").field(&detail).finish(),
        }
    }
}

impl std::error::Error for Error {}

impl Error {
    /// The error of a caller that broke `precondition`, which names the argument
    /// or call order at fault: `"zero read quantum"`, `"feed after end of stream"`.
    #[inline]
    pub const fn misuse(precondition: &'static str) -> Self {
        Self::Misuse(precondition)
    }

    /// Checks a documented precondition of a public operation: `Ok` when `holds`,
    /// otherwise [`Misuse`](Self::Misuse) naming `precondition`.
    ///
    /// ```
    /// # use triergon_core::Error;
    /// fn chunks(len: usize) -> triergon_core::Result<usize> {
    ///     Error::require(len != 0, "zero chunk length")?;
    ///     Ok(4096 / len)
    /// }
    /// assert_eq!(chunks(0), Err(Error::Misuse("zero chunk length")));
    /// ```
    #[inline]
    pub const fn require(holds: bool, precondition: &'static str) -> Result<()> {
        if holds {
            Ok(())
        } else {
            Err(Self::Misuse(precondition))
        }
    }

    /// The error of a state this library's own code should have made impossible;
    /// `operation` names the operation that found it.
    #[inline]
    pub const fn internal(operation: &'static str) -> Self {
        Self::Internal(operation)
    }

    /// The error of a request for `requested` bytes where at most `maximum` bytes
    /// are ever allowed. A bound in another unit is a [`Policy`](Self::Policy).
    #[inline]
    pub const fn byte_limit(requested: usize, maximum: usize) -> Self {
        Self::Limit { requested, maximum }
    }

    /// The step a reader returns for this error: backpressure becomes
    /// [`Step::Backpressure`], which can clear when enough charges are released;
    /// every other error stays an error.
    #[inline]
    pub fn into_step<T>(self) -> Result<Step<T, Backpressure>> {
        match self {
            Self::Backpressure(pressure) => Ok(Step::Backpressure(pressure)),
            error => Err(error),
        }
    }
}

impl From<Backpressure> for Error {
    #[inline]
    fn from(pressure: Backpressure) -> Self {
        Self::Backpressure(pressure)
    }
}

impl From<crate::SourceFailure> for Error {
    /// The error every later read of a failed input returns.
    #[inline]
    fn from(failure: crate::SourceFailure) -> Self {
        match failure {
            crate::SourceFailure::Transport => Self::Transport,
            crate::SourceFailure::Cancelled => Self::Cancelled,
        }
    }
}

impl From<io::Error> for Error {
    fn from(value: io::Error) -> Self {
        match value.kind() {
            io::ErrorKind::UnexpectedEof => Self::Truncated,
            kind => Self::Io(kind),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Error;
    use crate::{Backpressure, Step};

    #[test]
    fn backpressure_keeps_its_text_and_becomes_a_step() {
        let pressure = Backpressure {
            requested: 3,
            available: 4,
        };
        let error = Error::from(pressure);
        assert_eq!(
            format!("{error:?}"),
            "Backpressure { requested: 3, available: 4 }"
        );
        assert_eq!(
            error.to_string(),
            "capacity request 3 needs released output; 4 available"
        );
        assert!(matches!(
            error.into_step::<()>(),
            Ok(Step::Backpressure(step)) if step == pressure
        ));
        assert_eq!(
            Error::Truncated.into_step::<()>().err(),
            Some(Error::Truncated)
        );
    }

    #[test]
    fn caller_misuse_is_its_own_class_and_never_reads_as_invalid_data() {
        assert_eq!(Error::require(true, "unused"), Ok(()));
        let error = Error::require(false, "zero read quantum").unwrap_err();
        assert_eq!(error, Error::misuse("zero read quantum"));
        assert_ne!(error, Error::Invalid("zero read quantum"));
        assert_eq!(error.to_string(), "caller misuse: zero read quantum");
        assert_eq!(format!("{error:?}"), "Misuse(\"zero read quantum\")");
        assert_eq!(error.into_step::<()>().err(), Some(error));
        assert_eq!(
            Error::byte_limit(9, 8),
            Error::Limit {
                requested: 9,
                maximum: 8
            }
        );
        assert_eq!(Error::internal("seek"), Error::Internal("seek"));
    }

    #[test]
    fn an_error_is_24_bytes_at_most_and_adds_none_to_a_result() {
        assert!(size_of::<Error>() <= 24);
        assert_eq!(size_of::<crate::Result<()>>(), size_of::<Error>());
        assert_eq!(size_of::<crate::Result<usize>>(), size_of::<Error>());
    }
}
