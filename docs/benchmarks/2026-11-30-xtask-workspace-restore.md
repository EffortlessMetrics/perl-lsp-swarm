# Fresh-checkout xtask restore on #19370

A real Git checkout of the same commit rebuilt all 35 workspace artifacts after restoring the complete workspace-output generation. All 300 registry artifacts survived. The saved producer executable ran a real gate in the consumer checkout with the #19370 adapter.

For EffortlessSteven on #19367 / #19370 and the #9178 / #19502 cost comparison. The candidate was `8cd793ecb1ff7f0aafd4e88062a7953c3cf7709e`, tree `7731be6e3c5f010cb0b3630aea95956d400f6613`, based on `1c50353d8e2a7110bc774258da2b6d8a9fde554e`. Main observed during this experiment was `da02a99ba8eb3c5eedebadc9ab14bf49e6be0070`. Its shard caller still invokes the adapter, and its adapter source still omits the explicit root in the child argv.

## Two locked builds

Both legs ran `bash scripts/cargo-admitted --budget-file <private-budget> build -p xtask --bin xtask --locked --message-format=json` after exact-command preflight. Debian 13, x86_64-unknown-linux-gnu, rustc 1.95.0 (59807616e), Cargo 1.95.0 (f2d3ce0bd), dev profile, default features, two jobs, incremental compilation disabled. Same warmed registry home with separate private target and intermediate build paths. Both leases settled with kernel ECHILD and released. The exact-scope storage declaration allowed 10 GiB estimated growth with a 10 GiB reserve per build. The consumer additionally enabled Cargo fingerprint info diagnostics.

| Build | Wall seconds including wrapper | Cargo fresh | Cargo rebuilt | Workspace fresh / rebuilt | Registry downloads logged |
|---|---:|---:|---:|---:|---:|
| Producer, empty outputs | 522.27 | 0 | 335 | 0 / 35 | 20 |
| Fresh consumer, full outputs restored | 387.24 | 300 | 35 | 0 / 35 | 0 |

The [Cargo artifact rows](2026-11-30-xtask-workspace-restore.tsv) retain package, target and the native freshness flag for both builds. A compiler-artifact row is the counting unit. Build-script result messages may be replayed for fresh scripts. The original machine stdout SHA-256 digests are `e9fa115288d887b8e435aabc9f49648b4579e7369e269b75c106d776aebf059c` and `384af9a5d8731e005f66701e4f0777bb6d62fb985578f83b907c682f9cda28cf`, in build order.

The producer completed first. Its private target and intermediate build directories were packed together using GNU tar/PAX with zstd level 1, preserving output timestamps and hard links. A subsequent `git clone --no-local` performed a real checkout in a distinct path containing spaces and a semicolon. Both original producer paths were made unavailable before restoration. The consumer received private copies and kept its natural checkout timestamps. A same-size Rust control was restored to its original bytes and fresh-checkout timestamp before the successful leg.

The archive was 504,905,969 bytes, SHA-256 `53111839a11fd2f47a4e29ee61f91dcbb3bd130d84d261e1808a9526ef76e35d`. Local packing took 3.10s and unpacking took 4.16s. End-to-end save and restore, including local identity and digest work, took 4.74s and 5.28s. The fresh clone took 2.04s. The restored output occupied 1,541,005,312 allocated bytes before Cargo revalidation. The saved executable was 131,490,680 bytes, SHA-256 `b827d034680ce294bc03d23e1967fefafb4dcd69d6980007e6e199628b178d68`. These times exclude hosted transfer and storage-service latency. A preliminary dependency-resolution attempt took 9.49s and stopped before compilation when the local launcher omitted its network proxy.

Cargo explicitly compared a restored dependency fingerprint at `1796069951.154544425` with the equal-content consumer file `crates/perl-ci-hygiene/src/version_sync/validate.rs` at `1796070229.255071255`. The consumer trace recorded direct changed-file and transitive stale-dependency reasons. Earlier #9178 results measured 335 fresh on a warm repeat and 35 workspace rebuilds after touching source in one worktree. This pair establishes the same loss across distinct checkouts with a real saved generation.

## Admission and native execution

The private fixture recorded exact HEAD/tree, on-disk contents and executable modes for all tracked entries including the symlink, no extra inputs, lockfile, build arguments, target, compiler and Cargo identities and executable hashes. It checked the received archive digest before unpacking into a previously absent consumer output directory. Both sides ran under one owner on one host. The digest verifies a local copy. A remote publisher would require its own provenance.

Six restore attempts refused before allocating consumer output. They covered a same-length edit to `xtask/src/utils.rs` at the producer mtime with HEAD unchanged, an added Rust file, an aarch64 target request, the installed Rust 1.99.0 toolchain, a truncated archive, and an absent archive. One clean, byte-verified attempt admitted the generation. These checks ran in the experiment and do not ship in #19370.

From the consumer's `scripts/ci` directory the actual Python shard CLI invoked an immutable copy of the verified producer executable, with the checked-in gate policy, execution policy, receipt schema, exact subject and `--clean-restored-receipts`. The real `readme_heading_check` gate calls `just readme-heading-check`. The base adapter exited 1 with the producer checkout absent. The candidate adapter exited 0 in 1.57s and accepted a passing native receipt for `8cd793ecb1ff7f0aafd4e88062a7953c3cf7709e`. Giving the candidate a different expected subject produced exit 1 after a successful child. The focused adapter and adjacent suites passed 115 tests.

The checked-in `common_corpus_clean` gate also reached `cargo run --locked -p xtask -- parser-corpus-sweep --manifest .ci/common-corpus-manifest.txt --enforce --receipt` in the consumer root. A recording Cargo stand-in deliberately returned 86 at that point, and the shard returned 1. A separate direct call to that subcommand on the verified executable parsed all 10 local files cleanly in 0.064s. End-to-end downstream Cargo cost remains open. The native probe was replayed after correcting the local evidence reader to use the receipt's `gate_name` field.

## Owner action

Keep #19370 scoped to selecting the validated consumer checkout. For #9178, record this full workspace-generation/native-timestamp option as reusing dependencies only for this workload. Take the executable comparison to the existing #19502 owner. Price one producer, artifact upload and all shard downloads, complete gate execution including the `common_corpus_clean` nested Cargo path on this candidate, and any cold fallback or partial-rerun cost. Verify dispatch on #19502's own source and toolchain. This pair completed the real README gate and exercised the corpus gate up to its nested Cargo invocation. Protected qualification on #17900 / #19326, strategy selection across lanes and release remain separate.

## Full corpus gate follow-up

The local #19370 shard reached the real nested Cargo invocation and passed. The earlier tripwire result above identified the invocation. The [native receipts, Cargo counts and cost components](2026-11-30-xtask-corpus-gate.json) record the subsequent end-to-end exercise on the same binaries and checkouts.

From the nested directory in the validated consumer, the unchanged shard entry point launched the retained producer executable for `common_corpus_clean`. Its checked-in policy requested `cargo run --locked -p xtask -- parser-corpus-sweep --manifest .ci/common-corpus-manifest.txt --enforce --receipt`. A fixture launcher admitted exactly this nested request through the repository's `scripts/cargo-admitted` using the same private, already-built consumer outputs. It added Cargo JSON diagnostics, ran offline, separated the diagnostic stream from the program output and guarded against fresh compilation. The program, policy arguments, gate watchdog, exit checks and receipt validation ran normally. Admission overhead is included.

| Observation | Shard wall | Nested invocation | Cargo fresh / rebuilt | Corpus | Shard exit |
|---|---:|---:|---:|---|---:|
| Fresh-checkout consumer after its previously measured rebuild | 2.234 s | 0.568 s | 335 / 0 | 10 of 10 clean, 0 error nodes | 0 |
| Same consumer, deliberately wrong expected SHA | 1.317 s | 0.271 s | 335 / 0 | 10 of 10 clean, child exit 0 | 1 |
| Same-path install in the retained warm producer checkout | 2.473 s | 0.966 s | 335 / 0 | 10 of 10 clean, 0 error nodes | 0 |

In the first row the outer executable was the saved producer binary at `b827d034…`. Cargo selected its consumer-local main binary at `c6cf6b8e…`. The wrong-subject row produced a valid native gate receipt for `8cd793ec…` and the shard rejected it against the supplied all-zero SHA. All three nested leases settled and released.

For the third row, the exact Python artifact helper from #19502 packed the #19370 producer bytes with a local fixture identity and installed them at the permitted checkout path. The file bundle totaled 131,491,320 bytes. Pack took 0.474 s and install took 0.519 s. The installed path was passed to the shard and exposed as `CI_XTASK` by the real helper. The #19370 executable still launched Cargo. Cargo ran its own warm binary, byte-identical to the installed copy at a different inode. Separate install attempts rejected the relocated checkout (`identity mismatch: workspace`) and a wrong source SHA before creating either destination. These observations exercise the helper on #19370 bytes. The native #19502 direct-dispatch executable requires its own matching build.

### Local producer and consumer cost

| Measured components for one corpus shard | Producer | Consumer | Sum |
|---|---:|---:|---:|
| Full output generation, independent fresh checkout | 527.02 s build + save | 396.80 s clone + restore + rebuild + shard | 923.82 s |
| Standalone pack/install, same original checkout with warm private Cargo outputs | 522.75 s build + pack | 2.99 s install + shard | 525.74 s |

Both sums reuse the original 522.27 s producer observation. The second row already had every nested Cargo artifact at the original path. Its 525.74 s cannot price a separate cold runner. The first row includes the original 387.24 s workspace rebuild. The sums cover the listed local stages. Hosted upload, download, scheduling, additional shards, cold fallback and partial reruns remain unpriced.

### Test for the #19502 owner

#19370 sends the declared command into the shell executor. #19502 adds a Linux dispatch hook just before shell launch. Its exact `common_corpus_clean` mapping executes the active verified binary with the literal parser arguments. The artifact manifest also binds the checkout path. The native parser writes its receipt beneath `project_root()`. [#19370 policy](https://github.com/EffortlessMetrics/perl-lsp-swarm/blob/8cd793ecb1ff7f0aafd4e88062a7953c3cf7709e/.ci/gate-policy.yaml#L1685) · [#19370 executor](https://github.com/EffortlessMetrics/perl-lsp-swarm/blob/8cd793ecb1ff7f0aafd4e88062a7953c3cf7709e/xtask/src/tasks/gates.rs#L2379) · [#19502 dispatch](https://github.com/EffortlessMetrics/perl-lsp-swarm/blob/057132a079f865eae4bd4f2fd8a9bfae485f9935/xtask/src/tasks/gates.rs#L2736) · [corpus mapping](https://github.com/EffortlessMetrics/perl-lsp-swarm/blob/057132a079f865eae4bd4f2fd8a9bfae485f9935/xtask/src/tasks/gates/shared_xtask.rs#L19) · [receipt writer](https://github.com/EffortlessMetrics/perl-lsp-swarm/blob/057132a079f865eae4bd4f2fd8a9bfae485f9935/xtask/src/tasks/parser_corpus_sweep.rs#L995)

Use the incumbent's exact `057132a0`/Rust 1.100.0 binary, a verifier-approved matching checkout path and empty private consumer Cargo outputs. Run only the real corpus shard with a recorder that fails on any Cargo build/run and permits version queries. Require zero nested Cargo launches, 10/10 clean, child and shard exits 0, both receipts under the consumer root, and shard exit 1 for a wrong expected SHA. Keep the artifact helper's wrong-path refusal. That gives a comparable local direct-dispatch measurement without extending #19370's root-binding change. The current pair establishes local execution. Protected qualification and release remain outstanding.
