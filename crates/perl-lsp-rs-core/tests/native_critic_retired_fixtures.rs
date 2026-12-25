//! Source fixtures of the deleted `BuiltInAnalyzer`, held against the native
//! critic (#9068).
//!
//! The text-scan analyzer reported five Perl::Critic policies. Each has a
//! `native.*` owner; these are the cases its own tests pinned, so deleting it
//! loses none of them. The rows run through [`NativeCriticService`], the only
//! critic entry point left in the product.

use perl_lsp_rs_core::config::{EffectiveCriticState, ServerConfig};
use perl_lsp_rs_core::tooling::perl_critic::{
    NativeCriticService, NativeCriticSubject, RunGate, critic_source_identity_for_uri,
};
use perl_parser_core::Parser;

type TestResult = Result<(), Box<dyn std::error::Error>>;

const STRICT: &str = "native.testing.require_use_strict";
const WARNINGS: &str = "native.testing.require_use_warnings";
const BAREWORD: &str = "native.io.bareword_filehandle";
const TWO_ARG: &str = "native.io.two_arg_open";
const STRING_EVAL: &str = "native.security.string_eval";
const OWNERS: [&str; 5] = [STRICT, WARNINGS, BAREWORD, TWO_ARG, STRING_EVAL];

fn strict_profile() -> EffectiveCriticState {
    let mut config = ServerConfig::default();
    config.update_from_value(&serde_json::json!({
        "critic": { "profile": "strict", "severity": 1 }
    }));
    config.effective_critic_state(None)
}

/// `(rule, zero-based line)` for every finding of a policy the analyzer had.
fn findings(source: &str) -> Result<Vec<(String, u32)>, Box<dyn std::error::Error>> {
    let ast = Parser::new(source).parse()?;
    let uri = "file:///fixture.pl";
    let run = NativeCriticService::analyze(NativeCriticSubject::accepted(
        uri,
        critic_source_identity_for_uri(uri, 0),
        &ast,
        source,
        strict_profile(),
        Vec::new(),
        RunGate::open(),
        RunGate::open(),
    ));
    Ok(run
        .findings()
        .iter()
        .filter(|finding| OWNERS.contains(&finding.public_code()))
        .map(|finding| (finding.public_code().to_string(), finding.range().start.line))
        .collect())
}

#[test]
fn native_rules_own_every_retired_builtin_fixture() -> TestResult {
    const PRAGMAS: &str = "use strict;\nuse warnings;\n";
    let rows: [(&str, String, &[(&str, u32)]); 11] = [
        ("bareword handle", format!("{PRAGMAS}open(FILE, '<', 'foo.txt');\n"), &[(BAREWORD, 2)]),
        ("lexical handle", format!("{PRAGMAS}open(my $fh, '<', 'foo.txt');\n"), &[]),
        (
            "two-argument open",
            format!("{PRAGMAS}open FH, $path;\n"),
            &[(BAREWORD, 2), (TWO_ARG, 2)],
        ),
        ("interpolated eval", format!("{PRAGMAS}eval \"$src\";\n"), &[(STRING_EVAL, 2)]),
        ("variable eval", format!("{PRAGMAS}eval $code;\n"), &[(STRING_EVAL, 2)]),
        ("single-quoted eval", format!("{PRAGMAS}eval 'print 1';\n"), &[(STRING_EVAL, 2)]),
        ("block eval", format!("{PRAGMAS}eval {{ my $x = 1; }};\n"), &[]),
        (
            "commented pragmas",
            "# use strict;\n# use warnings;\nmy $x = 1;\n".to_string(),
            &[(STRICT, 0), (WARNINGS, 0)],
        ),
        (
            "strictures is another module",
            "use strictures;\nuse warnings;\nmy $x = 1;\n".to_string(),
            &[(STRICT, 0)],
        ),
        ("Test2::V0 supplies both", "use Test2::V0;\nok(1);\ndone_testing;\n".to_string(), &[]),
        (
            "Test2::V0 without strict",
            "use Test2::V0 -no_strict => 1;\nok(1);\ndone_testing;\n".to_string(),
            &[(STRICT, 0)],
        ),
    ];

    for (name, source, expected) in rows {
        let mut actual = findings(&source)?;
        actual.sort();
        let mut expected: Vec<(String, u32)> =
            expected.iter().map(|(rule, line)| (rule.to_string(), *line)).collect();
        expected.sort();
        assert_eq!(actual, expected, "{name}: {source:?}");
    }
    Ok(())
}
