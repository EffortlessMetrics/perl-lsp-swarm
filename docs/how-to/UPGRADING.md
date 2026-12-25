# Upgrading perl-lsp

Use this guide when you already have `perl-lsp` installed and need to move to
the current public-beta release line without breaking your editor, workspace
config, or downstream crate builds.

The live release truth is:

- Workspace version: [`../../Cargo.toml`](../../Cargo.toml)
- Current project posture: [`../project/CURRENT_STATUS.md`](../project/CURRENT_STATUS.md)
- Release planning: [`../project/ROADMAP.md`](../project/ROADMAP.md)
- Change summary: [`../../CHANGELOG.md`](../../CHANGELOG.md)

## Fast paths

| Situation | Read this | What to do |
| --- | --- | --- |
| You installed the binary with Cargo | [Installation Guide](INSTALLATION.md) | Reinstall from the independently versioned registry with `cargo install --locked perllsp`, or pin `--version 0.17.0` only after verifying that registry receipt |
| You launch through an editor | [Editor Setup](EDITOR_SETUP.md) | Update the server path, then restart the editor |
| You use a project config file | [Configuration Reference](../reference/CONFIG.md) | Reopen the workspace so new settings are picked up |
| You build against the crates | [Changelog](../../CHANGELOG.md) | Bump related crate versions together and rerun tests |
| Something broke after the upgrade | [Troubleshooting](TROUBLESHOOTING.md) | Check PATH, stale binaries, and config drift |

## Compatibility expectations

This is a public-beta product. Use the [stability policy](../reference/STABILITY.md) to decide what an upgrade may require:

- patch releases in the same 0.Y line preserve the published API and documented behavior;
- pre-1.0 minor releases may intentionally remove or rename public items; facade-crate breaks require a Migration section; other published support-crate changes remain governed by their release notes and crate-level documentation;
- editor capability advertising and DAP preview behavior can change as support is measured, even when the binary still starts;
- publication channels are independent. A GitHub Release, crates.io version, marketplace entry, and Homebrew formula are separate receipts.

When crossing a minor release, read the matching release notes before changing configuration or code. When crossing several releases, read each intervening migration section rather than assuming the latest note describes every break.

## 1. Reinstall the server

If you want the current published public-beta binary, reinstall it rather than
trying to patch an old checkout in place.

```bash
cargo install --locked perllsp
cargo install --locked perl-dap
```

If you install from a local checkout, rebuild from the release line you want to run.

```bash
cargo install --locked --path crates/perllsp --force
cargo install --locked --path crates/perl-dap --force
```

If you use another package manager or a manual binary install, update that path first and then confirm `perllsp --version` reports the expected build.

## 2. Refresh editor wiring

Editors usually fail after an upgrade for one of three reasons: the executable path points at an older install, the editor cached a previous language-server process, or the project config changed.

- Re-check the language server path in the editor settings.
- Restart the editor after reinstalling the binary. An editor that was open keeps running the server it started.
- If you use workspace settings, reopen the project root so the language server reindexes with the current config.
- If the editor still launches the wrong binary, remove stale PATH entries before trying again.
- In VS Code, upgrading the extension does not always upgrade the server. Where the
  extension downloads its server (macOS, Windows, and Linux on ARM), it keeps using the
  one it already has until you accept the update prompt or run
  **Reinstall Server Binary** from the Command Palette.

See:

- [Installation Guide](INSTALLATION.md)
- [Editor Setup](EDITOR_SETUP.md)
- [Troubleshooting](TROUBLESHOOTING.md)

## 3. Upgrade downstream crates

If your project depends on `perl-lsp` crates directly, upgrade the related
crates together so the public-beta version line stays aligned.

- Update the dependent crate versions to the current public-beta release line.
- Regenerate your lockfile.
- Rebuild and rerun your tests.
- If compile errors mention removed or renamed APIs, check the matching release notes in `CHANGELOG.md` before changing code.

For release planning and current posture, use:

- [`CURRENT_STATUS.md`](../project/CURRENT_STATUS.md)
- [`ROADMAP.md`](../project/ROADMAP.md)

## 4. Verify the upgrade

After upgrading, confirm the binary and the editor are using the expected build.

```bash
perllsp --version
perllsp --health
```

Then open a small Perl file and confirm:

- the server starts cleanly
- diagnostics appear as expected
- completions and hover still work
- no stale path or config warnings show up in the editor log

## Rollback and stale-state recovery

If the upgrade introduced a regression:

1. record perllsp --version, the editor, OS, workspace root, and failing operation;
2. restore the last known-good binary or pin the desired release tag;
3. restart the editor and remove only the affected workspace cache or index if the troubleshooting guide identifies it as stale;
4. retain the failing receipt before retrying with a different version.

Do not treat --health as proof that editor capabilities or workspace indexing are correct; it only proves that the executable starts.

### Go back to the previous release

Go back with the same tool you installed with. Your settings and project files stay
as they are. The commands use v0.17.0 as the example.

Linux and macOS, from a clone of the current release:

```bash
VERSION=v0.17.0 bash install.sh
```

Install the newer version again the same way when you are ready.

Windows, from a clone of the current release:

```powershell
.\install.ps1 -Version v0.17.0
```

Cargo:

```bash
cargo install --locked --force perllsp --version 0.17.0
```

VS Code:

1. Download `perl-lsp-rs-0.17.0.vsix` from
   [GitHub Releases](https://github.com/EffortlessMetrics/perl-lsp/releases/tag/v0.17.0).
2. Run **Extensions: Install from VSIX...** and choose the file.
3. Turn off **Auto Update** for the extension, or VS Code will upgrade it again.
4. Reload the window.

On Linux x64 the older server is inside the package, so you are done. On other platforms
the extension downloads its server, and takes the newest release unless you pin one:

1. Set `perl-lsp.channel` to `tag` and `perl-lsp.versionTag` to `v0.17.0`.
2. Run **Reinstall Server Binary** from the Command Palette.

Set `perl-lsp.channel` back to `latest` when you upgrade again.

## 5. If something still looks wrong

Check these first:

- `perllsp --version` shows the version you expected
- your editor points at the same binary you just installed
- PATH does not still prefer an older install
- workspace config changes were saved and the project was reopened
- the issue is not already covered in [Troubleshooting](TROUBLESHOOTING.md)

If you are jumping across more than one release, read the relevant `CHANGELOG.md` sections before you retry the upgrade. For crate consumers, rerun the SemVer and public-API checks named in [the stability policy](../reference/STABILITY.md).
