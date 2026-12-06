/// Select over multiple channel operations with optional timeout.
///
/// # Syntax
///
/// ```ignore
/// camber::select! {
///     val = rx1 => expr1,
///     val = rx2 => expr2,
///     timeout(duration) => expr3,
/// }
/// ```
///
/// Each recv arm binds the received `Result<T, RuntimeError>` to `val`.
/// The timeout arm fires if no channel is ready within the given `Duration`.
/// All arms must produce the same type.
///
/// # Cancellation
///
/// Inside a blocking task, cancellation follows `Receiver::recv`:
///
/// - If the task is already cancelled when the macro starts, the first
///   receive arm gets `Err(Cancelled)`. No channel is read.
/// - If the cancellation wakes the select, the first receive arm gets
///   `Err(Cancelled)`. No channel is read.
/// - If an arm receives a value, that arm gets `Ok(value)`, also when the
///   task was cancelled during the wait. The next receive gets
///   `Err(Cancelled)`.
/// - If an arm's channel is closed while the task is cancelled, that arm gets
///   `Err(Cancelled)` in place of `Err(ChannelClosed)`.
/// - The timeout arm fires only when the task was not cancelled at the start
///   and no cancellation woke the select before the timeout.
#[macro_export]
macro_rules! select {
    // Internal: the result one receive arm binds. A received value is always
    // delivered. The flag is read only when the channel closed, because
    // nothing was received that cancellation could discard.
    (@received $msg:ident) => {
        match $msg {
            Ok(__value) => Ok(__value),
            Err(_) => match $crate::channel::__task_cancelled() {
                true => Err($crate::RuntimeError::Cancelled),
                false => Err($crate::RuntimeError::ChannelClosed),
            },
        }
    };
    // Internal: accumulate recv arms while retaining the first arm's typed
    // cancellation result, so the macro keeps its existing output type.
    (@build [$($arms:tt)*] [$($cancelled:tt)*] $val:ident = $rx:expr => $body:expr, $($rest:tt)*) => {
        $crate::select!(@build [
            $($arms)*
            recv($rx.as_crossbeam()) -> __msg => {
                let $val = $crate::select!(@received __msg);
                $body
            },
        ] [$($cancelled)*] $($rest)*)
    };
    // Terminal: timeout arm last
    (@build [$($arms:tt)*] [$($cancelled:tt)*] timeout($dur:expr) => $body:expr $(,)?) => {{
        let __duration = $dur;
        let __started = std::time::Instant::now();
        match (
            $crate::channel::__task_cancelled(),
            $crate::channel::__task_cancel_receiver(),
        ) {
            (true, _) => { $($cancelled)* },
            (false, Some(__cancel)) => {
                $crate::__private::crossbeam_channel::select! {
                    $($arms)*
                    recv(__cancel) -> __cancelled_signal => match __cancelled_signal {
                        Ok(()) => { $($cancelled)* },
                        Err(_) => $crate::__private::crossbeam_channel::select! {
                            $($arms)*
                            default(__duration.saturating_sub(__started.elapsed())) => { $body }
                        },
                    },
                    default(__duration) => { $body }
                }
            }
            (false, None) => $crate::__private::crossbeam_channel::select! {
                $($arms)*
                default(__duration) => { $body }
            },
        }
    }};
    // Terminal: no timeout, no more arms
    (@build [$($arms:tt)*] [$($cancelled:tt)*]) => {{
        match (
            $crate::channel::__task_cancelled(),
            $crate::channel::__task_cancel_receiver(),
        ) {
            (true, _) => { $($cancelled)* },
            (false, Some(__cancel)) => {
                $crate::__private::crossbeam_channel::select! {
                    $($arms)*
                    recv(__cancel) -> __cancelled_signal => match __cancelled_signal {
                        Ok(()) => { $($cancelled)* },
                        Err(_) => $crate::__private::crossbeam_channel::select! {
                            $($arms)*
                        },
                    },
                }
            }
            (false, None) => $crate::__private::crossbeam_channel::select! {
                $($arms)*
            },
        }
    }};

    // Entry: name the first receiver once so the cancellation arm can create
    // a correctly typed `Err(Cancelled)` without re-evaluating its expression.
    ($val:ident = $rx:expr => $body:expr, $($rest:tt)*) => {{
        let __first_receiver = &$rx;
        $crate::select!(@build [
            recv(__first_receiver.as_crossbeam()) -> __msg => {
                let $val = $crate::select!(@received __msg);
                $body
            },
        ] [{
            let $val = __first_receiver.__cancelled_receive();
            $body
        }] $($rest)*)
    }};
}
