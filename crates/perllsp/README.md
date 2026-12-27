# perllsp

`perllsp` is a native Perl 5 language server. It gives any editor that speaks the
[Language Server Protocol](https://microsoft.github.io/language-server-protocol/)
completion, diagnostics, hover, go to definition, find references, rename, code actions,
formatting, and workspace symbols for Perl code.

It is one self-contained binary built on its own Perl parser. The language server does not
need a Perl interpreter, `perltidy`, or `perlcritic`.

`perllsp` is the server from the [perl-lsp project](https://github.com/EffortlessMetrics/perl-lsp).
It is public beta software: some features are more complete than others, and you should expect
rough edges in large or highly dynamic codebases.

## Install

**VS Code.** Install the extension. It downloads a matching `perllsp` for you, so you do not
need Cargo:

```bash
code --install-extension EffortlessMetrics.perl-lsp-rs
```

**Any other editor, with Cargo.** This needs a Rust toolchain:

```bash
cargo install perllsp --locked
```

The crates.io package named `perl-lsp` is a different project. The package for this server is
`perllsp`.

**Without Rust.** Prebuilt archives for Linux, macOS, and Windows are on
[GitHub Releases](https://github.com/EffortlessMetrics/perl-lsp/releases). The
[installation guide](https://github.com/EffortlessMetrics/perl-lsp/blob/master/docs/how-to/INSTALLATION.md)
covers checksums, Homebrew, and Windows. Each channel is versioned separately, so check
`perllsp --version` after installing.

`cargo install perllsp` installs the language server only. The debugger is a separate
program; see [Debugging](#debugging).

## Check that it works

Confirm that the binary runs:

```bash
perllsp --version
perllsp --health
```

`--health` prints `ok` and the version. Next, run the parser over a file of your own and see
how the server views your project:

```bash
perllsp --check lib/MyModule.pm
perllsp --doctor .
```

`--check` parses the files you list without running any Perl. `--doctor` reports the
project configuration, the module search paths in effect, and the Perl it found, if any.

## Set up your editor

VS Code needs nothing beyond the extension. Other editors need to start this command for Perl
files:

```bash
perllsp --stdio
```

The command waits silently for an editor to connect, so seeing no output in a terminal is
normal.

For example, in Neovim 0.11.3 or newer, save this as `lsp/perllsp.lua` in your configuration
directory:

```lua
return {
  cmd = { 'perllsp', '--stdio' },
  filetypes = { 'perl' },
  root_markers = {
    { '.perl-lsp.toml', 'Makefile.PL', 'Build.PL', 'cpanfile', 'dist.ini' },
    '.git',
  },
}
```

Then add this line to `init.lua`:

```lua
vim.lsp.enable('perllsp')
```

The [editor setup guide](https://github.com/EffortlessMetrics/perl-lsp/blob/master/docs/how-to/EDITOR_SETUP.md)
has instructions for Vim, Emacs, Helix, Sublime Text, IntelliJ IDEA, and others, and says where
an integration is not ready yet. A setup guide means the configuration is documented, not that
every version of that editor has been tested.

### Your first session

1. Open your project's root directory, not a single file, so the server can find your modules.
2. Open a Perl file and delete the right-hand side of an assignment, leaving `my $x = ;`. An
   error should appear on that line. Undo the change and it should clear.
3. Put the cursor on a call to a subroutine that is defined in another file of the project and
   use your editor's "go to definition" command.

If a step does nothing, see [Troubleshooting](#troubleshooting).

## Configure a project

No configuration is needed if your modules live in `lib`, the project root, or
`local/lib/perl5`. For anything else, add a `.perl-lsp.toml` file at the project root. You can
commit it so that everyone on the project gets the same settings in any editor:

```toml
[perl]
include_paths = ["lib", "local/lib/perl5", "vendor/lib"]
```

The [configuration reference](https://github.com/EffortlessMetrics/perl-lsp/blob/master/docs/reference/CONFIG.md)
lists every setting, including diagnostics, formatting, and editor-side options.

## What to expect

`perllsp` reads your code; it does not run it. Perl that only takes shape at run time, such as
string `eval`, `AUTOLOAD`, symbol-table changes, and generated methods, cannot always be
resolved. In those cases the server is meant to give a weaker answer or none, and to refuse a
rename it cannot show to be safe.

- [Editor trust guide](https://github.com/EffortlessMetrics/perl-lsp/blob/master/docs/how-to/EDITOR_TRUST.md):
  when the server acts, falls back, or refuses, and how to ask it why
- [Support tiers](https://github.com/EffortlessMetrics/perl-lsp/blob/master/docs/project/status/SUPPORT_TIERS.md):
  how well each feature is supported, and the evidence for it
- [Dynamic Perl constructs](https://github.com/EffortlessMetrics/perl-lsp/blob/master/docs/reference/DYNAMIC_CONSTRUCTS.md):
  what static analysis can and cannot see

## Debugging

The debugger is a separate Debug Adapter Protocol server named
[`perl-dap`](https://docs.rs/perl-dap), and it is in preview. It is included in the release
archives and needs a local Perl interpreter. The
[debugging guide](https://github.com/EffortlessMetrics/perl-lsp/blob/master/docs/tutorials/DAP_USER_GUIDE.md)
shows how to set it up.

## Troubleshooting

- **The editor cannot find the server.** Run `perllsp --version` in a terminal. If that works,
  give the editor the full path to the binary, because editors often start with a different
  `PATH`.
- **A module is reported as missing.** Run `perllsp --doctor .` from the project root and
  compare the listed `@INC` roots with where the module lives. Then adjust `include_paths`.
- **Something else is wrong.** Start the server with `perllsp --stdio --log` to write a log to
  standard error, which most editors show in their language server output.

The [troubleshooting guide](https://github.com/EffortlessMetrics/perl-lsp/blob/master/docs/how-to/TROUBLESHOOTING.md)
goes further. To report a problem, open an
[issue](https://github.com/EffortlessMetrics/perl-lsp/issues/new/choose) and include the output
of `perllsp --identity-json`.

## Names in this project

| Name | What it is |
| --- | --- |
| `perllsp` | This Cargo package and the language server command |
| `perl-lsp` | The project and its GitHub repository. On crates.io, `perl-lsp` is an unrelated package |
| `EffortlessMetrics.perl-lsp-rs` | The VS Code extension |
| [`perl-lsp-rs`](https://docs.rs/perl-lsp-rs) | The Rust library that implements the server, imported as `perl_lsp` |
| [`perl-dap`](https://docs.rs/perl-dap) | The debugger |
| [`perl-parser`](https://docs.rs/perl-parser) | The Perl parser, for tools that need syntax trees rather than a server |

## License

Licensed under either MIT or Apache-2.0, at your option.
