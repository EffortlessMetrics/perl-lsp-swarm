// The canonical constructor and contract assertions intentionally exercise the
// complete flat wire-type namespace.
#[allow(clippy::wildcard_imports)]
use perl_ripr_facts_wire::*;
use perl_source_identity::{ContentDigest, LogicalSourceId, ProjectId, WorkspaceRootId};
use perl_test_must::{must_some_with, must_with};

pub const HEX0: &str = "0000000000000000000000000000000000000000000000000000000000000000";
pub const HEX1: &str = "1111111111111111111111111111111111111111111111111111111111111111";
pub const HEX2: &str = "2222222222222222222222222222222222222222222222222222222222222222";
pub const HEX3: &str = "3333333333333333333333333333333333333333333333333333333333333333";
pub const HEX4: &str = "4444444444444444444444444444444444444444444444444444444444444444";
pub const HEX5: &str = "5555555555555555555555555555555555555555555555555555555555555555";
pub const HEX6: &str = "6666666666666666666666666666666666666666666666666666666666666666";
pub const HEX7: &str = "7777777777777777777777777777777777777777777777777777777777777777";
pub const HEX8: &str = "8888888888888888888888888888888888888888888888888888888888888888";
pub const HEXA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
pub const HEXB: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
pub const HEXC: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
pub const HEXD: &str = "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd";
pub const HEXE: &str = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
pub const HEXF: &str = "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff";
pub const LIB_SOURCE_TEXT: &str = "package App::Discount;\nsub discount { 1 }\n";
pub const TEST_SOURCE_TEXT: &str = "use Test::More;\nis discount(), 1;\n";

pub fn parse_id<T>(value: Option<T>) -> T {
    must_some_with(value, "test fixture identity uses canonical digest shape")
}

pub fn logical_path(path: &str) -> LogicalPath {
    parse_id(LogicalPath::parse(path))
}

pub fn project() -> (ProjectId, WorkspaceRootId) {
    let project = ProjectId::from_canonical_name("example/perl-app");
    let root = WorkspaceRootId::from_project_and_root_key(&project, "fixture-root");
    (project, root)
}

pub fn logical_source(root: &WorkspaceRootId, path: &str) -> LogicalSourceId {
    LogicalSourceId::from_root_and_path(root, path)
}

pub fn digest(content: &str) -> ContentDigest {
    ContentDigest::of_bytes(content.as_bytes())
}

pub fn source(root: &WorkspaceRootId, path: &str, content: &str) -> SourceReference {
    SourceReference {
        logical_source_id: logical_source(root, path),
        logical_path: logical_path(path),
        content_digest: digest(content),
        generation: SourceGenerationWire::Known { label: "fixture-v1".to_owned() },
    }
}

pub fn positioned_range(
    start_byte: u64,
    end_byte: u64,
    start_line: u64,
    start_column: u64,
    end_line: u64,
    end_column: u64,
) -> SourceRange {
    SourceRange {
        byte: ByteRange { start_byte, end_byte },
        display: Some(DisplayRange {
            start: DisplayPosition { line: start_line, column: start_column },
            end: DisplayPosition { line: end_line, column: end_column },
            line_base: LineBase::One,
            column_base: ColumnBase::One,
            column_encoding: ColumnEncoding::Utf8Bytes,
        }),
    }
}

pub fn positioned_anchor(
    id_hex: &str,
    source: &SourceReference,
    start: u64,
    end: u64,
    start_line: u64,
    start_column: u64,
    end_line: u64,
    end_column: u64,
) -> SourceAnchor {
    SourceAnchor {
        source_anchor_id: parse_id(SourceAnchorId::from_sha256_hex(id_hex)),
        source: source.clone(),
        range: positioned_range(start, end, start_line, start_column, end_line, end_column),
    }
}

pub fn range(start_byte: u64, end_byte: u64) -> SourceRange {
    positioned_range(start_byte, end_byte, 1, 1, 1, end_byte - start_byte + 1)
}

pub fn anchor(id_hex: &str, source: &SourceReference, start: u64, end: u64) -> SourceAnchor {
    SourceAnchor {
        source_anchor_id: parse_id(SourceAnchorId::from_sha256_hex(id_hex)),
        source: source.clone(),
        range: range(start, end),
    }
}

pub fn provenance(hex: &str, source: &SourceReference) -> ProvenanceFact {
    ProvenanceFact {
        provenance_id: parse_id(ProvenanceFactId::from_sha256_hex(hex)),
        source: ProvenanceSource::Semantic,
        subject: ProvenanceSubject {
            logical_source_id: Some(source.logical_source_id.clone()),
            logical_path: Some(source.logical_path.clone()),
            range: Some(range(0, 8)),
        },
        confidence: Confidence::High,
    }
}

pub fn logical_owner() -> LogicalOwner {
    LogicalOwner {
        logical_owner_id: parse_id(LogicalOwnerId::from_sha256_hex(HEX1)),
        kind: OwnerKind::Sub,
        package: Some("App::Discount".to_owned()),
        name: Some("discount".to_owned()),
    }
}

pub fn owner_fact(
    owner_hex: &str,
    anchor_hex: &str,
    file_ref: FileFactId,
    source: &SourceReference,
    prov_ref: ProvenanceFactId,
    start: u64,
    end: u64,
) -> OwnerFact {
    OwnerFact {
        owner_fact_id: parse_id(OwnerFactId::from_sha256_hex(owner_hex)),
        logical_owner: logical_owner(),
        file_ref,
        anchor: anchor(anchor_hex, source, start, end),
        confidence: Confidence::High,
        provenance_refs: vec![prov_ref],
    }
}

pub fn all_classes() -> Vec<FactClass> {
    vec![
        FactClass::File,
        FactClass::Owner,
        FactClass::Change,
        FactClass::Test,
        FactClass::Subtest,
        FactClass::Oracle,
        FactClass::Relation,
        FactClass::SemanticBoundary,
        FactClass::VerifyCandidate,
        FactClass::Limitation,
        FactClass::Provenance,
    ]
}

pub fn fixture_packet() -> FactsPacketV2 {
    let (project_id, root_id) = project();
    let lib = source(&root_id, "lib/App/Discount.pm", LIB_SOURCE_TEXT);
    let test_source = source(&root_id, "t/discount.t", TEST_SOURCE_TEXT);
    let prov = provenance(HEX0, &lib);
    let prov_ref = prov.provenance_id.clone();
    let file_id = parse_id(FileFactId::from_sha256_hex(HEX2));
    let test_file_id = parse_id(FileFactId::from_sha256_hex(HEX3));
    let owner_id = parse_id(OwnerFactId::from_sha256_hex(HEX4));
    let test_id = parse_id(TestFactId::from_sha256_hex(HEX5));
    let subtest_id = parse_id(SubtestFactId::from_sha256_hex(HEX6));
    let oracle_id = parse_id(OracleFactId::from_sha256_hex(HEX7));
    let change_id = parse_id(ChangeFactId::from_sha256_hex(HEX8));

    let mut owner = owner_fact(HEX4, HEXA, file_id.clone(), &lib, prov_ref.clone(), 23, 41);
    owner.owner_fact_id = owner_id.clone();
    owner.anchor = positioned_anchor(HEXA, &lib, 23, 41, 2, 1, 2, 19);

    FactsPacketV2 {
        schema_version: WireSchemaVersion::V2,
        packet_id: parse_id(PacketId::from_sha256_hex(HEXB)),
        packet_disposition: PacketDisposition::Complete,
        integrity: IntegritySurface {
            schema_digest: must_with(
                try_generated_schema_digest(),
                "schema generation is part of the fixture construction seam",
            ),
            packet_digest: None,
            semantic_fingerprint: None,
            packet_digest_algorithm: DigestAlgorithm::Sha256,
            packet_digest_coverage:
                PacketDigestCoverage::CanonicalPacketExcludingNonAuthoritativeDiagnostics,
            semantic_fingerprint_classes: all_classes(),
        },
        producer: ProducerIdentity {
            name: "perl-ripr-facts".to_owned(),
            version: "0.17.0".to_owned(),
            build: ProducerBuildIdentity {
                package_name: "perl-ripr-facts".to_owned(),
                package_version: "0.17.0".to_owned(),
                source_revision: Some(RevisionReference::Commit(
                    "0123456789abcdef0123456789abcdef01234567".to_owned(),
                )),
                binary_digest: None,
            },
            capabilities: vec![
                ProducerCapability::Syntax,
                ProducerCapability::Workspace,
                ProducerCapability::TestFacts,
            ],
        },
        subject: PacketSubject {
            project: ProjectSubject {
                project_id: project_id.clone(),
                workspace_root_id: root_id.clone(),
                root_label: Some("fixture checkout".to_owned()),
            },
            diff: Some(DiffSubject {
                base: Some(RevisionReference::Commit(
                    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned(),
                )),
                head: Some(RevisionReference::Commit(
                    "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_owned(),
                )),
                diff_digest: Some(digest("diff --git a/lib/App/Discount.pm b/lib/App/Discount.pm")),
                provenance: RevisionProvenance::VerifiedRepository,
                rename_lineage: vec![RenameLineage {
                    previous_logical_source_id: logical_source(&root_id, "lib/Discount.pm"),
                    previous_path: logical_path("lib/Discount.pm"),
                    current_logical_source_id: lib.logical_source_id.clone(),
                    current_path: lib.logical_path.clone(),
                    previous_content_digest: Some(digest("old")),
                    current_content_digest: Some(lib.content_digest.clone()),
                }],
            }),
            snapshot: SnapshotIdentity {
                snapshot_id: parse_id(SnapshotId::from_sha256_hex(HEXC)),
                content_digest: Some(digest("snapshot")),
            },
            shard_set: Some(ShardSetIdentity {
                shard_set_id: parse_id(ShardSetId::from_sha256_hex(HEXD)),
                shard_count: 1,
                shard_index: 0,
            }),
        },
        coverage: CoverageReport {
            requested_fact_classes: all_classes(),
            dependency_fact_classes: vec![FactClass::File, FactClass::Owner],
            emitted_fact_classes: all_classes(),
            classes: all_classes()
                .iter()
                .map(|fact_class| ClassCoverage {
                    fact_class: *fact_class,
                    coverage: CoverageStatus::Complete,
                    limitation_refs: Vec::new(),
                })
                .collect(),
        },
        facts: FactSet {
            files: vec![
                FileFact {
                    file_id: file_id.clone(),
                    source: lib.clone(),
                    roles: vec![FileRole::Source],
                    package_names: vec!["App::Discount".to_owned()],
                    provenance_refs: vec![prov_ref.clone()],
                },
                FileFact {
                    file_id: test_file_id.clone(),
                    source: test_source.clone(),
                    roles: vec![FileRole::Test],
                    package_names: Vec::new(),
                    provenance_refs: vec![prov_ref.clone()],
                },
            ],
            owners: vec![owner.clone()],
            changes: vec![ChangeFact {
                change_id: change_id.clone(),
                file_ref: file_id.clone(),
                owner_ref: owner_id.clone(),
                anchor: positioned_anchor(HEXE, &lib, 38, 39, 2, 16, 2, 17),
                behavior_hint: BehaviorHint::ReturnValue,
                changed_content: ChangedContent {
                    changed_text_digest: digest("1"),
                    changed_observable: Some("return operand".to_owned()),
                    missing_discriminator: None,
                },
                provenance_refs: vec![prov_ref.clone()],
            }],
            tests: vec![TestFact {
                test_id: test_id.clone(),
                file_ref: test_file_id.clone(),
                framework: TestFramework::TestMore,
                name: "t/discount.t".to_owned(),
                anchor: positioned_anchor(HEXF, &test_source, 16, 33, 2, 1, 2, 18),
                runner_hints: vec![RunnerKind::Prove],
                confidence: Confidence::High,
                provenance_refs: vec![prov_ref.clone()],
            }],
            subtests: vec![SubtestFact {
                subtest_id: subtest_id.clone(),
                test_ref: test_id.clone(),
                name: "discount returns one".to_owned(),
                anchor: positioned_anchor(HEX0, &test_source, 16, 33, 2, 1, 2, 18),
                confidence: Confidence::High,
                provenance_refs: vec![prov_ref.clone()],
            }],
            oracles: vec![OracleFact {
                oracle_id: oracle_id.clone(),
                test_ref: test_id.clone(),
                subtest_ref: Some(subtest_id.clone()),
                kind: OracleKind::ExactReturnAssertion,
                strength: OracleStrength::StrongExact,
                target_owner_ref: Some(owner_id.clone()),
                operands: OracleOperands {
                    actual_expression: Some("discount()".to_owned()),
                    expected_expression: Some("1".to_owned()),
                    observed_sink: Some(ObservedSink {
                        expression: "is".to_owned(),
                        range: Some(positioned_range(16, 18, 2, 1, 2, 3)),
                    }),
                },
                relevance: OracleRelevance::ExactSink,
                observer_domain: None,
                anchor: positioned_anchor(HEX1, &test_source, 16, 33, 2, 1, 2, 18),
                confidence: Confidence::High,
                provenance_refs: vec![prov_ref.clone()],
            }],
            relations: vec![RelationFact {
                relation_id: parse_id(RelationFactId::from_sha256_hex(HEX2)),
                change_ref: change_id.clone(),
                owner_ref: owner_id.clone(),
                test_ref: test_id.clone(),
                oracle_ref: Some(oracle_id.clone()),
                relation_kind: RelationKind::DirectOwnerCall,
                reachability_hint: ReachabilityHint::Reachable,
                confidence: Confidence::High,
                provenance_refs: vec![prov_ref.clone()],
            }],
            semantic_boundaries: vec![SemanticBoundaryFact {
                boundary_id: parse_id(BoundaryFactId::from_sha256_hex(HEX3)),
                kind: SemanticBoundaryKind::DynamicDispatch,
                file_ref: file_id.clone(),
                owner_ref: Some(owner_id.clone()),
                anchor: Some(positioned_anchor(HEX4, &lib, 27, 35, 2, 5, 2, 13)),
                confidence: Confidence::Medium,
                provenance_refs: vec![prov_ref.clone()],
            }],
            verify_candidates: vec![VerifyCandidateFact {
                verify_candidate_id: parse_id(VerifyCandidateFactId::from_sha256_hex(HEX5)),
                runner: RunnerKind::Prove,
                argv: vec!["prove".to_owned(), "-l".to_owned(), "t/discount.t".to_owned()],
                scope: VerifyScope::File,
                test_ref: Some(test_id.clone()),
                confidence: Confidence::High,
                preconditions: vec!["perl runtime available".to_owned()],
                provenance_refs: vec![prov_ref.clone()],
            }],
            limitations: Vec::new(),
            provenance: vec![prov],
        },
    }
}
