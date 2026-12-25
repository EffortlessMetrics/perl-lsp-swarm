//! Outbound message channel
//!
//! Decouples message serialization from I/O by sending outbound messages through
//! a bounded channel to a dedicated writer thread. This eliminates the writer
//! lock as a contention point and enables concurrent handler execution.
//!
//! ## Backpressure policy
//!
//! The channel capacity is capped at [`OUTBOUND_CAPACITY`] (matching the inbound
//! scheduler queues in `runtime/scheduler.rs`). Producers call [`try_send`] — the
//! non-blocking variant — so they never block or deadlock when the channel is full.
//! When the channel is full, `send_*` methods return [`io::ErrorKind::WouldBlock`],
//! signalling that the client is not consuming messages fast enough. Callers that
//! propagate this error via `?` will tear down the request, which is the correct
//! backpressure response: a client that can't keep up should not receive more work.
//!
//! ## Deadlock analysis
//!
//! `try_send` is non-blocking — it never waits on the consumer. Producers take
//! the short admission-gate lock to snapshot the shared sender and perform
//! `try_send`, and — on a closed gate — record a refused required response
//! before releasing. Exit settlement acquires the same lock after the writer
//! wait so that increment is visible. The writer thread never takes that gate.
//! The writer thread holds the `output` lock (for `spawn_writer_shared`) only
//! while performing the actual write, and it reads from the channel via the
//! bounded wait of `recv_bounded` (`try_recv`, then a wait on [`EgressWake`]
//! while empty) with no other lock held. Producers take the wake lock only to
//! set its flag, never while waiting. Therefore there is no circular
//! lock+channel dependency. The wait's time limit also guarantees egress
//! progress even when a wakeup is lost (#17347).

#[cfg(test)]
use crate::protocol::JsonRpcId;
use crate::protocol::JsonRpcResponse;
use crate::runtime::types::ServerRequestId;
use crate::transport::frame;
use serde_json::{Value, json};
use std::io::{self, Write};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::thread;
use std::time::Duration;

/// Capacity of the bounded outbound message channel.
///
/// Matches the `QUEUE_CAPACITY` constant in `runtime/scheduler.rs` (64) so that
/// the outbound queue applies the same memory budget as the inbound queues.
/// A slow or disconnected client will fill this buffer before backpressure kicks
/// in, bounding peak memory usage for outbound messages to roughly
/// 64 × (max serialized message size).
pub(crate) const OUTBOUND_CAPACITY: usize = 64;

/// An outbound LSP message (response, notification, or server→client request).
pub(crate) enum OutboundMessage {
    /// JSON-RPC response to a client request.
    Response(JsonRpcResponse),
    /// JSON-RPC notification (no id, no response expected).
    Notification { method: String, params: Value },
    /// JSON-RPC request from server to client (has id, expects response).
    Request { id: ServerRequestId, method: String, params: Value },
}

/// Trait abstracting the outbound message channel.
///
/// This trait decouples LSP handlers from the concrete `OutboundSender`,
/// enabling unit tests to use a mock sink without constructing the full
/// 60-field `LspServer`. Production code uses `OutboundSender`; tests
/// use `RecordingSink` or their own implementations (#5015 PR-1).
///
/// The trait intentionally mirrors the three `send_*` methods on
/// `OutboundSender` so the production impl is a zero-cost passthrough.
pub(crate) trait OutboundSink {
    /// Send a JSON-RPC response to the client.
    fn send_response(&self, response: JsonRpcResponse) -> io::Result<()>;

    /// Send a JSON-RPC notification to the client.
    fn send_notification(&self, method: &str, params: Value) -> io::Result<()>;

    /// Send a server→client JSON-RPC request.
    fn send_request(&self, id: ServerRequestId, method: &str, params: Value) -> io::Result<()>;
}

/// Recording sink for tests — captures all sent messages for assertions.
#[cfg(test)]
pub(crate) struct RecordingSink {
    pub messages: std::sync::Mutex<Vec<OutboundMessage>>,
}

// This RecordingSink test helper is `#[cfg(test)]`-only and uses `unwrap()`
// on its own private mutex, which is never contended across a panic
// boundary; the workspace-wide deny is a production-code rule.
#[cfg(test)]
#[allow(clippy::unwrap_used)]
impl RecordingSink {
    pub(crate) fn new() -> Self {
        Self { messages: std::sync::Mutex::new(Vec::new()) }
    }

    /// Drain and return all recorded messages.
    pub(crate) fn drain(&self) -> Vec<OutboundMessage> {
        std::mem::take(&mut *self.messages.lock().unwrap())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
impl OutboundSink for RecordingSink {
    fn send_response(&self, response: JsonRpcResponse) -> io::Result<()> {
        self.messages.lock().unwrap().push(OutboundMessage::Response(response));
        Ok(())
    }

    fn send_notification(&self, method: &str, params: Value) -> io::Result<()> {
        self.messages
            .lock()
            .unwrap()
            .push(OutboundMessage::Notification { method: method.to_string(), params });
        Ok(())
    }

    fn send_request(&self, id: ServerRequestId, method: &str, params: Value) -> io::Result<()> {
        self.messages.lock().unwrap().push(OutboundMessage::Request {
            id,
            method: method.to_string(),
            params,
        });
        Ok(())
    }
}

/// Tells an idle writer thread that the channel changed.
///
/// The flag is set under the lock after the channel changed, so a writer that
/// saw an empty channel just before a send does not go to sleep on it.
#[derive(Default)]
struct EgressWake {
    pending: parking_lot::Mutex<bool>,
    changed: parking_lot::Condvar,
}

impl EgressWake {
    fn signal(&self) {
        *self.pending.lock() = true;
        self.changed.notify_one();
    }

    /// Wait until signalled, or for at most `limit`.
    fn wait(&self, limit: Duration) {
        let mut pending = self.pending.lock();
        if !*pending {
            self.changed.wait_for(&mut pending, limit);
        }
        *pending = false;
    }
}

/// Wakes the writer when dropped, so channel close is noticed at once.
struct WakeOnDrop(Arc<EgressWake>);

impl Drop for WakeOnDrop {
    fn drop(&mut self) {
        self.0.signal();
    }
}

/// The channel's one sender together with the writer's wake signal.
///
/// Field order matters: `tx` drops first, so the writer wakes to a channel
/// that is already closed.
struct AdmittedSender {
    tx: tokio::sync::mpsc::Sender<OutboundMessage>,
    wake: WakeOnDrop,
}

impl AdmittedSender {
    fn try_send(&self, message: OutboundMessage) -> io::Result<()> {
        self.tx.try_send(message).map_err(map_try_send_error)?;
        self.wake.0.signal();
        Ok(())
    }
}

/// Cloneable handle for sending outbound messages.
///
/// Multiple tasks/threads can hold a clone and send concurrently;
/// all messages are serialized by the single writer thread.
#[derive(Clone)]
pub(crate) struct OutboundSender {
    /// The only sender admitted to the writer channel. Clones share this gate
    /// so shutdown can close admission for every producer at once.
    gate: Arc<parking_lot::Mutex<Option<AdmittedSender>>>,
    completion: Arc<WriterCompletion>,
}

/// A background observer may publish a notification while the session lives,
/// without keeping the outbound writer alive during server shutdown.
pub(crate) struct WeakOutboundSender {
    gate: std::sync::Weak<parking_lot::Mutex<Option<AdmittedSender>>>,
}

impl WeakOutboundSender {
    pub(crate) fn send_notification(&self, method: &str, params: Value) -> io::Result<()> {
        if let Some(reason) = crate::protocol::method_direction::outbound_rejection(method) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("outbound notification `{method}` {reason}"),
            ));
        }
        let gate = self
            .gate
            .upgrade()
            .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "outbound channel closed"))?;
        let gate = gate.lock();
        let tx = gate
            .as_ref()
            .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "outbound channel closed"))?;
        tx.try_send(OutboundMessage::Notification { method: method.to_string(), params })
    }
}

#[derive(Default)]
struct WriterCompletion {
    outcome: parking_lot::Mutex<Option<WriterTerminalOutcome>>,
    ready: parking_lot::Condvar,
    failed: AtomicBool,
    failure_notify: tokio::sync::Notify,
    /// Required responses refused after [`OutboundSender::close_admission`].
    /// These never entered the writer channel, so they cannot appear on
    /// [`WriterTerminalOutcome`].
    rejected_required: AtomicUsize,
}

impl WriterCompletion {
    fn publish(&self, outcome: WriterTerminalOutcome) {
        let io_failure = outcome.is_io_failure();
        // Publish the outcome before arming the failure wake: the serving
        // loop snapshots the terminal outcome to log it at teardown (#18349),
        // so `failed` must never be observable before the outcome it
        // promises. The `Release` store below and the snapshot's `Acquire`
        // load give that snapshot its happens-before edge.
        let mut slot = self.outcome.lock();
        let store = match slot.as_ref() {
            // First causal I/O failure is sticky (#8088 / #8402).
            Some(existing) if existing.is_io_failure() => false,
            // A settled normal close must not be rewritten by a duplicate
            // terminal transition.
            Some(_) if !outcome.is_io_failure() => false,
            None => {
                *slot = Some(outcome);
                true
            }
            Some(_) => {
                // A later sink I/O failure still dominates normal close.
                *slot = Some(outcome);
                true
            }
        };
        if !store {
            return;
        }
        drop(slot);
        if io_failure {
            self.failed.store(true, Ordering::Release);
            self.failure_notify.notify_waiters();
        }
        self.ready.notify_all();
    }

    fn signal_failure(&self) {
        self.failed.store(true, Ordering::Release);
        self.failure_notify.notify_waiters();
    }

    async fn failure_notified(&self) {
        let notified = self.failure_notify.notified();
        if !self.failed.load(Ordering::Acquire) {
            notified.await;
        }
    }

    fn wait(&self, timeout: Duration) -> Option<WriterTerminalOutcome> {
        let mut outcome = self.outcome.lock();
        if outcome.is_none() {
            self.ready.wait_for(&mut outcome, timeout);
        }
        outcome.clone()
    }

    fn record_rejected_required(&self) {
        self.rejected_required.fetch_add(1, Ordering::Release);
    }

    fn rejected_required(&self) -> usize {
        self.rejected_required.load(Ordering::Acquire)
    }
}

/// Map a [`tokio::sync::mpsc::error::TrySendError`] to an [`io::Error`].
///
/// - `Closed` → `BrokenPipe` (writer thread has exited)
/// - `Full`   → `WouldBlock` (client is not consuming fast enough; caller should
///   propagate this to tear down the in-flight request — the correct backpressure
///   response)
fn map_try_send_error<T>(e: tokio::sync::mpsc::error::TrySendError<T>) -> io::Error {
    match e {
        tokio::sync::mpsc::error::TrySendError::Full(_) => {
            io::Error::new(io::ErrorKind::WouldBlock, "outbound channel full")
        }
        tokio::sync::mpsc::error::TrySendError::Closed(_) => {
            io::Error::new(io::ErrorKind::BrokenPipe, "outbound channel closed")
        }
    }
}

impl OutboundSender {
    pub(crate) fn downgrade(&self) -> WeakOutboundSender {
        WeakOutboundSender { gate: Arc::downgrade(&self.gate) }
    }
    fn from_parts(
        tx: tokio::sync::mpsc::Sender<OutboundMessage>,
        completion: Arc<WriterCompletion>,
        wake: Arc<EgressWake>,
    ) -> Self {
        let sender = AdmittedSender { tx, wake: WakeOnDrop(wake) };
        Self { gate: Arc::new(parking_lot::Mutex::new(Some(sender))), completion }
    }

    #[cfg(test)]
    fn from_tx(tx: tokio::sync::mpsc::Sender<OutboundMessage>) -> Self {
        Self::from_parts(tx, Arc::default(), Arc::default())
    }

    fn try_send(&self, message: OutboundMessage) -> io::Result<()> {
        let gate = self.gate.lock();
        let tx = gate
            .as_ref()
            .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "outbound channel closed"))?;
        tx.try_send(message)
    }

    /// Close admission for every clone and wait briefly for admitted output.
    /// A timeout is deliberately unsettled: callers must not report successful
    /// output settlement when the sink is still blocked.
    pub(crate) fn close_and_wait(&self, timeout: Duration) -> Option<WriterTerminalOutcome> {
        self.close_admission();
        self.completion.wait(timeout)
    }

    /// Close admission, wait for the writer, and join refused required
    /// responses that lost the race with that close (#16655).
    ///
    /// The refused-required snapshot takes the admission gate after the
    /// writer wait so a producer that already observed the closed gate
    /// finishes recording that refusal before the load. A producer that
    /// first enters [`Self::send_response`] after this function returns
    /// is after settlement; `process::exit` follows.
    pub(crate) fn settle_for_exit(&self, timeout: Duration) -> ExitSettlement {
        let writer = self.close_and_wait(timeout);
        ExitSettlement { writer, rejected_required: self.snapshot_rejected_required() }
    }

    /// Load refused required responses only after producers that already
    /// hold the gate have recorded or abandoned that observation.
    fn snapshot_rejected_required(&self) -> usize {
        let _gate = self.gate.lock();
        self.completion.rejected_required()
    }

    /// Stop producers before the scheduler begins its cooperative drain.
    ///
    /// This is intentionally separate from [`Self::close_and_wait`]: a
    /// transport failure must first make response admission terminal, while
    /// already accepted output still gets the normal writer settlement path.
    pub(crate) fn close_admission(&self) {
        self.gate.lock().take();
    }

    /// Send a JSON-RPC response.
    pub fn send_response(&self, response: JsonRpcResponse) -> io::Result<()> {
        // Keep admission closure in the same critical section as the failed
        // required-response send. Otherwise another producer can observe the
        // still-open gate between `try_send` and `gate.take()`.
        let mut gate = self.gate.lock();
        let Some(tx) = gate.as_ref() else {
            // Hold the gate across the increment so [`Self::settle_for_exit`]
            // cannot snapshot a stale zero between this observation and the
            // counter update (#16655).
            self.completion.record_rejected_required();
            drop(gate);
            // A required response refused by closed admission is a delivery
            // failure: serving must learn of it through the same signal as a
            // failed send, or it keeps serving against a dead sink (#18449).
            self.completion.signal_failure();
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "outbound channel closed"));
        };
        let result = tx.try_send(OutboundMessage::Response(response));
        if result.is_err() {
            gate.take();
            drop(gate);
            self.completion.signal_failure();
        }
        result
    }

    pub(crate) async fn response_failure_notified(&self) {
        self.completion.failure_notified().await;
    }

    /// Snapshot the writer's terminal outcome without waiting (#18349).
    ///
    /// `None` means the writer thread has settled no I/O failure yet: serving
    /// was torn down by an admission-path failure signal (`signal_failure`
    /// from a refused required response) with no sink I/O failure settled —
    /// a pending writer write may still settle later, so no writer-health or
    /// transport-cause attribution may be drawn from `None`. `Some(outcome)`
    /// is the writer's first causal termination, published before the
    /// failure wake (see [`WriterCompletion::publish`]), so a failure wake
    /// never observes `None` from this snapshot.
    pub(crate) fn terminal_outcome_snapshot(&self) -> Option<WriterTerminalOutcome> {
        self.completion.outcome.lock().clone()
    }

    pub(crate) fn response_delivery_failed(&self) -> bool {
        self.completion.failed.load(Ordering::Acquire)
    }

    /// Send a JSON-RPC notification.
    ///
    /// Method-direction admission (#8896 §3): a frame whose method is
    /// positively registered client→server can only be a reversed-direction
    /// bug, so it is refused here instead of reaching the client.
    pub fn send_notification(&self, method: &str, params: Value) -> io::Result<()> {
        if let Some(reason) = crate::protocol::method_direction::outbound_rejection(method) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("outbound notification `{method}` {reason}"),
            ));
        }
        self.try_send(OutboundMessage::Notification { method: method.to_string(), params })
    }

    /// Send a server→client JSON-RPC request.
    ///
    /// Method-direction admission (#8896 §3), mirroring [`Self::send_notification`].
    pub(crate) fn send_request(
        &self,
        id: ServerRequestId,
        method: &str,
        params: Value,
    ) -> io::Result<()> {
        if let Some(reason) = crate::protocol::method_direction::outbound_rejection(method) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("outbound request `{method}` {reason}"),
            ));
        }
        self.try_send(OutboundMessage::Request { id, method: method.to_string(), params })
    }
}

impl OutboundSink for OutboundSender {
    fn send_response(&self, response: JsonRpcResponse) -> io::Result<()> {
        OutboundSender::send_response(self, response)
    }

    fn send_notification(&self, method: &str, params: Value) -> io::Result<()> {
        OutboundSender::send_notification(self, method, params)
    }

    fn send_request(&self, id: ServerRequestId, method: &str, params: Value) -> io::Result<()> {
        OutboundSender::send_request(self, id, method, params)
    }
}

/// Create an `OutboundSender` backed by a writer thread.
///
/// Returns the sender handle and a join-handle for the writer thread.
/// The writer thread runs until the last sender is dropped (channel closes),
/// then resolves to its [`WriterTerminalOutcome`] so connection/session
/// settlement can retain the first causal transport failure (#8402).
pub(crate) fn spawn_writer(
    output: Box<dyn Write + Send>,
) -> (OutboundSender, thread::JoinHandle<WriterTerminalOutcome>) {
    let (tx, rx) = tokio::sync::mpsc::channel(OUTBOUND_CAPACITY);
    let completion = Arc::new(WriterCompletion::default());
    let thread_completion = Arc::clone(&completion);
    let wake = Arc::new(EgressWake::default());
    let thread_wake = Arc::clone(&wake);
    let handle = thread::spawn(move || {
        let outcome = writer_loop_batched(rx, &thread_wake, output);
        thread_completion.publish(outcome.clone());
        outcome
    });
    (OutboundSender::from_parts(tx, completion, wake), handle)
}

/// Create an `OutboundSender` backed by a shared `Arc<Mutex<Box<dyn Write + Send>>>`.
///
/// Backward-compatible variant for `with_output()` constructors.
pub(crate) fn spawn_writer_shared(
    output: std::sync::Arc<parking_lot::Mutex<Box<dyn Write + Send>>>,
) -> (OutboundSender, thread::JoinHandle<WriterTerminalOutcome>) {
    let (tx, rx) = tokio::sync::mpsc::channel(OUTBOUND_CAPACITY);
    let completion = Arc::new(WriterCompletion::default());
    let thread_completion = Arc::clone(&completion);
    let wake = Arc::new(EgressWake::default());
    let thread_wake = Arc::clone(&wake);
    let handle = thread::spawn(move || {
        let outcome = writer_loop_batched_shared(rx, &thread_wake, output);
        thread_completion.publish(outcome.clone());
        outcome
    });
    (OutboundSender::from_parts(tx, completion, wake), handle)
}

/// Create an already-closed sender for shutdown replacement paths.
pub(crate) fn closed_sender() -> OutboundSender {
    let (tx, rx) = tokio::sync::mpsc::channel(1);
    drop(rx);
    OutboundSender::from_parts(tx, Arc::default(), Arc::default())
}

/// Terminal outcome of the outbound writer thread (#8402).
///
/// The writer loop stops at its first sink I/O failure and records that first
/// causal outcome; later channel-closed observations by producers (`BrokenPipe`
/// from [`map_try_send_error`]) can never overwrite it, because the thread has
/// already exited with the outcome fixed.
///
/// A distinct `shutdown` outcome is intentionally absent: the writer's only
/// termination signal today is channel close (whether from Drop settlement or
/// an explicit shutdown path), which maps to [`WriterTerminalOutcome::NormalClose`]
/// when no I/O failure occurred. Runtime shutdown ownership (#8388) can layer an
/// explicit distinction on top without changing this shape.
///
/// [`NormalClose`] is the writer's view of *admitted* work only. A required
/// response refused after [`OutboundSender::close_admission`] never reaches
/// this enum; join it at exit via [`ExitSettlement`] (#16655).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WriterTerminalOutcome {
    /// The channel closed and every *admitted* batch was written and flushed
    /// with no I/O failure. This is not proof that every produced response
    /// was admitted.
    NormalClose,
    /// `write_all` failed. The `batch_messages` accepted messages coalesced
    /// into the failed batch (`batch_bytes` frame bytes) were not confirmed
    /// delivered; `queued` messages were accepted by the channel but never
    /// attempted.
    WriteFailed { kind: io::ErrorKind, queued: usize, batch_messages: usize, batch_bytes: usize },
    /// `write_all` succeeded but `flush` failed. The `batch_messages` accepted
    /// messages (`batch_bytes` frame bytes) were handed to the sink but
    /// delivery is not confirmed; `queued` messages were accepted by the
    /// channel but never attempted.
    FlushFailed { kind: io::ErrorKind, queued: usize, batch_messages: usize, batch_bytes: usize },
}

impl WriterTerminalOutcome {
    /// True only when the writer terminated on an outbound sink I/O failure.
    /// Normal close/shutdown is non-error.
    pub(crate) fn is_io_failure(&self) -> bool {
        !matches!(self, WriterTerminalOutcome::NormalClose)
    }

    /// Conservative count of *admitted* messages that may not have been
    /// delivered, or `None` when the writer closed normally with every
    /// admitted batch written and flushed. Responses refused after
    /// admission close are counted on [`ExitSettlement`], not here.
    /// The exact messages coalesced into the failed batch plus the
    /// still-queued depth are counted; message payloads are never retained
    /// (bounded context). Messages accepted by producers between the queued
    /// snapshot and the sink failure are not counted, so the result stays a
    /// lower bound on accepted-but-unconfirmed work.
    pub(crate) fn possibly_undelivered_messages(&self) -> Option<usize> {
        match self {
            WriterTerminalOutcome::NormalClose => None,
            WriterTerminalOutcome::WriteFailed { queued, batch_messages, .. } => {
                Some(queued + batch_messages)
            }
            WriterTerminalOutcome::FlushFailed { queued, batch_messages, .. } => {
                Some(queued + batch_messages)
            }
        }
    }

    /// Structured settlement evidence at connection/session shutdown (#8402).
    /// The writer thread itself never blocks on reporting; the joining thread
    /// consumes the terminal outcome at settlement time.
    pub(crate) fn report_settlement(&self) {
        if !self.is_io_failure() {
            tracing::debug!("outbound writer settled: normal channel close, no I/O failure");
            return;
        }
        let (phase, kind, queued, batch_messages, batch_bytes) = match self {
            WriterTerminalOutcome::NormalClose => return,
            WriterTerminalOutcome::WriteFailed { kind, queued, batch_messages, batch_bytes } => {
                ("write", kind, queued, batch_messages, batch_bytes)
            }
            WriterTerminalOutcome::FlushFailed { kind, queued, batch_messages, batch_bytes } => {
                ("flush(written-bytes-unconfirmed)", kind, queued, batch_messages, batch_bytes)
            }
        };
        tracing::error!(
            phase,
            error_kind = %kind,
            queued_messages = queued,
            batch_messages = batch_messages,
            batch_bytes = batch_bytes,
            possibly_undelivered = ?self.possibly_undelivered_messages(),
            "outbound writer settled: transport I/O failure; accepted messages may not have been delivered"
        );
    }
}

/// Writer outcome plus required responses refused after admission close.
///
/// Used at process exit so a `NormalClose` cannot be reported as full
/// delivery when a produced response lost the race with `close_admission`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ExitSettlement {
    pub(crate) writer: Option<WriterTerminalOutcome>,
    pub(crate) rejected_required: usize,
}

impl ExitSettlement {
    /// True only when the writer flushed every admitted batch and no
    /// required response was refused after admission close.
    pub(crate) fn is_clean_delivery(&self) -> bool {
        matches!(self.writer, Some(WriterTerminalOutcome::NormalClose))
            && self.rejected_required == 0
    }

    pub(crate) fn report(&self) {
        if self.is_clean_delivery() {
            tracing::debug!("outbound writer settled: normal channel close, no I/O failure");
            return;
        }
        match self.writer.as_ref() {
            Some(WriterTerminalOutcome::NormalClose) => {
                tracing::error!(
                    rejected_required = self.rejected_required,
                    "outbound writer settled: channel closed while required responses were refused admission"
                );
            }
            Some(outcome) => outcome.report_settlement(),
            None => {
                tracing::error!(
                    rejected_required = self.rejected_required,
                    "outbound writer did not settle before process exit"
                );
            }
        }
    }
}

/// Longest time an idle writer waits before it checks the channel by itself.
///
/// Every send wakes the writer through [`EgressWake`], so this limit does not
/// normally delay a message. It is the backstop for #17347: the parked-thread
/// wakeup of `blocking_recv` was observed to be lost under heavy thread churn.
/// An initialize response was admitted to the channel and logged as outgoing,
/// yet the bytes only reached stdout when the next inbound frame's `try_send`
/// released the parked receiver, hanging every spec-compliant client that
/// waits for `InitializeResult` before sending anything else. With the limit,
/// a lost wakeup costs at most this long.
///
/// Do not replace the wake with a plain sleep: every response then waits for
/// the next tick, which made hover and go-to-definition several times slower.
const EGRESS_IDLE_LIMIT: Duration = Duration::from_millis(50);

/// Receive the next outbound message with a bounded idle wait.
///
/// Fast path: [`tokio::sync::mpsc::Receiver::try_recv`] picks up whatever is
/// already queued. When the queue is empty, wait for a wake or for
/// [`EGRESS_IDLE_LIMIT`], whichever comes first, and look again. Returns `None`
/// only after the channel is closed and fully drained, matching
/// `blocking_recv`'s termination semantics.
fn recv_bounded(
    rx: &mut tokio::sync::mpsc::Receiver<OutboundMessage>,
    wake: &EgressWake,
) -> Option<OutboundMessage> {
    recv_with_limit(rx, wake, EGRESS_IDLE_LIMIT)
}

fn recv_with_limit(
    rx: &mut tokio::sync::mpsc::Receiver<OutboundMessage>,
    wake: &EgressWake,
    limit: Duration,
) -> Option<OutboundMessage> {
    loop {
        match rx.try_recv() {
            Ok(msg) => return Some(msg),
            Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => return None,
            Err(tokio::sync::mpsc::error::TryRecvError::Empty) => wake.wait(limit),
        }
    }
}

/// Receive loop with message batching.
///
/// Drains the channel and writes all immediately-available messages
/// in a single write+flush cycle, reducing syscalls under burst load.
///
/// Returns the first causal terminal outcome: the loop exits at the first
/// sink I/O failure, so later producer observations cannot overwrite it.
fn writer_loop_batched(
    mut rx: tokio::sync::mpsc::Receiver<OutboundMessage>,
    wake: &EgressWake,
    mut output: Box<dyn Write + Send>,
) -> WriterTerminalOutcome {
    let mut batch_buf = Vec::with_capacity(4096);
    while let Some(msg) = recv_bounded(&mut rx, wake) {
        let mut batch_messages = 1usize;
        // Serialize first message.
        let bytes = serialize_message(&msg);
        let framed = frame(&bytes);
        batch_buf.extend_from_slice(&framed);

        // Drain any immediately available messages (coalescing).
        while let Ok(msg) = rx.try_recv() {
            let bytes = serialize_message(&msg);
            let framed = frame(&bytes);
            batch_buf.extend_from_slice(&framed);
            batch_messages += 1;
        }

        // Single write+flush for the whole batch.
        let queued = rx.len();
        if let Err(e) = output.write_all(&batch_buf) {
            return WriterTerminalOutcome::WriteFailed {
                kind: e.kind(),
                queued,
                batch_messages,
                batch_bytes: batch_buf.len(),
            };
        }
        if let Err(e) = output.flush() {
            return WriterTerminalOutcome::FlushFailed {
                kind: e.kind(),
                queued,
                batch_messages,
                batch_bytes: batch_buf.len(),
            };
        }
        batch_buf.clear();
    }
    WriterTerminalOutcome::NormalClose
}

/// Receive loop with message batching for shared writer.
///
/// Same coalescing strategy as [`writer_loop_batched`] but acquires the
/// shared lock once per batch rather than once per message.
fn writer_loop_batched_shared(
    mut rx: tokio::sync::mpsc::Receiver<OutboundMessage>,
    wake: &EgressWake,
    output: std::sync::Arc<parking_lot::Mutex<Box<dyn Write + Send>>>,
) -> WriterTerminalOutcome {
    let mut batch_buf = Vec::with_capacity(4096);
    while let Some(msg) = recv_bounded(&mut rx, wake) {
        let mut batch_messages = 1usize;
        // Serialize first message.
        let bytes = serialize_message(&msg);
        let framed = frame(&bytes);
        batch_buf.extend_from_slice(&framed);

        // Drain any immediately available messages (coalescing).
        while let Ok(msg) = rx.try_recv() {
            let bytes = serialize_message(&msg);
            let framed = frame(&bytes);
            batch_buf.extend_from_slice(&framed);
            batch_messages += 1;
        }

        // Acquire lock once for the entire batch.
        let mut out = output.lock();
        let queued = rx.len();
        if let Err(e) = out.write_all(&batch_buf) {
            return WriterTerminalOutcome::WriteFailed {
                kind: e.kind(),
                queued,
                batch_messages,
                batch_bytes: batch_buf.len(),
            };
        }
        if let Err(e) = out.flush() {
            return WriterTerminalOutcome::FlushFailed {
                kind: e.kind(),
                queued,
                batch_messages,
                batch_bytes: batch_buf.len(),
            };
        }
        drop(out);
        batch_buf.clear();
    }
    WriterTerminalOutcome::NormalClose
}

/// Serialize an `OutboundMessage` to JSON bytes.
///
/// Returns an empty `Vec` on serialization failure and logs the error via
/// `tracing::error!` so callers have diagnostic visibility rather than a
/// silently-malformed empty frame being delivered to the client.
fn serialize_message(msg: &OutboundMessage) -> Vec<u8> {
    match msg {
        OutboundMessage::Response(resp) => serde_json::to_vec(resp).unwrap_or_else(|e| {
            tracing::error!("Failed to serialize outbound response: {e}");
            Vec::new()
        }),
        OutboundMessage::Notification { method, params } => {
            let val = json!({
                "jsonrpc": "2.0",
                "method": method,
                "params": params,
            });
            serde_json::to_vec(&val).unwrap_or_else(|e| {
                tracing::error!(method = %method, "Failed to serialize outbound notification: {e}");
                Vec::new()
            })
        }
        OutboundMessage::Request { id, method, params } => {
            let val = json!({
                "jsonrpc": "2.0",
                "id": id.as_i32(),
                "method": method,
                "params": params,
            });
            serde_json::to_vec(&val).unwrap_or_else(|e| {
                tracing::error!(id = id.as_i32(), method = %method, "Failed to serialize outbound request: {e}");
                Vec::new()
            })
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    // Test assertions favor `unwrap()`/`panic!` over propagating errors;
    // the workspace-wide deny is a production-code rule.
    #![allow(clippy::unwrap_used, clippy::panic)]
    use super::*;
    use serde_json::json;
    use std::error::Error;
    use std::io::Write;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};
    use tracing_subscriber::fmt::MakeWriter;

    /// Shared in-memory writer that records everything the tracing `fmt`
    /// layer emits, so tests can assert on the settlement records.
    #[derive(Clone, Default)]
    pub(crate) struct CapturedOutput(Arc<std::sync::Mutex<Vec<u8>>>);

    impl CapturedOutput {
        pub(crate) fn text(&self) -> String {
            let bytes = self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            String::from_utf8_lossy(&bytes).into_owned()
        }
    }

    impl<'a> MakeWriter<'a> for CapturedOutput {
        type Writer = CapturedGuard;
        fn make_writer(&self) -> Self::Writer {
            CapturedGuard(self.0.clone())
        }
    }

    pub(crate) struct CapturedGuard(Arc<std::sync::Mutex<Vec<u8>>>);

    impl Write for CapturedGuard {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Run `f` under a thread-local tracing subscriber whose `fmt` output is
    /// captured, and return the rendered records. The subscriber is scoped to
    /// the calling thread only, so `f` must not log from other threads.
    pub(crate) fn capture_tracing_records<F: FnOnce()>(f: F) -> String {
        let captured = CapturedOutput::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(captured.clone())
            .with_ansi(false)
            .with_max_level(tracing_subscriber::filter::LevelFilter::TRACE)
            .finish();
        tracing::subscriber::with_default(subscriber, f);
        captured.text()
    }

    #[derive(Clone, Default)]
    struct SharedBuffer {
        inner: Arc<parking_lot::Mutex<Vec<u8>>>,
    }

    impl SharedBuffer {
        fn new() -> Self {
            Self::default()
        }

        fn bytes(&self) -> Vec<u8> {
            self.inner.lock().clone()
        }
    }

    impl Write for SharedBuffer {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.inner.lock().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn parse_framed_payloads(raw: &[u8]) -> Result<Vec<serde_json::Value>, Box<dyn Error>> {
        let mut cursor = 0usize;
        let mut payloads = Vec::new();

        while cursor < raw.len() {
            let remainder = &raw[cursor..];
            let separator = b"\r\n\r\n";
            let Some(header_end) = remainder.windows(separator.len()).position(|w| w == separator)
            else {
                return Err("missing frame header separator".into());
            };
            let header_bytes = &remainder[..header_end];
            let header = std::str::from_utf8(header_bytes)?;
            let content_length = header
                .lines()
                .find_map(|line| line.strip_prefix("Content-Length: "))
                .ok_or("missing Content-Length header")?
                .parse::<usize>()?;

            let body_start = cursor + header_end + separator.len();
            let body_end = body_start + content_length;
            if body_end > raw.len() {
                return Err("framed body shorter than declared Content-Length".into());
            }
            let body = &raw[body_start..body_end];
            payloads.push(serde_json::from_slice(body)?);
            cursor = body_end;
        }

        Ok(payloads)
    }

    #[test]
    fn closed_sender_returns_broken_pipe_for_all_message_types() -> Result<(), Box<dyn Error>> {
        let sender = closed_sender();
        let response_result =
            sender.send_response(JsonRpcResponse::success(Some(JsonRpcId::Integer(1)), json!({})));
        let notification_result = sender.send_notification("window/logMessage", json!({"x": 1}));
        let request_id = ServerRequestId::new(7).ok_or("valid id")?;
        let request_result = sender.send_request(request_id, "workspace/configuration", json!({}));

        for result in [response_result, notification_result, request_result] {
            assert!(
                matches!(result, Err(err) if err.kind() == std::io::ErrorKind::BrokenPipe),
                "closed outbound channel should return BrokenPipe"
            );
        }
        Ok(())
    }

    #[test]
    fn closing_one_sender_rejects_all_clones_after_admission_closes() -> Result<(), Box<dyn Error>>
    {
        let (sender, handle) = spawn_writer(Box::new(std::io::sink()));
        let clone = sender.clone();
        sender.send_notification("window/logMessage", json!({"before": true}))?;
        let outcome = sender
            .close_and_wait(Duration::from_secs(1))
            .ok_or("writer should publish a terminal outcome")?;
        assert_eq!(outcome, WriterTerminalOutcome::NormalClose);
        let error = clone
            .send_notification("window/logMessage", json!({"after": true}))
            .err()
            .ok_or("clone send after close must fail")?;
        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
        drop(clone);
        drop(sender);
        assert_eq!(handle.join().map_err(|_| "writer thread panicked")?, outcome);
        Ok(())
    }

    #[test]
    fn blocked_writer_wait_is_bounded_and_releases_cleanly() -> Result<(), Box<dyn Error>> {
        let (sink, entered, release) = GatedSink::pair();
        let (sender, handle) = spawn_writer(Box::new(sink));
        let send_result = sender.send_notification("window/logMessage", json!({"blocked": true}));
        let reached_gate = GatedSink::wait_until_entered(&entered, Duration::from_secs(1));

        let wait_started = std::time::Instant::now();
        let unsettled = sender.close_and_wait(Duration::from_millis(20));
        let wait_elapsed = wait_started.elapsed();
        GatedSink::release(&release);
        let outcome = handle.join().map_err(|_| "writer thread panicked")?;
        send_result?;
        assert!(reached_gate, "writer did not reach its releasable gate");
        assert!(unsettled.is_none(), "a blocked writer must remain unsettled after a bounded wait");
        assert!(
            wait_elapsed < Duration::from_secs(1),
            "bounded wait took too long: {wait_elapsed:?}"
        );
        assert_eq!(outcome, WriterTerminalOutcome::NormalClose);
        Ok(())
    }

    #[test]
    fn spawn_writer_serializes_response_notification_and_request() -> Result<(), Box<dyn Error>> {
        let buffer = SharedBuffer::new();
        let (sender, handle) = spawn_writer(Box::new(buffer.clone()));

        sender.send_response(JsonRpcResponse::success(
            Some(JsonRpcId::Integer(11)),
            json!({"ok": true}),
        ))?;
        sender.send_notification("window/logMessage", json!({"type": 3, "message": "hello"}))?;
        let request_id = ServerRequestId::new(42).ok_or("valid id")?;
        sender.send_request(request_id, "workspace/configuration", json!({"items": []}))?;

        drop(sender);
        let outcome = handle.join().map_err(|_| "writer thread panicked")?;
        assert_eq!(outcome, WriterTerminalOutcome::NormalClose);
        assert!(
            !outcome.is_io_failure(),
            "normal channel close must not be reported as an I/O failure"
        );
        assert_eq!(
            outcome.possibly_undelivered_messages(),
            None,
            "normal close must not claim undelivered accepted work"
        );

        let payloads = parse_framed_payloads(&buffer.bytes())?;
        assert_eq!(payloads.len(), 3);
        assert_eq!(payloads[0]["id"], 11);
        assert_eq!(payloads[0]["result"]["ok"], true);
        assert_eq!(payloads[1]["method"], "window/logMessage");
        assert_eq!(payloads[2]["id"], 42);
        assert_eq!(payloads[2]["method"], "workspace/configuration");

        Ok(())
    }

    /// #17347: a message accepted while the writer is idle must reach the sink
    /// within a bounded time even though the writer is sitting in the idle
    /// poll (the lost-wakeup shape observed under thread churn). The generous
    /// bound only fails when egress progress is lost entirely, never on
    /// scheduler jitter.
    #[test]
    fn idle_writer_delivers_message_accepted_during_idle_poll() -> Result<(), Box<dyn Error>> {
        let buffer = SharedBuffer::new();
        let (sender, handle) = spawn_writer(Box::new(buffer.clone()));

        // Let the writer drain nothing and settle into the idle poll path.
        thread::sleep(EGRESS_IDLE_LIMIT * 3);

        let send_started = Instant::now();
        sender.send_response(JsonRpcResponse::success(
            Some(JsonRpcId::Integer(17347)),
            json!({"wakeup": "lost"}),
        ))?;

        // A lost wakeup would withhold the bytes indefinitely; the bounded
        // poll must release them within a few poll intervals (generous slack).
        let deadline = Instant::now() + Duration::from_secs(5);
        let payloads = loop {
            let parsed = parse_framed_payloads(&buffer.bytes())?;
            if !parsed.is_empty() {
                break parsed;
            }
            assert!(
                Instant::now() < deadline,
                "egress stalled after {:?}: bounded poll failed to deliver an accepted message",
                send_started.elapsed()
            );
            thread::sleep(Duration::from_millis(10));
        };
        let [only] = payloads.as_slice() else {
            return Err(format!("expected exactly one payload, got {}", payloads.len()).into());
        };
        assert_eq!(only["id"], 17347);

        drop(sender);
        let outcome = handle.join().map_err(|_| "writer thread panicked")?;
        assert_eq!(outcome, WriterTerminalOutcome::NormalClose);
        Ok(())
    }

    /// A send and a channel close must each wake the idle writer. The idle
    /// limit is an hour here, so only the wake can deliver them; with a plain
    /// timed sleep this test fails.
    #[test]
    fn send_and_close_wake_the_idle_writer() -> Result<(), Box<dyn Error>> {
        const NEVER: Duration = Duration::from_secs(3600);
        const SLACK: Duration = Duration::from_secs(10);
        let (tx, mut rx) = tokio::sync::mpsc::channel(OUTBOUND_CAPACITY);
        let wake = Arc::new(EgressWake::default());
        let sender = OutboundSender::from_parts(tx, Arc::default(), Arc::clone(&wake));
        let (seen_tx, seen_rx) = std::sync::mpsc::channel();
        thread::spawn(move || {
            loop {
                let received = recv_with_limit(&mut rx, &wake, NEVER).is_some();
                if seen_tx.send(received).is_err() || !received {
                    return;
                }
            }
        });

        for _ in 0..3 {
            // Give the receiver time to reach the wait; either order must work.
            thread::sleep(Duration::from_millis(20));
            sender.send_notification("window/logMessage", json!({}))?;
            assert!(seen_rx.recv_timeout(SLACK)?, "a send must reach the idle writer");
        }
        let clone = sender.clone();
        drop(sender);
        thread::sleep(Duration::from_millis(20));
        drop(clone);
        assert!(!seen_rx.recv_timeout(SLACK)?, "dropping the last sender must end the writer");
        Ok(())
    }

    /// #17347 backstop: a message whose wakeup is lost still arrives.
    #[test]
    fn writer_receives_a_message_whose_wakeup_was_lost() -> Result<(), Box<dyn Error>> {
        let (tx, mut rx) = tokio::sync::mpsc::channel(OUTBOUND_CAPACITY);
        let (seen_tx, seen_rx) = std::sync::mpsc::channel();
        thread::spawn(move || {
            seen_tx.send(recv_bounded(&mut rx, &EgressWake::default()).is_some())
        });
        thread::sleep(EGRESS_IDLE_LIMIT);
        // Send on the bare channel, so nothing signals the wake.
        tx.try_send(OutboundMessage::Notification {
            method: "window/logMessage".to_string(),
            params: json!({}),
        })
        .map_err(map_try_send_error)?;
        assert!(seen_rx.recv_timeout(Duration::from_secs(10))?);
        Ok(())
    }

    /// #17347 liveness invariant: the writer loops must receive through the
    /// bounded idle wait, never through an indefinite `blocking_recv` park —
    /// that parked wakeup is the shape observed to be lost under load.
    /// The searched literals are split via `concat!` so this test's own
    /// source text cannot satisfy them.
    #[test]
    fn egress_writer_loops_receive_through_bounded_poll_not_blocking_recv() {
        let source = include_str!("outbound.rs");
        let poll_call = concat!("recv_bounded", "(&mut rx, wake)");
        assert_eq!(
            source.matches(poll_call).count(),
            2,
            "both writer loops must receive through the bounded poll"
        );
        let blocking_park = concat!("rx", ".blocking_recv()");
        assert!(
            !source.contains(blocking_park),
            "the egress path must not park indefinitely on blocking_recv (#17347)"
        );
    }

    /// #8402: normal channel closure must exercise the settlement reporting
    /// path and emit the non-error debug record — and must never emit an
    /// error-level record for a clean close.
    #[test]
    fn normal_close_reports_non_error_settlement() {
        let records =
            capture_tracing_records(|| WriterTerminalOutcome::NormalClose.report_settlement());

        assert!(
            records.contains("outbound writer settled: normal channel close, no I/O failure"),
            "normal close must emit the non-error settlement record, got: {records}"
        );
        assert!(
            records.contains("DEBUG"),
            "normal-close settlement must be non-error (debug level), got: {records}"
        );
        assert!(
            !records.contains("ERROR"),
            "normal close must not emit an error-level settlement record, got: {records}"
        );
        assert!(
            !records.contains("transport I/O failure"),
            "normal close must not be reported as a transport I/O failure, got: {records}"
        );
    }

    /// #16655: a required response produced after `close_admission` never
    /// enters the channel. Writer `NormalClose` must not be reported as
    /// full delivery.
    #[test]
    fn late_required_response_after_admission_close_is_not_clean_exit_settlement()
    -> Result<(), Box<dyn Error>> {
        let (sender, handle) = spawn_writer(Box::new(std::io::sink()));
        let late = sender.clone();
        sender.close_admission();
        let error = late
            .send_response(JsonRpcResponse::error(
                Some(JsonRpcId::Integer(3)),
                crate::protocol::JsonRpcError {
                    code: -32600,
                    message: "Server has been shutdown".to_string(),
                    data: None,
                },
            ))
            .err()
            .ok_or("late required response must be refused after admission close")?;
        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);

        let settlement = sender.settle_for_exit(Duration::from_secs(1));
        handle.join().map_err(|_| "writer thread panicked")?;
        assert_eq!(settlement.writer, Some(WriterTerminalOutcome::NormalClose));
        assert_eq!(settlement.rejected_required, 1);
        assert!(
            !settlement.is_clean_delivery(),
            "NormalClose plus a refused required response is not clean delivery"
        );

        let records = capture_tracing_records(|| settlement.report());
        assert!(
            records.contains("required responses were refused admission"),
            "exit settlement must name the refused admission, got: {records}"
        );
        assert!(
            records.contains("ERROR"),
            "a refused required response must not settle at debug, got: {records}"
        );
        assert!(
            !records.contains("normal channel close, no I/O failure"),
            "must not claim a fully delivered normal close, got: {records}"
        );
        Ok(())
    }

    #[test]
    fn clean_exit_settlement_still_reports_normal_close() -> Result<(), Box<dyn Error>> {
        let (sender, handle) = spawn_writer(Box::new(std::io::sink()));
        sender.send_response(JsonRpcResponse::success(
            Some(JsonRpcId::Integer(1)),
            json!({"ok": true}),
        ))?;
        let settlement = sender.settle_for_exit(Duration::from_secs(1));
        handle.join().map_err(|_| "writer thread panicked")?;
        assert!(
            settlement.is_clean_delivery(),
            "admitted work that flushed must remain a clean exit settlement: {settlement:?}"
        );
        assert_eq!(settlement.rejected_required, 0);

        let records = capture_tracing_records(|| settlement.report());
        assert!(
            records.contains("outbound writer settled: normal channel close, no I/O failure"),
            "clean exit settlement must keep the non-error record, got: {records}"
        );
        assert!(
            !records.contains("ERROR"),
            "clean exit settlement must not emit an error record, got: {records}"
        );
        Ok(())
    }

    #[test]
    fn exit_settlement_does_not_hide_a_writer_io_failure() -> Result<(), Box<dyn Error>> {
        let attempted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (sender, handle) = spawn_writer(Box::new(WriteFailsSink {
            write_kind: io::ErrorKind::ConnectionAborted,
            attempted_bytes: Arc::clone(&attempted),
        }));
        sender.send_notification("window/logMessage", json!({"n": 1}))?;
        let late = sender.clone();
        let settlement = sender.settle_for_exit(Duration::from_secs(1));
        let _ =
            late.send_response(JsonRpcResponse::success(Some(JsonRpcId::Integer(9)), json!({})));
        handle.join().map_err(|_| "writer thread panicked")?;
        assert!(
            matches!(settlement.writer, Some(WriterTerminalOutcome::WriteFailed { .. })),
            "writer I/O failure must remain the writer outcome: {settlement:?}"
        );
        assert!(!settlement.is_clean_delivery());

        let records = capture_tracing_records(|| settlement.report());
        assert!(
            records.contains("transport I/O failure"),
            "I/O failure must still be reported as I/O failure, got: {records}"
        );
        Ok(())
    }

    /// #16655: a required response refused while `settle_for_exit` is
    /// still waiting on the writer must appear in the snapshot. The
    /// process burst cannot coordinate that producer with settlement.
    #[test]
    fn settle_for_exit_counts_refusal_that_races_the_writer_wait() -> Result<(), Box<dyn Error>> {
        let (sink, entered, release) = GatedSink::pair();
        let (sender, handle) = spawn_writer(Box::new(sink));
        sender.send_notification("window/logMessage", json!({"blocked": true}))?;
        assert!(
            GatedSink::wait_until_entered(&entered, Duration::from_secs(1)),
            "writer did not reach its releasable gate"
        );

        let settler = {
            let sender = sender.clone();
            thread::spawn(move || sender.settle_for_exit(Duration::from_secs(2)))
        };

        let late = sender.clone();
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        let admission_closed = loop {
            match late.send_notification("window/logMessage", json!({"probe": true})) {
                Ok(()) => {
                    if std::time::Instant::now() >= deadline {
                        break false;
                    }
                    thread::yield_now();
                }
                Err(error) if error.kind() == io::ErrorKind::BrokenPipe => break true,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    // Writer is still blocked; the probe may fill the bounded
                    // channel before settle_for_exit closes admission.
                    if std::time::Instant::now() >= deadline {
                        break false;
                    }
                    thread::yield_now();
                }
                Err(error) => {
                    return Err(format!("admission probe failed unexpectedly: {error}").into());
                }
            }
        };
        assert!(
            admission_closed,
            "settle_for_exit did not close admission while the writer was blocked"
        );

        let error = late
            .send_response(JsonRpcResponse::error(
                Some(JsonRpcId::Integer(3)),
                crate::protocol::JsonRpcError {
                    code: -32600,
                    message: "Server has been shutdown".to_string(),
                    data: None,
                },
            ))
            .err()
            .ok_or("required response must be refused after admission close")?;
        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);

        GatedSink::release(&release);

        let settlement = settler.join().map_err(|_| "settler thread panicked")?;
        handle.join().map_err(|_| "writer thread panicked")?;
        assert_eq!(settlement.rejected_required, 1);
        assert_eq!(settlement.writer, Some(WriterTerminalOutcome::NormalClose));
        assert!(
            !settlement.is_clean_delivery(),
            "a refusal that completed during the writer wait must not report clean delivery"
        );
        Ok(())
    }

    #[test]
    fn spawn_writer_shared_serializes_payloads() -> Result<(), Box<dyn Error>> {
        let buffer = SharedBuffer::new();
        let shared =
            Arc::new(parking_lot::Mutex::new(Box::new(buffer.clone()) as Box<dyn Write + Send>));

        let (sender, handle) = spawn_writer_shared(Arc::clone(&shared));
        sender.send_notification("telemetry/event", json!({"name": "batch"}))?;
        let request_id = ServerRequestId::new(9).ok_or("valid id")?;
        sender.send_request(
            request_id,
            "client/registerCapability",
            json!({"registrations": []}),
        )?;

        drop(sender);
        let outcome = handle.join().map_err(|_| "writer thread panicked")?;
        assert_eq!(outcome, WriterTerminalOutcome::NormalClose);

        let payloads = parse_framed_payloads(&buffer.bytes())?;
        assert_eq!(payloads.len(), 2);
        assert_eq!(payloads[0]["method"], "telemetry/event");
        assert_eq!(payloads[1]["id"], 9);
        assert_eq!(payloads[1]["method"], "client/registerCapability");

        Ok(())
    }

    /// Writer sink that blocks in `write` until [`GatedSink::release`] fires.
    /// Shared by the bounded-wait test and the #16655 settlement-race test.
    struct GatedSink {
        entered: Arc<std::sync::atomic::AtomicBool>,
        release: Arc<(parking_lot::Mutex<bool>, parking_lot::Condvar)>,
    }

    impl GatedSink {
        fn pair() -> (
            Self,
            Arc<std::sync::atomic::AtomicBool>,
            Arc<(parking_lot::Mutex<bool>, parking_lot::Condvar)>,
        ) {
            let entered = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let release = Arc::new((parking_lot::Mutex::new(false), parking_lot::Condvar::new()));
            (
                Self { entered: Arc::clone(&entered), release: Arc::clone(&release) },
                entered,
                release,
            )
        }

        fn wait_until_entered(entered: &std::sync::atomic::AtomicBool, timeout: Duration) -> bool {
            let deadline = std::time::Instant::now() + timeout;
            loop {
                if entered.load(std::sync::atomic::Ordering::SeqCst) {
                    return true;
                }
                if std::time::Instant::now() >= deadline {
                    return false;
                }
                std::thread::yield_now();
            }
        }

        fn release(release: &(parking_lot::Mutex<bool>, parking_lot::Condvar)) {
            let (lock, cvar) = release;
            *lock.lock() = true;
            cvar.notify_all();
        }
    }

    impl Write for GatedSink {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.entered.store(true, std::sync::atomic::Ordering::SeqCst);
            let (lock, cvar) = &*self.release;
            let mut released = lock.lock();
            while !*released {
                cvar.wait(&mut released);
            }
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// Sink whose `write` always fails with a fixed error kind and records how
    /// many bytes reached the write boundary at all.
    struct WriteFailsSink {
        write_kind: io::ErrorKind,
        attempted_bytes: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl Write for WriteFailsSink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.attempted_bytes.fetch_add(buf.len(), std::sync::atomic::Ordering::SeqCst);
            Err(io::Error::new(self.write_kind, "controlled write failure (#8402)"))
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Sink whose `write` succeeds (bytes recorded) but whose `flush` always
    /// fails with a fixed error kind.
    struct FlushFailsSink {
        flush_kind: io::ErrorKind,
        written: SharedBuffer,
    }

    impl Write for FlushFailsSink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.written.write(buf)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Err(io::Error::new(self.flush_kind, "controlled flush failure (#8402)"))
        }
    }

    #[test]
    fn writer_completion_rejects_duplicate_terminal_publish() {
        let completion = Arc::new(WriterCompletion::default());
        let first = WriterTerminalOutcome::WriteFailed {
            kind: io::ErrorKind::ConnectionAborted,
            queued: 2,
            batch_messages: 1,
            batch_bytes: 16,
        };
        completion.publish(first.clone());
        completion.publish(WriterTerminalOutcome::NormalClose);
        completion.publish(WriterTerminalOutcome::FlushFailed {
            kind: io::ErrorKind::BrokenPipe,
            queued: 0,
            batch_messages: 1,
            batch_bytes: 8,
        });

        let retained = completion.outcome.lock().clone();
        assert_eq!(
            retained,
            Some(first),
            "duplicate terminal publish must not overwrite the first causal I/O failure"
        );
    }

    /// #8402: a forced `write_all` failure must surface as the typed
    /// `WriteFailed` first cause with bounded context, never as the channel's
    /// `BrokenPipe`, and later producer observations (which only ever see the
    /// closed channel) cannot overwrite the recorded first cause.
    #[test]
    fn writer_write_failure_preserves_first_cause_against_broken_pipe_observations()
    -> Result<(), Box<dyn Error>> {
        // Distinct from BrokenPipe so a masquerading channel error cannot pass.
        let sink_kind = io::ErrorKind::ConnectionAborted;
        let attempted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (sender, handle) = spawn_writer(Box::new(WriteFailsSink {
            write_kind: sink_kind,
            attempted_bytes: Arc::clone(&attempted),
        }));

        sender.send_notification("window/logMessage", json!({"n": 1}))?;
        // Keep a probe alive so the channel-closed surface can be exercised
        // after the writer has settled.
        let probe = sender.clone();
        let settled = sender
            .close_and_wait(Duration::from_secs(1))
            .ok_or("write-failure writer did not publish a terminal outcome")?;
        let outcome = handle.join().map_err(|_| "writer thread panicked")?;
        assert_eq!(settled, outcome, "close_and_wait must observe the same write failure");

        // After writer death the receiver is gone: later producer observations
        // are Closed→BrokenPipe, never the causal sink error, and they cannot
        // overwrite the already-recorded first cause.
        let producer_error = probe
            .send_notification("window/logMessage", json!({"n": 2}))
            .err()
            .ok_or("send after writer death must fail")?;
        assert_eq!(
            producer_error.kind(),
            io::ErrorKind::BrokenPipe,
            "producers must observe the closed channel after writer death"
        );
        assert_ne!(
            producer_error.kind(),
            sink_kind,
            "producer channel error must not masquerade as the causal sink error"
        );
        match &outcome {
            WriterTerminalOutcome::WriteFailed { kind, batch_bytes, .. } => {
                assert_eq!(*kind, sink_kind, "first causal I/O class must be preserved");
                assert!(*batch_bytes > 0, "failed batch context must be bounded and non-empty");
            }
            other => panic!("expected WriteFailed first cause, got {other:?}"),
        }
        assert!(outcome.is_io_failure(), "write failure is an I/O failure settlement");
        assert!(
            outcome.possibly_undelivered_messages().unwrap_or(0) >= 1,
            "accepted messages must be represented conservatively as possibly undelivered"
        );
        assert!(
            attempted.load(std::sync::atomic::Ordering::SeqCst) > 0,
            "the failed batch must have reached the write boundary"
        );
        Ok(())
    }

    #[test]
    fn writer_failure_wakes_response_failure_waiter() -> Result<(), Box<dyn Error>> {
        let attempted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (sender, handle) = spawn_writer(Box::new(WriteFailsSink {
            write_kind: io::ErrorKind::ConnectionAborted,
            attempted_bytes: Arc::clone(&attempted),
        }));
        sender.send_notification("window/logMessage", json!({"failure": true}))?;

        let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build()?;
        runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(1), sender.response_failure_notified())
                .await
                .map_err(|_| "writer failure did not wake live ingress")
        })?;
        let outcome = sender
            .close_and_wait(Duration::from_secs(1))
            .ok_or("writer failure outcome was not published")?;
        handle.join().map_err(|_| "writer thread panicked")?;
        if !outcome.is_io_failure() || attempted.load(Ordering::SeqCst) == 0 {
            return Err("writer failure wake lacked a causal I/O outcome".into());
        }
        Ok(())
    }

    /// #18349: the failure wake must imply a published terminal outcome, so
    /// the serving loop's snapshot always names the causal failure when the
    /// writer died on I/O. `publish` therefore stores the outcome before
    /// arming the wake, and the snapshot reflects the writer's settlement.
    #[test]
    fn response_failure_wake_implies_published_terminal_outcome_snapshot()
    -> Result<(), Box<dyn Error>> {
        let attempted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (sender, handle) = spawn_writer(Box::new(WriteFailsSink {
            write_kind: io::ErrorKind::ConnectionAborted,
            attempted_bytes: Arc::clone(&attempted),
        }));
        sender.send_notification("window/logMessage", json!({"wake": true}))?;

        assert!(
            sender.terminal_outcome_snapshot().is_none(),
            "an unsettled writer must snapshot as None (admission-path shape)"
        );

        let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build()?;
        runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(2), sender.response_failure_notified())
                .await
                .map_err(|_| "writer failure did not wake the response waiter")
        })?;
        let snapshot = sender
            .terminal_outcome_snapshot()
            .ok_or("failure wake fired without a published terminal outcome")?;
        assert!(
            matches!(
                snapshot,
                WriterTerminalOutcome::WriteFailed { kind, .. }
                    if kind == io::ErrorKind::ConnectionAborted
            ),
            "snapshot must carry the first causal I/O outcome, got {snapshot:?}"
        );
        let settled = handle.join().map_err(|_| "writer thread panicked")?;
        assert_eq!(snapshot, settled, "snapshot must match the writer's terminal outcome");
        Ok(())
    }

    /// #8402: a forced `flush` failure must be recorded as the distinct
    /// `FlushFailed` outcome — never misclassified as a write failure — with
    /// the written-but-unconfirmed batch represented conservatively.
    #[test]
    fn writer_flush_failure_is_distinct_from_write_failure() -> Result<(), Box<dyn Error>> {
        let sink_kind = io::ErrorKind::BrokenPipe;
        let buffer = SharedBuffer::new();
        let (sender, handle) = spawn_writer(Box::new(FlushFailsSink {
            flush_kind: sink_kind,
            written: buffer.clone(),
        }));

        sender.send_notification("telemetry/event", json!({"x": 1}))?;
        let settled = sender
            .close_and_wait(Duration::from_secs(1))
            .ok_or("flush-failure writer did not publish a terminal outcome")?;
        let outcome = handle.join().map_err(|_| "writer thread panicked")?;
        assert_eq!(settled, outcome, "close_and_wait must observe the same flush failure");
        match &outcome {
            WriterTerminalOutcome::FlushFailed { kind, batch_bytes, .. } => {
                assert_eq!(*kind, sink_kind, "flush failure class must be preserved");
                assert!(
                    *batch_bytes > 0,
                    "unconfirmed batch context must be bounded and non-empty"
                );
            }
            WriterTerminalOutcome::WriteFailed { .. } => {
                panic!("forced flush failure must not be misclassified as write failure")
            }
            other => panic!("expected FlushFailed outcome, got {other:?}"),
        }
        assert!(
            !buffer.bytes().is_empty(),
            "the batch was written to the sink even though flush failed"
        );
        assert!(
            outcome.possibly_undelivered_messages().unwrap_or(0) >= 1,
            "flush failure leaves delivery unconfirmed for accepted work"
        );
        Ok(())
    }

    /// #8402: a coalesced batch of several accepted messages that fails must
    /// count *every* accepted message as possibly undelivered — the batch
    /// message count, not a single undercount.
    ///
    /// Deterministic by construction: a warmup message parks the writer
    /// inside the gated first `write`, so all five burst messages are
    /// accepted into the channel while it cannot drain. After the gate
    /// releases, those five must coalesce into exactly one failed batch
    /// (`queued == 0`), and the outcome must account for all five.
    #[test]
    fn multi_message_failed_batch_counts_every_accepted_message() -> Result<(), Box<dyn Error>> {
        struct GatedThenFailingSink {
            warmup_entered: Arc<AtomicBool>,
            release: Arc<(parking_lot::Mutex<bool>, parking_lot::Condvar)>,
        }

        impl Write for GatedThenFailingSink {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                if !self.warmup_entered.swap(true, Ordering::SeqCst) {
                    let (lock, cvar) = &*self.release;
                    let mut guard = lock.lock();
                    let timed_out =
                        cvar.wait_while_for(&mut guard, |r| !*r, Duration::from_secs(30));
                    if timed_out.timed_out() && !*guard {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "warmup gate timed out; test hung",
                        ));
                    }
                    return Ok(buf.len());
                }
                Err(io::Error::new(
                    io::ErrorKind::ConnectionAborted,
                    "controlled coalesced-batch write failure (#8402)",
                ))
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let release = Arc::new((parking_lot::Mutex::new(false), parking_lot::Condvar::new()));
        let warmup_entered = Arc::new(AtomicBool::new(false));
        let (sender, handle) = spawn_writer(Box::new(GatedThenFailingSink {
            warmup_entered: Arc::clone(&warmup_entered),
            release: Arc::clone(&release),
        }));

        sender.send_notification("warmup/one", json!({"n": 0}))?;
        let deadline = Instant::now() + Duration::from_secs(10);
        while !warmup_entered.load(Ordering::SeqCst) {
            assert!(Instant::now() < deadline, "writer never reached the gated warmup write");
            std::thread::sleep(Duration::from_millis(5));
        }

        // Accepted while the writer is parked: all five must coalesce into
        // the next batch.
        for n in 1..=5 {
            sender.send_notification("burst/event", json!({"n": n}))?;
        }

        {
            let (lock, cvar) = &*release;
            *lock.lock() = true;
            cvar.notify_all();
        }

        drop(sender);
        let outcome = handle.join().map_err(|_| "writer thread panicked")?;
        match &outcome {
            WriterTerminalOutcome::WriteFailed { kind, queued, batch_messages, batch_bytes } => {
                assert_eq!(
                    *kind,
                    io::ErrorKind::ConnectionAborted,
                    "first causal sink error kind must be preserved"
                );
                assert_eq!(
                    *batch_messages, 5,
                    "every coalesced message must be counted in the failed batch"
                );
                assert_eq!(*queued, 0, "the coalesced batch must have drained the channel");
                assert!(*batch_bytes > 0, "failed batch must carry bounded non-empty context");
            }
            other => panic!("expected WriteFailed outcome, got {other:?}"),
        }
        assert_eq!(
            outcome.possibly_undelivered_messages(),
            Some(5),
            "all five accepted messages must be reported as possibly undelivered"
        );
        Ok(())
    }

    /// #8402: the shared-writer variant must produce the same typed terminal
    /// outcomes as the owned-writer variant.
    #[test]
    fn shared_writer_flush_failure_keeps_typed_outcome() -> Result<(), Box<dyn Error>> {
        let sink_kind = io::ErrorKind::ConnectionReset;
        let buffer = SharedBuffer::new();
        let shared = Arc::new(parking_lot::Mutex::new(Box::new(FlushFailsSink {
            flush_kind: sink_kind,
            written: buffer.clone(),
        }) as Box<dyn Write + Send>));

        let (sender, handle) = spawn_writer_shared(shared);
        sender.send_notification("telemetry/event", json!({"x": 2}))?;
        drop(sender);

        let outcome = handle.join().map_err(|_| "writer thread panicked")?;
        assert!(
            matches!(
                &outcome,
                WriterTerminalOutcome::FlushFailed { kind, .. } if *kind == sink_kind
            ),
            "shared writer must keep the typed flush-failure outcome, got {outcome:?}"
        );
        Ok(())
    }

    /// Verify that the outbound channel is bounded: once the capacity is exhausted
    /// by a non-draining consumer, further sends return `WouldBlock` rather than
    /// queuing indefinitely.
    ///
    /// Strategy: create a `Sender` with a small test capacity (2 slots) directly,
    /// wrap it in an `OutboundSender`, fill both slots, then assert the third send
    /// fails with `WouldBlock`. This avoids spawning threads and is deterministic.
    #[test]
    fn outbound_sender_returns_would_block_when_channel_is_full() -> Result<(), Box<dyn Error>> {
        // Use a tiny capacity so we don't have to send 64 messages.
        let (tx, _rx) = tokio::sync::mpsc::channel::<OutboundMessage>(2);
        let sender = OutboundSender::from_tx(tx);

        // Fill both slots.
        sender.send_notification("slot/one", json!({}))?;
        sender.send_notification("slot/two", json!({}))?;

        // Channel is now at capacity — the next send must NOT succeed.
        let result = sender.send_notification("slot/overflow", json!({}));
        assert!(
            matches!(&result, Err(e) if e.kind() == std::io::ErrorKind::WouldBlock),
            "expected WouldBlock when outbound channel is full, got {result:?}"
        );

        // _rx is still live, so the channel is full (not closed).
        // Explicitly verify it is NOT BrokenPipe.
        assert!(
            !matches!(&result, Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe),
            "full channel must not masquerade as BrokenPipe"
        );

        Ok(())
    }

    #[test]
    fn required_response_full_queue_is_sticky_transport_failure() -> Result<(), Box<dyn Error>> {
        let (tx, _rx) = tokio::sync::mpsc::channel::<OutboundMessage>(1);
        let sender = OutboundSender::from_tx(tx);
        sender.send_response(JsonRpcResponse::success(
            Some(JsonRpcId::Integer(1)),
            json!({"queued": true}),
        ))?;

        let error = sender
            .send_response(JsonRpcResponse::success(Some(JsonRpcId::Integer(2)), json!({})))
            .err()
            .ok_or("required response must be rejected when the queue is full")?;
        if error.kind() != io::ErrorKind::WouldBlock {
            return Err(format!("expected WouldBlock, got {error}").into());
        }
        let closed_response = sender
            .send_response(JsonRpcResponse::success(Some(JsonRpcId::Integer(3)), json!({})))
            .err()
            .ok_or("required response admission should close after queue failure")?;
        if closed_response.kind() != io::ErrorKind::BrokenPipe {
            return Err(format!("expected BrokenPipe after closure, got {closed_response}").into());
        }

        // The failure is sticky, so a waiter created after the failed send is
        // still woken. This is the ingress escape from a full response queue.
        let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build()?;
        runtime.block_on(async {
            tokio::time::timeout(Duration::from_millis(100), sender.response_failure_notified())
                .await
                .map_err(|_| "response failure notification was lost")
        })?;
        Ok(())
    }

    #[test]
    fn notification_full_queue_is_nonterminal() -> Result<(), Box<dyn Error>> {
        let (tx, _rx) = tokio::sync::mpsc::channel::<OutboundMessage>(1);
        let sender = OutboundSender::from_tx(tx);
        sender.send_notification("window/logMessage", json!({"queued": true}))?;
        let error = sender
            .send_notification("window/logMessage", json!({"overflow": true}))
            .err()
            .ok_or("notification should be rejected when the queue is full")?;
        if error.kind() != io::ErrorKind::WouldBlock {
            return Err(format!("expected WouldBlock, got {error}").into());
        }

        let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build()?;
        let timed_out = runtime.block_on(async {
            tokio::time::timeout(Duration::from_millis(25), sender.response_failure_notified())
                .await
                .is_err()
        });
        if !timed_out {
            return Err("notification backpressure must not terminate response transport".into());
        }
        Ok(())
    }

    /// Verify that `OUTBOUND_CAPACITY` is a finite, non-zero constant that matches
    /// the inbound queue capacity convention.
    #[test]
    fn outbound_capacity_constant_is_sane() {
        // Must be non-zero (channel(0) would panic in tokio). OUTBOUND_CAPACITY is a
        // const, so this is a genuine compile-time check (clippy::assertions_on_constants).
        const { assert!(OUTBOUND_CAPACITY > 0, "OUTBOUND_CAPACITY must be positive") };
        // Must be finite / reasonable (not usize::MAX, not absurdly large).
        const {
            assert!(
                OUTBOUND_CAPACITY <= 1024,
                "OUTBOUND_CAPACITY is suspiciously large — check the value"
            )
        };
        // Must match the inbound QUEUE_CAPACITY convention (64).
        assert_eq!(
            OUTBOUND_CAPACITY, 64,
            "OUTBOUND_CAPACITY should match the inbound scheduler QUEUE_CAPACITY (64)"
        );
    }

    /// Verify that a handler using &dyn OutboundSink can send a notification
    /// and a RecordingSink captures it (#5015 PR-2).
    ///
    /// This test demonstrates the migration pattern: a handler function
    /// accepts `&dyn OutboundSink` instead of `&LspServer`, enabling
    /// unit testing without constructing the full server.
    #[test]
    fn outbound_sink_trait_works_with_recording_sink() {
        fn send_diagnostics_notification(sink: &dyn OutboundSink, uri: &str) -> io::Result<()> {
            sink.send_notification(
                "textDocument/publishDiagnostics",
                json!({ "uri": uri, "diagnostics": [] }),
            )
        }

        let sink = RecordingSink::new();
        send_diagnostics_notification(&sink, "file:///test.pl").unwrap();

        let messages = sink.drain();
        assert_eq!(messages.len(), 1, "exactly one message should be recorded");
        match &messages[0] {
            OutboundMessage::Notification { method, params } => {
                assert_eq!(method, "textDocument/publishDiagnostics");
                assert_eq!(params["uri"], "file:///test.pl");
            }
            _ => panic!("expected Notification, got something else"),
        }
    }

    /// Verify that OutboundSender also satisfies the OutboundSink trait,
    /// so production code and test code share the same interface (#5015 PR-2).
    #[test]
    fn outbound_sender_satisfies_sink_trait() -> Result<(), Box<dyn Error>> {
        fn accept_sink(sink: &dyn OutboundSink) -> io::Result<()> {
            sink.send_notification("test/method", json!({}))
        }

        let (sender, handle) = spawn_writer(Box::new(std::io::sink()));
        // This compiles only if OutboundSender implements OutboundSink.
        let send_result = accept_sink(&sender);
        let _ = sender.close_and_wait(Duration::from_secs(1));
        handle.join().map_err(|_| "writer thread panicked")?;
        send_result?;
        Ok(())
    }

    /// #8896 §3: the outbound seam refuses to emit frames whose method is
    /// positively registered client→server — such a frame can only be a
    /// reversed-direction bug. Unknown custom names stay tolerated at this
    /// transport layer; the inventory test forces new literals into the
    /// registry instead.
    #[test]
    fn outbound_admission_refuses_client_to_server_methods() -> Result<(), Box<dyn Error>> {
        let (tx, _rx) = tokio::sync::mpsc::channel::<OutboundMessage>(4);
        let sender = OutboundSender::from_tx(tx);
        let request_id = ServerRequestId::new(1).ok_or("valid id")?;

        for method in ["initialize", "textDocument/hover", "textDocument/didOpen"] {
            let request_error =
                sender.send_request(request_id, method, json!({})).err().ok_or_else(|| {
                    format!("outbound request `{method}` must be refused by direction admission")
                })?;
            assert_eq!(
                request_error.kind(),
                io::ErrorKind::InvalidInput,
                "outbound request `{method}`"
            );
            assert!(
                request_error.to_string().contains("client-to-server"),
                "outbound `{method}` rejection names the direction boundary: {request_error}"
            );

            let notification_error =
                sender.send_notification(method, json!({})).err().ok_or_else(|| {
                    format!(
                        "outbound notification `{method}` must be refused by direction admission"
                    )
                })?;
            assert_eq!(notification_error.kind(), io::ErrorKind::InvalidInput);
        }
        Ok(())
    }

    #[test]
    fn outbound_admission_allows_server_to_client_methods() -> Result<(), Box<dyn Error>> {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<OutboundMessage>(4);
        let sender = OutboundSender::from_tx(tx);
        let request_id = ServerRequestId::new(7).ok_or("valid id")?;

        sender.send_request(request_id, "workspace/configuration", json!({"items": []}))?;
        sender.send_notification("window/showMessage", json!({"type": 3, "message": "x"}))?;
        sender.send_notification("slot/unregistered", json!({}))?;
        drop(sender);

        let mut frames = Vec::new();
        while let Ok(message) = rx.try_recv() {
            match message {
                OutboundMessage::Request { method, .. } => frames.push(format!("request:{method}")),
                OutboundMessage::Notification { method, .. } => {
                    frames.push(format!("notification:{method}"))
                }
                OutboundMessage::Response(_) => frames.push("response".to_string()),
            }
        }

        assert!(
            frames.contains(&"request:workspace/configuration".to_string()),
            "server→client request must pass admission: {frames:?}"
        );
        assert!(
            frames.contains(&"notification:window/showMessage".to_string()),
            "server→client notification must pass admission: {frames:?}"
        );
        assert!(
            frames.contains(&"notification:slot/unregistered".to_string()),
            "unknown custom names stay tolerated at the transport seam: {frames:?}"
        );
        Ok(())
    }
}
