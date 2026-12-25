// Copyright 2022 Protocol Labs.
//
// Permission is hereby granted, free of charge, to any person obtaining a
// copy of this software and associated documentation files (the "Software"),
// to deal in the Software without restriction, including without limitation
// the rights to use, copy, modify, merge, publish, distribute, sublicense,
// and/or sell copies of the Software, and to permit persons to whom the
// Software is furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in
// all copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS
// OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING
// FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER
// DEALINGS IN THE SOFTWARE.

use std::{
    io::{self},
    pin::Pin,
    task::{Context, Poll},
};

use futures::{AsyncRead, AsyncWrite};
use libp2p_core::muxing::{ResetStream, StreamErrorCode, StreamReset};

/// A single stream on a connection
pub struct Stream {
    /// A send part of the stream
    send: quinn::SendStream,
    /// A receive part of the stream
    recv: quinn::RecvStream,
    /// Whether the stream is closed or not
    close_result: Option<Result<(), io::ErrorKind>>,
}

impl Stream {
    pub(super) fn new(send: quinn::SendStream, recv: quinn::RecvStream) -> Self {
        Self {
            send,
            recv,
            close_result: None,
        }
    }
}

impl ResetStream for Stream {
    fn reset(mut self: Pin<&mut Self>, code: StreamErrorCode) {
        let code = quinn::VarInt::from_u32(code.into_u32());

        // These only fail if the respective half of the stream is finished or reset already.
        let _ = self.send.reset(code);
        let _ = self.recv.stop(code);
    }
}

fn to_stream_reset(code: quinn::VarInt) -> StreamReset {
    // QUIC allows for error codes of up to 62 bits, libp2p only for 32 bits.
    let code = u32::try_from(code.into_inner())
        .map_or(StreamErrorCode::CODE_OUT_OF_RANGE, StreamErrorCode::new);

    StreamReset::new(code)
}

/// Translates a `RESET_STREAM` from the remote into a [`StreamReset`].
fn map_read_error(error: io::Error) -> io::Error {
    let read_error = error
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<quinn::ReadError>());

    match read_error {
        Some(quinn::ReadError::Reset(code)) => to_stream_reset(*code).into(),
        _ => error,
    }
}

/// Translates a `STOP_SENDING` from the remote into a [`StreamReset`].
fn map_write_error(error: io::Error) -> io::Error {
    let write_error = error
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<quinn::WriteError>());

    match write_error {
        Some(quinn::WriteError::Stopped(code)) => to_stream_reset(*code).into(),
        _ => error,
    }
}

impl AsyncRead for Stream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        if let Some(close_result) = self.close_result
            && close_result.is_err()
        {
            return Poll::Ready(Ok(0));
        }
        AsyncRead::poll_read(Pin::new(&mut self.recv), cx, buf).map_err(map_read_error)
    }
}

impl AsyncWrite for Stream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        AsyncWrite::poll_write(Pin::new(&mut self.send), cx, buf).map_err(map_write_error)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context) -> Poll<io::Result<()>> {
        Pin::new(&mut self.send).poll_flush(cx)
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context) -> Poll<io::Result<()>> {
        if let Some(close_result) = self.close_result {
            // For some reason poll_close needs to be 'fuse'able
            return Poll::Ready(close_result.map_err(Into::into));
        }
        let close_result = futures::ready!(Pin::new(&mut self.send).poll_close(cx));
        self.close_result = Some(close_result.as_ref().map_err(|e| e.kind()).copied());
        Poll::Ready(close_result)
    }
}
