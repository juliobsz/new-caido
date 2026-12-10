//! Client connection observation for pending requests (`docs/specs/capture.md`:
//! one terminal outcome per direction, recorded when it is observed).
//!
//! hyper serves HTTP/1.1 without half-close, so it treats an EOF that arrives
//! while a request is pending as the client leaving and drops the request.
//! A client may legitimately half-close after a complete request (TCP FIN or a
//! TLS `close_notify`) and keep reading, so [`HalfCloseIo`] hides an EOF that
//! arrives while a request is being served:
//!
//! - A request without a body, or whose body was complete, is then a
//!   half-closed request: it is answered, the response carries
//!   `Connection: close`, and the connection closes after it.
//! - A request whose body is still incomplete is truncated: the request body
//!   pump releases the EOF to hyper, which reports the truncation as before.
//! - An EOF outside a request (idle keep-alive, or while the response body is
//!   streaming) passes straight through, so those cancellations are unchanged.
//!
//! A reset is observable whether or not an EOF came first: hyper sees it when
//! it reads, and once an EOF is hidden (hyper stops reading) [`ClientConn`]
//! peeks the raw TCP socket so a later reset still cancels the request
//! promptly. A bare FIN from a client that closed and left is
//! indistinguishable from a half-close; such a request stays pending until
//! the origin answers (the write then fails), an upstream bound or Stop.
//!
//! [`PendingExchange`] records a recorded-but-unanswered exchange as cancelled
//! by the client when the future serving it is dropped, including while its
//! `begin_exchange` is still waiting on backpressured storage.

use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio::sync::{Notify, mpsc, oneshot};

use crate::project::{
    ErrorCategory, ExchangeId, FinishExchange, NewRequest, StartedExchange, TerminalOutcome,
};

use super::http1::{ServerContext, elapsed_ms, now_ms};
use super::writer::CaptureWriter;

/// Terminal reason stored when the client leaves while its request is pending.
pub(crate) const CLIENT_GONE_REASON: &str = "client disconnected while the request was pending";
/// How often a half-closed client's socket is checked for a reset.
const RESET_PROBE_INTERVAL: Duration = Duration::from_millis(25);

// --- Shared client socket -------------------------------------------------------

/// The accepted client socket, shared between hyper (through this type) and
/// the reset probe. Reads and writes use tokio's readiness-based `try_*` I/O.
pub(crate) struct SharedTcp(Arc<TcpStream>);

impl SharedTcp {
    pub(crate) fn new(stream: TcpStream) -> (Self, Arc<TcpStream>) {
        let shared = Arc::new(stream);
        (Self(Arc::clone(&shared)), shared)
    }
}

impl AsyncRead for SharedTcp {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        loop {
            std::task::ready!(self.0.poll_read_ready(cx))?;
            match self.0.try_read(buf.initialize_unfilled()) {
                Ok(n) => {
                    buf.advance(n);
                    return Poll::Ready(Ok(()));
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {}
                Err(err) => return Poll::Ready(Err(err)),
            }
        }
    }
}

impl AsyncWrite for SharedTcp {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        loop {
            std::task::ready!(self.0.poll_write_ready(cx))?;
            match self.0.try_write(buf) {
                Ok(n) => return Poll::Ready(Ok(n)),
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {}
                Err(err) => return Poll::Ready(Err(err)),
            }
        }
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let result = socket2::SockRef::from(self.0.as_ref()).shutdown(std::net::Shutdown::Write);
        Poll::Ready(match result {
            Err(err) if err.kind() == io::ErrorKind::NotConnected => Ok(()),
            other => other,
        })
    }
}

// --- Per-connection request state ------------------------------------------------

#[derive(Default)]
struct ConnState {
    /// A request is being served (from its head until its response head).
    in_request: bool,
    /// An EOF arrived while a request was being served and was held back.
    eof_hidden: bool,
    /// The held EOF belongs to a truncated request body: report it.
    eof_released: bool,
    /// hyper's read waker while the EOF is held.
    read_waker: Option<Waker>,
}

/// Request and EOF state of one served client connection.
pub(crate) struct ClientConn {
    /// Raw client socket checked for a reset once hyper stops reading.
    tcp: Arc<TcpStream>,
    state: Mutex<ConnState>,
    eof_notify: Notify,
    half_closed: AtomicBool,
}

impl ClientConn {
    pub(crate) fn new(tcp: Arc<TcpStream>) -> Arc<Self> {
        Arc::new(Self {
            tcp,
            state: Mutex::new(ConnState::default()),
            eof_notify: Notify::new(),
            half_closed: AtomicBool::new(false),
        })
    }

    /// A connection served inside this one (an inspected TLS session) that
    /// shares the same raw client socket.
    pub(crate) fn nested(&self) -> Arc<Self> {
        Self::new(Arc::clone(&self.tcp))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ConnState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Marks a request in service; returns a guard that ends it.
    pub(crate) fn begin_request(self: &Arc<Self>) -> RequestInService {
        self.lock().in_request = true;
        RequestInService(Arc::clone(self))
    }

    /// Whether the client half-closed while a request was served; its
    /// response must close the connection.
    pub(crate) fn half_closed(&self) -> bool {
        self.half_closed.load(Ordering::Acquire)
    }

    fn eof_hidden(&self) -> bool {
        self.lock().eof_hidden
    }

    /// Resolves once an EOF has been held back for the current request.
    pub(crate) async fn eof_held(&self) {
        loop {
            let notified = self.eof_notify.notified();
            if self.eof_hidden() {
                return;
            }
            notified.await;
        }
    }

    /// The request body was incomplete when the client's EOF arrived: let
    /// hyper see it so the truncation is reported.
    pub(crate) fn release_eof(&self) {
        let waker = {
            let mut st = self.lock();
            st.eof_released = true;
            st.read_waker.take()
        };
        self.half_closed.store(false, Ordering::Release);
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    /// Resolves when the client resets its connection after half-closing it
    /// (hyper no longer reads it then). Never resolves otherwise.
    ///
    /// A reset that follows a client's FIN does not fail a read: `recv` keeps
    /// reporting the EOF. Linux and macOS record it as a pending socket error
    /// and as a lost peer address, which this probe checks. Windows reports
    /// neither until the listener writes to the connection, so there such a
    /// reset is observed only when the response is sent (or at Stop). A reset
    /// after a TLS `close_notify` without a FIN fails the read on every OS.
    pub(crate) async fn reset_after_half_close(&self) {
        self.eof_held().await;
        let mut probe = [0u8; 1];
        loop {
            match tokio::time::timeout(RESET_PROBE_INTERVAL, self.tcp.peek(&mut probe)).await {
                // EOF (the FIN already seen) or unread bytes: check whether a
                // reset arrived after it.
                Ok(Ok(_)) => {
                    if self.reset_after_eof() {
                        return;
                    }
                    tokio::time::sleep(RESET_PROBE_INTERVAL).await;
                }
                Ok(Err(err)) if err.kind() == io::ErrorKind::WouldBlock => {}
                Ok(Err(_)) => return,
                Err(_) => {}
            }
        }
    }

    fn reset_after_eof(&self) -> bool {
        if matches!(self.tcp.take_error(), Ok(Some(_)) | Err(_)) {
            return true;
        }
        matches!(
            socket2::SockRef::from(self.tcp.as_ref()).peer_addr(),
            Err(err) if err.kind() == io::ErrorKind::NotConnected
        )
    }
}

/// Ends the "request in service" window when dropped.
pub(crate) struct RequestInService(Arc<ClientConn>);

impl Drop for RequestInService {
    fn drop(&mut self) {
        self.0.lock().in_request = false;
    }
}

/// hyper's view of a client connection: hides an EOF that arrives while a
/// request is in service (see the module docs).
pub(crate) struct HalfCloseIo<T> {
    inner: T,
    conn: Arc<ClientConn>,
}

impl<T> HalfCloseIo<T> {
    pub(crate) fn new(inner: T, conn: Arc<ClientConn>) -> Self {
        Self { inner, conn }
    }
}

impl<T: AsyncRead + Unpin> AsyncRead for HalfCloseIo<T> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        {
            let mut st = this.conn.lock();
            if st.eof_hidden {
                if st.eof_released {
                    return Poll::Ready(Ok(()));
                }
                st.read_waker = Some(cx.waker().clone());
                return Poll::Pending;
            }
        }
        let before = buf.filled().len();
        let result = std::task::ready!(Pin::new(&mut this.inner).poll_read(cx, buf));
        if result.is_ok() && buf.filled().len() == before && buf.remaining() > 0 {
            let mut st = this.conn.lock();
            if st.in_request {
                st.eof_hidden = true;
                st.read_waker = Some(cx.waker().clone());
                drop(st);
                this.conn.half_closed.store(true, Ordering::Release);
                this.conn.eof_notify.notify_waiters();
                return Poll::Pending;
            }
        }
        Poll::Ready(result)
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for HalfCloseIo<T> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().inner).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

// --- Recorded exchanges awaiting their response ----------------------------------

enum Recorded {
    /// The exchange id is known.
    Known(ExchangeId),
    /// `begin_exchange` is still committing; the id arrives here.
    Beginning(oneshot::Receiver<Option<ExchangeId>>),
    Done,
}

/// Records an exchange that was (or is being) recorded but not answered as
/// cancelled by the client when the future serving it is dropped without
/// finishing it. Disarmed whenever that future returns normally: every
/// return path either finished the exchange or handed it to a body pump.
///
/// A session that is already cancelled (drain expired) or failed is left to
/// its own sweep, which records the truthful stop or storage cause.
pub(crate) struct PendingExchange {
    writer: CaptureWriter,
    drain_guard: mpsc::Sender<()>,
    recorded: Recorded,
    started_instant: Instant,
}

impl PendingExchange {
    /// Begins recording `request` in a task the caller cannot cancel half
    /// way, so a client that leaves while storage is backpressured is still
    /// recorded once the begin commits. `None` if storage refused it.
    pub(crate) async fn begin(
        ctx: &ServerContext,
        request: NewRequest,
        started_instant: Instant,
    ) -> Option<(StartedExchange, Self)> {
        let (tx, rx) = oneshot::channel();
        let writer = ctx.writer.clone();
        let task = tokio::spawn(async move {
            let result = writer.begin_exchange(request).await;
            let _ = tx.send(result.as_ref().ok().map(|s| s.exchange_id));
            result
        });
        let mut pending = Self {
            writer: ctx.writer.clone(),
            drain_guard: ctx.drain_guard.clone(),
            recorded: Recorded::Beginning(rx),
            started_instant,
        };
        match task.await {
            Ok(Ok(started)) => {
                pending.recorded = Recorded::Known(started.exchange_id);
                Some((started, pending))
            }
            _ => {
                pending.recorded = Recorded::Done;
                None
            }
        }
    }

    /// The exchange was finished or handed off; nothing to record on drop.
    pub(crate) fn disarm(mut self) {
        self.recorded = Recorded::Done;
    }
}

impl Drop for PendingExchange {
    fn drop(&mut self) {
        let recorded = std::mem::replace(&mut self.recorded, Recorded::Done);
        if matches!(recorded, Recorded::Done) {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let writer = self.writer.clone();
        let ended_at_ms = now_ms();
        let duration_ms = elapsed_ms(&self.started_instant);
        // Holding a drain guard keeps an orderly Stop waiting for this record.
        let drain_guard = self.drain_guard.clone();
        runtime.spawn(async move {
            let _drain_guard = drain_guard;
            let exchange_id = match recorded {
                Recorded::Known(id) => id,
                Recorded::Beginning(rx) => match rx.await {
                    Ok(Some(id)) => id,
                    _ => return,
                },
                Recorded::Done => return,
            };
            let health = writer.health();
            if health.is_failed() || health.is_cancelled() {
                return;
            }
            let finish = FinishExchange {
                outcome: TerminalOutcome::Interrupted,
                ended_at_ms: Some(ended_at_ms),
                duration_ms: Some(duration_ms),
                error_category: Some(ErrorCategory::ClientCancelled),
                reason: Some(CLIENT_GONE_REASON.to_string()),
            };
            // A finish that loses a race with another terminal record is
            // refused as an invalid state and does not fail the session.
            let _ = writer.finish_exchange(exchange_id, finish, true).await;
        });
    }
}
