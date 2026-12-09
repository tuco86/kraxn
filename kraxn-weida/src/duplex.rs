//! The transport seam: a client stream is a [`Duplex`], which a [`Dial`]
//! opens. A weida [`Requester`] dials directly; a host that routes streams
//! through nodes of its own implements [`Dial`] for its route.

use std::pin::Pin;
use std::task::{Context, Poll, ready};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use weida::{IncomingTransfer, OutgoingTransfer, ReplyStream, Requester, TransferMeta};

use crate::client::Error;

/// One stream to a server: what the client writes and what it reads. A
/// shutdown of `to` ends the client's half; dropping it without one
/// cancels the stream.
pub struct Duplex {
    pub to: Box<dyn AsyncWrite + Send + Unpin>,
    pub from: Box<dyn AsyncRead + Send + Unpin>,
}

impl Duplex {
    pub fn new(
        to: impl AsyncWrite + Send + Unpin + 'static,
        from: impl AsyncRead + Send + Unpin + 'static,
    ) -> Duplex {
        Duplex {
            to: Box::new(to),
            from: Box::new(from),
        }
    }

    /// The halves of a weida exchange: a shutdown of `to` finishes the
    /// transfer.
    pub fn weida(to: OutgoingTransfer, from: IncomingTransfer) -> Duplex {
        Duplex::new(Finishing(Some(to)), from)
    }

    /// An exchange a requester opened: its reply is awaited on the first
    /// read, so the client writes its hello before a reply exists.
    pub fn requested(to: OutgoingTransfer, reply: ReplyStream) -> Duplex {
        Duplex::new(Finishing(Some(to)), Reply::Waiting(Box::pin(reply.recv())))
    }
}

/// Opens streams to one server endpoint.
pub trait Dial: Send + Sync + 'static {
    fn open(&self) -> Pin<Box<dyn Future<Output = Result<Duplex, Error>> + Send + '_>>;
}

impl Dial for Requester {
    fn open(&self) -> Pin<Box<dyn Future<Output = Result<Duplex, Error>> + Send + '_>> {
        Box::pin(async move {
            let (to, reply) = Requester::open(self, TransferMeta::default())
                .await
                .map_err(Error::Weida)?;
            Ok(Duplex::requested(to, reply))
        })
    }
}

/// An outgoing transfer whose shutdown finishes it: a transfer dropped
/// unfinished is reset, and a reset after a FIN may still discard bytes the
/// peer has not acknowledged.
pub struct Finishing(pub Option<OutgoingTransfer>);

impl AsyncWrite for Finishing {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match self.0.as_mut() {
            Some(to) => Pin::new(to).poll_write(cx, buf),
            None => Poll::Ready(Err(std::io::ErrorKind::BrokenPipe.into())),
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.0.as_mut() {
            Some(to) => Pin::new(to).poll_flush(cx),
            None => Poll::Ready(Ok(())),
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        if let Some(to) = self.0.as_mut() {
            ready!(Pin::new(to).poll_flush(cx))?;
        }
        match self.0.take() {
            Some(to) => Poll::Ready(to.finish().map(drop).map_err(std::io::Error::from)),
            None => Poll::Ready(Ok(())),
        }
    }
}

type Waiting =
    Pin<Box<dyn Future<Output = Result<IncomingTransfer, weida::Error>> + Send + 'static>>;

/// The reply half of a requested exchange, awaited on the first read.
enum Reply {
    Waiting(Waiting),
    Ready(IncomingTransfer),
    Failed,
}

impl AsyncRead for Reply {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        loop {
            match &mut *self {
                Reply::Ready(from) => return Pin::new(from).poll_read(cx, buf),
                Reply::Failed => return Poll::Ready(Err(std::io::ErrorKind::BrokenPipe.into())),
                Reply::Waiting(reply) => match ready!(reply.as_mut().poll(cx)) {
                    Ok(from) => *self = Reply::Ready(from),
                    Err(e) => {
                        *self = Reply::Failed;
                        return Poll::Ready(Err(e.into()));
                    }
                },
            }
        }
    }
}
