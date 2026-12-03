# Contributing to Perl LSP

Thank you for contributing to Perl LSP. The project is a public beta: the core editor
experience is useful, but APIs and behavior may still change between minor releases.
See [STABILITY.md](docs/reference/STABILITY.md) for the supported compatibility boundary.

This guide covers the ordinary contributor path. Agentic environments should also read
the [agent contributing guide](docs/how-to/AGENT_CONTRIBUTING.md), which points to the
provider-native repository contracts without creating a second workflow.

## Repository context

[`EffortlessMetrics/perl-lsp-swarm`](https://github.com/EffortlessMetrics/perl-lsp-swarm)
on `main` is the active high-throughput product-development and product-proof
authority. Development issues live there, including issues that an external contributor
may choose to implement. Maintainers and authorized swarm operators also work there
directly.

[`EffortlessMetrics/perl-lsp`](https://github.com/EffortlessMetrics/perl-lsp)
on `master` is the public pull-request surface as well as the public release lineage.
External contributors should clone or fork `perl-lsp` for their implementation branch
and target pull requests there. Do not open an external pull request against
`perl-lsp-swarm`.

Before a shared-product external pull request is integrated, a maintainer first converges
accepted `perl-lsp-swarm/main` state into `perl-lsp/master`, then reconciles and proves
the contributor pull request against that current public-source base. After the public
pull request merges, its shared-product effect is reverse-converged into swarm so swarm
remains the sole product-development authority. The contributor does not need to open a
duplicate swarm pull request.

A merge to `perl-lsp-swarm/main` is development state; it does not establish that a
change is in a release, package registry, editor marketplace, or other public channel.
Installation and release links therefore continue to point to `perl-lsp` where that is
their actual subject.

The repository relationship is defined by
[product identity](docs/reference/product-identity.md) and the
[publication sync protocol](docs/swarm/sync-protocol.md). The contributor-topology
projection derives the development/publication identities, swarm issue authority, and
public pull-request ingress from those authorities. The bare command intentionally leaves live stage and channel
status `NOT_PROVEN`; a captured `--observation` is required to project observed status:

```bash
cargo run --locked -p xtask --bin contributor-topology
```

## Quick start

```bash
git clone https://github.com/EffortlessMetrics/perl-lsp.git
cd perl-lsp

# Recommended reproducible environment
nix develop

# Verify tools and repository health
just devex
just doctor

# Fast local proof
just pr-fast
```

Without Nix, install the pinned Rust toolchain through
[rustup](https://rustup.rs/) and install `just`:

```bash
rustup show
cargo install just
just devex
just pr-fast
```

The repository pins Rust channel `1.100.0` in `rust-toolchain.toml` and currently
requires MSRV 1.100.

### Windows shell for `just` recipes

The `just` recipes are bash scripts. Run them from Git Bash (or another bash
with `cygpath` on `PATH`). From PowerShell or `cmd.exe`, `just` fails with
``Could not find `cygpath` `` when `cygpath` is not on `PATH`. Git Bash
already puts `cygpath` and the other tools these recipes need on its own
session `PATH`, so running them from Git Bash needs no extra `PATH` entries —
avoid adding `Git\usr\bin` to the global Windows `PATH`, where its GNU
utilities would shadow native `find` and `sort`.

### Windows symlink-privilege skips (#12567)

Creating file symlinks on Windows requires `SeCreateSymbolicLinkPrivilege`,
which unprivileged sessions hold only with Developer Mode enabled. Tests whose
subject is symlink/reparse-point **rejection** use
`perl_tdd_support::try_create_file_symlink` (and `try_create_dir_symlink`):
they print a visible skip note and pass when the session lacks the privilege,
and fail loudly on every other error. Enable Windows Developer Mode to opt out
of these skips entirely — it is opt-in, never a requirement, and CI is
unaffected (Linux runners hold the equivalent capability).

## Choose one coherent claim

A useful pull request has:

- one problem or improvement;
- one semantic owner;
- an observable acceptance condition;
- proof that can distinguish the intended change from a realistic wrong one;
- explicit non-goals;
- a bounded rollback or cleanup path.

Start from an existing issue when one owns the work. Create or update an issue when the
problem, scope, proof seam, or authority would otherwise be lost between sessions. Do
not bundle adjacent work merely because it touches nearby files.

## Current repository map

The workspace contains many internal modules and crates. These are the main contributor
entrypoints:

| Surface | Path | Role |
| --- | --- | --- |
| Parser | `crates/perl-parser/` | Public parser facade; see `docs/reference/ARCHITECTURE.md` for syntax, parsing, and recovery ownership |
| Compiler and semantic facts | `crates/perl-semantic-analyzer/`, `crates/perl-semantic-facts/` | Semantic analysis and compiler-facing facts |
| LSP core | `crates/perl-lsp-rs-core/` | Protocol, runtime, workspace, and provider implementation |
| LSP integration | `crates/perl-lsp-rs/` | Server integration and higher-level behavior |
| LSP executable | `crates/perllsp/` | User-facing language-server binary |
| DAP | `crates/perl-dap/` | Debug Adapter Protocol implementation |
| Corpus and compatibility | `crates/perl-corpus/`, `crates/perl-core-harness/` | Real-Perl and upstream compatibility evidence |
| Repository tooling | `xtask/`, `scripts/`, `.ci/` | Gates, generators, policy, and proof routing |
| VS Code extension | `vscode-extension/` | Installed editor experience |

Read the nearest package-local `AGENTS.md` or `CLAUDE.md` before changing an owning
crate. The root [`AGENTS.md`](AGENTS.md) and [`CLAUDE.md`](CLAUDE.md) contain the current
repository route maps.

## Development workflow

### 1. Create a branch

```bash
git switch -c fix/short-description
```

Agents and parallel writers should use an isolated worktree. One candidate branch or
worktree has one mutation owner at a time. See
[WORKTREE_PROTOCOL.md](docs/reference/WORKTREE_PROTOCOL.md).

### 2. Reproduce or define the behavior

For a bug, start with a focused reproduction or failing test at the observable seam. For
new behavior, write the smallest test or fixture that distinguishes the intended result
from a plausible wrong implementation.

External claims need an external oracle:

- Perl semantics: run a bounded `perl -e` or upstream test against the supported Perl
  runtime;
- LSP or DAP behavior: cite and exercise the relevant protocol contract;
- third-party APIs: verify the current official documentation or implementation.

Do not approve a language or protocol claim because several reviewers independently
remember the same rule.

### 3. Implement the smallest coherent change

Keep semantic ownership and dependency direction intact. Do not add a second policy,
registry, scheduler, or state model when a current repository authority already owns the
answer.

Production code must not introduce `unwrap`, `expect`, `panic!`, `todo!`,
`unimplemented!`, `abort`, or `dbg!` outside a documented narrow exception. Prefer
`Result`, `Option`, explicit invariants, and actionable errors.

When a test's `.expect("…")` moves onto the `perl-test-must` helpers, use the
context-preserving variant — `must_with`, `must_some_with`, `must_err_with` — so the
explanation still reaches the panic diagnostic. The bare `must`, `must_some`, and
`must_err` are only correct when the call site carried no explanation to begin with.
`cargo xtask ci-hygiene check-must-context` reports a change that removes an
`.expect("…")` and adds a bare helper in its place.

### 4. Run focused proof first

Use the cheapest command that can falsify the claim:

```bash
cargo fmt -p <package> -- --check
cargo clippy -p <package> --all-targets --locked -- -D warnings
cargo test -p <package> --all-targets --locked
```

Then run the repository gate appropriate to the change:

```bash
just pr-fast
# or, in the reproducible environment
nix develop -c just ci-gate
```

Useful command choices:

For new agent Cargo work, use `scripts/cargo-admitted` after host admission.
Start with `scripts/cargo-admitted --preflight <exact Cargo command>`, preserving
the package, target, profile and flags you intend to execute. The direct Cargo
examples above and generic doctor/preflight commands do not establish admission.
Follow [Cargo storage admission](docs/agents/CARGO_STORAGE.md) for private target
and intermediate paths, resource ownership and supported commands; see
[constrained-host guidance](docs/how-to/CONSTRAINED_CARGO_BUILDS.md) if capacity
refuses the request. Do not lower limits merely to pass.

`just agent-check <package> [args...]` and `just agent-test <package> <selector> [args...]`
delegate to that route with `-p <package> --profile agent --locked`, followed by
your literal arguments. Both require a package. For tests, put a target selector
such as `--lib` or `--test NAME` immediately after the package; a runtime test-name
filter alone still compiles the package's default targets. Explicit broad selectors
such as `--tests` remain available. Preflight the exact underlying request,
including its profile:

```bash
scripts/cargo-admitted --preflight check -p perl-token --profile agent --locked --lib
just agent-check perl-token --lib
```

Run live authoring feedback from the checkout you are editing:

```bash
scripts/session-feedback origin/main
scripts/session-feedback origin/main --candidate-set
scripts/session-feedback origin/main --package perl-token --lib
scripts/session-feedback origin/main --package perl-lsp-rs --test cli_smoke
```

The first command checks the index and working copy against their cumulative
merge base and scans tracked and new non-ignored text files for conflict
markers. The package forms also preflight the exact locked test, check package
formatting, and run that test through the repository's storage admission.
Use `--candidate-set` to check the candidate policy against live PR heads and
issue cross-references using your authenticated `gh` session. The same validator
publishes a full receipt on Swarm merge groups targeting `main` and on manual runs. Every six
hours a read-only job checks GitHub for changed observations, including new
cross-references and stale open heads. Its findings appear in the job log.
For review, add `--expect-head <full-reviewed-commit>` in a clean checkout.
A rebased head needs fresh feedback even when its tree is identical.
The command prints local results. GitHub's required checks come from Actions
on the candidate GitHub evaluates.

| Situation | Command |
| --- | --- |
| Tool or environment problem | `just devex` |
| Repository health or generated drift | `just doctor` |
| Live coding-session feedback | `scripts/session-feedback <base> [--package PACKAGE --lib]` |
| Local PR Fast portfolio | `just pr-fast` |
| Full local merge gate | `just ci-gate` |
| Plan build storage | `just devplane-init` — prints admitted paths without allocating directories or assessing capacity |
| New agent package check/test | `scripts/cargo-admitted check -p <package> --profile agent --locked` / `scripts/cargo-admitted test -p <package> --profile agent --locked`, after exact-command preflight |
| Focused agent shortcuts | `just agent-check <package> [args...]` / `just agent-test <package> <selector> [args...]` — the same admitted agent-profile commands |
| Agent Clippy | Follow the separately qualified [staged native Clippy route](docs/agents/CARGO_STORAGE.md#staged-native-clippy): Linux, installed repository pin 1.100.0, exact supported command |
| Legacy compatibility callers | `just cached <cargo args>`, `just agent-clippy`, `just agent-nextest`, `just agent-pr-fast` — retain existing behavior; not host admission or the route for new agent work |
| Build disk grew / stale target trees | `just target-gc` (advisory report), then request an exact owner-verified cleanup proposal; `--apply` is retired |
| Parser or generated status changed | `just status-update` then `just status-check` |
| Public API documentation changed | `just ci-docs-check` and `just docs-verify` |
| Release/version surfaces changed | `just version-check` then `just release-check` |
| Cargo manifests or publish topology changed | `just publish-dry-run` |

Do not run broad workspace proof after every edit. Escalate when the dependency graph,
risk, changed public surface, or selected merge gate requires it.

The remaining compatibility recipes still delegate to `scripts/cargo-safe`; they do not
establish the admitted route's isolation or lifecycle guarantees. Do not mechanically
replace that wrapper in recipes: aliases such as `xtask` and external commands such
as `nextest` are not admitted. Unsupported commands need a separately admitted route,
not a raw-Cargo fallback. See [legacy build caching](docs/how-to/MULTI_WORKTREE_BUILD_CACHING.md)
for the compatibility boundary. This guidance does not qualify the host or activate
the ordinary build loop; host-owner qualification remains a prerequisite under
[#3230](https://github.com/EffortlessMetrics/perl-lsp-swarm/issues/3230).
The `cargo agent-*` aliases also retain raw, workspace-wide compatibility behavior;
they do not use the admitted Just recipes.

### 5. Inspect the proposed change

Before committing or pushing:

```bash
git status --short --branch
git diff --check
git diff
```

Stage intended paths explicitly. Do not use `git stash` in a multi-worktree repository;
stash is shared across worktrees. Use scoped restore or a branch-local WIP commit.

### 6. Open the pull request

External contributors should push to their fork and open the pull request against
`EffortlessMetrics/perl-lsp/master`:

```bash
gh repo fork EffortlessMetrics/perl-lsp --remote --remote-name fork
git push -u fork HEAD
gh pr create --repo EffortlessMetrics/perl-lsp --base master
```

Authorized swarm collaborators working on swarm-owned internal work may instead use the
swarm repository directly. Do not redirect an external contributor's pull request into
swarm merely because its controlling issue lives there.

When the controlling issue is in swarm, preserve that identity in the public PR body with
a fully qualified reference, for example:

```text
Refs EffortlessMetrics/perl-lsp-swarm#13253
```

Use `Refs`, not a guessed or duplicated public issue. The maintainer owns the cross-repo
integration and issue closeout.

Use a conventional title with the controlling issue number:

```text
fix(parser): handle heredoc in ternary context (#1234)
feat(lsp): add bounded provider behavior (#1234)
docs(contributing): correct the current workflow (#1234)
```

The body should state:

- the claim and controlling issue;
- root cause or design reason;
- changed behavior and important seams;
- proof run and proof not run;
- risk and rollback;
- explicit non-goals;
- any `NOT_PROVEN` boundary.

Follow the repository pull-request template. Do not claim that a local command, earlier
candidate, different platform, or fixture proves a surface it did not exercise.

## Review and integration

Pull requests receive substantive provider-native review and live GitHub integration
checks. There is no fixed two-model review ladder, permanent named-agent roster, or
lifecycle-label state machine.

For a shared-product pull request opened on `perl-lsp/master`, maintainers own the
repository reconciliation. They first bring the accepted swarm state into the public
source repository before integration, rather than asking the contributor to retarget
swarm. After the public pull request merges, its shared-product effect is
reverse-converged into `perl-lsp-swarm/main`.

Review is semantic and cumulative:

- a material claim, implementation, production route, authority, risk, or tested-seam
  change refreshes the affected review and proof;
- a focused repair refreshes the finding and changed seam;
- formatting, editorial cleanup, and unrelated generated refreshes do not restart the
  entire review merely because the commit SHA changed.

Labels may help navigation. They are not proof or merge permission. Current submitted
reviews, unresolved threads, change requests, required checks, mergeability, rulesets,
and applicable release policy govern integration.

A conflict-free branch does not need an update merely because `main` advanced. Behind-only
movement requires no action. Rebase, merge-main, retarget, cherry-pick, or reconstruction
is selected when a real conflict, same-seam interaction, explicit stack, policy, or other
concrete integration reason makes it useful.

Required GitHub statuses remain attached to the commit they actually evaluated. If a
required run is pending on the current head, let it report or request a same-head rerun
where supported. Do not push an empty commit or rebase solely to manufacture status.

At merge, the current head is used as compare-and-swap protection; it is not the review
verdict.

## Specialized contributor workflows

The current route above remains the default. The following surfaces have additional
bounded obligations; use their existing generators and checks rather than reimplementing
them in a pull-request body or hand-editing derived state.

### Public API and SemVer

Facade crates have checked public-API baselines. Before changing a published API:

```bash
just semver-check
just public-api-update
```

Review the generated `.ci/public-api-baselines/` changes and include only intentional
surface movement. A focused compile or unit test does not prove downstream compatibility;
document migration impact and the exact baseline change.

### Dependency updates

Dependabot opens weekly Cargo, GitHub Actions, and VS Code extension candidates. The
repository explicitly disables Dependabot labels with `labels: []`; omitting that option
restores GitHub's default dependency labels. Discover candidates by bot author instead:

```bash
gh pr list --author "app/dependabot"
```

Author and CI status are discovery fields, not update-risk classifiers. Inspect each
candidate's version table, changelog, diff, and checks. For a grouped PR, use the highest
semver impact in the group. Enable auto-merge only for one reviewed patch or security
update; minor and major updates follow the stronger review paths in the canonical guide.

```bash
gh pr view <pr-number>
gh pr checks <pr-number>
gh pr merge <pr-number> --auto --squash
```

Do not pipe an `app/dependabot` plus `status:success` query into `gh pr merge`; it also
selects passing minor and major updates. See the
[Dependency Management Guide](https://github.com/EffortlessMetrics/perl-lsp-swarm/blob/main/docs/how-to/DEPENDENCY_MANAGEMENT.md)
and
[Dependency Update Quick Reference](https://github.com/EffortlessMetrics/perl-lsp-swarm/blob/main/docs/how-to/DEPENDENCY_QUICK_REFERENCE.md).

### New crates, manifests, and publish topology

When adding, removing, or renaming a crate:

1. update the root workspace membership and dependency entries;
2. update the current publish/topology authority when the crate is distributable;
3. update affected package-local guidance and ownership surfaces;
4. run metadata and publish-shape proof.

```bash
cargo metadata --no-deps --format-version 1 >/dev/null
just publish-allowlist-check
just publish-dry-run
```

Do not assume workspace membership implies publication, or that successful compilation
proves packaging order, license files, or registry dependencies.

### Version and release-preparation changes

Version, notes, topology, candidate, approval, and publication are separate authorities.
Ordinary contributors must not create tags or publish artifacts as part of a feature PR.
A release-owned preparation lane may use:

```bash
just bump-version X.Y.Z
just version-check
just release-check
```

Review every generated version, lockfile, release-history, notes, and status change. A
version bump does not authorize a tag, marketplace update, registry publish, or channel
mutation.

### Generated status, docs, and demo assets

Use the owning generator and require a second run to produce no diff. For API docs and
status surfaces:

```bash
just status-update
just status-check
just ci-docs-check
just docs-verify
```

Screen recordings and README walkthrough assets follow
[`docs/assets/gifs/README.md`](docs/assets/gifs/README.md). Use the repository rendering
script rather than committing an unbounded raw recording:

```bash
python scripts/marketing/render-walkthrough-gif.py --help
```

A visual refresh should preserve the documented workflow, readable dimensions, and
repository size limits.

## Documentation and generated state

Generated status, dashboards, ledgers, and manifests must be regenerated through their
owning command rather than hand-edited. The applicable check should produce no diff on a
second run.

For documentation-only changes, verify links and run the narrow docs checks selected by
CI. Historical or forensic records may preserve old terminology and branch names; current
operational guides must use current authority and repository-qualified branch context.

## Security and privacy

Do not commit secrets, access tokens, personal data, private corpus material, or raw
receipts containing sensitive paths or content. Use repository redaction and fixture
patterns. Security-sensitive changes need realistic negative controls and fail-closed
behavior where the claim requires it.

Report security concerns through the process in
[SECURITY.md](SECURITY.md). Conduct expectations are defined in
[CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md).

## After merge

A squash merge is not the end of the claim. Verify the landed effect, update the owning
issue with what changed and what remains, preserve residual work, and remove only the
branch, worktree, or scratch state created by the lane when it is safe.

Do not delete dirty, unpushed, ambiguous, or salvageable work. The pull request, reviews,
checks, issue, and landed commit are the durable record; runtime agent state is not.

## Community and licensing

Use [development issues](https://github.com/EffortlessMetrics/perl-lsp-swarm/issues) for
confirmed defects and scoped implementation work, including work an external contributor
may pick up. Keep reports reproducible, redact private data, and link the smallest
relevant evidence. The implementation pull request still targets `perl-lsp/master`;
the swarm issue remains the controlling development record. A swarm development result is
not public availability until it reaches the public repository and the applicable release
or channel.

Repository discussion/support surfaces may be enabled separately; do not use a feature
proposal as a substitute for a verified bug report or accepted plan.

Participation is governed by the [Code of Conduct](CODE_OF_CONDUCT.md), and security
reports follow [SECURITY.md](SECURITY.md). Contributions are licensed under both
[MIT](LICENSE-MIT) and [Apache-2.0](LICENSE-APACHE).

## Where to ask or start

- [Open development issues](https://github.com/EffortlessMetrics/perl-lsp-swarm/issues)
- [Project roadmap](docs/project/ROADMAP.md)
- [Commands reference](docs/reference/COMMANDS_REFERENCE.md)
- [Architecture reference](docs/reference/ARCHITECTURE.md)
- [Agent contributing guide](docs/how-to/AGENT_CONTRIBUTING.md)
- [Debugging the LSP server](docs/contributing/DEBUGGING_LSP_SERVER.md)

Dependency version updates use a 14-day admission window. See the [release-age boundary](docs/how-to/DEPENDENCY_MANAGEMENT.md#release-age-boundary) for updater versus npm resolver behavior and security exceptions.
