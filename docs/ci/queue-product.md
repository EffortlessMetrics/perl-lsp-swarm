# Rust qualification on a native merge group

[CI replacement #19326](https://github.com/EffortlessMetrics/perl-lsp-swarm/issues/19326)
places this worker inside one Linux qualification on the actual merge group.
Run it from a clean checkout of the group commit `G` with its protected base `B`
available locally. The admission phase never calls the worker or its compiling
fixtures. GitHub owns group membership, authorization and landing.

## Commands

The workflow supplies pinned repository Rust, Clippy, Perl, Git, Python 3.11+
and PyYAML. For a local Linux reproduction export `B` and `G` as full commit IDs.
Use a disposable checkout and a private directory outside it.

```bash
set -euo pipefail
export RUNNER_TEMP="$(mktemp -d)"
export QUEUE_PRODUCT_ROOT="$(mktemp -d "$RUNNER_TEMP/product.XXXXXXXX")"
export CARGO_TARGET_DIR="$QUEUE_PRODUCT_ROOT/target"
export CARGO_BUILD_BUILD_DIR="$QUEUE_PRODUCT_ROOT/build"
export CARGO_BUILD_JOBS=4 CARGO_INCREMENTAL=0
export CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0
export CARGO_PROFILE_DEV_OPT_LEVEL=0 CARGO_PROFILE_TEST_OPT_LEVEL=0
worker=(python3 scripts/ci/queue_product.py)
subject=(--base "$B" --head "$G")
"${worker[@]}" plan "${subject[@]}" --receipt "$RUNNER_TEMP/plan.json"
"${worker[@]}" run "${subject[@]}" --receipt "$RUNNER_TEMP/result.json"
"${worker[@]}" verify "${subject[@]}" --receipt "$RUNNER_TEMP/result.json"
```

If the plan selects the UX `quarantine_registry_contract` harness, pause
between `plan` and `run` in a full clone. The native workflow provisions two
pre-squash commits for the harness. A direct worker invocation needs the same
objects. From the repository root, run the following command. It fetches only
missing objects from the public origin and leaves branches and tags untouched.

```bash
PYTHONPATH=scripts/ci python3 -B -c 'from native_queue import provision_ux_history; provision_ux_history()'
```

When the complete merge surface ran earlier in this same attempt, pass
`--merge-surface target/receipts/required-merge-surface.json` to all three
commands. The caller owns freshness. The worker checks its source digest,
subject, clean success and command population. Only the listed unfiltered
default-feature integration commands can satisfy the same test obligation.
A filtered xtask binary command cannot stand in for its entire test suite.

Commands 8 and 27 also exercise the complete `ci_cache_inventory` and
`changelog` test modules respectively. The planner records the file and command
in `covered_test_modules` when only the body of the terminal `#[cfg(test)] mod
tests` changes. It compares both Git blobs, preserves the production prefix,
checks the closing brace after masking comments and literals, and rejects a
reduced test count or added suppression. Changes to the source scanner, module
wiring, Cargo manifest or command producer disable this optimization. A missing
surface leaves xtask source proof selected. A stale or incomplete receipt fails.
Every other changed path still selects its own work.

The `xtask` integration target `changelog_advisory_render` covers its own
changes, the CLI and advisory code, the manifest, the pinned workflow and
all files copied by its rendering fixture. An ordinary unfiltered command
would skip the required ignored case. The full portfolio includes it too.
Supply an absolute `CHANGIE_ARCHIVE` path to the pinned Linux x86_64 archive.
The renderer integration validates the pin. The worker uses
`--include-ignored` for both listing and execution, requires
`official_renderer_exercises_the_advisory_cli` as the one explicitly ignored
case and requires zero ignored results. Other suites keep their usual
ignored-test behavior.

## What changes select

[The planner](../../scripts/ci/queue_product_plan.py) uses the exact B-to-G
change with the NUL-delimited, rename-as-delete/add behavior of
[change_set](../../xtask/src/tasks/change_set.rs). It projects
[ci_scope](../../xtask/src/tasks/ci_scope.rs) package and behavioral edges
without building xtask. Offline Cargo metadata supplies package paths,
target identities, declared features and optional, dev and build dependencies.
Optional edges widen the consumer set. Unknown ownership widens to the supported
portfolio. Missing metadata or an invalid diff refuses qualification.

| Change | Required Rust work |
| --- | --- |
| Documentation and unrelated non-product inputs | No product commands. Other owners still enforce applicable checks. |
| Workflow policy, generated status and external xtask inputs | [Shared paths](../../scripts/ci/queue_product_inputs.py) select the binding and history contracts, and generated-status binary tests. Route plan, facade, editor, release, RIPR and status inputs also select their specific xtask suites. Any direct package obligation still applies. |
| Release workflow or crate manifest | Select release artifact tests. Manifests add publish and version checks. A full xtask source selection keeps its complete binary tests and checks that the control-plane modules are present. |
| Extension and VS Code tooling inputs | Build the normal server once for the selected extension smoke. Vim and extension runs on one group share this executable. |
| Vim host, editor receipts and workspace production crates | Prepare normal `xtask` and `perllsp` for the editor owner. Crate tests, examples and benches alone do not trigger the Vim journey. The six Vim host contract targets also cover changes to the workflow and driver inputs. |
| Test target | Resolve the Cargo target from its source path. Include manifest-required features. An unresolved helper or removed target selects its package test portfolio even in a mixed change. |
| Package source | Check affected consumers, apply relevant Clippy policy, execute owner units and integrations. xtask selects library, main binary, changed binary, CI subject proof and its integration suites, except the named `outside_source` roots. A changed xtask test root always selects its own suite. |
| Parser, AST, lexer, position, semantic and workspace | Add downstream behavior including LSP and DAP. Include locked parser integration targets, parser incremental tests, parser accuracy, smoke, scorecard, named LSP feature contexts and DAP helper tests. |
| Public server, LSP host or UX | Use the prepared server for the default UX suite, apply waiver expiry, require a binary and serialize scenarios. |
| Root build inputs, shared build scripts, unknown paths and installed selector changes | Use the conservative supported portfolio with default all-target compilation, applicable lint, example test builds, parser minimal and incremental profiles, normal products and selected runtime suites. |

This changes verification policy under [#17483](https://github.com/EffortlessMetrics/perl-lsp-swarm/issues/17483)
and [#9151](https://github.com/EffortlessMetrics/perl-lsp-swarm/issues/9151).
The old universal all-features compilation is replaced by explicit supported
configurations. Reverse consumers receive compile coverage and named behavioral
widening. This is not an exhaustive run of every integration test of every consumer.
The [LSP smoke gate](../../xtask/src/tasks/lsp_smoke_atomic.rs) names
textDocumentSync camelCase, four definition cases and the support registry.
Those `required_cases` must appear in the runnable lists, even when a
different test could replace one in the count. The registry is also included
in `semantic_definition`. When those same sources would run twice in one
feature context the worker keeps the combined suite. The registry ledger,
its source document, named evidence, generated status and receipt paths
select the gate independently of Cargo source changes.

[Gate policy](../../.ci/gate-policy.yaml) and the
[locked parser targets](../../.ci/parser-integration-targets.json) supply
retained test names and feature contexts. Package groups share compilation only
within compatible feature contexts. Explicit `outside_default` entries identify
Windows, UX integration, performance, profiling and quarantined tests that
require their separate platform or campaign. Helper-only Cargo targets widen to
their consumers. The public facade's unit tests live in its binary.

The integration roots named in `XTASK_OUTSIDE_SOURCE` start Cargo themselves,
which a prepared runtime refuses. For an xtask source change the required merge
surface runs them, and the plan lists them under `covered_by_merge_surface`.
Without that surface, the plan lists each with its reason under `outside_source`.
An omission is not a pass. Editing one of those roots selects it, so its repair
is proved by its own change. Delete the row once the root passes.

The pull request template and the publish and review skills select
`shift_left_publication_contract`. The Zed packet, its generators and other Zed
scripts select `zed_source_authority`. So does the workflow that each one reads. Those tests read these files, but no
Cargo dependency connects them.

The first addition of the planner has no protected predecessor. Its CI-only
installation exercises an offline Cargo workspace, the actual repository's
compiler-free `plan --portfolio`, affected workflow contracts and any
changed package or editor inputs. Later control
changes widen execution, include protected and candidate catalog entries and
compare obligations with the protected planner on the same G metadata.
Incompatible reductions refuse. The workflow and review controls must protect
the caller independently.

## Runtime and evidence

[The worker](../../scripts/ci/queue_product_run.py) performs ordered preparation
and execution without test retries. One private Cargo output tree is shared
within a job. The normal dev products are copied from exact Cargo artifact
records before test contexts can overwrite their paths. For strict consumers
compiled with `CARGO_BIN_EXE_perllsp`, the worker temporarily installs those
same bytes at the conventional path and restores Cargo's own file before
another build. Runtime environment overrides point to the preserved copies.
For other package executables (including `xtask`), split Cargo build and
target directories prevent conventional relative lookup. The worker binds
`CARGO_BIN_EXE_<name>` to the package's verified normal executable from that
same Cargo preparation and records its digest in `companion_sha256`.
Guards reject nested Cargo build fallbacks through PATH, runtime CARGO and
compile-time CARGO in test harnesses. The serialized xtask binary tests
also measure Clippy on three disposable, offline projects. The
[fixture guard](../../scripts/ci/queue_product_cargo.py) permits only their
reviewed file digests and exact lint arguments, directly under an isolated
temporary root, with one job and private target and build directories.
A fixture or locked parking_lot version change requires review of the new
input digest. Each digest covers its sorted relative paths and bytes,
NUL-terminated separately. These checks catch fallback builds in cooperative
test code. The worker offers no sandbox for arbitrary programs.

The worker checks Cargo's output list and package, target, feature set and
profile against the plan. It verifies the Linux split build directory and
executable name before opening each harness. The plan enumerates conventional
companion binaries enabled by its features. The result binds their digests
and the preserved products to each runtime row. A missing selected server
or renamed target fails the corresponding plan or verification.

Each test invocation lists cases on the same opened executable it runs.
For `module_filters` the worker enumerates exact names rooted at each module,
requires runnable cases under every selected root and invokes libtest with
`--exact`. The filtered count must equal the number of cases outside the
selected roots. Other suites require zero filtered cases.
The worker matches runnable and ignored names against libtest's case log
and the final summary. The worker retains the expected, passed and ignored
names and their digests. The product and merge-surface readers verify those
lists and require every mandatory case to have run. Child test processes can print their own
reports on stdout. The pinned stable libtest supports `--logfile`, which
is deprecated. Requalify the parser on a toolchain update. Loss of the
case log refuses proof. Serialized xtask tests receive a 16 MiB thread
stack for debug CLI traversal. The unoptimized `perl_lsp` library and
`lsp_behavioral_tests` harnesses use the same stack for fatal-parse diagnostics.
The harnesses named in `DEEP_STACK` run deep-nesting fixtures and use it as well
([#19799](https://github.com/EffortlessMetrics/perl-lsp-swarm/issues/19799)).
Other LSP harnesses retain their usual stack. LSP tests use two threads
except for the serial semantic and API smoke targets.
Missing artifacts, altered bytes, empty
suites, missing cases and failed commands
reject the attempt. Doctest summaries and case counts are checked separately.
An execution failure stops later commands and leaves their rows
`unattempted`. A timeout or lost receipt supplies no positive evidence.

The [entry point](../../scripts/ci/queue_product.py) emits `queue-product.v1`
with `subject.{base,head,tree,run_id,run_attempt}`, `plan.obligations`, ordered
`results`, and total `expected_cases` and `passed_cases`. Test rows include
suite identities, executable and case digests, features and counts.
Compile-only rows report rebuilt and fresh units. `planned` is explanatory.
`passed` requires complete selected success. `not_applicable` requires no
selected product commands. Neither `failed` nor `not_proven` permits landing.
The parent compares the planned and executed obligations and requires
`verify` against the current group. Local runs carry the distinct `local` run ID.

Run the fixture suite on Linux with the repository toolchain.

```bash
python3 -m unittest discover -s scripts/ci -p 'test_queue_product*.py'
```

The tests use local, offline Cargo inputs and cover both successful execution
and refusals. They cannot establish hosted cost, platform parity, protected
landing or release readiness. Restore the reviewed worker, planner and caller
together through the protected queue for rollback. Discard the attempt's
private workspace only after collecting its evidence.
