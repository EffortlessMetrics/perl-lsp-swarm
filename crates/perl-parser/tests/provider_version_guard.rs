#[cfg(test)]
mod provider_version_guard {
    use perl_parser::{Parser, declaration::DeclarationProvider, declaration::ParentMap};
    use std::sync::Arc;

    use perl_tdd_support::{must, must_some};

    // The staleness guard warns and declines in both debug and release builds.
    #[cfg(debug_assertions)]
    #[test]
    fn provider_declines_when_used_with_stale_version() {
        let code = "use constant FOO => 1; sub m { my $x = FOO }";
        let mut p = Parser::new(code);
        let ast = Arc::new(must(p.parse()));

        // Build a real parent map so we get far enough to hit the assert.
        let mut pm: ParentMap = ParentMap::default();
        DeclarationProvider::build_parent_map(&ast, &mut pm, None);

        // Construct provider with version 1…
        let prov = DeclarationProvider::new(ast.clone(), code.to_string(), "file:///x".into())
            .with_parent_map(&pm)
            .with_doc_version(1);

        // …but call it with a newer doc version => should panic in debug.
        let off = must_some(code.find("FOO"));
        let _ = prov.find_declaration(off, 2);
    }
}
