//! One outstanding native ping. The bridge owns both the timer and the pumps.

use super::WsCloseCause;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::{Notify, mpsc};
use tokio_tungstenite::tungstenite::Message;

#[derive(Default)]
pub(crate) struct Heartbeat {
    pending: AtomicU64,
    answered: Notify,
}

impl Heartbeat {
    pub(crate) fn pong(&self, payload: &[u8]) {
        let bytes = match payload.try_into() {
            Ok(bytes) => bytes,
            Err(_) => return,
        };
        let nonce = u64::from_be_bytes(bytes);
        if nonce != 0
            && self
                .pending
                .compare_exchange(nonce, 0, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        {
            self.answered.notify_one();
        }
    }

    pub(crate) async fn run(
        &self,
        timing: Option<(Duration, Duration)>,
        queue: &mpsc::WeakSender<Message>,
    ) -> WsCloseCause {
        let (interval, timeout) = match timing {
            Some(timing) => timing,
            None => return std::future::pending().await,
        };
        for nonce in 1..=u64::MAX {
            tokio::time::sleep(interval).await;
            match self.issue(queue, nonce) {
                Ok(()) => {}
                Err(cause) => return cause,
            }
            if tokio::time::timeout(timeout, self.answered.notified())
                .await
                .is_err()
            {
                return WsCloseCause::HeartbeatExpired;
            }
        }
        WsCloseCause::HeartbeatExpired
    }

    fn issue(&self, queue: &mpsc::WeakSender<Message>, nonce: u64) -> Result<(), WsCloseCause> {
        let sender = queue.upgrade().ok_or(WsCloseCause::SendersDropped)?;
        let slot = sender
            .try_reserve()
            .map_err(|_| WsCloseCause::SlowConsumer)?;
        self.pending.store(nonce, Ordering::Release);
        slot.send(Message::Ping(bytes::Bytes::copy_from_slice(
            &nonce.to_be_bytes(),
        )));
        Ok(())
    }
}
