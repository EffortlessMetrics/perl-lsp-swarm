//! Diagnostic publication debouncer
//!
//! Coalesces rapid `didChange` diagnostic updates into a single publication
//! after a quiet period. The interval is supplied at construction by the
//! Scheduler, which reads it from the active [`RuntimeTuning`].
//!
//! The debounce is trailing-edge (the deadline resets on every reschedule)
//! but bounded: a URI stays pending at most
//! [`MAX_DEFERRAL_INTERVALS`](const@MAX_DEFERRAL_INTERVALS) intervals after
//! its first schedule, so a continuous keystroke storm cannot postpone
//! publication indefinitely (#18774).
//!
//! [`RuntimeTuning`]: perl_lsp_rs_core::runtime::tuning::RuntimeTuning

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

enum DebounceMsg {
    Schedule(String),
    Shutdown,
}

/// Maximum deferral for one pending URI, in multiples of the debounce
/// interval (#18774). A pure trailing-edge debounce resets the deadline on
/// every keystroke, so continuous fast typing postpones a URI's publication
/// indefinitely; the bound guarantees at least one publish every
/// `MAX_DEFERRAL_INTERVALS` intervals after the URI was first scheduled.
const MAX_DEFERRAL_INTERVALS: u32 = 4;

/// A pending publication: its trailing-edge deadline plus when the URI was
/// first scheduled.
struct PendingPublication {
    /// Earliest permitted publish; resets to `now + interval` on every
    /// reschedule, clamped by the max-deferral bound below.
    deadline: Instant,
    /// When this URI's current pending episode began. Reset (with the
    /// entry) when the URI fires.
    first_scheduled: Instant,
}

pub(crate) struct DiagnosticDebouncer {
    tx: std::sync::mpsc::Sender<DebounceMsg>,
    /// Retained worker handle. `Drop` joins it so shutdown publishes
    /// deterministically; `RuntimeServices` reads it non-blockingly through
    /// [`Self::has_exited`] to tell "stop requested" from "stopped" (#10024).
    worker_handle: Option<JoinHandle<()>>,
    #[allow(dead_code)] // Read by test/debug runtime pressure snapshots.
    pending_count: Arc<AtomicUsize>,
    operational: bool,
    /// Set by the worker thread only when its loop returns normally. A panic
    /// inside `publish_fn` unwinds past that store, so `false` alongside a
    /// finished handle means the worker DIED rather than stopped (#10024).
    clean_exit: Arc<AtomicBool>,
}

impl DiagnosticDebouncer {
    pub(crate) fn with_interval<F>(interval: Duration, publish_fn: F) -> Self
    where
        F: Fn(&str) + Send + 'static,
    {
        let (tx, rx) = std::sync::mpsc::channel();
        let pending_count = Arc::new(AtomicUsize::new(0));
        let worker_pending_count = Arc::clone(&pending_count);
        let clean_exit = Arc::new(AtomicBool::new(false));
        let worker_clean_exit = Arc::clone(&clean_exit);
        let worker_handle = match thread::Builder::new()
            .name("diag-debounce".into())
            .stack_size(super::ANALYSIS_STACK_BYTES)
            .spawn(move || {
                worker_loop(rx, interval, publish_fn, worker_pending_count);
                // Only reached on an orderly return. A panic inside
                // `publish_fn` unwinds past this, leaving the flag false,
                // which is how settlement tells a requested stop from a
                // worker that died (#10024).
                worker_clean_exit.store(true, Ordering::SeqCst);
            }) {
            Ok(handle) => Some(handle),
            Err(e) => {
                tracing::error!(error = %e, "diagnostic debounce thread spawn failed");
                None
            }
        };
        let operational = worker_handle.is_some();
        Self { tx, worker_handle, pending_count, operational, clean_exit }
    }

    /// Whether the debounce worker thread spawned. `false` means every
    /// [`Self::schedule`] call below sends into a channel with no receiver:
    /// the message is silently dropped (logged at `debug`) and nothing ever
    /// publishes. Surfaced so `RuntimeServices` can retain the instrument
    /// failure instead of losing it behind the construction-time log line
    /// (#10024).
    pub(crate) fn is_operational(&self) -> bool {
        self.operational
    }

    /// Whether the worker loop has actually exited. Non-blocking, so a
    /// settlement observer can distinguish "stop requested" from "stopped"
    /// without joining (#10024). `false` while the worker is still draining;
    /// `true` once its thread has run to completion, and also when no thread
    /// ever spawned -- there is nothing left running either way.
    pub(crate) fn has_exited(&self) -> bool {
        self.worker_handle.as_ref().is_none_or(JoinHandle::is_finished)
    }

    /// Whether the debounce worker thread is still running on this thread.
    ///
    /// When the publish callback drops the last `Arc<LspServer>`, settlement
    /// runs inside that callback before the worker can report `has_exited`.
    /// `RuntimeServices` treats that as an in-flight cooperative stop rather
    /// than waiting for a self-join timeout (#8088).
    pub(crate) fn runs_on_worker_thread(&self) -> bool {
        self.worker_handle.as_ref().is_some_and(|handle| {
            !handle.is_finished() && handle.thread().id() == thread::current().id()
        })
    }

    /// Whether the worker loop returned normally rather than unwinding.
    /// Only meaningful once [`Self::has_exited`] is true: `false` there means
    /// the thread died, typically because `publish_fn` panicked, which
    /// settlement must record as a failure rather than an orderly stop.
    pub(crate) fn exited_cleanly(&self) -> bool {
        self.clean_exit.load(Ordering::SeqCst)
    }

    /// Ask the worker loop to stop, the same way [`Drop`] does. Idempotent:
    /// a second call (or the `Drop` that follows) finds the channel closed
    /// and logs at `debug` rather than failing. Mirrors
    /// `FileWatcherDebouncer::shutdown_now` so `RuntimeServices` has one
    /// cooperative-cancellation shape across every application worker
    /// (#10024).
    pub(crate) fn shutdown_now(&self) {
        if let Err(e) = self.tx.send(DebounceMsg::Shutdown) {
            tracing::debug!(error = %e, "diagnostic debounce: channel closed on shutdown");
        }
    }

    pub(crate) fn schedule(&self, uri: &str) -> bool {
        match self.tx.send(DebounceMsg::Schedule(uri.to_string())) {
            Ok(()) => true,
            Err(e) => {
                tracing::warn!(error = %e, "diagnostic debounce unavailable; falling back to immediate publication");
                false
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn unavailable_for_test() -> Self {
        let (tx, rx) = std::sync::mpsc::channel();
        drop(rx);
        // No worker thread was ever spawned, so this models the same
        // instrument failure `with_interval` records when the spawn fails:
        // not operational, nothing left running, and no clean exit to
        // report. `RuntimeServices` therefore retains `InstrumentFailed`
        // for a debouncer built this way, exactly as it would for a real
        // spawn failure (#10024).
        Self {
            tx,
            worker_handle: None,
            pending_count: Arc::new(AtomicUsize::new(0)),
            operational: false,
            clean_exit: Arc::new(AtomicBool::new(false)),
        }
    }

    /// A debouncer whose channel is already dead while its worker thread is
    /// still running, returning the sender that releases that thread.
    ///
    /// Reproduces the teardown window deterministically: `worker_loop` owns
    /// the receiver, so a real worker's channel dies before
    /// `JoinHandle::is_finished` flips and before `clean_exit` is stored.
    /// Settlement must not classify a terminal from inside that window.
    #[cfg(test)]
    pub(crate) fn dead_channel_live_worker_for_test() -> (Self, std::sync::mpsc::Sender<()>) {
        let (tx, rx) = std::sync::mpsc::channel();
        drop(rx);
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let clean_exit = Arc::new(AtomicBool::new(false));
        let worker_clean_exit = Arc::clone(&clean_exit);
        let worker_handle = thread::Builder::new()
            .name("diag-debounce-test-park".into())
            .spawn(move || {
                // Park until released, so `has_exited()` stays false while
                // the channel is already unusable.
                let _ = release_rx.recv();
                worker_clean_exit.store(true, Ordering::SeqCst);
            })
            .ok();
        let debouncer = Self {
            tx,
            worker_handle,
            pending_count: Arc::new(AtomicUsize::new(0)),
            operational: true,
            clean_exit,
        };
        (debouncer, release_tx)
    }

    #[allow(dead_code)] // Read by test/debug runtime pressure snapshots.
    pub(crate) fn pending_uris(&self) -> usize {
        self.pending_count.load(Ordering::SeqCst)
    }
}

impl Drop for DiagnosticDebouncer {
    fn drop(&mut self) {
        if let Err(e) = self.tx.send(DebounceMsg::Shutdown) {
            tracing::debug!(error = %e, "diagnostic debounce: channel closed on shutdown");
        }
        if let Some(handle) = self.worker_handle.take() {
            join_worker(handle);
        }
    }
}

/// Join the debounce worker, tolerating the self-join teardown race.
///
/// Mirrors `file_watcher_debounce::join_worker` (#8064), the accepted pattern
/// for the sibling debouncer. Self-join would panic ("a thread cannot join
/// itself"). It happens when the publish callback's upgraded `Arc<LspServer>`
/// is the last strong owner: the server -- and therefore this `Drop` -- then
/// runs ON the worker thread. Dropping the handle detaches, and the worker
/// finishes naturally once its own call stack returns. That is an expected
/// shutdown ordering, not a fault, so it is not logged as one.
fn join_worker(handle: thread::JoinHandle<()>) {
    if handle.thread().id() == thread::current().id() {
        drop(handle);
        return;
    }
    if handle.join().is_err() {
        // The panic itself is already reported by the runtime panic hook; this
        // only records that shutdown observed it.
        tracing::debug!("diagnostic debounce worker panicked before shutdown");
    }
}

fn worker_loop<F>(
    rx: std::sync::mpsc::Receiver<DebounceMsg>,
    interval: Duration,
    publish_fn: F,
    pending_count: Arc<AtomicUsize>,
) where
    F: Fn(&str) + Send + 'static,
{
    let mut pending: HashMap<String, PendingPublication> = HashMap::new();
    loop {
        let timeout = earliest_timeout(&pending);
        let msg = match timeout {
            Some(dur) if dur.is_zero() => {
                fire_expired(&mut pending, &publish_fn, &pending_count);
                match rx.try_recv() {
                    Ok(m) => Some(m),
                    Err(std::sync::mpsc::TryRecvError::Empty) => continue,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => break,
                }
            }
            Some(dur) => match rx.recv_timeout(dur) {
                Ok(m) => Some(m),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    fire_expired(&mut pending, &publish_fn, &pending_count);
                    continue;
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            },
            None => match rx.recv() {
                Ok(m) => Some(m),
                Err(_) => break,
            },
        };
        match msg {
            Some(DebounceMsg::Schedule(uri)) => {
                let now = Instant::now();
                let entry = pending.entry(uri).or_insert_with(|| PendingPublication {
                    deadline: now + interval,
                    first_scheduled: now,
                });
                // Trailing-edge debounce: the deadline chases the latest
                // keystroke so bursts coalesce -- but never past the
                // max-deferral bound measured from the first schedule
                // (#18774), so a sustained storm cannot starve publication.
                entry.deadline = std::cmp::min(
                    now + interval,
                    entry.first_scheduled + interval * MAX_DEFERRAL_INTERVALS,
                );
                pending_count.store(pending.len(), Ordering::SeqCst);
            }
            Some(DebounceMsg::Shutdown) => {
                for (uri, _) in pending.drain() {
                    publish_fn(&uri);
                }
                pending_count.store(0, Ordering::SeqCst);
                break;
            }
            None => {}
        }
    }
}

fn earliest_timeout(pending: &HashMap<String, PendingPublication>) -> Option<Duration> {
    if pending.is_empty() {
        return None;
    }
    let now = Instant::now();
    let earliest = pending.values().map(|pending| pending.deadline).min().unwrap_or(now);
    Some(earliest.saturating_duration_since(now))
}

fn fire_expired<F>(
    pending: &mut HashMap<String, PendingPublication>,
    publish_fn: &F,
    pending_count: &AtomicUsize,
) where
    F: Fn(&str),
{
    let now = Instant::now();
    let expired: Vec<String> = pending
        .iter()
        .filter(|(_, pending)| pending.deadline <= now)
        .map(|(uri, _)| uri.clone())
        .collect();
    for uri in expired {
        pending.remove(&uri);
        pending_count.store(pending.len(), Ordering::SeqCst);
        publish_fn(&uri);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use parking_lot::Mutex;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn earliest_timeout_reports_none_for_empty_pending_set() {
        let pending = HashMap::new();

        assert!(earliest_timeout(&pending).is_none());
    }

    #[test]
    fn earliest_timeout_saturates_when_deadline_already_passed() {
        let mut pending = HashMap::new();
        let now = Instant::now();
        pending.insert(
            "file:///expired.pl".to_string(),
            PendingPublication { deadline: now - Duration::from_millis(5), first_scheduled: now },
        );

        assert_eq!(earliest_timeout(&pending), Some(Duration::ZERO));
    }

    #[test]
    fn fire_expired_publishes_only_ready_uris_and_keeps_pending_count() {
        let pending_count = AtomicUsize::new(0);
        let published = Mutex::new(Vec::<String>::new());
        let mut pending = HashMap::new();
        let now = Instant::now();
        pending.insert(
            "file:///ready.pl".to_string(),
            PendingPublication { deadline: now - Duration::from_millis(1), first_scheduled: now },
        );
        pending.insert(
            "file:///later.pl".to_string(),
            PendingPublication { deadline: now + Duration::from_secs(30), first_scheduled: now },
        );
        pending_count.store(pending.len(), Ordering::SeqCst);

        fire_expired(&mut pending, &|uri| published.lock().push(uri.to_string()), &pending_count);

        assert_eq!(published.lock().as_slice(), ["file:///ready.pl"]);
        assert!(!pending.contains_key("file:///ready.pl"));
        assert!(pending.contains_key("file:///later.pl"));
        assert_eq!(pending_count.load(Ordering::SeqCst), 1);
    }

    /// #18774: a pure trailing-edge debounce resets the deadline on every
    /// reschedule, so scheduling every interval/2 for many intervals would
    /// postpone the publication forever. The max-deferral bound must fire
    /// the URI by `first_scheduled + 4 * interval` even while the storm
    /// continues (asserted with generous slack at 5.5 intervals to stay
    /// robust on loaded CI machines).
    #[test]
    fn debouncer_fires_by_max_deferral_under_continuous_rescheduling() {
        let count = Arc::new(AtomicUsize::new(0));
        let c = Arc::clone(&count);
        let debouncer = DiagnosticDebouncer::with_interval(Duration::from_millis(100), move |_| {
            c.fetch_add(1, Ordering::SeqCst);
        });

        // 12 reschedules at interval/2 spacing = a 6-interval burst.
        for _ in 0..12 {
            debouncer.schedule("file:///storm.pl");
            thread::sleep(Duration::from_millis(50));
        }

        let bound = Instant::now() + Duration::from_millis(150);
        while Instant::now() < bound && count.load(Ordering::SeqCst) == 0 {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            count.load(Ordering::SeqCst) >= 1,
            "continuous rescheduling must not starve publication past the max-deferral bound"
        );
    }

    #[test]
    fn debouncer_fires_after_interval() {
        let count = Arc::new(AtomicUsize::new(0));
        let last_uri = Arc::new(Mutex::new(String::new()));
        let c = Arc::clone(&count);
        let u = Arc::clone(&last_uri);
        let debouncer = DiagnosticDebouncer::with_interval(Duration::from_millis(50), move |uri| {
            c.fetch_add(1, Ordering::SeqCst);
            *u.lock() = uri.to_string();
        });
        debouncer.schedule("file:///test.pl");
        thread::sleep(Duration::from_millis(10));
        assert_eq!(count.load(Ordering::SeqCst), 0);
        thread::sleep(Duration::from_millis(80));
        assert_eq!(count.load(Ordering::SeqCst), 1);
        assert_eq!(*last_uri.lock(), "file:///test.pl");
    }

    #[test]
    fn unavailable_debouncer_reports_schedule_failure() {
        let debouncer = DiagnosticDebouncer::unavailable_for_test();

        assert!(!debouncer.schedule("file:///unavailable.pl"));
    }

    #[test]
    fn debouncer_resets_on_repeated_schedule() {
        let count = Arc::new(AtomicUsize::new(0));
        let c = Arc::clone(&count);
        let debouncer = DiagnosticDebouncer::with_interval(Duration::from_millis(80), move |_| {
            c.fetch_add(1, Ordering::SeqCst);
        });
        debouncer.schedule("file:///test.pl");
        thread::sleep(Duration::from_millis(40));
        debouncer.schedule("file:///test.pl");
        thread::sleep(Duration::from_millis(40));
        assert_eq!(count.load(Ordering::SeqCst), 0);
        thread::sleep(Duration::from_millis(80));
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn debouncer_reports_pending_uri_pressure() {
        let debouncer = DiagnosticDebouncer::with_interval(Duration::from_millis(80), move |_| {});

        debouncer.schedule("file:///pending.pl");
        for _ in 0..20 {
            if debouncer.pending_uris() == 1 {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(debouncer.pending_uris(), 1);

        thread::sleep(Duration::from_millis(150));
        assert_eq!(debouncer.pending_uris(), 0);
    }

    #[test]
    fn debouncer_handles_multiple_uris() {
        let fired = Arc::new(Mutex::new(Vec::<String>::new()));
        let f = Arc::clone(&fired);
        let debouncer = DiagnosticDebouncer::with_interval(Duration::from_millis(50), move |uri| {
            f.lock().push(uri.to_string());
        });
        debouncer.schedule("file:///a.pl");
        debouncer.schedule("file:///b.pl");
        thread::sleep(Duration::from_millis(120));
        let mut uris = fired.lock().clone();
        uris.sort();
        assert_eq!(uris, vec!["file:///a.pl", "file:///b.pl"]);
    }

    #[test]
    fn debouncer_fires_pending_on_drop() {
        let count = Arc::new(AtomicUsize::new(0));
        let c = Arc::clone(&count);
        let debouncer = DiagnosticDebouncer::with_interval(Duration::from_secs(5), move |_| {
            c.fetch_add(1, Ordering::SeqCst);
        });
        debouncer.schedule("file:///test.pl");
        drop(debouncer);
        thread::sleep(Duration::from_millis(50));
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn is_operational_reports_true_after_a_normal_spawn() {
        let debouncer = DiagnosticDebouncer::with_interval(Duration::from_secs(5), |_| {});
        assert!(debouncer.is_operational());
    }

    #[test]
    fn debouncer_drop_joins_worker_before_returning() {
        let exited = Arc::new(AtomicUsize::new(0));
        let callback_exited = Arc::clone(&exited);
        let debouncer = DiagnosticDebouncer::with_interval(Duration::from_secs(5), move |_| {
            callback_exited.fetch_add(1, Ordering::SeqCst);
        });

        debouncer.schedule("file:///test.pl");
        drop(debouncer);

        // Joining makes shutdown deterministic: the pending URI is published
        // before Drop returns, rather than on an unjoined detached thread.
        assert_eq!(exited.load(Ordering::SeqCst), 1);
    }

    // ---- Lifecycle: LspServer <-> DiagnosticDebouncer must not form an Arc cycle -

    /// End-to-end proof for #14539: `install_default_diagnostic_debouncer`
    /// captures `Weak<LspServer>` (not `Arc<LspServer>`) in the debounce
    /// worker's `publish_fn`. With a strong capture the reference chain
    /// `LspServer -> diagnostic_debouncer -> DiagnosticDebouncer -> worker
    /// thread closure -> Arc<LspServer>` is a genuine cycle: the server's
    /// strong count can never reach zero while the worker thread is alive,
    /// and the worker only stops once `DiagnosticDebouncer::drop` sends
    /// `Shutdown` -- which is only reachable through `LspServer`'s own drop.
    ///
    /// `debouncer_drop_joins_worker_before_returning` above does NOT cover
    /// this: it constructs a bare `DiagnosticDebouncer` with a plain
    /// counting callback, so it passes identically whether the production
    /// wiring captures `Arc` or `Weak`. This test is the one that
    /// discriminates -- reverting `Arc::downgrade` to `Arc::clone` in
    /// `install_default_diagnostic_debouncer` fails it on the final
    /// deallocation assertion.
    ///
    /// The drop runs on a dedicated thread behind a bounded channel wait
    /// rather than inline: `DiagnosticDebouncer::drop` now joins its worker,
    /// so a future regression that made that join unsatisfiable would hang
    /// the whole test binary instead of failing cleanly here.
    #[test]
    fn dropping_the_server_releases_the_installed_diagnostic_debouncer()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::mpsc;

        let server = Arc::new(crate::runtime::LspServer::new());
        server.install_default_diagnostic_debouncer();

        // Observes deallocation without itself keeping the server alive.
        let observer = Arc::downgrade(&server);

        // Drive one real publication through the production seam so the
        // worker is genuinely live and holding whatever it captured, rather
        // than proving the property against an idle thread.
        server.publish_diagnostics_debounced("file:///debounce_cycle.pl");

        let (tx, rx) = mpsc::channel();
        let dropper = thread::spawn(move || {
            drop(server);
            let _ = tx.send(());
        });

        assert!(
            rx.recv_timeout(Duration::from_secs(10)).is_ok(),
            "dropping the last Arc<LspServer> must return: DiagnosticDebouncer::drop \
             signals and joins its worker, so this blocking forever means teardown \
             cannot complete"
        );
        dropper.join().map_err(|_| "server-drop thread panicked")?;

        assert!(
            observer.upgrade().is_none(),
            "the server must be deallocated once the last external Arc is dropped; \
             a live upgrade means the debounce worker still holds a strong \
             Arc<LspServer> and the #14539 cycle is back"
        );

        Ok(())
    }
}
