//! Bounded stopped-state snapshot model for lexical collections (#7358, #9395).
//!
//! One reviewed budget policy with cumulative — not per-container — limits, one
//! typed truncation/unavailable vocabulary, and a deterministic pure-model
//! traversal over already-captured value trees. This module introduces the
//! model and its pure falsifiers only; wiring the live inspection boundary is
//! owned by the following PRs of the #7358 sequence.
//!
//! A root collection that was merely clipped at the root is never reported as
//! complete: every node carries its own [`NodeOutcome`], and the snapshot
//! records the first global truncation reason together with the exact work
//! counters that observed it.

use std::collections::HashMap;
use std::time::{Duration, Instant};

/// Cumulative budget for one collection snapshot.
///
/// Every limit applies to the whole snapshot, not independently to each nested
/// container (except `max_items_per_container`, which is inherently local).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SnapshotBudget {
    /// Maximum total nodes visited across the entire snapshot.
    pub max_total_nodes: usize,
    /// Maximum children expanded per container node.
    pub max_items_per_container: usize,
    /// Maximum nesting depth from the snapshot root.
    pub max_depth: usize,
    /// Maximum rendered bytes for a single scalar value.
    pub max_scalar_bytes: usize,
    /// Maximum retained bytes across the entire snapshot, including node
    /// names, kind labels, and rendered scalar text.
    pub max_total_bytes: usize,
    /// Maximum wall-clock allowance for building one snapshot.
    ///
    /// [`capture_snapshot`] derives its deadline from this allowance;
    /// [`capture_snapshot_until`] lets a caller supply the expiry test.
    pub max_duration: Duration,
}

impl SnapshotBudget {
    /// The reviewed default policy (mirrors the 1,024-root-entry clamp with a
    /// global budget on top of it).
    pub const fn defaults() -> Self {
        Self {
            max_total_nodes: 4_096,
            max_items_per_container: 1_024,
            max_depth: 32,
            max_scalar_bytes: 16_384,
            max_total_bytes: 262_144,
            max_duration: Duration::from_millis(250),
        }
    }
}

/// Why a subtree is not fully represented.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TruncationReason {
    /// The global node budget was exhausted.
    NodeBudgetExhausted,
    /// The container held more items than the per-container limit.
    ContainerItemLimit,
    /// The subtree exceeded the depth limit.
    DepthLimit,
    /// A scalar rendered larger than the single-scalar byte limit.
    ScalarByteLimit,
    /// The total rendered-byte budget was exhausted.
    TotalByteLimit,
    /// The snapshot's operation deadline expired before this subtree was
    /// visited.
    DeadlineExceeded,
    /// The capture boundary reported more entries than it delivered, so the
    /// delivered children are a prefix of the container, not its contents.
    SourceClipped,
}

/// Why a value could not be inspected without executing debuggee behavior.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnavailableReason {
    /// The array/hash is tied: enumerating it may run `FETCHSIZE`/`FETCH`/
    /// `FIRSTKEY`/`NEXTKEY`.
    Tied,
    /// The value is magical: reading it may run Perl-level callbacks.
    Magical,
    /// Stringifying the value would invoke overloaded methods.
    OverloadedStringify,
    /// Safe inspection could not be proven for another reason.
    InspectionFailed,
}

/// Per-node result inside an accepted snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeOutcome {
    /// The node and all of its children were captured within budget.
    Complete,
    /// The container was enumerated, but a descendant could not be inspected.
    /// Carries the first such reason in source order when no budget truncated the subtree.
    Partial(UnavailableReason),
    /// The node exists but its representation was cut for this reason.
    Truncated(TruncationReason),
    /// Honest inspection was not possible; the value is rendered as
    /// unavailable rather than being fabricated.
    Unavailable(UnavailableReason),
    /// The node's referent was already captured earlier in this snapshot (an
    /// alias or a cycle back-edge). It is not traversed again; the earlier
    /// node with the same [`SnapshotNode::identity`] carries its contents, and
    /// ancestors of the repeat inherit that node's completeness.
    Repeated,
}

/// Whether a source value would execute debuggee code when inspected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SourceFlags {
    /// The value is tied (inspection may run FETCH-style methods).
    pub tied: bool,
    /// The value is magical (reading it may run callbacks).
    pub magical: bool,
    /// Stringification would invoke overloaded methods.
    pub overloaded_stringify: bool,
}

impl SourceFlags {
    /// Plain, side-effect-free value.
    pub const PLAIN: Self = Self { tied: false, magical: false, overloaded_stringify: false };

    /// Classify without fabricating: does this flag set forbid enumeration?
    pub const fn forbids_enumeration(self) -> bool {
        self.tied || self.magical
    }

    /// Classify without fabricating: does this flag set forbid rendering text?
    pub const fn forbids_rendering(self) -> bool {
        self.overloaded_stringify
    }
}

/// A node of the accepted snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotNode {
    /// Variable name or container key as written.
    pub name: String,
    /// Honest kind label (for example `array`, `hash`, `scalar`, or an
    /// unavailable marker such as `tied`).
    pub kind_label: String,
    /// Rendered scalar text, when the outcome admits rendering.
    pub rendered: Option<String>,
    /// Captured children, when the outcome admits enumeration.
    pub children: Vec<SnapshotNode>,
    /// Referent identity reported by the capture boundary, when known.
    pub identity: Option<u64>,
    /// Exact element count reported by the capture boundary, when known.
    ///
    /// Never derived from `children.len()`: an unknown count stays `None`
    /// rather than becoming zero or the clipped length.
    pub known_len: Option<usize>,
    /// This node's own outcome.
    pub outcome: NodeOutcome,
}

/// One accepted snapshot with exact work accounting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CollectionSnapshot {
    /// The snapshot root.
    pub root: SnapshotNode,
    /// Total nodes visited while building the snapshot.
    pub total_nodes_visited: usize,
    /// Total retained bytes accepted into the snapshot, including node names,
    /// kind labels, and rendered scalar text.
    pub total_retained_bytes: usize,
    /// The first global truncation observed, if any.
    pub truncation: Option<TruncationReason>,
}

/// A static view of a captured source value handed to the model.
#[derive(Debug, Clone, Copy)]
pub struct SourceValue<'a> {
    /// Variable name or container key.
    pub name: &'a str,
    /// Honest kind label from the capture boundary.
    pub kind_label: &'a str,
    /// Pre-captured scalar text, when this is a scalar.
    pub scalar_text: Option<&'a str>,
    /// Side-effect classification of the source value.
    pub flags: SourceFlags,
    /// Captured child values, when this is a container.
    pub children: Option<&'a [SourceValue<'a>]>,
    /// Referent identity (for example the referent address), when the capture
    /// boundary observed it. Equal identities denote one referent. Once a
    /// container with this identity has been traversed, a later occurrence is
    /// an alias or a cycle and is not traversed again. Scalars are rendered at
    /// every occurrence (each charged to the budget); only containers claim
    /// their identity.
    pub identity: Option<u64>,
    /// The container's exact element count, when the capture boundary knows it
    /// independently of how many children it delivered.
    pub known_len: Option<usize>,
}

impl<'a> SourceValue<'a> {
    /// Build a plain scalar source value.
    pub fn scalar(name: &'a str, text: &'a str) -> Self {
        Self {
            name,
            kind_label: "scalar",
            scalar_text: Some(text),
            flags: SourceFlags::PLAIN,
            children: None,
            identity: None,
            known_len: None,
        }
    }

    /// Build a container source value.
    pub fn container(name: &'a str, kind_label: &'a str, children: &'a [SourceValue<'a>]) -> Self {
        Self {
            name,
            kind_label,
            scalar_text: None,
            flags: SourceFlags::PLAIN,
            children: Some(children),
            identity: None,
            known_len: None,
        }
    }
}

struct BudgetCursor<'e> {
    budget: SnapshotBudget,
    expired: &'e mut dyn FnMut() -> bool,
    /// Referents whose contents this snapshot traversed, mapped to their
    /// final outcome (`None` while the traversal is still in progress, i.e.
    /// the referent is an ancestor of the current node).
    seen: HashMap<u64, Option<NodeOutcome>>,
    deadline_hit: bool,
    visited: usize,
    rendered_bytes: usize,
    truncation: Option<TruncationReason>,
}

impl BudgetCursor<'_> {
    fn record_truncation(&mut self, reason: TruncationReason) {
        self.truncation = self.truncation.or(Some(reason));
    }
}

/// Capture one bounded, deterministic snapshot of a captured value tree.
///
/// Traversal order is source order; budget decisions are cumulative. The
/// deadline is `budget.max_duration` from the call, so only a capture that
/// outlives that allowance can differ between identical inputs.
pub fn capture_snapshot(root: SourceValue<'_>, budget: SnapshotBudget) -> CollectionSnapshot {
    let deadline = Instant::now().checked_add(budget.max_duration);
    capture_snapshot_until(root, budget, || deadline.is_some_and(|d| Instant::now() >= d))
}

/// Capture one bounded snapshot, consulting `expired` before every node.
///
/// Once `expired` returns `true` no further node is visited, and every
/// unvisited subtree is reported as [`TruncationReason::DeadlineExceeded`].
/// With a deterministic `expired`, identical inputs produce identical
/// snapshots.
pub fn capture_snapshot_until(
    root: SourceValue<'_>,
    budget: SnapshotBudget,
    mut expired: impl FnMut() -> bool,
) -> CollectionSnapshot {
    let mut cursor = BudgetCursor {
        budget,
        expired: &mut expired,
        seen: HashMap::new(),
        deadline_hit: false,
        visited: 0,
        rendered_bytes: 0,
        truncation: None,
    };
    let root_node = build_node(root, 0, &mut cursor);
    CollectionSnapshot {
        total_nodes_visited: cursor.visited,
        total_retained_bytes: cursor.rendered_bytes,
        truncation: cursor.truncation,
        root: root_node,
    }
}

/// A node that retains no unaccounted metadata.
fn unretained(outcome: NodeOutcome) -> SnapshotNode {
    SnapshotNode {
        name: String::new(),
        kind_label: String::new(),
        rendered: None,
        children: Vec::new(),
        identity: None,
        known_len: None,
        outcome,
    }
}

/// A node that retains its charged name/kind metadata and nothing else.
fn labelled(value: SourceValue<'_>, outcome: NodeOutcome) -> SnapshotNode {
    SnapshotNode {
        name: value.name.to_string(),
        kind_label: value.kind_label.to_string(),
        rendered: None,
        children: Vec::new(),
        identity: value.identity,
        known_len: value.known_len,
        outcome,
    }
}

/// Is there budget left to visit another node? Records the reason when not.
fn exhausted(cursor: &mut BudgetCursor<'_>) -> Option<TruncationReason> {
    let reason = if cursor.visited >= cursor.budget.max_total_nodes {
        TruncationReason::NodeBudgetExhausted
    } else if cursor.deadline_hit || (cursor.expired)() {
        // An expired deadline stays expired, even for a non-monotone predicate.
        cursor.deadline_hit = true;
        TruncationReason::DeadlineExceeded
    } else {
        return None;
    };
    cursor.record_truncation(reason);
    Some(reason)
}

fn build_node(value: SourceValue<'_>, depth: usize, cursor: &mut BudgetCursor<'_>) -> SnapshotNode {
    if let Some(reason) = exhausted(cursor) {
        // No budget remains, so do not retain metadata that has not been
        // charged to the byte budget.
        return unretained(NodeOutcome::Truncated(reason));
    }
    cursor.visited = cursor.visited.saturating_add(1);

    if !charge_bytes(cursor, value.name.len().saturating_add(value.kind_label.len())) {
        return unretained(NodeOutcome::Truncated(TruncationReason::TotalByteLimit));
    }

    // A referent whose contents this snapshot already traversed is an alias or
    // a cycle back-edge: keep the identity, never traverse it again. Only an
    // actual traversal claims the identity (below), so a referent first met at
    // the depth limit or as tied is still traversed where it is next reachable.
    if value.identity.is_some_and(|id| cursor.seen.contains_key(&id)) {
        return labelled(value, NodeOutcome::Repeated);
    }

    if value.flags.forbids_enumeration() {
        let reason =
            if value.flags.tied { UnavailableReason::Tied } else { UnavailableReason::Magical };
        return labelled(value, NodeOutcome::Unavailable(reason));
    }

    let Some(source_children) = value.children else {
        return render_scalar(value, cursor);
    };

    // A boundary that delivered more children than it says exist is
    // contradictory evidence: refuse it rather than pick one of the two.
    if value.known_len.is_some_and(|len| len < source_children.len()) {
        return labelled(value, NodeOutcome::Unavailable(UnavailableReason::InspectionFailed));
    }
    let source_clipped = value.known_len.is_some_and(|len| len > source_children.len());

    // Container expansion under the depth and per-container limits.
    if depth >= cursor.budget.max_depth && (!source_children.is_empty() || source_clipped) {
        cursor.record_truncation(TruncationReason::DepthLimit);
        return labelled(value, NodeOutcome::Truncated(TruncationReason::DepthLimit));
    }
    if let Some(id) = value.identity {
        cursor.seen.insert(id, None);
    }
    let admitted = source_children.len().min(cursor.budget.max_items_per_container);
    if admitted < source_children.len() {
        cursor.record_truncation(TruncationReason::ContainerItemLimit);
    } else if source_clipped {
        cursor.record_truncation(TruncationReason::SourceClipped);
    }

    // Never reserve more slots than the remaining cumulative node budget can
    // retain: a wide root under a small `max_total_nodes` must not trigger an
    // excessive allocation for children that will never be visited.
    let capacity = admitted.min(cursor.budget.max_total_nodes.saturating_sub(cursor.visited));
    let mut snapshot_children = Vec::with_capacity(capacity);
    let mut truncation = if admitted < source_children.len() {
        Some(TruncationReason::ContainerItemLimit)
    } else if source_clipped {
        Some(TruncationReason::SourceClipped)
    } else {
        None
    };
    let mut first_unavailable = None;
    for child in &source_children[..admitted] {
        if let Some(reason) = exhausted(cursor) {
            truncation.get_or_insert(reason);
            break;
        }
        let node = build_node(*child, depth + 1, cursor);
        // A repeat stands for its first occurrence: inherit that occurrence's
        // completeness, so an alias of a truncated or partly unavailable
        // referent cannot make this container look complete. A repeat of a
        // referent still in progress is a cycle back to an ancestor, whose own
        // outcome already covers it. Completeness therefore excludes back-edges:
        // a node inside a cycle reports its own subtree up to the back-edge,
        // and only the cycle's entry ancestor accounts for the whole cycle.
        let effective = match node.outcome {
            NodeOutcome::Repeated => node
                .identity
                .and_then(|id| cursor.seen.get(&id).copied().flatten())
                .unwrap_or(NodeOutcome::Complete),
            outcome => outcome,
        };
        match effective {
            NodeOutcome::Truncated(reason) => {
                truncation.get_or_insert(reason);
            }
            NodeOutcome::Unavailable(reason) | NodeOutcome::Partial(reason) => {
                first_unavailable.get_or_insert(reason);
            }
            NodeOutcome::Complete | NodeOutcome::Repeated => {}
        }
        snapshot_children.push(node);
    }

    let outcome = truncation
        .map(NodeOutcome::Truncated)
        .or_else(|| first_unavailable.map(NodeOutcome::Partial))
        .unwrap_or(NodeOutcome::Complete);
    if let Some(id) = value.identity {
        cursor.seen.insert(id, Some(outcome));
    }
    SnapshotNode {
        name: value.name.to_string(),
        kind_label: value.kind_label.to_string(),
        rendered: None,
        children: snapshot_children,
        identity: value.identity,
        known_len: value.known_len,
        outcome,
    }
}

fn render_scalar(value: SourceValue<'_>, cursor: &mut BudgetCursor<'_>) -> SnapshotNode {
    if value.flags.forbids_rendering() {
        return labelled(value, NodeOutcome::Unavailable(UnavailableReason::OverloadedStringify));
    }

    let Some(text) = value.scalar_text else {
        return labelled(value, NodeOutcome::Unavailable(UnavailableReason::InspectionFailed));
    };
    if text.len() > cursor.budget.max_scalar_bytes {
        cursor.record_truncation(TruncationReason::ScalarByteLimit);
        return labelled(value, NodeOutcome::Truncated(TruncationReason::ScalarByteLimit));
    }

    if !charge_bytes(cursor, text.len()) {
        return labelled(value, NodeOutcome::Truncated(TruncationReason::TotalByteLimit));
    }

    SnapshotNode { rendered: Some(text.to_string()), ..labelled(value, NodeOutcome::Complete) }
}

fn charge_bytes(cursor: &mut BudgetCursor<'_>, bytes: usize) -> bool {
    let projected = cursor.rendered_bytes.saturating_add(bytes);
    if projected > cursor.budget.max_total_bytes {
        cursor.record_truncation(TruncationReason::TotalByteLimit);
        false
    } else {
        cursor.rendered_bytes = projected;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::{
        NodeOutcome, SnapshotBudget, SourceFlags, SourceValue, TruncationReason, UnavailableReason,
        capture_snapshot, capture_snapshot_until,
    };
    use std::time::Duration;

    fn scalar<'a>(name: &'a str, text: &'a str) -> SourceValue<'a> {
        SourceValue::scalar(name, text)
    }

    #[test]
    fn plain_scalars_capture_complete_within_budget() {
        let kids = [scalar("a", "1"), scalar("b", "2")];
        let root = SourceValue::container("@values", "array", &kids);
        let snapshot = capture_snapshot(root, SnapshotBudget::defaults());

        assert_eq!(snapshot.root.outcome, NodeOutcome::Complete);
        assert_eq!(snapshot.root.children.len(), 2);
        assert_eq!(snapshot.root.children[0].rendered.as_deref(), Some("1"));
        assert_eq!(snapshot.truncation, None);
        assert_eq!(snapshot.total_nodes_visited, 3);
        assert_eq!(snapshot.total_retained_bytes, 28);
    }

    #[test]
    fn unavailable_descendant_prevents_complete_ancestors() {
        let hidden = SourceValue { scalar_text: None, ..scalar("hidden", "") };
        let leaves = [hidden, scalar("visible", "ok")];
        let middle = [SourceValue::container("inner", "array", &leaves)];
        let root = SourceValue::container("root", "array", &middle);
        let snapshot = capture_snapshot(root, SnapshotBudget::defaults());

        assert_eq!(
            snapshot.root.outcome,
            NodeOutcome::Partial(UnavailableReason::InspectionFailed)
        );
        let inner = &snapshot.root.children[0];
        assert_eq!(inner.outcome, NodeOutcome::Partial(UnavailableReason::InspectionFailed));
        assert_eq!(
            inner.children[0].outcome,
            NodeOutcome::Unavailable(UnavailableReason::InspectionFailed)
        );
        assert_eq!(inner.children[1].rendered.as_deref(), Some("ok"));
        assert_eq!(snapshot.truncation, None);
    }

    #[test]
    fn budget_truncation_preserves_unavailable_child_reason() {
        let unavailable = SourceValue { scalar_text: None, ..scalar("hidden", "") };
        let kids = [unavailable, scalar("later", "123")];
        let budget = SnapshotBudget { max_scalar_bytes: 2, ..SnapshotBudget::defaults() };
        let snapshot = capture_snapshot(SourceValue::container("root", "array", &kids), budget);
        let reason = TruncationReason::ScalarByteLimit;
        assert_eq!(snapshot.truncation, Some(reason));
        assert_eq!(snapshot.root.outcome, NodeOutcome::Truncated(reason));
        assert_eq!(
            snapshot.root.children[0].outcome,
            NodeOutcome::Unavailable(UnavailableReason::InspectionFailed)
        );
    }

    #[test]
    fn depth_limit_truncates_nested_containers() {
        let leaf = [scalar("x", "1")];
        let mid = [SourceValue::container("%h", "hash", &leaf)];
        let root = [SourceValue::container("@a", "array", &mid)];
        let budget = SnapshotBudget { max_depth: 1, ..SnapshotBudget::defaults() };
        let snapshot = capture_snapshot(root[0], budget);

        assert_eq!(snapshot.truncation, Some(TruncationReason::DepthLimit));
        assert_eq!(snapshot.root.outcome, NodeOutcome::Truncated(TruncationReason::DepthLimit));
        let child = &snapshot.root.children[0];
        assert_eq!(child.outcome, NodeOutcome::Truncated(TruncationReason::DepthLimit));
        assert!(child.children.is_empty());
    }

    #[test]
    fn per_container_item_limit_truncates_wide_containers() {
        let kids: Vec<SourceValue<'_>> = (0..8).map(|_| scalar("s", "v")).collect();
        let root = SourceValue::container("@wide", "array", &kids);
        let budget = SnapshotBudget { max_items_per_container: 3, ..SnapshotBudget::defaults() };
        let snapshot = capture_snapshot(root, budget);

        assert_eq!(snapshot.truncation, Some(TruncationReason::ContainerItemLimit));
        assert_eq!(snapshot.root.children.len(), 3);
        assert_eq!(
            snapshot.root.outcome,
            NodeOutcome::Truncated(TruncationReason::ContainerItemLimit)
        );
    }

    #[test]
    fn node_budget_is_cumulative_across_the_whole_snapshot() {
        // Budget of 2 total nodes: root + first child. Remaining siblings must
        // be omitted once the cumulative counter is exhausted.
        let kids: Vec<SourceValue<'_>> = (0..64).map(|_| scalar("s", "v")).collect();
        let root = SourceValue::container("@v", "array", &kids);
        let budget = SnapshotBudget { max_total_nodes: 2, ..SnapshotBudget::defaults() };
        let snapshot = capture_snapshot(root, budget);

        assert_eq!(snapshot.truncation, Some(TruncationReason::NodeBudgetExhausted));
        assert_eq!(snapshot.root.children[0].outcome, NodeOutcome::Complete);
        assert_eq!(snapshot.root.children.len(), 1);
        assert_eq!(
            snapshot.root.outcome,
            NodeOutcome::Truncated(TruncationReason::NodeBudgetExhausted)
        );
        assert!(snapshot.total_nodes_visited <= budget.max_total_nodes);
    }

    #[test]
    fn exhausted_node_budget_does_not_retain_unaccounted_metadata() {
        let root = scalar("secret-name", "secret-value");
        let budget = SnapshotBudget { max_total_nodes: 0, ..SnapshotBudget::defaults() };
        let snapshot = capture_snapshot(root, budget);

        assert_eq!(snapshot.truncation, Some(TruncationReason::NodeBudgetExhausted));
        assert_eq!(snapshot.root.name, "");
        assert_eq!(snapshot.root.kind_label, "");
        assert_eq!(snapshot.total_retained_bytes, 0);
    }

    #[test]
    fn node_budget_caps_the_requested_children_capacity() {
        // Budget of 1 total node: the root alone exhausts it. The children
        // vector must not reserve capacity for children the budget can never
        // retain, even when the per-container limit admits a wide root.
        let kids: Vec<SourceValue<'_>> = (0..64).map(|_| scalar("s", "v")).collect();
        let root = SourceValue::container("@v", "array", &kids);
        let budget = SnapshotBudget { max_total_nodes: 1, ..SnapshotBudget::defaults() };
        let snapshot = capture_snapshot(root, budget);

        assert_eq!(snapshot.truncation, Some(TruncationReason::NodeBudgetExhausted));
        assert!(snapshot.root.children.is_empty());
        assert_eq!(snapshot.root.children.capacity(), 0);
    }

    #[test]
    fn total_byte_budget_refuses_the_scalar_that_overflows_it() {
        let kids = [scalar("a", "12345"), scalar("b", "67890")];
        let root = SourceValue::container("@v", "array", &kids);
        let budget = SnapshotBudget { max_total_bytes: 20, ..SnapshotBudget::defaults() };
        let snapshot = capture_snapshot(root, budget);

        assert_eq!(snapshot.truncation, Some(TruncationReason::TotalByteLimit));
        assert_eq!(snapshot.root.children[0].outcome, NodeOutcome::Complete);
        assert_eq!(
            snapshot.root.children[1].outcome,
            NodeOutcome::Truncated(TruncationReason::TotalByteLimit)
        );
        assert_eq!(snapshot.root.children[1].rendered, None);
        assert_eq!(snapshot.root.outcome, NodeOutcome::Truncated(TruncationReason::TotalByteLimit));
    }

    #[test]
    fn oversized_scalars_are_refused_not_clipped_silently() {
        let root = scalar("big", "0123456789");
        let budget = SnapshotBudget { max_scalar_bytes: 4, ..SnapshotBudget::defaults() };
        let snapshot = capture_snapshot(root, budget);

        assert_eq!(
            snapshot.root.outcome,
            NodeOutcome::Truncated(TruncationReason::ScalarByteLimit)
        );
        assert_eq!(snapshot.root.rendered, None);
    }

    #[test]
    fn tied_values_are_unavailable_not_fabricated() {
        let mut tied = SourceValue::scalar("@tied", "");
        tied.flags = SourceFlags { tied: true, ..SourceFlags::PLAIN };
        let snapshot = capture_snapshot(tied, SnapshotBudget::defaults());

        assert_eq!(snapshot.root.outcome, NodeOutcome::Unavailable(UnavailableReason::Tied));
        assert_eq!(snapshot.root.rendered, None);
        assert_eq!(snapshot.truncation, None, "unavailable is honest, not a truncation");
    }

    #[test]
    fn magical_containers_refuse_enumeration() {
        let plain_kids = [scalar("a", "1")];
        let mut magical = SourceValue::container("%env_like", "hash", &plain_kids);
        magical.flags = SourceFlags { magical: true, ..SourceFlags::PLAIN };
        let snapshot = capture_snapshot(magical, SnapshotBudget::defaults());

        assert_eq!(snapshot.root.outcome, NodeOutcome::Unavailable(UnavailableReason::Magical));
        assert!(snapshot.root.children.is_empty());
    }

    #[test]
    fn overloaded_stringification_refuses_rendering() {
        let mut value = SourceValue::scalar("obj", "Object");
        value.flags = SourceFlags { overloaded_stringify: true, ..SourceFlags::PLAIN };
        let snapshot = capture_snapshot(value, SnapshotBudget::defaults());

        assert_eq!(
            snapshot.root.outcome,
            NodeOutcome::Unavailable(UnavailableReason::OverloadedStringify)
        );
    }

    #[test]
    fn empty_containers_remain_containers() {
        let empty: [SourceValue<'_>; 0] = [];
        let root = SourceValue::container("@empty", "array", &empty);
        let snapshot = capture_snapshot(root, SnapshotBudget::defaults());

        assert_eq!(snapshot.root.outcome, NodeOutcome::Complete);
        assert_eq!(snapshot.root.kind_label, "array");
        assert_eq!(snapshot.root.rendered, None);
        assert!(snapshot.root.children.is_empty());
    }

    #[test]
    fn empty_overloaded_containers_do_not_stringify() {
        let empty: [SourceValue<'_>; 0] = [];
        let mut root = SourceValue::container("@empty", "array", &empty);
        root.flags = SourceFlags { overloaded_stringify: true, ..SourceFlags::PLAIN };
        let snapshot = capture_snapshot(root, SnapshotBudget::defaults());

        assert_eq!(snapshot.root.outcome, NodeOutcome::Complete);
        assert_eq!(snapshot.root.rendered, None);
    }

    #[test]
    fn empty_containers_at_depth_limit_remain_complete() {
        let empty: [SourceValue<'_>; 0] = [];
        let root = SourceValue::container("@empty", "array", &empty);
        let budget = SnapshotBudget { max_depth: 0, ..SnapshotBudget::defaults() };
        let snapshot = capture_snapshot(root, budget);

        assert_eq!(snapshot.root.outcome, NodeOutcome::Complete);
        assert_eq!(snapshot.truncation, None);
    }

    #[test]
    fn rejected_metadata_is_not_retained_or_counted() {
        let root = SourceValue::scalar("very-long-name", "value");
        let budget = SnapshotBudget { max_total_bytes: 1, ..SnapshotBudget::defaults() };
        let snapshot = capture_snapshot(root, budget);

        assert_eq!(snapshot.root.name, "");
        assert_eq!(snapshot.root.kind_label, "");
        assert_eq!(snapshot.root.rendered, None);
        assert_eq!(snapshot.total_retained_bytes, 0);
        assert_eq!(snapshot.truncation, Some(TruncationReason::TotalByteLimit));
    }

    #[test]
    fn identical_inputs_produce_identical_snapshots() {
        let kids = [scalar("a", "1"), scalar("b", "2")];
        let root = SourceValue::container("@v", "array", &kids);
        let budget = SnapshotBudget::defaults();
        assert_eq!(capture_snapshot(root, budget), capture_snapshot(root, budget));
    }

    #[test]
    fn a_clipped_root_is_never_reported_complete() {
        // Root clipping (fewer top-level entries than exist) is recorded as a
        // truncation on the snapshot, not as a complete capture.
        let kids = [scalar("a", "1")];
        let root = SourceValue::container("@v", "array", &kids);
        let budget = SnapshotBudget { max_items_per_container: 0, ..SnapshotBudget::defaults() };
        let snapshot = capture_snapshot(root, budget);

        assert_eq!(snapshot.truncation, Some(TruncationReason::ContainerItemLimit));
        assert_eq!(
            snapshot.root.outcome,
            NodeOutcome::Truncated(TruncationReason::ContainerItemLimit)
        );
        assert!(snapshot.root.children.is_empty());
    }

    #[test]
    fn missing_scalar_evidence_is_unavailable_not_complete_empty() {
        let value = SourceValue {
            name: "missing",
            kind_label: "scalar",
            scalar_text: None,
            children: None,
            flags: SourceFlags::PLAIN,
            identity: None,
            known_len: None,
        };
        let snapshot = capture_snapshot(value, SnapshotBudget::defaults());

        assert_eq!(
            snapshot.root.outcome,
            NodeOutcome::Unavailable(UnavailableReason::InspectionFailed)
        );
        assert_eq!(snapshot.root.rendered, None);
    }

    #[test]
    fn broad_roots_of_broad_children_stay_inside_one_cumulative_envelope() {
        // 1,024 retained roots each holding 1,024 leaves: per-container limits
        // admit every level, so only the cumulative budgets can bound it.
        let leaves: Vec<SourceValue<'_>> = (0..1_024).map(|_| scalar("k", "value")).collect();
        let roots: Vec<SourceValue<'_>> =
            (0..1_024).map(|_| SourceValue::container("[i]", "array", &leaves)).collect();
        let budget = SnapshotBudget::defaults();
        let snapshot = capture_snapshot(SourceValue::container("@big", "array", &roots), budget);

        assert!(snapshot.total_nodes_visited <= budget.max_total_nodes);
        assert!(snapshot.total_retained_bytes <= budget.max_total_bytes);
        assert_eq!(snapshot.truncation, Some(TruncationReason::NodeBudgetExhausted));
        assert_eq!(
            snapshot.root.outcome,
            NodeOutcome::Truncated(TruncationReason::NodeBudgetExhausted)
        );
    }

    #[test]
    fn huge_scalar_is_refused_without_retaining_its_text() {
        let huge = "x".repeat(10 * 1024 * 1024);
        let budget = SnapshotBudget::defaults();
        let snapshot = capture_snapshot(scalar("$huge", &huge), budget);

        assert_eq!(
            snapshot.root.outcome,
            NodeOutcome::Truncated(TruncationReason::ScalarByteLimit)
        );
        assert_eq!(snapshot.root.rendered, None);
        assert!(snapshot.total_retained_bytes <= budget.max_total_bytes);
    }

    #[test]
    fn expired_deadline_stops_traversal_and_says_so() {
        let kids: Vec<SourceValue<'_>> = (0..16).map(|_| scalar("s", "v")).collect();
        let root = SourceValue::container("@v", "array", &kids);
        let mut checks = 0;
        // The deadline is consulted before each node is built and before each
        // child is admitted: root, then (admit, build) per child. Expire on
        // admitting the third child.
        let snapshot = capture_snapshot_until(root, SnapshotBudget::defaults(), || {
            checks += 1;
            checks > 5
        });

        assert_eq!(snapshot.truncation, Some(TruncationReason::DeadlineExceeded));
        assert_eq!(snapshot.total_nodes_visited, 3);
        assert_eq!(snapshot.root.children.len(), 2);
        assert_eq!(
            snapshot.root.outcome,
            NodeOutcome::Truncated(TruncationReason::DeadlineExceeded)
        );
    }

    #[test]
    fn an_expired_deadline_is_not_forgotten_by_a_later_check() {
        let kids: Vec<SourceValue<'_>> = (0..8).map(|_| scalar("s", "v")).collect();
        let root = SourceValue::container("@v", "array", &kids);
        let mut checks = 0;
        // Expired exactly once: traversal must still stop for good.
        let snapshot = capture_snapshot_until(root, SnapshotBudget::defaults(), || {
            checks += 1;
            checks == 2
        });

        assert_eq!(snapshot.total_nodes_visited, 1);
        assert!(snapshot.root.children.is_empty());
        assert_eq!(snapshot.truncation, Some(TruncationReason::DeadlineExceeded));
    }

    #[test]
    fn zero_duration_allowance_is_load_bearing() {
        let root = scalar("$x", "1");
        let budget = SnapshotBudget { max_duration: Duration::ZERO, ..SnapshotBudget::defaults() };
        let snapshot = capture_snapshot(root, budget);

        assert_eq!(snapshot.truncation, Some(TruncationReason::DeadlineExceeded));
        assert_eq!(snapshot.total_nodes_visited, 0);
        assert_eq!(snapshot.root.name, "", "an unvisited node retains no metadata");
    }

    #[test]
    fn cycles_terminate_and_keep_the_referent_identity() {
        // `my @cyc; push @cyc, \@cyc;` — the boundary reports the back-edge as a
        // child carrying the same identity as the root.
        let back_edge =
            [SourceValue { identity: Some(7), ..SourceValue::container("[0]", "array", &[]) }];
        let root = SourceValue {
            identity: Some(7),
            ..SourceValue::container("@cyc", "array", &back_edge)
        };
        let snapshot = capture_snapshot(root, SnapshotBudget::defaults());

        assert_eq!(snapshot.root.outcome, NodeOutcome::Complete);
        let edge = &snapshot.root.children[0];
        assert_eq!(edge.outcome, NodeOutcome::Repeated);
        assert_eq!(edge.identity, Some(7));
        assert!(edge.children.is_empty());
        assert_eq!(snapshot.total_nodes_visited, 2);
    }

    #[test]
    fn aliased_referents_are_traversed_once() {
        let shared_kids: Vec<SourceValue<'_>> = (0..100).map(|_| scalar("s", "v")).collect();
        let shared =
            SourceValue { identity: Some(42), ..SourceValue::container("r", "hash", &shared_kids) };
        let aliases = [shared, shared, shared];
        let snapshot = capture_snapshot(
            SourceValue::container("@a", "array", &aliases),
            SnapshotBudget::defaults(),
        );

        assert_eq!(snapshot.root.outcome, NodeOutcome::Complete);
        assert_eq!(snapshot.root.children[0].children.len(), 100);
        assert_eq!(snapshot.root.children[1].outcome, NodeOutcome::Repeated);
        assert_eq!(snapshot.root.children[2].outcome, NodeOutcome::Repeated);
        assert_eq!(snapshot.total_nodes_visited, 1 + 1 + 100 + 2);
    }

    #[test]
    fn a_source_clipped_container_is_truncated_with_its_known_count() {
        // The boundary delivered 2 of 5,000 entries.
        let kids = [scalar("[0]", "1"), scalar("[1]", "2")];
        let root =
            SourceValue { known_len: Some(5_000), ..SourceValue::container("@v", "array", &kids) };
        let snapshot = capture_snapshot(root, SnapshotBudget::defaults());

        assert_eq!(snapshot.truncation, Some(TruncationReason::SourceClipped));
        assert_eq!(snapshot.root.outcome, NodeOutcome::Truncated(TruncationReason::SourceClipped));
        assert_eq!(snapshot.root.known_len, Some(5_000));
        assert_eq!(snapshot.root.children.len(), 2);
    }

    #[test]
    fn unknown_counts_are_not_derived_from_children() {
        let kids = [scalar("[0]", "1")];
        let snapshot = capture_snapshot(
            SourceValue::container("@v", "array", &kids),
            SnapshotBudget { max_items_per_container: 0, ..SnapshotBudget::defaults() },
        );
        assert_eq!(snapshot.root.known_len, None);

        let exact =
            SourceValue { known_len: Some(1), ..SourceValue::container("@v", "array", &kids) };
        let snapshot = capture_snapshot(exact, SnapshotBudget::defaults());
        assert_eq!(snapshot.root.outcome, NodeOutcome::Complete);
        assert_eq!(snapshot.root.known_len, Some(1));
    }

    #[test]
    fn a_count_smaller_than_the_delivered_children_is_refused() {
        let kids = [scalar("[0]", "1"), scalar("[1]", "2")];
        let root =
            SourceValue { known_len: Some(1), ..SourceValue::container("@v", "array", &kids) };
        let snapshot = capture_snapshot(root, SnapshotBudget::defaults());

        assert_eq!(
            snapshot.root.outcome,
            NodeOutcome::Unavailable(UnavailableReason::InspectionFailed)
        );
        assert!(snapshot.root.children.is_empty());
    }

    #[test]
    fn a_source_clipped_empty_prefix_at_the_depth_limit_is_not_complete() {
        let empty: [SourceValue<'_>; 0] = [];
        let root =
            SourceValue { known_len: Some(3), ..SourceValue::container("@v", "array", &empty) };
        let budget = SnapshotBudget { max_depth: 0, ..SnapshotBudget::defaults() };
        let snapshot = capture_snapshot(root, budget);

        assert_eq!(snapshot.root.outcome, NodeOutcome::Truncated(TruncationReason::DepthLimit));
    }

    #[test]
    fn a_referent_first_met_at_the_depth_limit_is_traversed_where_reachable() {
        let leaf = [scalar("x", "1")];
        let shared =
            SourceValue { identity: Some(9), ..SourceValue::container("s", "array", &leaf) };
        let deep = [shared];
        let a = [SourceValue::container("a", "array", &deep)];
        let shallow = [shared];
        let kids = [
            SourceValue::container("A", "array", &a),
            SourceValue::container("B", "array", &shallow),
        ];
        // `shared` sits at depth 3 under A (cut by the depth limit) and at
        // depth 2 under B, where it can be traversed.
        let budget = SnapshotBudget { max_depth: 3, ..SnapshotBudget::defaults() };
        let snapshot = capture_snapshot(SourceValue::container("@r", "array", &kids), budget);

        let under_a = &snapshot.root.children[0].children[0].children[0];
        assert_eq!(under_a.outcome, NodeOutcome::Truncated(TruncationReason::DepthLimit));
        let under_b = &snapshot.root.children[1].children[0];
        assert_eq!(
            under_b.outcome,
            NodeOutcome::Complete,
            "a cut referent is not 'already captured'"
        );
        assert_eq!(under_b.children.len(), 1);
        assert_eq!(snapshot.root.children[1].outcome, NodeOutcome::Complete);
    }

    #[test]
    fn an_alias_of_an_incomplete_referent_is_not_complete() {
        let leaves = [SourceValue {
            flags: SourceFlags { tied: true, ..SourceFlags::PLAIN },
            ..scalar("t", "")
        }];
        let shared =
            SourceValue { identity: Some(5), ..SourceValue::container("s", "hash", &leaves) };
        let first = [shared];
        let second = [shared];
        let kids = [
            SourceValue::container("A", "array", &first),
            SourceValue::container("B", "array", &second),
        ];
        let snapshot = capture_snapshot(
            SourceValue::container("@r", "array", &kids),
            SnapshotBudget::defaults(),
        );

        let b = &snapshot.root.children[1];
        assert_eq!(b.children[0].outcome, NodeOutcome::Repeated);
        assert_eq!(b.outcome, NodeOutcome::Partial(UnavailableReason::Tied));

        let wide: Vec<SourceValue<'_>> = (0..8).map(|_| scalar("s", "v")).collect();
        let clipped =
            SourceValue { identity: Some(6), ..SourceValue::container("c", "array", &wide) };
        let first = [clipped];
        let second = [clipped];
        let kids = [
            SourceValue::container("A", "array", &first),
            SourceValue::container("B", "array", &second),
        ];
        let budget = SnapshotBudget { max_items_per_container: 4, ..SnapshotBudget::defaults() };
        let snapshot = capture_snapshot(SourceValue::container("@r", "array", &kids), budget);
        assert_eq!(
            snapshot.root.children[1].outcome,
            NodeOutcome::Truncated(TruncationReason::ContainerItemLimit),
            "an alias of a clipped referent stays truncated"
        );
    }
}
