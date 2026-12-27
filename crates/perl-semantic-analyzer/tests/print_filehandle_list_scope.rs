//! `print $fh (LIST)` uses the scalar `$fh`; it is not a subscript of `@fh`.
//! `print $arr[0]` and `print $arr [0]` do read `@arr`.

use perl_semantic_analyzer::Parser;
use perl_semantic_analyzer::analysis::scope_analyzer::ScopeAnalyzer;
use perl_semantic_analyzer::pragma_tracker::PragmaTracker;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn issues(body: &str) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    let code = format!("use strict;\nuse warnings;\n{body}\n");
    let ast = Parser::new(&code).parse()?;
    let pragmas = PragmaTracker::build(&ast);
    Ok(ScopeAnalyzer::new()
        .analyze(&ast, &code, &pragmas)
        .iter()
        .map(|issue| format!("{:?} {}", issue.kind, issue.variable_name))
        .collect())
}

#[test]
fn a_parenthesized_list_does_not_hide_the_filehandle() -> TestResult {
    for statement in [
        "print $fh (1, 2);",
        "print $fh ($c ? 1 : 2, 3);",
        "printf $fh ('%s %s', 1, 2);",
        "printf $fh ('%s %s', $c ? 1 : 2, 3);",
        "say $fh (1, 2);",
    ] {
        let found = issues(&format!("my ($fh, $c) = @_;\nprint $c;\n{statement}"))?;
        assert_eq!(found, Vec::<String>::new(), "{statement}");
    }
    Ok(())
}

#[test]
fn an_undeclared_filehandle_is_reported_as_a_scalar() -> TestResult {
    assert_eq!(issues("print $fh (1, 2);")?, ["UndeclaredVariable $fh"]);
    Ok(())
}

#[test]
fn a_printed_element_still_reads_its_container() -> TestResult {
    for statement in [
        "my @arr = (1); print $arr[0];",
        "my @arr = (1); print $arr [0];",
        "my %h = (a => 1); print $h{a};",
    ] {
        assert_eq!(issues(statement)?, Vec::<String>::new(), "{statement}");
    }
    Ok(())
}
