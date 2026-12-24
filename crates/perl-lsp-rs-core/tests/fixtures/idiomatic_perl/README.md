# Idiomatic Perl, zero ERROR diagnostics

Short files of ordinary Perl that `perl -c` accepts. The test
`tests/idiomatic_perl_zero_errors.rs` runs each one through the diagnostics
provider and fails if any row has ERROR severity. Warnings and hints are allowed.

## Add a case

1. Add a small `.pl` or `.pm` file here, named after the idiom it covers. The
   test finds it on its own. Keep one idiom per file, so that a fix clears whole
   files.
2. Check that Perl accepts it, from this directory: `perl -cw your_file.pl`.
   `MooClass.pm` and `MooseClass.pm` need Moo, Moose and Try::Tiny from CPAN for
   this step. The Rust test needs neither Perl nor CPAN.
3. Run the gate:
   `bash scripts/cargo-admitted test -p perl-lsp-rs-core --test idiomatic_perl_zero_errors --locked`

## When a file fails

Fix the diagnostic, not the Perl. If the fix has to come later, add the file to
`EXPECTED_FAILURES` in the test with an open issue number and the false codes.

An entry must be deleted once its file is clean: the test fails until it is, so
the list can only shrink. A listed file still fails on any code not in its entry.
