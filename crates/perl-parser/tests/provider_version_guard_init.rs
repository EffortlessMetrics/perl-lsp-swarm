#[cfg(test)]
mod provider_version_guard_init {
    use perl_parser::{Parser, declaration::DeclarationProvider};
    use perl_tdd_support::{must, must_some};
    use std::sync::Arc;

    #[test]
    fn provider_defaults_to_version_zero() {
        let code = "my $x = 5;\n$x + 1;";
        let mut parser = Parser::new(code);
        let ast = Arc::new(must(parser.parse()));

        // Create provider WITHOUT calling with_doc_version
        let provider =
            DeclarationProvider::new(ast, code.to_string(), "file:///test.pl".to_string());

        let usage = must_some(code.rfind("$x"));
        let links = must_some(provider.find_declaration(usage, 0));
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].target_selection_range, (3, 5));
        assert!(
            provider.find_declaration(usage, 1).is_none(),
            "default version must reject version 1"
        );
    }

    #[test]
    fn provider_works_with_doc_version() {
        let code = "my $x = 5;\n$x + 1;";
        let mut parser = Parser::new(code);
        let ast = Arc::new(must(parser.parse()));

        // Create provider WITH with_doc_version
        let provider =
            DeclarationProvider::new(ast, code.to_string(), "file:///test.pl".to_string())
                .with_doc_version(1);

        let usage = must_some(code.rfind("$x"));
        let links = must_some(provider.find_declaration(usage, 1));
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].target_selection_range, (3, 5));
        assert!(
            provider.find_declaration(usage, 0).is_none(),
            "explicit version must replace the default"
        );
    }
}
