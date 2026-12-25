#[cfg(test)]
mod provider_version_guard {
    use perl_parser::{Parser, declaration::DeclarationProvider, declaration::ParentMap};
    use std::sync::Arc;

    use perl_tdd_support::{must, must_some};

    // The staleness guard warns and declines in both debug and release builds.
    #[test]
    fn provider_declines_when_used_with_stale_version() {
        let code = "my $x = 5;\n$x + 1;";
        let mut p = Parser::new(code);
        let ast = Arc::new(must(p.parse()));

        let mut pm: ParentMap = ParentMap::default();
        DeclarationProvider::build_parent_map(&ast, &mut pm, None);

        let prov = DeclarationProvider::new(ast, code.to_string(), "file:///x".into())
            .with_parent_map(&pm)
            .with_doc_version(1);

        let usage = must_some(code.rfind("$x"));
        let links = must_some(prov.find_declaration(usage, 1));
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].target_selection_range, (3, 5));
        assert!(prov.find_declaration(usage, 2).is_none(), "stale AST must not return links");
    }
}
