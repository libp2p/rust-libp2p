//! Resetting substreams with an error code.
//!
//! See the [error codes specification](https://github.com/libp2p/specs/pull/623).

use std::{error::Error, fmt, io, pin::Pin};

use multistream_select::Negotiated;

/// The reason for resetting a substream, signalled to the remote.
///
/// Codes up to `0xffff` are reserved for libp2p, see the associated constants.
/// Protocols may define their own codes above this range.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct StreamErrorCode(u32);

impl StreamErrorCode {
    /// No reason provided. Equivalent to resetting a substream without an error code.
    pub const NO_ERROR: Self = Self(0);
    /// No protocol could be negotiated for the substream.
    pub const PROTOCOL_NEGOTIATION_FAILED: Self = Self(0x1000);
    /// The substream was rejected because a resource limit was hit.
    /// The remote may retry with a backoff.
    pub const RESOURCE_LIMIT_EXCEEDED: Self = Self(0x1001);
    /// The substream was rejected because of rate limiting.
    /// The remote may retry with a backoff.
    pub const RATE_LIMITED: Self = Self(0x1002);
    /// The remote violated the protocol of the substream.
    pub const PROTOCOL_VIOLATION: Self = Self(0x1003);
    /// A better transport is available for the substream.
    pub const SUPPLANTED: Self = Self(0x1004);
    /// The idle substream was garbage collected.
    pub const GARBAGE_COLLECTED: Self = Self(0x1005);
    /// The node is shutting down.
    pub const SHUTDOWN: Self = Self(0x1006);
    /// The substream was gated, most likely because the remote is blocked.
    pub const GATED: Self = Self(0x1007);
    /// The remote sent an error code that does not fit into 32 bits.
    pub const CODE_OUT_OF_RANGE: Self = Self(0x1008);

    /// Creates an error code from its numeric value.
    pub const fn new(code: u32) -> Self {
        Self(code)
    }

    /// Returns the numeric value of the error code.
    pub const fn into_u32(self) -> u32 {
        self.0
    }
}

impl From<u32> for StreamErrorCode {
    fn from(code: u32) -> Self {
        Self(code)
    }
}

impl From<StreamErrorCode> for u32 {
    fn from(code: StreamErrorCode) -> Self {
        code.0
    }
}

impl fmt::Display for StreamErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:#x}", self.0)
    }
}

/// A substream that can be reset.
pub trait ResetStream {
    /// Abruptly terminates the substream in both directions.
    ///
    /// The `code` tells the remote why the substream was reset. It is delivered on a best-effort
    /// basis: not every stream muxer is able to transmit it, and the reset itself may get lost,
    /// e.g. if the connection closes right afterwards.
    ///
    /// Data that was written but not yet received by the remote may be discarded.
    /// After calling this, the substream must not be used any further and should be dropped.
    fn reset(self: Pin<&mut Self>, code: StreamErrorCode);
}

impl<A, B> ResetStream for futures::future::Either<A, B>
where
    A: ResetStream,
    B: ResetStream,
{
    fn reset(self: Pin<&mut Self>, code: StreamErrorCode) {
        match self.as_pin_mut() {
            futures::future::Either::Left(inner) => inner.reset(code),
            futures::future::Either::Right(inner) => inner.reset(code),
        }
    }
}

impl<TInner> ResetStream for Negotiated<TInner>
where
    TInner: ResetStream,
{
    fn reset(self: Pin<&mut Self>, code: StreamErrorCode) {
        // `None` means that the negotiation failed and the inner stream is gone already.
        if let Some(inner) = self.get_pin_mut() {
            inner.reset(code)
        }
    }
}

/// The remote reset the substream.
///
/// Stream muxers report a reset as an [`io::Error`] of kind [`io::ErrorKind::ConnectionReset`]
/// that wraps this type. Use [`StreamReset::from_error`] to get hold of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamReset {
    code: StreamErrorCode,
}

impl StreamReset {
    /// Creates a [`StreamReset`] for a reset that the remote sent with the given `code`.
    pub fn new(code: StreamErrorCode) -> Self {
        Self { code }
    }

    /// The error code sent by the remote.
    ///
    /// This is [`StreamErrorCode::NO_ERROR`] if the remote did not send one, or if the stream
    /// muxer is not able to transmit error codes.
    pub fn code(&self) -> StreamErrorCode {
        self.code
    }

    /// Extracts the [`StreamReset`] from an error returned by an I/O operation on a substream.
    ///
    /// Besides the error itself, this looks at all of its sources. It hence also works for
    /// errors that wrap the original [`io::Error`], like the ones of codecs.
    pub fn from_error(error: &(dyn Error + 'static)) -> Option<Self> {
        let mut current = error;

        loop {
            if let Some(reset) = current.downcast_ref::<Self>() {
                return Some(*reset);
            }

            current = match current.downcast_ref::<io::Error>() {
                // The source of an `io::Error` is the source of the error it wraps,
                // so we need to look at the wrapped error ourselves.
                Some(io_error) => io_error.get_ref()?,
                None => current.source()?,
            };
        }
    }
}

impl fmt::Display for StreamReset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.code == StreamErrorCode::NO_ERROR {
            f.write_str("stream reset by remote")
        } else {
            write!(f, "stream reset by remote with error code {}", self.code)
        }
    }
}

impl Error for StreamReset {}

impl From<StreamReset> for io::Error {
    fn from(reset: StreamReset) -> Self {
        io::Error::new(io::ErrorKind::ConnectionReset, reset)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug)]
    struct CodecError(io::Error);

    impl fmt::Display for CodecError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("codec error")
        }
    }

    impl Error for CodecError {
        fn source(&self) -> Option<&(dyn Error + 'static)> {
            Some(&self.0)
        }
    }

    #[test]
    fn finds_reset_in_io_error() {
        let reset = StreamReset::new(StreamErrorCode::RATE_LIMITED);
        let error = io::Error::from(reset);

        assert_eq!(error.kind(), io::ErrorKind::ConnectionReset);
        assert_eq!(StreamReset::from_error(&error), Some(reset));
    }

    #[test]
    fn finds_reset_in_wrapped_errors() {
        let reset = StreamReset::new(StreamErrorCode::new(0x10000));
        let error = CodecError(io::Error::other(CodecError(reset.into())));

        assert_eq!(StreamReset::from_error(&error), Some(reset));
    }

    #[test]
    fn finds_no_reset_in_other_errors() {
        let plain = io::Error::from(io::ErrorKind::ConnectionReset);
        let custom = CodecError(io::Error::other("unrelated"));

        assert_eq!(StreamReset::from_error(&plain), None);
        assert_eq!(StreamReset::from_error(&custom), None);
    }
}
