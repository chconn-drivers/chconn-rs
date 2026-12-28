//! The socket and the bodies of requests, as `hyper` takes them.

use std::convert::Infallible;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, ready};

use bytes::Buf;
use hyper::body::{Body, Frame, SizeHint};
use hyper::rt::ReadBufCursor;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// What a request's body and its socket tell the [`Http`](super::Http) that
/// drives them, all in one task.
#[derive(Default)]
pub(super) struct Link {
    /// Data for the body to take.
    pub next: Option<Vec<u8>>,
    /// The buffer of the data that was sent.
    pub sent: Option<Vec<u8>>,
    /// No more data comes. Unset, a body that is dropped has no end, so an
    /// insert never looks complete.
    pub last: bool,
    /// The body was taken to its end.
    pub ended: bool,
    /// The request was written to its end.
    pub sent_all: bool,
    /// Why writing failed.
    pub write_error: Option<io::Error>,
}

pub(super) fn lock(link: &Mutex<Link>) -> MutexGuard<'_, Link> {
    link.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The body of a request.
pub(super) enum ReqBody {
    /// A query, until it is taken.
    Query(Arc<Mutex<Link>>, Option<Vec<u8>>),
    /// The blocks of an insert, as they come.
    Insert(Arc<Mutex<Link>>),
}

impl Body for ReqBody {
    type Data = Piece;
    type Error = Infallible;

    /// No waker is kept: the task that sets the data polls the connection,
    /// and that polls this, each time.
    fn poll_frame(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Piece>, Infallible>>> {
        let (link, next) = match self.get_mut() {
            ReqBody::Query(link, sql) => {
                // Its length is known, so it is not asked for its end.
                let mut l = lock(link);
                (l.last, l.ended) = (true, true);
                drop(l);
                (link, sql.take())
            }
            ReqBody::Insert(link) => {
                let next = lock(link).next.take();
                (link, next)
            }
        };
        if let Some(data) = next {
            let link = link.clone();
            return Poll::Ready(Some(Ok(Frame::data(Piece { data, pos: 0, link }))));
        }
        let mut l = lock(link);
        if !l.last {
            return Poll::Pending;
        }
        l.ended = true;
        Poll::Ready(None)
    }

    fn size_hint(&self) -> SizeHint {
        match self {
            ReqBody::Query(_, sql) => {
                SizeHint::with_exact(sql.as_ref().map_or(0, |s| s.len() as u64))
            }
            ReqBody::Insert(_) => SizeHint::default(),
        }
    }
}

/// Data being sent; its buffer goes back for the next.
pub(super) struct Piece {
    data: Vec<u8>,
    pos: usize,
    link: Arc<Mutex<Link>>,
}

impl Buf for Piece {
    fn remaining(&self) -> usize {
        self.data.len() - self.pos
    }

    fn chunk(&self) -> &[u8] {
        &self.data[self.pos..]
    }

    fn advance(&mut self, n: usize) {
        assert!(n <= self.remaining());
        self.pos += n;
    }
}

impl Drop for Piece {
    fn drop(&mut self) {
        lock(&self.link).sent = Some(std::mem::take(&mut self.data));
    }
}

pub(super) trait Socket: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Socket for T {}

/// The socket. When writing fails it takes the rest for written and tells the
/// [`Link`]: a server that refuses an insert can close its side before it has
/// read all of it, and its answer is still to be read.
pub(super) struct Io {
    socket: Box<dyn Socket>,
    link: Arc<Mutex<Link>>,
}

impl Io {
    pub(super) fn new(socket: Box<dyn Socket>, link: Arc<Mutex<Link>>) -> Io {
        Io { socket, link }
    }

    fn write(
        &mut self,
        len: usize,
        f: impl FnOnce(Pin<&mut Box<dyn Socket>>) -> Poll<io::Result<usize>>,
    ) -> Poll<io::Result<usize>> {
        if lock(&self.link).write_error.is_some() {
            return Poll::Ready(Ok(len));
        }
        match ready!(f(Pin::new(&mut self.socket))) {
            Ok(n) => Poll::Ready(Ok(n)),
            Err(e) => {
                lock(&self.link).write_error = Some(e);
                Poll::Ready(Ok(len))
            }
        }
    }
}

impl hyper::rt::Read for Io {
    #[allow(unsafe_code)]
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        mut buf: ReadBufCursor<'_>,
    ) -> Poll<io::Result<()>> {
        // SAFETY: `ReadBuf` writes no uninitialized bytes to what it is given.
        let mut b = ReadBuf::uninit(unsafe { buf.as_mut() });
        ready!(Pin::new(&mut self.socket).poll_read(cx, &mut b))?;
        let n = b.filled().len();
        // SAFETY: the `ReadBuf` over the same bytes says that `n` are filled.
        unsafe { buf.advance(n) };
        if n == 0
            && let Some(e) = &lock(&self.link).write_error
        {
            return Poll::Ready(Err(io::Error::new(e.kind(), e.to_string())));
        }
        Poll::Ready(Ok(()))
    }
}

impl hyper::rt::Write for Io {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.get_mut().write(buf.len(), |s| s.poll_write(cx, buf))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let io = self.get_mut();
        ready!(io.write(0, |s| s.poll_flush(cx).map_ok(|_| 0)))?;
        // `hyper` flushes once it has written what it holds.
        let mut l = lock(&io.link);
        l.sent_all = l.ended && l.write_error.is_none();
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.socket).poll_shutdown(cx)
    }

    fn is_write_vectored(&self) -> bool {
        self.socket.is_write_vectored()
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let len = bufs.iter().map(|b| b.len()).sum();
        self.get_mut()
            .write(len, |s| s.poll_write_vectored(cx, bufs))
    }
}
