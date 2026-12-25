//! Dead-code diagnostics on library modules.
//!
//! A `.pm` file is an API whose callers can live outside the workspace, so its
//! packages and public subroutines are not dead just because nothing here names
//! them. Private (`_name`) subroutines still are, unless something uses them.

use perl_workspace::workspace::workspace_index::WorkspaceIndex;
use url::Url;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn unused(files: &[(&str, &str)]) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    let index = WorkspaceIndex::new();
    for (uri, code) in files {
        index.index_initial_file(Url::parse(uri)?, (*code).to_string())?;
    }
    let mut names: Vec<String> =
        index.find_unused_symbols_for_diagnostics().into_iter().map(|s| s.name).collect();
    names.sort();
    Ok(names)
}

#[test]
fn public_module_api_is_not_dead_code() -> TestResult {
    let names = unused(&[(
        "file:///lib/Tie/Hash.pm",
        "package Tie::Hash;\nuse constant LIMIT => 5;\nsub new { 1 }\n\
         package Tie::StdHash;\nsub TIEHASH { 1 }\n1;\n",
    )])?;
    assert_eq!(names, Vec::<String>::new());
    Ok(())
}

#[test]
fn a_modules_own_package_is_never_unused_even_with_a_private_name() -> TestResult {
    let names = unused(&[(
        "file:///lib/Foo/_Impl.pm",
        "package Foo::_Impl;\nsub run { 1 }\n{ package Foo::_Orphan; sub go { 1 } }\n1;\n",
    )])?;
    assert_eq!(names, ["Foo::_Orphan"]);
    Ok(())
}

#[test]
fn scripts_keep_reporting_public_subroutines() -> TestResult {
    let names = unused(&[(
        "file:///bin/tool.pl",
        "sub open_log { 1 }\nsub path { 1 }\n\
         my $path = '/tmp';\nprint \"usage: open_log first $path\";\n",
    )])?;
    assert_eq!(names, ["open_log", "path"], "a lookalike word is not a call");
    Ok(())
}

#[test]
fn private_subroutines_are_dead_only_when_unreferenced() -> TestResult {
    let module = "package My::Num;\n\
        use overload '+' => \\&_plus, '-' => '_minus';\n\
        sub _plus { 1 }\nsub _minus { 1 }\nsub _dead { 1 }\nsub _used_elsewhere { 1 }\n1;\n";
    let caller = "package Other;\nsub go { My::Num::_used_elsewhere() }\n1;\n";
    let names = unused(&[("file:///lib/My/Num.pm", module), ("file:///lib/Other.pm", caller)])?;
    assert_eq!(names, ["_dead"]);
    Ok(())
}

#[test]
fn package_variables_used_inside_a_regex_are_not_dead() -> TestResult {
    let names = unused(&[(
        "file:///lib/My/Text.pm",
        "package My::Text;\nour $WORD = qr/a/;\nour $GHOST = 1;\n\
         sub scan { $_[0] =~ /^$WORD+/ }\n1;\n",
    )])?;
    assert_eq!(names, ["$GHOST"]);
    Ok(())
}
