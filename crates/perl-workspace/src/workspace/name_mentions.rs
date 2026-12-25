//! Textual evidence that a defined name is mentioned again in its own file.
//!
//! The reference index records references the parser can type. It has no entry
//! for a name inside `use overload '+' => \&_plus`, a regex, or a bareword call
//! to a constant. Dead-code diagnostics consult this second source before they
//! call a symbol unused, so such uses do not become false hints.

use perl_parser_core::syntax::source_context::{SourceRegionIndex, SourceRegionKind};

/// How a mention has to be spelled to count for a symbol.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MentionShape {
    /// A bareword: subroutine, constant, or package name.
    Bareword,
    /// A package variable: the name must follow a sigil or `::`.
    Variable,
}

/// Lazily classified text of one file.
pub(crate) struct NameMentions<'a> {
    source: &'a str,
    regions: Option<SourceRegionIndex>,
}

impl<'a> NameMentions<'a> {
    pub(crate) fn new(source: &'a str) -> Self {
        Self { source, regions: None }
    }

    /// Whether `name` (without a sigil) occurs outside its own declaration.
    ///
    /// `definition_start` is the byte offset where the defining statement
    /// begins; the first mention at or after it is the declared name itself.
    /// `sub name` occurrences (forward declarations and redefinitions),
    /// comments, POD, and `__DATA__` text are not evidence.
    pub(crate) fn mentioned_outside_definition(
        &mut self,
        name: &str,
        definition_start: usize,
        shape: MentionShape,
    ) -> bool {
        if name.is_empty() {
            return false;
        }
        let source = self.source;
        let mut declaration_seen = false;
        for (start, _) in source.match_indices(name) {
            let before = source.get(..start).unwrap_or_default();
            let after = source.get(start + name.len()..).unwrap_or_default();
            if before.chars().next_back().is_some_and(is_name_char)
                || after.chars().next().is_some_and(is_name_char)
                || (shape == MentionShape::Variable && !follows_sigil(before))
                || !self.is_live_text(start)
            {
                continue;
            }
            if !declaration_seen && start >= definition_start {
                declaration_seen = true;
                continue;
            }
            if !follows_sub_keyword(before) {
                return true;
            }
        }
        false
    }

    fn is_live_text(&mut self, offset: usize) -> bool {
        let source = self.source;
        let regions = self.regions.get_or_insert_with(|| SourceRegionIndex::build(source));
        !matches!(
            regions.kind_at_offset(offset),
            SourceRegionKind::LineComment | SourceRegionKind::Pod | SourceRegionKind::DataSection
        )
    }
}

fn is_name_char(ch: char) -> bool {
    ch == '_' || ch.is_alphanumeric()
}

fn follows_sigil(before: &str) -> bool {
    let before = before.strip_suffix('{').unwrap_or(before);
    before.ends_with(['$', '@', '%', '*', '#']) || before.ends_with("::")
}

fn follows_sub_keyword(before: &str) -> bool {
    let trimmed = before.trim_end();
    trimmed.len() < before.len()
        && trimmed
            .strip_suffix("sub")
            .is_some_and(|rest| !rest.chars().next_back().is_some_and(is_name_char))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mentioned(source: &str, name: &str, definition: &str, shape: MentionShape) -> bool {
        let start = source.find(definition).unwrap_or(source.len());
        assert!(start < source.len(), "fixture must contain {definition:?}");
        NameMentions::new(source).mentioned_outside_definition(name, start, shape)
    }

    #[test]
    fn uses_the_reference_index_cannot_type_count() {
        for (source, name, definition) in [
            ("use overload '+' => \\&_plus;\nsub _plus { 1 }\n", "_plus", "sub _plus"),
            ("sub _call { 1 }\nmy $c = $o->can('_call');\n", "_call", "sub _call"),
            ("use constant MAX => 5;\nmy $m = 2 * MAX;\n", "MAX", "use constant"),
        ] {
            assert!(mentioned(source, name, definition, MentionShape::Bareword), "{source}");
        }
        let regex = "our $WORD = qr/a/;\nmy $r = qr/$WORD+/;\n";
        assert!(mentioned(regex, "WORD", "our", MentionShape::Variable));
    }

    #[test]
    fn declarations_and_prose_do_not_count() {
        for source in [
            "sub _dead { 1 }\n",
            "sub _dead;\nsub _dead { 1 }\n",
            "# _dead is old\nsub _dead { 1 }\n",
            "sub _dead { 1 }\n\n=pod\n\n_dead\n\n=cut\n",
            "sub _dead { 1 }\n__END__\n_dead();\n",
            "sub _dead { 1 }\nsub _dead_too { _undead() }\n",
        ] {
            assert!(!mentioned(source, "_dead", "sub _dead", MentionShape::Bareword), "{source}");
        }
    }

    #[test]
    fn a_variable_needs_a_sigil() {
        let bareword = "our %opts = ();\nmy $x = { opts => 1 };\n";
        assert!(!mentioned(bareword, "opts", "our", MentionShape::Variable));
        for used in ["$opts{a}", "keys %opts", "${opts}{a}", "%My::opts"] {
            let source = format!("our %opts = ();\nmy $x = {used};\n");
            assert!(mentioned(&source, "opts", "our", MentionShape::Variable), "{used}");
        }
    }
}
