use perl_source_identity::{
    ContentDigest, LogicalSourceId, ProjectId, RootRelativeLogicalPath, WorkspaceRootId,
};
use std::collections::BTreeMap;

use schemars::{JsonSchema, Schema};
use serde::{
    Deserialize, Deserializer, Serialize,
    de::{Error as _, IgnoredAny, Visitor},
};

use crate::ids::{
    BoundaryFactId, ChangeFactId, FileFactId, LimitationFactId, LogicalOwnerId, OracleFactId,
    OwnerFactId, PacketId, ProvenanceFactId, RelationFactId, ShardSetId, SnapshotId,
    SourceAnchorId, SubtestFactId, TestFactId, VerifyCandidateFactId,
};
use crate::ranges::SourceRange;

/// The only wire version implemented by this crate.
pub const WIRE_SCHEMA_VERSION: &str = "ripr-perl-facts-v2";

/// Canonical schema resource identity for the generated schema artifact.
pub const WIRE_SCHEMA_ID: &str =
    "https://github.com/EffortlessMetrics/perl-lsp-swarm/schemas/ripr-perl-facts-v2.schema.json";

macro_rules! canonical_identity_schema {
    ($name:ident, $schema_name:literal, $prefix:literal) => {
        struct $name;
        impl JsonSchema for $name {
            fn schema_name() -> std::borrow::Cow<'static, str> { $schema_name.into() }
            fn json_schema(_gen: &mut schemars::SchemaGenerator) -> Schema {
                schemars::json_schema!({
                    "type": "string",
                    "pattern": concat!("^", $prefix, "[0-9a-f]{64}$")
                })
            }
        }
    };
}
canonical_identity_schema!(ProjectIdSchema, "CanonicalProjectId", "project:sha256:");
canonical_identity_schema!(WorkspaceRootIdSchema, "CanonicalWorkspaceRootId", "root:sha256:");
canonical_identity_schema!(LogicalSourceIdSchema, "CanonicalLogicalSourceId", "src:sha256:");
canonical_identity_schema!(ContentDigestSchema, "CanonicalContentDigest", "sha256:");

strict_unit_enum!(pub WireSchemaVersion, V2 => "ripr-perl-facts-v2");
strict_unit_enum!(pub PacketDisposition, Complete => "complete", Partial => "partial", Unavailable => "unavailable");
strict_unit_enum!(pub DigestAlgorithm, Sha256 => "sha256");
strict_unit_enum!(
    pub PacketDigestCoverage,
    CanonicalPacketExcludingNonAuthoritativeDiagnostics => "canonical_packet_excluding_non_authoritative_diagnostics"
);
strict_unit_enum!(
    pub FactClass,
    File => "file",
    Owner => "owner",
    Change => "change",
    Test => "test",
    Subtest => "subtest",
    Oracle => "oracle",
    Relation => "relation",
    SemanticBoundary => "semantic_boundary",
    VerifyCandidate => "verify_candidate",
    Limitation => "limitation",
    Provenance => "provenance"
);
strict_unit_enum!(
    pub CoverageStatus,
    Complete => "complete",
    Partial => "partial",
    Unavailable => "unavailable",
    NotRequested => "not_requested"
);
strict_unit_enum!(
    pub FileRole,
    Source => "source",
    Test => "test",
    Helper => "helper",
    Generated => "generated",
    Config => "config",
    Unknown => "unknown"
);
strict_unit_enum!(pub ProducerCapability, Syntax => "syntax", Workspace => "workspace", TestFacts => "test_facts");
strict_unit_enum!(
    pub OwnerKind,
    Package => "package",
    Sub => "sub",
    Method => "method",
    Script => "script",
    ModuleInitializer => "module_initializer",
    TestSub => "test_sub",
    Unknown => "unknown"
);
strict_unit_enum!(pub Confidence, Medium => "medium", High => "high");
strict_unit_enum!(
    pub BehaviorHint,
    PredicateBoundary => "predicate_boundary",
    ReturnValue => "return_value",
    ExceptionPath => "exception_path",
    HashOrObjectField => "hash_or_object_field",
    OutputObserver => "output_observer",
    WarnObserver => "warn_observer",
    LogObserver => "log_observer",
    CallEffect => "call_effect",
    Unknown => "unknown"
);
strict_unit_enum!(
    pub TestFramework,
    TestMore => "Test::More",
    Test2V0 => "Test2::V0",
    Test2V1 => "Test2::V1",
    Test2Suite => "Test2::Suite",
    TestException => "Test::Exception",
    TestFatal => "Test::Fatal",
    Unknown => "unknown"
);
strict_unit_enum!(
    pub RunnerKind,
    Prove => "prove",
    Yath => "yath",
    Carton => "carton",
    Dzil => "dzil",
    Unknown => "unknown"
);
strict_unit_enum!(
    pub OracleKind,
    ExactReturnAssertion => "exact_return_assertion",
    PredicateBoundaryAssertion => "predicate_boundary_assertion",
    ExceptionObserver => "exception_observer",
    HashOrObjectFieldAssertion => "hash_or_object_field_assertion",
    OutputObserver => "output_observer",
    WarnObserver => "warn_observer",
    LogObserver => "log_observer",
    SmokeOk => "smoke_ok",
    MentionOnly => "mention_only",
    DiesOnly => "dies_only",
    UnknownHelper => "unknown_helper",
    DynamicFrameworkIndirection => "dynamic_framework_indirection",
    Unknown => "unknown"
);
strict_unit_enum!(
    pub OracleStrength,
    StrongExact => "strong_exact",
    WeakSmoke => "weak_smoke",
    WeakBroad => "weak_broad",
    MentionOnly => "mention_only",
    Unknown => "unknown"
);
strict_unit_enum!(
    pub OracleRelevance,
    ExactSink => "exact_sink",
    CandidateSink => "candidate_sink",
    BoundedRegion => "bounded_region",
    ScopeObserver => "scope_observer",
    Unlinked => "unlinked",
    Dynamic => "dynamic"
);
strict_unit_enum!(
    pub ObserverDomainKind,
    ExactSink => "exact_sink",
    CandidateSinks => "candidate_sinks",
    BoundedRegion => "bounded_region",
    ScopeObserver => "scope_observer",
    Dynamic => "dynamic"
);
strict_unit_enum!(
    pub RelationKind,
    DirectOwnerCall => "direct_owner_call",
    PackageReference => "package_reference",
    MethodReceiver => "method_receiver",
    TestNameMatch => "test_name_match",
    FileProximity => "file_proximity",
    HelperCall => "helper_call",
    FixtureSetup => "fixture_setup",
    Unknown => "unknown"
);
strict_unit_enum!(
    pub ReachabilityHint,
    Reachable => "reachable",
    WeaklyReachable => "weakly_reachable",
    StaticUnknown => "static_unknown"
);
strict_unit_enum!(
    pub SemanticBoundaryKind,
    DynamicDispatch => "dynamic_dispatch",
    ModuleResolutionUnknown => "module_resolution_unknown",
    GeneratedSymbol => "generated_symbol",
    RoleComposition => "role_composition",
    MonkeypatchOrSymbolPatch => "monkeypatch_or_symbol_patch",
    EvalOrStringCode => "eval_or_string_code",
    SymbolTableMutation => "symbol_table_mutation",
    FrameworkIndirection => "framework_indirection",
    UnknownHelper => "unknown_helper",
    UnsupportedSyntax => "unsupported_syntax",
    MissingTestRunner => "missing_test_runner",
    MissingDiffOwner => "missing_diff_owner",
    PacketIncomplete => "packet_incomplete",
    Unknown => "unknown"
);
strict_unit_enum!(pub VerifyScope, Test => "test", File => "file", Suite => "suite", Unknown => "unknown");
strict_unit_enum!(
    pub ProvenanceSource,
    Syntax => "syntax",
    Semantic => "semantic",
    Workspace => "workspace",
    ModuleResolution => "module_resolution",
    TestDiscovery => "test_discovery",
    OracleExtraction => "oracle_extraction",
    RunnerDetection => "runner_detection",
    Diff => "diff",
    OperatorConfig => "operator_config",
    Unknown => "unknown"
);
strict_unit_enum!(
    pub RevisionProvenance,
    VerifiedRepository => "verified_repository",
    CallerAsserted => "caller_asserted",
    Unverified => "unverified",
    NotApplicable => "not_applicable"
);
strict_unit_enum!(
    pub LimitationScopeLevel,
    Packet => "packet",
    FactClass => "fact_class",
    FactInstance => "fact_instance",
    LogicalSource => "logical_source"
);

/// Validated root-relative logical path. Validation delegates to
/// `perl-source-identity`; the wire representation remains one string.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct LogicalPath(String);

impl LogicalPath {
    /// Parses a canonical root-relative logical path without normalization.
    #[must_use]
    pub fn parse(value: impl Into<String>) -> Option<Self> {
        let value = value.into();
        RootRelativeLogicalPath::parse(&value).ok().map(|_| Self(value))
    }

    /// Borrows the validated path spelling.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl<'de> Deserialize<'de> for LogicalPath {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(raw).ok_or_else(|| D::Error::custom("invalid root-relative logical path"))
    }
}

impl JsonSchema for LogicalPath {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "LogicalPath".into()
    }
    fn json_schema(_gen: &mut schemars::SchemaGenerator) -> Schema {
        schemars::json_schema!({
            "type": "string",
            // Nonempty slash-separated segments; the allOf exclusions refuse
            // controls, backslashes, Windows drive prefixes, and dot/traversal segments.
            "pattern": "^[^/]+(?:/[^/]+)*$",
            "allOf": [
                {"not": {"pattern": "\\x5c"}},
                {"not": {"pattern": "[\\x00-\\x1f\\x7f\\u0080-\\u009f]"}},
                {"not": {"pattern": "^[A-Za-z]:"}},
                {"not": {"pattern": "(?:^|/)\\.\\.?(?:/|$)"}}
            ]
        })
    }
}

/// Operational limitation code. Known v2 codes are closed vocabulary; an
/// unknown future code remains visible and round-trips instead of making the
/// packet undecodable.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum OperationalLimitationCode {
    ReadFailure,
    ParseFailure,
    MissingInput,
    MissingDiff,
    StaleRevision,
    UnsupportedEncoding,
    PartialFactClassCoverage,
    UnverifiedProvenance,
    RangePrecision,
    PartialInference,
    PartialEmitter,
    ProducerUnavailable,
    DependencyUnavailable,
    SchemaDrift,
    Unknown(String),
}

impl OperationalLimitationCode {
    fn as_str(&self) -> &str {
        match self {
            Self::ReadFailure => "read_failure",
            Self::ParseFailure => "parse_failure",
            Self::MissingInput => "missing_input",
            Self::MissingDiff => "missing_diff",
            Self::StaleRevision => "stale_revision",
            Self::UnsupportedEncoding => "unsupported_encoding",
            Self::PartialFactClassCoverage => "partial_fact_class_coverage",
            Self::UnverifiedProvenance => "unverified_provenance",
            Self::RangePrecision => "range_precision",
            Self::PartialInference => "partial_inference",
            Self::PartialEmitter => "partial_emitter",
            Self::ProducerUnavailable => "producer_unavailable",
            Self::DependencyUnavailable => "dependency_unavailable",
            Self::SchemaDrift => "schema_drift",
            Self::Unknown(value) => value,
        }
    }

    fn parse(value: String) -> Self {
        match value.as_str() {
            "read_failure" => Self::ReadFailure,
            "parse_failure" => Self::ParseFailure,
            "missing_input" => Self::MissingInput,
            "missing_diff" => Self::MissingDiff,
            "stale_revision" => Self::StaleRevision,
            "unsupported_encoding" => Self::UnsupportedEncoding,
            "partial_fact_class_coverage" => Self::PartialFactClassCoverage,
            "unverified_provenance" => Self::UnverifiedProvenance,
            "range_precision" => Self::RangePrecision,
            "partial_inference" => Self::PartialInference,
            "partial_emitter" => Self::PartialEmitter,
            "producer_unavailable" => Self::ProducerUnavailable,
            "dependency_unavailable" => Self::DependencyUnavailable,
            "schema_drift" => Self::SchemaDrift,
            _ => Self::Unknown(value),
        }
    }
}

impl Serialize for OperationalLimitationCode {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.as_str().serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for OperationalLimitationCode {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer).map(Self::parse)
    }
}

/// Digest identities exposed by the wire. Calculation and validation are #9276;
/// v2 makes the algorithm and coverage surface explicit now.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct IntegritySurface {
    #[schemars(with = "ContentDigestSchema")]
    pub schema_digest: ContentDigest,
    #[schemars(with = "Option<ContentDigestSchema>")]
    pub packet_digest: Option<ContentDigest>,
    #[schemars(with = "Option<ContentDigestSchema>")]
    pub semantic_fingerprint: Option<ContentDigest>,
    pub packet_digest_algorithm: DigestAlgorithm,
    pub packet_digest_coverage: PacketDigestCoverage,
    pub semantic_fingerprint_classes: Vec<FactClass>,
}

/// Build identity for the exact producer implementation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProducerBuildIdentity {
    pub package_name: String,
    pub package_version: String,
    pub source_revision: Option<RevisionReference>,
    #[schemars(with = "Option<ContentDigestSchema>")]
    pub binary_digest: Option<ContentDigest>,
}

/// Producer and advertised fact-class capability identity.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProducerIdentity {
    pub name: String,
    pub version: String,
    pub build: ProducerBuildIdentity,
    pub capabilities: Vec<ProducerCapability>,
}

/// Explicit VCS revision reference; symbolic input is never silently treated
/// as a resolved commit.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RevisionReference {
    Commit(String),
    SymbolicRef(String),
    Unresolved,
}

impl Serialize for RevisionReference {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;

        let mut map = serializer.serialize_map(Some(match self {
            Self::Commit(_) | Self::SymbolicRef(_) => 2,
            Self::Unresolved => 1,
        }))?;
        match self {
            Self::Commit(value) => {
                if !valid_commit_reference(value) {
                    return Err(<S::Error as serde::ser::Error>::custom(
                        "commit revision reference must be exactly 40 or 64 lowercase hex digits",
                    ));
                }
                map.serialize_entry("kind", "commit")?;
                map.serialize_entry("reference", value)?;
            }
            Self::SymbolicRef(value) => {
                if value.is_empty() {
                    return Err(<S::Error as serde::ser::Error>::custom(
                        "symbolic revision reference must not be empty",
                    ));
                }
                map.serialize_entry("kind", "symbolic_ref")?;
                map.serialize_entry("reference", value)?;
            }
            Self::Unresolved => {
                map.serialize_entry("kind", "unresolved")?;
            }
        }
        map.end()
    }
}

strict_unit_enum!(
    RevisionReferenceKind,
    Commit => "commit",
    SymbolicRef => "symbolic_ref",
    Unresolved => "unresolved"
);

#[derive(Deserialize)]
struct RevisionReferenceSerde {
    kind: RevisionReferenceKind,
    #[serde(default)]
    reference: OptionalWireString,
    #[serde(flatten)]
    extra: BTreeMap<String, IgnoredAny>,
}

#[derive(Debug, Default)]
enum OptionalWireString {
    #[default]
    Missing,
    Null,
    Value(String),
}

impl OptionalWireString {
    fn is_missing(&self) -> bool {
        matches!(self, Self::Missing)
    }
}

struct OptionalWireStringVisitor;

impl<'de> Visitor<'de> for OptionalWireStringVisitor {
    type Value = OptionalWireString;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a string field")
    }

    fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
        Ok(OptionalWireString::Null)
    }

    fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
        Ok(OptionalWireString::Null)
    }

    fn visit_some<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        String::deserialize(deserializer).map(OptionalWireString::Value)
    }
}

impl<'de> Deserialize<'de> for OptionalWireString {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_option(OptionalWireStringVisitor)
    }
}

fn valid_commit_reference(value: &str) -> bool {
    matches!(value.len(), 40 | 64)
        && value.bytes().all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

impl<'de> Deserialize<'de> for RevisionReference {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let reference = RevisionReferenceSerde::deserialize(deserializer)?;
        if let Some(field) = reference.extra.into_keys().next() {
            return Err(D::Error::custom(format!("unknown field `{field}` in revision reference")));
        }
        match reference.kind {
            RevisionReferenceKind::Commit => {
                let value = match reference.reference {
                    OptionalWireString::Value(value) => value,
                    OptionalWireString::Missing => {
                        return Err(D::Error::missing_field("reference"));
                    }
                    OptionalWireString::Null => {
                        return Err(D::Error::custom("revision reference must be a string"));
                    }
                };
                if valid_commit_reference(&value) {
                    Ok(Self::Commit(value))
                } else {
                    Err(D::Error::custom(
                        "commit revision reference must be exactly 40 or 64 lowercase hex digits",
                    ))
                }
            }
            RevisionReferenceKind::SymbolicRef => {
                let value = match reference.reference {
                    OptionalWireString::Value(value) => value,
                    OptionalWireString::Missing => {
                        return Err(D::Error::missing_field("reference"));
                    }
                    OptionalWireString::Null => {
                        return Err(D::Error::custom("revision reference must be a string"));
                    }
                };
                if value.is_empty() {
                    Err(D::Error::custom("symbolic revision reference must not be empty"))
                } else {
                    Ok(Self::SymbolicRef(value))
                }
            }
            RevisionReferenceKind::Unresolved => {
                if !reference.reference.is_missing() {
                    Err(D::Error::custom(
                        "expected unit variant RevisionReferenceSerde::Unresolved",
                    ))
                } else {
                    Ok(Self::Unresolved)
                }
            }
        }
    }
}

impl JsonSchema for RevisionReference {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "RevisionReference".into()
    }

    fn json_schema(_gen: &mut schemars::SchemaGenerator) -> Schema {
        schemars::json_schema!({
            "type": "object",
            "oneOf": [
                {"type":"object","properties":{"kind":{"const":"commit"},"reference":{"type":"string","pattern":"^(?:[0-9a-f]{40}|[0-9a-f]{64})$"}},"required":["kind","reference"],"additionalProperties":false},
                {"type":"object","properties":{"kind":{"const":"symbolic_ref"},"reference":{"type":"string","minLength":1}},"required":["kind","reference"],"additionalProperties":false},
                {"type":"object","properties":{"kind":{"const":"unresolved"}},"required":["kind"],"additionalProperties":false}
            ]
        })
    }
}

/// Canonical project/root subject. Display labels are non-authoritative.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProjectSubject {
    #[schemars(with = "ProjectIdSchema")]
    pub project_id: ProjectId,
    #[schemars(with = "WorkspaceRootIdSchema")]
    pub workspace_root_id: WorkspaceRootId,
    pub root_label: Option<String>,
}

/// Rename/move lineage for one logical source across a diff.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RenameLineage {
    #[schemars(with = "LogicalSourceIdSchema")]
    pub previous_logical_source_id: LogicalSourceId,
    pub previous_path: LogicalPath,
    #[schemars(with = "LogicalSourceIdSchema")]
    pub current_logical_source_id: LogicalSourceId,
    pub current_path: LogicalPath,
    #[schemars(with = "Option<ContentDigestSchema>")]
    pub previous_content_digest: Option<ContentDigest>,
    #[schemars(with = "Option<ContentDigestSchema>")]
    pub current_content_digest: Option<ContentDigest>,
}

/// Base/head/diff identity and provenance.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DiffSubject {
    pub base: Option<RevisionReference>,
    pub head: Option<RevisionReference>,
    #[schemars(with = "Option<ContentDigestSchema>")]
    pub diff_digest: Option<ContentDigest>,
    pub provenance: RevisionProvenance,
    pub rename_lineage: Vec<RenameLineage>,
}

/// Snapshot identity for the exact analysis input view.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SnapshotIdentity {
    pub snapshot_id: SnapshotId,
    #[schemars(with = "Option<ContentDigestSchema>")]
    pub content_digest: Option<ContentDigest>,
}

/// Optional shard-set identity for partitioned fact production.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ShardSetIdentity {
    pub shard_set_id: ShardSetId,
    #[schemars(range(max = u32::MAX))]
    pub shard_count: u32,
    #[schemars(range(max = u32::MAX))]
    pub shard_index: u32,
}

/// Whole packet subject.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PacketSubject {
    pub project: ProjectSubject,
    pub diff: Option<DiffSubject>,
    pub snapshot: SnapshotIdentity,
    pub shard_set: Option<ShardSetIdentity>,
}

/// Exact logical source and content revision addressed by a fact.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SourceReference {
    #[schemars(with = "LogicalSourceIdSchema")]
    pub logical_source_id: LogicalSourceId,
    pub logical_path: LogicalPath,
    #[schemars(with = "ContentDigestSchema")]
    pub content_digest: ContentDigest,
    pub generation: SourceGenerationWire,
}

/// Wire form of source freshness. `unknown` is explicit and never means current.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum SourceGenerationWire {
    Known { label: String },
    Unknown,
}

strict_unit_enum!(SourceGenerationKind, Known => "known", Unknown => "unknown");

#[derive(Deserialize)]
struct SourceGenerationWireSerde {
    kind: SourceGenerationKind,
    #[serde(default)]
    label: OptionalWireString,
    #[serde(flatten)]
    extra: BTreeMap<String, IgnoredAny>,
}

impl<'de> Deserialize<'de> for SourceGenerationWire {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let wire = SourceGenerationWireSerde::deserialize(deserializer)?;
        if let Some(field) = wire.extra.into_keys().next() {
            return Err(D::Error::custom(format!("unknown field `{field}` in source generation")));
        }
        match wire.kind {
            SourceGenerationKind::Known => {
                let label = match wire.label {
                    OptionalWireString::Value(value) => value,
                    OptionalWireString::Missing => {
                        return Err(D::Error::missing_field("label"));
                    }
                    OptionalWireString::Null => {
                        return Err(D::Error::custom("source generation label must be a string"));
                    }
                };
                Ok(Self::Known { label })
            }
            SourceGenerationKind::Unknown => {
                if !wire.label.is_missing() {
                    Err(D::Error::custom("unknown field `label` in unknown source generation"))
                } else {
                    Ok(Self::Unknown)
                }
            }
        }
    }
}

/// Stable source-anchor instance for a fact. The anchor is distinct from both
/// the fact ID and the logical owner identity.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SourceAnchor {
    pub source_anchor_id: SourceAnchorId,
    pub source: SourceReference,
    pub range: SourceRange,
}

/// Logical owner identity independent of line, byte offset, content digest,
/// traversal order, host path, timestamp, and change identity.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LogicalOwner {
    pub logical_owner_id: LogicalOwnerId,
    pub kind: OwnerKind,
    pub package: Option<String>,
    pub name: Option<String>,
}

/// Coverage for one fact class.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ClassCoverage {
    pub fact_class: FactClass,
    pub coverage: CoverageStatus,
    pub limitation_refs: Vec<LimitationFactId>,
}

/// Requested, dependency, emitted, and per-class coverage surface.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CoverageReport {
    pub requested_fact_classes: Vec<FactClass>,
    pub dependency_fact_classes: Vec<FactClass>,
    pub emitted_fact_classes: Vec<FactClass>,
    pub classes: Vec<ClassCoverage>,
}

/// File classification and content identity.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FileFact {
    pub file_id: FileFactId,
    pub source: SourceReference,
    pub roles: Vec<FileRole>,
    pub package_names: Vec<String>,
    pub provenance_refs: Vec<ProvenanceFactId>,
}

/// One owner fact instance at one source anchor.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OwnerFact {
    pub owner_fact_id: OwnerFactId,
    pub logical_owner: LogicalOwner,
    pub file_ref: FileFactId,
    pub anchor: SourceAnchor,
    pub confidence: Confidence,
    pub provenance_refs: Vec<ProvenanceFactId>,
}

/// Observable changed-content surface.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ChangedContent {
    #[schemars(with = "ContentDigestSchema")]
    pub changed_text_digest: ContentDigest,
    pub changed_observable: Option<String>,
    pub missing_discriminator: Option<BehaviorHint>,
}

/// A changed behavior-bearing range bound to exact source and owner instances.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ChangeFact {
    pub change_id: ChangeFactId,
    pub file_ref: FileFactId,
    pub owner_ref: OwnerFactId,
    pub anchor: SourceAnchor,
    pub behavior_hint: BehaviorHint,
    pub changed_content: ChangedContent,
    pub provenance_refs: Vec<ProvenanceFactId>,
}

/// A discovered test file or test-level entry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TestFact {
    pub test_id: TestFactId,
    pub file_ref: FileFactId,
    pub framework: TestFramework,
    pub name: String,
    pub anchor: SourceAnchor,
    pub runner_hints: Vec<RunnerKind>,
    pub confidence: Confidence,
    pub provenance_refs: Vec<ProvenanceFactId>,
}

/// A subtest or named assertion group beneath a test.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubtestFact {
    pub subtest_id: SubtestFactId,
    pub test_ref: TestFactId,
    pub name: String,
    pub anchor: SourceAnchor,
    pub confidence: Confidence,
    pub provenance_refs: Vec<ProvenanceFactId>,
}

/// Structured oracle operands; actual, expected, and observed sink are distinct.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OracleOperands {
    pub actual_expression: Option<String>,
    pub expected_expression: Option<String>,
    pub observed_sink: Option<ObservedSink>,
}

/// A behaviorally observed sink expression with optional exact range.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ObservedSink {
    pub expression: String,
    pub range: Option<SourceRange>,
}

/// Observation domain for relevance that is not exact-sink alignment.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ObserverDomain {
    pub kind: ObserverDomainKind,
    pub range: Option<SourceRange>,
    pub candidate_sinks: Vec<ObservedSink>,
}

/// One oracle fact with explicit syntax, strength, operands, relevance, and domain.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OracleFact {
    pub oracle_id: OracleFactId,
    pub test_ref: TestFactId,
    pub subtest_ref: Option<SubtestFactId>,
    pub kind: OracleKind,
    pub strength: OracleStrength,
    pub target_owner_ref: Option<OwnerFactId>,
    pub operands: OracleOperands,
    pub relevance: OracleRelevance,
    pub observer_domain: Option<ObserverDomain>,
    pub anchor: SourceAnchor,
    pub confidence: Confidence,
    pub provenance_refs: Vec<ProvenanceFactId>,
}

/// Evidence relation among exact fact instances.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RelationFact {
    pub relation_id: RelationFactId,
    pub change_ref: ChangeFactId,
    pub owner_ref: OwnerFactId,
    pub test_ref: TestFactId,
    pub oracle_ref: Option<OracleFactId>,
    pub relation_kind: RelationKind,
    pub reachability_hint: ReachabilityHint,
    pub confidence: Confidence,
    pub provenance_refs: Vec<ProvenanceFactId>,
}

/// A semantic static-analysis boundary. It is not an operational limitation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SemanticBoundaryFact {
    pub boundary_id: BoundaryFactId,
    pub kind: SemanticBoundaryKind,
    pub file_ref: FileFactId,
    pub owner_ref: Option<OwnerFactId>,
    pub anchor: Option<SourceAnchor>,
    pub confidence: Confidence,
    pub provenance_refs: Vec<ProvenanceFactId>,
}

/// Candidate verification command, not evidence that execution occurred.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct VerifyCandidateFact {
    pub verify_candidate_id: VerifyCandidateFactId,
    pub runner: RunnerKind,
    pub argv: Vec<String>,
    pub scope: VerifyScope,
    pub test_ref: Option<TestFactId>,
    pub confidence: Confidence,
    pub preconditions: Vec<String>,
    pub provenance_refs: Vec<ProvenanceFactId>,
}

/// A typed reference to one fact instance for scoped limitations.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(tag = "fact_class", content = "fact_id", rename_all = "snake_case", deny_unknown_fields)]
pub enum FactInstanceRef {
    File(FileFactId),
    Owner(OwnerFactId),
    Change(ChangeFactId),
    Test(TestFactId),
    Subtest(SubtestFactId),
    Oracle(OracleFactId),
    Relation(RelationFactId),
    SemanticBoundary(BoundaryFactId),
    VerifyCandidate(VerifyCandidateFactId),
    Limitation(LimitationFactId),
    Provenance(ProvenanceFactId),
}

#[derive(Deserialize)]
struct FactInstanceRefSerde {
    fact_class: FactClass,
    fact_id: String,
    #[serde(flatten)]
    extra: BTreeMap<String, IgnoredAny>,
}

impl<'de> Deserialize<'de> for FactInstanceRef {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let reference = FactInstanceRefSerde::deserialize(deserializer)?;
        if let Some(field) = reference.extra.into_keys().next() {
            return Err(D::Error::custom(format!(
                "unknown field `{field}` in fact instance reference"
            )));
        }
        let fact_id = reference.fact_id;
        match reference.fact_class {
            FactClass::File => FileFactId::parse(fact_id).map(Self::File),
            FactClass::Owner => OwnerFactId::parse(fact_id).map(Self::Owner),
            FactClass::Change => ChangeFactId::parse(fact_id).map(Self::Change),
            FactClass::Test => TestFactId::parse(fact_id).map(Self::Test),
            FactClass::Subtest => SubtestFactId::parse(fact_id).map(Self::Subtest),
            FactClass::Oracle => OracleFactId::parse(fact_id).map(Self::Oracle),
            FactClass::Relation => RelationFactId::parse(fact_id).map(Self::Relation),
            FactClass::SemanticBoundary => {
                BoundaryFactId::parse(fact_id).map(Self::SemanticBoundary)
            }
            FactClass::VerifyCandidate => {
                VerifyCandidateFactId::parse(fact_id).map(Self::VerifyCandidate)
            }
            FactClass::Limitation => LimitationFactId::parse(fact_id).map(Self::Limitation),
            FactClass::Provenance => ProvenanceFactId::parse(fact_id).map(Self::Provenance),
        }
        .ok_or_else(|| {
            D::Error::custom(format!(
                "invalid fact_id for {:?} fact instance reference",
                reference.fact_class
            ))
        })
    }
}

/// Scope of an operational limitation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LimitationScope {
    pub level: LimitationScopeLevel,
    pub fact_class: Option<FactClass>,
    pub fact_ref: Option<FactInstanceRef>,
    #[schemars(with = "Option<LogicalSourceIdSchema>")]
    pub logical_source_id: Option<LogicalSourceId>,
    pub range: Option<SourceRange>,
}

/// Operational analysis limitation. Unknown codes remain visible here.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LimitationFact {
    pub limitation_id: LimitationFactId,
    #[schemars(with = "String")]
    pub code: OperationalLimitationCode,
    pub message: String,
    pub scope: LimitationScope,
    pub evidence_refs: Vec<FactInstanceRef>,
}

/// Exact source slice backing a provenance record.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProvenanceSubject {
    #[schemars(with = "Option<LogicalSourceIdSchema>")]
    pub logical_source_id: Option<LogicalSourceId>,
    pub logical_path: Option<LogicalPath>,
    pub range: Option<SourceRange>,
}

/// Typed provenance evidence; its range uses the same explicit coordinate contract.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProvenanceFact {
    pub provenance_id: ProvenanceFactId,
    pub source: ProvenanceSource,
    pub subject: ProvenanceSubject,
    pub confidence: Confidence,
}

/// All v2 fact families. Empty arrays are explicit and distinct from
/// `not_requested` coverage.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FactSet {
    pub files: Vec<FileFact>,
    pub owners: Vec<OwnerFact>,
    pub changes: Vec<ChangeFact>,
    pub tests: Vec<TestFact>,
    pub subtests: Vec<SubtestFact>,
    pub oracles: Vec<OracleFact>,
    pub relations: Vec<RelationFact>,
    pub semantic_boundaries: Vec<SemanticBoundaryFact>,
    pub verify_candidates: Vec<VerifyCandidateFact>,
    pub limitations: Vec<LimitationFact>,
    pub provenance: Vec<ProvenanceFact>,
}

/// Top-level `ripr-perl-facts-v2` envelope.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FactsPacketV2 {
    pub schema_version: WireSchemaVersion,
    pub packet_id: PacketId,
    pub packet_disposition: PacketDisposition,
    pub integrity: IntegritySurface,
    pub producer: ProducerIdentity,
    pub subject: PacketSubject,
    pub coverage: CoverageReport,
    pub facts: FactSet,
}
