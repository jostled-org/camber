use crate::RuntimeError;
use std::fmt;
use tokio::sync::mpsc as tokio_mpsc;

/// Create a bounded MPSC channel with the given capacity.
///
/// `MpscSender` sends with a blocking `send` (safe from sync camber tasks) or an
/// async `send_async`. `MpscReceiver` uses async recv (designed for
/// `spawn_async`, `spawn_local`, and `every_async`).
pub fn mpsc<T>(cap: usize) -> Result<(MpscSender<T>, MpscReceiver<T>), RuntimeError> {
    match cap {
        0 => Err(RuntimeError::InvalidArgument(
            "mpsc channel capacity must be greater than zero".into(),
        )),
        _ => {
            let (tx, rx) = tokio_mpsc::channel(cap);
            Ok((MpscSender { inner: tx }, MpscReceiver { inner: rx }))
        }
    }
}

/// Sending half of an async MPSC channel.
pub struct MpscSender<T> {
    inner: tokio_mpsc::Sender<T>,
}

impl<T> MpscSender<T> {
    /// Blocking send. Safe from sync contexts and multi-thread Tokio runtimes.
    ///
    /// A current-thread runtime cannot make progress while this call blocks,
    /// so that context is refused with `BlockingInAsyncContext` instead of
    /// allowing Tokio's `blocking_send` panic to escape a `Result` API. That
    /// choice belongs to `task::wait_blocking`, which every Tokio-backed
    /// blocking wait in the crate shares. The crossbeam-backed
    /// [`channel::sync`](crate::channel) halves predate that policy and still
    /// wait without it.
    ///
    /// On a local runtime's own thread this refuses with
    /// `BlockingInAsyncContext`: that thread runs every task, including the
    /// receiver. Use [`send_async`](Self::send_async) there.
    pub fn send(&self, value: T) -> Result<(), RuntimeError> {
        crate::task::wait_blocking(|| self.inner.blocking_send(value))?
            .map_err(|_| RuntimeError::ChannelClosed)
    }

    /// Async send. Waits without blocking the thread while the buffer is full.
    ///
    /// Returns `Err(ChannelClosed)` when the receiver is dropped. Use it from
    /// async code, and from a local runtime's tasks in place of
    /// [`send`](Self::send).
    pub async fn send_async(&self, value: T) -> Result<(), RuntimeError> {
        self.inner
            .send(value)
            .await
            .map_err(|_| RuntimeError::ChannelClosed)
    }

    /// Non-blocking send. Returns `Err(ChannelFull)` if the buffer is full.
    pub fn try_send(&self, value: T) -> Result<(), RuntimeError> {
        self.inner.try_send(value).map_err(|e| match e {
            tokio_mpsc::error::TrySendError::Full(_) => RuntimeError::ChannelFull,
            tokio_mpsc::error::TrySendError::Closed(_) => RuntimeError::ChannelClosed,
        })
    }
}

impl<T> Clone for MpscSender<T> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

impl<T> fmt::Debug for MpscSender<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MpscSender").finish()
    }
}

/// Receiving half of an async MPSC channel.
pub struct MpscReceiver<T> {
    inner: tokio_mpsc::Receiver<T>,
}

impl<T> MpscReceiver<T> {
    /// Async receive. Returns `None` when all senders are dropped.
    pub async fn recv(&mut self) -> Option<T> {
        self.inner.recv().await
    }

    /// Close the receiver. Remaining buffered messages can still be received.
    pub fn close(&mut self) {
        self.inner.close();
    }
}

impl<T> fmt::Debug for MpscReceiver<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MpscReceiver").finish()
    }
}
