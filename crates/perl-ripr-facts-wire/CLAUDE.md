# CLAUDE.md (perl-ripr-facts-wire)

## Role

Typed dependency-light authority for the `ripr-perl-facts-v2` producer/consumer
wire contract. Public API surface by design within the workspace, but
`publish = false` until the cross-repository packaging owner chooses and proves
a distribution seam.

## Owns

- The v2 envelope, packet disposition, integrity/digest surface, producer/build
  identity, project/root/diff/snapshot/shard-set subject identity, class
  coverage, and every fact-family wire structure.
- Explicit byte/display coordinate semantics.
- Closed semantic vocabularies and forward-compatible operational limitation
  code preservation.
- Generated JSON Schema for those exact Rust types.

## Does not own

No parser, ProjectModel/workspace runtime, LSP/DAP/editor type, async runtime,
filesystem walker, Git/process execution, RIPR gap logic, test execution,
canonical packet JSON serialization, packet digest calculation, full structural
validator, producer v2 cutover, or consumer migration. Canonical serialization,
digest calculation, and full validation remain separate downstream ownership; later
producer and consumer issues own use.

## Invariants

- Decision-bearing packet fields are typed; `serde_json::Value` is not part of
  the packet model.
- Semantic boundary kinds are closed serde enums. Unknown future values fail.
- Operational limitation codes are open only through the visible
  `OperationalLimitationCode::Unknown` payload and round-trip byte-for-byte.
- `perl-source-identity` types carry canonical project/root/logical-source and
  content digest validation. Fact IDs are independently prefixed and validated
  at serde boundaries.
- Generated schema drift fails focused tests; regenerate through the owning
  example rather than editing the schema by hand.

## Dependency contract

Normal dependencies are exactly `perl-source-identity`, `schemars`, `serde`,
and `serde_json`. The transitive closure is pinned by
`tests/dependency_contract.rs`; parser/workspace/LSP/DAP/runtime/walker/Git
packages are forbidden even indirectly.

## Focused validation

Use the admitted Cargo route from the repository root:

```bash
bash scripts/cargo-admitted check -p perl-ripr-facts-wire --locked
bash scripts/cargo-admitted test -p perl-ripr-facts-wire --all-targets --locked
```
