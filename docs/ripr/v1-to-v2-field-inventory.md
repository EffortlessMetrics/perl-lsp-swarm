# `ripr-perl-facts-v1` to `ripr-perl-facts-v2` field inventory

Controlling issues: perl-lsp-swarm#8134 and perl-lsp-swarm#9274.

Every decision-bearing v1 leaf field is accounted for. Object and array container names are represented by their leaf rows. `preserve` means the semantic proposition survives, often with stronger typed validation; `rename` means the same proposition moves to an unambiguous v2 name; `split` means one v1 string/position is represented by distinct typed v2 fields; `remove` means the proposition is intentionally no longer part of the v2 wire because the canonical type system makes it unnecessary.

| v1 JSON pointer | disposition | v2 authority |
|---|---|---|
| `/schema_version` | preserve | `/schema_version`; value changes to `ripr-perl-facts-v2` and remains fail-closed |
| `/packet_id` | preserve | `/packet_id` as validated `PacketId` |
| `/packet_status` | rename | `/packet_disposition`; `complete`/`partial`/`unavailable` semantics retained |
| `/packet_fingerprint` | split | `/integrity/packet_digest`, `/integrity/semantic_fingerprint`, algorithm, and coverage are explicit |
| `/producer/name` | preserve | `/producer/name` |
| `/producer/version` | preserve | `/producer/version`; `/producer/build/*` adds exact build identity |
| `/producer/capabilities` | split | coarse `/producer/capabilities` (`syntax`/`workspace`/`test_facts`) plus explicit `/coverage/*_fact_classes`; v1 extension strings such as `oracle_matcher_grading` have no v2 closed-vocabulary equivalent yet |
| `/root/repo_relative` | remove | canonical root-relative logical paths make a packet-level path-style string unnecessary |
| `/root/vcs_head` | split | `/subject/diff/head` plus explicit revision provenance |
| `/root/path_style` | remove | v2 logical paths are canonical root-relative by type |
| `/input/base` | preserve | `/subject/diff/base` as typed `RevisionReference` |
| `/input/head` | preserve | `/subject/diff/head` as typed `RevisionReference` |
| `/input/diff_id` | rename | `/subject/diff/diff_digest` as validated `ContentDigest` |
| `/input/requested_fact_classes` | split | `/coverage/requested_fact_classes` as typed `FactClass` values; v1 elements map explicitly: `files`→`file`, `owners`→`owner`, `changes`→`change`, `tests`→`test`, `oracles`→`oracle`, `relations`→`relation`, `dynamic_boundaries`→`semantic_boundary`, `verify_commands`→`verify_candidate`, `limitations`→`limitation`, and `provenance`→`provenance`; arrays cannot be copied unchanged |
| `/files[]/file_id` | preserve | `/facts/files[]/file_id` as validated `FileFactId` |
| `/files[]/path` | rename | `/facts/files[]/source/logical_path` as validated root-relative `LogicalPath` |
| `/files[]/role` | rename | `/facts/files[]/roles` as typed `FileRole` values |
| `/files[]/digest` | rename | `/facts/files[]/source/content_digest` as validated `ContentDigest` |
| `/files[]/package_names` | preserve | `/facts/files[]/package_names` |
| `/files[]/provenance_refs` | preserve | same references as typed `ProvenanceFactId` arrays |
| `/owners[]/owner_id` | split | `/facts/owners[]/owner_fact_id` plus `/logical_owner/logical_owner_id` |
| `/owners[]/file_id` | rename | `/facts/owners[]/file_ref` as typed `FileFactId` |
| `/owners[]/kind` | preserve | `/facts/owners[]/logical_owner/kind` as typed `OwnerKind` |
| `/owners[]/package` | preserve | `/facts/owners[]/logical_owner/package` |
| `/owners[]/name` | preserve | `/facts/owners[]/logical_owner/name` |
| `/owners[]/range/start_line` | split | `/facts/owners[]/anchor/range`; authoritative byte offsets plus explicit display line base, column base, and encoding |
| `/owners[]/range/start_column` | split | `/facts/owners[]/anchor/range`; authoritative byte offsets plus explicit display line base, column base, and encoding |
| `/owners[]/range/end_line` | split | `/facts/owners[]/anchor/range`; authoritative byte offsets plus explicit display line base, column base, and encoding |
| `/owners[]/range/end_column` | split | `/facts/owners[]/anchor/range`; authoritative byte offsets plus explicit display line base, column base, and encoding |
| `/owners[]/confidence` | preserve | same semantic value as typed `Confidence` |
| `/owners[]/provenance_refs` | preserve | same references as typed `ProvenanceFactId` arrays |
| `/changes[]/change_id` | preserve | `/facts/changes[]/change_id` as validated `ChangeFactId` |
| `/changes[]/file_id` | rename | `/facts/changes[]/file_ref` as typed `FileFactId` |
| `/changes[]/owner_id` | rename | `/facts/changes[]/owner_ref` as typed owner fact-instance `OwnerFactId` |
| `/changes[]/range/start_line` | split | `/facts/changes[]/anchor/range`; authoritative byte offsets plus explicit display line base, column base, and encoding |
| `/changes[]/range/start_column` | split | `/facts/changes[]/anchor/range`; authoritative byte offsets plus explicit display line base, column base, and encoding |
| `/changes[]/range/end_line` | split | `/facts/changes[]/anchor/range`; authoritative byte offsets plus explicit display line base, column base, and encoding |
| `/changes[]/range/end_column` | split | `/facts/changes[]/anchor/range`; authoritative byte offsets plus explicit display line base, column base, and encoding |
| `/changes[]/behavior_hint` | preserve | `/facts/changes[]/behavior_hint` as typed `BehaviorHint` |
| `/changes[]/changed_text_digest` | preserve | `/facts/changes[]/changed_content/changed_text_digest` |
| `/changes[]/changed_observable` | preserve | `/facts/changes[]/changed_content/changed_observable` |
| `/changes[]/missing_discriminator` | split | `/facts/changes[]/changed_content/missing_discriminator` as closed `BehaviorHint` or null; free text with no closed-vocabulary equivalent is not directly decodable and requires producer-side migration or omission |
| `/changes[]/provenance_refs` | preserve | same references as typed `ProvenanceFactId` arrays |
| `/tests[]/test_id` | preserve | `/facts/tests[]/test_id` as validated `TestFactId` |
| `/tests[]/file_id` | rename | `/facts/tests[]/file_ref` as typed `FileFactId` |
| `/tests[]/framework` | preserve | `/facts/tests[]/framework` as typed `TestFramework` |
| `/tests[]/name` | preserve | `/facts/tests[]/name` |
| `/tests[]/range/start_line` | split | `/facts/tests[]/anchor/range`; authoritative byte offsets plus explicit display line base, column base, and encoding |
| `/tests[]/range/start_column` | split | `/facts/tests[]/anchor/range`; authoritative byte offsets plus explicit display line base, column base, and encoding |
| `/tests[]/range/end_line` | split | `/facts/tests[]/anchor/range`; authoritative byte offsets plus explicit display line base, column base, and encoding |
| `/tests[]/range/end_column` | split | `/facts/tests[]/anchor/range`; authoritative byte offsets plus explicit display line base, column base, and encoding |
| `/tests[]/runner_hints` | preserve | `/facts/tests[]/runner_hints` as typed `RunnerKind` values |
| `/tests[]/confidence` | preserve | same semantic value as typed `Confidence` |
| `/tests[]/provenance_refs` | preserve | same references as typed `ProvenanceFactId` arrays |
| `/oracles[]/oracle_id` | preserve | `/facts/oracles[]/oracle_id` as validated `OracleFactId` |
| `/oracles[]/test_id` | rename | `/facts/oracles[]/test_ref` as typed `TestFactId` |
| `/oracles[]/kind` | preserve | `/facts/oracles[]/kind` as typed `OracleKind` |
| `/oracles[]/strength` | preserve | `/facts/oracles[]/strength` as typed `OracleStrength` |
| `/oracles[]/target_owner_id` | rename | `/facts/oracles[]/target_owner_ref` as typed `OwnerFactId` |
| `/oracles[]/expression` | rename | `/facts/oracles[]/operands/actual_expression` |
| `/oracles[]/observed_sink` | split | `/facts/oracles[]/operands/observed_sink/expression` and optional range |
| `/oracles[]/expected_expression` | preserve | `/facts/oracles[]/operands/expected_expression` |
| `/oracles[]/range/start_line` | split | `/facts/oracles[]/anchor/range`; authoritative byte offsets plus explicit display line base, column base, and encoding |
| `/oracles[]/range/start_column` | split | `/facts/oracles[]/anchor/range`; authoritative byte offsets plus explicit display line base, column base, and encoding |
| `/oracles[]/range/end_line` | split | `/facts/oracles[]/anchor/range`; authoritative byte offsets plus explicit display line base, column base, and encoding |
| `/oracles[]/range/end_column` | split | `/facts/oracles[]/anchor/range`; authoritative byte offsets plus explicit display line base, column base, and encoding |
| `/oracles[]/confidence` | preserve | same semantic value as typed `Confidence` |
| `/oracles[]/provenance_refs` | preserve | same references as typed `ProvenanceFactId` arrays |
| `/relations[]/relation_id` | preserve | `/facts/relations[]/relation_id` as validated `RelationFactId` |
| `/relations[]/change_id` | rename | `/facts/relations[]/change_ref` as typed `ChangeFactId` |
| `/relations[]/owner_id` | rename | `/facts/relations[]/owner_ref` as typed `OwnerFactId` |
| `/relations[]/test_id` | rename | `/facts/relations[]/test_ref` as typed `TestFactId` |
| `/relations[]/oracle_id` | rename | `/facts/relations[]/oracle_ref` as typed `OracleFactId` |
| `/relations[]/relation_kind` | preserve | `/facts/relations[]/relation_kind` as typed `RelationKind` |
| `/relations[]/reachability_hint` | preserve | `/facts/relations[]/reachability_hint` as typed `ReachabilityHint` |
| `/relations[]/confidence` | preserve | same semantic value as typed `Confidence` |
| `/relations[]/provenance_refs` | preserve | same references as typed `ProvenanceFactId` arrays |
| `/dynamic_boundaries[]/boundary_id` | preserve | `/facts/semantic_boundaries[]/boundary_id` as validated `BoundaryFactId` |
| `/dynamic_boundaries[]/kind` | rename | `/facts/semantic_boundaries[]/kind` as closed `SemanticBoundaryKind` |
| `/dynamic_boundaries[]/file_id` | rename | `/facts/semantic_boundaries[]/file_ref` as typed `FileFactId` |
| `/dynamic_boundaries[]/owner_id` | rename | `/facts/semantic_boundaries[]/owner_ref` as typed `OwnerFactId` |
| `/dynamic_boundaries[]/range/start_line` | split | optional `/facts/semantic_boundaries[]/anchor/range`; authoritative byte offsets plus explicit display line base, column base, and encoding |
| `/dynamic_boundaries[]/range/start_column` | split | optional `/facts/semantic_boundaries[]/anchor/range`; authoritative byte offsets plus explicit display line base, column base, and encoding |
| `/dynamic_boundaries[]/range/end_line` | split | optional `/facts/semantic_boundaries[]/anchor/range`; authoritative byte offsets plus explicit display line base, column base, and encoding |
| `/dynamic_boundaries[]/range/end_column` | split | optional `/facts/semantic_boundaries[]/anchor/range`; authoritative byte offsets plus explicit display line base, column base, and encoding |
| `/dynamic_boundaries[]/confidence` | preserve | same semantic value as typed `Confidence` |
| `/dynamic_boundaries[]/provenance_refs` | preserve | same references as typed `ProvenanceFactId` arrays |
| `/verify_commands[]/command_id` | rename | `/facts/verify_candidates[]/verify_candidate_id` as validated `VerifyCandidateFactId` |
| `/verify_commands[]/runner` | preserve | `/facts/verify_candidates[]/runner` as typed `RunnerKind` |
| `/verify_commands[]/argv` | preserve | `/facts/verify_candidates[]/argv` |
| `/verify_commands[]/scope` | preserve | `/facts/verify_candidates[]/scope` as typed `VerifyScope` |
| `/verify_commands[]/test_id` | rename | `/facts/verify_candidates[]/test_ref` as typed `TestFactId` |
| `/verify_commands[]/confidence` | preserve | same semantic value as typed `Confidence` |
| `/verify_commands[]/preconditions` | preserve | `/facts/verify_candidates[]/preconditions` |
| `/verify_commands[]/provenance_refs` | preserve | same references as typed `ProvenanceFactId` arrays |
| `/limitations[]/limitation_id` | preserve | `/facts/limitations[]/limitation_id` as validated `LimitationFactId` |
| `/limitations[]/kind` | rename | `/facts/limitations[]/code` as visible forward-compatible `OperationalLimitationCode` |
| `/limitations[]/message` | preserve | `/facts/limitations[]/message` |
| `/limitations[]/evidence_refs` | split | `/facts/limitations[]/evidence_refs` as typed `FactInstanceRef` values; v1 path-shaped or loosely typed evidence strings require producer-side migration rather than direct decoding |
| `/provenance[]/provenance_id` | preserve | `/facts/provenance[]/provenance_id` as validated `ProvenanceFactId` |
| `/provenance[]/source` | preserve | `/facts/provenance[]/source` as typed `ProvenanceSource` |
| `/provenance[]/file_id` | split | `/facts/provenance[]/subject/logical_source_id` and `logical_path` |
| `/provenance[]/range` | split | `/facts/provenance[]/subject/range` as structured byte/display range |
| `/provenance[]/confidence` | preserve | `/facts/provenance[]/confidence` |

## Coverage-only additions

v2 adds fields with no v1 leaf because they are required to make identity, coverage, and digest interpretation explicit rather than implicit: producer build identity, canonical project/root IDs, snapshot and shard-set IDs, revision provenance, dependency and emitted fact classes, per-class coverage, source-anchor IDs, subtest facts, oracle relevance/observer domain, limitation scope, schema digest, and digest algorithm/coverage. These are generated into `schemas/ripr-perl-facts-v2.schema.json` from the Rust types and are covered by `crates/perl-ripr-facts-wire/tests/contract.rs`.
