//! Unused framework packages keep their `dead-code-package` hint (#18342).
//!
//! Workspace indexing classifies `use Moo` / `use Moo::Role` packages as
//! Class / Role so `workspace/symbol` matches document symbols. The dead-code
//! provider must still treat them as packages.

#[cfg(not(target_arch = "wasm32"))]
mod tests {
    use perl_lsp_rs_core::providers::diagnostics::detect_dead_code;
    use perl_parser_core::position::LineStartsCache;
    use perl_workspace::workspace_index::WorkspaceIndex;
    use url::Url;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn package_hints(uri: &str, source: &str) -> Result<Vec<String>, Box<dyn std::error::Error>> {
        let index = WorkspaceIndex::new();
        index.index_initial_file(Url::parse(uri)?, source.to_string())?;
        let line_cache = LineStartsCache::new(source);
        Ok(detect_dead_code(&index, uri, source, &line_cache)
            .into_iter()
            .filter(|diagnostic| diagnostic.code.as_deref() == Some("dead-code-package"))
            .map(|diagnostic| diagnostic.message)
            .collect())
    }

    #[test]
    fn unused_plain_and_framework_packages_report_alike() -> TestResult {
        let plain =
            package_hints("file:///lib/My/Plain.pm", "package My::Plain;\nuse strict;\n1;\n")?;
        assert_eq!(plain.len(), 1, "control: an unused plain package is reported: {plain:?}");

        for (uri, source) in [
            ("file:///lib/My/MooClass.pm", "package My::MooClass;\nuse Moo;\n1;\n"),
            ("file:///lib/My/MooRole.pm", "package My::MooRole;\nuse Moo::Role;\n1;\n"),
        ] {
            let hints = package_hints(uri, source)?;
            assert_eq!(
                hints.len(),
                1,
                "an unused framework package must be reported: {uri} {hints:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn native_class_is_not_reported_as_unused_package() -> TestResult {
        let hints = package_hints(
            "file:///lib/Point.pm",
            "use v5.38;\nuse experimental 'class';\nclass Point { field $x :param = 0; }\nmy $p = Point->new;\n",
        )?;
        assert!(
            hints.is_empty(),
            "native classes keep main's behaviour (no package hint): {hints:?}"
        );
        Ok(())
    }
}
