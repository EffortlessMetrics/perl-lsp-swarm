use crate::runtime::LspServer;
use crate::runtime::routing::{IndexAccessMode, route_index_access};
use perl_workspace::workspace_index::IndexCoordinator;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

/// Bounded wait for ordinary point queries (`WaitBriefly`). Cold-start
/// reference-index warm-up is often longer than this (#16650).
const INDEX_READY_WAIT_MS: u64 = 2_000;
/// Safety cap for `WaitUntilWarmed`. The wait returns as soon as indexing is
/// no longer in progress or the index leaves the building access mode. 30s
/// covers the default 10s initial scan budget and the observed ~15s Windows
/// cold-start discovery without leaving references unbounded (#16650).
const INDEX_WARM_WAIT_MS: u64 = 30_000;
const INDEX_READY_POLL_MS: u64 = 1;
#[cfg(any(test, feature = "expose_lsp_test_api"))]
// 30s: the timeout only bites when a test stalls before releasing the
// gate; a dropped release sender disconnects immediately. The long leash
// keeps gate-based race tests stable under fully parallel test loads
// (#13308).
//
// `pub(crate)` so `workspace`'s tests can assert their own wait budget
// outlasts this lease; a test-side wait shorter than the gate's own leash is a
// structural race with the harness, not a stricter measurement (#16695).
pub(crate) const INDEXING_START_GATE_WAIT_MS: u64 = 30_000;

/// LSP-level milestones used to measure when startup indexing becomes useful.
#[allow(dead_code)] // Provider readiness hooks land in the follow-up workload slice.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum ReadinessMilestone {
    /// Workspace indexing thread began.
    WorkspaceStart,
    /// The active document is ready for provider requests.
    ActiveDocumentReady,
    /// Direct imports of the active document are ready.
    DirectDependencySetReady,
    /// The full workspace index is ready.
    WholeWorkspaceReady,
}

impl ReadinessMilestone {
    pub(crate) fn field_name(self) -> &'static str {
        match self {
            Self::WorkspaceStart => "workspace_start_us",
            Self::ActiveDocumentReady => "active_document_ready_us",
            Self::DirectDependencySetReady => "direct_dependency_set_ready_us",
            Self::WholeWorkspaceReady => "whole_workspace_ready_us",
        }
    }
}

/// Provider classes whose first correct answer is useful during startup.
#[allow(dead_code)] // Provider readiness hooks land in the follow-up workload slice.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum ReadinessAnswerKind {
    /// Completion became correct for the active document.
    Completion,
    /// Hover became correct for the active document.
    Hover,
    /// Definition became correct for the active document.
    Definition,
    /// References became correct for the active document.
    References,
    /// Diagnostics became correct for the active document.
    Diagnostics,
}

impl ReadinessAnswerKind {
    #[cfg(any(test, feature = "expose_lsp_test_api"))]
    pub(crate) fn from_provider(provider: &str) -> Option<Self> {
        match provider {
            "completion" => Some(Self::Completion),
            "hover" => Some(Self::Hover),
            "definition" => Some(Self::Definition),
            "references" => Some(Self::References),
            "diagnostics" => Some(Self::Diagnostics),
            _ => None,
        }
    }

    #[cfg(any(test, feature = "expose_lsp_test_api"))]
    pub(crate) fn field_name(self) -> &'static str {
        match self {
            Self::Completion => "completion",
            Self::Hover => "hover",
            Self::Definition => "definition",
            Self::References => "references",
            Self::Diagnostics => "diagnostics",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FirstCorrectAnswerReceipt {
    elapsed_us: u64,
    expected_result_class: String,
    readiness_outcome: String,
    answering_tier: String,
    freshness: String,
    fallback_reason: Option<String>,
}

/// Provider observation validated against the provider response and receipt.
#[cfg(any(test, feature = "expose_lsp_test_api"))]
pub(crate) struct ValidatedReadinessObservation {
    expected_result_class: String,
    readiness_outcome: String,
    answering_tier: String,
    freshness: String,
    fallback_reason: Option<String>,
}

#[cfg(any(test, feature = "expose_lsp_test_api"))]
impl ValidatedReadinessObservation {
    pub(crate) fn new(
        expected_result_class: &str,
        readiness_outcome: &str,
        answering_tier: &str,
        freshness: &str,
        fallback_reason: Option<&str>,
    ) -> Self {
        Self {
            expected_result_class: expected_result_class.to_string(),
            readiness_outcome: readiness_outcome.to_string(),
            answering_tier: answering_tier.to_string(),
            freshness: freshness.to_string(),
            fallback_reason: fallback_reason.map(str::to_string),
        }
    }
}

/// LSP-owned receipt for startup usefulness, independent of index lifecycle state.
///
/// Timestamps are recorded relative to `workspace_start`.  The receipt accepts
/// explicit instants so deterministic synthetic workspaces can test transitions
/// without sleeps.  Provider hooks can add first-correct-answer evidence as the
/// readiness workload is connected in a later slice.
#[derive(Debug, Default)]
pub(crate) struct WorkspaceReadinessReceipt {
    workspace_start: Option<Instant>,
    milestones: BTreeMap<&'static str, u64>,
    first_correct_answers: BTreeMap<&'static str, FirstCorrectAnswerReceipt>,
    peak_queued_work: usize,
    memory_high_water_bytes: Option<u64>,
    active_document_uri: Option<String>,
    direct_dependency_uris: BTreeSet<String>,
    indexed_uris: BTreeSet<String>,
    #[cfg(any(test, feature = "expose_lsp_test_api"))]
    test_observer_id: Option<u64>,
}

impl WorkspaceReadinessReceipt {
    #[cfg(any(test, feature = "expose_lsp_test_api"))]
    pub(crate) fn set_test_observer_id(&mut self, observer_id: u64) {
        self.test_observer_id = Some(observer_id);
    }

    /// Record the start of a workspace indexing run once.
    pub(crate) fn record_workspace_start(&mut self, at: Instant) {
        if self.workspace_start.is_none() {
            self.workspace_start = Some(at);
            self.milestones.insert(ReadinessMilestone::WorkspaceStart.field_name(), 0);
        }
    }

    /// Start a new workspace run while preserving its optional readiness target.
    pub(crate) fn begin_workspace(&mut self, at: Instant) {
        self.milestones.clear();
        self.first_correct_answers.clear();
        self.peak_queued_work = 0;
        self.memory_high_water_bytes = None;
        self.indexed_uris.clear();
        self.workspace_start = None;
        self.record_workspace_start(at);
    }

    /// Set the active document and direct-dependency target used by a readiness probe.
    ///
    /// Targets are retained only in memory and are intentionally excluded from the
    /// path-free receipt summary.
    #[cfg(any(test, feature = "expose_lsp_test_api"))]
    pub(crate) fn set_readiness_target(
        &mut self,
        active_document_uri: Option<String>,
        direct_dependency_uris: impl IntoIterator<Item = String>,
    ) {
        self.active_document_uri = active_document_uri;
        self.direct_dependency_uris = direct_dependency_uris.into_iter().collect();
        self.indexed_uris.clear();
    }

    /// Return target and indexed-URI state for test-only lifecycle assertions.
    #[cfg(any(test, feature = "expose_lsp_test_api"))]
    #[allow(dead_code)] // Used by workspace lifecycle integration tests.
    pub(crate) fn test_target_state(&self) -> (Option<String>, BTreeSet<String>, BTreeSet<String>) {
        (
            self.active_document_uri.clone(),
            self.direct_dependency_uris.clone(),
            self.indexed_uris.clone(),
        )
    }

    /// Record an indexed URI and derive target milestones from the observed set.
    pub(crate) fn record_indexed_uri(&mut self, uri: &str, at: Instant) {
        self.indexed_uris.insert(uri.to_owned());
        if self.active_document_uri.as_deref() == Some(uri) {
            self.record_milestone(ReadinessMilestone::ActiveDocumentReady, at);
        }
        let dependencies_ready = if self.direct_dependency_uris.is_empty() {
            self.active_document_uri
                .as_deref()
                .is_some_and(|active| self.indexed_uris.contains(active))
        } else {
            self.direct_dependency_uris
                .iter()
                .all(|dependency| self.indexed_uris.contains(dependency))
        };
        if dependencies_ready {
            self.record_milestone(ReadinessMilestone::DirectDependencySetReady, at);
        }
    }

    /// Record the first observation of a readiness milestone.
    pub(crate) fn record_milestone(&mut self, milestone: ReadinessMilestone, at: Instant) {
        let Some(start) = self.workspace_start else {
            return;
        };
        self.milestones
            .entry(milestone.field_name())
            .or_insert_with(|| duration_us(at.saturating_duration_since(start)));
    }

    /// Record the first correct provider answer for a workload row.
    #[cfg(any(test, feature = "expose_lsp_test_api"))]
    #[allow(dead_code)] // Provider readiness hooks land in the follow-up workload slice.
    pub(crate) fn record_first_correct_answer(
        &mut self,
        kind: ReadinessAnswerKind,
        at: Instant,
        expected_result_class: &str,
        answering_tier: &str,
        freshness: &str,
        fallback_reason: Option<&str>,
    ) {
        self.record_provider_observation(
            kind,
            at,
            ValidatedReadinessObservation::new(
                expected_result_class,
                "not_observed",
                answering_tier,
                freshness,
                fallback_reason,
            ),
        );
    }

    /// Record the first oracle-confirmed provider observation during startup.
    #[cfg(any(test, feature = "expose_lsp_test_api"))]
    pub(crate) fn record_provider_observation(
        &mut self,
        kind: ReadinessAnswerKind,
        at: Instant,
        observation: ValidatedReadinessObservation,
    ) {
        let Some(start) = self.workspace_start else {
            return;
        };
        self.first_correct_answers.entry(kind.field_name()).or_insert_with(|| {
            FirstCorrectAnswerReceipt {
                elapsed_us: duration_us(at.saturating_duration_since(start)),
                expected_result_class: observation.expected_result_class,
                readiness_outcome: observation.readiness_outcome,
                answering_tier: observation.answering_tier,
                freshness: observation.freshness,
                fallback_reason: observation.fallback_reason,
            }
        });
    }

    /// Record the largest observed amount of queued startup work.
    pub(crate) fn record_peak_queued_work(&mut self, queued_work: usize) {
        self.peak_queued_work = self.peak_queued_work.max(queued_work);
    }

    /// Record a memory high-water mark when the host can provide one.
    #[allow(dead_code)] // Host memory sampling lands with the readiness runner.
    pub(crate) fn record_memory_high_water(&mut self, bytes: u64) {
        self.memory_high_water_bytes = Some(match self.memory_high_water_bytes {
            Some(previous) => previous.max(bytes),
            None => bytes,
        });
    }

    /// Return the path-free structured readiness receipt.
    pub(crate) fn summary_json(&self) -> Value {
        let milestone = |name: &'static str| self.milestones.get(name).copied();
        let answers = self
            .first_correct_answers
            .iter()
            .map(|(kind, receipt)| {
                (
                    (*kind).to_string(),
                    json!({
                        "elapsed_us": receipt.elapsed_us,
                        "expected_result_class": receipt.expected_result_class,
                        "readiness_outcome": receipt.readiness_outcome,
                        "answering_tier": receipt.answering_tier,
                        "freshness": receipt.freshness,
                        "fallback_reason": receipt.fallback_reason,
                    }),
                )
            })
            .collect::<serde_json::Map<_, _>>();

        json!({
            "workspace_start_us": milestone("workspace_start_us"),
            "active_document_ready_us": milestone("active_document_ready_us"),
            "direct_dependency_set_ready_us": milestone("direct_dependency_set_ready_us"),
            "whole_workspace_ready_us": milestone("whole_workspace_ready_us"),
            "first_correct_answers": answers,
            "peak_queued_work": self.peak_queued_work,
            "memory_high_water_bytes": self.memory_high_water_bytes,
        })
    }

    /// Emit the current readiness receipt without exposing host paths.
    pub(crate) fn log(&self) {
        let receipt = self.summary_json();
        tracing::info!(
            target: "perl_lsp::workspace_readiness",
            receipt = %receipt,
            "Workspace readiness receipt"
        );
        #[cfg(any(test, feature = "expose_lsp_test_api"))]
        notify_workspace_readiness_receipt(receipt, self.test_observer_id);
        #[cfg(not(any(test, feature = "expose_lsp_test_api")))]
        notify_workspace_readiness_receipt(receipt, None);
    }
}

fn duration_us(duration: Duration) -> u64 {
    u64::try_from(duration.as_micros()).unwrap_or(u64::MAX)
}

/// Policy determining how a provider handles index-not-ready states.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IndexReadinessPolicy {
    /// Point queries may briefly wait for a ready index, then fall back honestly.
    WaitBriefly,
    /// Hold until reference-index warm-up completes (or the safety cap).
    ///
    /// Used by `textDocument/references` so a cold-start empty index is not
    /// answered as a real result after the 2s `WaitBriefly` cap (#16650).
    WaitUntilWarmed,
    /// Background streams should use their current snapshot and never block.
    SnapshotOnly,
    /// Unsafe edits must refuse stale or partial index state.
    FailClosed,
    /// Local-only providers should not consult workspace index readiness.
    LocalOnly,
}

const ALL_INDEX_READINESS_POLICIES: [IndexReadinessPolicy; 5] = [
    IndexReadinessPolicy::WaitBriefly,
    IndexReadinessPolicy::WaitUntilWarmed,
    IndexReadinessPolicy::SnapshotOnly,
    IndexReadinessPolicy::FailClosed,
    IndexReadinessPolicy::LocalOnly,
];

/// Wait budget selected by policy. Non-waiting policies report zero.
pub(crate) fn index_readiness_wait_budget(policy: IndexReadinessPolicy) -> Duration {
    match policy {
        IndexReadinessPolicy::WaitBriefly => Duration::from_millis(INDEX_READY_WAIT_MS),
        IndexReadinessPolicy::WaitUntilWarmed => Duration::from_millis(INDEX_WARM_WAIT_MS),
        IndexReadinessPolicy::SnapshotOnly
        | IndexReadinessPolicy::FailClosed
        | IndexReadinessPolicy::LocalOnly => Duration::ZERO,
    }
}

/// Readiness policy for `textDocument/references`: hold until warm-up
/// completes rather than answering from a cold empty index after 2s (#16650).
pub(crate) fn references_index_readiness_policy() -> IndexReadinessPolicy {
    IndexReadinessPolicy::WaitUntilWarmed
}

/// Result of applying an index readiness policy.
#[derive(Debug)]
pub(crate) enum IndexReadinessOutcome {
    /// Full workspace index access is available.
    Ready,
    /// A wait happened and produced a non-ready but fallback-safe state.
    Waited(&'static str),
    /// The index is not ready and the provider should use local fallback.
    Partial(&'static str),
    /// The provider deliberately stayed on the current snapshot.
    SnapshotOnly(&'static str),
    /// The provider is local-only and did not consult index readiness.
    LocalOnly(&'static str),
    /// An unsafe operation must fail closed.
    Stale(&'static str),
    /// The bounded wait expired while the index was still building.
    TimedOut(&'static str),
}

impl IndexReadinessOutcome {
    /// Returns true when full workspace index access is available.
    pub(crate) fn is_ready(&self) -> bool {
        matches!(self, IndexReadinessOutcome::Ready)
    }

    /// Returns true when a local or partial fallback is safe.
    pub(crate) fn is_fallback_safe(&self) -> bool {
        matches!(
            self,
            IndexReadinessOutcome::Waited(_)
                | IndexReadinessOutcome::Partial(_)
                | IndexReadinessOutcome::SnapshotOnly(_)
                | IndexReadinessOutcome::LocalOnly(_)
                | IndexReadinessOutcome::TimedOut(_)
        )
    }

    /// Returns true when an unsafe operation should be refused.
    pub(crate) fn is_unsafe_rejected(&self) -> bool {
        matches!(self, IndexReadinessOutcome::Stale(_))
    }

    /// Returns a stable reason suitable for traces and user-visible receipts.
    pub(crate) fn reason(&self) -> &'static str {
        match self {
            IndexReadinessOutcome::Ready => "index ready",
            IndexReadinessOutcome::Waited(reason)
            | IndexReadinessOutcome::Partial(reason)
            | IndexReadinessOutcome::SnapshotOnly(reason)
            | IndexReadinessOutcome::LocalOnly(reason)
            | IndexReadinessOutcome::Stale(reason)
            | IndexReadinessOutcome::TimedOut(reason) => reason,
        }
    }
}

/// Apply the provider-specific index readiness policy, interrupting any bounded
/// wait as soon as `cancelled` reports the request was cancelled. A request
/// cancelled during reference-index warm-up must release its read worker
/// instead of holding it for the remaining wait budget (#16687 review).
pub(crate) fn check_readiness_with_cancellation(
    coordinator: Option<&Arc<IndexCoordinator>>,
    indexing_in_progress: &AtomicBool,
    policy: IndexReadinessPolicy,
    cancelled: Option<&dyn Fn() -> bool>,
) -> IndexReadinessOutcome {
    debug_assert!(ALL_INDEX_READINESS_POLICIES.contains(&policy));
    check_readiness_with_budget_and_cancellation(
        coordinator,
        indexing_in_progress,
        policy,
        index_readiness_wait_budget(policy),
        cancelled,
    )
}

/// Backward-compatible entry for providers that do not observe cancellation.
pub(crate) fn check_readiness(
    coordinator: Option<&Arc<IndexCoordinator>>,
    indexing_in_progress: &AtomicBool,
    policy: IndexReadinessPolicy,
) -> IndexReadinessOutcome {
    check_readiness_with_cancellation(coordinator, indexing_in_progress, policy, None)
}

fn check_readiness_with_budget_and_cancellation(
    coordinator: Option<&Arc<IndexCoordinator>>,
    indexing_in_progress: &AtomicBool,
    policy: IndexReadinessPolicy,
    wait_budget: Duration,
    cancelled: Option<&dyn Fn() -> bool>,
) -> IndexReadinessOutcome {
    match policy {
        IndexReadinessPolicy::LocalOnly => IndexReadinessOutcome::LocalOnly("local-only provider"),
        IndexReadinessPolicy::SnapshotOnly => {
            IndexReadinessOutcome::SnapshotOnly("snapshot-only provider")
        }
        IndexReadinessPolicy::FailClosed => match route_index_access(coordinator) {
            IndexAccessMode::Full(_) => IndexReadinessOutcome::Ready,
            IndexAccessMode::Partial(reason) => IndexReadinessOutcome::Stale(reason),
            IndexAccessMode::None => IndexReadinessOutcome::Stale("no workspace index"),
        },
        IndexReadinessPolicy::WaitBriefly | IndexReadinessPolicy::WaitUntilWarmed => {
            check_wait_until_index_leaves_building(
                coordinator,
                indexing_in_progress,
                wait_budget,
                cancelled,
            )
        }
    }
}

#[cfg(feature = "expose_lsp_test_api")]
fn signal_references_warm_wait_entered(wait_budget: Duration) {
    use std::sync::atomic::{AtomicUsize, Ordering};

    if wait_budget <= Duration::from_millis(INDEX_READY_WAIT_MS) {
        return;
    }
    let Some(directory) = std::env::var_os("PERL_LSP_TEST_INDEX_GATE_DIR") else {
        return;
    };
    let directory = std::path::Path::new(&directory);
    if let Err(error) = std::fs::write(directory.join("references-wait-entered"), b"") {
        tracing::warn!(%error, "stdio proof references wait could not signal entry");
    }
    static REFERENCES_WARM_WAIT_ENTERED: AtomicUsize = AtomicUsize::new(0);
    let entered = REFERENCES_WARM_WAIT_ENTERED.fetch_add(1, Ordering::SeqCst) + 1;
    if let Err(error) =
        std::fs::write(directory.join("references-wait-count"), entered.to_string().as_bytes())
    {
        tracing::warn!(%error, "stdio proof references wait count could not be written");
    }
    if entered >= 4
        && let Err(error) = std::fs::write(directory.join("references-wait-four-entered"), b"")
    {
        tracing::warn!(%error, "stdio proof four-reference wait barrier could not be written");
    }
}

#[cfg(not(feature = "expose_lsp_test_api"))]
fn signal_references_warm_wait_entered(_wait_budget: Duration) {}

fn check_wait_until_index_leaves_building(
    coordinator: Option<&Arc<IndexCoordinator>>,
    indexing_in_progress: &AtomicBool,
    wait_budget: Duration,
    cancelled: Option<&dyn Fn() -> bool>,
) -> IndexReadinessOutcome {
    let Some(coord) = coordinator else {
        return IndexReadinessOutcome::Partial("no workspace index");
    };

    let deadline = Instant::now() + wait_budget;
    let mut waited = false;

    loop {
        if !indexing_in_progress.load(Ordering::Acquire) {
            return match access_mode_to_readiness(route_index_access(Some(coord))) {
                IndexReadinessOutcome::Partial(reason) if waited => {
                    IndexReadinessOutcome::Waited(reason)
                }
                other => other,
            };
        }

        match route_index_access(Some(coord)) {
            IndexAccessMode::Full(_) => {
                tracing::debug!("check_readiness: index is Ready");
                return IndexReadinessOutcome::Ready;
            }
            IndexAccessMode::Partial(reason) => {
                if !reason.starts_with("index building") {
                    tracing::debug!(reason, "check_readiness: index degraded, proceeding");
                    return if waited {
                        IndexReadinessOutcome::Waited(reason)
                    } else {
                        IndexReadinessOutcome::Partial(reason)
                    };
                }

                if !waited && wait_budget > Duration::from_millis(INDEX_READY_WAIT_MS) {
                    signal_references_warm_wait_entered(wait_budget);
                }
                waited = true;
                notify_index_ready_wait_entered();
                if Instant::now() >= deadline {
                    tracing::debug!(
                        reason,
                        "check_readiness: deadline reached, serving partial index"
                    );
                    return IndexReadinessOutcome::TimedOut(reason);
                }
                // A cancelled request must not keep sleeping on a bounded read
                // worker for the remaining budget (#16687 review).
                if cancelled.is_some_and(|is_cancelled| is_cancelled()) {
                    tracing::debug!(
                        reason,
                        "check_readiness: request cancelled during warm-up wait"
                    );
                    return IndexReadinessOutcome::Partial(
                        "request cancelled during readiness wait",
                    );
                }
                std::thread::sleep(Duration::from_millis(INDEX_READY_POLL_MS));
            }
            IndexAccessMode::None => return IndexReadinessOutcome::Partial("no workspace index"),
        }
    }
}

fn access_mode_to_readiness(access_mode: IndexAccessMode<'_>) -> IndexReadinessOutcome {
    match access_mode {
        IndexAccessMode::Full(_) => IndexReadinessOutcome::Ready,
        IndexAccessMode::Partial(reason) => IndexReadinessOutcome::Partial(reason),
        IndexAccessMode::None => IndexReadinessOutcome::Partial("no workspace index"),
    }
}

#[cfg(any(test, feature = "expose_lsp_test_api"))]
static INDEX_READY_WAIT_ENTERED_OBSERVER: std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>> =
    std::sync::Mutex::new(None);

#[cfg(any(test, feature = "expose_lsp_test_api"))]
static WORKSPACE_READINESS_RECEIPT_OBSERVERS: std::sync::Mutex<
    Vec<(u64, std::sync::mpsc::Sender<Value>)>,
> = std::sync::Mutex::new(Vec::new());

#[cfg(any(test, feature = "expose_lsp_test_api"))]
pub(crate) struct WorkspaceIndexingStartGate {
    pub(crate) started: std::sync::mpsc::Sender<()>,
    pub(crate) release: std::sync::mpsc::Receiver<()>,
}

#[cfg(any(test, feature = "expose_lsp_test_api"))]
#[allow(dead_code)] // Test-only receipt observers are constructed by the test harness.
static NEXT_WORKSPACE_READINESS_RECEIPT_OBSERVER_ID: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(1);

#[cfg(any(test, feature = "expose_lsp_test_api"))]
pub(crate) fn set_index_ready_wait_entered_observer(sender: std::sync::mpsc::Sender<()>) {
    if let Ok(mut observer) = INDEX_READY_WAIT_ENTERED_OBSERVER.lock() {
        *observer = Some(sender);
    }
}

#[cfg(any(test, feature = "expose_lsp_test_api"))]
fn notify_index_ready_wait_entered() {
    let sender =
        INDEX_READY_WAIT_ENTERED_OBSERVER.lock().ok().and_then(|mut observer| observer.take());
    if let Some(sender) = sender {
        let _ = sender.send(());
    }
}

#[cfg(not(any(test, feature = "expose_lsp_test_api")))]
fn notify_index_ready_wait_entered() {}

/// Serializes tests that reach the `index building` wait, which consumes the
/// process-global `INDEX_READY_WAIT_ENTERED_OBSERVER` slot (#15016).
///
/// `notify_index_ready_wait_entered` takes whichever sender is installed. A
/// peer test that enters that wait while another test's observer is armed
/// steals the signal, so the installer can observe `Partial` instead of
/// `Waited`. Hold this lock for the full body of every test that can call
/// `notify_index_ready_wait_entered`.
///
/// Self-heals from a poisoned lock, matching `timing::capture::test_lock`.
#[cfg(test)]
pub(crate) fn readiness_wait_path_test_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(any(test, feature = "expose_lsp_test_api"))]
/// Removes a test-only readiness receipt observer when dropped.
#[allow(dead_code)] // Test-only receipt observers are used only by readiness probes.
pub(crate) struct WorkspaceReadinessReceiptObserverGuard {
    id: u64,
}

#[cfg(any(test, feature = "expose_lsp_test_api"))]
#[allow(dead_code)] // Test-only receipt observers are used only by readiness probes.
impl WorkspaceReadinessReceiptObserverGuard {
    pub(crate) fn id(&self) -> u64 {
        self.id
    }
}

#[cfg(any(test, feature = "expose_lsp_test_api"))]
impl Drop for WorkspaceReadinessReceiptObserverGuard {
    fn drop(&mut self) {
        if let Ok(mut observers) = WORKSPACE_READINESS_RECEIPT_OBSERVERS.lock() {
            observers.retain(|(id, _)| *id != self.id);
        }
    }
}

#[cfg(any(test, feature = "expose_lsp_test_api"))]
#[allow(dead_code)] // Test-only receipt observers are registered by readiness probes.
pub(crate) fn set_workspace_readiness_receipt_observer(
    sender: std::sync::mpsc::Sender<Value>,
) -> WorkspaceReadinessReceiptObserverGuard {
    let id = NEXT_WORKSPACE_READINESS_RECEIPT_OBSERVER_ID
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    if let Ok(mut observers) = WORKSPACE_READINESS_RECEIPT_OBSERVERS.lock() {
        observers.push((id, sender));
    }
    WorkspaceReadinessReceiptObserverGuard { id }
}

#[cfg(any(test, feature = "expose_lsp_test_api"))]
pub(crate) fn set_workspace_indexing_start_gate(
    gate: &std::sync::Mutex<Option<WorkspaceIndexingStartGate>>,
    started: std::sync::mpsc::Sender<()>,
    release: std::sync::mpsc::Receiver<()>,
) {
    if let Ok(mut gate) = gate.lock() {
        *gate = Some(WorkspaceIndexingStartGate { started, release });
    }
}

#[cfg(any(test, feature = "expose_lsp_test_api"))]
pub(crate) fn notify_workspace_indexing_started(
    gate: &std::sync::Mutex<Option<WorkspaceIndexingStartGate>>,
) {
    let gate = gate.lock().ok().and_then(|mut gate| gate.take());
    if let Some(gate) = gate {
        let _ = gate.started.send(());
        if gate.release.recv_timeout(Duration::from_millis(INDEXING_START_GATE_WAIT_MS)).is_err() {
            tracing::warn!(
                timeout_ms = INDEXING_START_GATE_WAIT_MS,
                "readiness indexing start gate was not released before timeout"
            );
        }
    }
}

#[cfg(all(feature = "workspace", any(test, feature = "expose_lsp_test_api")))]
pub(crate) fn set_indexing_commit_gate(
    gate: &std::sync::Mutex<Option<WorkspaceIndexingStartGate>>,
    started: std::sync::mpsc::Sender<()>,
    release: std::sync::mpsc::Receiver<()>,
) {
    if let Ok(mut gate) = gate.lock() {
        *gate = Some(WorkspaceIndexingStartGate { started, release });
    }
}

/// Test-only gate fired inside the startup scan's per-file commit critical
/// section, after `indexing_transition_lock` is acquired (#13308). It lets a
/// regression test pause the background indexer at exactly the point where
/// didOpen's insertion must wait for it.
#[cfg(all(feature = "workspace", any(test, feature = "expose_lsp_test_api")))]
pub(crate) fn notify_indexing_commit_gate(
    gate: &std::sync::Mutex<Option<WorkspaceIndexingStartGate>>,
) {
    let gate = gate.lock().ok().and_then(|mut gate| gate.take());
    if let Some(gate) = gate {
        let _ = gate.started.send(());
        if gate.release.recv_timeout(Duration::from_millis(INDEXING_START_GATE_WAIT_MS)).is_err() {
            tracing::warn!(
                timeout_ms = INDEXING_START_GATE_WAIT_MS,
                "indexing commit gate was not released before timeout"
            );
        }
    }
}

#[cfg(any(test, feature = "expose_lsp_test_api"))]
fn notify_workspace_readiness_receipt(receipt: Value, observer_id: Option<u64>) {
    let senders = WORKSPACE_READINESS_RECEIPT_OBSERVERS
        .lock()
        .ok()
        .map(|observers| {
            observers
                .iter()
                .filter(|(id, _)| Some(*id) == observer_id)
                .map(|(_, sender)| sender.clone())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    for sender in senders {
        let _ = sender.send(receipt.clone());
    }
}

#[cfg(not(any(test, feature = "expose_lsp_test_api")))]
fn notify_workspace_readiness_receipt(_receipt: Value, _observer_id: Option<u64>) {}

#[cfg(feature = "workspace")]
thread_local! {
    static REFERENCES_WARMUP_ALREADY_WAITED: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

/// References warm-up ran on the scheduler path before this handler acquired
/// a read worker (#16700). Owned here, beside the readiness wait it elides, so
/// the generic scheduler layer does not import the workspace module.
#[cfg(feature = "workspace")]
pub(in crate::runtime) fn set_references_warmup_already_waited(elided: bool) {
    REFERENCES_WARMUP_ALREADY_WAITED.with(|flag| flag.set(elided));
}

#[cfg(feature = "workspace")]
pub(in crate::runtime) fn references_warmup_already_waited() -> bool {
    REFERENCES_WARMUP_ALREADY_WAITED.with(|flag| flag.get())
}

#[cfg(test)]
mod tests {
    use super::{
        IndexReadinessOutcome, IndexReadinessPolicy, ReadinessAnswerKind, ReadinessMilestone,
        WorkspaceReadinessReceipt, check_readiness_with_budget_and_cancellation,
        check_readiness_with_cancellation, index_readiness_wait_budget,
        references_index_readiness_policy, set_index_ready_wait_entered_observer,
    };
    use anyhow::{Result, anyhow};
    use perl_workspace::workspace_index::{DegradationReason, IndexCoordinator};
    use serde_json::json;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    use std::time::{Duration, Instant};

    #[test]
    fn readiness_receipt_records_deterministic_first_useful_answer() -> Result<()> {
        let start = Instant::now();
        let mut receipt = WorkspaceReadinessReceipt::default();
        receipt.record_workspace_start(start);
        receipt.record_milestone(
            ReadinessMilestone::ActiveDocumentReady,
            start + Duration::from_micros(10),
        );
        receipt.record_first_correct_answer(
            ReadinessAnswerKind::Completion,
            start + Duration::from_micros(25),
            "non_empty_exact",
            "semantic_source_backed",
            "current_generation",
            Some("partial_index"),
        );
        receipt.record_first_correct_answer(
            ReadinessAnswerKind::Completion,
            start + Duration::from_micros(50),
            "must_not_replace_first",
            "wrong_tier",
            "stale",
            None,
        );
        receipt.record_peak_queued_work(4);
        receipt.record_peak_queued_work(2);
        receipt.record_memory_high_water(128);
        receipt.record_memory_high_water(64);

        let summary = receipt.summary_json();
        assert_eq!(summary["workspace_start_us"], 0);
        assert_eq!(summary["active_document_ready_us"], 10);
        assert_eq!(summary["first_correct_answers"]["completion"]["elapsed_us"], 25);
        assert_eq!(
            summary["first_correct_answers"]["completion"]["expected_result_class"],
            "non_empty_exact"
        );
        assert_eq!(
            summary["first_correct_answers"]["completion"]["fallback_reason"],
            "partial_index"
        );
        assert_eq!(summary["peak_queued_work"], 4);
        assert_eq!(summary["memory_high_water_bytes"], 128);
        Ok(())
    }

    #[test]
    fn readiness_receipt_requires_active_document_for_empty_dependency_set() -> Result<()> {
        let start = Instant::now();
        let mut receipt = WorkspaceReadinessReceipt::default();
        receipt.set_readiness_target(Some("file:///active.pl".to_string()), std::iter::empty());
        receipt.record_workspace_start(start);
        receipt.record_indexed_uri("file:///unrelated.pl", start + Duration::from_micros(5));
        let unrelated_summary = receipt.summary_json();
        if unrelated_summary["direct_dependency_set_ready_us"].is_number() {
            return Err(anyhow!("unrelated URI marked empty dependency set ready"));
        }

        receipt.record_indexed_uri("file:///active.pl", start + Duration::from_micros(10));
        let active_summary = receipt.summary_json();
        if active_summary["active_document_ready_us"] != 10
            || active_summary["direct_dependency_set_ready_us"] != 10
        {
            return Err(anyhow!("active-document readiness was not recorded: {active_summary}"));
        }
        Ok(())
    }

    #[test]
    fn readiness_receipt_begin_workspace_clears_previous_run_state() -> Result<()> {
        let start = Instant::now();
        let mut receipt = WorkspaceReadinessReceipt::default();
        receipt.set_readiness_target(
            Some("file:///active.pl".to_string()),
            ["file:///dependency.pm".to_string()],
        );
        receipt.record_workspace_start(start);
        receipt.record_indexed_uri("file:///active.pl", start + Duration::from_micros(10));
        receipt.record_provider_observation(
            ReadinessAnswerKind::Completion,
            start + Duration::from_micros(20),
            super::ValidatedReadinessObservation::new(
                "explicit_partial_or_fallback",
                "partial",
                "fallback",
                "current_generation",
                Some("partial_index"),
            ),
        );
        receipt.record_peak_queued_work(4);
        receipt.record_memory_high_water(128);

        let next_start = start + Duration::from_micros(100);
        receipt.begin_workspace(next_start);
        if receipt.active_document_uri.as_deref() != Some("file:///active.pl")
            || receipt.direct_dependency_uris.len() != 1
            || !receipt.first_correct_answers.is_empty()
            || !receipt.indexed_uris.is_empty()
            || receipt.peak_queued_work != 0
            || receipt.memory_high_water_bytes.is_some()
        {
            return Err(anyhow!("workspace run state was not reset while preserving targets"));
        }
        let summary = receipt.summary_json();
        if summary["first_correct_answers"] != json!({})
            || summary["active_document_ready_us"].is_number()
            || summary["whole_workspace_ready_us"].is_number()
        {
            return Err(anyhow!("stale readiness state leaked into next run: {summary}"));
        }
        Ok(())
    }

    #[test]
    fn workspace_indexing_start_gate_does_not_wait_for_dropped_release_sender() -> Result<()> {
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        drop(release_tx);
        let gate = std::sync::Mutex::new(Some(super::WorkspaceIndexingStartGate {
            started: started_tx,
            release: release_rx,
        }));
        super::notify_workspace_indexing_started(&gate);
        started_rx.recv_timeout(Duration::from_secs(1))?;
        if gate.lock().map_err(|_| anyhow::anyhow!("gate lock poisoned"))?.is_some() {
            return Err(anyhow!("start gate was not consumed"));
        }
        Ok(())
    }

    #[test]
    fn readiness_contract_waitbriefly_ready_returns_ready() -> Result<()> {
        let coordinator = Arc::new(IndexCoordinator::new());
        coordinator.transition_to_ready(1, 1);
        let indexing = AtomicBool::new(false);

        let outcome = check_readiness_with_cancellation(
            Some(&coordinator),
            &indexing,
            IndexReadinessPolicy::WaitBriefly,
            None,
        );

        assert!(matches!(outcome, IndexReadinessOutcome::Ready));
        assert!(outcome.is_ready());
        assert_eq!(outcome.reason(), "index ready");
        Ok(())
    }

    #[test]
    fn readiness_contract_waitbriefly_building_times_out() -> Result<()> {
        let _serial = super::readiness_wait_path_test_lock();
        let coordinator = Arc::new(IndexCoordinator::new());
        let indexing = AtomicBool::new(true);

        let outcome = check_readiness_with_budget_and_cancellation(
            Some(&coordinator),
            &indexing,
            IndexReadinessPolicy::WaitBriefly,
            Duration::from_millis(2),
            None,
        );

        assert!(matches!(outcome, IndexReadinessOutcome::TimedOut(_)));
        assert!(outcome.is_fallback_safe());
        assert!(outcome.reason().starts_with("index building"));
        Ok(())
    }

    #[test]
    fn readiness_contract_wait_until_warmed_aborts_when_cancelled() -> Result<()> {
        let _serial = super::readiness_wait_path_test_lock();
        let coordinator = Arc::new(IndexCoordinator::new());
        let indexing = AtomicBool::new(true);
        let cancelled = || true;

        let started = Instant::now();
        let outcome = check_readiness_with_budget_and_cancellation(
            Some(&coordinator),
            &indexing,
            IndexReadinessPolicy::WaitUntilWarmed,
            index_readiness_wait_budget(IndexReadinessPolicy::WaitUntilWarmed),
            Some(&cancelled),
        );
        let elapsed = started.elapsed();

        assert!(matches!(outcome, IndexReadinessOutcome::Partial(_)));
        assert!(outcome.is_fallback_safe());
        assert_eq!(outcome.reason(), "request cancelled during readiness wait");
        assert!(
            elapsed < Duration::from_secs(5),
            "cancelled warm-up wait must release promptly, took {elapsed:?}"
        );
        Ok(())
    }

    #[test]
    fn readiness_contract_wait_until_warmed_uncancelled_predicate_keeps_timeout() -> Result<()> {
        let _serial = super::readiness_wait_path_test_lock();
        let coordinator = Arc::new(IndexCoordinator::new());
        let indexing = AtomicBool::new(true);
        let cancelled = || false;

        let outcome = check_readiness_with_budget_and_cancellation(
            Some(&coordinator),
            &indexing,
            IndexReadinessPolicy::WaitUntilWarmed,
            Duration::from_millis(2),
            Some(&cancelled),
        );

        assert!(matches!(outcome, IndexReadinessOutcome::TimedOut(_)));
        assert!(outcome.is_fallback_safe());
        assert!(outcome.reason().starts_with("index building"));
        Ok(())
    }

    #[test]
    fn readiness_contract_waitbriefly_building_can_become_ready() -> Result<()> {
        let _serial = super::readiness_wait_path_test_lock();
        let coordinator = Arc::new(IndexCoordinator::new());
        let indexing = Arc::new(AtomicBool::new(true));
        let worker_coordinator = Arc::clone(&coordinator);
        let worker_indexing = Arc::clone(&indexing);

        let worker = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(10));
            worker_coordinator.transition_to_ready(1, 1);
            worker_indexing.store(false, Ordering::Release);
        });

        let outcome = check_readiness_with_budget_and_cancellation(
            Some(&coordinator),
            indexing.as_ref(),
            IndexReadinessPolicy::WaitBriefly,
            Duration::from_millis(500),
            None,
        );

        worker.join().map_err(|_| anyhow::anyhow!("readiness transition thread panicked"))?;
        assert!(matches!(outcome, IndexReadinessOutcome::Ready));
        Ok(())
    }

    #[test]
    fn readiness_contract_failclosed_rejects_building_index() -> Result<()> {
        let coordinator = Arc::new(IndexCoordinator::new());
        let indexing = AtomicBool::new(true);

        let outcome = check_readiness_with_cancellation(
            Some(&coordinator),
            &indexing,
            IndexReadinessPolicy::FailClosed,
            None,
        );

        assert!(matches!(outcome, IndexReadinessOutcome::Stale(_)));
        assert!(outcome.is_unsafe_rejected());
        Ok(())
    }

    #[test]
    fn readiness_contract_snapshot_only_does_not_wait() -> Result<()> {
        let coordinator = Arc::new(IndexCoordinator::new());
        let indexing = AtomicBool::new(true);

        let outcome = check_readiness_with_cancellation(
            Some(&coordinator),
            &indexing,
            IndexReadinessPolicy::SnapshotOnly,
            None,
        );

        assert!(matches!(outcome, IndexReadinessOutcome::SnapshotOnly(_)));
        assert!(indexing.load(Ordering::Acquire));
        assert!(outcome.is_fallback_safe());
        Ok(())
    }

    #[test]
    fn readiness_contract_local_only_ignores_missing_coordinator() -> Result<()> {
        let indexing = AtomicBool::new(true);

        let outcome = check_readiness_with_cancellation(
            None,
            &indexing,
            IndexReadinessPolicy::LocalOnly,
            None,
        );

        assert!(matches!(outcome, IndexReadinessOutcome::LocalOnly(_)));
        assert!(outcome.is_fallback_safe());
        Ok(())
    }

    #[test]
    fn readiness_contract_outcome_helpers_cover_all_non_ready_states() -> Result<()> {
        let outcomes = [
            (IndexReadinessOutcome::Ready, false, false, "index ready"),
            (IndexReadinessOutcome::Waited("waited"), true, false, "waited"),
            (IndexReadinessOutcome::Partial("partial"), true, false, "partial"),
            (IndexReadinessOutcome::SnapshotOnly("snapshot-only"), true, false, "snapshot-only"),
            (IndexReadinessOutcome::LocalOnly("local-only"), true, false, "local-only"),
            (IndexReadinessOutcome::Stale("stale"), false, true, "stale"),
            (IndexReadinessOutcome::TimedOut("timed out"), true, false, "timed out"),
        ];

        for (outcome, fallback_safe, unsafe_rejected, reason) in outcomes {
            assert_eq!(outcome.is_fallback_safe(), fallback_safe);
            assert_eq!(outcome.is_unsafe_rejected(), unsafe_rejected);
            assert_eq!(outcome.reason(), reason);
        }
        Ok(())
    }

    #[test]
    fn readiness_contract_failclosed_allows_ready_index() -> Result<()> {
        let coordinator = Arc::new(IndexCoordinator::new());
        coordinator.transition_to_ready(1, 1);
        let indexing = AtomicBool::new(false);

        let outcome = check_readiness_with_cancellation(
            Some(&coordinator),
            &indexing,
            IndexReadinessPolicy::FailClosed,
            None,
        );

        assert!(outcome.is_ready());
        assert_eq!(outcome.reason(), "index ready");
        Ok(())
    }

    #[test]
    fn readiness_contract_failclosed_rejects_missing_index() -> Result<()> {
        let indexing = AtomicBool::new(false);

        let outcome = check_readiness_with_cancellation(
            None,
            &indexing,
            IndexReadinessPolicy::FailClosed,
            None,
        );

        assert!(matches!(outcome, IndexReadinessOutcome::Stale(_)));
        assert!(outcome.is_unsafe_rejected());
        assert_eq!(outcome.reason(), "no workspace index");
        Ok(())
    }

    #[test]
    fn readiness_contract_waitbriefly_missing_index_is_partial() -> Result<()> {
        let indexing = AtomicBool::new(false);

        let outcome = check_readiness_with_cancellation(
            None,
            &indexing,
            IndexReadinessPolicy::WaitBriefly,
            None,
        );

        assert!(matches!(outcome, IndexReadinessOutcome::Partial(_)));
        assert!(outcome.is_fallback_safe());
        assert_eq!(outcome.reason(), "no workspace index");
        Ok(())
    }

    #[test]
    fn readiness_contract_waitbriefly_degraded_index_is_partial_without_wait() -> Result<()> {
        let coordinator = Arc::new(IndexCoordinator::new());
        coordinator.transition_to_degraded(DegradationReason::ScanTimeout { elapsed_ms: 123 });
        let indexing = AtomicBool::new(true);

        let outcome = check_readiness_with_budget_and_cancellation(
            Some(&coordinator),
            &indexing,
            IndexReadinessPolicy::WaitBriefly,
            Duration::from_millis(10),
            None,
        );

        assert!(matches!(outcome, IndexReadinessOutcome::Partial(_)));
        assert!(outcome.is_fallback_safe());
        assert!(outcome.reason().contains("scan timeout"));
        Ok(())
    }

    #[test]
    fn readiness_wait_entered_observer_stolen_by_peer_building_wait_is_partial() -> Result<()> {
        // Discriminator for #15016: the wait-entered observer is a single
        // process-global slot. A peer Building wait consumes it, the worker
        // degrades before this coordinator has iterated once, and the first
        // look returns Partial rather than Waited. Isolation (the wait-path
        // lock on every notify-capable test) exists so the contract test
        // below cannot observe this interleaving.
        let _serial = super::readiness_wait_path_test_lock();
        let coordinator = Arc::new(IndexCoordinator::new());
        let indexing = AtomicBool::new(true);
        let (wait_entered_tx, wait_entered_rx) = std::sync::mpsc::channel();
        set_index_ready_wait_entered_observer(wait_entered_tx);
        let worker_coordinator = Arc::clone(&coordinator);

        let worker = std::thread::spawn(move || -> Result<()> {
            wait_entered_rx.recv_timeout(Duration::from_secs(30))?;
            worker_coordinator
                .transition_to_degraded(DegradationReason::ScanTimeout { elapsed_ms: 456 });
            Ok(())
        });

        let peer = Arc::new(IndexCoordinator::new());
        let peer_indexing = AtomicBool::new(true);
        let peer_outcome = check_readiness_with_budget_and_cancellation(
            Some(&peer),
            &peer_indexing,
            IndexReadinessPolicy::WaitBriefly,
            Duration::from_millis(2),
            None,
        );
        assert!(
            matches!(peer_outcome, IndexReadinessOutcome::TimedOut(_)),
            "peer Building wait must enter the wait path and notify: {peer_outcome:?}"
        );

        worker.join().map_err(|_| anyhow::anyhow!("readiness observer thread panicked"))??;

        let outcome = check_readiness_with_budget_and_cancellation(
            Some(&coordinator),
            &indexing,
            IndexReadinessPolicy::WaitBriefly,
            Duration::from_secs(30),
            None,
        );
        assert!(
            matches!(outcome, IndexReadinessOutcome::Partial(_)),
            "stolen observer must resolve as Partial, not Waited: {outcome:?}"
        );
        assert!(outcome.is_fallback_safe());
        assert!(outcome.reason().contains("scan timeout"));
        Ok(())
    }

    #[test]
    fn readiness_contract_waitbriefly_degraded_after_building_records_wait() -> Result<()> {
        // The wait-entered observer is a process-global single slot (#15016).
        // Hold the wait-path lock so a peer Building wait cannot consume this
        // test's sender before the first `index building` iteration. Budgets
        // stay wide as defense in depth; they cannot prevent a stolen notify
        // from resolving as Partial.
        let _serial = super::readiness_wait_path_test_lock();
        let coordinator = Arc::new(IndexCoordinator::new());
        let indexing = AtomicBool::new(true);
        let (wait_entered_tx, wait_entered_rx) = std::sync::mpsc::channel();
        set_index_ready_wait_entered_observer(wait_entered_tx);
        let worker_coordinator = Arc::clone(&coordinator);

        let worker = std::thread::spawn(move || -> Result<()> {
            wait_entered_rx.recv_timeout(Duration::from_secs(30))?;
            worker_coordinator
                .transition_to_degraded(DegradationReason::ScanTimeout { elapsed_ms: 456 });
            Ok(())
        });

        let outcome = check_readiness_with_budget_and_cancellation(
            Some(&coordinator),
            &indexing,
            IndexReadinessPolicy::WaitBriefly,
            Duration::from_secs(30),
            None,
        );

        worker.join().map_err(|_| anyhow::anyhow!("readiness observer thread panicked"))??;
        assert!(matches!(outcome, IndexReadinessOutcome::Waited(_)));
        assert!(outcome.is_fallback_safe());
        assert!(outcome.reason().contains("scan timeout"));
        Ok(())
    }

    #[test]
    fn references_policy_waits_longer_than_wait_briefly() -> Result<()> {
        let brief = index_readiness_wait_budget(IndexReadinessPolicy::WaitBriefly);
        let warm = index_readiness_wait_budget(IndexReadinessPolicy::WaitUntilWarmed);
        if brief != Duration::from_millis(2_000) {
            return Err(anyhow!("WaitBriefly budget drifted: {brief:?}"));
        }
        if warm <= brief {
            return Err(anyhow!(
                "WaitUntilWarmed must outlast the 2s WaitBriefly cap: warm={warm:?} brief={brief:?}"
            ));
        }
        if warm != Duration::from_secs(30) {
            return Err(anyhow!("WaitUntilWarmed safety cap drifted: {warm:?}"));
        }
        if references_index_readiness_policy() != IndexReadinessPolicy::WaitUntilWarmed {
            return Err(anyhow!("references must use WaitUntilWarmed, not WaitBriefly"));
        }
        Ok(())
    }

    #[test]
    fn wait_until_warmed_becomes_ready_after_wait_briefly_budget_would_expire() -> Result<()> {
        let _serial = super::readiness_wait_path_test_lock();
        let coordinator = Arc::new(IndexCoordinator::new());
        let indexing = AtomicBool::new(true);
        let expired = check_readiness_with_budget_and_cancellation(
            Some(&coordinator),
            &indexing,
            IndexReadinessPolicy::WaitBriefly,
            Duration::from_millis(2),
            None,
        );
        if !matches!(expired, IndexReadinessOutcome::TimedOut(_)) {
            return Err(anyhow!(
                "control: WaitBriefly must expire while still building: {expired:?}"
            ));
        }

        let coordinator = Arc::new(IndexCoordinator::new());
        let indexing = Arc::new(AtomicBool::new(true));
        let worker_coordinator = Arc::clone(&coordinator);
        let worker_indexing = Arc::clone(&indexing);
        let worker = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            worker_coordinator.transition_to_ready(1, 1);
            worker_indexing.store(false, Ordering::Release);
        });
        let warm = check_readiness_with_budget_and_cancellation(
            Some(&coordinator),
            indexing.as_ref(),
            IndexReadinessPolicy::WaitUntilWarmed,
            Duration::from_millis(200),
            None,
        );
        worker.join().map_err(|_| anyhow::anyhow!("warm-up transition thread panicked"))?;
        if !matches!(warm, IndexReadinessOutcome::Ready) {
            return Err(anyhow!(
                "WaitUntilWarmed must still be waiting when WaitBriefly would have expired: {warm:?}"
            ));
        }
        Ok(())
    }

    #[test]
    fn wait_until_warmed_does_not_wait_when_scan_is_idle() -> Result<()> {
        let coordinator = Arc::new(IndexCoordinator::new());
        let indexing = AtomicBool::new(false);
        let started = Instant::now();
        let outcome = check_readiness_with_budget_and_cancellation(
            Some(&coordinator),
            &indexing,
            IndexReadinessPolicy::WaitUntilWarmed,
            Duration::from_secs(30),
            None,
        );
        if started.elapsed() >= Duration::from_millis(200) {
            return Err(anyhow!(
                "idle Building coordinator must not consume the warm-up cap: {:?}",
                started.elapsed()
            ));
        }
        if !matches!(outcome, IndexReadinessOutcome::Partial(_)) {
            return Err(anyhow!("idle Building coordinator must be Partial: {outcome:?}"));
        }
        Ok(())
    }

    #[test]
    fn wait_until_warmed_degraded_scan_timeout_is_partial_without_wait() -> Result<()> {
        let coordinator = Arc::new(IndexCoordinator::new());
        coordinator.transition_to_degraded(DegradationReason::ScanTimeout { elapsed_ms: 123 });
        let indexing = AtomicBool::new(true);
        let started = Instant::now();
        let outcome = check_readiness_with_budget_and_cancellation(
            Some(&coordinator),
            &indexing,
            IndexReadinessPolicy::WaitUntilWarmed,
            Duration::from_secs(30),
            None,
        );
        if started.elapsed() >= Duration::from_millis(200) {
            return Err(anyhow!(
                "ScanTimeout must not consume the warm-up cap: {:?}",
                started.elapsed()
            ));
        }
        if !matches!(outcome, IndexReadinessOutcome::Partial(_)) {
            return Err(anyhow!("ScanTimeout must be Partial: {outcome:?}"));
        }
        if !outcome.reason().contains("scan timeout") {
            return Err(anyhow!("ScanTimeout reason missing: {}", outcome.reason()));
        }
        Ok(())
    }

    #[test]
    fn wait_until_warmed_times_out_when_still_building() -> Result<()> {
        let _serial = super::readiness_wait_path_test_lock();
        let coordinator = Arc::new(IndexCoordinator::new());
        let indexing = AtomicBool::new(true);
        let outcome = check_readiness_with_budget_and_cancellation(
            Some(&coordinator),
            &indexing,
            IndexReadinessPolicy::WaitUntilWarmed,
            Duration::from_millis(2),
            None,
        );
        if !matches!(outcome, IndexReadinessOutcome::TimedOut(_)) {
            return Err(anyhow!("still-building warm-up must time out at the cap: {outcome:?}"));
        }
        Ok(())
    }

    #[test]
    fn wait_loop_exits_when_indexing_flag_clears_while_still_building() -> Result<()> {
        let _serial = super::readiness_wait_path_test_lock();
        let coordinator = Arc::new(IndexCoordinator::new());
        let indexing = Arc::new(AtomicBool::new(true));
        let (wait_entered_tx, wait_entered_rx) = std::sync::mpsc::channel();
        set_index_ready_wait_entered_observer(wait_entered_tx);
        let worker_indexing = Arc::clone(&indexing);
        let worker = std::thread::spawn(move || -> Result<()> {
            wait_entered_rx.recv_timeout(Duration::from_secs(30))?;
            worker_indexing.store(false, Ordering::Release);
            Ok(())
        });

        let started = Instant::now();
        let outcome = check_readiness_with_budget_and_cancellation(
            Some(&coordinator),
            indexing.as_ref(),
            IndexReadinessPolicy::WaitUntilWarmed,
            Duration::from_secs(30),
            None,
        );
        worker.join().map_err(|_| anyhow::anyhow!("flag-clear thread panicked"))??;
        if started.elapsed() >= Duration::from_secs(2) {
            return Err(anyhow!(
                "clearing indexing_in_progress must end the wait without the 30s cap: {:?}",
                started.elapsed()
            ));
        }
        match outcome {
            IndexReadinessOutcome::Waited(reason) | IndexReadinessOutcome::Partial(reason)
                if reason.starts_with("index building") => {}
            other => {
                return Err(anyhow!(
                    "flag-clear while Building must serve the still-building index, not hang or Ready: {other:?}"
                ));
            }
        }
        Ok(())
    }
}

use std::collections::HashMap;
/// Accepted-ticket active-document parser-core readiness (#11675, EFS-04
/// tiers 1-2 only).
///
/// One generation-owned state per open document, derived from the exact
/// accepted parser ticket plus the required core document-effect outcomes
/// for profile v1 (parser diagnostics publication + local document symbols,
/// both owned by this crate's accepted-ticket sinks from #12031/#12035).
/// Queue settlement, pending-parse counters, worker completion, and
/// workspace-index completion are operational observations; none of them can
/// construct or mint readiness here. Workspace/semantic/dependency tiers
/// remain with their existing owners (#10791/#8619/#8642, #7309); provider
/// policy stays with #3099.
use std::sync::atomic::AtomicU32;

use parking_lot::Mutex;

use super::workspace_progress;

/// Readiness states. Exact names are claim-local latitude (#11675); what is
/// NOT collapsible is parser acceptance versus per-effect completion versus
/// clean versus recovered/limited versus terminal unavailability.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum ActiveDocumentReadinessState {
    /// Installed for the exact target generation before parse work began.
    PendingParser,
    /// Ticket accepted; required effect outcomes not all attached yet.
    ParserStateAcceptedEffectsPending,
    /// Clean acceptance + every required effect committed for this ticket.
    ParserCoreReady,
    /// Recovered/limited acceptance + every required effect committed. Never
    /// presented as exact clean readiness.
    RecoveredOrLimitedReady,
    /// Current parse failure terminal; supersedes prior readiness honestly.
    UnavailableTerminal,
    /// Guarded no-parse document (template / oversize / binary content).
    Guarded,
}

impl ActiveDocumentReadinessState {
    #[cfg(any(test, feature = "expose_lsp_test_api"))]
    pub(crate) fn as_str(&self) -> &'static str {
        match self {
            Self::PendingParser => "pending_parser",
            Self::ParserStateAcceptedEffectsPending => "accepted_effects_pending",
            Self::ParserCoreReady => "parser_core_ready",
            Self::RecoveredOrLimitedReady => "recovered_or_limited_ready",
            Self::UnavailableTerminal => "unavailable_terminal",
            Self::Guarded => "guarded",
        }
    }

    fn is_ready_projection(&self) -> bool {
        matches!(self, Self::ParserCoreReady | Self::RecoveredOrLimitedReady)
    }
}

/// How the accepted ticket's parser outcome was classified at acceptance.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ParserAcceptanceClass {
    Clean,
    RecoveredOrLimited,
    Failed,
}

/// One open document's current readiness entry. A newer install replaces the
/// whole entry: the predecessor is superseded by construction, never merged.
pub(crate) struct ActiveDocumentReadinessEntry {
    pub(crate) client_uri: String,
    pub(crate) document_instance: Arc<AtomicU32>,
    pub(crate) generation: u32,
    pub(crate) state: ActiveDocumentReadinessState,
    pub(crate) limitation: Option<String>,
    pub(crate) sequence: u64,
    /// Profile v1 required-effect rows. The diagnostics row is
    /// `not_applicable` (pre-satisfied) when the client uses pull
    /// diagnostics; push publication is then not a required core effect.
    pub(crate) diagnostics_effect_satisfied: bool,
    pub(crate) symbols_effect_satisfied: bool,
}

/// Required-effect identity a sink reports when one of its commits lands.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CoreEffectKind {
    ParserDiagnosticsPublication,
    DocumentSymbols,
}

/// Per-server readiness table keyed by normalized URI.
#[derive(Default)]
pub(crate) struct ActiveDocumentParserReadiness {
    entries: Mutex<HashMap<String, ActiveDocumentReadinessEntry>>,
}

impl ActiveDocumentParserReadiness {
    /// Receipt observation for focused tests:
    /// `(state name, generation, monotonic sequence)`.
    #[cfg(any(test, feature = "expose_lsp_test_api"))]
    pub(crate) fn observe(&self, normalized_uri: &str) -> Option<(&'static str, u32, u64)> {
        let entries = self.entries.lock();
        entries.get(normalized_uri).map(|e| (e.state.as_str(), e.generation, e.sequence))
    }
}

impl LspServer {
    /// Install the pending state for the exact target generation before any
    /// parse work for it begins. Supersedes whatever stood for this URI.
    pub(crate) fn install_active_document_pending(
        &self,
        normalized_uri: &str,
        client_uri: &str,
        document_instance: &Arc<AtomicU32>,
        generation: u32,
    ) {
        let mut entries = self.active_document_readiness.entries.lock();
        let previous_sequence = entries.get(normalized_uri).map(|e| e.sequence).unwrap_or(0);
        if let Some(previous) = entries.get(normalized_uri) {
            tracing::debug!(
                uri = %normalized_uri,
                superseded_generation = previous.generation,
                "Superseding active-document readiness before replacement work"
            );
        }
        entries.insert(
            normalized_uri.to_string(),
            ActiveDocumentReadinessEntry {
                client_uri: client_uri.to_string(),
                document_instance: Arc::clone(document_instance),
                generation,
                state: ActiveDocumentReadinessState::PendingParser,
                limitation: None,
                sequence: previous_sequence + 1,
                // Profile v1 applicability is fixed at install time: pull
                // clients own diagnostic currency on demand, so push
                // publication cannot be a required core effect for them.
                diagnostics_effect_satisfied: self
                    .client_supports_pull_diags
                    .load(Ordering::Relaxed),
                symbols_effect_satisfied: false,
            },
        );
    }

    /// Record that the exact ticket's parser result was accepted
    /// (`publish_parsed_if_current` succeeded), classifying the terminal
    /// class. Failed acceptance is a terminal supersession: no effect attach
    /// may move it back toward readiness.
    pub(crate) fn mark_active_document_parser_accepted(
        &self,
        normalized_uri: &str,
        document_instance: &Arc<AtomicU32>,
        generation: u32,
        class: ParserAcceptanceClass,
        limitation: Option<String>,
    ) {
        let mut entries = self.active_document_readiness.entries.lock();
        let Some(entry) = entries.get_mut(normalized_uri) else {
            return;
        };
        if !Self::entry_matches(entry, document_instance, generation) {
            return;
        }
        match class {
            ParserAcceptanceClass::Clean | ParserAcceptanceClass::RecoveredOrLimited => {
                if entry.state == ActiveDocumentReadinessState::PendingParser {
                    entry.state = ActiveDocumentReadinessState::ParserStateAcceptedEffectsPending;
                    entry.limitation = limitation;
                }
            }
            ParserAcceptanceClass::Failed => {
                entry.state = ActiveDocumentReadinessState::UnavailableTerminal;
                entry.limitation = limitation.or_else(|| Some("parse_failed".to_string()));
            }
        }
    }

    /// Mark a guarded no-parse document terminal. Guarded documents never
    /// project parser-core readiness.
    pub(crate) fn mark_active_document_guarded(
        &self,
        normalized_uri: &str,
        document_instance: &Arc<AtomicU32>,
        generation: u32,
        reason: &str,
    ) {
        let mut entries = self.active_document_readiness.entries.lock();
        match entries.get_mut(normalized_uri) {
            Some(entry) if Self::entry_matches(entry, document_instance, generation) => {
                entry.state = ActiveDocumentReadinessState::Guarded;
                entry.limitation = Some(reason.to_string());
            }
            _ => {}
        }
    }

    /// Attach one required-effect commit outcome to the entry whose identity
    /// exactly matches `(instance, generation)`. Anything else -- stale
    /// generation, wrong instance, unknown document, terminal/guarded state --
    /// is rejected without mutating readiness. Minting readiness emits the
    /// `perl-lsp/active-document-ready` notification as a PROJECTION of the
    /// already-current state; it is never the state itself.
    pub(crate) fn attach_active_document_effect(
        &self,
        normalized_uri: &str,
        document_instance: &Arc<AtomicU32>,
        generation: u32,
        effect: CoreEffectKind,
    ) {
        let minted = {
            let mut entries = self.active_document_readiness.entries.lock();
            let Some(entry) = entries.get_mut(normalized_uri) else {
                return;
            };
            if !Self::entry_matches(entry, document_instance, generation) {
                tracing::debug!(
                    uri = %normalized_uri,
                    generation,
                    "Rejected stale active-document effect attachment"
                );
                return;
            }
            if entry.state != ActiveDocumentReadinessState::ParserStateAcceptedEffectsPending {
                return;
            }
            match effect {
                CoreEffectKind::ParserDiagnosticsPublication => {
                    entry.diagnostics_effect_satisfied = true;
                }
                CoreEffectKind::DocumentSymbols => {
                    entry.symbols_effect_satisfied = true;
                }
            }
            if entry.diagnostics_effect_satisfied && entry.symbols_effect_satisfied {
                entry.state = if entry.limitation.is_some() {
                    ActiveDocumentReadinessState::RecoveredOrLimitedReady
                } else {
                    ActiveDocumentReadinessState::ParserCoreReady
                };
                true
            } else {
                false
            }
        };

        if minted {
            let payload_uri = {
                let entries = self.active_document_readiness.entries.lock();
                entries.get(normalized_uri).map(|e| (e.client_uri.clone(), u64::from(e.generation)))
            };
            if let Some((client_uri, generation)) = payload_uri {
                workspace_progress::send_active_document_ready_notification(
                    self.outbound_sink(),
                    &client_uri,
                    generation,
                );
                tracing::debug!(
                    uri = %normalized_uri,
                    generation,
                    "Active-document parser-core readiness minted"
                );
            }
        }
    }

    /// Remove the entry entirely (didClose eviction): a closed document has
    /// no live readiness claim.
    pub(crate) fn remove_active_document_readiness(&self, normalized_uri: &str) {
        self.active_document_readiness.entries.lock().remove(normalized_uri);
    }

    fn entry_matches(
        entry: &ActiveDocumentReadinessEntry,
        document_instance: &Arc<AtomicU32>,
        generation: u32,
    ) -> bool {
        Arc::ptr_eq(&entry.document_instance, document_instance) && entry.generation == generation
    }

    /// Receipt observation for focused tests.
    #[cfg(any(test, feature = "expose_lsp_test_api"))]
    pub(crate) fn test_active_document_readiness(
        &self,
        normalized_uri: &str,
    ) -> Option<(&'static str, u32, u64)> {
        self.active_document_readiness.observe(normalized_uri)
    }

    /// Whether a readiness entry exists and projects usable readiness.
    #[allow(dead_code)]
    pub(crate) fn active_document_is_ready(&self, normalized_uri: &str) -> bool {
        self.active_document_readiness
            .entries
            .lock()
            .get(normalized_uri)
            .is_some_and(|e| e.state.is_ready_projection())
    }
}
