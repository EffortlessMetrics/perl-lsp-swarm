#[path = "support/fixture_support.rs"]
mod fixture_support;

use fixture_support::{
    HEX0, HEX2, HEX4, HEX5, HEXA, HEXB, LIB_SOURCE_TEXT, TEST_SOURCE_TEXT, all_classes,
    fixture_packet, owner_fact, parse_id, project, source,
};
// The contract suite intentionally exercises the whole flat wire-type surface.
#[allow(clippy::wildcard_imports)]
use perl_ripr_facts_wire::*;
use perl_test_must::{must_err_with, must_some, must_some_with, must_with};
use serde_json::{Value, json};

const HEX9: &str = "9999999999999999999999999999999999999999999999999999999999999999";

fn packet_json() -> Value {
    must_with(serde_json::to_value(fixture_packet()), "typed fixture packet serializes")
}

#[test]
fn generated_schema_artifact_is_exact_and_fixture_is_schema_valid() {
    let generated =
        must_with(try_generated_schema_json_pretty(), "schema generation must be deterministic");
    let checked_in = must_with(
        std::fs::read_to_string("../../schemas/ripr-perl-facts-v2.schema.json"),
        "checked-in v2 schema artifact must exist",
    );
    assert_eq!(checked_in, generated, "schema artifact drifted from Rust types");

    let schema = must_with(serde_json::from_str::<Value>(&generated), "schema parses");
    let validator = must_with(jsonschema::validator_for(&schema), "schema compiles");
    assert!(validator.is_valid(&packet_json()), "typed canonical fixture must satisfy schema");
}

#[test]
fn closed_semantic_enum_values_round_trip_and_unknown_semantic_value_fails() {
    macro_rules! round_trip {
        ($ty:ty, $values:expr) => {
            for value in $values {
                let encoded = must_with(serde_json::to_value(value), "closed enum serializes");
                let decoded: $ty =
                    must_with(serde_json::from_value(encoded), "closed enum decodes");
                assert_eq!(decoded, value);
            }
        };
    }

    round_trip!(
        PacketDisposition,
        [PacketDisposition::Complete, PacketDisposition::Partial, PacketDisposition::Unavailable]
    );
    round_trip!(FactClass, all_classes());
    round_trip!(
        CoverageStatus,
        [
            CoverageStatus::Complete,
            CoverageStatus::Partial,
            CoverageStatus::Unavailable,
            CoverageStatus::NotRequested
        ]
    );
    round_trip!(
        OwnerKind,
        [
            OwnerKind::Package,
            OwnerKind::Sub,
            OwnerKind::Method,
            OwnerKind::Script,
            OwnerKind::ModuleInitializer,
            OwnerKind::TestSub,
            OwnerKind::Unknown
        ]
    );
    round_trip!(
        BehaviorHint,
        [
            BehaviorHint::PredicateBoundary,
            BehaviorHint::ReturnValue,
            BehaviorHint::ExceptionPath,
            BehaviorHint::HashOrObjectField,
            BehaviorHint::OutputObserver,
            BehaviorHint::WarnObserver,
            BehaviorHint::LogObserver,
            BehaviorHint::CallEffect,
            BehaviorHint::Unknown
        ]
    );
    round_trip!(
        SemanticBoundaryKind,
        [
            SemanticBoundaryKind::DynamicDispatch,
            SemanticBoundaryKind::ModuleResolutionUnknown,
            SemanticBoundaryKind::GeneratedSymbol,
            SemanticBoundaryKind::RoleComposition,
            SemanticBoundaryKind::MonkeypatchOrSymbolPatch,
            SemanticBoundaryKind::EvalOrStringCode,
            SemanticBoundaryKind::SymbolTableMutation,
            SemanticBoundaryKind::FrameworkIndirection,
            SemanticBoundaryKind::UnknownHelper,
            SemanticBoundaryKind::UnsupportedSyntax,
            SemanticBoundaryKind::MissingTestRunner,
            SemanticBoundaryKind::MissingDiffOwner,
            SemanticBoundaryKind::PacketIncomplete,
            SemanticBoundaryKind::Unknown
        ]
    );
    round_trip!(WireSchemaVersion, [WireSchemaVersion::V2]);
    round_trip!(DigestAlgorithm, [DigestAlgorithm::Sha256]);
    round_trip!(
        PacketDigestCoverage,
        [PacketDigestCoverage::CanonicalPacketExcludingNonAuthoritativeDiagnostics]
    );
    round_trip!(
        FileRole,
        [
            FileRole::Source,
            FileRole::Test,
            FileRole::Helper,
            FileRole::Generated,
            FileRole::Config,
            FileRole::Unknown
        ]
    );
    round_trip!(
        ProducerCapability,
        [ProducerCapability::Syntax, ProducerCapability::Workspace, ProducerCapability::TestFacts]
    );
    round_trip!(Confidence, [Confidence::Medium, Confidence::High]);
    round_trip!(
        TestFramework,
        [
            TestFramework::TestMore,
            TestFramework::Test2V0,
            TestFramework::Test2V1,
            TestFramework::Test2Suite,
            TestFramework::TestException,
            TestFramework::TestFatal,
            TestFramework::Unknown
        ]
    );
    round_trip!(
        RunnerKind,
        [
            RunnerKind::Prove,
            RunnerKind::Yath,
            RunnerKind::Carton,
            RunnerKind::Dzil,
            RunnerKind::Unknown
        ]
    );
    round_trip!(
        OracleKind,
        [
            OracleKind::ExactReturnAssertion,
            OracleKind::PredicateBoundaryAssertion,
            OracleKind::ExceptionObserver,
            OracleKind::HashOrObjectFieldAssertion,
            OracleKind::OutputObserver,
            OracleKind::WarnObserver,
            OracleKind::LogObserver,
            OracleKind::SmokeOk,
            OracleKind::MentionOnly,
            OracleKind::DiesOnly,
            OracleKind::UnknownHelper,
            OracleKind::DynamicFrameworkIndirection,
            OracleKind::Unknown
        ]
    );
    round_trip!(
        OracleStrength,
        [
            OracleStrength::StrongExact,
            OracleStrength::WeakSmoke,
            OracleStrength::WeakBroad,
            OracleStrength::MentionOnly,
            OracleStrength::Unknown
        ]
    );
    round_trip!(
        ObserverDomainKind,
        [
            ObserverDomainKind::ExactSink,
            ObserverDomainKind::CandidateSinks,
            ObserverDomainKind::BoundedRegion,
            ObserverDomainKind::ScopeObserver,
            ObserverDomainKind::Dynamic
        ]
    );
    round_trip!(
        RelationKind,
        [
            RelationKind::DirectOwnerCall,
            RelationKind::PackageReference,
            RelationKind::MethodReceiver,
            RelationKind::TestNameMatch,
            RelationKind::FileProximity,
            RelationKind::HelperCall,
            RelationKind::FixtureSetup,
            RelationKind::Unknown
        ]
    );
    round_trip!(
        ReachabilityHint,
        [
            ReachabilityHint::Reachable,
            ReachabilityHint::WeaklyReachable,
            ReachabilityHint::StaticUnknown
        ]
    );
    round_trip!(
        VerifyScope,
        [VerifyScope::Test, VerifyScope::File, VerifyScope::Suite, VerifyScope::Unknown]
    );
    round_trip!(
        ProvenanceSource,
        [
            ProvenanceSource::Syntax,
            ProvenanceSource::Semantic,
            ProvenanceSource::Workspace,
            ProvenanceSource::ModuleResolution,
            ProvenanceSource::TestDiscovery,
            ProvenanceSource::OracleExtraction,
            ProvenanceSource::RunnerDetection,
            ProvenanceSource::Diff,
            ProvenanceSource::OperatorConfig,
            ProvenanceSource::Unknown
        ]
    );
    round_trip!(
        RevisionProvenance,
        [
            RevisionProvenance::VerifiedRepository,
            RevisionProvenance::CallerAsserted,
            RevisionProvenance::Unverified,
            RevisionProvenance::NotApplicable
        ]
    );
    round_trip!(
        LimitationScopeLevel,
        [
            LimitationScopeLevel::Packet,
            LimitationScopeLevel::FactClass,
            LimitationScopeLevel::FactInstance,
            LimitationScopeLevel::LogicalSource
        ]
    );
    round_trip!(LineBase, [LineBase::Zero, LineBase::One]);
    round_trip!(ColumnBase, [ColumnBase::Zero, ColumnBase::One]);
    round_trip!(ColumnEncoding, [ColumnEncoding::Utf8Bytes, ColumnEncoding::Utf16CodeUnits]);
    round_trip!(
        OracleRelevance,
        [
            OracleRelevance::ExactSink,
            OracleRelevance::CandidateSink,
            OracleRelevance::BoundedRegion,
            OracleRelevance::ScopeObserver,
            OracleRelevance::Unlinked,
            OracleRelevance::Dynamic
        ]
    );

    assert!(
        serde_json::from_value::<SemanticBoundaryKind>(json!("future_semantic_boundary")).is_err(),
        "unknown closed semantic enum values must fail decoding"
    );
    assert!(
        serde_json::from_value::<FactClass>(json!("future_fact_class")).is_err(),
        "unknown fact class values must fail decoding"
    );
}

#[test]
fn unknown_operational_limitation_code_round_trips_visibly() {
    let code = OperationalLimitationCode::Unknown("future_backpressure_signal".to_owned());
    let encoded = must_with(serde_json::to_value(&code), "operational code serializes");
    assert_eq!(encoded, json!("future_backpressure_signal"));
    let decoded: OperationalLimitationCode =
        must_with(serde_json::from_value(encoded), "unknown operational code decodes");
    assert_eq!(decoded, code);

    let mut packet = fixture_packet();
    packet.packet_disposition = PacketDisposition::Partial;
    packet.facts.limitations.push(LimitationFact {
        limitation_id: parse_id(LimitationFactId::from_sha256_hex(HEX9)),
        code: code.clone(),
        message: "future producer limitation".to_owned(),
        scope: LimitationScope {
            level: LimitationScopeLevel::Packet,
            fact_class: None,
            fact_ref: None,
            logical_source_id: None,
            range: None,
        },
        evidence_refs: Vec::new(),
    });
    let value = must_with(serde_json::to_value(&packet), "partial packet serializes");
    let decoded_packet: FactsPacketV2 = must_with(
        serde_json::from_value(value),
        "packet with unknown operational limitation remains decodable",
    );
    assert_eq!(decoded_packet.facts.limitations[0].code, code);
}

#[test]
fn explicit_coordinate_basis_and_encodings_round_trip() {
    let zero_utf16 = SourceRange {
        byte: ByteRange { start_byte: 0, end_byte: 3 },
        display: Some(DisplayRange {
            start: DisplayPosition { line: 0, column: 0 },
            end: DisplayPosition { line: 0, column: 2 },
            line_base: LineBase::Zero,
            column_base: ColumnBase::Zero,
            column_encoding: ColumnEncoding::Utf16CodeUnits,
        }),
    };
    let encoded = must_with(serde_json::to_value(&zero_utf16), "range serializes");
    assert_eq!(encoded["display"]["line_base"], json!("zero"));
    assert_eq!(encoded["display"]["column_base"], json!("zero"));
    assert_eq!(encoded["display"]["column_encoding"], json!("utf16_code_units"));
    assert_eq!(encoded["byte"]["start_byte"], json!(0));
    let decoded: SourceRange = must_with(serde_json::from_value(encoded), "range decodes");
    assert_eq!(decoded, zero_utf16);

    assert!(
        serde_json::from_value::<SourceRange>(json!({
            "byte": {"start_byte": 0, "end_byte": 1},
            "display": {
                "start": {"line": 0, "column": 0},
                "end": {"line": 0, "column": 1},
                "column_base": "zero",
                "column_encoding": "utf8_bytes"
            }
        }))
        .is_err(),
        "display projection missing explicit line_base must fail decoding"
    );
}

#[test]
fn logical_owner_is_distinct_from_source_anchor_fact_instances() {
    let (_, root) = project();
    let source =
        source(&root, "lib/App/Discount.pm", "package App::Discount;\nsub discount { 1 }\n");
    let file_ref = parse_id(FileFactId::from_sha256_hex(HEX2));
    let prov = parse_id(ProvenanceFactId::from_sha256_hex(HEX0));
    let first = owner_fact(HEX4, HEXA, file_ref.clone(), &source, prov.clone(), 24, 48);
    let second = owner_fact(HEX5, HEXB, file_ref, &source, prov, 52, 78);

    assert_eq!(first.logical_owner, second.logical_owner);
    assert_ne!(first.owner_fact_id, second.owner_fact_id);
    assert_ne!(first.anchor.source_anchor_id, second.anchor.source_anchor_id);
    assert_ne!(first.anchor.range, second.anchor.range);
}

#[test]
fn renamed_source_lineage_is_explicitly_structured() {
    let packet = fixture_packet();
    let diff = must_some_with(packet.subject.diff, "fixture carries diff subject");
    assert_eq!(diff.rename_lineage.len(), 1);
    let lineage = &diff.rename_lineage[0];
    assert_eq!(lineage.previous_path.as_str(), "lib/Discount.pm");
    assert_eq!(lineage.current_path.as_str(), "lib/App/Discount.pm");
    assert_ne!(lineage.previous_logical_source_id, lineage.current_logical_source_id);
}

#[test]
fn complete_packet_may_carry_dynamic_boundary_and_coverage_is_class_scoped() {
    let packet = fixture_packet();
    assert_eq!(packet.packet_disposition, PacketDisposition::Complete);
    assert!(
        packet
            .facts
            .semantic_boundaries
            .iter()
            .any(|boundary| { boundary.kind == SemanticBoundaryKind::DynamicDispatch })
    );
    assert_eq!(packet.coverage.classes.len(), 11);
    assert!(packet.coverage.classes.iter().all(|class| class.coverage == CoverageStatus::Complete));
}

#[test]
fn partial_and_not_requested_coverage_are_distinct_from_complete_empty() {
    let mut packet = fixture_packet();
    packet.facts.limitations.push(LimitationFact {
        limitation_id: parse_id(LimitationFactId::from_sha256_hex(HEX9)),
        code: OperationalLimitationCode::PartialFactClassCoverage,
        message: "oracle coverage partial".to_owned(),
        scope: LimitationScope {
            level: LimitationScopeLevel::FactClass,
            fact_class: Some(FactClass::Oracle),
            fact_ref: None,
            logical_source_id: None,
            range: None,
        },
        evidence_refs: Vec::new(),
    });
    packet.coverage.classes = vec![
        ClassCoverage {
            fact_class: FactClass::Oracle,
            coverage: CoverageStatus::Partial,
            limitation_refs: vec![packet.facts.limitations[0].limitation_id.clone()],
        },
        ClassCoverage {
            fact_class: FactClass::VerifyCandidate,
            coverage: CoverageStatus::NotRequested,
            limitation_refs: Vec::new(),
        },
    ];
    packet.facts.verify_candidates.clear();
    packet.packet_disposition = PacketDisposition::Partial;

    let value = must_with(serde_json::to_value(&packet), "partial packet serializes");
    let decoded: FactsPacketV2 = must_with(serde_json::from_value(value), "partial packet decodes");
    assert_eq!(decoded.coverage.classes[0].coverage, CoverageStatus::Partial);
    assert_eq!(decoded.coverage.classes[1].coverage, CoverageStatus::NotRequested);
    assert!(decoded.facts.verify_candidates.is_empty());
}

#[test]
fn malformed_or_missing_references_are_rejected_by_serde_and_schema() {
    let mut malformed = packet_json();
    malformed["facts"]["changes"][0]["owner_ref"] = json!("not-an-owner-id");
    assert!(
        serde_json::from_value::<FactsPacketV2>(malformed.clone()).is_err(),
        "malformed owner reference fails serde decoding"
    );

    let generated = must_with(try_generated_schema_json_pretty(), "schema generation succeeds");
    let schema = must_with(serde_json::from_str::<Value>(&generated), "schema parses");
    let validator = must_with(jsonschema::validator_for(&schema), "schema compiles");
    assert!(!validator.is_valid(&malformed), "malformed owner reference fails schema");

    let mut missing = packet_json();
    let object = must_some(missing["facts"]["changes"][0].as_object()).clone();
    let mut changed = object;
    changed.remove("owner_ref");
    missing["facts"]["changes"][0] = Value::Object(changed);
    assert!(serde_json::from_value::<FactsPacketV2>(missing.clone()).is_err());
    assert!(!validator.is_valid(&missing), "missing owner reference fails schema");
}

#[test]
fn unknown_fields_and_unknown_schema_version_are_rejected() {
    let extra = packet_json();
    let object = must_some(extra.as_object()).clone();
    let mut changed = object;
    changed.insert("future_top_level".to_owned(), json!(true));
    assert!(
        serde_json::from_value::<FactsPacketV2>(Value::Object(changed)).is_err(),
        "unknown top-level fields must not be silently accepted by serde"
    );

    let mut wrong_version = packet_json();
    wrong_version["schema_version"] = json!("ripr-perl-facts-v3");
    assert!(
        serde_json::from_value::<FactsPacketV2>(wrong_version.clone()).is_err(),
        "unknown schema version fails closed"
    );

    let generated = must_with(try_generated_schema_json_pretty(), "schema generation succeeds");
    let schema = must_with(serde_json::from_str::<Value>(&generated), "schema parses");
    let validator = must_with(jsonschema::validator_for(&schema), "schema compiles");
    assert!(!validator.is_valid(&wrong_version), "wrong schema version fails schema");
}

#[test]
fn tagged_wire_objects_reject_foreign_fields_in_serde_and_schema() {
    let generated = must_with(try_generated_schema_json_pretty(), "schema generation succeeds");
    let schema = must_with(serde_json::from_str::<Value>(&generated), "schema parses");
    let schema_valid = |definition: &str, value: &Value| {
        assert!(schema.pointer(&format!("/$defs/{definition}")).is_some());
        let targeted = json!({
            "$defs": schema.pointer("/$defs").cloned().unwrap_or_else(|| json!({})),
            "$ref": format!("#/$defs/{definition}"),
        });
        let validator = must_with(jsonschema::validator_for(&targeted), "tagged schema compiles");
        validator.is_valid(value)
    };

    let known_generation = json!({"kind": "known", "label": "fixture-v1"});
    let known_generation_foreign =
        json!({"kind": "known", "label": "fixture-v1", "future_field": true});
    let unknown_generation = json!({"kind": "unknown"});
    let unknown_generation_foreign = json!({"kind": "unknown", "future_field": true});
    let unknown_generation_null_label = json!({"kind": "unknown", "label": null});
    for value in [&known_generation, &unknown_generation] {
        assert!(serde_json::from_value::<SourceGenerationWire>(value.clone()).is_ok());
        assert!(schema_valid("SourceGenerationWire", value));
    }
    for value in
        [&known_generation_foreign, &unknown_generation_foreign, &unknown_generation_null_label]
    {
        assert!(
            serde_json::from_value::<SourceGenerationWire>(value.clone()).is_err(),
            "foreign generation field must not be erased by serde: {value}"
        );
        assert!(
            !schema_valid("SourceGenerationWire", value),
            "foreign generation field must fail schema: {value}"
        );
    }

    for (fact_class, prefix) in [
        ("file", "file"),
        ("owner", "owner"),
        ("change", "change"),
        ("test", "test"),
        ("subtest", "subtest"),
        ("oracle", "oracle"),
        ("relation", "relation"),
        ("semantic_boundary", "boundary"),
        ("verify_candidate", "verify"),
        ("limitation", "limitation"),
        ("provenance", "prov"),
    ] {
        let valid_ref = json!({
            "fact_class": fact_class,
            "fact_id": format!("{prefix}:sha256:{HEX0}"),
        });
        let foreign_ref = json!({
            "fact_class": fact_class,
            "fact_id": format!("{prefix}:sha256:{HEX0}"),
            "future_field": true,
        });
        assert!(serde_json::from_value::<FactInstanceRef>(valid_ref.clone()).is_ok());
        assert!(schema_valid("FactInstanceRef", &valid_ref));
        assert!(
            serde_json::from_value::<FactInstanceRef>(foreign_ref.clone()).is_err(),
            "foreign fact-reference field must not be erased by serde: {foreign_ref}"
        );
        assert!(!schema_valid("FactInstanceRef", &foreign_ref));
    }

    let commit_revision = json!({"kind": "commit", "reference": HEXA});
    let commit_revision_foreign =
        json!({"kind": "commit", "reference": HEXA, "future_field": true});
    let symbolic_revision = json!({"kind": "symbolic_ref", "reference": "origin/main"});
    let symbolic_revision_foreign =
        json!({"kind": "symbolic_ref", "reference": "origin/main", "future_field": true});
    let unresolved_revision = json!({"kind": "unresolved"});
    let unresolved_revision_foreign = json!({"kind": "unresolved", "future_field": true});
    let unresolved_revision_null_reference = json!({"kind": "unresolved", "reference": null});
    for value in [&commit_revision, &symbolic_revision, &unresolved_revision] {
        assert!(serde_json::from_value::<RevisionReference>(value.clone()).is_ok());
        assert!(schema_valid("RevisionReference", value));
    }
    for value in [
        &commit_revision_foreign,
        &symbolic_revision_foreign,
        &unresolved_revision_foreign,
        &unresolved_revision_null_reference,
    ] {
        assert!(
            serde_json::from_value::<RevisionReference>(value.clone()).is_err(),
            "foreign revision field must not be erased by serde: {value}"
        );
        assert!(
            !schema_valid("RevisionReference", value),
            "foreign revision field must fail schema: {value}"
        );
    }

    let object_generation = json!({"kind": {"unknown": null}});
    let object_fact_ref = json!({
        "fact_class": {"file": null},
        "fact_id": format!("file:sha256:{HEX0}"),
    });
    let object_revision = json!({"kind": {"commit": null}, "reference": HEXA});
    assert!(serde_json::from_value::<SourceGenerationWire>(object_generation.clone()).is_err());
    assert!(serde_json::from_value::<FactInstanceRef>(object_fact_ref.clone()).is_err());
    assert!(serde_json::from_value::<RevisionReference>(object_revision.clone()).is_err());
    assert!(!schema_valid("SourceGenerationWire", &object_generation));
    assert!(!schema_valid("FactInstanceRef", &object_fact_ref));
    assert!(!schema_valid("RevisionReference", &object_revision));

    let object_disposition = json!({"complete": null});
    let object_fact_class = json!({"file": null});
    let object_line_base = json!({"zero": null});
    assert!(serde_json::from_value::<PacketDisposition>(object_disposition.clone()).is_err());
    assert!(serde_json::from_value::<FactClass>(object_fact_class.clone()).is_err());
    assert!(serde_json::from_value::<LineBase>(object_line_base.clone()).is_err());
    assert!(!schema_valid("PacketDisposition", &object_disposition));
    assert!(!schema_valid("FactClass", &object_fact_class));
    assert!(!schema_valid("LineBase", &object_line_base));
}

#[test]
fn revision_reference_checked_serialization_matches_schema_cases() {
    let commit40 = &HEXA[..40];
    for (value, expected) in [
        (
            RevisionReference::Commit(commit40.to_owned()),
            json!({"kind": "commit", "reference": commit40}),
        ),
        (RevisionReference::Commit(HEXA.to_owned()), json!({"kind": "commit", "reference": HEXA})),
        (
            RevisionReference::SymbolicRef("main".to_owned()),
            json!({"kind": "symbolic_ref", "reference": "main"}),
        ),
        (RevisionReference::Unresolved, json!({"kind": "unresolved"})),
    ] {
        let encoded = must_with(
            serde_json::to_value(&value),
            "valid constructed revision reference serializes",
        );
        assert_eq!(encoded, expected);
        let decoded: RevisionReference = must_with(
            serde_json::from_value(encoded),
            "valid constructed revision reference round-trips",
        );
        assert_eq!(decoded, value);
    }

    for (value, fragment) in [
        (
            RevisionReference::Commit("main".to_owned()),
            "commit revision reference must be exactly 40 or 64 lowercase hex digits",
        ),
        (
            RevisionReference::SymbolicRef(String::new()),
            "symbolic revision reference must not be empty",
        ),
    ] {
        let error = must_err_with(
            serde_json::to_value(&value),
            "invalid constructed revision reference fails serialization",
        );
        assert!(
            error.to_string().contains(fragment),
            "invalid revision serialization failed for the wrong reason: {error}"
        );
    }
}

#[test]
fn positive_fixture_files_round_trip_and_satisfy_generated_schema() {
    let canonical = must_with(
        serde_json::to_string_pretty(&fixture_packet()),
        "canonical typed fixture serializes",
    ) + "\n";
    assert_eq!(
        include_str!("fixtures/positive/complete-dynamic-boundary.json"),
        canonical,
        "positive complete fixture drifted from canonical typed construction"
    );

    let generated = must_with(try_generated_schema_json_pretty(), "schema generation succeeds");
    let schema = must_with(serde_json::from_str::<Value>(&generated), "schema parses");
    let validator = must_with(jsonschema::validator_for(&schema), "schema compiles");

    for path in [
        "fixtures/positive/complete-dynamic-boundary.json",
        "fixtures/positive/partial-unknown-operational-limitation.json",
    ] {
        let text = include_str!("fixtures/positive/complete-dynamic-boundary.json");
        let text = if path.ends_with("partial-unknown-operational-limitation.json") {
            include_str!("fixtures/positive/partial-unknown-operational-limitation.json")
        } else {
            text
        };
        let value: Value = must_with(serde_json::from_str(text), "positive fixture parses");
        let packet: FactsPacketV2 =
            must_with(serde_json::from_value(value.clone()), "positive fixture decodes");
        assert!(validator.is_valid(&value), "positive fixture {path} satisfies generated schema");
        assert_eq!(packet.schema_version, WireSchemaVersion::V2);
    }

    let partial_text =
        include_str!("fixtures/positive/partial-unknown-operational-limitation.json");
    let partial: FactsPacketV2 =
        must_with(serde_json::from_str(partial_text), "partial fixture decodes");
    assert_eq!(
        partial.facts.limitations[0].code,
        OperationalLimitationCode::Unknown("future_operational_code".to_owned())
    );
}

#[test]
fn positive_fixture_ranges_fit_their_source_content() {
    let packet = fixture_packet();
    let lib_len = LIB_SOURCE_TEXT.len() as u64;
    let test_len = TEST_SOURCE_TEXT.len() as u64;

    for range in [
        packet.facts.owners[0].anchor.range.byte.clone(),
        packet.facts.changes[0].anchor.range.byte.clone(),
        must_some(packet.facts.semantic_boundaries[0].anchor.clone()).range.byte,
    ] {
        assert!(range.start_byte <= range.end_byte, "lib range {range:?} is inverted");
        assert!(range.end_byte <= lib_len, "lib range {range:?} exceeds fixture source");
    }
    for range in [
        packet.facts.tests[0].anchor.range.byte.clone(),
        packet.facts.subtests[0].anchor.range.byte.clone(),
        packet.facts.oracles[0].anchor.range.byte.clone(),
    ] {
        assert!(range.start_byte <= range.end_byte, "test range {range:?} is inverted");
        assert!(range.end_byte <= test_len, "test range {range:?} exceeds fixture source");
    }
    assert_eq!(packet.facts.owners[0].anchor.range.byte.end_byte, 41);
    assert_eq!(
        packet.facts.semantic_boundaries[0].anchor.as_ref().map(|a| a.range.byte.end_byte),
        Some(35)
    );
}

#[test]
fn logical_path_schema_matches_canonical_parser_on_edge_spellings() {
    let generated = must_with(try_generated_schema_json_pretty(), "schema generation succeeds");
    let schema = must_with(serde_json::from_str::<Value>(&generated), "schema parses");
    let logical_schema = must_some_with(
        schema.pointer("/$defs/LogicalPath").cloned(),
        "generated schema has LogicalPath definition",
    );
    let validator =
        must_with(jsonschema::validator_for(&logical_schema), "LogicalPath schema compiles");

    for (path, expected) in [
        ("lib/Foo.pm", true),
        ("a", true),
        (".foo", true),
        ("..foo", true),
        ("...", true),
        ("lib/.hidden", true),
        ("lib/.../x", true),
        ("C:", false),
        ("c:/x", false),
        ("/lib", false),
        ("lib//x", false),
        ("lib/", false),
        ("./lib", false),
        ("lib/./x", false),
        ("../x", false),
        ("lib/../x", false),
        ("a\\b", false),
        ("a\u{7f}b", false),
        ("a\u{85}b", false),
    ] {
        assert_eq!(LogicalPath::parse(path).is_some(), expected, "parser parity for {path:?}");
        assert_eq!(validator.is_valid(&json!(path)), expected, "schema parity for {path:?}");
    }
}

#[test]
fn out_of_range_u64_coordinate_is_rejected_by_serde_and_generated_schema() {
    let generated = must_with(try_generated_schema_json_pretty(), "schema generation succeeds");
    let schema = must_with(serde_json::from_str::<Value>(&generated), "schema parses");
    let validator = must_with(jsonschema::validator_for(&schema), "schema compiles");
    let text = include_str!("fixtures/positive/complete-dynamic-boundary.json").replacen(
        r#""start_byte": 23"#,
        r#""start_byte": 18446744073709551616"#,
        1,
    );
    let value: Value = must_with(serde_json::from_str(&text), "mutated fixture is JSON");

    assert!(serde_json::from_value::<FactsPacketV2>(value.clone()).is_err());
    assert!(!validator.is_valid(&value), "schema must reject coordinates outside u64");
}

#[test]
fn negative_fixture_files_are_rejected_by_serde_and_generated_schema() {
    let generated = must_with(try_generated_schema_json_pretty(), "schema generation succeeds");
    let schema = must_with(serde_json::from_str::<Value>(&generated), "schema parses");
    let validator = must_with(jsonschema::validator_for(&schema), "schema compiles");

    for (path, text, serde_fragment) in [
        (
            "malformed-owner-ref",
            include_str!("fixtures/negative/malformed-owner-ref.json"),
            "invalid OwnerFactId",
        ),
        (
            "missing-owner-ref",
            include_str!("fixtures/negative/missing-owner-ref.json"),
            "missing field `owner_ref`",
        ),
        (
            "unknown-semantic-boundary-kind",
            include_str!("fixtures/negative/unknown-semantic-boundary-kind.json"),
            "unknown variant `future_semantic_boundary`",
        ),
        (
            "missing-display-line-base",
            include_str!("fixtures/negative/missing-display-line-base.json"),
            "missing field `line_base`",
        ),
        (
            "unknown-top-level-field",
            include_str!("fixtures/negative/unknown-top-level-field.json"),
            "unknown field `future_top_level`",
        ),
        (
            "wrong-schema-version",
            include_str!("fixtures/negative/wrong-schema-version.json"),
            "unknown variant `ripr-perl-facts-v3`",
        ),
        (
            "noncanonical-logical-path",
            include_str!("fixtures/negative/noncanonical-logical-path.json"),
            "invalid root-relative logical path",
        ),
        (
            "unresolved-revision-reference-payload",
            include_str!("fixtures/negative/unresolved-revision-reference-payload.json"),
            "expected unit variant RevisionReferenceSerde::Unresolved",
        ),
        (
            "symbolic-revision-as-commit",
            include_str!("fixtures/negative/symbolic-revision-as-commit.json"),
            "commit revision reference must be exactly 40 or 64 lowercase hex digits",
        ),
        (
            "unknown-nested-field",
            include_str!("fixtures/negative/unknown-nested-field.json"),
            "unknown field `unexpected_nested`",
        ),
    ] {
        let value: Value = must_with(serde_json::from_str(text), "negative fixture is JSON");
        let serde_error = must_err_with(
            serde_json::from_value::<FactsPacketV2>(value.clone()),
            "negative fixture fails serde decoding",
        );
        assert!(
            serde_error.to_string().contains(serde_fragment),
            "negative fixture {path} failed for the wrong reason: {serde_error}"
        );
        assert_eq!(
            value.pointer("/integrity/schema_digest"),
            Some(&json!(must_with(try_generated_schema_digest(), "schema digest succeeds"))),
            "negative fixture {path} must carry the current schema digest"
        );
        assert!(!validator.is_valid(&value), "negative fixture {path} must fail generated schema");
    }
}
