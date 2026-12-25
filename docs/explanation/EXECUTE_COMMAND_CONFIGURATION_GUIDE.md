# ExecuteCommand Configuration and Troubleshooting Guide (*Diataxis: How-to Guide* - Problem-oriented executeCommand solutions)

*Practical guidance for configuring, troubleshooting, and validating `workspace/executeCommand` operations in perl-lsp.*

## Overview

`workspace/executeCommand` exposes server-side commands such as `perl.runTests`,
`perl.runFile`, `perl.runTestSub`, `perl.debugTests`, `perl.runCritic`, and
`perl.explainProviderDecision`.
`perl.explainProviderDecision` returns structured trust fields, a readable
`user_message`, and a local `copyable_payload` that users can paste into bug
reports without sending telemetry.
`perl.runCritic` runs the built-in native critic. It
shares perl-lsp parser, semantic, diagnostic, suppression, severity, code-action,
and receipt surfaces with normal editor diagnostics.

Perl LSP never runs the external `perlcritic` program, so you do not need to
install it.

## Configuration Problems and Solutions

### Problem: An Old `engine` Setting

**Scenario**: The server warns that `[critic].engine` has no effect.

**Solution**: Remove the `engine` line from `.perl-lsp.toml`. The values
`legacy`, `perlcritic`, and `external` used to select the external program; the
native critic runs instead, and the other critic settings still apply.

### Problem: Configuring Native Critic Rules

**Scenario**: You want to tune which native critic rules run and how findings are
reported.

**Solution Steps**:

1. **Set a profile and severity floor**:

```toml
[critic]
engine = "native"
profile = "recommended"

[diagnostics]
perlcritic = true
perlcritic_severity = 3
```

2. **Use profiles for normal rule selection**:

```toml
[critic]
engine = "native"
profile = "recommended" # or "strict"
```

3. **Use compatibility reports for existing include/exclude lists**:

```bash
cargo xtask native-tooling perlcritic-compat \
  --profile .perlcriticrc \
  --receipt target/receipts/native-tooling/perlcritic-compat.json \
  --summary target/receipts/native-tooling/perlcritic-compat.md
```

The Markdown summary includes a suggested native `[critic]` block. It maps
compatible Perl::Critic `include` and `exclude` policy names to native rule IDs
and lists any legacy filters that still need manual review.

4. **Suppress intentional findings inline**:

```perl
## no perl-lsp-critic native.variables.unused_lexical -- kept for API parity
my $unused;
```

Native suppressions are structured: they preserve the rule ID, scope, line, and
optional reason so diagnostics, code actions, and receipts agree.

### Problem: Understanding `.perlcriticrc` Compatibility

**Scenario**: You already have a `.perlcriticrc` and need to know what the native
critic can cover.

**Solution Steps**:

1. **Generate a compatibility receipt**:

```bash
cargo xtask native-tooling perlcritic-compat \
  --profile .perlcriticrc \
  --receipt target/receipts/native-tooling/perlcritic-compat.json \
  --summary target/receipts/native-tooling/perlcritic-compat.md
```

2. **Review classifications**:

- `native-equivalent` - native rule covers the Perl::Critic policy directly
- `native-superset` - native rule covers the policy and adds parser/LSP context
- `approximated` - native behavior is close but not identical
- `unsupported-safe` - unsupported policy has no required runtime effect
- `external-only` - no native rule; run `perlcritic` yourself if you need this policy

3. **Check dashboard status**:

```bash
cargo xtask native-tooling status --markdown docs/project/status/native_tooling.md
```

The dashboard rolls formatter, critic, and compatibility receipt counts into a
single status surface.

### Problem: Performance Optimization

**Scenario**: `perl.runCritic` is slow for large files or causes editor timeouts.

**Solution Steps**:

1. **Prefer native critic for editor workflows**:

```bash
cargo xtask native-tooling check-defaults
```

2. **Use focused runtime tests for diagnostics behavior**:

```bash
cargo test -p perl-lsp-rs native_critic_engine --profile agent --locked --lib -- --nocapture
cargo test -p perl-lsp-rs diagnostics --profile agent --locked --lib -- --nocapture
```

3. **Use fewer rules for large or noisy projects**:

```toml
[critic]
engine = "native"
profile = "recommended"

[diagnostics]
perlcritic_severity = 4
```

## Troubleshooting Common Issues

### Problem: Analysis Results Are Missing or Incomplete

**Scenario**: `perl.runCritic` returns no findings for code where you expected a
diagnostic.

**Diagnostic Steps**:

1. **Check the source parses cleanly enough for native analysis**:

```bash
perl -c your_file.pl
```

2. **Confirm the active critic profile and filters**:

```toml
[critic]
engine = "native"
profile = "recommended"
```

3. **Check whether the rule is below the severity floor or outside the selected profile**:

```toml
[critic]
profile = "strict"

[diagnostics]
perlcritic_severity = 1
```

4. **Run focused diagnostics tests when changing the implementation**:

```bash
cargo test -p perl-lsp-rs-core native_critic --profile agent --locked -- --nocapture
cargo test -p perl-lsp-rs native_critic_engine --profile agent --locked --lib -- --nocapture
```

**Solutions**:

- Fix syntax errors before analysis.
- Lower the severity floor if you intentionally want lower-severity findings.
- Remove accidental excludes.
- Generate a compatibility report if you expected a Perl::Critic policy that has
  not been mapped to a native rule yet.

### Problem: Suppressions Do Not Apply

**Scenario**: A native critic diagnostic remains visible after adding a
suppression comment.

**Diagnostic Steps**:

1. **Use the native rule ID exactly**:

```perl
## no critic native.security.two_arg_open -- legacy open form is deliberate
open(FH, $path);
```

or:

```perl
## no perl-lsp-critic native.security.two_arg_open -- migration shim
open(FH, $path);
```

2. **Verify the suppression is in the intended scope**:

A `## no critic` directive opens at its own line and covers every later matching
finding until a `## use critic` comment closes it, or until the end of the file.
It is never retroactive, so a directive placed below a finding does not suppress
it. Put the directive above the code you mean to exempt, and close the region
with `## use critic` when you do not want it to run to the end of the file.

3. **Run focused suppression tests when changing rule behavior**:

```bash
cargo test -p perl-lsp-rs-core native_critic --profile agent --locked -- --nocapture
```

**Solutions**:

- Use the stable native rule ID from the diagnostic.
- Keep suppression comments close to the relevant code.
- Include a reason so future triage can distinguish intentional debt from a
  stale suppression.

### Problem: LSP Client Integration Issues

**Scenario**: `workspace/executeCommand` does not appear in your editor or
returns errors.

**Diagnostic Steps**:

1. **Verify server capabilities**:

```bash
cargo test -p perl-lsp-rs --test lsp_behavioral_tests -- test_execute_command_capabilities
```

2. **Test JSON-RPC protocol directly**:

```bash
cat > /tmp/test_request.json << 'EOF'
Content-Length: 140

{"jsonrpc":"2.0","id":1,"method":"workspace/executeCommand","params":{"command":"perl.runCritic","arguments":["/tmp/test.pl"]}}
EOF

perllsp --stdio < /tmp/test_request.json
```

3. **Check editor-specific integration**:

**VS Code**:

- Verify the Perl extension is installed and enabled.
- Check the Output panel for LSP errors.
- Restart the LSP server from the Command Palette.

**Neovim**:

```lua
:lua print(vim.inspect(vim.lsp.get_active_clients()))
:lua vim.lsp.buf.execute_command({command="perl.runCritic", arguments={vim.fn.expand("%:p")}})
```

**Emacs**:

```elisp
(lsp-describe-session)
(lsp-execute-command "perl.runCritic" (list (buffer-file-name)))
```

### Problem: Permission and Security Issues

**Scenario**: `executeCommand` fails due to file permissions or path security
restrictions.

**Diagnostic Steps**:

```bash
ls -la your_file.pl
cat your_file.pl > /dev/null && echo "File readable" || echo "File not readable"
cargo test -p perl-parser --test file_completion_tests -- basic_security_test_rejects_path_traversal
```

**Solutions**:

- Fix permissions with `chmod 644 your_file.pl`.
- Use absolute paths when testing direct command calls.
- Verify the LSP server has workspace access to the target project.

## Advanced Configuration Scenarios

### Scenario: CI/CD Integration

**Problem**: You want automated quality analysis that matches editor behavior.

**Solution**:

1. **Use native critic proof commands in CI**:

```yaml
name: Perl Native Critic
on: [push, pull_request]

jobs:
  analyze:
    runs-on: ubuntu-latest
    steps:
    - uses: actions/checkout@v4
    - uses: dtolnay/rust-toolchain@stable
    - name: Native critic diagnostics
      run: |
        cargo test -p perl-lsp-rs-core native_critic --profile agent --locked -- --nocapture
        cargo test -p perl-lsp-rs native_critic_engine --profile agent --locked --lib -- --nocapture
```

2. **Attach compatibility receipts for migration PRs**:

```bash
cargo xtask native-tooling perlcritic-compat \
  --profile .perlcriticrc \
  --receipt target/receipts/native-tooling/perlcritic-compat.json \
  --summary target/receipts/native-tooling/perlcritic-compat.md
```

### Scenario: Multiple Project Configuration

**Problem**: Different projects need different critic policies.

**Solution**:

1. **Project-specific native profiles**:

```toml
# legacy_project/.perl-lsp.toml
[critic]
engine = "native"
profile = "recommended"

[diagnostics]
perlcritic_severity = 4

# new_project/.perl-lsp.toml
[critic]
engine = "native"
profile = "strict"

[diagnostics]
perlcritic_severity = 2
```

2. **Migration compatibility receipts**:

```bash
cargo xtask native-tooling perlcritic-compat \
  --profile legacy_project/.perlcriticrc \
  --receipt target/receipts/native-tooling/legacy-perlcritic-compat.json \
  --summary target/receipts/native-tooling/legacy-perlcritic-compat.md
```

### Scenario: Custom Perl::Critic Policy Integration

**Problem**: You still depend on custom Perl::Critic policies.

**Solution**:

1. **Run `perlcritic` outside Perl LSP for those policies**, for example in CI
   or a pre-commit hook. Perl LSP does not load custom Perl::Critic policies:

```bash
perlcritic --profile .perlcriticrc lib/
```

2. **Document the gap in the compatibility report**:

```bash
cargo xtask native-tooling perlcritic-compat \
  --profile .perlcriticrc \
  --receipt target/receipts/native-tooling/perlcritic-compat.json \
  --summary target/receipts/native-tooling/perlcritic-compat.md
```

3. **Promote high-value custom policies into native rules deliberately**:

New native rules should have stable rule IDs, precise spans, suppression tests,
severity/config coverage, diagnostics coverage, and code-action coverage when a
fix is safe.

## Monitoring and Maintenance

### Performance Monitoring

**Set up performance monitoring**:

```bash
cargo test -p perl-lsp-rs --test lsp_performance_tests -- test_execute_command_latency
RUST_LOG=debug cargo test -p perl-lsp-rs native_critic_engine --profile agent --locked --lib -- --nocapture
```

### Health Checks

**Regular validation procedures**:

```bash
#!/bin/bash
set -euo pipefail

echo "Testing executeCommand and native critic health..."

cargo xtask native-tooling check-defaults
cargo test -p perl-lsp-rs-core native_critic --profile agent --locked -- --nocapture
cargo test -p perl-lsp-rs native_critic_engine --profile agent --locked --lib -- --nocapture
cargo test -p perl-lsp-rs diagnostics --profile agent --locked --lib -- --nocapture

echo "Native executeCommand health checks passed."
```

## Summary

This guide covers:

- Native `perl.runCritic` configuration and profiles
- Compatibility reporting for existing `.perlcriticrc` files
- Suppressions, severity filters, and missing-result triage
- CI patterns that match editor diagnostics
- Maintenance checks for native tooling defaults

The executeCommand critic path is native only. Run `perlcritic` separately if a
project still needs exact Perl::Critic output.
