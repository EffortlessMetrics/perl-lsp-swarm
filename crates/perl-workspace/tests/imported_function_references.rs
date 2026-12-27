//! References on an exported function must include its callers in other files
//! (#19907), without pulling in unrelated functions of the same name (#6110).
//!
//! Everything here is asked of the workspace index alone. In the server, an
//! open caller is also found by a text search over open documents, which hides
//! an index that forgot it; these files are never open.

use perl_workspace::workspace::workspace_index::{SymKind, SymbolKey, WorkspaceIndex};
use std::sync::Arc;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

const EXPORTER: &str = "file:///lib/Util2.pm";
const CALLER: &str = "file:///t/caller.t";
const NONE: [u32; 0] = [];

/// `Util2` with the given export declaration, defining `by_name` and `hidden`.
fn exporter(declaration: &str) -> String {
    format!(
        "package Util2;\nuse strict; use warnings;\nuse parent 'Exporter';\n{declaration}\n\
         sub by_name {{ return 2 }}\nsub hidden {{ return 3 }}\n1;\n"
    )
}

fn index(files: &[(&str, &str)]) -> Result<WorkspaceIndex> {
    let index = WorkspaceIndex::new();
    for (uri, source) in files {
        index.index_initial_file_str(uri, source)?;
    }
    Ok(index)
}

fn key(package: &str, name: &str) -> SymbolKey {
    SymbolKey { pkg: Arc::from(package), name: Arc::from(name), sigil: None, kind: SymKind::Sub }
}

/// 1-based lines of `uri` reported as references to `package::name`.
fn lines(index: &WorkspaceIndex, package: &str, name: &str, uri: &str) -> Vec<u32> {
    index
        .find_refs(&key(package, name))
        .into_iter()
        .filter(|location| location.uri == uri)
        .map(|location| location.range.start.line + 1)
        .collect()
}

/// Lines of the caller that reference `Util2::by_name`.
fn caller_lines(declaration: &str, caller: &str) -> Result<Vec<u32>> {
    let module = exporter(declaration);
    // The exporter may be indexed after its callers.
    let callers_first = index(&[(CALLER, caller), (EXPORTER, &module)])?;
    let exporter_first = index(&[(EXPORTER, &module), (CALLER, caller)])?;
    let found = lines(&callers_first, "Util2", "by_name", CALLER);
    assert_eq!(found, lines(&exporter_first, "Util2", "by_name", CALLER), "order must not matter");
    Ok(found)
}

#[test]
fn imported_calls_are_references_for_every_import_form() -> Result<()> {
    let optional = "our @EXPORT_OK = qw( by_name );";
    let default = "our @EXPORT = qw( by_name );";
    let tagged = "our @EXPORT_OK = qw( by_name );\nour %EXPORT_TAGS = ( all => [qw( by_name )] );";
    for (declaration, import) in [
        (optional, "use Util2 qw( by_name );"),
        (optional, "use Util2 'by_name';"),
        (optional, "use Util2 1.2 qw( by_name );"),
        (optional, "use Util2 qw( &by_name );"),
        (optional, "use Util2 qw( /^by_/ );"),
        (optional, "use Util2 @names;"),
        (optional, "BEGIN { require Util2; Util2->import('by_name'); }"),
        (default, "use Util2;"),
        (default, "use Util2 1.2;"),
        (default, "use Util2 v1.2.3;"),
        (default, "use Util2 ':DEFAULT';"),
        (default, "use Util2 qw( !hidden );"),
        (default, "use Util2 tests => 5;"),
        (tagged, "use Util2 qw( :all );"),
        (tagged, "use Util2 qw( :all hidden );"),
    ] {
        let caller = format!("use strict;\n{import}\nprint by_name();\n");
        assert_eq!(caller_lines(declaration, &caller)?, [3], "{declaration} with {import}");
    }
    Ok(())
}

#[test]
fn imported_calls_are_references_when_the_export_list_is_not_literal() -> Result<()> {
    for (declaration, import) in [
        ("our @EXPORT_OK = qw( by_name );\nour %EXPORT_TAGS = ( all => \\@EXPORT_OK );", ":all"),
        (
            "Readonly::Array our @EXPORT_OK => qw( by_name );\nReadonly::Hash our %EXPORT_TAGS => ( all => [ @EXPORT_OK ] );",
            ":all",
        ),
        ("our @EXPORT = qw( hidden );\npush @EXPORT, 'by_name';", ":DEFAULT"),
        ("our (@EXPORT, @EXPORT_OK);\npush @EXPORT => qw{ by_name };", ":DEFAULT"),
        ("our @EXPORT = ( 'hidden', map { $_ } names() );", ":DEFAULT"),
        ("sub import { no strict 'refs'; *{ caller() . '::by_name' } = \\&by_name }", ":x"),
    ] {
        let caller = format!("use strict;\nuse Util2 qw( {import} );\nprint by_name();\n");
        assert_eq!(caller_lines(declaration, &caller)?, [3], "{declaration}");
    }
    Ok(())
}

#[test]
fn a_same_named_function_from_another_package_is_not_a_reference() -> Result<()> {
    let default = "our @EXPORT = qw( by_name );";
    let optional = "our @EXPORT_OK = qw( by_name );";
    let opaque = "our @EXPORT = names();";
    for (declaration, caller) in [
        // No import at all, or one that brings in nothing.
        (default, "by_name();\n"),
        (default, "use Util2 ();\nby_name();\n"),
        (default, "require Util2;\nby_name();\n"),
        (optional, "use Util2;\nby_name();\n"),
        ("our @EXPORT = qw( by_name hidden );", "use Util2 qw( hidden );\nby_name();\n"),
        (default, "use Util2 qw( !by_name );\nby_name();\n"),
        // The name comes from a different module.
        (default, "use Other qw( by_name );\nby_name();\n"),
        (default, "use Util2 (); use Other qw( by_name );\nby_name();\n"),
        (opaque, "use Util2;\nuse Other qw( by_name );\nby_name();\n"),
        // The caller has its own function.
        (default, "use Util2;\nsub by_name { 1 }\nby_name();\n"),
        // The import belongs to another package in the same file.
        (default, "package A;\nuse Util2;\npackage B;\nsub by_name { 1 }\nsub go { by_name() }\n"),
        (default, "package A { use Util2; }\npackage B { sub go { by_name() } }\n"),
        (default, "use Util2;\nOther::by_name();\n"),
    ] {
        assert_eq!(caller_lines(declaration, caller)?, NONE, "{declaration} with {caller}");
    }
    Ok(())
}

#[test]
fn an_unlisted_function_is_not_reached_by_a_tag_or_default_import() -> Result<()> {
    let module = exporter(
        "our @EXPORT = qw( by_name );\nour @EXPORT_OK = @EXPORT;\n\
         our %EXPORT_TAGS = ( all => [qw( by_name )] );",
    );
    let index = index(&[
        (EXPORTER, &module),
        (CALLER, "use Util2;\nhidden();\nby_name();\n"),
        ("file:///t/tag.t", "use Util2 ':all';\nhidden();\nby_name();\n"),
    ])?;
    assert_eq!(lines(&index, "Util2", "hidden", CALLER), NONE);
    assert_eq!(lines(&index, "Util2", "hidden", "file:///t/tag.t"), NONE);
    assert_eq!(lines(&index, "Util2", "by_name", CALLER), [3]);
    assert_eq!(lines(&index, "Util2", "by_name", "file:///t/tag.t"), [3]);
    Ok(())
}

#[test]
fn a_reexported_function_is_followed_to_its_definition() -> Result<()> {
    let module = exporter("our @EXPORT_OK = qw( by_name );");
    let index = index(&[
        (EXPORTER, &module),
        (
            "file:///lib/Toolbox.pm",
            "package Toolbox;\nuse parent 'Exporter';\nuse Util2 qw( by_name );\n\
             our @EXPORT = qw( by_name );\n1;\n",
        ),
        (
            "file:///lib/Rival.pm",
            "package Rival;\nuse parent 'Exporter';\nour @EXPORT = qw( by_name );\n\
             sub by_name { 9 }\n1;\n",
        ),
        (CALLER, "use Toolbox;\nby_name();\n"),
        ("file:///t/rival.t", "use Rival;\nby_name();\n"),
    ])?;
    assert_eq!(lines(&index, "Util2", "by_name", CALLER), [2]);
    assert_eq!(lines(&index, "Util2", "by_name", "file:///t/rival.t"), NONE);
    assert_eq!(lines(&index, "Rival", "by_name", "file:///t/rival.t"), [2]);
    assert_eq!(lines(&index, "Rival", "by_name", CALLER), NONE);
    Ok(())
}

#[test]
fn modules_that_export_each_other_do_not_loop() -> Result<()> {
    let index = index(&[
        ("file:///lib/A.pm", "package A;\nuse B;\nour @EXPORT = qw( f );\n1;\n"),
        ("file:///lib/B.pm", "package B;\nuse A;\nour @EXPORT = qw( f );\n1;\n"),
        (EXPORTER, "package Util2;\nsub f { 1 }\n1;\n"),
        (CALLER, "use A;\nf();\n"),
    ])?;
    assert_eq!(lines(&index, "Util2", "f", CALLER), NONE);
    Ok(())
}

#[test]
fn usage_counts_and_call_hierarchy_include_imported_callers() -> Result<()> {
    let module = exporter("our @EXPORT_OK = qw( by_name );");
    let index = index(&[
        (EXPORTER, &module),
        (CALLER, "use Util2 qw( by_name );\nby_name();\nmy $code = \\&by_name;\n"),
        ("file:///t/other.t", "package Other;\nby_name();\n"),
    ])?;
    assert_eq!(index.count_usages("Util2::by_name"), 2);
    let calls = index.find_call_refs(&key("Util2", "by_name"));
    assert_eq!(calls.len(), 1, "a code reference is not a call: {calls:?}");
    assert_eq!((calls[0].uri.as_str(), calls[0].range.start.line), (CALLER, 1));
    Ok(())
}

#[test]
fn an_edit_to_either_file_updates_the_answer() -> Result<()> {
    let with_name = exporter("our @EXPORT = qw( by_name );");
    let index = index(&[(EXPORTER, &with_name), (CALLER, "use Util2;\nby_name();\n")])?;
    assert_eq!(lines(&index, "Util2", "by_name", CALLER), [2]);

    index.index_initial_file_str(EXPORTER, &exporter("our @EXPORT = qw( hidden );"))?;
    assert_eq!(lines(&index, "Util2", "by_name", CALLER), NONE, "no longer exported");

    index.index_initial_file_str(EXPORTER, &exporter("our @EXPORT = names();"))?;
    assert_eq!(lines(&index, "Util2", "by_name", CALLER), [2], "export list is unknown");

    index.index_initial_file_str(EXPORTER, &exporter("our @EXPORT = qw( hidden );"))?;
    assert_eq!(lines(&index, "Util2", "by_name", CALLER), NONE, "the old gap must not linger");

    index.index_initial_file_str(CALLER, "use Util2 qw( by_name );\nby_name();\n")?;
    assert_eq!(lines(&index, "Util2", "by_name", CALLER), [2], "asked for by name");
    Ok(())
}

#[test]
fn a_builtin_call_needs_a_visible_import_to_reach_a_same_named_function() -> Result<()> {
    let calls = "my @list;\npush(@list, 1);\nunlink($list[0]);\n";
    for (declaration, import, pushes, unlinks) in [
        // The export interface is unreadable, so Perl's own functions are called.
        ("sub import { 1 }", "use Util2;", &NONE[..], &NONE[..]),
        ("our @EXPORT = names();", "use Util2;", &NONE[..], &NONE[..]),
        ("sub import { 1 }", "use Util2 qw( :all );", &NONE[..], &NONE[..]),
        // A visible import replaces the builtin.
        ("our @EXPORT = qw( push unlink );", "use Util2;", &[3][..], &[4][..]),
        ("sub import { 1 }", "use Util2 qw( push );", &[3][..], &NONE[..]),
    ] {
        let module =
            format!("package Util2;\n{declaration}\nsub push {{ 1 }}\nsub unlink {{ 1 }}\n1;\n");
        let caller = format!("{import}\n{calls}");
        let index = index(&[(EXPORTER, &module), (CALLER, &caller)])?;
        let context = format!("{declaration} with {import}");
        assert_eq!(lines(&index, "Util2", "push", CALLER), pushes, "{context}");
        assert_eq!(lines(&index, "Util2", "unlink", CALLER), unlinks, "{context}");
    }
    Ok(())
}

#[test]
fn a_file_that_patches_an_import_does_not_own_the_module_exports() -> Result<()> {
    const PATCH: &str = "file:///t/patch.t";
    let patch = "use Util2 ();\nsub patched { 1 }\n*Util2::import = \\&patched;\n";
    let module = exporter("our @EXPORT = qw( by_name );");
    let index = index(&[(EXPORTER, &module), (CALLER, "use Util2;\nby_name();\nhidden();\n")])?;
    let assert_answer = |hidden: &[u32], when: &str| {
        assert_eq!(lines(&index, "Util2", "by_name", CALLER), [2], "by_name {when}");
        assert_eq!(lines(&index, "Util2", "hidden", CALLER), hidden, "hidden {when}");
    };
    assert_answer(&NONE, "before the patch");

    // The replaced `import` may export anything, `hidden` included.
    index.index_initial_file_str(PATCH, patch)?;
    assert_answer(&[3], "with the patch");
    index.index_initial_file_str(EXPORTER, &format!("{module}# edited\n"))?;
    assert_answer(&[3], "after the module is indexed again");

    index.index_initial_file_str(PATCH, "use Util2 ();\n")?;
    assert_answer(&NONE, "after the patch is edited away");

    index.index_initial_file_str(PATCH, patch)?;
    assert_answer(&[3], "with the patch restored");
    index.remove_file(PATCH);
    assert_answer(&NONE, "after the patching file is removed");
    Ok(())
}

#[test]
fn a_patched_import_does_not_hide_what_the_module_reexports() -> Result<()> {
    let module = exporter("our @EXPORT_OK = qw( by_name );");
    let index = index(&[
        (EXPORTER, &module),
        (
            "file:///lib/Toolbox.pm",
            "package Toolbox;\nuse Util2 qw( by_name );\nsub import { 1 }\n1;\n",
        ),
        ("file:///t/patch.t", "sub patched { 1 }\n*Toolbox::import = \\&patched;\n"),
        (CALLER, "use Toolbox;\nby_name();\n"),
    ])?;
    assert_eq!(lines(&index, "Util2", "by_name", CALLER), [2]);
    Ok(())
}
