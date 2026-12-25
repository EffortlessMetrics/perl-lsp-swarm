//! PL900 for `say` in files that declare no Perl version (#19943).
//!
//! The scope analyzer reports these, not the version lint, so the test goes
//! through the diagnostics provider that joins the two.

use std::sync::Arc;

use perl_lsp_rs_core::providers::diagnostics::DiagnosticsProvider;
use perl_parser::Parser;

fn say_warnings(source: &str) -> usize {
    let output = Parser::new(source).parse_with_recovery();
    let ast = Arc::new(output.ast);
    DiagnosticsProvider::new()
        .get_diagnostics(&ast, &output.diagnostics, source, None)
        .iter()
        .filter(|d| d.code.as_deref() == Some("PL900") && d.message.contains("say"))
        .count()
}

#[test]
fn say_that_a_module_supplies_is_clean() {
    for source in [
        "use Perl6::Say;\nsay 'x';\n",
        "use Say::Compat;\nsay 'x';\n",
        "use common::sense;\nsay 'x';\n",
        "use Catmandu::Sane 1.0;\nsay 'x';\n",
        "{ use common::sense; say 'x'; }\n",
    ] {
        assert_eq!(say_warnings(source), 0, "a module supplies say in:\n{source}");
    }
}

#[test]
fn say_that_nothing_supplies_is_reported() {
    for source in [
        "say 'x';\n",
        "use Try::Tiny;\nsay 'x';\n",
        "use Perl6::Say ();\nsay 'x';\n",
        "use Say::Compat ();\nsay 'x';\n",
        "{ use common::sense; }\nsay 'x';\n",
        "package A1;\nuse Perl6::Say;\npackage B1;\nsay 'x';\n",
    ] {
        assert_eq!(say_warnings(source), 1, "nothing supplies say in:\n{source}");
    }
}
