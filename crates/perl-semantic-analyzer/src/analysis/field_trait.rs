//! Compatibility decoding for `field` trait spellings.
//!
//! The parser retains a `field` declaration's attributes as raw source
//! spellings such as `param`, `reader`, or `writer(write_name)`. Downstream
//! compatibility consumers previously compared those spellings against exact
//! bare strings, which silently discarded every explicitly named form.
//!
//! This module decodes one admitted spelling once and preserves its identity:
//! the trait family, the spelling as retained, and the argument disposition. It
//! deliberately assigns no profile semantics — whether a language or module
//! profile admits a decoded form remains the caller's decision, so decoding
//! alone cannot widen a core or `Object::Pad` claim.
//!
//! # What "as retained" does and does not mean
//!
//! `raw_spelling` is the parser's value, byte for byte — this module normalizes
//! nothing into it. That is *not* the same as the original source bytes. The
//! parser rebuilds an attribute by concatenating token text, so internal
//! whitespace and comments are already gone before anything here runs:
//! `:param(foo - bar)` and `:param(foo-bar)` both arrive as `param(foo-bar)`,
//! while Perl treats them as different constructor keys. The two are
//! indistinguishable at this layer, so no decoder rule can separate them; the
//! collapsed form is used, which is correct for contiguous spellings and wrong
//! for spaced ones. Recovering the true bytes needs the argument source range
//! that `perl_ast::DeclarationAttributeSyntax` models — tracked by #14998.
//!
//! # Terminal disposition
//!
//! This is a bounded compatibility path, not a canonical fact producer. It
//! consumes the string attributes the parser retains today and is expected to
//! be replaced by the typed declaration-attribute syntax owned by
//! `perl_ast::DeclarationAttributeSyntax` once that value reaches the `field`
//! declaration node, and then removed after canonical generated-member facts
//! are promoted. It must not grow into a second long-lived attribute parser.

use perl_module::parse_module_token;

/// The trait family a decoded `field` attribute belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FieldTraitKind {
    /// `:param` — the field participates in constructor parameters.
    Param,
    /// `:reader` — a read accessor is generated.
    Reader,
    /// `:writer` — a write accessor is generated.
    Writer,
    /// `:accessor` — a combined read/write accessor is generated.
    Accessor,
    /// `:mutator` — a combined read/write accessor is generated.
    Mutator,
    /// Any other attribute, including user or extension attributes.
    ///
    /// An unknown family never generates a member and never widens a known
    /// trait's meaning, no matter what argument it carries.
    Unknown,
}

/// The disposition of a decoded trait's parenthesized argument.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FieldTraitArgument {
    /// The bare spelling, as in `:reader`. The family's default applies.
    None,
    /// An exact static identifier, as in `:reader(read_name)`.
    ///
    /// This is the only form that can name a generated *method*, because a
    /// method name must be a callable identifier.
    StaticName(String),
    /// Static argument text that is not an identifier, as in `:param(foo-bar)`,
    /// `:param(1bad)`, or even `:param($dyn)`.
    ///
    /// Perl takes a `:param` argument as literal constructor-key text, sigils
    /// included — verified on 5.38.2, where a class declaring
    /// `:param($dyn) :param(foo@arr) :param(foo%bar)` is constructed with
    /// exactly those strings as keys, and the *value* of `$dyn` is rejected.
    /// So this is a legitimate spelling for a key even though it can never
    /// name a method. Families that generate methods reject it; the `:param`
    /// family accepts it.
    LiteralText(String),
    /// Delimiters were present but the argument body was empty, as in
    /// `:reader()`.
    Empty,
    /// The opening delimiter was never closed, as in `:reader(`.
    ///
    /// The source proposition is incomplete, so this state stays explicit
    /// rather than degrading into either the bare default or an invented name.
    Unclosed,
}

/// One decoded `field` trait spelling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DecodedFieldTrait {
    /// The trait family this spelling belongs to.
    pub(crate) kind: FieldTraitKind,
    /// The attribute spelling exactly as the parser retained it.
    ///
    /// Preserved so compatibility consumers and later diagnostics do not have
    /// to re-derive source identity from a normalized value.
    pub(crate) raw_spelling: String,
    /// The decoded argument disposition.
    pub(crate) argument: FieldTraitArgument,
}

impl DecodedFieldTrait {
    /// Decode one raw attribute spelling.
    ///
    /// Decoding never evaluates the argument and never infers a name that the
    /// source did not spell.
    pub(crate) fn decode(raw_spelling: &str) -> Self {
        let spelling = raw_spelling.trim();
        let (name, argument) = match spelling.find('(') {
            None => (spelling, FieldTraitArgument::None),
            Some(open) => {
                let (name, rest) = spelling.split_at(open);
                // `rest` starts at the opening delimiter.
                let argument = match rest.strip_prefix('(').and_then(|body| body.strip_suffix(')'))
                {
                    // Unclosed argument: the source proposition is incomplete.
                    None => FieldTraitArgument::Unclosed,
                    Some(body) => decode_argument_body(body),
                };
                (name, argument)
            }
        };

        Self {
            kind: FieldTraitKind::from_name(name.trim()),
            raw_spelling: raw_spelling.to_owned(),
            argument,
        }
    }

    /// Return true when this is the bare spelling of its family.
    pub(crate) fn is_bare(&self) -> bool {
        matches!(self.argument, FieldTraitArgument::None)
    }
}

impl FieldTraitKind {
    fn from_name(name: &str) -> Self {
        match name {
            "param" => Self::Param,
            "reader" => Self::Reader,
            "writer" => Self::Writer,
            "accessor" => Self::Accessor,
            "mutator" => Self::Mutator,
            _ => Self::Unknown,
        }
    }
}

fn decode_argument_body(body: &str) -> FieldTraitArgument {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return FieldTraitArgument::Empty;
    }
    if is_static_name(trimmed) {
        FieldTraitArgument::StaticName(trimmed.to_owned())
    } else {
        FieldTraitArgument::LiteralText(trimmed.to_owned())
    }
}

/// Return true when `name` is a static Perl method-name identifier.
///
/// Only an identifier can name a generated method. Non-identifier static text
/// is still meaningful as a `:param` constructor key, and is reported as
/// [`FieldTraitArgument::LiteralText`] rather than discarded.
///
/// Reuses [`parse_module_token`] so generated accessor names follow the same
/// Unicode Word ∩ XID rules as module identifiers, without admitting qualified
/// names or the lexer's broader emoji allowances (#14999).
///
/// This is deliberately not `char::is_alphanumeric`: that rejects combining
/// marks Perl accepts (`e\u{0301}`), and admits names Perl rejects, such as a
/// superscript digit (`a\u{00B2}`) or a leading combining mark (`\u{0345}x`).
fn is_static_name(name: &str) -> bool {
    if name.is_empty() || name.contains("::") || name.contains('\'') {
        return false;
    }
    let Some(span) = parse_module_token(name, 0) else {
        return false;
    };
    span.start == 0 && span.end == name.len()
}

/// Decode every attribute spelling on one `field` declaration, in source order.
///
/// Each spelling is decoded exactly once; callers then select the families
/// they care about from the result.
pub(crate) fn decode_all(attributes: &[String]) -> Vec<DecodedFieldTrait> {
    attributes.iter().map(|attribute| DecodedFieldTrait::decode(attribute)).collect()
}

/// Select the first decoded trait of `kind` in source order.
///
/// The first trait of a family owns that family's result. A malformed or
/// unsupported first spelling fails closed rather than falling through to a
/// later duplicate, so a broken spelling can never be repaired into a
/// generated member by an unrelated attribute.
pub(crate) fn first_trait_of_kind(
    decoded: &[DecodedFieldTrait],
    kind: FieldTraitKind,
) -> Option<&DecodedFieldTrait> {
    decoded.iter().find(|decoded| decoded.kind == kind)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decoded(spelling: &str) -> (FieldTraitKind, FieldTraitArgument) {
        let decoded = DecodedFieldTrait::decode(spelling);
        assert_eq!(
            decoded.raw_spelling, spelling,
            "the raw spelling must survive decoding unchanged"
        );
        (decoded.kind, decoded.argument)
    }

    #[test]
    fn decodes_every_admitted_spelling_shape() {
        let cases: &[(&str, FieldTraitKind, FieldTraitArgument)] = &[
            // Bare forms keep their family default.
            ("param", FieldTraitKind::Param, FieldTraitArgument::None),
            ("reader", FieldTraitKind::Reader, FieldTraitArgument::None),
            ("writer", FieldTraitKind::Writer, FieldTraitArgument::None),
            ("accessor", FieldTraitKind::Accessor, FieldTraitArgument::None),
            ("mutator", FieldTraitKind::Mutator, FieldTraitArgument::None),
            // Explicit static names are retained exactly.
            (
                "param(ext_name)",
                FieldTraitKind::Param,
                FieldTraitArgument::StaticName("ext_name".to_owned()),
            ),
            (
                "reader(read_name)",
                FieldTraitKind::Reader,
                FieldTraitArgument::StaticName("read_name".to_owned()),
            ),
            (
                "writer(write_name)",
                FieldTraitKind::Writer,
                FieldTraitArgument::StaticName("write_name".to_owned()),
            ),
            (
                "accessor(access_name)",
                FieldTraitKind::Accessor,
                FieldTraitArgument::StaticName("access_name".to_owned()),
            ),
            (
                "mutator(mutate_name)",
                FieldTraitKind::Mutator,
                FieldTraitArgument::StaticName("mutate_name".to_owned()),
            ),
            // A leading underscore is a valid identifier, not a private marker
            // to be stripped at decode time.
            (
                "reader(_hidden)",
                FieldTraitKind::Reader,
                FieldTraitArgument::StaticName("_hidden".to_owned()),
            ),
            // Empty arguments stay an explicit bounded state.
            ("reader()", FieldTraitKind::Reader, FieldTraitArgument::Empty),
            ("writer(   )", FieldTraitKind::Writer, FieldTraitArgument::Empty),
            // Malformed and dynamic arguments never become static names.
            ("reader(", FieldTraitKind::Reader, FieldTraitArgument::Unclosed),
            ("writer(write_name", FieldTraitKind::Writer, FieldTraitArgument::Unclosed),
            (
                "reader($dyn)",
                FieldTraitKind::Reader,
                FieldTraitArgument::LiteralText("$dyn".to_owned()),
            ),
            (
                "reader(1bad)",
                FieldTraitKind::Reader,
                FieldTraitArgument::LiteralText("1bad".to_owned()),
            ),
            // Non-identifier static text is a real `:param` key, so it is
            // preserved as literal text rather than discarded. Families that
            // generate methods reject it separately.
            (
                "reader(a-b)",
                FieldTraitKind::Reader,
                FieldTraitArgument::LiteralText("a-b".to_owned()),
            ),
            (
                "reader(get())",
                FieldTraitKind::Reader,
                FieldTraitArgument::LiteralText("get()".to_owned()),
            ),
            (
                "accessor(Foo::bar)",
                FieldTraitKind::Accessor,
                FieldTraitArgument::LiteralText("Foo::bar".to_owned()),
            ),
            (
                "param(1bad)",
                FieldTraitKind::Param,
                FieldTraitArgument::LiteralText("1bad".to_owned()),
            ),
            (
                "param(foo-bar)",
                FieldTraitKind::Param,
                FieldTraitArgument::LiteralText("foo-bar".to_owned()),
            ),
            // Unknown families never borrow a known trait's meaning.
            ("Custom", FieldTraitKind::Unknown, FieldTraitArgument::None),
            (
                "Custom(read_name)",
                FieldTraitKind::Unknown,
                FieldTraitArgument::StaticName("read_name".to_owned()),
            ),
            ("Reader", FieldTraitKind::Unknown, FieldTraitArgument::None),
            ("readers", FieldTraitKind::Unknown, FieldTraitArgument::None),
            ("myreader", FieldTraitKind::Unknown, FieldTraitArgument::None),
        ];

        for (spelling, kind, argument) in cases {
            assert_eq!(
                decoded(spelling),
                (*kind, argument.clone()),
                "decoding `{spelling}` did not preserve its source identity"
            );
        }
    }

    #[test]
    fn canonical_identifier_authority_admits_unicode_and_rejects_non_identifiers() {
        let unicode_cases: &[(&str, FieldTraitArgument)] = &[
            ("reader(manĝis)", FieldTraitArgument::StaticName("manĝis".to_owned())),
            ("writer(naïve)", FieldTraitArgument::StaticName("naïve".to_owned())),
            ("accessor(कvalue)", FieldTraitArgument::StaticName("कvalue".to_owned())),
            // `char::is_alphanumeric` rejects the combining mark.
            ("mutator(e\u{0301})", FieldTraitArgument::StaticName("e\u{0301}".to_owned())),
        ];
        for (spelling, argument) in unicode_cases {
            assert_eq!(
                decoded(spelling).1,
                argument.clone(),
                "Unicode identifier `{spelling}` must decode as a static name"
            );
        }

        let rejected: &[&str] = &[
            "reader(1bad)",
            "reader($dyn)",
            "reader(a-b)",
            "reader(Foo::bar)",
            "reader(Foo'bar)",
            "reader(🙂)",
            "reader(℘name)",
            // `char::is_alphabetic` / `is_alphanumeric` admit these two.
            "reader(\u{0345}x)",
            "reader(a\u{00B2})",
        ];
        for spelling in rejected {
            assert!(
                !matches!(
                    DecodedFieldTrait::decode(spelling).argument,
                    FieldTraitArgument::StaticName(_)
                ),
                "`{spelling}` must not decode as a static method name"
            );
        }
    }

    #[test]
    fn a_static_name_is_exposed_only_for_exact_names() {
        assert_eq!(
            DecodedFieldTrait::decode("reader(read_name)").argument,
            FieldTraitArgument::StaticName("read_name".to_owned())
        );
        for spelling in ["reader", "reader()", "reader(", "reader($dyn)", "reader(a-b)"] {
            assert!(
                !matches!(
                    DecodedFieldTrait::decode(spelling).argument,
                    FieldTraitArgument::StaticName(_)
                ),
                "`{spelling}` must not expose a static method name"
            );
        }
    }

    #[test]
    fn only_the_bare_spelling_reports_as_bare() {
        assert!(DecodedFieldTrait::decode("reader").is_bare());
        for spelling in ["reader(read_name)", "reader()", "reader("] {
            assert!(
                !DecodedFieldTrait::decode(spelling).is_bare(),
                "`{spelling}` must not report as the bare trait"
            );
        }
    }

    #[test]
    fn first_trait_of_a_family_owns_the_result() {
        let attributes = vec![
            "param".to_owned(),
            "reader(".to_owned(),
            "reader".to_owned(),
            "writer(write_name)".to_owned(),
        ];

        let decoded = decode_all(&attributes);
        let reader = first_trait_of_kind(&decoded, FieldTraitKind::Reader)
            .expect("a reader trait is present");
        assert_eq!(
            reader.argument,
            FieldTraitArgument::Unclosed,
            "a malformed first spelling must not be repaired by a later duplicate"
        );

        let writer = first_trait_of_kind(&decoded, FieldTraitKind::Writer)
            .expect("a writer trait is present");
        assert_eq!(writer.argument, FieldTraitArgument::StaticName("write_name".to_owned()));

        assert!(first_trait_of_kind(&decoded, FieldTraitKind::Mutator).is_none());
    }
}
