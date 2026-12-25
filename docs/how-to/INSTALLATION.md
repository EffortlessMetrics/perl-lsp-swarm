# Installation Guide

Use this page when you need to install `perllsp`, upgrade an existing install,
or verify that the binary works on your machine.

If you only need editor integration after installation, jump to
[EDITOR_SETUP.md](EDITOR_SETUP.md). If the binary starts but does not behave as
expected, see [TROUBLESHOOTING.md](TROUBLESHOOTING.md).

If you are wiring `perllsp` into a GitHub Actions workflow, see
[GitHub Actions Integration](GITHUB_ACTIONS.md).

The verified GitHub `v0.17.0` archives are public beta. Other install channels
remain independently versioned and are not proven current by that receipt;
verify the binary before wiring it into shared automation.

## Fastest Path

Use one of the public install paths that matches how you work:

- VS Code: install the `EffortlessMetrics.perl-lsp-rs` extension and let it download the matching `perllsp` binary.
- macOS or Linux: use the [macOS and Linux manual archive](#macos-and-linux-manual-archive) until the release packet publishes an immutable installer identity and digest. The identity-bound [installer wrapper](#installer-script-macos-and-linux) becomes usable when those values exist.
- Windows: install from the [manual archive](#manual-archive), or use the [published PowerShell script](#published-powershell-script) for `perllsp.exe` only after reviewing its checksum limitations.
- Other editors: download a prebuilt binary from [GitHub Releases](https://github.com/EffortlessMetrics/perl-lsp/releases) and put it on your `PATH`.
- Local testing or pre-release validation: install from this repo with `cargo install --path crates/perllsp`.

Do not install the unrelated crates.io package named `perl-lsp`. That package
name is owned by another project, so the supported Cargo package is `perllsp`.

Inspect the install before wiring it into an editor. `--doctor` reports the
local Perl and workspace setup; it is a diagnostic report, not a CI gate.
`--health` is only a liveness probe that confirms the binary can execute:

```bash
perllsp --version
perllsp --doctor
```

## Installer Script (macOS and Linux)

The repository maintains the installer logic at
[`scripts/install.sh`](../../scripts/install.sh). The root
[`install.sh`](../../install.sh) is only a bootstrap and argument-compatibility
wrapper. Both the wrapper and [`scripts/install.sh`](../../scripts/install.sh)
accept the two most common settings as fixed-slot positionals —
`bash install.sh <version> <install-dir>` is equivalent to
`VERSION=<version> INSTALL_DIR=<install-dir> bash install.sh`. Explicit
environment variables win the matching slot and do not shift a later
positional. A third positional fails closed. Remaining flags
(`--print-target`, `--with-claude`, `--uninstall`, `--help`) are unchanged.

From a clone, the wrapper executes the sibling `scripts/install.sh` directly:

```bash
git clone https://github.com/EffortlessMetrics/perl-lsp.git
cd perl-lsp
bash install.sh --help
```

A remote or piped wrapper is deliberately **non-authoritative**. It cannot
select installer logic from mutable `master`, `main`, `HEAD`, another branch,
or an arbitrary ref. Before it executes any downloaded installer logic, it
requires:

1. `PERL_LSP_INSTALLER_REF`: a full lowercase 40-character commit SHA for both
   the piped wrapper URL and the canonical `scripts/install.sh` fetch; and
2. `PERL_LSP_INSTALLER_SHA256`: the reviewed 64-character lowercase SHA-256
   digest of that exact ref's `scripts/install.sh`.

The wrapper downloads only the exact repository/ref/path, refuses redirects
and non-200 responses, requires `sha256sum` or `shasum`, and executes the
installer only after the content digest matches.

Once a release closeout publishes both values, use this command shape:

```bash
INSTALLER_REF=<full-40-char-commit-sha>
INSTALLER_SHA256=<reviewed-sha256-of-scripts-install-sh>

curl -fsSL "https://raw.githubusercontent.com/EffortlessMetrics/perl-lsp/$INSTALLER_REF/install.sh" \
  | PERL_LSP_INSTALLER_REF="$INSTALLER_REF" \
    PERL_LSP_INSTALLER_SHA256="$INSTALLER_SHA256" bash
```

Do not substitute a digest downloaded from the same unverified mutable source
at runtime. The digest must come from the reviewed release/topology closeout or
another independently reviewed repository record. Until such a digest is
published, use the [macOS and Linux manual archive](#macos-and-linux-manual-archive)
or the clone-local installer above.

Installer options remain environment variables on the `bash` side of the
pipeline:

```bash
curl -fsSL "https://raw.githubusercontent.com/EffortlessMetrics/perl-lsp/$INSTALLER_REF/install.sh" \
  | PERL_LSP_INSTALLER_REF="$INSTALLER_REF" \
    PERL_LSP_INSTALLER_SHA256="$INSTALLER_SHA256" \
    VERSION=v0.18.0 \
    INSTALL_DIR="$HOME/.local/bin" \
    PERL_LSP_LINUX_LIBC=musl bash
```

Supported release-archive platforms are Linux x86_64 and aarch64 (gnu or
musl), macOS x86_64, and macOS aarch64.

Termux is detected from `TERMUX_VERSION` or the Termux `usr/bin` directory.
There is no Android/bionic release archive, so a Termux host selects
source-build mode rather than a Linux gnu or musl asset. An explicit
`INSTALL_DIR` still wins over the Termux prefix default
(`/data/data/com.termux/files/usr/bin`).

This bootstrap boundary proves only the identity of the downloaded
`scripts/install.sh`. For POSIX release-download mode, the canonical installer
now requires a local SHA-256 implementation, a downloadable `SHA256SUMS`,
exactly one normalized row for the selected asset, and a matching lowercase
SHA-256 digest before extraction begins. Missing, duplicate, malformed, or
mismatched checksum evidence fails closed.

That is an artifact-integrity control, not independent publisher provenance:
the archive and checksum manifest are still co-hosted by the release. The
PowerShell installer also retains its separate fail-open checksum boundary.
Safe archive inspection for first-party standalone installers landed in
[#8352](https://github.com/EffortlessMetrics/perl-lsp-swarm/issues/8352).

POSIX inspection classifies each archive entry from its ustar header fields
rather than from `tar -t` / `tar -tv` output, so entry names and types do not
depend on which `tar` the host provides. That closes a divergence where BusyBox
tar reported a hardlink as a regular file and stripped `/` and `../` from the
names it printed, admitting members that GNU tar and bsdtar rejected
([#11508](https://github.com/EffortlessMetrics/perl-lsp-swarm/issues/11508)).
POSIX release-download mode therefore requires `od` alongside `tar` and `gzip`;
all three are present on the supported Linux and macOS hosts. Archives carrying
PAX (`x`/`g`) or GNU long-name (`L`/`K`) extended records fail closed, because
such a record can rewrite the path of the entry that follows it. The published
release archives do not use them: they are built with `tar czf` on the GNU and
macOS runners, and libarchive's restricted-pax default emits no extended record
for their short ASCII names and small metadata. Two further refusals come from
the same header walk. Bytes after the archive's own end-of-archive marker are
refused rather than ignored, because tar implementations disagree about whether
a lone zero block ends the archive — BusyBox tar reads past it — so a member
placed after that marker would be invisible to a reader that stops there and
still be extracted by one that does not. Stored names are also restricted to
printable ASCII excluding backslash; backslash is refused even though it is
printable because a rejected name is echoed into a diagnostic that renders
backslash escapes, so admitting it would let an archive forge installer output.
The archive-safety receipt records the resolved extractor profile (`gnu`,
`libarchive`, `busybox`, or `unknown`) so an install report names the tar it
ran under.
Those installers now promote a verified `perllsp` + `perl-dap` product unit as
one current selection
([#8359](https://github.com/EffortlessMetrics/perl-lsp-swarm/issues/8359)):
readers observe the previous complete unit or the new complete unit, never a
mixed or partial pair. POSIX local promotion tests and the GitHub-hosted
PowerShell checksum, archive safety, and product-unit promotion job both prove
the clone-local installer path. Publisher provenance, health-driven rollback, PATH
persistence, and hosted install-transition proof remain separate under
[#6097](https://github.com/EffortlessMetrics/perl-lsp-swarm/issues/6097),
[#7832](https://github.com/EffortlessMetrics/perl-lsp-swarm/issues/7832),
[#5903](https://github.com/EffortlessMetrics/perl-lsp-swarm/issues/5903), and
[#10746](https://github.com/EffortlessMetrics/perl-lsp-swarm/issues/10746).
Use the [macOS and Linux manual archive](#macos-and-linux-manual-archive) with
independently reviewed checksum or attestation evidence for release-sensitive
installation until those remaining boundaries land.

`BUILD_FROM_SOURCE=1` installs **`perllsp` only**, not `perl-dap`. That mode runs
`cargo install perllsp`. The crates.io package `perl-lsp` is a different project,
not this language server. The `perllsp` package declares just the one binary, so
the debug adapter is skipped without an error. If you need the
debugger, use a release archive instead — the archives ship both binaries — or
build `perl-dap` yourself from a clone with
`cargo build -p perl-dap --release`.

In source mode, `VERSION=latest` (the default) selects crates.io's latest
`perllsp` without querying GitHub Releases. The installer verifies the staged
binary's version before promotion and reports that registry version on completion.
An explicit `VERSION=vX.Y.Z` still requires that exact registry version.

### Uninstall

From a clone at the version of the installer you used, run it again with
`--uninstall`. Set `INSTALL_DIR` if you installed somewhere other than the
default:

```bash
INSTALL_DIR="$HOME/.local/bin" bash install.sh --uninstall
```

This needs `python3` 3.8 or newer, both when installing and when uninstalling. It removes the
`perllsp` and `perl-dap` links and every release recorded in
`INSTALL_DIR/.perl-lsp`, including the one kept for rollback. Restart any editor
that is still running the server afterwards.

It checks everything first. If a recorded file has changed, or there is no
install record, it removes nothing, says why, and exits with status 2. Installs
made before this option existed have no record; run the installer once more to
create it. Files the installer did not record are left in place and listed.

It does not edit your shell startup file or editor settings, and it does not
touch copies installed by Cargo, Homebrew, VS Code, or another tool. The Windows
`install.ps1` script has no uninstall option yet
([#11531](https://github.com/EffortlessMetrics/perl-lsp-swarm/issues/11531)).

## macOS and Linux manual archive

This is the working POSIX recovery path while the identity-bound piped
bootstrap is unpublished. It does not execute `install.sh`, and it does not
need `PERL_LSP_INSTALLER_REF` or `PERL_LSP_INSTALLER_SHA256`.

1. Open [GitHub Releases](https://github.com/EffortlessMetrics/perl-lsp/releases)
   and choose the `perllsp-<version>-<target>.tar.gz` whose suffix matches the
   [prebuilt table](#prebuilt-releases). Check the latest release page before
   copying a version number. The verified public-beta example on this page is
   `v0.17.0`.
2. Download that archive and the same release's `SHA256SUMS` file. Both are
   co-hosted by the release: matching them proves artifact integrity, not
   independent publisher provenance.
3. Verify the selected asset, then extract it. The published layout is a
   package directory named like the archive stem; it contains `perllsp` and
   `perl-dap`.

```bash
# Replace VERSION and TARGET after checking GitHub Releases.
VERSION=0.17.0
TARGET=x86_64-unknown-linux-gnu
TAG="v${VERSION}"
ASSET="perllsp-${VERSION}-${TARGET}.tar.gz"
BASE="https://github.com/EffortlessMetrics/perl-lsp/releases/download/${TAG}"

curl -fsSL -O "${BASE}/${ASSET}"
curl -fsSL -O "${BASE}/SHA256SUMS"

# Fail closed if SHA256SUMS has no row for this asset, and do not extract
# unless that row verifies. An interactive paste has neither `set -e` nor
# `pipefail`, so extraction is chained with `&&`.
ROW="$(grep -F "$ASSET" SHA256SUMS)" || exit 1
# GNU coreutils (Linux):
printf '%s\n' "$ROW" | sha256sum -c - && tar -xzf "$ASSET"
# macOS:
# printf '%s\n' "$ROW" | shasum -a 256 -c - && tar -xzf "$ASSET"
```

Put the extracted directory (`perllsp-${VERSION}-${TARGET}`) on your `PATH`,
then inspect the binaries:

```bash
perllsp --version
perl-dap --version
```

A reviewed clone is the other working POSIX alternative: from a checkout,
`bash install.sh` executes the sibling [`scripts/install.sh`](../../scripts/install.sh)
directly and never reaches the piped-bootstrap identity gate. See
[Installer Script (macOS and Linux)](#installer-script-macos-and-linux).

## Windows

Use the [manual archive](#manual-archive) for both `perllsp.exe` and
`perl-dap.exe`, or the published PowerShell script for `perllsp.exe` only.

### Published PowerShell script

The [published script at commit 866d832](https://github.com/EffortlessMetrics/perl-lsp/blob/866d83285b69c7a80276735cbdc2b20d66694d86/install.ps1) selects
`perllsp-<version>-x86_64-pc-windows-msvc.zip`. It supports x86_64 Windows
and selects the same x64 archive on Windows 11 ARM64, where x64 emulation is
available. Windows 10 ARM64 cannot run that archive; the script rejects the
fallback before downloading. Build from source there or on unsupported
architectures.

The script verifies the archive against the release `SHA256SUMS` file and
aborts on a checksum mismatch. If the manifest cannot be downloaded, has no
matching row, cannot be parsed, or the archive hash cannot be computed, it
warns and continues without verification. This is not fail-closed integrity
verification or independent publisher provenance.

It installs `perllsp.exe` into `%USERPROFILE%\.local\bin` by default. It does
not install `perl-dap.exe`, atomically promote a server/adapter pair, or
provide health-driven rollback. It may print PATH instructions, but a similar
directory name can make its PATH check report success incorrectly. It does
not update PATH automatically. Open **Edit environment variables for your
account** from Start, select **Path** under **User variables**, and add the
exact install directory as a separate entry if it is absent. Open a new
terminal and verify `perllsp --version` before configuring your editor.

Download and inspect this same script revision before running it. Pass
`-Version` to select a release and `-InstallDir` to change the install directory:

```powershell
irm https://raw.githubusercontent.com/EffortlessMetrics/perl-lsp/866d83285b69c7a80276735cbdc2b20d66694d86/install.ps1 -OutFile install.ps1
# Review install.ps1, then:
.\install.ps1 -Version 0.17.0 -InstallDir C:\tools\bin
```

If PowerShell refuses to run the downloaded script, either unblock it
(`Unblock-File .\install.ps1`) or run it in a session that allows local scripts.

### Development-checkout installer

[`install.ps1`](../../install.ps1) in this development repository has stronger
checks than the published script above. It requires `SHA256SUMS` before
downloading the release zip, requires exactly one lowercase SHA-256 row for
the selected asset, and verifies the archive before extraction. Missing,
duplicate, malformed, or mismatched checksum evidence fails closed. This
proves archive integrity against the co-hosted manifest, not independent
publisher provenance.

The clone-local installer also promotes `perllsp.exe` and `perl-dap.exe` as
one product unit through an immutable candidate directory and an atomic
current pointer. Windows uses a file `current` pointer replaced with
`MoveFileEx` and PATH-visible `perllsp.cmd` / `perl-dap.cmd` shims that follow
that pointer, without requiring privileged file symlinks or independent PATH
copies. Clone-local PowerShell product-unit promotion is proven by the hosted
Windows installer-powershell-checksum-contract job on
[#12815](https://github.com/EffortlessMetrics/perl-lsp-swarm/pull/12815).
Health confirmation, whole-unit rollback after failed startup, and PATH
persistence remain separate claims. These development guarantees do not
describe the script downloaded from the publication repository above.

### Manual archive

Download `perllsp-<version>-x86_64-pc-windows-msvc.zip` from
[GitHub Releases](https://github.com/EffortlessMetrics/perl-lsp/releases),
extract it, and put the directory containing `perllsp.exe` and `perl-dap.exe`
on your `PATH`. This is the path with the fewest moving parts and the one the
release assets are proven against.

### Windows package managers

The repository owns manifest sources for three Windows package managers, and
release automation refreshes them on every release:

| Manager | Manifest source | Package identifier | Automation target |
| --- | --- | --- | --- |
| Scoop | `distribution/scoop/perl-lsp.json` | `perl-lsp` | bump PR to `ScoopInstaller/Main` |
| Chocolatey | `distribution/chocolatey/perl-lsp.nuspec` | `perl-lsp` | bump PR to `chocolatey-community/chocolatey-coreteampackages` |
| winget | `distribution/winget/perl-lsp.yaml` | `EffortlessMetrics.perl-lsp` | repo-local manifest only |

These are **not** proven-current install paths. The Scoop and Chocolatey
workflows open pull requests against community repositories that this project
does not control, and submission of the winget manifest to `winget-pkgs` is
still a manual follow-up (see `distribution/windows/README.md`). Before relying
on one, confirm the package is actually published and at the version you expect:

```powershell
scoop search perl-lsp
choco search perl-lsp
winget search EffortlessMetrics.perl-lsp
```

If it is missing or behind, use the [manual archive](#manual-archive) — it is
the direct route to the published `perllsp.exe` and `perl-dap.exe` pair.

## Homebrew via the EffortlessMetrics tap

`perllsp` is distributed through the owned EffortlessMetrics Homebrew tap, not
Homebrew/core. The tap version is not verified by the v0.17.0 GitHub receipt;
inspect the formula version before installing:

```bash
brew install effortlessmetrics/tap/perllsp
```

Equivalent two-step form:

```bash
brew tap effortlessmetrics/tap
brew install perllsp
```

This covers macOS Intel, macOS Apple Silicon, Linux x86_64, and Linux aarch64 via Linuxbrew. Formula publication is an independent channel and must be verified separately.

Shell completions are not installed by default. To add them:

```bash
perllsp --completion bash > "$(brew --prefix)/etc/bash_completion.d/perllsp"
perllsp --completion zsh > "$(brew --prefix)/share/zsh/site-functions/_perllsp"
perllsp --completion fish > "$(brew --prefix)/share/fish/completions/perllsp.fish"
```

## Install From Source

Use this when you want to test the workspace locally or build a release binary
before publishing:

```bash
git clone https://github.com/EffortlessMetrics/perl-lsp.git
cd perl-lsp
cargo build --release --bin perllsp -p perllsp
```

If you want Cargo to build and install the published package into
Cargo's bin directory instead:

```bash
cargo install perllsp
```
> The crates.io package `perl-lsp` is a different project, not this language server.

## Prebuilt Releases

GitHub Releases provides the verified public-beta v0.17.0 archives for the supported platforms.
Check the latest release page before copying a version number.

Most Linux users should choose the `gnu` archive. Use `musl` mainly for Alpine
Linux or musl-based containers. You do not need both GNU and musl archives.

These suffixes are Rust target triples. On Linux, `unknown` is the standard
vendor field and is expected; choose based on the final `gnu` or `musl` segment.

| Your system | Asset suffix |
| --- | --- |
| Linux x64 / AMD64, most distributions | `x86_64-unknown-linux-gnu` |
| Linux ARM64, most distributions | `aarch64-unknown-linux-gnu` |
| Linux x64 / AMD64, Alpine or musl containers | `x86_64-unknown-linux-musl` |
| Linux ARM64, Alpine or musl containers | `aarch64-unknown-linux-musl` |
| macOS Intel | `x86_64-apple-darwin` |
| macOS Apple Silicon | `aarch64-apple-darwin` |
| Windows x86_64 | `x86_64-pc-windows-msvc` |

## After Installation

Once `perllsp` is installed, add it to your editor with the command:

```bash
perllsp --stdio
```

Then inspect the install from a shell before debugging editor integration:

```bash
perllsp --doctor
```

`perllsp --health` is also available as a liveness probe. It prints `ok <version>`
but does not inspect Perl, workspace, or module-lookup
configuration. For CI, use explicit checks for the environment paths your job
requires rather than treating the doctor report or its exit status as a gate.

## Release Maintainers

If you are preparing a release, keep this page aligned with
[RELEASE.md](../../RELEASE.md) and
[project/PUBLISHING_ROADMAP.md](../project/PUBLISHING_ROADMAP.md). The release
workflow and final checks live there, not here.
