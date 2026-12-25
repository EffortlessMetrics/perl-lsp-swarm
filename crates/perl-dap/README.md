# perl-dap

Use this crate when you need the native Debug Adapter Protocol server for Perl.

`perl-dap` is the runtime layer of the debugger stack. It speaks DAP over stdio
to editors, dispatches requests, validates breakpoints, and renders observed
runtime state for DAP-capable editors and tools. Authenticated debugger-peer TCP
is a backend transport, not an editor transport.

## Boundaries

- The native parser and source-fact stack validates breakpoints and source identities.
- Platform and shell helpers resolve the Perl executable, normalize paths, and build launch environments.
- Stack, variable, value, and evaluation modules project current debugger state into DAP types.
- The backend-neutral model supports the native runtime and explicit optional debugger peers.

## Key pieces

- `DapServer`, `DapConfig`, and `DapMode` wire the native server runtime.
- `DebugAdapter` handles request routing and protocol state.
- `TcpAttachConfig` and `BreakpointStore` support DAP attach configuration and breakpoint tracking.

## Run modes

### Native launch

```bash
perl-dap --stdio
```

Editor TCP (`--socket` / editor `--port`) is retired. Those flags still parse
and fail before bind with a `perl-dap --stdio` migration, including when
combined with `--external-peer`. Do not start `perl-dap` as an ambient DAP
listener for an editor.

A line breakpoint is reported as verified only once the Perl debugger has
set it. That works in the launched program and in every file Perl loads with
`use` or `require`, also inside a string `eval`. Files are matched by the real
file on disk, so symlinks and relative `@INC` entries work.

- Until Perl loads the file, the breakpoint stays unverified with a message that
  says so. It is set before the file's own code runs, and a `breakpoint` event
  then reports the same breakpoint ID as verified.
- Code that runs while the program is still compiling, such as the top level of
  a file loaded with `use`, cannot be stopped in.
- A file run with `do FILE` gets its breakpoints only if they are set again
  after it has been loaded.
- A change made while the program runs takes effect at its next stop.
- If the line on disk no longer matches what Perl loaded, the breakpoint stays
  unverified.

A breakpoint can have a condition, a hit count and a log message, in any
combination. Perl evaluates them where the breakpoint is, with the variables,
`use strict` and features of that place.

- A hit count is a number (`3` stops at the third hit) or a comparison: `>= 3`,
  `> 3`, `<= 3`, `< 3`, `%3`. Only hits for which the condition holds count.
  Reaching the line by stepping counts too. The count is kept until the
  breakpoint itself changes or the program restarts.
- A log message is written to the debug console and never stops the program.
  Each `{expression}` in it is replaced by its value.
- An expression with a syntax error is refused, with Perl's message.
- If a condition fails while the program runs, the program does not stop there.
  The debug console says why, once for each breakpoint.
- Perl keeps a sub's outer variables only if the sub uses them. A condition
  that names another one fails with `Variable "$x" is not available`.
- Evaluating an expression does not change `$_`, `$@`, `$!`, `$1`, `$.` and the
  like. What the expression itself changes, such as assigning to a variable of
  the program or reading from a file, stays changed.
- Breakpoints inside functions that a condition calls are ignored during that
  call.
- Each pass over such a breakpoint costs time: on a recent machine about 0.03 ms
  for a condition and 0.015 ms for a hit count alone. In a loop that runs
  millions of times that is noticeable, as in Perl's own debugger.

A launch that sets its own `PERL5DB` replaces the adapter's debugger start-up.
Breakpoints then work only in the launched program, and those with a condition,
hit count or log message are refused. There, if the debugger may
have received a breakpoint command but does not acknowledge it, the adapter
invalidates the session and reports the failure.

## External dependencies

Native launch and DAP attach use the built-in Rust adapter plus a local Perl
installation. The Rust parser-backed runtime and workspace support crates are
compiled into the shipped `perl-dap` binary; users do not install internal
crates separately.

`Perl::LanguageServer` is not required: it is not a runtime backend, package
feature, or user prerequisite. External tools may be used in repository-only
conformance lanes, but the published crate contains no PLS process launcher or
DAP proxy.

Optional debugger peers such as ptkdb are explicit, unbundled integrations where
`perl-dap` remains the DAP server. They are not selected automatically and are
bounded by their own capability and proof status.

## Benchmarks

```bash
# Full benchmark suite (config/platform + live session groups)
cargo bench -p perl-dap --bench dap_benchmarks

# Filter to live-session groups (stable names for diffing)
cargo bench -p perl-dap --bench dap_benchmarks -- dap_live_launch
cargo bench -p perl-dap --bench dap_benchmarks -- dap_live_attach
cargo bench -p perl-dap --bench dap_benchmarks -- dap_live_session
```

Live-session benchmark function names:

- `launch_cold`
- `launch_warm`
- `attach_loopback`
- `set_breakpoints_100`
- `step_continue_p95`
- `stack_trace_live`
- `variables_root`
- `variables_child_page`
- `evaluate_safe_blocked`
- `evaluate_live_simple`
