//! Inventory every live `textDocument/completion` candidate producer and hold
//! the finalizer route closed (#10949, controller #8969, identity controller
//! #8963).
//!
//! This is a control-plane task. It changes no candidate inclusion, ordering,
//! insertion, provider behavior, protocol response, or finalizer
//! implementation. It answers one question mechanically and fails closed
//! rather than guessing: *which* code can put a candidate in front of a user,
//! what identity and evidence does it carry, which entry paths reach it, and
//! who owns moving it off compatibility.
//!
//! Without that denominator, #10229 (one live application engine) can look
//! complete while a legacy source still appends outside the shared route, and
//! a focused producer migration can fabricate identity from a label with the
//! suite green.
//!
//! # Why two discovery planes
//!
//! One plane cannot establish the denominator on its own, so discovery
//! reconciles two independent populations over the same scanned source:
//!
//! * **Append channel** — every function that takes `&mut Vec<CompletionItem>`.
//!   In this codebase that reference *is* the candidate-append channel: a
//!   producer contributes by pushing into a caller-owned vector. This plane is
//!   authoritative for "what can append?".
//! * **Construction** — every file that builds a `CompletionItem` value. A file
//!   that constructs candidates but exposes no append-channel function is
//!   invisible to the first plane, so it must be dispositioned explicitly
//!   rather than silently omitted.
//!
//! A file may only stay out of the producer population when a
//! `[[construction_only]]` row says why. That is the seam through which a new
//! hidden producer would otherwise enter.
//!
//! # Discovery ceiling
//!
//! Stated so a reader does not over-trust the check: discovery is syntactic.
//! The three planes bound one another — channel at function granularity,
//! construction at file granularity, delegation at module granularity — but a
//! producer evading all three would not appear.
//! Reachability for core-provider rows is declared, not proven — only rows
//! called directly from a runtime entry point are mechanically reconciled
//! against the call site. Every row records which of those two it is, so no
//! reader mistakes a declared reach for a proven one.
//!
//! Constructing a candidate after the finalizer is treated as an append,
//! which is the backstop against rebuilding the page through an iterator
//! chain: every such rewrite has to build a candidate before it can add one.
//! Moving *already-built* candidates back in — from a vector captured before
//! finalization — is not covered, because that needs value tracking to
//! survive a round trip through an iterator chain. Those candidates were
//! themselves constructed somewhere this scan can see, which is what bounds
//! the gap.
//!
//! Two rules are deliberately over-inclusive, and both err toward a false
//! alarm rather than a miss. A local whose initializer merely *mentions* the
//! page is treated as holding it, so mutating a vector derived from
//! `completions` — a list of serialized values, say — after finalization would
//! be reported. And a named carrier is matched on its last path segment, so an
//! unrelated same-named type in another module would make its returning
//! functions look like producers. Both would need type resolution to decide
//! precisely; neither can hide a producer.
//!
//! The post-finalizer control walks an entry body in source order with one
//! monotonic "have I passed the finalizer" flag rather than a control-flow
//! graph. That conflates mutually exclusive branches: a body that finalizes
//! and returns inside one branch, then contributes candidates on the
//! fallthrough before finalizing again, would be reported even though no
//! runtime path appends after its own finalization. The error is a false
//! alarm, never a miss — the flag can only be set too early, so an append it
//! reports may be legitimate but an append it misses is impossible on that
//! axis. Neither shipped entry point has that shape today. Trading a false
//! alarm an author can restructure around for a control-flow analysis this
//! task would have to keep correct is the deliberate choice; the alternative
//! risks a checker complex enough to be wrong quietly.
//!
//! That same control reads the entry body only. Closures, `async` blocks and
//! nested `fn`s are skipped, because descending into one made an *uncalled*
//! closure arm the finalizer at its definition and refuse correct source. The
//! cost is a genuine miss rather than a false alarm: a deferred body that is
//! invoked does mutate the finalized page, and this control will not see it.
//! So what the check establishes is that no append follows finalization **in
//! the straight-line entry body** — not over every reachable append. Neither
//! shipped entry point has that shape, and the non-vacuity assertion still
//! requires each to call the finalizer directly, but that bounds today's tree
//! rather than the control. An invocation-sensitive model is #15470.

use crate::utils::project_root;
use color_eyre::eyre::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::process::Command;
use syn::visit::Visit;

/// Hand-authored disposition ledger. Humans own this file.
pub const LEDGER_PATH: &str = "policy/completion-candidate-producers.toml";
/// Generated human-readable projection of the reconciled inventory.
pub const PROJECTION_PATH: &str = "docs/architecture/completion-candidate-producers.md";

const SCHEMA: &str = "completion_candidate_producers.v1";

/// Source under the standard-completion surface. Everything reachable from
/// `textDocument/completion` that can produce or finalize a candidate lives
/// here; the inventory's denominator is derived from exactly these files.
const SCAN_ROOTS: &[&str] = &[
    "crates/perl-lsp-rs-core/src/providers/completion/",
    "crates/perl-lsp-rs-core/src/providers/completion_item/",
    "crates/perl-lsp-rs-core/src/providers/dancer2/completion.rs",
    // Reached through the inventoried `completion/completion/file_path.rs`
    // facade, which delegates candidate production to them outright. A facade
    // in the denominator does not put its delegates there.
    "crates/perl-lsp-rs-core/src/providers/file_completion/",
    "crates/perl-lsp-rs-core/src/providers/htmx/",
    "crates/perl-lsp-rs/src/runtime/language/completion.rs",
];

/// Files inside [`SCAN_ROOTS`] that are test surfaces rather than product
/// source. They are excluded by name because their whole contents are proof,
/// not a candidate route.
const TEST_SURFACE_FILES: &[&str] = &[
    "crates/perl-lsp-rs-core/src/providers/completion/completion/tests.rs",
    "crates/perl-lsp-rs-core/src/providers/completion/completion/keyword_role_tests.rs",
    "crates/perl-lsp-rs-core/src/providers/completion/completion/same_file_role_completion_tests.rs",
];

/// The runtime file holding the LSP entry points. Reachability is reconciled
/// against direct calls made inside these functions.
const ENTRY_FILE: &str = "crates/perl-lsp-rs/src/runtime/language/completion.rs";

/// Every shipped `textDocument/completion` entry point. A producer reached by
/// fewer than all of them has a route divergence and must name its owner.
const ENTRY_POINTS: &[&str] = &["handle_completion", "handle_completion_cancellable"];

/// The runtime seam that merges, ranks, and caps. Nothing may append after it.
const FINALIZER_CALL: &str = "sort_and_cap_completions";

/// The binding the entry points append candidates into. Post-finalizer append
/// detection is scoped to this name so an unrelated `Vec::push` in the
/// serialization tail is not mistaken for a candidate append.
const CANDIDATE_BINDING: &str = "completions";

/// Controller issues. A controller coordinates a programme; it cannot be the
/// implementation owner of a row, because "owned by the controller" is how a
/// migration silently acquires no owner at all.
const CONTROLLER_ISSUES: &[&str] = &["#8969", "#8963", "#9621"];

/// Sentinel recorded for `use providers::*`, which makes sibling modules
/// reachable by bare name. It matches no scan root and no delegation row, so
/// its presence refuses the ledger by construction.
const GLOB_PROVIDER_IMPORT: &str = "*";

/// Candidate classes that are genuinely server-authored catalogues, and so may
/// carry a reviewed stable identity instead of a semantic entity.
const CATALOGUE_CLASSES: &[CandidateClass] = &[
    CandidateClass::Builtin,
    CandidateClass::Keyword,
    CandidateClass::Snippet,
    CandidateClass::RegexContext,
    CandidateClass::TestFramework,
    CandidateClass::XsApi,
];

// ---------------------------------------------------------------------------
// Ledger model
// ---------------------------------------------------------------------------

/// The authored side of the inventory.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Ledger {
    pub schema_version: String,
    /// Issue that owns this inventory.
    pub controlling_issue: String,
    /// Issue that owns the one live application/finalizer route.
    pub route_owner: String,
    /// Issue that owns pure merge/rank/cap semantics.
    pub finalizer_owner: String,
    /// Issue that owns source completeness and terminal protocol outcome.
    pub outcome_owner: String,
    /// Digest of the scanned source at the time the dispositions were audited.
    /// A source change invalidates the audit.
    pub source_digest: String,
    pub producers: Vec<ProducerRow>,
    #[serde(default)]
    pub construction_only: Vec<ConstructionOnlyRow>,
    #[serde(default)]
    pub delegations: Vec<DelegationRow>,
}

/// One function that can put a candidate into the shared pool.
#[derive(Debug, Deserialize, Serialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct ProducerRow {
    /// Stable `module::function` (or `module::Type::function`) identity.
    pub id: String,
    /// Workspace package declaring the function.
    pub package: String,
    pub candidate_class: CandidateClass,
    pub tier: Tier,
    pub identity: IdentityDisposition,
    pub insertion_plan: InsertionDisposition,
    pub evidence: EvidenceDisposition,
    pub rank: RankDisposition,
    pub source_completeness: CompletenessDisposition,
    pub finalizer_route: FinalizerRoute,
    /// How `reached_by` was established. `direct_call` is reconciled against
    /// the entry-point call sites; `provider_seam` is declared.
    pub reach_evidence: ReachEvidence,
    /// Entry points that reach this producer.
    pub reached_by: Vec<String>,
    /// Issue owning the migration off compatibility, or the retirement.
    pub migration_owner: String,
    /// Required when `rank` is `compatibility_permanent_reviewed`.
    #[serde(default)]
    pub reviewed_reason: Option<String>,
    /// Required when `reached_by` is not every entry point.
    #[serde(default)]
    pub route_divergence_owner: Option<String>,
    /// Required alongside `route_divergence_owner`.
    #[serde(default)]
    pub route_divergence_note: Option<String>,
    /// Required when `reach_evidence` is `unreachable`, and forbidden
    /// otherwise. Says why a producer with no shipped caller still exists.
    #[serde(default)]
    pub unreachable_reason: Option<String>,
    /// What a reader must not infer from this row.
    pub limitations: String,
    pub note: String,
}

/// A `providers::` module the scanned surface reaches into but does not scan.
///
/// Candidate production delegated out of the scanned tree is how a live
/// producer stays invisible while its facade sits in the denominator: the
/// inventoried function returns candidates it did not build. Every such module
/// is either brought into the scan roots or dispositioned here.
#[derive(Debug, Deserialize, Serialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct DelegationRow {
    /// Module name under `providers::`.
    pub module: String,
    /// Why reaching into it does not put a producer outside the denominator.
    pub reason: String,
}

/// A file that constructs candidates but exposes no append-channel function.
#[derive(Debug, Deserialize, Serialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct ConstructionOnlyRow {
    pub path: String,
    /// Why constructing here is not a producer seam of its own.
    pub reason: String,
    /// Producer row that owns the candidates this file builds.
    pub consumed_by: String,
}

/// Candidate classes the standard completion surface offers.
#[derive(Debug, Deserialize, Serialize, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum CandidateClass {
    /// Local lexical and package symbols.
    LocalSymbol,
    /// Compiler-visible import, default, and tag projections.
    ImportProjection,
    /// Workspace symbol index results and fallback.
    WorkspaceSymbol,
    /// Receiver and method candidates.
    Method,
    /// Module and include-root candidates.
    Module,
    /// Declared dependency enrichment.
    DeclaredDependency,
    /// Server-authored builtin catalogue.
    Builtin,
    /// Server-authored keyword catalogue.
    Keyword,
    /// Server-authored snippet catalogue.
    Snippet,
    /// Hash keys, constants, and properties.
    KeyOrConstant,
    /// Filesystem path candidates.
    FilePath,
    /// Regex-context candidates.
    RegexContext,
    /// Test-framework candidates.
    TestFramework,
    /// XS binding candidates.
    XsApi,
    /// Framework or generated members, such as the Dancer2 DSL.
    FrameworkGenerated,
    /// Degraded route used when no AST is available.
    LexicalFallback,
    /// Routing seam that contributes no candidates of its own.
    Router,
    /// Shared merge, rank, and cap.
    Finalizer,
}

impl CandidateClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LocalSymbol => "local_symbol",
            Self::ImportProjection => "import_projection",
            Self::WorkspaceSymbol => "workspace_symbol",
            Self::Method => "method",
            Self::Module => "module",
            Self::DeclaredDependency => "declared_dependency",
            Self::Builtin => "builtin",
            Self::Keyword => "keyword",
            Self::Snippet => "snippet",
            Self::KeyOrConstant => "key_or_constant",
            Self::FilePath => "file_path",
            Self::RegexContext => "regex_context",
            Self::TestFramework => "test_framework",
            Self::XsApi => "xs_api",
            Self::FrameworkGenerated => "framework_generated",
            Self::LexicalFallback => "lexical_fallback",
            Self::Router => "router",
            Self::Finalizer => "finalizer",
        }
    }
}

/// Where a row sits between the LSP entry point and the shared pool.
#[derive(Debug, Deserialize, Serialize, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum Tier {
    /// Runtime enrichment called directly by an entry point.
    RuntimeEnrichment,
    /// Provider-side producer reached through the provider call.
    CoreProvider,
    /// Shared finalization or presentation seam.
    SharedFinalizer,
}

impl Tier {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RuntimeEnrichment => "runtime_enrichment",
            Self::CoreProvider => "core_provider",
            Self::SharedFinalizer => "shared_finalizer",
        }
    }
}

/// Identity a candidate from this producer carries into merge.
#[derive(Debug, Deserialize, Serialize, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum IdentityDisposition {
    /// Canonical semantic entity plus projection.
    SemanticEntityProjection,
    /// Source-backed anchor where the canonical entity is not available yet.
    SourceAnchoredProjection,
    /// Reviewed stable identity for server-authored catalogue items.
    StableMetadataCandidate,
    /// Label-only compatibility, pending migration.
    LegacyLabelCompatibility,
    /// Contributes no candidate identity of its own.
    NotApplicable,
    /// A candidate reaching merge with no identity at all. Never admissible.
    UnidentifiedForbidden,
}

impl IdentityDisposition {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SemanticEntityProjection => "semantic_entity_projection",
            Self::SourceAnchoredProjection => "source_anchored_projection",
            Self::StableMetadataCandidate => "stable_metadata_candidate",
            Self::LegacyLabelCompatibility => "legacy_label_compatibility",
            Self::NotApplicable => "not_applicable",
            Self::UnidentifiedForbidden => "unidentified_forbidden",
        }
    }

    fn forbidden(self) -> bool {
        matches!(self, Self::UnidentifiedForbidden)
    }
}

/// Who owns the edit a candidate applies.
#[derive(Debug, Deserialize, Serialize, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum InsertionDisposition {
    /// Routing or finalization seam that plans no insertion.
    NotApplicable,
    /// Plain label insertion with no additional edit.
    None,
    /// The canonical insertion planner owns the edit.
    CanonicalPlanner,
    /// The source owns a reviewed local plan.
    SourceOwnedSafePlan,
    /// Legacy compatibility plan, pending migration.
    LegacyCompatibility,
    /// An edit with no owner. Never admissible.
    ConflictingOrUnowned,
}

impl InsertionDisposition {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotApplicable => "not_applicable",
            Self::None => "none",
            Self::CanonicalPlanner => "canonical_planner",
            Self::SourceOwnedSafePlan => "source_owned_safe_plan",
            Self::LegacyCompatibility => "legacy_compatibility",
            Self::ConflictingOrUnowned => "conflicting_or_unowned",
        }
    }

    fn forbidden(self) -> bool {
        matches!(self, Self::ConflictingOrUnowned)
    }
}

/// Evidence and currentness behind the candidate.
#[derive(Debug, Deserialize, Serialize, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceDisposition {
    /// Routing or finalization seam that carries its callees' evidence and
    /// establishes none of its own.
    NotApplicable,
    /// Accepted semantic snapshot for the request.
    AcceptedSemanticSnapshot,
    /// Bound to the current document generation.
    CurrentDocumentGeneration,
    /// Generated from a source anchor.
    SourceAnchoredGenerated,
    /// Static server-authored metadata with no document binding.
    StaticServerMetadata,
    /// Bounded fallback evidence with known limits.
    BoundedFallback,
    /// Evidence not established. Never admissible.
    UnknownForbidden,
}

impl EvidenceDisposition {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotApplicable => "not_applicable",
            Self::AcceptedSemanticSnapshot => "accepted_semantic_snapshot",
            Self::CurrentDocumentGeneration => "current_document_generation",
            Self::SourceAnchoredGenerated => "source_anchored_generated",
            Self::StaticServerMetadata => "static_server_metadata",
            Self::BoundedFallback => "bounded_fallback",
            Self::UnknownForbidden => "unknown_forbidden",
        }
    }

    fn forbidden(self) -> bool {
        matches!(self, Self::UnknownForbidden)
    }
}

/// Whether the producer supplies typed rank dimensions.
#[derive(Debug, Deserialize, Serialize, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum RankDisposition {
    /// Supplies typed dimensions the finalizer consumes.
    Typed,
    /// Relies on the compatibility projection and has a named exit.
    CompatibilityWithExit,
    /// Reviewed permanent compatibility with a recorded reason.
    CompatibilityPermanentReviewed,
    /// Contributes no rank input.
    NotApplicable,
    /// Rank behavior not established. Never admissible.
    UnclassifiedForbidden,
}

impl RankDisposition {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Typed => "typed",
            Self::CompatibilityWithExit => "compatibility_with_exit",
            Self::CompatibilityPermanentReviewed => "compatibility_permanent_reviewed",
            Self::NotApplicable => "not_applicable",
            Self::UnclassifiedForbidden => "unclassified_forbidden",
        }
    }

    fn forbidden(self) -> bool {
        matches!(self, Self::UnclassifiedForbidden)
    }
}

/// What the producer can say about its own completeness.
///
/// `legacy_unreported` is the honest current state for every unmigrated row:
/// the source returns candidates and says nothing about whether it finished.
/// #10230 may not report `Complete` while any reached row is
/// `legacy_unreported`, which is precisely why the state is named rather than
/// folded into `complete_or_empty`.
///
/// # Why there is no `Forbidden*` variant
///
/// Unlike the sibling enums (`IdentityDisposition`, `InsertionDisposition`,
/// `EvidenceDisposition`, `RankDisposition`, `FinalizerRoute`) each of which
/// carries a `Forbidden*` variant that `validate_dispositions` refuses, every
/// variant here is a legitimate producer state — including `legacy_unreported`,
/// which is the documented default for unmigrated rows. Inventing a `Forbidden*`
/// variant to mirror the sibling shape would either forbid a state the ledger
/// currently uses as its honest default or rename a real disposition, neither
/// of which is the change `#16085` asked for. `#10230` owns the planned
/// consumer-side gate, but source-completeness data does not reach request
/// outcomes yet. Until propagation changes, no request can earn `Complete`.
///
/// This decision is pinned by `deliberately_accepts_every_completeness_variant`.
/// The test derives its inventory from the enum itself, so adding a variant
/// automatically adds it to the acceptance walk instead of relying on a second
/// hand-maintained list.
#[derive(Debug, Deserialize, Serialize, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[cfg_attr(test, derive(strum::EnumIter))]
#[serde(rename_all = "snake_case")]
pub enum CompletenessDisposition {
    /// Reports an exact complete result, empty included.
    CompleteOrEmpty,
    /// Reports a partial result with stated limitations.
    QualifiedPartial,
    /// Can report that its inputs were not ready.
    NotReady,
    /// Can report cancellation or deadline exhaustion.
    CancelledOrDeadline,
    /// Refuses a dynamic or unsupported shape rather than guessing.
    DynamicOrUnsupported,
    /// Reports nothing about completeness. Blocks a `Complete` outcome.
    LegacyUnreported,
}

impl CompletenessDisposition {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::CompleteOrEmpty => "complete_or_empty",
            Self::QualifiedPartial => "qualified_partial",
            Self::NotReady => "not_ready",
            Self::CancelledOrDeadline => "cancelled_or_deadline",
            Self::DynamicOrUnsupported => "dynamic_or_unsupported",
            Self::LegacyUnreported => "legacy_unreported",
        }
    }
}

/// How the producer's candidates reach finalization.
#[derive(Debug, Deserialize, Serialize, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum FinalizerRoute {
    /// Contributes typed candidates to the shared pool.
    SharedCandidatePool,
    /// Enters the shared finalizer through the legacy adapter.
    CompatibilityAdapterBeforeSharedFinalizer,
    /// Is the shared finalizer.
    IsSharedFinalizer,
    /// Reaches the client without passing the shared finalizer. Never
    /// admissible.
    OutsideFinalizerForbidden,
}

impl FinalizerRoute {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SharedCandidatePool => "shared_candidate_pool",
            Self::CompatibilityAdapterBeforeSharedFinalizer => {
                "compatibility_adapter_before_shared_finalizer"
            }
            Self::IsSharedFinalizer => "is_shared_finalizer",
            Self::OutsideFinalizerForbidden => "outside_finalizer_forbidden",
        }
    }

    fn forbidden(self) -> bool {
        matches!(self, Self::OutsideFinalizerForbidden)
    }
}

/// Whether `reached_by` is proven or declared.
#[derive(Debug, Deserialize, Serialize, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum ReachEvidence {
    /// The entry point names this function directly; reconciled against source.
    DirectCall,
    /// Reached through the provider call; declared, not proven here.
    ProviderSeam,
    /// No shipped entry point reaches it. Recorded rather than dropped: a
    /// producer that exists but serves no request is the obvious wrong place
    /// for a future fix to land, and #10229 needs to know it is there.
    Unreachable,
}

impl ReachEvidence {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::DirectCall => "direct_call",
            Self::ProviderSeam => "provider_seam",
            Self::Unreachable => "unreachable",
        }
    }
}

// ---------------------------------------------------------------------------
// Discovery model
// ---------------------------------------------------------------------------

/// One function discovered to carry the candidate channel.
#[derive(Debug, Clone, Serialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct DiscoveredProducer {
    pub id: String,
    pub package: String,
    pub file: String,
    pub function: String,
    /// How the function carries candidates.
    pub channel: Channel,
    /// Declarations sharing this id. Greater than one means mutually exclusive
    /// `cfg` arms of one logical producer, which is a single row.
    pub declarations: usize,
}

/// How a producer moves candidates.
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum Channel {
    /// Appends into a caller-owned vector.
    Append,
    /// Returns candidates by value.
    Returned,
    /// Both, on different parameters.
    AppendAndReturned,
}

impl Channel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Append => "append",
            Self::Returned => "returned",
            Self::AppendAndReturned => "append_and_returned",
        }
    }

    fn merge(self, other: Self) -> Self {
        if self == other { self } else { Self::AppendAndReturned }
    }
}

/// The mechanical population derived from the working tree.
#[derive(Debug, Default, Serialize)]
#[cfg_attr(test, derive(Clone, PartialEq, Eq))]
pub struct Discovered {
    pub producers: Vec<DiscoveredProducer>,
    /// Files that construct `CompletionItem` values.
    pub construction_files: BTreeSet<String>,
    /// Files carrying at least one discovered producer.
    pub producer_files: BTreeSet<String>,
    /// `providers::` modules the scanned files reference, to the files doing so.
    pub provider_references: BTreeMap<String, BTreeSet<String>>,
    /// Entry point to the functions it calls directly.
    pub entry_direct_calls: BTreeMap<String, BTreeSet<String>>,
    /// Entry points that append to the candidate binding after the finalizer.
    pub post_finalizer_appends: Vec<String>,
    pub source_files: Vec<String>,
    pub source_digest: String,
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

/// `cargo xtask completion-candidates <verb>`.
#[derive(clap::Subcommand, Debug)]
pub enum CompletionCandidatesSubcommand {
    /// Reconcile the ledger against current source and require the projection
    /// to be current. Never writes.
    Check,
    /// List producers grouped by candidate class, with identity and owner.
    List,
    /// Emit the cheap-agent packet for one producer id.
    Explain {
        /// Producer id, as printed by `list`.
        producer_id: String,
    },
    /// Regenerate the checked-in projection from the ledger and source.
    Graph {
        /// Print to stdout instead of writing the projection.
        #[arg(long)]
        stdout: bool,
    },
}

/// Run one verb.
pub fn run(command: CompletionCandidatesSubcommand) -> Result<()> {
    let root = project_root()?;
    let ledger = load(&root)?;
    let discovered = discover(&root)?;

    match command {
        CompletionCandidatesSubcommand::Check => {
            validate(&ledger, &discovered)?;
            let markdown = render_markdown(&ledger, &discovered);
            let path = root.join(PROJECTION_PATH);
            let existing = fs::read_to_string(&path)
                .wrap_err_with(|| format!("failed to read {PROJECTION_PATH}"))?;
            if normalize_newlines(&existing) != markdown {
                bail!("{PROJECTION_PATH} is stale; run `cargo xtask completion-candidates graph`");
            }
            println!(
                "completion candidate inventory is valid and current: {} producers across {} \
                 classes, {} construction-only files, {} post-finalizer appends",
                ledger.producers.len(),
                class_counts(&ledger).len(),
                ledger.construction_only.len(),
                discovered.post_finalizer_appends.len()
            );
            Ok(())
        }
        CompletionCandidatesSubcommand::List => {
            validate(&ledger, &discovered)?;
            print!("{}", render_list(&ledger));
            Ok(())
        }
        CompletionCandidatesSubcommand::Explain { producer_id } => {
            validate(&ledger, &discovered)?;
            let row =
                ledger.producers.iter().find(|row| row.id == producer_id).ok_or_else(|| {
                    color_eyre::eyre::eyre!(
                        "no producer `{producer_id}` in {LEDGER_PATH}; run `cargo xtask \
                         completion-candidates list`"
                    )
                })?;
            print!("{}", render_explain(&ledger, &discovered, row));
            Ok(())
        }
        CompletionCandidatesSubcommand::Graph { stdout } => {
            validate(&ledger, &discovered)?;
            let markdown = render_markdown(&ledger, &discovered);
            if stdout {
                print!("{markdown}");
                return Ok(());
            }
            let path = root.join(PROJECTION_PATH);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)
                    .wrap_err_with(|| format!("failed to create {}", parent.display()))?;
            }
            fs::write(&path, &markdown)
                .wrap_err_with(|| format!("failed to write {PROJECTION_PATH}"))?;
            println!("wrote {PROJECTION_PATH} from {} producers", ledger.producers.len());
            Ok(())
        }
    }
}

/// Read the authored ledger from the repository root.
fn load(root: &Path) -> Result<Ledger> {
    let path = root.join(LEDGER_PATH);
    let text =
        fs::read_to_string(&path).wrap_err_with(|| format!("failed to read {LEDGER_PATH}"))?;
    parse(&text)
}

/// Parse the authored ledger. Unknown fields are rejected so a typo cannot
/// silently drop a disposition.
pub fn parse(text: &str) -> Result<Ledger> {
    toml::from_str(text).wrap_err_with(|| format!("failed to parse {LEDGER_PATH}"))
}

/// Compare generated against checked-in content by logical line, so a CRLF
/// checkout does not report drift the author cannot repair.
fn normalize_newlines(text: &str) -> String {
    text.replace("\r\n", "\n")
}

// ---------------------------------------------------------------------------
// Discovery
// ---------------------------------------------------------------------------

/// Source bytes and parsed ASTs for every file under `SCAN_ROOTS`, loaded
/// once per `discover` invocation.
///
/// Four sibling functions previously read and parsed each file independently,
/// paying ~4 reads and ~3 `syn::parse_file` calls per file. With ~42 tracked
/// `.rs` files in `SCAN_ROOTS` that amounted to ~168 disk reads and ~126 AST
/// parses per `run()`. The shared cache collapses that to one read and one
/// parse per file; iteration order through `files` is preserved so the digest
/// stays stable.
struct LoadedSources {
    /// Path → parsed `syn::File`, keyed by the same path used in `files`.
    asts: BTreeMap<String, syn::File>,
}

/// Read each scanned file from disk and parse it once. The result is shared
/// across every visitor so the working tree is read and parsed once per
/// `discover` invocation, not four times.
fn load_sources(root: &Path, files: &[String]) -> Result<LoadedSources> {
    let mut asts = BTreeMap::new();
    for file in files {
        let source = fs::read_to_string(root.join(file))
            .wrap_err_with(|| format!("failed to read {file}"))?;
        let parsed = syn::parse_file(&source)
            .wrap_err_with(|| format!("failed to parse {file} with syn"))?;
        asts.insert(file.clone(), parsed);
    }
    Ok(LoadedSources { asts })
}

/// Build the mechanical population from the working tree.
pub fn discover(root: &Path) -> Result<Discovered> {
    let files = scanned_files(root)?;
    let loaded = load_sources(root, &files)?;

    // Carriers first: the producer scan needs to know which named types hold a
    // candidate vector before it can judge a return type.
    let carriers = discover_candidate_carriers(&files, &loaded.asts)?;

    let mut producers = Vec::new();
    let mut construction_files = BTreeSet::new();
    let mut producer_files = BTreeSet::new();

    for file in &files {
        let parsed = &loaded.asts[file];

        let mut visitor = SeamVisitor::new(file, &carriers);
        visitor.visit_file(parsed);

        if visitor.constructions > 0 {
            construction_files.insert(file.clone());
        }
        if !visitor.producers.is_empty() {
            producer_files.insert(file.clone());
        }
        producers.extend(visitor.producers);
    }
    let producers = merge_declarations(producers)?;

    let producer_names: BTreeSet<String> =
        producers.iter().map(|producer| producer.function.clone()).collect();
    let (entry_direct_calls, post_finalizer_appends) =
        discover_entry_routes(root, &producer_names)?;
    let source_digest = digest_files(&files, &loaded.asts)?;
    let provider_references = discover_provider_references(&files, &loaded.asts)?;

    Ok(Discovered {
        producers,
        construction_files,
        producer_files,
        provider_references,
        entry_direct_calls,
        post_finalizer_appends,
        source_files: files,
        source_digest,
    })
}

/// Collapse the mutually exclusive `cfg` arms of one logical producer into a
/// single row.
///
/// A function declared twice under `#[cfg(target_arch = "wasm32")]` and its
/// negation is one producer with two bodies, not two producers: it has one
/// disposition and one owner. Two declarations of the same id in *different*
/// files are not that, and are refused, because the id would no longer say
/// which source a row was audited against.
fn merge_declarations(producers: Vec<DiscoveredProducer>) -> Result<Vec<DiscoveredProducer>> {
    let mut merged: BTreeMap<String, DiscoveredProducer> = BTreeMap::new();
    for producer in producers {
        match merged.get_mut(&producer.id) {
            None => {
                merged.insert(producer.id.clone(), producer);
            }
            Some(existing) => {
                if existing.file != producer.file {
                    bail!(
                        "`{}` is declared in both {} and {}; a producer id must name one source, \
                         otherwise a row cannot say which declaration it was audited against",
                        producer.id,
                        existing.file,
                        producer.file
                    );
                }
                existing.declarations += 1;
                existing.channel = existing.channel.merge(producer.channel);
            }
        }
    }
    Ok(merged.into_values().collect())
}

/// `providers::<module>` names the scanned files reach into, mapped to the
/// files that reach.
///
/// Textual rather than resolved: the question is only which sibling provider
/// modules this surface depends on at all, and a `use` or a fully qualified
/// call are equally good evidence of that. `asts` is the cache populated by
/// [`load_sources`] — each entry's AST is the parsed result from the same
/// single read-and-parse step every other visitor consumes.
fn discover_provider_references(
    files: &[String],
    asts: &BTreeMap<String, syn::File>,
) -> Result<BTreeMap<String, BTreeSet<String>>> {
    let mut references: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for file in files {
        let parsed = asts
            .get(file)
            .ok_or_else(|| color_eyre::eyre::eyre!("missing AST cache entry for {file}"))?;
        let mut modules = BTreeSet::new();
        // The file's own scope first: a `use` may sit below the code that uses
        // it, so the frame is complete before any path is read.
        let file_scope = scope_aliases(parsed.items.iter().filter_map(|item| match item {
            syn::Item::Use(item) => Some(item),
            _ => None,
        }));
        let mut visitor = ProviderReferenceVisitor {
            modules: &mut modules,
            scopes: vec![file_scope],
            module: module_path_for(file),
        };
        visitor.visit_file(parsed);
        for module in modules {
            references.entry(module).or_default().insert(file.clone());
        }
    }
    Ok(references)
}

/// Collects `providers::<module>` names from use trees and from paths.
///
/// Syn-based rather than textual because a grouped import —
/// `use crate::providers::{file_completion, htmx};` — has no
/// `providers::<ident>` substring to match, and a delegation that escapes the
/// plane is exactly what the plane exists to prevent.
struct ProviderReferenceVisitor<'a> {
    modules: &'a mut BTreeSet<String>,
    /// Local names bound to the `providers` namespace itself.
    ///
    /// `use crate::providers as p;` renames the namespace rather than a module,
    /// so nothing under it is spelled `providers::` again and both the use-tree
    /// walk and the path scan would see an ordinary local name. Every unscanned
    /// producer reached through the alias would then pass with no delegation
    /// row. The alias is collected in a first pass and then treated exactly as
    /// `providers` in both places.
    ///
    /// A stack rather than one flat set, because `use` is scoped: an alias
    /// declared inside one function is not in scope in the next one, and
    /// treating it as file-wide would report an unrelated `p::something`
    /// elsewhere in the same file as an undeclared delegation on correct code.
    scopes: Vec<BTreeSet<String>>,
    /// The scanned file's own module path, for resolving `super::` chains.
    module: String,
}

impl ProviderReferenceVisitor<'_> {
    fn names_providers(&self, segment: &str) -> bool {
        segment == "providers" || self.scopes.iter().any(|scope| scope.contains(segment))
    }

    /// Resolve a `super::`-rooted path against this file's module path.
    ///
    /// `super::super::hover::x()` from `providers::completion::completion` is
    /// `providers::hover::x` — a delegation out of the scanned tree that names
    /// `providers` nowhere, so a scan matching the literal segment records
    /// nothing and the module needs no row.
    ///
    /// Resolved exactly rather than guarded by a sentinel: the scanned tree has
    /// 77 `super::` paths, all of them ordinary, and refusing on the spelling
    /// would fire on every one. Exact resolution adds no false-alarm surface —
    /// a `super` chain either lands directly under `providers` or it does not.
    fn resolved_provider_module(&self, segments: &[String]) -> Option<String> {
        let supers = segments.iter().take_while(|segment| *segment == "super").count();
        if supers == 0 {
            return None;
        }
        let mut path: Vec<&str> = self.module.split("::").collect();
        // One `super` leaves the current module; the file's own module path is
        // where the walk starts.
        if supers > path.len() {
            return None;
        }
        path.truncate(path.len() - supers);
        let rest = &segments[supers..];
        let mut full: Vec<&str> = path;
        full.extend(rest.iter().map(String::as_str));
        // `<crate>::providers::<module>` is the shape a delegation takes.
        let index = full.iter().position(|segment| *segment == "providers")?;
        full.get(index + 1).map(|module| (*module).to_string())
    }

    /// Walk a use tree, noting every module named directly under `providers`.
    fn walk_use_tree(&mut self, tree: &syn::UseTree, under_providers: bool) {
        match tree {
            syn::UseTree::Path(path) => {
                let name = path.ident.to_string();
                if under_providers {
                    self.modules.insert(name);
                    // Deeper segments belong to that module, not to another.
                    return;
                }
                let names = self.names_providers(&name);
                self.walk_use_tree(&path.tree, names);
            }
            syn::UseTree::Group(group) => {
                for item in &group.items {
                    self.walk_use_tree(item, under_providers);
                }
            }
            // `self` under `providers` is the namespace itself, not a module
            // in it — `providers::{self}` imports `providers`, and
            // `providers::{self as p}` aliases it (collected in the alias
            // pass). Recording either as a module invents `providers::self`,
            // which no scan root can cover and no delegation row can name, so
            // the check would refuse ordinary valid source.
            syn::UseTree::Name(name) => {
                if under_providers && name.ident != "self" {
                    self.modules.insert(name.ident.to_string());
                }
            }
            syn::UseTree::Rename(rename) => {
                if under_providers && rename.ident != "self" {
                    self.modules.insert(rename.ident.to_string());
                }
            }
            syn::UseTree::Glob(_) => {
                // `use crate::providers::*` names no module, but it makes every
                // sibling provider reachable by a bare identifier this scan
                // cannot resolve. Recording a sentinel forces the ledger to
                // refuse rather than silently losing the delegation plane: no
                // scan root can cover it and no delegation row can name it.
                if under_providers {
                    self.modules.insert(GLOB_PROVIDER_IMPORT.to_string());
                }
            }
        }
    }
}

impl<'ast> Visit<'ast> for ProviderReferenceVisitor<'_> {
    /// A test-only import is not a live delegation.
    ///
    /// `SeamVisitor` already refuses to inventory test-only producers, so a
    /// `#[cfg(test)] use crate::providers::hover;` demanding a `[[delegations]]`
    /// row would refuse correct source for a dependency that never ships.
    fn visit_item_use(&mut self, node: &'ast syn::ItemUse) {
        if has_cfg_test(&node.attrs) {
            return;
        }
        self.walk_use_tree(&node.tree, false);
        syn::visit::visit_item_use(self, node);
    }

    /// Likewise a `#[test]` function's body.
    fn visit_item_fn(&mut self, node: &'ast syn::ItemFn) {
        if has_test_attribute(&node.attrs) || has_cfg_test(&node.attrs) {
            return;
        }
        syn::visit::visit_item_fn(self, node);
    }

    fn visit_path(&mut self, node: &'ast syn::Path) {
        let segments: Vec<String> =
            node.segments.iter().map(|segment| segment.ident.to_string()).collect();
        for window in segments.windows(2) {
            if self.names_providers(&window[0]) {
                self.modules.insert(window[1].clone());
            }
        }
        if let Some(module) = self.resolved_provider_module(&segments) {
            self.modules.insert(module);
        }
        syn::visit::visit_path(self, node);
    }

    /// A block opens a scope. Its own `use` items are collected before its
    /// statements are walked, so a `use` written below the code that uses it
    /// still applies, and popped after, so it does not leak to a sibling.
    fn visit_block(&mut self, node: &'ast syn::Block) {
        self.scopes.push(scope_aliases(node.stmts.iter().filter_map(|stmt| match stmt {
            syn::Stmt::Item(syn::Item::Use(item)) => Some(item),
            _ => None,
        })));
        syn::visit::visit_block(self, node);
        self.scopes.pop();
    }

    /// An inline module opens a scope *and* a module path.
    ///
    /// Both matter and for the same reason: an inline `mod` is one level
    /// deeper than its file, so a `super::` inside it starts from there.
    /// Resolving it against the file-level path pops one segment too few —
    /// which can drop a real delegation or invent one that is not there,
    /// depending on the depth. This is the alias-scope push and pop already
    /// here, extended to the thing the scope is nested inside.
    ///
    /// A test-only module is skipped entirely, so its imports never become
    /// live delegations.
    fn visit_item_mod(&mut self, node: &'ast syn::ItemMod) {
        if has_cfg_test(&node.attrs) {
            return;
        }
        let declared = node.content.as_ref().map(|(_, items)| {
            scope_aliases(items.iter().filter_map(|item| match item {
                syn::Item::Use(item) => Some(item),
                _ => None,
            }))
        });
        let opened = declared.is_some();
        if let Some(aliases) = declared {
            self.scopes.push(aliases);
        }
        // Only an inline module adds depth; `mod foo;` names another file,
        // which is scanned separately under its own path.
        let outer = opened.then(|| {
            let outer = self.module.clone();
            self.module = format!("{}::{}", self.module, node.ident);
            outer
        });
        syn::visit::visit_item_mod(self, node);
        if let Some(outer) = outer {
            self.module = outer;
        }
        if opened {
            self.scopes.pop();
        }
    }
}

/// Collect local names bound to the `providers` namespace itself.
///
/// A separate pass because `use` is not required to precede the code that uses
/// it — it is legal anywhere in a module or block — so a single ordered walk
/// could scan a path before learning that its first segment is an alias.
///
/// Collected per lexical scope rather than per file: `use crate::providers as
/// p;` inside one function must not make `p` a provider namespace in the next
/// one, or an unrelated `p::something` elsewhere in the file would be reported
/// as an undeclared delegation on correct code.
struct ProviderAliasVisitor<'a> {
    aliases: &'a mut BTreeSet<String>,
}

impl ProviderAliasVisitor<'_> {
    fn walk_use_tree(&mut self, tree: &syn::UseTree, under_providers: bool) {
        match tree {
            syn::UseTree::Path(path) => {
                let names = path.ident == "providers";
                if !under_providers {
                    self.walk_use_tree(&path.tree, names);
                }
            }
            syn::UseTree::Group(group) => {
                for item in &group.items {
                    self.walk_use_tree(item, under_providers);
                }
            }
            // `use crate::providers as p;`
            syn::UseTree::Rename(rename) if rename.ident == "providers" => {
                self.aliases.insert(rename.rename.to_string());
            }
            // `use crate::providers::{self as p, htmx};`
            syn::UseTree::Rename(rename) if under_providers && rename.ident == "self" => {
                self.aliases.insert(rename.rename.to_string());
            }
            _ => {}
        }
    }
}

/// Namespace aliases declared directly by these items, without descending into
/// nested bodies — those own their own scope.
fn scope_aliases<'a>(items: impl Iterator<Item = &'a syn::ItemUse>) -> BTreeSet<String> {
    let mut aliases = BTreeSet::new();
    let mut visitor = ProviderAliasVisitor { aliases: &mut aliases };
    for item in items.filter(|item| !has_cfg_test(&item.attrs)) {
        visitor.walk_use_tree(&item.tree, false);
    }
    aliases
}

/// Is every file of this `providers::` module inside the scan roots?
///
/// A root naming a single file does not cover its module: the rest of that
/// module is unscanned, and a producer there would be invisible.
fn module_is_fully_scanned(module: &str) -> bool {
    let directory = format!("crates/perl-lsp-rs-core/src/providers/{module}/");
    SCAN_ROOTS.iter().any(|root| root.ends_with('/') && directory.starts_with(root))
}

/// Tracked Rust files under the scan roots, minus the declared test surfaces.
///
/// Tracked rather than walked: an untracked scratch file next to a provider
/// must not silently join or leave the denominator between two runs.
fn scanned_files(root: &Path) -> Result<Vec<String>> {
    let tracked = tracked_files(root)?;
    let mut files: Vec<String> = tracked
        .into_iter()
        .filter(|path| path.ends_with(".rs"))
        .filter(|path| SCAN_ROOTS.iter().any(|scope| path.starts_with(scope) || path == scope))
        .filter(|path| !TEST_SURFACE_FILES.contains(&path.as_str()))
        .collect();
    files.sort();
    files.dedup();
    if files.is_empty() {
        bail!(
            "no tracked Rust source found under the completion scan roots; the inventory would \
             report an empty denominator rather than fail, so this stops the run"
        );
    }

    // An untracked `.rs` file under a scan root is the one way a real producer
    // can sit in the working tree and contribute nothing to the digest or the
    // population: `git ls-files` cannot see it, so `check` would report a
    // green tree it has not actually inspected. Refusing is the honest
    // outcome — the run cannot speak for a tree it is blind to.
    let untracked = untracked_scan_root_files(root)?;
    if !untracked.is_empty() {
        bail!(
            "untracked Rust file(s) under the completion scan roots: {}.\n\
             Discovery reads tracked files, so a producer in one of these would not appear in \
             the denominator and this check would report a green tree it had not inspected. \
             `git add` them (or remove them) and run again. A file listed here that `git add` \
             refuses is `.gitignore`d — ignored source under a scan root is as invisible to \
             this inventory as unadded source, so decide whether it belongs in the tree or \
             outside the scan roots.",
            untracked.join(", ")
        );
    }

    Ok(files)
}

// Test discovery also reads private copied repositories. Hooks may export an
// index or object directory that takes precedence over the selected root.
fn discovery_git() -> Command {
    let git = Command::new("git");
    #[cfg(test)]
    let git = xtask::git_environment::isolate(git);
    git
}

/// Untracked, non-ignored `.rs` paths under the scan roots.
fn untracked_scan_root_files(root: &Path) -> Result<Vec<String>> {
    // Two queries, because `--exclude-standard` hides `.gitignore`d paths and
    // an ignored producer is exactly as invisible as an unadded one: neither is
    // tracked, so neither is scanned or digested, and only the first would have
    // been reported. A scan root is a narrow directory of product source, so an
    // ignored `.rs` file inside one is anomalous by construction — the repo has
    // 18 ignored Rust files today and none under a scan root, so covering them
    // costs nothing and closes the gap.
    let mut paths = Vec::new();
    for args in [
        ["ls-files", "-z", "--others", "--exclude-standard"].as_slice(),
        ["ls-files", "-z", "--others", "--ignored", "--exclude-standard"].as_slice(),
    ] {
        let output = discovery_git()
            .arg("-C")
            .arg(root)
            .args(args)
            .output()
            .wrap_err("failed to run `git ls-files --others`")?;
        if !output.status.success() {
            bail!(
                "`git ls-files --others` failed with status {}{}",
                output.status,
                first_stderr_line(&output.stderr)
            );
        }
        paths.extend(
            String::from_utf8_lossy(&output.stdout)
                .split('\0')
                .filter(|entry| !entry.is_empty())
                .filter(|entry| entry.ends_with(".rs"))
                .filter(|entry| {
                    SCAN_ROOTS.iter().any(|scope| entry.starts_with(scope) || entry == scope)
                })
                .map(str::to_string),
        );
    }
    paths.sort();
    paths.dedup();
    Ok(paths)
}

/// Repository-tracked paths, so discovery matches what review can see.
fn tracked_files(root: &Path) -> Result<Vec<String>> {
    let output = discovery_git()
        .arg("-C")
        .arg(root)
        .args(["ls-files", "-z"])
        .output()
        .wrap_err("failed to run `git ls-files`")?;
    if !output.status.success() {
        // An exit status alone is not diagnosable: the usual causes — not a
        // repository, an unreadable index, a permissions failure — are
        // distinguishable only from what git said.
        bail!(
            "`git ls-files` failed with status {}{}",
            output.status,
            first_stderr_line(&output.stderr)
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .split('\0')
        .filter(|entry| !entry.is_empty())
        .map(str::to_string)
        .collect())
}

/// Longest child-stderr excerpt carried into an error message.
const MAX_STDERR_DIAGNOSTIC: usize = 200;

/// The first non-empty stderr line, bounded, ready to append to an error.
///
/// Bounded rather than whole: a failing child can write an arbitrary amount to
/// stderr, and an error message that dumps it is unreadable in a CI log. The
/// first line carries the cause.
fn first_stderr_line(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let Some(line) = text.lines().map(str::trim).find(|line| !line.is_empty()) else {
        return String::new();
    };
    let mut excerpt: String = line.chars().take(MAX_STDERR_DIAGNOSTIC).collect();
    if line.chars().count() > MAX_STDERR_DIAGNOSTIC {
        excerpt.push('…');
    }
    format!(": {excerpt}")
}

/// Package owning a scanned path.
fn package_for(file: &str) -> &'static str {
    if file.starts_with("crates/perl-lsp-rs-core/") { "perl-lsp-rs-core" } else { "perl-lsp-rs" }
}

/// `crate_module::path::segments` for a source file, used to build stable ids.
fn module_path_for(file: &str) -> String {
    let package = package_for(file);
    let crate_module = package.replace('-', "_");
    let prefix = format!("crates/{package}/src/");
    let relative = file.strip_prefix(&prefix).unwrap_or(file);
    let stem = relative.strip_suffix(".rs").unwrap_or(relative);
    let stem = stem.strip_suffix("/mod").unwrap_or(stem);
    if stem.is_empty() || stem == "lib" {
        return crate_module;
    }
    format!("{crate_module}::{}", stem.replace('/', "::"))
}

/// SHA-256 over an ordered file list, binding each path to the canonical
/// rendering of its test-stripped AST.
///
/// `asts` is the cache populated by [`load_sources`]. Hashing the stripped
/// AST rather than the raw bytes gives the digest the same definition of
/// the scanned surface as the visitors: a `#[cfg(test)]`-only or
/// `#[test]`-only edit cannot move it, while any shipped edit can. The
/// rendering is the AST's `Debug` form with span lines removed and inline
/// span byte ranges blanked (`quote` is not an `xtask` dependency, and
/// spans would otherwise reintroduce the raw-position sensitivity this
/// digest exists to remove; #18028).
///
/// A `syn` or `proc-macro2` update can change this rendering and require
/// re-anchoring `source_digest` even when the scanned source is unchanged.
fn digest_files(files: &[String], asts: &BTreeMap<String, syn::File>) -> Result<String> {
    let mut hasher = Sha256::new();
    for path in files {
        let parsed = asts
            .get(path)
            .ok_or_else(|| color_eyre::eyre::eyre!("missing AST cache entry for {path}"))?;
        let rendered = render_stripped(parsed);
        // Length-prefix each field so a rename cannot collide with a content
        // change that happens to shift bytes across the boundary.
        hasher.update((path.len() as u64).to_le_bytes());
        hasher.update(path.as_bytes());
        hasher.update((rendered.len() as u64).to_le_bytes());
        hasher.update(rendered.as_bytes());
    }
    let hex: String = hasher.finalize().iter().map(|byte| format!("{byte:02x}")).collect();
    Ok(format!("sha256:{hex}"))
}

/// Canonical, position-insensitive rendering of the test-stripped AST.
fn render_stripped(file: &syn::File) -> String {
    let rendered = format!("{:#?}", stripped_for_digest(file))
        .lines()
        .filter(|line| {
            let trimmed = line.trim_start();
            !trimmed.starts_with("span:") && !trimmed.starts_with("spans:")
        })
        .collect::<Vec<_>>()
        .join("\n");
    normalize_span_bytes(&rendered)
}

/// Blank out inline span byte ranges in the Debug rendering.
///
/// Dropping `span:`/`spans:` lines is not enough: `syn` also renders some
/// spans inline (a `Lifetime`'s apostrophe prints as `bytes(149753..149754)`),
/// and those offsets are global across the whole parse sequence, so any
/// byte-length-changing edit anywhere — a comment, a newline, test-only
/// code — shifted them and moved the digest (#18028). Replacing the range
/// with `bytes(..)` keeps the rendering's shape while removing the raw
/// positions the digest exists to ignore.
fn normalize_span_bytes(rendered: &str) -> String {
    let mut out = String::with_capacity(rendered.len());
    let mut rest = rendered;
    while let Some(idx) = rest.find("bytes(") {
        let after = &rest[idx + "bytes(".len()..];
        let lo_len = after.bytes().take_while(|b| b.is_ascii_digit()).count();
        let tail = &after[lo_len..];
        let hi_len = tail
            .strip_prefix("..")
            .map_or(0, |t| t.bytes().take_while(|b| b.is_ascii_digit()).count());
        let hi_tail = if hi_len > 0 { &tail[2 + hi_len..] } else { tail };
        if lo_len > 0 && hi_len > 0 && hi_tail.starts_with(')') {
            out.push_str(&rest[..idx]);
            out.push_str("bytes(..)");
            rest = &hi_tail[1..];
            continue;
        }
        out.push_str(&rest[..idx + "bytes(".len()]);
        rest = after;
    }
    out.push_str(rest);
    out
}

fn is_test_gated(attrs: &[syn::Attribute]) -> bool {
    has_cfg_test(attrs) || has_test_attribute(attrs)
}

fn item_is_test_gated(item: &syn::Item) -> bool {
    let attrs: &[syn::Attribute] = match item {
        syn::Item::Const(item) => &item.attrs,
        syn::Item::Enum(item) => &item.attrs,
        syn::Item::ExternCrate(item) => &item.attrs,
        syn::Item::Fn(item) => &item.attrs,
        syn::Item::ForeignMod(item) => &item.attrs,
        syn::Item::Impl(item) => &item.attrs,
        syn::Item::Macro(item) => &item.attrs,
        syn::Item::Mod(item) => &item.attrs,
        syn::Item::Static(item) => &item.attrs,
        syn::Item::Struct(item) => &item.attrs,
        syn::Item::Trait(item) => &item.attrs,
        syn::Item::TraitAlias(item) => &item.attrs,
        syn::Item::Type(item) => &item.attrs,
        syn::Item::Union(item) => &item.attrs,
        syn::Item::Use(item) => &item.attrs,
        syn::Item::Verbatim(_) => return false,
        _ => return false,
    };
    is_test_gated(attrs)
}

fn impl_item_is_test_gated(item: &syn::ImplItem) -> bool {
    let attrs: &[syn::Attribute] = match item {
        syn::ImplItem::Const(item) => &item.attrs,
        syn::ImplItem::Fn(item) => &item.attrs,
        syn::ImplItem::Macro(item) => &item.attrs,
        syn::ImplItem::Type(item) => &item.attrs,
        syn::ImplItem::Verbatim(_) => return false,
        _ => return false,
    };
    is_test_gated(attrs)
}

fn trait_item_is_test_gated(item: &syn::TraitItem) -> bool {
    let attrs: &[syn::Attribute] = match item {
        syn::TraitItem::Const(item) => &item.attrs,
        syn::TraitItem::Fn(item) => &item.attrs,
        syn::TraitItem::Macro(item) => &item.attrs,
        syn::TraitItem::Type(item) => &item.attrs,
        syn::TraitItem::Verbatim(_) => return false,
        _ => return false,
    };
    is_test_gated(attrs)
}

/// Clone `file` with every test-gated item, impl item, and trait item
/// removed, recursing into inline modules, impl/trait bodies, and function
/// bodies so nested test code is stripped as well.
fn stripped_for_digest(file: &syn::File) -> syn::File {
    let mut stripped = file.clone();
    strip_items(&mut stripped.items);
    stripped
}

fn strip_items(items: &mut Vec<syn::Item>) {
    items.retain(|item| !item_is_test_gated(item));
    for item in items.iter_mut() {
        strip_item(item);
    }
}

/// Drop test-gated entries from a punctuated list, preserving the original
/// values and punctuation for everything kept (and leaving the list
/// untouched when nothing is gated, so the digest rendering cannot drift
/// for a file whose shipped surface did not change).
fn retain_shipped<T, P>(items: &mut syn::punctuated::Punctuated<T, P>, gated: impl Fn(&T) -> bool)
where
    T: Clone,
    P: Clone,
{
    if !items.iter().any(&gated) {
        return;
    }
    let original = std::mem::take(items);
    for pair in original.into_pairs() {
        let (value, punct) = pair.into_tuple();
        if gated(&value) {
            continue;
        }
        match punct {
            Some(punct) => {
                items.push_value(value);
                items.push_punct(punct);
            }
            None => items.push_value(value),
        }
    }
}

fn retain_shipped_fields(fields: &mut syn::Fields) {
    match fields {
        syn::Fields::Named(fields) => {
            retain_shipped(&mut fields.named, |field| is_test_gated(&field.attrs));
        }
        syn::Fields::Unnamed(fields) => {
            retain_shipped(&mut fields.unnamed, |field| is_test_gated(&field.attrs));
        }
        syn::Fields::Unit => {}
    }
}

fn strip_item(item: &mut syn::Item) {
    match item {
        syn::Item::Struct(structure) => retain_shipped_fields(&mut structure.fields),
        syn::Item::Enum(enumeration) => {
            retain_shipped(&mut enumeration.variants, |variant| is_test_gated(&variant.attrs));
            for variant in &mut enumeration.variants {
                retain_shipped_fields(&mut variant.fields);
            }
        }
        syn::Item::Mod(module) => {
            if let Some((_, items)) = &mut module.content {
                strip_items(items);
            }
        }
        syn::Item::Impl(implementation) => strip_impl_items(&mut implementation.items),
        syn::Item::Trait(trait_item) => strip_trait_items(&mut trait_item.items),
        syn::Item::Fn(function) => strip_block_items(&mut function.block),
        _ => {}
    }
}

fn strip_impl_items(items: &mut Vec<syn::ImplItem>) {
    items.retain(|item| !impl_item_is_test_gated(item));
    for item in items.iter_mut() {
        if let syn::ImplItem::Fn(function) = item {
            strip_block_items(&mut function.block);
        }
    }
}

fn strip_trait_items(items: &mut Vec<syn::TraitItem>) {
    items.retain(|item| !trait_item_is_test_gated(item));
    for item in items.iter_mut() {
        if let syn::TraitItem::Fn(function) = item
            && let Some(block) = &mut function.default
        {
            strip_block_items(block);
        }
    }
}

fn strip_block_items(block: &mut syn::Block) {
    block.stmts.retain(|stmt| match stmt {
        syn::Stmt::Item(item) => !item_is_test_gated(item),
        _ => true,
    });
    for stmt in block.stmts.iter_mut() {
        if let syn::Stmt::Item(item) = stmt {
            strip_item(item);
        }
    }
}

/// Collects append-channel functions and candidate constructions in one file.
struct SeamVisitor<'a> {
    carriers: &'a BTreeSet<String>,
    file: &'a str,
    module: String,
    package: &'static str,
    impl_type: Option<String>,
    producers: Vec<DiscoveredProducer>,
    constructions: usize,
}

impl<'a> SeamVisitor<'a> {
    fn new(file: &'a str, carriers: &'a BTreeSet<String>) -> Self {
        Self {
            carriers,
            file,
            module: module_path_for(file),
            package: package_for(file),
            impl_type: None,
            producers: Vec::new(),
            constructions: 0,
        }
    }

    fn record(&mut self, name: &str, sig: &syn::Signature) {
        let appends = sig.inputs.iter().any(|arg| takes_append_channel(arg, self.carriers));
        let returns = match &sig.output {
            syn::ReturnType::Type(_, ty) => {
                mentions_candidate_vec(ty) || mentions_named_carrier(ty, self.carriers)
            }
            syn::ReturnType::Default => false,
        };
        let channel = match (appends, returns) {
            (true, true) => Channel::AppendAndReturned,
            (true, false) => Channel::Append,
            (false, true) => Channel::Returned,
            (false, false) => return,
        };
        let id = match &self.impl_type {
            Some(ty) => format!("{}::{ty}::{name}", self.module),
            None => format!("{}::{name}", self.module),
        };
        self.producers.push(DiscoveredProducer {
            id,
            package: self.package.to_string(),
            file: self.file.to_string(),
            function: name.to_string(),
            channel,
            declarations: 1,
        });
    }
}

impl<'ast> Visit<'ast> for SeamVisitor<'_> {
    /// Descend an inline module under its own name.
    ///
    /// Without this, two sibling `mod` blocks defining a same-named producer
    /// share one id, and `merge_declarations` fuses them as if they were `cfg`
    /// arms — so the second inherits the first's disposition.
    fn visit_item_mod(&mut self, node: &'ast syn::ItemMod) {
        if has_cfg_test(&node.attrs) {
            return;
        }
        let previous = self.module.clone();
        self.module = format!("{}::{}", self.module, node.ident);
        syn::visit::visit_item_mod(self, node);
        self.module = previous;
    }

    fn visit_item_fn(&mut self, node: &'ast syn::ItemFn) {
        if has_test_attribute(&node.attrs) || has_cfg_test(&node.attrs) {
            return;
        }
        self.record(&node.sig.ident.to_string(), &node.sig);
        syn::visit::visit_item_fn(self, node);
    }

    fn visit_item_impl(&mut self, node: &'ast syn::ItemImpl) {
        if has_cfg_test(&node.attrs) {
            return;
        }
        let previous = self.impl_type.take();
        self.impl_type = impl_type_name(node);
        syn::visit::visit_item_impl(self, node);
        self.impl_type = previous;
    }

    fn visit_impl_item_fn(&mut self, node: &'ast syn::ImplItemFn) {
        if has_test_attribute(&node.attrs) || has_cfg_test(&node.attrs) {
            return;
        }
        self.record(&node.sig.ident.to_string(), &node.sig);
        syn::visit::visit_impl_item_fn(self, node);
    }

    fn visit_trait_item_fn(&mut self, node: &'ast syn::TraitItemFn) {
        if has_test_attribute(&node.attrs) || has_cfg_test(&node.attrs) {
            return;
        }
        syn::visit::visit_trait_item_fn(self, node);
    }

    fn visit_item_const(&mut self, node: &'ast syn::ItemConst) {
        if has_test_attribute(&node.attrs) || has_cfg_test(&node.attrs) {
            return;
        }
        syn::visit::visit_item_const(self, node);
    }

    fn visit_impl_item_const(&mut self, node: &'ast syn::ImplItemConst) {
        if is_test_gated(&node.attrs) {
            return;
        }
        syn::visit::visit_impl_item_const(self, node);
    }

    fn visit_trait_item_const(&mut self, node: &'ast syn::TraitItemConst) {
        if is_test_gated(&node.attrs) {
            return;
        }
        syn::visit::visit_trait_item_const(self, node);
    }

    fn visit_item_static(&mut self, node: &'ast syn::ItemStatic) {
        if has_test_attribute(&node.attrs) || has_cfg_test(&node.attrs) {
            return;
        }
        syn::visit::visit_item_static(self, node);
    }

    /// Both candidate shapes count.
    ///
    /// The plane existed to catch a file that builds candidates but exposes no
    /// producer, and it only recognised `CompletionItem` — so the very shape
    /// this inventory tracks the migration *toward* would have built candidates
    /// invisibly. `EntryBodyVisitor` already reads both; the two visitors
    /// disagreeing about what a candidate is was the bug.
    fn visit_expr_struct(&mut self, node: &'ast syn::ExprStruct) {
        if CANDIDATE_TYPES.iter().any(|name| last_segment_is(&node.path, name)) {
            self.constructions += 1;
        }
        syn::visit::visit_expr_struct(self, node);
    }
}

/// Candidate element types. `CompletionItem` is today's compatibility shape and
/// `CompletionCandidate` is the migration target, so an inventory that tracks
/// migration has to watch both.
const CANDIDATE_TYPES: &[&str] = &["CompletionItem", "CompletionCandidate"];

/// Named types that carry a candidate vector in a field.
///
/// A producer need not return `Vec<Candidate>` literally: the shared finalizer
/// returns `CompletionFinalization`, whose `candidates` field is the page. A
/// signature-only rule misses those, so carriers are discovered from the
/// scanned source first and the producer scan then treats a return of one as a
/// candidate return. `asts` is the cache populated by [`load_sources`].
fn discover_candidate_carriers(
    files: &[String],
    asts: &BTreeMap<String, syn::File>,
) -> Result<BTreeSet<String>> {
    let mut containers = Vec::new();
    for file in files {
        let parsed = asts
            .get(file)
            .ok_or_else(|| color_eyre::eyre::eyre!("missing AST cache entry for {file}"))?;
        let mut visitor = CarrierVisitor { containers: &mut containers };
        visitor.visit_file(parsed);
    }
    Ok(resolve_carriers(&containers))
}

/// A named type and the types it holds: struct fields, enum variant fields, or
/// the single right-hand side of a type alias.
type Container = (String, Vec<syn::Type>);

/// Close the carrier set over everything that can hold the candidate page.
///
/// Nothing can be decided while reading a single file, because a name may be
/// defined later, in another file, or in terms of a name that is:
///
/// - `type Items = Vec<CompletionItem>;` is a spelling of the page, so
///   `fn add(out: &mut Items)` is the same append channel as the one spelled
///   out;
/// - `struct Page { items: Items }` holds the page through that alias;
/// - `struct Outer { inner: Page }` holds it one level further down.
///
/// Deciding each container as it is visited answers all three "no", and the
/// producer loses its row, its owner, and its digest coverage with it. So every
/// container is collected first and the set is closed here by fixed point,
/// which also bounds a cycle without a visited set: the set only grows, so a
/// pass that adds nothing ends the loop whatever `type A = B; type B = A;`
/// points at.
fn resolve_carriers(containers: &[Container]) -> BTreeSet<String> {
    let mut carriers = BTreeSet::new();
    loop {
        let before = carriers.len();
        for (name, held) in containers {
            if carriers.contains(name) {
                continue;
            }
            if held
                .iter()
                .any(|ty| mentions_candidate_vec(ty) || mentions_named_carrier(ty, &carriers))
            {
                carriers.insert(name.clone());
            }
        }
        if carriers.len() == before {
            return carriers;
        }
    }
}

struct CarrierVisitor<'a> {
    containers: &'a mut Vec<Container>,
}

impl<'ast> Visit<'ast> for CarrierVisitor<'_> {
    /// Test-only source is not product source, here as in `SeamVisitor`.
    ///
    /// The carrier set is global and matched on a last path segment, so a
    /// test-only `struct Finalization` would make every production function
    /// returning any same-named type a producer needing a row. The two
    /// visitors disagreeing about what counts as shipped is the bug.
    fn visit_item_mod(&mut self, node: &'ast syn::ItemMod) {
        if has_cfg_test(&node.attrs) {
            return;
        }
        syn::visit::visit_item_mod(self, node);
    }

    fn visit_item_struct(&mut self, node: &'ast syn::ItemStruct) {
        if has_cfg_test(&node.attrs) {
            return;
        }
        let held = node
            .fields
            .iter()
            .filter(|field| !is_test_gated(&field.attrs))
            .map(|field| field.ty.clone())
            .collect();
        self.containers.push((node.ident.to_string(), held));
        syn::visit::visit_item_struct(self, node);
    }

    /// Enums carry candidates too: the provider dispatch returns
    /// `CompletionFlow`, whose `Return` variant holds the page. A struct-only
    /// scan would label those seams append-only and understate what they do.
    fn visit_item_enum(&mut self, node: &'ast syn::ItemEnum) {
        if has_cfg_test(&node.attrs) {
            return;
        }
        let held = node
            .variants
            .iter()
            .filter(|variant| !is_test_gated(&variant.attrs))
            .flat_map(|variant| variant.fields.iter())
            .filter(|field| !is_test_gated(&field.attrs))
            .map(|field| field.ty.clone())
            .collect();
        self.containers.push((node.ident.to_string(), held));
        syn::visit::visit_item_enum(self, node);
    }

    fn visit_item_type(&mut self, node: &'ast syn::ItemType) {
        if has_cfg_test(&node.attrs) {
            return;
        }
        self.containers.push((node.ident.to_string(), vec![(*node.ty).clone()]));
        syn::visit::visit_item_type(self, node);
    }
}

/// Is this parameter an append channel — a `&mut` borrow of the candidate page?
///
/// The page may be spelled directly (`&mut Vec<CompletionItem>`), through an
/// alias, or as a named carrier that holds it in a field. All three reach the
/// client identically, so all three are the same channel; only the `&mut`
/// borrow is load-bearing, which is why `&mut [CompletionItem]` (reorders in
/// place, cannot grow) and `&Vec<CompletionItem>` (read-only) are not channels.
fn takes_append_channel(arg: &syn::FnArg, carriers: &BTreeSet<String>) -> bool {
    let syn::FnArg::Typed(typed) = arg else {
        return false;
    };
    let syn::Type::Reference(reference) = typed.ty.as_ref() else {
        return false;
    };
    reference.mutability.is_some()
        && (is_candidate_vec(&reference.elem) || mentions_named_carrier(&reference.elem, carriers))
}

/// Does this type carry a candidate vector anywhere in its shape?
///
/// Recursive because a producer may return `Vec<CompletionItem>` directly, or
/// wrapped — `(Vec<CompletionItem>, bool)` is how the runtime finalizer returns
/// its page and its incompleteness flag together.
fn mentions_candidate_vec(ty: &syn::Type) -> bool {
    match ty {
        syn::Type::Path(path) => {
            if is_candidate_vec(ty) {
                return true;
            }
            path.path.segments.iter().any(|segment| match &segment.arguments {
                syn::PathArguments::AngleBracketed(args) => args.args.iter().any(|arg| match arg {
                    syn::GenericArgument::Type(inner) => mentions_candidate_vec(inner),
                    _ => false,
                }),
                _ => false,
            })
        }
        syn::Type::Tuple(tuple) => tuple.elems.iter().any(mentions_candidate_vec),
        syn::Type::Reference(reference) => mentions_candidate_vec(&reference.elem),
        syn::Type::Paren(paren) => mentions_candidate_vec(&paren.elem),
        syn::Type::Group(group) => mentions_candidate_vec(&group.elem),
        _ => false,
    }
}

/// Does this type mention a named carrier such as `CompletionFinalization`?
fn mentions_named_carrier(ty: &syn::Type, carriers: &BTreeSet<String>) -> bool {
    match ty {
        syn::Type::Path(path) => {
            if path
                .path
                .segments
                .last()
                .is_some_and(|segment| carriers.contains(&segment.ident.to_string()))
            {
                return true;
            }
            path.path.segments.iter().any(|segment| match &segment.arguments {
                syn::PathArguments::AngleBracketed(args) => args.args.iter().any(|arg| match arg {
                    syn::GenericArgument::Type(inner) => mentions_named_carrier(inner, carriers),
                    _ => false,
                }),
                _ => false,
            })
        }
        syn::Type::Tuple(tuple) => {
            tuple.elems.iter().any(|elem| mentions_named_carrier(elem, carriers))
        }
        syn::Type::Reference(reference) => mentions_named_carrier(&reference.elem, carriers),
        syn::Type::Paren(paren) => mentions_named_carrier(&paren.elem, carriers),
        syn::Type::Group(group) => mentions_named_carrier(&group.elem, carriers),
        _ => false,
    }
}

/// Is this type exactly `Vec<Candidate>`?
fn is_candidate_vec(ty: &syn::Type) -> bool {
    let syn::Type::Path(path) = ty else {
        return false;
    };
    let Some(segment) = path.path.segments.last() else {
        return false;
    };
    if segment.ident != "Vec" {
        return false;
    }
    let syn::PathArguments::AngleBracketed(args) = &segment.arguments else {
        return false;
    };
    args.args.iter().any(|arg| match arg {
        syn::GenericArgument::Type(syn::Type::Path(inner)) => {
            CANDIDATE_TYPES.iter().any(|name| last_segment_is(&inner.path, name))
        }
        _ => false,
    })
}

fn last_segment_is(path: &syn::Path, name: &str) -> bool {
    path.segments.last().is_some_and(|segment| segment.ident == name)
}

/// Name segment for a producer id declared inside an `impl` block.
///
/// A trait impl is qualified `<Type as Trait>`, because the type alone does not
/// identify the method: Rust permits two traits with the same method name on
/// one type, and dropping the trait would give both the same producer id. Two
/// same-id declarations in one file are indistinguishable from the mutually
/// exclusive `cfg` arms `merge_declarations` legitimately collapses, so an
/// unqualified trait method could join an existing row's declaration count and
/// acquire its disposition without ever needing one of its own.
fn impl_type_name(node: &syn::ItemImpl) -> Option<String> {
    let self_ty = type_name(node.self_ty.as_ref())?;
    match &node.trait_ {
        Some((path, _)) => {
            // The whole path, not its last segment: `a::Producer` and
            // `b::Producer` are different traits, and one type may implement
            // both with the same method name.
            let trait_name = path
                .segments
                .iter()
                .map(|segment| segment.ident.to_string())
                .collect::<Vec<_>>()
                .join("::");
            Some(format!("<{self_ty} as {trait_name}>"))
        }
        None => Some(self_ty),
    }
}

/// The whole path of a type, not its last segment.
///
/// `a::Shared` and `b::Shared` are different types, and each may carry a
/// method of the same name in one file. A trailing-segment id gives both the
/// same identity, and `merge_declarations` cannot distinguish that from the
/// mutually exclusive `cfg` arms it is meant to collapse — so the second
/// producer would join the first row and inherit its disposition.
fn type_name(ty: &syn::Type) -> Option<String> {
    match ty {
        syn::Type::Path(path) => Some(
            path.path
                .segments
                .iter()
                .map(|segment| segment.ident.to_string())
                .collect::<Vec<_>>()
                .join("::"),
        ),
        syn::Type::Reference(reference) => type_name(&reference.elem),
        syn::Type::Paren(paren) => type_name(&paren.elem),
        syn::Type::Group(group) => type_name(&group.elem),
        _ => None,
    }
}

/// Does this item exist only under `cfg(test)`?
///
/// Only `all(..)` is descended into. The distinction is not pedantic:
/// `all(test, feature = "x")` compiles solely under test and is proof, while
/// `any(test, feature = "x")` and `not(test)` both ship, so their items are
/// product source and need a disposition like any other producer.
fn has_cfg_test(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|attr| {
        if !attr.path().is_ident("cfg") {
            return false;
        }
        let syn::Meta::List(list) = &attr.meta else {
            return false;
        };
        cfg_list_is_test_only(list)
    })
}

fn cfg_list_is_test_only(list: &syn::MetaList) -> bool {
    let Ok(predicates) = list.parse_args_with(
        syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated,
    ) else {
        // An unparseable predicate is not evidence of test-only code, and
        // treating it as product source keeps the denominator inclusive.
        return false;
    };
    predicates.iter().any(cfg_predicate_is_test_only)
}

fn cfg_predicate_is_test_only(meta: &syn::Meta) -> bool {
    match meta {
        syn::Meta::Path(path) => path.is_ident("test"),
        syn::Meta::List(list) if list.path.is_ident("all") => cfg_list_is_test_only(list),
        _ => false,
    }
}

fn has_test_attribute(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|attr| attr.path().segments.last().is_some_and(|s| s.ident == "test"))
}

// ---------------------------------------------------------------------------
// Entry-point route discovery
// ---------------------------------------------------------------------------

/// For each entry point, the functions it calls directly, plus whether it
/// appends to the candidate binding after the finalizer.
fn discover_entry_routes(
    root: &Path,
    producer_names: &BTreeSet<String>,
) -> Result<(BTreeMap<String, BTreeSet<String>>, Vec<String>)> {
    let source = fs::read_to_string(root.join(ENTRY_FILE))
        .wrap_err_with(|| format!("failed to read {ENTRY_FILE}"))?;
    let parsed =
        syn::parse_file(&source).wrap_err_with(|| format!("failed to parse {ENTRY_FILE}"))?;

    let mut collector = EntryCollector {
        producer_names,
        calls: BTreeMap::new(),
        post_finalizer_appends: Vec::new(),
    };
    collector.visit_file(&parsed);

    for entry in ENTRY_POINTS {
        if !collector.calls.contains_key(*entry) {
            bail!(
                "{ENTRY_FILE} no longer declares the entry point `{entry}`; the inventory's \
                 reachability model names it, so the ledger and this task must be updated \
                 together rather than silently losing a route"
            );
        }
    }

    Ok((collector.calls, collector.post_finalizer_appends))
}

struct EntryCollector<'a> {
    producer_names: &'a BTreeSet<String>,
    calls: BTreeMap<String, BTreeSet<String>>,
    post_finalizer_appends: Vec<String>,
}

impl<'ast> Visit<'ast> for EntryCollector<'_> {
    fn visit_item_mod(&mut self, node: &'ast syn::ItemMod) {
        if has_cfg_test(&node.attrs) {
            return;
        }
        syn::visit::visit_item_mod(self, node);
    }

    fn visit_item_impl(&mut self, node: &'ast syn::ItemImpl) {
        if has_cfg_test(&node.attrs) {
            return;
        }
        syn::visit::visit_item_impl(self, node);
    }

    fn visit_impl_item_fn(&mut self, node: &'ast syn::ImplItemFn) {
        if has_test_attribute(&node.attrs) || has_cfg_test(&node.attrs) {
            return;
        }
        let name = node.sig.ident.to_string();
        if !ENTRY_POINTS.contains(&name.as_str()) {
            return;
        }
        let mut body = EntryBodyVisitor::new(self.producer_names);
        body.visit_block(&node.block);
        if body.appended_after_finalizer {
            self.post_finalizer_appends.push(name.clone());
        }
        self.calls.insert(name, body.called);
    }
}

/// Walks one entry-point body in syntactic order.
///
/// Order matters for exactly one question: does a candidate append occur after
/// the finalizer call? `syn`'s visitor descends statements and expression
/// fields in source order, so a monotonic "have I passed the finalizer yet"
/// flag answers it without needing span locations.
struct EntryBodyVisitor<'a> {
    producer_names: &'a BTreeSet<String>,
    called: BTreeSet<String>,
    seen_finalizer: bool,
    appended_after_finalizer: bool,
    /// Every local name currently holding the candidate collection.
    ///
    /// Matching one fixed identifier is not enough: `let mut smuggled =
    /// completions;` renames the page, and an append through the new name
    /// reaches the client exactly as the original would have. Following `let`
    /// bindings whose initializer mentions a known candidate name keeps the
    /// control attached to the value rather than to the spelling.
    bindings: BTreeSet<String>,
}

impl<'a> EntryBodyVisitor<'a> {
    fn new(producer_names: &'a BTreeSet<String>) -> Self {
        Self {
            producer_names,
            called: BTreeSet::new(),
            seen_finalizer: false,
            appended_after_finalizer: false,
            bindings: BTreeSet::from([CANDIDATE_BINDING.to_string()]),
        }
    }
}

impl EntryBodyVisitor<'_> {
    /// A candidate append is `<candidate>.push(..)`/`.extend(..)`, or handing
    /// `&mut <candidate>` to something else.
    fn note_append(&mut self) {
        if self.seen_finalizer {
            self.appended_after_finalizer = true;
        }
    }

    /// A producer invoked after finalization is an append however its result
    /// is spelled: `let completions = add_late(completions);` adds candidates
    /// the finalizer never ranked, and no mutating method or `&mut` borrow
    /// appears anywhere in that line.
    fn note_producer_call(&mut self, name: &str) {
        if self.seen_finalizer && self.producer_names.contains(name) {
            self.appended_after_finalizer = true;
        }
    }

    fn holds_candidates(&self, expr: &syn::Expr) -> bool {
        match expr {
            syn::Expr::Path(path) => path
                .path
                .get_ident()
                .is_some_and(|ident| self.bindings.contains(&ident.to_string())),
            syn::Expr::Reference(reference) => self.holds_candidates(&reference.expr),
            syn::Expr::Paren(paren) => self.holds_candidates(&paren.expr),
            syn::Expr::Group(group) => self.holds_candidates(&group.expr),
            // Conservative on purpose. Wrapping is a rename with extra steps:
            // `let page = Page { items: completions };` then
            // `page.items.push(..)` reaches the client exactly as a direct
            // push would, and nothing on that line names the original binding.
            // Over-flagging costs a false alarm the author can restructure
            // around; under-flagging ships unranked candidates.
            syn::Expr::Field(field) => self.holds_candidates(&field.base),
            syn::Expr::Index(index) => self.holds_candidates(&index.expr),
            syn::Expr::Try(inner) => self.holds_candidates(&inner.expr),
            syn::Expr::Unary(unary) => self.holds_candidates(&unary.expr),
            _ => false,
        }
    }

    /// Does this initializer carry the candidate collection anywhere inside it?
    ///
    /// Deliberately broad: `std::mem::take(&mut completions)` and a bare
    /// `completions` both hand the page to the new name.
    fn initializer_carries_candidates(&self, expr: &syn::Expr) -> bool {
        if self.holds_candidates(expr) {
            return true;
        }
        let mut probe = CandidateMentionProbe { bindings: &self.bindings, found: false };
        probe.visit_expr(expr);
        probe.found
    }
}

/// Finds a mention of any known candidate binding anywhere in an expression.
struct CandidateMentionProbe<'a> {
    bindings: &'a BTreeSet<String>,
    found: bool,
}

impl<'ast> Visit<'ast> for CandidateMentionProbe<'_> {
    fn visit_expr_path(&mut self, node: &'ast syn::ExprPath) {
        if node.path.get_ident().is_some_and(|ident| self.bindings.contains(&ident.to_string())) {
            self.found = true;
        }
        syn::visit::visit_expr_path(self, node);
    }
}

/// Names bound by a `let` pattern, so a rebinding can be tracked.
fn pattern_idents(pat: &syn::Pat, out: &mut Vec<String>) {
    match pat {
        syn::Pat::Ident(ident) => {
            out.push(ident.ident.to_string());
            // `ref page @ Wrapper { .. }` binds the name *and* the subpattern.
            if let Some((_, inner)) = &ident.subpat {
                pattern_idents(inner, out);
            }
        }
        syn::Pat::Tuple(tuple) => {
            for elem in &tuple.elems {
                pattern_idents(elem, out);
            }
        }
        // Destructuring is a rename with extra steps: `let Wrapper { items } =
        // finalized;` puts the page in `items` while naming no wrapper field
        // and calling no method, so a binding scan that stops at plain idents
        // loses the alias and every later append through it.
        syn::Pat::Struct(structure) => {
            for field in &structure.fields {
                pattern_idents(&field.pat, out);
            }
        }
        syn::Pat::TupleStruct(tuple) => {
            for elem in &tuple.elems {
                pattern_idents(elem, out);
            }
        }
        syn::Pat::Slice(slice) => {
            for elem in &slice.elems {
                pattern_idents(elem, out);
            }
        }
        syn::Pat::Or(or) => {
            for case in &or.cases {
                pattern_idents(case, out);
            }
        }
        syn::Pat::Type(typed) => pattern_idents(&typed.pat, out),
        syn::Pat::Reference(reference) => pattern_idents(&reference.pat, out),
        syn::Pat::Paren(paren) => pattern_idents(&paren.pat, out),
        _ => {}
    }
}

impl<'ast> Visit<'ast> for EntryBodyVisitor<'_> {
    /// A deferred body is not executed where it is written.
    ///
    /// This control models one straight-line pass through the entry point, and
    /// a closure, `async` block, or nested `fn` runs when it is *called* —
    /// possibly never, possibly before the line above it. Descending into one
    /// made `let finalize_later = |page, cap| sort_and_cap_completions(page,
    /// cap);` arm the finalizer flag at the point of *definition*, so every
    /// ordinary contribution after it was reported as a post-finalizer append
    /// on correct code.
    ///
    /// Skipping them is the honest boundary rather than a weakening: a
    /// deferred body was never inside the model, and a control that refuses
    /// valid source teaches the next reader to stop believing it. An append
    /// made inside a deferred body is therefore not seen either — recorded in
    /// the module ceiling, and bounded by the same non-vacuity assertion that
    /// requires each entry point to call the finalizer directly.
    ///
    /// That boundary has a real cost, and the cost is not "a body that never
    /// runs": a deferred body that *is* invoked mutates the finalized page and
    /// this control does not see it. So the post-finalizer guarantee here is
    /// over the straight-line entry body, not over every reachable append. The
    /// repair is an invocation-sensitive model — descend only where the body is
    /// actually called, and evaluate it at the call site rather than the
    /// definition — which is #15470, not a matter of deleting these no-ops.
    fn visit_expr_closure(&mut self, _node: &'ast syn::ExprClosure) {}

    fn visit_expr_async(&mut self, _node: &'ast syn::ExprAsync) {}

    fn visit_item_fn(&mut self, _node: &'ast syn::ItemFn) {}

    fn visit_local(&mut self, node: &'ast syn::Local) {
        if let Some(init) = &node.init {
            // Visit the initializer first: it is evaluated before the new name
            // exists, and it may itself be the finalizer call.
            syn::visit::visit_local_init(self, init);
            if self.initializer_carries_candidates(&init.expr) {
                let mut names = Vec::new();
                pattern_idents(&node.pat, &mut names);
                self.bindings.extend(names);
            }
        }
        syn::visit::visit_pat(self, &node.pat);
    }

    fn visit_expr_call(&mut self, node: &'ast syn::ExprCall) {
        let finalizer = match node.func.as_ref() {
            syn::Expr::Path(path) => path.path.segments.last().is_some_and(|segment| {
                let name = segment.ident.to_string();
                self.called.insert(name.clone());
                if name != FINALIZER_CALL {
                    self.note_producer_call(&name);
                }
                name == FINALIZER_CALL
            }),
            _ => false,
        };

        // Arguments are evaluated before the call, so they are visited before
        // the flag is set. Otherwise `sort_and_cap_completions(vec![
        // CompletionItem { .. }], cap)` would report its own argument as a
        // post-finalizer construction.
        syn::visit::visit_expr_call(self, node);
        if finalizer {
            self.seen_finalizer = true;
        }
    }

    /// The finalizer counts however it is spelled.
    ///
    /// Both shipped entry points are `LspServer` methods, so moving the shared
    /// finalizer onto the same impl is an ordinary refactor — and one that
    /// would leave `visit_expr_call` unable to see it, silently disarming the
    /// post-finalizer control while the check went on reporting green. A
    /// control that can be walked past without saying so is worse than none.
    ///
    /// A finalizer reached through a callable binding (`let f =
    /// sort_and_cap_completions; f(page, cap)`) still escapes both arms, but
    /// not the suite: `discovery_finds_the_live_surface` asserts each entry
    /// point's direct calls still name `sort_and_cap_completions`, so a rename
    /// that disarms this control fails there instead.
    fn visit_expr_method_call(&mut self, node: &'ast syn::ExprMethodCall) {
        let method = node.method.to_string();
        self.called.insert(method.clone());
        if APPEND_METHODS.contains(&method.as_str()) && self.holds_candidates(&node.receiver) {
            self.note_append();
        }
        if method != FINALIZER_CALL {
            self.note_producer_call(&method);
        }
        // Receiver and arguments are evaluated before the call, for the same
        // reason they are visited first in `visit_expr_call`.
        syn::visit::visit_expr_method_call(self, node);
        if method == FINALIZER_CALL {
            self.seen_finalizer = true;
        }
    }

    fn visit_expr_reference(&mut self, node: &'ast syn::ExprReference) {
        if node.mutability.is_some() && self.holds_candidates(&node.expr) {
            self.note_append();
        }
        syn::visit::visit_expr_reference(self, node);
    }

    /// Building a candidate after the finalizer is an append whatever happens
    /// next.
    ///
    /// This is the backstop for reconstruction: `completions.into_iter()
    /// .chain(once(CompletionItem { .. })).collect()` names no append method,
    /// borrows nothing mutably, and rebinds the result — but it cannot add a
    /// candidate without first constructing one, and the entry point has no
    /// legitimate reason to construct a candidate after ranking and capping.
    fn visit_expr_struct(&mut self, node: &'ast syn::ExprStruct) {
        if self.seen_finalizer
            && CANDIDATE_TYPES.iter().any(|name| last_segment_is(&node.path, name))
        {
            self.appended_after_finalizer = true;
        }
        syn::visit::visit_expr_struct(self, node);
    }
}

/// Vec methods that can put a candidate into the page.
///
/// `push`/`extend` are the shapes the tree uses; the rest are here so a
/// rewritten append is still an append.
const APPEND_METHODS: &[&str] = &[
    "push",
    "extend",
    "append",
    "insert",
    "splice",
    "extend_from_slice",
    "push_within_capacity",
    // `resize`/`resize_with` grow the page with cloned or constructed entries,
    // which is an append however it is spelled.
    "resize",
    "resize_with",
];

// ---------------------------------------------------------------------------
// Validation
// ---------------------------------------------------------------------------

/// Reconcile authored dispositions against discovered reality.
///
/// Every failure mode here is a way the inventory could otherwise lie to
/// #10229, #10230, or a focused producer migration.
pub fn validate(ledger: &Ledger, discovered: &Discovered) -> Result<()> {
    if ledger.schema_version != SCHEMA {
        bail!(
            "{LEDGER_PATH} declares schema_version `{}`; expected `{SCHEMA}`",
            ledger.schema_version
        );
    }
    for (field, value) in [
        ("controlling_issue", &ledger.controlling_issue),
        ("route_owner", &ledger.route_owner),
        ("finalizer_owner", &ledger.finalizer_owner),
        ("outcome_owner", &ledger.outcome_owner),
    ] {
        if !is_issue_ref(value) {
            bail!(
                "{LEDGER_PATH} field `{field}` must be an issue reference like `#10949`, got \
                 `{value}`"
            );
        }
    }

    if ledger.source_digest != discovered.source_digest {
        bail!(
            "the completion surface changed since the inventory was audited.\n  \
             ledger source_digest:  {}\n  \
             current source_digest: {}\n\
             Re-audit the producer rows against the new source, then update `source_digest` in \
             {LEDGER_PATH} and run `cargo xtask completion-candidates graph`. The {} scanned \
             files are listed in {PROJECTION_PATH}.",
            ledger.source_digest,
            discovered.source_digest,
            discovered.source_files.len()
        );
    }

    validate_producer_population(ledger, discovered)?;
    validate_construction_plane(ledger, discovered)?;
    validate_delegations(ledger, discovered)?;
    validate_dispositions(ledger)?;
    validate_owners(ledger)?;
    validate_reachability(ledger, discovered)?;
    validate_no_post_finalizer_append(discovered)?;
    Ok(())
}

/// Every discovered append-channel function has exactly one row, and every row
/// still names a function the source declares.
fn validate_producer_population(ledger: &Ledger, discovered: &Discovered) -> Result<()> {
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    for row in &ledger.producers {
        if !seen.insert(row.id.as_str()) {
            bail!("{LEDGER_PATH} declares duplicate producer id `{}`", row.id);
        }
    }

    let discovered_by_id: BTreeMap<&str, &DiscoveredProducer> =
        discovered.producers.iter().map(|p| (p.id.as_str(), p)).collect();

    for producer in &discovered.producers {
        if !seen.contains(producer.id.as_str()) {
            bail!(
                "`{}` in {} takes the candidate append channel but {LEDGER_PATH} has no row for \
                 it; every producer needs exactly one disposition before it can put a candidate \
                 in front of a user",
                producer.id,
                producer.file
            );
        }
    }

    for row in &ledger.producers {
        match discovered_by_id.get(row.id.as_str()) {
            None => bail!(
                "{LEDGER_PATH} has a row for `{}` but no scanned source declares it; remove the \
                 stale row or restore the producer",
                row.id
            ),
            Some(producer) if producer.package != row.package => bail!(
                "{LEDGER_PATH} records `{}` in package `{}` but the source declares it in `{}`",
                row.id,
                row.package,
                producer.package
            ),
            Some(_) => {}
        }
    }
    Ok(())
}

/// A file that builds candidates but exposes no producer must say why.
fn validate_construction_plane(ledger: &Ledger, discovered: &Discovered) -> Result<()> {
    let declared: BTreeMap<&str, &ConstructionOnlyRow> =
        ledger.construction_only.iter().map(|row| (row.path.as_str(), row)).collect();
    if declared.len() != ledger.construction_only.len() {
        bail!("{LEDGER_PATH} declares a duplicate `construction_only` path");
    }

    let producer_ids: BTreeSet<&str> = ledger.producers.iter().map(|r| r.id.as_str()).collect();

    for file in &discovered.construction_files {
        if discovered.producer_files.contains(file) {
            continue;
        }
        let Some(row) = declared.get(file.as_str()) else {
            bail!(
                "{file} constructs `CompletionItem` values but exposes no append-channel \
                 function and has no `[[construction_only]]` row in {LEDGER_PATH}; a candidate \
                 source must not be invisible to the inventory"
            );
        };
        if !producer_ids.contains(row.consumed_by.as_str()) {
            bail!(
                "{LEDGER_PATH} construction_only row `{}` names `consumed_by = \"{}\"`, which is \
                 not a producer id in this ledger",
                row.path,
                row.consumed_by
            );
        }
    }

    for row in &ledger.construction_only {
        if !discovered.construction_files.contains(&row.path) {
            bail!(
                "{LEDGER_PATH} has a `construction_only` row for `{}` but that file no longer \
                 constructs `CompletionItem` values; remove the stale row",
                row.path
            );
        }
        if discovered.producer_files.contains(&row.path) {
            bail!(
                "{LEDGER_PATH} has a `construction_only` row for `{}` but that file now exposes \
                 an append-channel producer; it needs a producer row instead",
                row.path
            );
        }
        // A construction-only row is an exception to the producer rule, and an
        // exception with no stated reason is indistinguishable from an
        // oversight that happened to be committed. Producer rows already have
        // to say what a reader must not infer past; this is the same rule for
        // the escape hatch beside them.
        if row.reason.trim().is_empty() {
            bail!(
                "{LEDGER_PATH} `construction_only` row for `{}` records no `reason`; a file \
                 excused from the producer rule without one presents an unexplained exclusion \
                 as reviewed",
                row.path
            );
        }
    }
    Ok(())
}

/// Every provider module the scanned surface reaches into is either scanned in
/// full or dispositioned.
///
/// This is the third discovery plane. The append-channel and construction
/// planes both look inside the scanned tree; neither can see a producer the
/// tree delegates to. A facade that returns candidates built elsewhere would
/// otherwise satisfy the inventory while the real producer carried no
/// disposition and no owner.
fn validate_delegations(ledger: &Ledger, discovered: &Discovered) -> Result<()> {
    let declared: BTreeMap<&str, &DelegationRow> =
        ledger.delegations.iter().map(|row| (row.module.as_str(), row)).collect();
    if declared.len() != ledger.delegations.len() {
        bail!("{LEDGER_PATH} declares a duplicate `delegations` module");
    }

    for (module, files) in &discovered.provider_references {
        if module_is_fully_scanned(module) {
            continue;
        }
        if module == GLOB_PROVIDER_IMPORT {
            bail!(
                "scanned completion source glob-imports `providers::*` ({}). A glob makes every \
                 sibling provider reachable by a bare name this scan cannot resolve, so the \
                 delegation plane cannot tell which modules are actually reached. Import the \
                 modules you use by name.",
                files.iter().cloned().collect::<Vec<_>>().join(", ")
            );
        }
        let Some(row) = declared.get(module.as_str()) else {
            bail!(
                "scanned completion source reaches into `providers::{module}` ({}), which is not \
                 fully inside the scan roots and has no `[[delegations]]` row in {LEDGER_PATH}.\n\
                 Candidate production delegated out of the scanned tree is invisible to this \
                 inventory: the facade would carry a disposition while the producer carried \
                 none. Add the module to the scan roots, or record why reaching into it does not \
                 move a producer out of the denominator.",
                files.iter().cloned().collect::<Vec<_>>().join(", ")
            );
        };
        if row.reason.trim().is_empty() {
            bail!("{LEDGER_PATH} delegation row `{module}` records an empty reason");
        }
    }

    for row in &ledger.delegations {
        if module_is_fully_scanned(&row.module) {
            bail!(
                "{LEDGER_PATH} has a `delegations` row for `providers::{}`, but that module is \
                 now fully scanned; its producers carry rows, so remove the stale delegation",
                row.module
            );
        }
        if !discovered.provider_references.contains_key(&row.module) {
            bail!(
                "{LEDGER_PATH} has a `delegations` row for `providers::{}`, but no scanned file \
                 reaches into it any more; remove the stale row",
                row.module
            );
        }
    }
    Ok(())
}

/// Reject the forbidden dispositions outright, and require the evidence a
/// compatibility disposition depends on.
fn validate_dispositions(ledger: &Ledger) -> Result<()> {
    for row in &ledger.producers {
        if row.identity.forbidden() {
            bail!(
                "{LEDGER_PATH} row `{}` carries identity `{}`; an unidentified candidate cannot \
                 reach merge",
                row.id,
                row.identity.as_str()
            );
        }
        if row.insertion_plan.forbidden() {
            bail!(
                "{LEDGER_PATH} row `{}` carries insertion_plan `{}`; an edit with no owner \
                 cannot ship",
                row.id,
                row.insertion_plan.as_str()
            );
        }
        if row.evidence.forbidden() {
            bail!(
                "{LEDGER_PATH} row `{}` carries evidence `{}`; a candidate with unestablished \
                 evidence cannot be offered",
                row.id,
                row.evidence.as_str()
            );
        }
        if row.rank.forbidden() {
            bail!(
                "{LEDGER_PATH} row `{}` carries rank `{}`; every producer's rank behavior must \
                 be classified",
                row.id,
                row.rank.as_str()
            );
        }
        if row.finalizer_route.forbidden() {
            bail!(
                "{LEDGER_PATH} row `{}` carries finalizer_route `{}`; a producer outside the \
                 shared finalizer is exactly what this inventory exists to refuse",
                row.id,
                row.finalizer_route.as_str()
            );
        }

        if row.rank == RankDisposition::CompatibilityPermanentReviewed
            && row.reviewed_reason.as_deref().unwrap_or("").trim().is_empty()
        {
            bail!(
                "{LEDGER_PATH} row `{}` claims permanent rank compatibility but records no \
                 `reviewed_reason`; permanent compatibility without a reason is an unowned \
                 exception",
                row.id
            );
        }
        if row.rank != RankDisposition::CompatibilityPermanentReviewed
            && row.reviewed_reason.is_some()
        {
            bail!(
                "{LEDGER_PATH} row `{}` records a `reviewed_reason` but its rank is `{}`; the \
                 reason would not be read",
                row.id,
                row.rank.as_str()
            );
        }

        if row.limitations.trim().is_empty() {
            bail!(
                "{LEDGER_PATH} row `{}` records no `limitations`; a row that states nothing a \
                 reader must not infer is not a disposition",
                row.id
            );
        }
        if row.note.trim().is_empty() {
            bail!("{LEDGER_PATH} row `{}` records an empty `note`", row.id);
        }

        // `stable_metadata_candidate` is for server-authored catalogues that
        // have no semantic entity to point at. Letting a workspace, method, or
        // import candidate claim it is how a label hash becomes "identity":
        // those candidates *do* have an entity, and saying otherwise ends the
        // migration by redefining it.
        if row.identity == IdentityDisposition::StableMetadataCandidate
            && !CATALOGUE_CLASSES.contains(&row.candidate_class)
        {
            bail!(
                "{LEDGER_PATH} row `{}` is a `{}` candidate claiming identity `{}`, which is \
                 reserved for server-authored catalogues. A candidate that resolves to a real \
                 entity must carry that entity, not a reviewed label",
                row.id,
                row.candidate_class.as_str(),
                row.identity.as_str()
            );
        }

        // `not_applicable` is an honest answer only for a seam that produces no
        // candidates of its own. On a real producer it is not a disposition at
        // all — it erases one, and erasure is the failure mode this ledger is
        // least able to survive: a row that says nothing reads as reviewed,
        // keeps its owner and its digest coverage, and reports green while the
        // classification a migration would act on is gone. Both directions are
        // checked, so a seam cannot quietly acquire producer dispositions
        // either.
        let is_seam =
            matches!(row.candidate_class, CandidateClass::Router | CandidateClass::Finalizer);
        for (field, erased) in [
            ("identity", row.identity == IdentityDisposition::NotApplicable),
            ("insertion_plan", row.insertion_plan == InsertionDisposition::NotApplicable),
            ("evidence", row.evidence == EvidenceDisposition::NotApplicable),
            ("rank", row.rank == RankDisposition::NotApplicable),
        ] {
            if erased && !is_seam {
                bail!(
                    "{LEDGER_PATH} row `{}` is a `{}` producer carrying `{field} = \
                     not_applicable`; only a router or the finalizer produces no candidates of \
                     its own, so on this row the value erases a required classification rather \
                     than recording one",
                    row.id,
                    row.candidate_class.as_str()
                );
            }
            if !erased && is_seam {
                bail!(
                    "{LEDGER_PATH} row `{}` is a `{}` seam but carries a producer disposition \
                     in `{field}`; a seam that contributes no candidates has no identity, \
                     insertion, evidence, or rank of its own to record",
                    row.id,
                    row.candidate_class.as_str()
                );
            }
        }

        // The finalizer is the one row allowed to *be* the finalizer, and no
        // other row may claim it.
        let is_finalizer_class = row.candidate_class == CandidateClass::Finalizer;
        let claims_finalizer = row.finalizer_route == FinalizerRoute::IsSharedFinalizer;
        if is_finalizer_class != claims_finalizer {
            bail!(
                "{LEDGER_PATH} row `{}` disagrees with itself: candidate_class `{}` and \
                 finalizer_route `{}` must both name the shared finalizer or neither",
                row.id,
                row.candidate_class.as_str(),
                row.finalizer_route.as_str()
            );
        }
    }
    Ok(())
}

/// Every row names one implementation owner, and a controller is never it.
fn validate_owners(ledger: &Ledger) -> Result<()> {
    for row in &ledger.producers {
        if !is_issue_ref(&row.migration_owner) {
            bail!(
                "{LEDGER_PATH} row `{}` must name a `migration_owner` issue like `#11021`, got \
                 `{}`",
                row.id,
                row.migration_owner
            );
        }
        if CONTROLLER_ISSUES.contains(&row.migration_owner.as_str()) {
            bail!(
                "{LEDGER_PATH} row `{}` names controller `{}` as its migration owner; a \
                 controller coordinates a programme and cannot implement a row, so this row \
                 would have no owner at all",
                row.id,
                row.migration_owner
            );
        }
    }
    Ok(())
}

/// Reconcile declared reachability against the entry-point call sites, and
/// require an owner for every route divergence.
fn validate_reachability(ledger: &Ledger, discovered: &Discovered) -> Result<()> {
    let entry_set: BTreeSet<String> = ENTRY_POINTS.iter().map(|e| (*e).to_string()).collect();

    // Reach is matched by the trailing function-name segment, which two rows in
    // different modules could share. Rather than let one row's evidence ride on
    // an unrelated same-named call site, refuse the ambiguity outright: the
    // entry-point call sites cannot say which row they meant.
    let mut by_function: BTreeMap<String, Vec<&str>> = BTreeMap::new();
    for row in &ledger.producers {
        by_function.entry(row.function_name()).or_default().push(row.id.as_str());
    }
    for (function, ids) in &by_function {
        if ids.len() < 2 {
            continue;
        }
        let called_by_an_entry =
            discovered.entry_direct_calls.values().any(|calls| calls.contains(function));
        if called_by_an_entry {
            bail!(
                "{LEDGER_PATH} has {} rows whose trailing function name is `{function}` ({}), and \
                 a completion entry point calls that name directly. Reach is reconciled by \
                 trailing name, so neither row's `reached_by` can be trusted; give the entry \
                 point an unambiguous target or teach this check to resolve the call.",
                ids.len(),
                ids.join(", ")
            );
        }
    }

    for row in &ledger.producers {
        for entry in &row.reached_by {
            if !entry_set.contains(entry) {
                bail!(
                    "{LEDGER_PATH} row `{}` claims to be reached by `{entry}`, which is not a \
                     completion entry point",
                    row.id
                );
            }
        }
        if row.reached_by.is_empty() && row.reach_evidence != ReachEvidence::Unreachable {
            bail!(
                "{LEDGER_PATH} row `{}` lists no entry point but does not declare \
                 `reach_evidence = \"unreachable\"`; a producer reaches every request, some \
                 request, or none, and which one it is has to be said",
                row.id
            );
        }

        let function = &row.function_name();
        let observed: BTreeSet<String> = discovered
            .entry_direct_calls
            .iter()
            .filter(|(_, calls)| calls.contains(function))
            .map(|(entry, _)| entry.clone())
            .collect();

        match row.reach_evidence {
            ReachEvidence::DirectCall => {
                if observed.is_empty() {
                    bail!(
                        "{LEDGER_PATH} row `{}` claims `reach_evidence = \"direct_call\"` but no \
                         completion entry point calls `{function}` directly; either the call \
                         moved behind the provider seam or the row is stale",
                        row.id
                    );
                }
                let declared: BTreeSet<String> = row.reached_by.iter().cloned().collect();
                if declared != observed {
                    bail!(
                        "{LEDGER_PATH} row `{}` declares `reached_by = [{}]` but the entry points \
                         that call `{function}` directly are [{}].\n\
                         A producer reached by one route and not the other is a live behavior \
                         difference between two shipped completion paths. Update the row and its \
                         route-divergence owner rather than the expectation.",
                        row.id,
                        quoted_list(&row.reached_by),
                        quoted_list(&observed.iter().cloned().collect::<Vec<_>>())
                    );
                }
            }
            ReachEvidence::ProviderSeam => {
                if !observed.is_empty() {
                    bail!(
                        "{LEDGER_PATH} row `{}` claims `reach_evidence = \"provider_seam\"` but \
                         `{function}` is now called directly from [{}]; a row that became \
                         directly reachable must be reconciled against the call site",
                        row.id,
                        quoted_list(&observed.iter().cloned().collect::<Vec<_>>())
                    );
                }
                let declared: BTreeSet<String> = row.reached_by.iter().cloned().collect();
                if declared != entry_set {
                    bail!(
                        "{LEDGER_PATH} row `{}` reaches the client through the provider seam, so \
                         it is reached by every entry point; `reached_by` must list all of [{}]",
                        row.id,
                        quoted_list(&entry_set.iter().cloned().collect::<Vec<_>>())
                    );
                }
            }
            ReachEvidence::Unreachable => {
                if !observed.is_empty() {
                    bail!(
                        "{LEDGER_PATH} row `{}` is recorded unreachable but `{function}` is \
                         called directly from [{}]; a producer that came back into service must \
                         be re-audited, not left recorded as dead",
                        row.id,
                        quoted_list(&observed.iter().cloned().collect::<Vec<_>>())
                    );
                }
                if !row.reached_by.is_empty() {
                    bail!(
                        "{LEDGER_PATH} row `{}` is recorded unreachable but lists `reached_by = \
                         [{}]`",
                        row.id,
                        quoted_list(&row.reached_by)
                    );
                }
            }
        }

        let unreachable = row.reach_evidence == ReachEvidence::Unreachable;
        match (&row.unreachable_reason, unreachable) {
            (None, true) => bail!(
                "{LEDGER_PATH} row `{}` is recorded unreachable but gives no \
                 `unreachable_reason`; a producer no request reaches is either dead code to \
                 delete or a route to restore, and the row has to say which",
                row.id
            ),
            (Some(_), false) => bail!(
                "{LEDGER_PATH} row `{}` records an `unreachable_reason` but is reached by [{}]; \
                 remove the stale field",
                row.id,
                quoted_list(&row.reached_by)
            ),
            (Some(reason), true) if reason.trim().is_empty() => {
                bail!("{LEDGER_PATH} row `{}` has an empty `unreachable_reason`", row.id)
            }
            _ => {}
        }

        // A repeated entry point is a malformed row, and refusing it outright
        // is what keeps the divergence count below honest. Counting the raw
        // list, a row reached by one entry point could list it twice, match
        // `ENTRY_POINTS.len()`, and escape naming a `route_divergence_owner` —
        // hiding exactly the kind of finding the Dancer2 divergence is.
        let mut seen = BTreeSet::new();
        for entry in &row.reached_by {
            if !seen.insert(entry.as_str()) {
                bail!(
                    "{LEDGER_PATH} row `{}` lists `{entry}` twice in `reached_by`; an entry \
                     point reaches a producer or it does not, and a repeated name inflates the \
                     route count until a one-route producer looks like it serves both",
                    row.id
                );
            }
        }

        // An unreachable producer is not a route divergence: it serves no
        // route at all, and its owner is already named by the reason.
        let diverges = !unreachable && seen.len() != ENTRY_POINTS.len();
        let owner = row.route_divergence_owner.as_deref().unwrap_or("");
        let note = row.route_divergence_note.as_deref().unwrap_or("");
        if diverges {
            if !is_issue_ref(owner) {
                bail!(
                    "{LEDGER_PATH} row `{}` is reached by [{}] but not every entry point, and \
                     names no `route_divergence_owner`; an unowned difference between two \
                     shipped completion paths is exactly the state this inventory refuses",
                    row.id,
                    quoted_list(&row.reached_by)
                );
            }
            if note.trim().is_empty() {
                bail!(
                    "{LEDGER_PATH} row `{}` has a route divergence owner but no \
                     `route_divergence_note` saying what a user actually sees",
                    row.id
                );
            }
        } else if !owner.is_empty() || !note.trim().is_empty() {
            bail!(
                "{LEDGER_PATH} row `{}` records a route divergence but is reached by every entry \
                 point; remove the stale divergence fields",
                row.id
            );
        }
    }
    Ok(())
}

impl ProducerRow {
    /// Trailing `function` segment of the row id.
    fn function_name(&self) -> String {
        self.id.rsplit("::").next().unwrap_or(&self.id).to_string()
    }

    /// Leading module segments of the row id.
    fn module_path(&self) -> String {
        match self.id.rfind("::") {
            Some(index) => self.id[..index].to_string(),
            None => String::new(),
        }
    }
}

/// Nothing may append a candidate after merge, rank, and cap have run.
fn validate_no_post_finalizer_append(discovered: &Discovered) -> Result<()> {
    if discovered.post_finalizer_appends.is_empty() {
        return Ok(());
    }
    bail!(
        "candidate append after `{FINALIZER_CALL}` in {}.\n\
         A candidate added after merge, rank, and cap has not been ranked, can duplicate an \
         existing identity, and can push a ranked candidate off the capped page. Contribute it \
         before finalization instead.",
        discovered.post_finalizer_appends.join(", ")
    );
}

fn is_issue_ref(value: &str) -> bool {
    let Some(rest) = value.strip_prefix('#') else {
        return false;
    };
    !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit())
}

fn quoted_list(values: &[String]) -> String {
    values.iter().map(|value| format!("\"{value}\"")).collect::<Vec<_>>().join(", ")
}

// ---------------------------------------------------------------------------
// Projections
// ---------------------------------------------------------------------------

fn class_counts(ledger: &Ledger) -> BTreeMap<&'static str, usize> {
    let mut counts = BTreeMap::new();
    for row in &ledger.producers {
        *counts.entry(row.candidate_class.as_str()).or_insert(0) += 1;
    }
    counts
}

fn sorted_rows(ledger: &Ledger) -> Vec<&ProducerRow> {
    let mut rows: Vec<&ProducerRow> = ledger.producers.iter().collect();
    rows.sort_by(|left, right| {
        left.candidate_class.cmp(&right.candidate_class).then_with(|| left.id.cmp(&right.id))
    });
    rows
}

/// `list` output: producers grouped by candidate class.
pub fn render_list(ledger: &Ledger) -> String {
    let mut out = String::new();
    let mut current: Option<CandidateClass> = None;
    for row in sorted_rows(ledger) {
        if current != Some(row.candidate_class) {
            let _ = writeln!(out, "\n{}", row.candidate_class.as_str());
            current = Some(row.candidate_class);
        }
        let _ = writeln!(
            out,
            "  {}\n    identity={} rank={} completeness={} route={} owner={}",
            row.id,
            row.identity.as_str(),
            row.rank.as_str(),
            row.source_completeness.as_str(),
            row.finalizer_route.as_str(),
            row.migration_owner
        );
    }
    let _ = writeln!(
        out,
        "\n{} producers, {} classes",
        ledger.producers.len(),
        class_counts(ledger).len()
    );
    out
}

/// `explain` output: the packet a cheap agent needs before touching one row.
pub fn render_explain(ledger: &Ledger, discovered: &Discovered, row: &ProducerRow) -> String {
    let file = discovered
        .producers
        .iter()
        .find(|p| p.id == row.id)
        .map(|p| p.file.as_str())
        .unwrap_or("<unknown>");

    let mut out = String::new();
    let _ = writeln!(out, "producer      {}", row.id);
    let _ = writeln!(out, "source        {file}");
    let _ = writeln!(out, "package       {}", row.package);
    let _ = writeln!(out, "module        {}", row.module_path());
    let _ = writeln!(out, "class         {}", row.candidate_class.as_str());
    let _ = writeln!(out, "tier          {}", row.tier.as_str());
    let _ = writeln!(out);
    let _ = writeln!(out, "identity      {}", row.identity.as_str());
    let _ = writeln!(out, "insertion     {}", row.insertion_plan.as_str());
    let _ = writeln!(out, "evidence      {}", row.evidence.as_str());
    let _ = writeln!(out, "rank          {}", row.rank.as_str());
    let _ = writeln!(out, "completeness  {}", row.source_completeness.as_str());
    let _ = writeln!(out, "finalizer     {}", row.finalizer_route.as_str());
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "reached by    {} ({})",
        row.reached_by.join(", "),
        row.reach_evidence.as_str()
    );
    if let Some(owner) = &row.route_divergence_owner {
        let _ = writeln!(out, "divergence    {owner}");
        if let Some(note) = &row.route_divergence_note {
            let _ = writeln!(out, "              {note}");
        }
    }
    let _ = writeln!(out, "owner         {}", row.migration_owner);
    if let Some(reason) = &row.reviewed_reason {
        let _ = writeln!(out, "reviewed      {reason}");
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "do not infer  {}", row.limitations);
    let _ = writeln!(out, "note          {}", row.note);
    let _ = writeln!(out);
    let _ = writeln!(out, "route owner   {}", ledger.route_owner);
    let _ = writeln!(out, "finalizer own {}", ledger.finalizer_owner);
    let _ = writeln!(out, "outcome owner {}", ledger.outcome_owner);
    out
}

fn cell(value: &str) -> String {
    value.replace('|', "\\|")
}

/// The checked-in projection: a reader-facing view of the reconciled ledger.
pub fn render_markdown(ledger: &Ledger, discovered: &Discovered) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "<!-- auto-generated by `cargo xtask completion-candidates graph`; do not edit -->"
    );
    let _ = writeln!(out);
    let _ = writeln!(out, "# Completion candidate producer inventory");
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "Generated from `{LEDGER_PATH}` reconciled against the completion surface's real source. \
         That file is the authority; this page is a projection of it. Edit the ledger and run \
         `cargo xtask completion-candidates graph`."
    );
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "Controlling issue {}. The one live application route is {}, pure merge/rank/cap is {}, \
         and source completeness is {}. This inventory changes no completion behavior.",
        ledger.controlling_issue, ledger.route_owner, ledger.finalizer_owner, ledger.outcome_owner
    );
    let _ = writeln!(out);

    let _ = writeln!(out, "## Source binding");
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "The dispositions below were audited against the shipped (non-test) surface of the \
         files listed here. A change to that shipped surface invalidates the audit and `check` \
         fails until the rows are re-checked; test-only or formatting-only edits do not."
    );
    let _ = writeln!(out);
    let _ = writeln!(out, "- Digest: `{}`", ledger.source_digest);
    let _ = writeln!(out, "- Files ({}):", discovered.source_files.len());
    for file in &discovered.source_files {
        let _ = writeln!(out, "  - `{file}`");
    }
    let _ = writeln!(out);

    let _ = writeln!(out, "## Denominator");
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "A producer is a function that carries candidates: it takes a `&mut Vec<Candidate>` \
         append channel, returns a type containing `Vec<Candidate>`, or returns a named struct \
         or enum carrier holding one — where a candidate is a `CompletionItem` or a \
         `CompletionCandidate`. The `Seam` column says which. A file that constructs candidates \
         without exposing such a function must carry a `construction_only` row naming the \
         producer that owns its output, and a `providers::` module the surface reaches into but \
         does not scan in full must carry a `delegations` row."
    );
    let _ = writeln!(out);
    let _ = writeln!(out, "| Population | Count |");
    let _ = writeln!(out, "| --- | --- |");
    let _ = writeln!(out, "| producers | {} |", ledger.producers.len());
    let _ = writeln!(out, "| candidate classes | {} |", class_counts(ledger).len());
    let _ = writeln!(out, "| construction-only files | {} |", ledger.construction_only.len());
    let _ = writeln!(out, "| delegated modules | {} |", ledger.delegations.len());
    let _ = writeln!(out, "| entry points | {} |", ENTRY_POINTS.len());
    let _ =
        writeln!(out, "| post-finalizer appends | {} |", discovered.post_finalizer_appends.len());
    let _ = writeln!(out);

    let _ = writeln!(out, "## Producers");
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "| Producer | Class | Seam | Tier | Identity | Insertion | Evidence | Rank | \
         Completeness | Finalizer route | Reached by | Owner |"
    );
    let _ =
        writeln!(out, "| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |");
    let seams: BTreeMap<&str, &DiscoveredProducer> =
        discovered.producers.iter().map(|producer| (producer.id.as_str(), producer)).collect();
    for row in sorted_rows(ledger) {
        // `×2` marks one logical producer with two mutually exclusive `cfg`
        // bodies, so a reader does not read it as a duplicated row.
        let seam = match seams.get(row.id.as_str()) {
            Some(producer) if producer.declarations > 1 => {
                format!("{} ×{}", producer.channel.as_str(), producer.declarations)
            }
            Some(producer) => producer.channel.as_str().to_string(),
            None => "unknown".to_string(),
        };
        let _ = writeln!(
            out,
            "| `{}` | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
            cell(&row.id),
            row.candidate_class.as_str(),
            seam,
            row.tier.as_str(),
            row.identity.as_str(),
            row.insertion_plan.as_str(),
            row.evidence.as_str(),
            row.rank.as_str(),
            row.source_completeness.as_str(),
            row.finalizer_route.as_str(),
            cell(&row.reached_by.join(", ")),
            cell(&row.migration_owner)
        );
    }
    let _ = writeln!(out);

    let divergences: Vec<&ProducerRow> = sorted_rows(ledger)
        .into_iter()
        .filter(|row| row.route_divergence_owner.is_some())
        .collect();
    let _ = writeln!(out, "## Route divergences");
    let _ = writeln!(out);
    if divergences.is_empty() {
        let _ = writeln!(
            out,
            "None. Every producer is reached by every shipped completion entry point."
        );
    } else {
        let _ = writeln!(
            out,
            "A producer reached by one shipped entry point and not another is a live difference \
             in what a user is offered, decided by which request path the editor took. Each row \
             below names the issue that converges the routes."
        );
        let _ = writeln!(out);
        let _ = writeln!(out, "| Producer | Reached by | Owner | What a user sees |");
        let _ = writeln!(out, "| --- | --- | --- | --- |");
        for row in divergences {
            let _ = writeln!(
                out,
                "| `{}` | {} | {} | {} |",
                cell(&row.id),
                cell(&row.reached_by.join(", ")),
                cell(row.route_divergence_owner.as_deref().unwrap_or("")),
                cell(row.route_divergence_note.as_deref().unwrap_or(""))
            );
        }
    }
    let _ = writeln!(out);

    let _ = writeln!(out, "## Construction-only files");
    let _ = writeln!(out);
    if ledger.construction_only.is_empty() {
        let _ = writeln!(out, "None.");
    } else {
        let _ = writeln!(out, "| File | Consumed by | Reason |");
        let _ = writeln!(out, "| --- | --- | --- |");
        let mut rows: Vec<&ConstructionOnlyRow> = ledger.construction_only.iter().collect();
        rows.sort_by(|left, right| left.path.cmp(&right.path));
        for row in rows {
            let _ = writeln!(
                out,
                "| `{}` | `{}` | {} |",
                cell(&row.path),
                cell(&row.consumed_by),
                cell(&row.reason)
            );
        }
    }
    let _ = writeln!(out);

    let _ = writeln!(out, "## Delegated modules");
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "`providers::` modules the scanned surface reaches into but does not scan in full. A \
         facade that returned candidates built in an unscanned module would carry a disposition \
         its producer did not, so each one is dispositioned here."
    );
    let _ = writeln!(out);
    if ledger.delegations.is_empty() {
        let _ = writeln!(out, "None. Every referenced provider module is scanned in full.");
    } else {
        let _ = writeln!(out, "| Module | Why it carries no unscanned producer |");
        let _ = writeln!(out, "| --- | --- |");
        let mut rows: Vec<&DelegationRow> = ledger.delegations.iter().collect();
        rows.sort_by(|left, right| left.module.cmp(&right.module));
        for row in rows {
            let _ = writeln!(out, "| `providers::{}` | {} |", cell(&row.module), cell(&row.reason));
        }
    }
    let _ = writeln!(out);

    let _ = writeln!(out, "## Route");
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "Producers are grouped by candidate class and by which entry points reach them, so a \
         class that one shipped path offers and the other does not is visible as a missing edge \
         rather than buried in the table above. Counts are producer rows in that group."
    );
    let _ = writeln!(out);
    let _ = writeln!(out, "```mermaid");
    let _ = writeln!(out, "flowchart LR");
    for entry in ENTRY_POINTS {
        let _ = writeln!(out, "  {}[\"{entry}\"]", node_id(entry));
    }
    let _ = writeln!(out, "  pool([\"shared candidate pool\"])");
    let _ = writeln!(out, "  final[\"{FINALIZER_CALL}\"]");
    let _ = writeln!(out, "  wire([\"LSP CompletionList\"])");

    // One node per (class, reach pattern). Aggregating by class alone would
    // merge a class some entry points reach with one they all reach, which is
    // the single distinction this graph exists to show.
    let mut groups: BTreeMap<(CandidateClass, Vec<String>), usize> = BTreeMap::new();
    let mut unreached: BTreeMap<CandidateClass, usize> = BTreeMap::new();
    for row in sorted_rows(ledger) {
        if row.candidate_class == CandidateClass::Finalizer {
            continue;
        }
        if row.reach_evidence == ReachEvidence::Unreachable {
            *unreached.entry(row.candidate_class).or_insert(0) += 1;
            continue;
        }
        let mut reached = row.reached_by.clone();
        reached.sort();
        *groups.entry((row.candidate_class, reached)).or_insert(0) += 1;
    }

    for ((class, reached), count) in &groups {
        let node = node_id(&format!("{}_{}", class.as_str(), reached.join("_")));
        let _ = writeln!(out, "  {node}[\"{} ×{count}\"]", class.as_str());
        for entry in reached {
            let _ = writeln!(out, "  {} --> {node}", node_id(entry));
        }
        let _ = writeln!(out, "  {node} --> pool");
    }
    let _ = writeln!(out, "  pool --> final");
    let _ = writeln!(out, "  final --> wire");

    if !unreached.is_empty() {
        let _ = writeln!(out, "  subgraph unreached [\"reached by no entry point\"]");
        for (class, count) in &unreached {
            let node = node_id(&format!("unreached_{}", class.as_str()));
            let _ = writeln!(out, "    {node}[\"{} ×{count}\"]", class.as_str());
        }
        let _ = writeln!(out, "  end");
    }
    let _ = writeln!(out, "```");
    let _ = writeln!(out);

    let _ = writeln!(out, "## Reading this inventory");
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "- `reached_by` with `direct_call` evidence is reconciled against the entry-point call \
         site. `provider_seam` evidence is declared: the producer is reached through the \
         provider call, and this task does not prove that edge."
    );
    let _ = writeln!(
        out,
        "- `legacy_unreported` completeness means the producer says nothing about whether it \
         finished. While any reached row is `legacy_unreported`, a `Complete` completion outcome \
         is not earned."
    );
    let _ = writeln!(
        out,
        "- Discovery is syntactic. Its three planes bound one another at function, file and \
         module granularity, but a producer evading all three would not appear. The module \
         header records the exact ceilings, including the post-finalizer control's source-order \
         modelling."
    );
    let _ = writeln!(
        out,
        "- The post-finalizer control covers the straight-line entry body only. Closures, \
         `async` blocks and nested `fn`s are skipped — descending into one armed the finalizer \
         at an uncalled closure's definition and refused correct source — so an append inside a \
         deferred body that *is* invoked is a miss, not a false alarm. Read \"0 post-finalizer \
         appends\" as that bounded claim. #15470 owns the invocation-sensitive model."
    );
    let _ = writeln!(
        out,
        "- Inline completion and `completionItem/resolve` are outside this denominator. Neither \
         contributes to a `textDocument/completion` candidate pool."
    );

    out
}

/// Mermaid-safe node id.
fn node_id(value: &str) -> String {
    let mut out = String::from("n");
    for ch in value.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Proof
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    // A fixture that cannot be built is a broken test, and the fastest way to
    // say so is to fail loudly at the point of breakage. `refuses` likewise
    // panics with the axis it expected, which is the assertion's whole value.
    #![allow(
        clippy::expect_used,
        clippy::panic,
        reason = "test fixtures report their own breakage by panicking"
    )]

    use super::*;
    use std::sync::OnceLock;

    /// The checked-in ledger exactly as it sits on disk, reconciled against the
    /// real tree. Only the two `checked_in_*` tests want this: they are the
    /// controls that prove the committed digest and projection are current, so
    /// for them the committed `source_digest` is the subject, not a
    /// precondition.
    fn checked_in_fixture() -> (Ledger, Discovered) {
        checked_in_fixture_at(&project_root().expect("project root"))
    }

    fn checked_in_fixture_at(root: &Path) -> (Ledger, Discovered) {
        read_fixture(root, &OnceLock::new())
    }

    fn read_fixture(root: &Path, source: &OnceLock<Discovered>) -> (Ledger, Discovered) {
        let ledger = load(root).expect("ledger parses");
        let discovered = source.get_or_init(|| discover(root).expect("discovery runs"));
        (ledger, discovered.clone())
    }

    /// The live fixture for positive controls and digest tests: the checked-in ledger with
    /// `source_digest` rebound to current discovery. Each negative test below
    /// corrupts it in memory along one intended falsifier axis and proves the
    /// validator refuses it for that reason — so a passing `check` means the
    /// axis was actually exercised, not that a synthetic fixture happened to be
    /// well formed.
    ///
    /// The rebinding is what keeps that guarantee true. `validate` checks the
    /// digest before any row-level rule, so a stale committed digest makes it
    /// refuse for the digest reason first and every `refuses` assertion below
    /// fails on the wrong error — 27 falsifiers reporting red while none of
    /// them is exercised. That is strictly worse than a plain red, because the
    /// suite looks like 27 defects and proves nothing. Observed on `main` at
    /// `cc21e16` (#10949); the drift itself is still caught, once and by name,
    /// by `checked_in_ledger_is_current`.
    ///
    /// This widens detection rather than narrowing it: the digest axis keeps
    /// its own dedicated control in `refuses_a_source_change_without_a_re_audit`,
    /// and the row axes become reachable instead of masked.
    fn fixture() -> (Ledger, Discovered) {
        rebound(checked_in_fixture())
    }

    fn mutation_fixture() -> (Ledger, Discovered) {
        // These cases mutate only their own in-memory values. Share one real
        // source scan within this test binary and reload the ledger per case.
        static SOURCE: OnceLock<Discovered> = OnceLock::new();
        rebound(read_fixture(&project_root().expect("project root"), &SOURCE))
    }

    fn rebound((mut ledger, discovered): (Ledger, Discovered)) -> (Ledger, Discovered) {
        ledger.source_digest.clone_from(&discovered.source_digest);
        (ledger, discovered)
    }

    #[test]
    fn mutation_fixtures_isolate_source_and_ledger_edits() -> Result<()> {
        let (mut ledger, mut source) = mutation_fixture();
        let digest = source.source_digest.clone();
        ledger.producers.clear();
        source.producers.clear();
        source.source_digest.clear();

        let (next_ledger, next_source) = mutation_fixture();
        if next_source.source_digest != digest
            || next_source.producers.is_empty()
            || next_ledger.producers.is_empty()
        {
            bail!("mutation escaped its private completion fixture");
        }
        validate(&next_ledger, &next_source)
            .context("next mutation starts from the valid fixture")?;

        // Reuse the exact refusal oracles, including their positive setup.
        let probes: [fn(); 3] = [
            a_glob_provider_import_is_refused,
            refuses_an_append_after_finalization,
            refuses_a_construction_only_row_with_no_reason,
        ];
        for reverse in [false, true] {
            let mut order = probes;
            if reverse {
                order.reverse();
            }
            for probe in order {
                probe();
            }
            let (fresh, observed) = mutation_fixture();
            if observed != next_source {
                bail!("mutation changed the shared completion discovery");
            }
            validate(&fresh, &observed).context("mutation order left a stale fixture")?;
        }
        Ok(())
    }

    #[test]
    fn primed_mutations_cannot_mask_shipped_source_drift() -> Result<()> {
        let (_, baseline) = mutation_fixture();
        let root = project_root()?;
        let original = copy_completion_inputs(&root, &baseline)?;
        let changed = copy_completion_inputs(&root, &baseline)?;
        let path =
            changed.path().join("crates/perl-lsp-rs-core/src/providers/dancer2/completion.rs");
        let mut source = fs::read_to_string(&path)?;
        source.push_str("\nconst COMPLETION_DRIFT_PROBE: u8 = 1;\n");
        fs::write(path, source)?;

        let (ledger, before) = checked_in_fixture_at(original.path());
        validate(&ledger, &before).context("unchanged checkout")?;
        let (stale, after) = checked_in_fixture_at(changed.path());
        if before.source_digest != baseline.source_digest
            || before.source_digest == after.source_digest
            || ledger.source_digest != stale.source_digest
        {
            bail!("the live reader must observe each checkout with its unchanged ledger");
        }
        refuses(&stale, &after, "current source_digest");
        Ok(())
    }

    fn copy_completion_inputs(root: &Path, source: &Discovered) -> Result<tempfile::TempDir> {
        let copy = tempfile::tempdir()?;
        for rel in source.source_files.iter().map(String::as_str).chain([LEDGER_PATH]) {
            let target = copy.path().join(rel);
            let Some(parent) = target.parent() else {
                bail!("missing directory for completion input {rel}");
            };
            fs::create_dir_all(parent)?;
            fs::copy(root.join(rel), target)?;
        }
        // Discovery enumerates tracked inputs. Keep both indexes private to this test.
        for args in [["init", "--quiet"].as_slice(), &["add", "--force", "--", "."]] {
            let status = xtask::git_environment::isolate(Command::new("git"))
                .current_dir(copy.path())
                .args(args)
                .status()?;
            if !status.success() {
                bail!("setting up completion inputs with git {args:?} failed: {status}");
            }
        }
        Ok(copy)
    }

    /// Guards the rebinding above. If someone reverts `fixture` to hand back the
    /// committed digest, this fails immediately and says why, instead of the
    /// whole negative-control suite going quietly unexercised the next time the
    /// completion surface moves.
    #[test]
    fn the_axis_fixture_does_not_depend_on_committed_digest_currency() -> Result<()> {
        let (ledger, discovered) = fixture();
        if ledger.source_digest != discovered.source_digest {
            bail!(
                "the shared fixture must rebind `source_digest` to current discovery; otherwise a \
                 stale committed digest short-circuits `validate` and masks every row-level \
                 falsifier below"
            );
        }
        validate(&ledger, &discovered)
            .context("the shared fixture is valid before any single axis is corrupted")?;
        Ok(())
    }

    fn refuses(ledger: &Ledger, discovered: &Discovered, expected: &str) {
        match validate(ledger, discovered) {
            Ok(()) => panic!("validator accepted a ledger it must refuse: {expected}"),
            Err(error) => {
                let rendered = format!("{error:?}");
                assert!(
                    rendered.contains(expected),
                    "validator refused for the wrong reason.\n  wanted substring: \
                     {expected}\n  got: {rendered}"
                );
            }
        }
    }

    #[test]
    fn checked_in_ledger_is_current() {
        let (ledger, discovered) = checked_in_fixture();
        validate(&ledger, &discovered)
            .expect("checked-in ledger reconciles against current source");
    }

    #[test]
    fn checked_in_projection_is_current() {
        let root = project_root().expect("project root");
        let (ledger, discovered) = checked_in_fixture();
        let generated = render_markdown(&ledger, &discovered);
        let existing = fs::read_to_string(root.join(PROJECTION_PATH)).expect("projection exists");
        assert_eq!(
            normalize_newlines(&existing),
            generated,
            "{PROJECTION_PATH} is stale; run `cargo xtask completion-candidates graph`"
        );
    }

    /// Second generation produces identical bytes. Without this a reviewer
    /// cannot tell a real disposition change from map iteration order.
    #[test]
    fn generation_is_deterministic() {
        let (ledger, discovered) = fixture();
        assert_eq!(render_markdown(&ledger, &discovered), render_markdown(&ledger, &discovered));
        assert_eq!(render_list(&ledger), render_list(&ledger));
    }

    /// `load_sources` returns a cache that is the canonical view shared by every
    /// visitor that consumed the scan list before consolidation. Before the fix
    /// for #15266, four sibling functions each independently walked the file
    /// list, paying ~4 reads and ~3 `syn::parse_file` calls per file. The cache
    /// collapses that to one read and one parse per file, and every visitor
    /// downstream receives the same `syn::File` allocation through the same
    /// `BTreeMap` entry — so identity equality on repeated lookups is what binds
    /// the four siblings to the single source read.
    #[test]
    fn load_sources_caches_every_scanned_file_once() {
        let root = project_root().expect("project root");
        let files = scanned_files(&root).expect("scan");
        let expected = files.len();
        assert!(
            expected > 0,
            "test fixture must contain at least one scanned file; check SCAN_ROOTS against \
             the current tree"
        );

        let loaded = load_sources(&root, &files).expect("load sources");

        assert_eq!(loaded.asts.len(), expected, "the AST cache holds one entry per scanned file");

        // The cache is the same view for every visitor: `loaded.asts[file]`
        // references the canonical entry the four siblings walk, not a
        // duplicate produced by independent reads. Two lookups in a row must
        // hand back the same `syn::File` allocation — that is the proof that
        // a visitor did not re-parse from scratch.
        for file in &files {
            let first = loaded.asts.get(file).unwrap_or_else(|| panic!("AST cache misses {file}"));
            let second = loaded.asts.get(file).expect("AST cache stable across repeat lookups");
            assert_eq!(
                std::ptr::from_ref(first),
                std::ptr::from_ref(second),
                "the AST for {file} must be the same allocation on every lookup; if a visitor \
                 began re-parsing the source, this identity check would fail"
            );
        }
    }

    /// Every scan root still matches tracked source, one root at a time.
    ///
    /// `scanned_files` filters tracked paths by `SCAN_ROOTS` prefix and refuses
    /// only when *every* root matches nothing. So a single renamed or deleted
    /// root is silent: it contributes no files, the denominator shrinks, and
    /// `check` still reports a green tree — while the producers that used to
    /// live there stop being inventoried. That is the quiet form of the
    /// untracked-file bypass, and `discovery_finds_the_live_surface` does not
    /// catch it, because five of six roots still clear the floor of 40.
    ///
    /// Six roots and one rename is the realistic failure, not six roots and six
    /// renames, so the assertion is per-root rather than on the total.
    #[test]
    fn every_scan_root_still_matches_tracked_source() {
        let root = project_root().expect("project root");
        let tracked = tracked_files(&root).expect("git ls-files runs");
        let rust: Vec<&String> = tracked.iter().filter(|path| path.ends_with(".rs")).collect();

        for scope in SCAN_ROOTS {
            assert!(
                rust.iter().any(|path| path.starts_with(scope) || *path == scope),
                "scan root `{scope}` matches no tracked Rust file. It was renamed, moved or \
                 deleted, so the inventory silently stopped covering it: discovery only refuses \
                 when every root matches nothing. Update SCAN_ROOTS and re-audit the rows that \
                 lived there."
            );
        }

        // A test-surface exclusion that names a path no longer present is dead
        // configuration reading as a deliberate exemption.
        for excluded in TEST_SURFACE_FILES {
            assert!(
                tracked.iter().any(|path| path == excluded),
                "TEST_SURFACE_FILES names `{excluded}`, which is not tracked. The exclusion is \
                 stale: either the file moved, in which case its replacement is now inside the \
                 denominator as product source, or it is gone and the entry should be removed."
            );
            assert!(
                SCAN_ROOTS.iter().any(|scope| excluded.starts_with(scope) || excluded == scope),
                "TEST_SURFACE_FILES names `{excluded}`, which lies outside every scan root. \
                 Excluding a file discovery would never have read hides nothing and suggests \
                 the roots moved out from under it."
            );
        }
    }

    /// An external `#[cfg(test)] mod` is parsed as a separate file by the
    /// source scan, which cannot see the gating attribute on its parent. Keep
    /// those proof-only files out of the production producer denominator.
    #[test]
    fn completion_test_modules_are_excluded_from_product_scan() -> Result<()> {
        let root = project_root()?;
        let parent = "crates/perl-lsp-rs-core/src/providers/completion/completion.rs";
        let source =
            fs::read_to_string(root.join(parent)).context("read completion module source")?;
        let parsed = syn::parse_file(&source).context("parse completion module source")?;
        let tracked = tracked_files(&root).context("list tracked source files")?;
        let scanned = scanned_files(&root).context("discover completion product source")?;
        color_eyre::eyre::ensure!(
            scanned.iter().any(|path| path == parent),
            "product completion module `{parent}` must stay scanned"
        );
        let mut gated_modules = BTreeSet::new();

        for item in parsed.items {
            let syn::Item::Mod(module) = item else { continue };
            if !has_cfg_test(&module.attrs) || module.content.is_some() {
                continue;
            }
            let file = format!(
                "crates/perl-lsp-rs-core/src/providers/completion/completion/{}.rs",
                module.ident
            );
            gated_modules.insert(file.clone());
            color_eyre::eyre::ensure!(
                tracked.contains(&file),
                "test module `{file}` must be tracked"
            );
            color_eyre::eyre::ensure!(
                TEST_SURFACE_FILES.contains(&file.as_str()),
                "test module `{file}` would be counted as product source"
            );
            color_eyre::eyre::ensure!(
                !scanned.contains(&file),
                "test module `{file}` entered the product source digest"
            );
        }
        let excluded: BTreeSet<String> =
            TEST_SURFACE_FILES.iter().map(|path| (*path).to_string()).collect();
        color_eyre::eyre::ensure!(
            excluded == gated_modules,
            "every excluded source file must still be an external #[cfg(test)] completion module; excluded: {excluded:?}; gated: {gated_modules:?}"
        );
        Ok(())
    }

    /// Discovery is not vacuous. A denominator that quietly became empty would
    /// make every other assertion here pass while proving nothing.
    #[test]
    fn discovery_finds_the_live_surface() {
        let (_, discovered) = fixture();
        assert!(
            discovered.producers.len() >= 40,
            "discovery found only {} producers; the scan roots or the append-channel \
             predicate have stopped matching the completion surface",
            discovered.producers.len()
        );
        for entry in ENTRY_POINTS {
            let calls = discovered
                .entry_direct_calls
                .get(*entry)
                .unwrap_or_else(|| panic!("no direct calls collected for {entry}"));
            assert!(
                calls.contains(FINALIZER_CALL),
                "{entry} no longer calls {FINALIZER_CALL}; the post-finalizer control has \
                 nothing to anchor to"
            );
        }
    }

    /// The finding this inventory exists to make legible: one shipped entry
    /// point offers Dancer2 keywords and the other does not.
    #[test]
    fn dancer2_route_divergence_is_observed_in_source() {
        let (_, discovered) = fixture();
        let ordinary = &discovered.entry_direct_calls["handle_completion"];
        let cancellable = &discovered.entry_direct_calls["handle_completion_cancellable"];
        assert!(
            !ordinary.contains("add_dancer2_keyword_completions"),
            "handle_completion now calls add_dancer2_keyword_completions; the routes may have \
             converged, which is #10229's outcome — update the ledger row rather than this test"
        );
        assert!(
            cancellable.contains("add_dancer2_keyword_completions"),
            "handle_completion_cancellable no longer calls add_dancer2_keyword_completions"
        );
    }

    #[test]
    fn refuses_a_producer_with_no_row() {
        let (mut ledger, discovered) = mutation_fixture();
        let removed = ledger.producers.remove(0);
        refuses(&ledger, &discovered, &format!("`{}`", removed.id));
        refuses(&ledger, &discovered, "has no row for it");
    }

    #[test]
    fn refuses_a_row_naming_a_producer_the_source_dropped() {
        let (mut ledger, discovered) = mutation_fixture();
        let mut ghost = ledger.producers[0].clone();
        ghost.id = format!("{}::ghost_producer", CORE_TEST_MODULE);
        ledger.producers.push(ghost);
        refuses(&ledger, &discovered, "no scanned source declares it");
    }

    #[test]
    fn refuses_a_duplicate_producer_row() {
        let (mut ledger, discovered) = mutation_fixture();
        let duplicate = ledger.producers[0].clone();
        ledger.producers.push(duplicate);
        refuses(&ledger, &discovered, "duplicate producer id");
    }

    #[test]
    fn refuses_a_source_change_without_a_re_audit() {
        let (mut ledger, discovered) = fixture();
        ledger.source_digest =
            "sha256:0000000000000000000000000000000000000000000000000000000000000000".to_string();
        refuses(&ledger, &discovered, "changed since the inventory was audited");
    }

    #[test]
    fn refuses_a_controller_as_implementation_owner() {
        let (mut ledger, discovered) = mutation_fixture();
        ledger.producers[0].migration_owner = "#8969".to_string();
        refuses(&ledger, &discovered, "as its migration owner");
    }

    #[test]
    fn refuses_a_row_with_no_owner() {
        let (mut ledger, discovered) = mutation_fixture();
        ledger.producers[0].migration_owner = "the completion team".to_string();
        refuses(&ledger, &discovered, "must name a `migration_owner` issue");
    }

    #[test]
    fn refuses_permanent_compatibility_without_a_reviewed_reason() {
        let (mut ledger, discovered) = mutation_fixture();
        let row = row_mut(&mut ledger, |row| row.rank == RankDisposition::CompatibilityWithExit);
        row.rank = RankDisposition::CompatibilityPermanentReviewed;
        refuses(&ledger, &discovered, "records no `reviewed_reason`");
    }

    #[test]
    fn refuses_a_producer_outside_the_shared_finalizer() {
        let (mut ledger, discovered) = mutation_fixture();
        let row = row_mut(&mut ledger, |row| {
            row.finalizer_route == FinalizerRoute::CompatibilityAdapterBeforeSharedFinalizer
        });
        row.finalizer_route = FinalizerRoute::OutsideFinalizerForbidden;
        refuses(&ledger, &discovered, "outside the shared finalizer");
    }

    #[test]
    fn refuses_an_unidentified_candidate() {
        let (mut ledger, discovered) = mutation_fixture();
        ledger.producers[0].identity = IdentityDisposition::UnidentifiedForbidden;
        refuses(&ledger, &discovered, "cannot reach merge");
    }

    #[test]
    fn refuses_an_edit_with_no_owner() {
        let (mut ledger, discovered) = mutation_fixture();
        ledger.producers[0].insertion_plan = InsertionDisposition::ConflictingOrUnowned;
        refuses(&ledger, &discovered, "an edit with no owner");
    }

    #[test]
    fn refuses_unestablished_evidence() {
        let (mut ledger, discovered) = mutation_fixture();
        ledger.producers[0].evidence = EvidenceDisposition::UnknownForbidden;
        refuses(&ledger, &discovered, "unestablished evidence");
    }

    #[test]
    fn refuses_unclassified_rank() {
        let (mut ledger, discovered) = mutation_fixture();
        ledger.producers[0].rank = RankDisposition::UnclassifiedForbidden;
        refuses(&ledger, &discovered, "rank behavior must be classified");
    }

    /// `CompletenessDisposition` deliberately has no `Forbidden*` variant and no
    /// `forbidden()` gate in `validate_dispositions` (see the enum's doc comment
    /// and `#16085`). Every declared variant is a legitimate producer state,
    /// including `LegacyUnreported`, which is the documented default for every
    /// unmigrated row. `EnumIter` makes the walk derive from the enum itself, so
    /// adding a variant automatically extends this acceptance control.
    #[test]
    fn deliberately_accepts_every_completeness_variant() -> Result<()> {
        use strum::IntoEnumIterator;

        for variant in CompletenessDisposition::iter() {
            let (mut ledger, discovered) = fixture();
            let row = row_mut(&mut ledger, |row| {
                // Reach a row the validator exercises end-to-end. The router and
                // finalizer rows are accepted by every other axis; any producer
                // row whose other dispositions are valid will do.
                !matches!(row.candidate_class, CandidateClass::Router | CandidateClass::Finalizer)
            });
            row.source_completeness = variant;
            validate(&ledger, &discovered).with_context(|| {
                format!(
                    "validator refused `CompletenessDisposition::{}` even though #16085 records \
                     the absence of a forbidden() gate as a deliberate decision",
                    variant.as_str()
                )
            })?;
        }
        Ok(())
    }

    /// A workspace or method candidate has a real entity behind it, so calling
    /// it server-authored metadata is how a label becomes "identity".
    #[test]
    fn refuses_stable_metadata_identity_for_a_resolved_candidate() {
        let (mut ledger, discovered) = mutation_fixture();
        let row =
            row_mut(&mut ledger, |row| row.candidate_class == CandidateClass::WorkspaceSymbol);
        row.identity = IdentityDisposition::StableMetadataCandidate;
        refuses(&ledger, &discovered, "reserved for server-authored catalogues");
    }

    /// The route control. Claiming both paths reach a producer that only one
    /// path calls is exactly the drift this inventory refuses to normalize.
    #[test]
    fn refuses_a_declared_reach_the_call_site_contradicts() {
        let (mut ledger, discovered) = mutation_fixture();
        let row = row_mut(&mut ledger, |row| row.id.ends_with("add_dancer2_keyword_completions"));
        row.reached_by = ENTRY_POINTS.iter().map(|e| (*e).to_string()).collect();
        row.route_divergence_owner = None;
        row.route_divergence_note = None;
        refuses(&ledger, &discovered, "but the entry points that call");
    }

    #[test]
    fn refuses_an_unowned_route_divergence() {
        let (mut ledger, discovered) = mutation_fixture();
        let row = row_mut(&mut ledger, |row| row.id.ends_with("add_dancer2_keyword_completions"));
        row.route_divergence_owner = None;
        row.route_divergence_note = None;
        refuses(&ledger, &discovered, "names no `route_divergence_owner`");
    }

    #[test]
    fn refuses_a_provider_seam_row_that_drops_an_entry_point() {
        let (mut ledger, discovered) = mutation_fixture();
        let row = row_mut(&mut ledger, |row| row.reach_evidence == ReachEvidence::ProviderSeam);
        row.reached_by = vec!["handle_completion".to_string()];
        refuses(&ledger, &discovered, "must list all of");
    }

    #[test]
    fn refuses_an_unreachable_row_with_no_reason() {
        let (mut ledger, discovered) = mutation_fixture();
        let row = row_mut(&mut ledger, |row| row.reach_evidence == ReachEvidence::Unreachable);
        row.unreachable_reason = None;
        refuses(&ledger, &discovered, "gives no `unreachable_reason`");
    }

    #[test]
    fn refuses_a_dead_row_that_came_back_into_service() {
        let (mut ledger, discovered) = mutation_fixture();
        let row = row_mut(&mut ledger, |row| {
            row.id.ends_with("CompletionProvider::get_completions_with_path")
                && !row.id.ends_with("cancellable")
        });
        row.reach_evidence = ReachEvidence::Unreachable;
        row.reached_by.clear();
        row.route_divergence_owner = None;
        row.route_divergence_note = None;
        row.unreachable_reason = Some("stale".to_string());
        refuses(&ledger, &discovered, "recorded unreachable but");
    }

    #[test]
    fn refuses_a_construction_only_row_for_a_file_that_produces() {
        let (mut ledger, discovered) = mutation_fixture();
        let producing = discovered
            .producer_files
            .iter()
            .find(|file| discovered.construction_files.contains(*file))
            .expect("a producer file that also constructs candidates")
            .clone();
        ledger.construction_only.push(ConstructionOnlyRow {
            path: producing,
            reason: "spurious".to_string(),
            consumed_by: ledger.producers[0].id.clone(),
        });
        refuses(&ledger, &discovered, "needs a producer row instead");
    }

    /// The delegation plane. A producer the scanned tree hands off to is
    /// invisible to the other two planes, which is how the htmx and
    /// file-completion producers stayed out of the first ledger.
    #[test]
    fn refuses_an_undeclared_delegated_module() {
        let (mut ledger, discovered) = mutation_fixture();
        ledger.delegations.retain(|row| row.module != "dancer2");
        refuses(&ledger, &discovered, "has no `[[delegations]]` row");
    }

    #[test]
    fn refuses_a_delegation_row_for_a_scanned_module() {
        let (mut ledger, discovered) = mutation_fixture();
        ledger
            .delegations
            .push(DelegationRow { module: "htmx".to_string(), reason: "stale".to_string() });
        refuses(&ledger, &discovered, "now fully scanned");
    }

    #[test]
    fn refuses_a_delegation_row_nothing_reaches() {
        let (mut ledger, discovered) = mutation_fixture();
        ledger.delegations.push(DelegationRow {
            module: "nonexistent_module".to_string(),
            reason: "stale".to_string(),
        });
        refuses(&ledger, &discovered, "reaches into it any more");
    }

    /// A scan root naming one file does not cover the module around it.
    #[test]
    fn a_single_file_scan_root_does_not_cover_its_module() {
        assert!(module_is_fully_scanned("htmx"), "a directory root covers its module");
        assert!(module_is_fully_scanned("file_completion"));
        assert!(
            !module_is_fully_scanned("dancer2"),
            "only dancer2/completion.rs is scanned, so the module is not covered"
        );
        assert!(!module_is_fully_scanned("testing"));
    }

    /// The producers Devin's review found outside the original scan roots.
    /// They reach the client through an inventoried facade, so a regression
    /// here would restore exactly the hole that review closed.
    #[test]
    fn delegated_producers_are_in_the_denominator() {
        let (ledger, discovered) = fixture();
        for id in [
            "perl_lsp_rs_core::providers::file_completion::complete_file_paths",
            "perl_lsp_rs_core::providers::htmx::complete_header_names",
        ] {
            assert!(
                discovered.producers.iter().any(|producer| producer.id == id),
                "discovery lost the delegated producer `{id}`"
            );
            assert!(
                ledger.producers.iter().any(|row| row.id == id),
                "the ledger lost the delegated producer `{id}`"
            );
        }
    }

    /// A producer need not return a bare vector. The shared finalizer returns
    /// `CompletionFinalization`, and a signature-only scan missed it.
    #[test]
    fn named_candidate_carriers_are_producers() {
        let file: syn::File = syn::parse_quote! {
            pub struct Finalization {
                pub candidates: Vec<CompletionCandidate>,
                pub capped: bool,
            }
            pub struct Unrelated {
                pub names: Vec<String>,
            }
        };
        let mut containers = Vec::new();
        let mut visitor = CarrierVisitor { containers: &mut containers };
        visitor.visit_file(&file);
        let carriers = resolve_carriers(&containers);
        assert!(carriers.contains("Finalization"), "a struct holding the page is a carrier");
        assert!(!carriers.contains("Unrelated"), "an unrelated vector must not widen the scan");

        let returns_carrier: syn::ItemFn = syn::parse_quote! {
            fn finalize() -> Finalization { unimplemented!() }
        };
        let mut seam = SeamVisitor::new(PROBE_FILE, &carriers);
        seam.visit_file(&syn::parse_quote! { fn finalize() -> Finalization { unimplemented!() } });
        assert_eq!(seam.producers.len(), 1, "returning a carrier is a candidate return");
        let _ = returns_carrier;
    }

    /// The live seams this fix recovered. Both participate in the shared
    /// finalization path and had no row before.
    #[test]
    fn the_named_carrier_finalizers_are_inventoried() {
        let (ledger, discovered) = fixture();
        for id in [
            "perl_lsp_rs_core::providers::completion_item::finalize_completion_candidates",
            "perl_lsp_rs_core::providers::completion_item::candidate::finalize_completion_candidates",
        ] {
            assert!(discovered.producers.iter().any(|p| p.id == id), "discovery lost `{id}`");
            assert!(ledger.producers.iter().any(|row| row.id == id), "the ledger lost `{id}`");
        }
    }

    /// Two traits of the same name in different modules are different traits.
    #[test]
    fn producer_ids_keep_the_whole_trait_path() {
        let file: syn::File = syn::parse_quote! {
            impl a::Producer for Shared {
                fn add(&self, completions: &mut Vec<CompletionItem>) {}
            }
            impl b::Producer for Shared {
                fn add(&self, completions: &mut Vec<CompletionItem>) {}
            }
        };
        let carriers = BTreeSet::new();
        let mut visitor = SeamVisitor::new(PROBE_FILE, &carriers);
        visitor.visit_file(&file);
        let merged = merge_declarations(visitor.producers).expect("distinct trait paths");
        assert_eq!(
            merged.len(),
            2,
            "same-named traits from different modules fused: {:?}",
            merged.iter().map(|p| &p.id).collect::<Vec<_>>()
        );
    }

    /// A by-value producer call after finalization adds unranked candidates
    /// without any mutating method or `&mut` borrow appearing on the line.
    #[test]
    fn a_producer_called_after_finalization_is_an_append() {
        let producers = BTreeSet::from(["add_late_completions".to_string()]);
        let smuggled: syn::ItemFn = syn::parse_quote! {
            fn entry() {
                let (completions, is_incomplete) = sort_and_cap_completions(completions, cap);
                let completions = add_late_completions(completions);
            }
        };
        let mut visitor = EntryBodyVisitor::new(&producers);
        visitor.visit_block(&smuggled.block);
        assert!(
            visitor.appended_after_finalizer,
            "a by-value producer call after the finalizer went undetected"
        );

        // Before the finalizer the same call is ordinary contribution.
        let ordinary: syn::ItemFn = syn::parse_quote! {
            fn entry() {
                let completions = add_late_completions(completions);
                let (completions, is_incomplete) = sort_and_cap_completions(completions, cap);
            }
        };
        let mut visitor = EntryBodyVisitor::new(&producers);
        visitor.visit_block(&ordinary.block);
        assert!(!visitor.appended_after_finalizer, "contribution before the finalizer is normal");
    }

    /// Grouped and renamed imports have no `providers::<ident>` substring, so
    /// a textual scan of the delegation plane would miss exactly the hand-off
    /// the plane exists to catch.
    #[test]
    fn provider_references_survive_every_import_shape() {
        let file: syn::File = syn::parse_quote! {
            use crate::providers::{file_completion, htmx};
            use crate::providers::dancer2::completion as dancer_completion;
            use perl_lsp_rs_core::providers::testing::Resolver;
            fn call() {
                let _ = crate::providers::inline_completion::something();
            }
        };
        let mut modules = BTreeSet::new();
        let mut visitor = ProviderReferenceVisitor {
            modules: &mut modules,
            scopes: vec![BTreeSet::new()],
            module: String::new(),
        };
        visitor.visit_file(&file);
        for expected in ["file_completion", "htmx", "dancer2", "testing", "inline_completion"] {
            assert!(
                modules.contains(expected),
                "the delegation plane lost `providers::{expected}`; found {modules:?}"
            );
        }
    }

    /// Two types whose paths differ only before the last segment are two
    /// types, and each may carry a method of the same name in one file.
    #[test]
    fn producer_ids_keep_the_whole_self_type_path() {
        let file: syn::File = syn::parse_quote! {
            impl a::Shared {
                fn add(&self, completions: &mut Vec<CompletionItem>) {}
            }
            impl b::Shared {
                fn add(&self, completions: &mut Vec<CompletionItem>) {}
            }
        };
        let carriers = BTreeSet::new();
        let mut visitor = SeamVisitor::new(PROBE_FILE, &carriers);
        visitor.visit_file(&file);
        let merged = merge_declarations(visitor.producers).expect("distinct self-type paths");
        assert_eq!(
            merged.len(),
            2,
            "same-terminal-name types fused: {:?}",
            merged.iter().map(|p| &p.id).collect::<Vec<_>>()
        );
    }

    /// Wrapping the page and appending through the wrapper's field reaches the
    /// client exactly as a direct push would.
    #[test]
    fn an_append_through_a_wrapper_field_is_detected() {
        let no_producers = BTreeSet::new();
        let wrapped: syn::ItemFn = syn::parse_quote! {
            fn entry() {
                let (completions, is_incomplete) = sort_and_cap_completions(completions, cap);
                let mut page = Page { items: completions };
                page.items.push(sneaky());
            }
        };
        let mut visitor = EntryBodyVisitor::new(&no_producers);
        visitor.visit_block(&wrapped.block);
        assert!(
            visitor.appended_after_finalizer,
            "an append through a wrapper field went undetected"
        );

        let tuple_wrapped: syn::ItemFn = syn::parse_quote! {
            fn entry() {
                let (completions, is_incomplete) = sort_and_cap_completions(completions, cap);
                let mut page = (completions, is_incomplete);
                page.0.push(sneaky());
            }
        };
        let mut visitor = EntryBodyVisitor::new(&no_producers);
        visitor.visit_block(&tuple_wrapped.block);
        assert!(visitor.appended_after_finalizer, "a tuple-field append went undetected");
    }

    /// Reconstruction backstop: no append method, no `&mut`, no producer call
    /// — but a candidate has to be built before it can be added.
    #[test]
    fn constructing_a_candidate_after_finalization_is_an_append() {
        let no_producers = BTreeSet::new();
        let rebuilt: syn::ItemFn = syn::parse_quote! {
            fn entry() {
                let (completions, is_incomplete) = sort_and_cap_completions(completions, cap);
                let completions: Vec<CompletionItem> = completions
                    .into_iter()
                    .chain(std::iter::once(CompletionItem { label: "sneaky".into() }))
                    .collect();
            }
        };
        let mut visitor = EntryBodyVisitor::new(&no_producers);
        visitor.visit_block(&rebuilt.block);
        assert!(
            visitor.appended_after_finalizer,
            "a candidate rebuilt into the page after the finalizer went undetected"
        );

        // Before the finalizer, constructing a candidate is the normal thing
        // an entry point does.
        let ordinary: syn::ItemFn = syn::parse_quote! {
            fn entry() {
                let mut completions = vec![CompletionItem { label: "ok".into() }];
                let (completions, is_incomplete) = sort_and_cap_completions(completions, cap);
            }
        };
        let mut visitor = EntryBodyVisitor::new(&no_producers);
        visitor.visit_block(&ordinary.block);
        assert!(!visitor.appended_after_finalizer, "construction before the finalizer is normal");
    }

    /// The provider dispatch returns `CompletionFlow`, whose `Return` variant
    /// holds the page, so enums carry candidates as well as structs.
    #[test]
    fn enum_variants_are_candidate_carriers() {
        let file: syn::File = syn::parse_quote! {
            enum Flow {
                SortAndReturn,
                Return(Vec<CompletionItem>),
                Cancelled,
            }
            enum Unrelated {
                Text(String),
            }
        };
        let mut containers = Vec::new();
        let mut visitor = CarrierVisitor { containers: &mut containers };
        visitor.visit_file(&file);
        let carriers = resolve_carriers(&containers);
        assert!(carriers.contains("Flow"), "an enum variant holding the page is a carrier");
        assert!(!carriers.contains("Unrelated"), "an unrelated enum must not widen the scan");
    }

    /// Arguments are evaluated before the call they belong to, so a candidate
    /// literal handed *to* the finalizer is not a post-finalizer construction.
    /// Without this the control would reject a legitimate entry point.
    #[test]
    fn a_candidate_in_the_finalizer_call_is_not_post_finalizer() {
        let no_producers = BTreeSet::new();
        let inline: syn::ItemFn = syn::parse_quote! {
            fn entry() {
                let (completions, is_incomplete) =
                    sort_and_cap_completions(vec![CompletionItem { label: "ok".into() }], cap);
            }
        };
        let mut visitor = EntryBodyVisitor::new(&no_producers);
        visitor.visit_block(&inline.block);
        assert!(
            !visitor.appended_after_finalizer,
            "a candidate passed into the finalizer was reported as added after it"
        );

        // The same literal after the call must still be refused.
        let after: syn::ItemFn = syn::parse_quote! {
            fn entry() {
                let (completions, is_incomplete) =
                    sort_and_cap_completions(vec![CompletionItem { label: "ok".into() }], cap);
                let extra = CompletionItem { label: "sneaky".into() };
            }
        };
        let mut visitor = EntryBodyVisitor::new(&no_producers);
        visitor.visit_block(&after.block);
        assert!(visitor.appended_after_finalizer, "a literal after the finalizer must be refused");
    }

    /// A glob makes every sibling provider reachable by a bare name this scan
    /// cannot resolve, so the delegation plane cannot answer its own question.
    #[test]
    fn a_glob_provider_import_is_refused() {
        let file: syn::File = syn::parse_quote! {
            use crate::providers::*;
        };
        let mut modules = BTreeSet::new();
        let mut visitor = ProviderReferenceVisitor {
            modules: &mut modules,
            scopes: vec![BTreeSet::new()],
            module: String::new(),
        };
        visitor.visit_file(&file);
        assert!(
            modules.contains(GLOB_PROVIDER_IMPORT),
            "a provider glob must record the sentinel that refuses the ledger"
        );
        assert!(
            !module_is_fully_scanned(GLOB_PROVIDER_IMPORT),
            "no scan root may satisfy the glob sentinel"
        );

        let (mut ledger, mut discovered) = mutation_fixture();
        discovered.provider_references.insert(
            GLOB_PROVIDER_IMPORT.to_string(),
            BTreeSet::from(["crates/perl-lsp-rs-core/src/providers/completion/mod.rs".to_string()]),
        );
        // Even a delegation row naming it must not rescue the glob.
        ledger.delegations.push(DelegationRow {
            module: GLOB_PROVIDER_IMPORT.to_string(),
            reason: "attempted escape".to_string(),
        });
        refuses(&ledger, &discovered, "glob-imports `providers::*`");
    }

    /// Two sibling inline modules may each define a producer of the same name.
    #[test]
    fn inline_modules_keep_producer_identities_apart() {
        let file: syn::File = syn::parse_quote! {
            mod left {
                pub fn add(completions: &mut Vec<CompletionItem>) {}
            }
            mod right {
                pub fn add(completions: &mut Vec<CompletionItem>) {}
            }
        };
        let carriers = BTreeSet::new();
        let mut visitor = SeamVisitor::new(PROBE_FILE, &carriers);
        visitor.visit_file(&file);
        let merged = merge_declarations(visitor.producers).expect("distinct inline module paths");
        assert_eq!(
            merged.len(),
            2,
            "sibling inline modules fused: {:?}",
            merged.iter().map(|p| &p.id).collect::<Vec<_>>()
        );
        assert!(
            merged.iter().any(|p| p.id.contains("::left::add")),
            "the inline module name must appear in the id: {:?}",
            merged.iter().map(|p| &p.id).collect::<Vec<_>>()
        );
    }

    /// Growing the finalized page is an append however it is spelled.
    #[test]
    fn resize_after_finalization_is_an_append() {
        for method in ["resize", "resize_with", "append", "insert", "splice"] {
            let source = format!(
                "fn entry() {{
                    let (completions, is_incomplete) = sort_and_cap_completions(completions, cap);
                    completions.{method}(extra);
                }}"
            );
            let parsed: syn::ItemFn = syn::parse_str(&source).expect("fixture parses");
            let no_producers = BTreeSet::new();
            let mut visitor = EntryBodyVisitor::new(&no_producers);
            visitor.visit_block(&parsed.block);
            assert!(
                visitor.appended_after_finalizer,
                "`{method}` after the finalizer went undetected"
            );
        }
    }

    #[test]
    fn refuses_an_empty_limitations_field() {
        let (mut ledger, discovered) = mutation_fixture();
        ledger.producers[0].limitations = "   ".to_string();
        refuses(&ledger, &discovered, "records no `limitations`");
    }

    /// The post-finalizer control fires on a mutated discovery rather than a
    /// mutated ledger: the hazard is in source, not in the authored rows.
    #[test]
    fn refuses_an_append_after_finalization() {
        let (_, mut discovered) = mutation_fixture();
        discovered.post_finalizer_appends.push("handle_completion".to_string());
        let error = match validate_no_post_finalizer_append(&discovered) {
            Ok(()) => panic!("post-finalizer append was not refused"),
            Err(error) => format!("{error:?}"),
        };
        assert!(error.contains("has not been ranked"), "unexpected message: {error}");
    }

    /// The append-channel predicate is what makes the denominator mechanical,
    /// so it is proven directly rather than only through the ledger.
    #[test]
    fn stderr_diagnostic_is_bounded_and_meaningful() {
        assert_eq!(first_stderr_line(b""), "");
        assert_eq!(first_stderr_line(b"\n\n   \n"), "");
        assert_eq!(
            first_stderr_line(b"\nfatal: not a git repository\nsecond line\n"),
            ": fatal: not a git repository",
            "the first meaningful line is the cause; later lines are noise"
        );
        let long = vec![b'x'; MAX_STDERR_DIAGNOSTIC * 4];
        let bounded = first_stderr_line(&long);
        assert!(
            bounded.chars().count() <= MAX_STDERR_DIAGNOSTIC + 3,
            "a child that floods stderr must not flood the error message: {} chars",
            bounded.chars().count()
        );
        assert!(bounded.ends_with('\u{2026}'), "truncation must be visible: {bounded}");
    }

    /// Two trait impls can share a method name on one type, and an
    /// unqualified id would let the second silently join the first row's
    /// declaration count instead of needing a disposition of its own.
    #[test]
    fn trait_impl_producers_do_not_share_one_id() {
        let file: syn::File = syn::parse_quote! {
            impl ProducerA for Shared {
                fn add(&self, completions: &mut Vec<CompletionItem>) {}
            }
            impl ProducerB for Shared {
                fn add(&self, completions: &mut Vec<CompletionItem>) {}
            }
        };
        let carriers = BTreeSet::new();
        let mut visitor = SeamVisitor::new(PROBE_FILE, &carriers);
        visitor.visit_file(&file);
        assert_eq!(visitor.producers.len(), 2, "both trait methods are producers");

        let merged = merge_declarations(visitor.producers).expect("distinct ids do not collide");
        assert_eq!(
            merged.len(),
            2,
            "two trait impls collapsed into one row: {:?}",
            merged.iter().map(|p| &p.id).collect::<Vec<_>>()
        );
        for producer in &merged {
            assert_eq!(producer.declarations, 1, "neither row is a cfg-arm pair");
            assert!(
                producer.id.contains(" as "),
                "trait impl id must name the trait: {}",
                producer.id
            );
        }
    }

    /// The genuine `cfg` arm pair must still collapse: it is one producer with
    /// one disposition, and splitting it would demand two rows for one seam.
    #[test]
    fn cfg_arms_of_one_producer_stay_one_row() {
        let file: syn::File = syn::parse_quote! {
            impl Provider {
                #[cfg(not(target_arch = "wasm32"))]
                fn add(&self, completions: &mut Vec<CompletionItem>) {}
                #[cfg(target_arch = "wasm32")]
                fn add(&self, completions: &mut Vec<CompletionItem>) {}
            }
        };
        let carriers = BTreeSet::new();
        let mut visitor = SeamVisitor::new(PROBE_FILE, &carriers);
        visitor.visit_file(&file);
        let merged = merge_declarations(visitor.producers).expect("same-file cfg arms merge");
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].declarations, 2);
    }

    /// `all(test, ..)` compiles only under test; `any(test, ..)` and
    /// `not(test)` both ship, so only the first is proof rather than product.
    #[test]
    fn cfg_test_detection_follows_predicate_meaning() {
        let only_under_test: syn::ItemFn = syn::parse_quote! {
            #[cfg(all(test, feature = "wasm"))]
            fn f(completions: &mut Vec<CompletionItem>) {}
        };
        assert!(has_cfg_test(&only_under_test.attrs), "all(test, ..) is test-only");

        let nested: syn::ItemFn = syn::parse_quote! {
            #[cfg(all(feature = "wasm", all(test)))]
            fn f(completions: &mut Vec<CompletionItem>) {}
        };
        assert!(has_cfg_test(&nested.attrs), "nested all(..) is still test-only");

        let also_ships: syn::ItemFn = syn::parse_quote! {
            #[cfg(any(test, feature = "x"))]
            fn f(completions: &mut Vec<CompletionItem>) {}
        };
        assert!(
            !has_cfg_test(&also_ships.attrs),
            "any(test, ..) can ship, so it is product source"
        );

        let never_test: syn::ItemFn = syn::parse_quote! {
            #[cfg(not(test))]
            fn f(completions: &mut Vec<CompletionItem>) {}
        };
        assert!(!has_cfg_test(&never_test.attrs), "not(test) ships");

        let plain: syn::ItemFn = syn::parse_quote! {
            #[cfg(test)]
            fn f(completions: &mut Vec<CompletionItem>) {}
        };
        assert!(has_cfg_test(&plain.attrs));
    }

    /// The post-finalizer control must follow the page, not the spelling: a
    /// candidate pushed through a renamed binding reaches the client exactly
    /// as one pushed through the original would.
    #[test]
    fn post_finalizer_append_survives_a_renamed_binding() {
        let renamed: syn::ItemFn = syn::parse_quote! {
            fn entry() {
                let (completions, is_incomplete) = sort_and_cap_completions(completions, cap);
                let mut smuggled = completions;
                smuggled.push(sneaky());
                let completions = smuggled;
            }
        };
        let no_producers = BTreeSet::new();
        let mut visitor = EntryBodyVisitor::new(&no_producers);
        visitor.visit_block(&renamed.block);
        assert!(
            visitor.appended_after_finalizer,
            "an append through a renamed binding after the finalizer went undetected"
        );

        let taken: syn::ItemFn = syn::parse_quote! {
            fn entry() {
                let (completions, is_incomplete) = sort_and_cap_completions(completions, cap);
                let mut page = std::mem::take(&mut completions);
                page.append(&mut extra);
            }
        };
        let no_producers = BTreeSet::new();
        let mut visitor = EntryBodyVisitor::new(&no_producers);
        visitor.visit_block(&taken.block);
        assert!(visitor.appended_after_finalizer, "`append` through a moved page went undetected");
    }

    /// The same control must not fire on the ordinary shape, or every entry
    /// point would be permanently red and the signal would be worthless.
    #[test]
    fn ordinary_finalization_is_not_a_post_finalizer_append() {
        let ordinary: syn::ItemFn = syn::parse_quote! {
            fn entry() {
                let mut completions = provider.get_completions_with_path();
                self.add_runtime_workspace_completions(&mut completions);
                let (completions, is_incomplete) = sort_and_cap_completions(completions, cap);
                let items: Vec<Value> = completions.into_iter().map(|c| render(c)).collect();
                let mut payload = Vec::new();
                payload.push(items);
            }
        };
        let no_producers = BTreeSet::new();
        let mut visitor = EntryBodyVisitor::new(&no_producers);
        visitor.visit_block(&ordinary.block);
        assert!(
            !visitor.appended_after_finalizer,
            "the serialization tail was mistaken for a candidate append"
        );
    }

    const PROBE_FILE: &str = "crates/perl-lsp-rs-core/src/providers/completion/completion/probe.rs";

    /// The finalizer as a method still arms the control.
    ///
    /// Both shipped entry points are `LspServer` methods, so moving
    /// `sort_and_cap_completions` onto that impl is an ordinary refactor — and
    /// before this, one that disarmed the post-finalizer control silently.
    #[test]
    fn a_method_call_finalizer_is_recognized() {
        let no_producers = BTreeSet::new();
        let method_finalizer: syn::ItemFn = syn::parse_quote! {
            fn entry(&self) {
                let (completions, is_incomplete) = self.sort_and_cap_completions(completions, cap);
                completions.push(sneaky());
            }
        };
        let mut visitor = EntryBodyVisitor::new(&no_producers);
        visitor.visit_block(&method_finalizer.block);
        assert!(
            visitor.appended_after_finalizer,
            "a push after a method-call finalizer reaches the client unranked"
        );

        // The evaluation-order guarantee holds for the method shape too: the
        // receiver and arguments run before the call, so a candidate built
        // inside them is not "after" anything.
        let own_argument: syn::ItemFn = syn::parse_quote! {
            fn entry(&self) {
                let page = self.sort_and_cap_completions(vec![CompletionItem { label }], cap);
            }
        };
        let mut visitor = EntryBodyVisitor::new(&no_producers);
        visitor.visit_block(&own_argument.block);
        assert!(
            !visitor.appended_after_finalizer,
            "the method finalizer's own argument was mistaken for a post-finalizer construction"
        );
    }

    /// Destructuring rebinds the page while naming no field and calling no
    /// method — the same hole as a wrapper field, entered from the other side.
    #[test]
    fn destructured_candidate_bindings_are_tracked() {
        let no_producers = BTreeSet::new();

        let struct_pattern: syn::ItemFn = syn::parse_quote! {
            fn entry() {
                let finalized = sort_and_cap_completions(completions, cap);
                let Page { items } = finalized;
                items.push(sneaky());
            }
        };
        let mut visitor = EntryBodyVisitor::new(&no_producers);
        visitor.visit_block(&struct_pattern.block);
        assert!(
            visitor.appended_after_finalizer,
            "an append through a struct-pattern binding went undetected"
        );

        let tuple_struct_pattern: syn::ItemFn = syn::parse_quote! {
            fn entry() {
                let finalized = sort_and_cap_completions(completions, cap);
                let Page(items) = finalized;
                items.push(sneaky());
            }
        };
        let mut visitor = EntryBodyVisitor::new(&no_producers);
        visitor.visit_block(&tuple_struct_pattern.block);
        assert!(
            visitor.appended_after_finalizer,
            "an append through a tuple-struct-pattern binding went undetected"
        );

        let slice_pattern: syn::ItemFn = syn::parse_quote! {
            fn entry() {
                let finalized = sort_and_cap_completions(completions, cap);
                let [items] = finalized;
                items.push(sneaky());
            }
        };
        let mut visitor = EntryBodyVisitor::new(&no_producers);
        visitor.visit_block(&slice_pattern.block);
        assert!(
            visitor.appended_after_finalizer,
            "an append through a slice-pattern binding went undetected"
        );

        // A destructure whose initializer never carried the page must not arm
        // the control.
        let unrelated: syn::ItemFn = syn::parse_quote! {
            fn entry() {
                let (completions, is_incomplete) = sort_and_cap_completions(completions, cap);
                let Telemetry { spans } = collect_timings();
                spans.push(span());
            }
        };
        let mut visitor = EntryBodyVisitor::new(&no_producers);
        visitor.visit_block(&unrelated.block);
        assert!(
            !visitor.appended_after_finalizer,
            "an unrelated destructured vector was mistaken for the candidate page"
        );
    }

    /// An alias is a spelling of the page, not a different type.
    #[test]
    fn candidate_type_aliases_are_carriers() {
        let file: syn::File = syn::parse_quote! {
            pub type Items = Vec<CompletionItem>;
            pub type Chained = Items;
            pub type Unrelated = Vec<String>;
        };
        let mut containers = Vec::new();
        let mut visitor = CarrierVisitor { containers: &mut containers };
        visitor.visit_file(&file);
        let carriers = resolve_carriers(&containers);

        assert!(carriers.contains("Items"), "an alias for the page is the page");
        assert!(carriers.contains("Chained"), "an alias chain resolves to the page");
        assert!(!carriers.contains("Unrelated"), "an unrelated alias must not widen the scan");

        // Both channels must see through the alias, or a producer keeps its
        // signature and loses its row, its owner, and its digest coverage.
        let appends: syn::ItemFn = syn::parse_quote! {
            fn producer(completions: &mut Chained) {}
        };
        assert!(
            appends.sig.inputs.iter().any(|arg| takes_append_channel(arg, &carriers)),
            "`&mut Chained` is the append channel spelled through an alias"
        );

        let mut seam = SeamVisitor::new(PROBE_FILE, &carriers);
        seam.visit_file(&syn::parse_quote! {
            fn returns_alias() -> Items { Vec::new() }
        });
        assert_eq!(seam.producers.len(), 1, "returning an alias is a candidate return");
    }

    /// A container holding the page through an alias, or through another
    /// carrier, is a carrier.
    ///
    /// Deciding each container as it is visited answered both of these "no",
    /// because the alias and the inner carrier were not yet known.
    #[test]
    fn carriers_close_over_aliases_and_nesting() {
        let file: syn::File = syn::parse_quote! {
            pub type Items = Vec<CompletionItem>;
            pub struct Page { pub items: Items }
            pub struct Outer { pub page: Page }
            pub enum Flow { Return(Page), Continue }
            pub struct Unrelated { pub names: Vec<String> }
        };
        let mut containers = Vec::new();
        let mut visitor = CarrierVisitor { containers: &mut containers };
        visitor.visit_file(&file);
        let carriers = resolve_carriers(&containers);

        assert!(carriers.contains("Page"), "a field typed through an alias holds the page");
        assert!(carriers.contains("Outer"), "a field typed as a carrier holds the page");
        assert!(carriers.contains("Flow"), "an enum variant holding a carrier holds the page");
        assert!(!carriers.contains("Unrelated"), "an unrelated vector must not widen the scan");

        // The point of the closure is that the producer keeps its row.
        let mut seam = SeamVisitor::new(PROBE_FILE, &carriers);
        seam.visit_file(&syn::parse_quote! {
            fn returns_nested() -> Outer { unimplemented!() }
        });
        assert_eq!(seam.producers.len(), 1, "returning a nested carrier is a candidate return");
    }

    /// The `providers` namespace can itself be renamed.
    ///
    /// `use crate::providers as p;` leaves nothing spelled `providers::` for
    /// either arm to match, so every unscanned producer behind the alias
    /// reached the client with no delegation row.
    #[test]
    fn a_renamed_provider_namespace_is_still_the_provider_namespace() {
        for file in [
            syn::parse_quote! {
                use crate::providers as p;
                fn call() { let _ = p::hover::something(); }
            },
            syn::parse_quote! {
                use crate::providers::{self as p, htmx};
                fn call() { let _ = p::symbols::something(); }
            },
        ] {
            let file: syn::File = file;
            let mut modules = BTreeSet::new();
            let aliases = scope_aliases(file.items.iter().filter_map(|item| match item {
                syn::Item::Use(item) => Some(item),
                _ => None,
            }));
            let mut visitor = ProviderReferenceVisitor {
                modules: &mut modules,
                scopes: vec![aliases.clone()],
                module: String::new(),
            };
            visitor.visit_file(&file);
            assert!(
                modules.contains("hover") || modules.contains("symbols"),
                "a provider reached through a namespace alias must still be recorded, got {modules:?}"
            );
            assert!(
                !modules.contains("p"),
                "the alias names the namespace, not a module in it, got {modules:?}"
            );
        }

        // The alias is collected even when the `use` sits below its use site.
        let late: syn::File = syn::parse_quote! {
            fn call() { let _ = p::hover::something(); }
            use crate::providers as p;
        };
        let mut modules = BTreeSet::new();
        let aliases = scope_aliases(late.items.iter().filter_map(|item| match item {
            syn::Item::Use(item) => Some(item),
            _ => None,
        }));
        let mut visitor = ProviderReferenceVisitor {
            modules: &mut modules,
            scopes: vec![aliases.clone()],
            module: String::new(),
        };
        visitor.visit_file(&late);
        assert!(modules.contains("hover"), "the alias pass must not depend on item order");

        // An ordinary local name is not a provider namespace.
        let unrelated: syn::File = syn::parse_quote! {
            use crate::parser as p;
            fn call() { let _ = p::hover::something(); }
        };
        let mut modules = BTreeSet::new();
        let aliases = scope_aliases(unrelated.items.iter().filter_map(|item| match item {
            syn::Item::Use(item) => Some(item),
            _ => None,
        }));
        let mut visitor = ProviderReferenceVisitor {
            modules: &mut modules,
            scopes: vec![aliases.clone()],
            module: String::new(),
        };
        visitor.visit_file(&unrelated);
        assert!(modules.is_empty(), "an unrelated alias must not widen the plane, got {modules:?}");
    }

    /// `providers::{self}` imports the namespace, not a module called `self`.
    ///
    /// Recording it as a module invents `providers::self`, which no scan root
    /// can cover and no delegation row can name — so the check would refuse
    /// ordinary valid source and every command would fail.
    #[test]
    fn a_namespace_self_import_is_not_a_module() {
        let file: syn::File = syn::parse_quote! {
            use crate::providers::{self};
            use crate::providers::{self as p, htmx};
        };
        let mut modules = BTreeSet::new();
        let aliases = scope_aliases(file.items.iter().filter_map(|item| match item {
            syn::Item::Use(item) => Some(item),
            _ => None,
        }));
        let mut visitor = ProviderReferenceVisitor {
            modules: &mut modules,
            scopes: vec![aliases.clone()],
            module: String::new(),
        };
        visitor.visit_file(&file);
        assert!(
            !modules.contains("self"),
            "`self` is the namespace, not a module in it, got {modules:?}"
        );
        assert!(modules.contains("htmx"), "a real sibling module is still recorded");
        assert!(aliases.contains("p"), "`self as p` still registers the namespace alias");
    }

    /// A repeated entry point cannot inflate a row's route count.
    #[test]
    fn refuses_a_repeated_entry_point_in_reached_by() {
        let (mut ledger, discovered) = mutation_fixture();
        let row = ledger
            .producers
            .iter_mut()
            .find(|row| row.reached_by.len() == 1)
            .expect("the ledger carries a single-route row");
        let only = row.reached_by[0].clone();
        // Two copies of one route look like two routes to a length check, so
        // the divergence owner requirement would be skipped.
        row.reached_by.push(only.clone());
        refuses(&ledger, &discovered, "lists `");
        refuses(&ledger, &discovered, "twice in `reached_by`");
    }

    /// A deferred body runs when it is called, not where it is written.
    ///
    /// Descending into one made an uncalled closure that merely *mentions* the
    /// finalizer arm the flag at its definition, so every ordinary
    /// contribution after that line was reported as a post-finalizer append on
    /// correct code.
    #[test]
    fn a_deferred_body_does_not_advance_finalization() {
        let no_producers = BTreeSet::new();

        for body in [
            quote_body(syn::parse_quote! {
                fn entry() {
                    let finalize_later = |page, cap| sort_and_cap_completions(page, cap);
                    completions.push(candidate());
                    let _ = finalize_later;
                }
            }),
            quote_body(syn::parse_quote! {
                fn entry() {
                    let deferred = async { sort_and_cap_completions(page, cap) };
                    completions.push(candidate());
                    let _ = deferred;
                }
            }),
            quote_body(syn::parse_quote! {
                fn entry() {
                    fn helper() { sort_and_cap_completions(page, cap); }
                    completions.push(candidate());
                }
            }),
        ] {
            let mut visitor = EntryBodyVisitor::new(&no_producers);
            visitor.visit_block(&body);
            assert!(
                !visitor.appended_after_finalizer,
                "a finalizer inside a deferred body must not arm the control at its definition"
            );
        }

        // The control still fires on a finalizer that actually runs here.
        let direct: syn::ItemFn = syn::parse_quote! {
            fn entry() {
                let (completions, is_incomplete) = sort_and_cap_completions(completions, cap);
                completions.push(sneaky());
            }
        };
        let mut visitor = EntryBodyVisitor::new(&no_producers);
        visitor.visit_block(&direct.block);
        assert!(
            visitor.appended_after_finalizer,
            "skipping deferred bodies must not disarm the control it protects"
        );
    }

    /// The cost of skipping deferred bodies, pinned rather than described.
    ///
    /// The test above proves an *uncalled* body does not arm the control. This
    /// one proves the other half, which is a miss and not a false alarm: a body
    /// that **is** invoked mutates the finalized page and the control does not
    /// see it. The ceiling is stated in the module header, `context.md` and the
    /// generated projection; an assertion that can fail is worth more than
    /// three paragraphs that cannot.
    ///
    /// This is deliberately a characterization test, not an aspiration. When
    /// #15470 lands an invocation-sensitive model it will fail, which is the
    /// point: whoever closes that gap is told exactly which claim to update
    /// instead of discovering the prose is stale.
    #[test]
    fn an_append_inside_an_invoked_deferred_body_is_a_known_miss() {
        let no_producers = BTreeSet::new();

        for body in [
            // Bound, then called.
            quote_body(syn::parse_quote! {
                fn entry() {
                    let (mut completions, is_incomplete) =
                        sort_and_cap_completions(completions, cap);
                    let mut inject = || completions.push(sneaky());
                    inject();
                }
            }),
            // Immediately invoked.
            quote_body(syn::parse_quote! {
                fn entry() {
                    let (mut completions, is_incomplete) =
                        sort_and_cap_completions(completions, cap);
                    (|| completions.push(sneaky()))();
                }
            }),
        ] {
            let mut visitor = EntryBodyVisitor::new(&no_producers);
            visitor.visit_block(&body);
            assert!(
                !visitor.appended_after_finalizer,
                "this documents a known gap (#15470): if the control now sees an append inside \
                 an invoked deferred body, that is the gap closing — update the module header, \
                 `.spec/10949-…/context.md`, the projection ceiling and the checklist, then \
                 delete this test"
            );
        }
    }

    /// A `use` inside one function is not in scope in the next one.
    #[test]
    fn a_block_scoped_provider_alias_does_not_leak() {
        let file: syn::File = syn::parse_quote! {
            fn scoped() {
                use crate::providers as p;
                let _ = p::color::detect_colors(text);
            }
            fn unrelated() {
                let p = local_helper();
                let _ = p::hover::something();
            }
        };
        let file_scope = scope_aliases(file.items.iter().filter_map(|item| match item {
            syn::Item::Use(item) => Some(item),
            _ => None,
        }));
        let mut modules = BTreeSet::new();
        let mut visitor = ProviderReferenceVisitor {
            modules: &mut modules,
            scopes: vec![file_scope],
            module: String::new(),
        };
        visitor.visit_file(&file);

        assert!(
            modules.contains("color"),
            "the alias applies inside the block that declares it, got {modules:?}"
        );
        assert!(
            !modules.contains("hover"),
            "a block-scoped alias must not make an unrelated `p::` path a delegation, got \
             {modules:?}"
        );
    }

    /// Helper: the body of a parsed function, for entry-body fixtures.
    fn quote_body(item: syn::ItemFn) -> syn::Block {
        *item.block
    }

    /// A `super::` chain can reach a provider sibling without naming
    /// `providers`, so it is resolved against the file's own module path.
    ///
    /// The depth matters and is easy to get wrong: `PROBE_FILE` sits at
    /// `providers::completion::completion::probe`, so it takes *three* `super`s
    /// to stand in `providers` and name a sibling. Two land inside
    /// `providers::completion`, which is a scanned module and not a delegation
    /// out of the tree.
    #[test]
    fn a_relative_path_into_a_provider_sibling_is_recorded() {
        let module = module_path_for(PROBE_FILE);
        assert_eq!(
            module, "perl_lsp_rs_core::providers::completion::completion::probe",
            "the fixture's arithmetic depends on this module path"
        );

        let record = |file: &syn::File| {
            let mut modules = BTreeSet::new();
            let mut visitor = ProviderReferenceVisitor {
                modules: &mut modules,
                scopes: vec![BTreeSet::new()],
                module: module.clone(),
            };
            visitor.visit_file(file);
            modules
        };

        // Three `super`s stand in `providers`; `hover` is an unscanned sibling.
        let escapes = record(&syn::parse_quote! {
            fn call() { let _ = super::super::super::hover::something(); }
        });
        assert!(
            escapes.contains("hover"),
            "a relative path out to a provider sibling must be recorded, got {escapes:?}"
        );

        // One `super` stays inside `providers::completion`, which is scanned —
        // recorded accurately, and never a refusal.
        let internal = record(&syn::parse_quote! {
            fn call() { let _ = super::items::CompletionItemKind::Snippet; }
        });
        assert_eq!(
            internal,
            BTreeSet::from([String::from("completion")]),
            "an ordinary `super::` resolves to the scanned module it is inside"
        );
        assert!(
            module_is_fully_scanned("completion"),
            "so it cannot become a false delegation failure"
        );

        // Popping past the crate root resolves to nothing rather than
        // panicking or inventing a module.
        let overshoot = record(&syn::parse_quote! {
            fn call() { let _ = super::super::super::super::super::super::x(); }
        });
        assert!(overshoot.is_empty(), "an over-long super chain resolves to nothing");
    }

    /// Test-only types must not enter the carrier set.
    ///
    /// The set is global and matched on a last path segment, so a test-only
    /// `Finalization` would make every production function returning any
    /// same-named type a producer needing a row — a false alarm sourced
    /// entirely from code that never ships.
    #[test]
    fn test_only_carriers_do_not_widen_discovery() {
        let file: syn::File = syn::parse_quote! {
            #[cfg(test)]
            mod tests {
                pub struct Finalization { pub candidates: Vec<CompletionItem> }
            }
            #[cfg(test)]
            pub struct DirectlyGated { pub candidates: Vec<CompletionItem> }
            #[cfg(test)]
            pub type GatedAlias = Vec<CompletionItem>;
            pub struct Shipped { pub candidates: Vec<CompletionItem> }
        };
        let mut containers = Vec::new();
        let mut visitor = CarrierVisitor { containers: &mut containers };
        visitor.visit_file(&file);
        let carriers = resolve_carriers(&containers);

        assert!(carriers.contains("Shipped"), "product source is still a carrier");
        for absent in ["Finalization", "DirectlyGated", "GatedAlias"] {
            assert!(
                !carriers.contains(absent),
                "`{absent}` is test-only and must not widen the scan, got {carriers:?}"
            );
        }
    }

    /// A test-only provider import is not a live delegation.
    #[test]
    fn test_only_provider_references_are_not_delegations() {
        let record = |file: &syn::File| {
            let file_scope = scope_aliases(file.items.iter().filter_map(|item| match item {
                syn::Item::Use(item) => Some(item),
                _ => None,
            }));
            let mut modules = BTreeSet::new();
            let mut visitor = ProviderReferenceVisitor {
                modules: &mut modules,
                scopes: vec![file_scope],
                module: module_path_for(PROBE_FILE),
            };
            visitor.visit_file(file);
            modules
        };

        let gated = record(&syn::parse_quote! {
            #[cfg(test)]
            mod tests {
                use crate::providers::hover;
                fn probe() { let _ = crate::providers::symbols::something(); }
            }
            #[cfg(test)]
            use crate::providers::color;
            #[test]
            fn loose() { let _ = crate::providers::folding::something(); }
        });
        assert!(
            gated.is_empty(),
            "test-only provider references must not demand delegation rows, got {gated:?}"
        );

        // Product source still registers, including a config that also ships.
        let shipped = record(&syn::parse_quote! {
            use crate::providers::htmx;
            #[cfg(any(test, feature = "probe"))]
            use crate::providers::inline_completion;
        });
        assert_eq!(
            shipped,
            BTreeSet::from([String::from("htmx"), String::from("inline_completion")]),
            "`any(test, feature = ..)` ships, so it is still a delegation"
        );
    }

    /// An exception with no stated reason reads as reviewed.
    ///
    /// Every constructing file in the tree today also exposes a producer, so a
    /// blank-reason row on a real path is refused by the *earlier* rule and the
    /// reason check is never reached. The fixture therefore introduces a
    /// construction-only file that produces nothing — the exact state the
    /// escape hatch exists for — so the refusal it asserts can only come from
    /// the rule under test.
    #[test]
    fn refuses_a_construction_only_row_with_no_reason() {
        let (mut ledger, mut discovered) = mutation_fixture();
        let path = "crates/perl-lsp-rs-core/src/providers/completion/completion/builds_only.rs";
        discovered.construction_files.insert(path.to_string());
        assert!(
            !discovered.producer_files.contains(path),
            "the fixture's file must not be a producer, or the earlier rule fires instead"
        );

        let mut row = ConstructionOnlyRow {
            path: path.to_string(),
            reason: "builds items the dispatcher owns".to_string(),
            consumed_by: ledger.producers[0].id.clone(),
        };

        // Stated reason: accepted, so the refusal below is attributable.
        ledger.construction_only.push(row.clone());
        validate(&ledger, &discovered)
            .expect("a construction-only row with a reason is the valid state");

        row.reason = "   ".to_string();
        ledger.construction_only.clear();
        ledger.construction_only.push(row);
        refuses(&ledger, &discovered, "records no `reason`");
    }

    /// An inline module adds a level, so `super::` starts one deeper.
    ///
    /// The depth is the whole point: from `providers::completion::completion::
    /// probe` it takes three `super`s to stand in `providers`, and from an
    /// inline `mod inner` inside that file it takes four. Resolving the inner
    /// path against the file's own module would pop one segment too few and
    /// record `completion` instead of the sibling — a delegation silently
    /// misattributed rather than refused.
    #[test]
    fn an_inline_module_shifts_relative_resolution() {
        let record = |file: &syn::File| {
            let mut modules = BTreeSet::new();
            let mut visitor = ProviderReferenceVisitor {
                modules: &mut modules,
                scopes: vec![BTreeSet::new()],
                module: module_path_for(PROBE_FILE),
            };
            visitor.visit_file(file);
            modules
        };

        // Four `super`s from inside `mod inner` reach `providers`.
        let nested = record(&syn::parse_quote! {
            mod inner {
                fn call() { let _ = super::super::super::super::hover::something(); }
            }
        });
        assert!(nested.contains("hover"), "an inline module is one level deeper, got {nested:?}");

        // Three from inside `mod inner` land in `providers::completion` —
        // correct, and not a sibling delegation.
        let shallower = record(&syn::parse_quote! {
            mod inner {
                fn call() { let _ = super::super::super::hover::something(); }
            }
        });
        assert!(
            !shallower.contains("hover"),
            "one level shallower must not reach the sibling, got {shallower:?}"
        );

        // The depth is restored on the way out: the same three `super`s at
        // file level *do* reach the sibling.
        let restored = record(&syn::parse_quote! {
            mod inner {
                fn call() { let _ = super::super::super::super::hover::something(); }
            }
            fn call() { let _ = super::super::super::symbols::something(); }
        });
        assert!(
            restored.contains("symbols") && restored.contains("hover"),
            "the module path must be popped when the inline module ends, got {restored:?}"
        );
    }

    /// A cyclic alias pair terminates instead of resolving forever.
    #[test]
    fn alias_resolution_terminates_on_a_cycle() {
        let file: syn::File = syn::parse_quote! {
            pub type A = B;
            pub type B = A;
        };
        let mut containers = Vec::new();
        let mut visitor = CarrierVisitor { containers: &mut containers };
        visitor.visit_file(&file);
        let carriers = resolve_carriers(&containers);
        assert!(carriers.is_empty(), "a cycle naming no candidate resolves to nothing");
    }

    /// The construction plane tracks the migration target too.
    #[test]
    fn construction_plane_counts_both_candidate_shapes() {
        let carriers = BTreeSet::new();

        let item: syn::File = syn::parse_quote! {
            fn build() { let _ = CompletionItem { label: label() }; }
        };
        let mut seam = SeamVisitor::new(PROBE_FILE, &carriers);
        seam.visit_file(&item);
        assert_eq!(seam.constructions, 1, "a `CompletionItem` construction enters the plane");

        let candidate: syn::File = syn::parse_quote! {
            fn build() { let _ = CompletionCandidate { label: label() }; }
        };
        let mut seam = SeamVisitor::new(PROBE_FILE, &carriers);
        seam.visit_file(&candidate);
        assert_eq!(
            seam.constructions, 1,
            "the migration target must enter the plane too, or the shape this inventory \
             tracks toward builds candidates invisibly"
        );

        let unrelated: syn::File = syn::parse_quote! {
            fn build() { let _ = Diagnostic { message: message() }; }
        };
        let mut seam = SeamVisitor::new(PROBE_FILE, &carriers);
        seam.visit_file(&unrelated);
        assert_eq!(seam.constructions, 0, "an unrelated struct is not a candidate");
    }

    fn digest_of(source: &str) -> String {
        let files = vec!["probe.rs".to_string()];
        let mut asts = BTreeMap::new();
        asts.insert("probe.rs".to_string(), syn::parse_file(source).expect("probe parses"));
        digest_files(&files, &asts).expect("digest runs")
    }

    /// Test-only edits must not move the digest, shipped edits must.
    #[test]
    fn digest_ignores_test_only_changes_and_binds_shipped_changes() {
        let base = digest_of(
            "fn shipped(c: &mut Vec<CompletionItem>) { shipped_producer(c); }\n\
             #[cfg(test)] mod tests { fn helper() { let _ = 1; } }\n\
             #[cfg(test)] impl Thing { fn extra() { let _ = 1; } }\n\
             #[test] fn a_test() { let _ = 1; }",
        );
        let test_only = digest_of(
            "fn shipped(c: &mut Vec<CompletionItem>) { shipped_producer(c); }\n\
             #[cfg(test)] mod tests { fn helper() { let _ = 2; } fn more() {} }\n\
             #[cfg(test)] impl Thing { fn extra() { let _ = 2; } }\n\
             #[test] fn a_test() { let _ = 2; }",
        );
        assert_eq!(base, test_only, "a #[cfg(test)]-only edit must not move the digest");
        let shipped = digest_of(
            "fn shipped(c: &mut Vec<CompletionItem>) { other_producer(c); }\n\
             #[cfg(test)] mod tests { fn helper() { let _ = 1; } }\n\
             #[cfg(test)] impl Thing { fn extra() { let _ = 1; } }\n\
             #[test] fn a_test() { let _ = 1; }",
        );
        assert_ne!(base, shipped, "a shipped-code edit must move the digest");
        let field_base = digest_of(
            "struct Thing { shipped: u8, #[cfg(test)] extra: u8 }\n\
             enum E { A, #[cfg(test)] B(u8) }",
        );
        let field_test_only = digest_of(
            "struct Thing { shipped: u8, #[cfg(test)] extra: u16 }\n\
             enum E { A, #[cfg(test)] B(u16) }",
        );
        assert_eq!(field_base, field_test_only, "test-gated fields/variants must not move it");
    }

    /// Byte-length-only edits (comments, newlines) shift every inline
    /// `bytes(lo..hi)` span in the Debug rendering; the digest must not
    /// move for them (#18028).
    #[test]
    fn digest_ignores_position_only_shifts() {
        let base = digest_of("fn f<'a>(x: &'a str) -> &'a str { x }");
        let commented =
            digest_of("// a longer leading comment\nfn f<'a>(x: &'a str) -> &'a str { x }");
        assert_eq!(base, commented, "a leading comment must not move the digest");
        let eof_newline = digest_of("fn f<'a>(x: &'a str) -> &'a str { x }\n");
        assert_eq!(base, eof_newline, "an EOF newline must not move the digest");
        let bof_newline = digest_of("\nfn f<'a>(x: &'a str) -> &'a str { x }");
        assert_eq!(base, bof_newline, "a BOF newline must not move the digest");
        // A shipped change still moves it, through the same rendering.
        let shipped = digest_of("fn g<'a>(x: &'a str) -> &'a str { x }");
        assert_ne!(base, shipped, "renaming the function must move the digest");
    }

    /// A `#[cfg(test)] impl` must not replace the shipped entry's call set.
    #[test]
    fn entry_collector_ignores_entry_points_in_cfg_test_impls() {
        let file: syn::File = syn::parse_quote! {
            struct S;
            impl S {
                fn handle_completion() {
                    shipped_producer();
                    let _ = sort_and_cap_completions(completions, cap);
                }
            }
            #[cfg(test)]
            impl S {
                fn handle_completion() {
                    let _ = sort_and_cap_completions(completions, cap);
                    completions.push(item);
                    test_only_producer();
                }
            }
            impl S {
                #[cfg(test)]
                fn handle_completion() {
                    let _ = sort_and_cap_completions(completions, cap);
                    completions.push(item);
                    test_only_producer();
                }
            }
        };
        let producers =
            BTreeSet::from(["shipped_producer".to_string(), "test_only_producer".to_string()]);
        let mut collector = EntryCollector {
            producer_names: &producers,
            calls: BTreeMap::new(),
            post_finalizer_appends: Vec::new(),
        };
        collector.visit_file(&file);
        let calls = collector.calls.get("handle_completion").expect("shipped entry collected");
        assert!(calls.contains("shipped_producer"), "shipped call set kept: {calls:?}");
        assert!(!calls.contains("test_only_producer"), "test impl overwrote calls: {calls:?}");
        assert!(
            collector.post_finalizer_appends.is_empty(),
            "test impl fed post-finalizer appends"
        );
    }

    /// Test-gated trait defaults and const/static items build no plane rows.
    #[test]
    fn seam_visitor_ignores_constructions_in_test_gated_trait_defaults() {
        let file: syn::File = syn::parse_quote! {
            trait Shipped {
                fn build() { let _ = CompletionItem { label: a() }; }
            }
            trait TestOnly {
                #[cfg(test)]
                fn build() { let _ = CompletionItem { label: b() }; }
            }
            #[cfg(test)]
            const C: CompletionItem = CompletionItem { label: c() };
            #[cfg(test)]
            static S: CompletionItem = CompletionItem { label: d() };
            struct Thing;
            impl Thing {
                #[cfg(test)]
                const X: CompletionItem = CompletionItem { label: e() };
            }
        };
        let carriers = BTreeSet::new();
        let mut seam = SeamVisitor::new(PROBE_FILE, &carriers);
        seam.visit_file(&file);
        assert_eq!(seam.constructions, 1, "only the shipped trait default construction counts");
    }

    /// `not_applicable` on a real producer erases a classification rather than
    /// recording one, and an erased row still reads as reviewed.
    #[test]
    fn refuses_erasing_a_producer_disposition() {
        let root = project_root().expect("project root");
        let (_, discovered) = mutation_fixture();
        for field in ["identity", "insertion_plan", "evidence", "rank"] {
            // Reloaded per iteration for a clean row set, so it needs the same
            // digest rebinding `fixture` does — otherwise this control refuses
            // for the digest reason whenever the committed audit is stale and
            // the `not_applicable` axis goes unexercised.
            let mut ledger = load(&root).expect("ledger parses");
            ledger.source_digest.clone_from(&discovered.source_digest);
            let row = ledger
                .producers
                .iter_mut()
                .find(|row| {
                    !matches!(
                        row.candidate_class,
                        CandidateClass::Router | CandidateClass::Finalizer
                    )
                })
                .expect("the ledger carries at least one candidate-producing row");
            match field {
                "identity" => row.identity = IdentityDisposition::NotApplicable,
                "insertion_plan" => row.insertion_plan = InsertionDisposition::NotApplicable,
                "evidence" => row.evidence = EvidenceDisposition::NotApplicable,
                _ => row.rank = RankDisposition::NotApplicable,
            }
            refuses(&ledger, &discovered, &format!("`{field} = not_applicable`"));
            refuses(&ledger, &discovered, "erases a required classification");
        }
    }

    /// A seam contributes no candidates, so it has no producer disposition of
    /// its own to record.
    #[test]
    fn refuses_a_seam_carrying_producer_dispositions() {
        let (mut ledger, discovered) = mutation_fixture();
        let row = ledger
            .producers
            .iter_mut()
            .find(|row| row.candidate_class == CandidateClass::Router)
            .expect("the ledger carries a router row");
        row.identity = IdentityDisposition::LegacyLabelCompatibility;
        refuses(&ledger, &discovered, "carries a producer disposition in `identity`");
    }

    #[test]
    fn append_channel_predicate_matches_the_real_shapes() {
        let accepted: syn::ItemFn = syn::parse_quote! {
            fn producer(completions: &mut Vec<CompletionItem>) {}
        };
        assert!(accepted.sig.inputs.iter().any(|arg| takes_append_channel(arg, &BTreeSet::new())));

        let qualified: syn::ItemFn = syn::parse_quote! {
            fn producer(completions: &mut Vec<crate::completion::CompletionItem>) {}
        };
        assert!(qualified.sig.inputs.iter().any(|arg| takes_append_channel(arg, &BTreeSet::new())));

        // A shared slice reorders in place; it cannot add a candidate.
        let slice: syn::ItemFn = syn::parse_quote! {
            fn reorder(completions: &mut [CompletionItem]) {}
        };
        assert!(!slice.sig.inputs.iter().any(|arg| takes_append_channel(arg, &BTreeSet::new())));

        // Read-only access is not an append channel.
        let shared: syn::ItemFn = syn::parse_quote! {
            fn inspect(completions: &Vec<CompletionItem>) {}
        };
        assert!(!shared.sig.inputs.iter().any(|arg| takes_append_channel(arg, &BTreeSet::new())));

        // An unrelated vector must not widen the denominator.
        let unrelated: syn::ItemFn = syn::parse_quote! {
            fn unrelated(values: &mut Vec<String>) {}
        };
        assert!(
            !unrelated.sig.inputs.iter().any(|arg| takes_append_channel(arg, &BTreeSet::new()))
        );

        // A `&mut` borrow of a named carrier is the same channel: the callee
        // can reach the page through the field and append to it, exactly as
        // the wrapper-field case does inside an entry body. Asserted here
        // because the acceptance record claims the append channel resolves
        // through carriers, and until now only the alias spelling proved it.
        let carriers = BTreeSet::from([String::from("Finalization")]);
        let borrows_carrier: syn::ItemFn = syn::parse_quote! {
            fn producer(page: &mut Finalization) {}
        };
        assert!(
            borrows_carrier.sig.inputs.iter().any(|arg| takes_append_channel(arg, &carriers)),
            "`&mut Finalization` reaches the page through its field"
        );

        // Still gated on `&mut`: a shared borrow of a carrier cannot grow it.
        let shared_carrier: syn::ItemFn = syn::parse_quote! {
            fn inspect(page: &Finalization) {}
        };
        assert!(
            !shared_carrier.sig.inputs.iter().any(|arg| takes_append_channel(arg, &carriers)),
            "a shared borrow of a carrier is not an append channel"
        );

        // And a carrier the scan never discovered is just a type.
        assert!(
            !borrows_carrier
                .sig
                .inputs
                .iter()
                .any(|arg| takes_append_channel(arg, &BTreeSet::new())),
            "an undiscovered name must not widen the denominator"
        );
    }

    #[test]
    fn return_channel_predicate_matches_the_real_shapes() {
        let returned: syn::ItemFn = syn::parse_quote! {
            fn producer() -> Vec<CompletionItem> { Vec::new() }
        };
        assert!(
            matches!(&returned.sig.output, syn::ReturnType::Type(_, ty) if mentions_candidate_vec(ty))
        );

        // The runtime finalizer returns its page beside an incompleteness flag.
        let paired: syn::ItemFn = syn::parse_quote! {
            fn finalize() -> (Vec<CompletionItem>, bool) { unimplemented!() }
        };
        assert!(
            matches!(&paired.sig.output, syn::ReturnType::Type(_, ty) if mentions_candidate_vec(ty))
        );

        // The migration target shape counts too.
        let typed: syn::ItemFn = syn::parse_quote! {
            fn merge() -> Vec<CompletionCandidate> { Vec::new() }
        };
        assert!(
            matches!(&typed.sig.output, syn::ReturnType::Type(_, ty) if mentions_candidate_vec(ty))
        );

        let unrelated: syn::ItemFn = syn::parse_quote! {
            fn unrelated() -> Vec<String> { Vec::new() }
        };
        assert!(
            matches!(&unrelated.sig.output, syn::ReturnType::Type(_, ty) if !mentions_candidate_vec(ty))
        );
    }

    const CORE_TEST_MODULE: &str = "perl_lsp_rs_core::providers::completion::completion";

    fn row_mut(ledger: &mut Ledger, predicate: impl Fn(&ProducerRow) -> bool) -> &mut ProducerRow {
        ledger
            .producers
            .iter_mut()
            .find(|row| predicate(row))
            .expect("the ledger no longer contains a row matching this falsifier's precondition")
    }
}
