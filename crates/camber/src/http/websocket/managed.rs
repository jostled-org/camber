//! Run one authorization and then serial message invocations inside the
//! registered bridge. Cancellation drops the active invocation before leave.
use super::super::Request;
use super::{
    TerminalState, WsCloseCause, WsConn, WsInvocation, WsMessage, WsReceive, WsSender, WsSession,
};
use crate::RuntimeError;
use std::sync::Arc;
use tokio::time::{Instant, timeout, timeout_at};

pub(in crate::http) fn serve<A, AF, M, MF, L, LF>(
    request: &Request,
    conn: WsConn,
    hooks: Arc<(A, M, L)>,
) -> impl Future<Output = Result<(), RuntimeError>> + Send + use<A, AF, M, MF, L, LF>
where
    A: Fn(WsSession) -> AF + Send + Sync + 'static,
    AF: Future<Output = Result<bool, RuntimeError>> + Send + 'static,
    M: Fn(WsInvocation, WsMessage) -> MF + Send + Sync + 'static,
    MF: Future<Output = Result<(), RuntimeError>> + Send + 'static,
    L: Fn(WsSession, WsCloseCause) -> LF + Send + Sync + 'static,
    LF: Future<Output = ()> + Send + 'static,
{
    let (sender, mut receiver) = conn.split();
    let terminal = Arc::clone(&sender.terminal);
    let session = WsSession::capture(request, &terminal);
    async move {
        let (authorize, message, leave) = hooks.as_ref();
        let run = dispatch(&session, &sender, &mut receiver, authorize, message);
        let cause = settle(&terminal, run).await;
        drop((sender, receiver));
        if timeout(terminal.policy.timeout, leave(session, cause))
            .await
            .is_err()
        {
            tracing::warn!("WebSocket departure observer timed out");
        }
        Ok(())
    }
}

async fn settle(terminal: &TerminalState, run: impl Future<Output = WsCloseCause>) -> WsCloseCause {
    let cause = tokio::select! {
        biased;
        cause = terminal.closed() => return cause,
        result = crate::task::catch_panic_async(run) => result.unwrap_or(WsCloseCause::HandlerFailed),
    };
    terminal.terminate(cause);
    terminal.committed()
}

async fn dispatch<A, AF, M, MF>(
    session: &WsSession,
    sender: &WsSender,
    receiver: &mut super::WsReceiver,
    authorize: &A,
    message: &M,
) -> WsCloseCause
where
    A: Fn(WsSession) -> AF,
    AF: Future<Output = Result<bool, RuntimeError>>,
    M: Fn(WsInvocation, WsMessage) -> MF,
    MF: Future<Output = Result<(), RuntimeError>>,
{
    let budget = sender.terminal.policy.timeout;
    match timeout(budget, async { authorize(session.clone()).await }).await {
        Ok(Ok(true)) => {}
        Ok(Ok(false) | Err(_)) => return WsCloseCause::Unauthorized,
        Err(_) => return WsCloseCause::HandlerExpired,
    }
    loop {
        let item = match receiver.next_receive().await {
            WsReceive::Closed(cause) => return cause,
            WsReceive::Message(item) => item,
        };
        if let Some(cause) = sender.terminal.cause() {
            return cause;
        }
        if let Err(cause) = invoke(session, sender, item, message).await {
            return cause;
        }
        tokio::task::yield_now().await;
    }
}

async fn invoke<F: Future<Output = Result<(), RuntimeError>>>(
    session: &WsSession,
    sender: &WsSender,
    item: WsMessage,
    message: &impl Fn(WsInvocation, WsMessage) -> F,
) -> Result<(), WsCloseCause> {
    let deadline = Instant::now() + sender.terminal.policy.timeout;
    let (ctx, grant) = WsInvocation::begin(session.clone(), sender, deadline);
    let result = timeout_at(deadline, async { message(ctx, item).await }).await;
    drop(grant);
    match result {
        Ok(Ok(())) => Ok(()),
        Ok(Err(_)) => Err(WsCloseCause::HandlerFailed),
        Err(_) => Err(WsCloseCause::HandlerExpired),
    }
}
