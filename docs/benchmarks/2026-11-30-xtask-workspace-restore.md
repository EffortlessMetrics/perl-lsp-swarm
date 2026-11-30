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
