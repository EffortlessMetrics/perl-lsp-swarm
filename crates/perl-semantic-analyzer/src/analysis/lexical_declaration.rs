//! Finds the `my`, `our`, `state` or `field` declaration that a variable refers to.
//!
//! The lookup walks from the variable outward through every kind of syntax
//! node, so it does not depend on which nodes sit between a use and its
//! declaration. It follows Perl's rules: the latest earlier declaration in the
//! nearest enclosing scope wins, a name is not visible inside its own
//! initializer, and `$x[0]` refers to `@x` while `$x{a}` refers to `%x`.

use crate::ast::{Node, NodeKind};

/// Byte ranges that connect a variable to its declaration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LexicalDeclaration {
    /// The variable at the cursor.
    pub(crate) usage: (usize, usize),
    /// The whole declaration, such as `my ($self, $id) = @_`.
    pub(crate) declaration: (usize, usize),
    /// The declared variable inside it.
    pub(crate) variable: (usize, usize),
}

/// The variable that a piece of source refers to, for example `@x` for `$x[0]`.
#[derive(Debug, Clone, Copy)]
struct Referent<'a> {
    sigil: char,
    name: &'a str,
}

/// Find the declaration of the variable at `offset`.
///
/// Returns `None` when the cursor is not on a variable, or when no enclosing
/// scope declares it before that point.
pub(crate) fn find_lexical_declaration(
    ast: &Node,
    source: &str,
    offset: usize,
) -> Option<LexicalDeclaration> {
    let mut path = vec![ast];
    descend(ast, offset, &mut path);
    let leaf = path.last().copied()?;
    let NodeKind::Variable { sigil, name } = &leaf.kind else { return None };
    let usage = span(leaf);
    // A cursor on the declared name itself.
    for parent in path.iter().rev().skip(1) {
        let mut own = false;
        for item in declared_items(parent) {
            each_declared(item, &mut |variable| own |= std::ptr::eq(variable, leaf));
        }
        if own {
            return Some(LexicalDeclaration { usage, declaration: span(parent), variable: usage });
        }
    }
    let referent = referent(source, usage, sigil, name)?;

    path.windows(2).rev().find_map(|pair| {
        let [scope, inner] = pair else { return None };
        let mut latest = None;
        declarations_before(scope, inner, referent, &mut latest);
        latest.map(|(declaration, variable)| LexicalDeclaration { usage, declaration, variable })
    })
}

fn span(node: &Node) -> (usize, usize) {
    (node.location.start, node.location.end)
}

/// Extend `path` with the nodes around `offset`, down to the innermost one.
/// A node that ends exactly at `offset` counts only when no other contains it.
fn descend<'a>(node: &'a Node, offset: usize, path: &mut Vec<&'a Node>) {
    let children = node.children();
    let next = children
        .iter()
        .find(|child| child.contains_offset(offset))
        .or_else(|| children.iter().find(|child| child.location.end == offset));
    if let Some(child) = next {
        path.push(child);
        descend(child, offset, path);
    }
}

/// Work out which variable is meant from the characters around it.
fn referent<'a>(
    source: &str,
    (start, end): (usize, usize),
    sigil: &str,
    name: &'a str,
) -> Option<Referent<'a>> {
    if name.contains("::") {
        return None;
    }
    // The parser reads `$#x`, the last index of `@x`, as a scalar named `#x`.
    if let Some(array) = name.strip_prefix('#') {
        return Some(Referent { sigil: '@', name: array });
    }
    let sigil = sigil.chars().next().filter(|sigil| matches!(sigil, '$' | '@' | '%'))?;
    // In `$$x[0]` or `@$x{a}`, the subscript belongs to what `$x` points to.
    let dereferenced =
        source.get(..start).is_some_and(|before| before.ends_with(['$', '@', '%', '&']));
    // Perl allows blanks before a subscript: `$x [0]` is an element of `@x`.
    let after = source.get(end..)?.trim_start_matches([' ', '\t']);
    let sigil = match after.chars().next() {
        Some('[') if !dereferenced => '@',
        Some('{') if !dereferenced => '%',
        _ => sigil,
    };
    Some(Referent { sigil, name })
}

/// Call `visit` with each variable that a declared item names.
fn each_declared<'a>(item: &'a Node, visit: &mut impl FnMut(&'a Node)) {
    match &item.kind {
        NodeKind::VariableWithAttributes { variable, .. } => each_declared(variable, visit),
        NodeKind::NestedVariableList { items } => {
            items.iter().for_each(|item| each_declared(item, visit));
        }
        _ => visit(item),
    }
}

/// The items that `node` itself declares, or none.
fn declared_items(node: &Node) -> &[Node] {
    match &node.kind {
        // `local` gives an existing variable a temporary value; it declares nothing.
        NodeKind::VariableDeclaration { declarator, variable, .. } if declarator != "local" => {
            std::slice::from_ref(variable.as_ref())
        }
        NodeKind::VariableListDeclaration { declarator, variables, .. }
            if declarator != "local" =>
        {
            variables
        }
        NodeKind::MandatoryParameter { variable }
        | NodeKind::OptionalParameter { variable, .. }
        | NodeKind::SlurpyParameter { variable }
        | NodeKind::NamedParameter { variable, .. } => std::slice::from_ref(variable.as_ref()),
        _ => &[],
    }
}

type Found = Option<((usize, usize), (usize, usize))>;

/// Look at what `scope` declares before its child `inner`.
fn declarations_before(scope: &Node, inner: &Node, wanted: Referent<'_>, latest: &mut Found) {
    match &scope.kind {
        // `foreach my $x (@$x)`: the list does not see the loop variable.
        NodeKind::Foreach { list, .. } if std::ptr::eq(list.as_ref(), inner) => return,
        NodeKind::Try { catch_blocks, .. } => {
            for (parameter, block) in catch_blocks {
                if let Some((name, location)) = parameter
                    && std::ptr::eq(block.as_ref(), inner)
                    && wanted.sigil == '$'
                    && name.trim_start_matches('$') == wanted.name
                {
                    let range = (location.start, location.end);
                    *latest = Some((range, range));
                }
            }
        }
        _ => {}
    }
    scope.for_each_child(|child| {
        if child.location.start < inner.location.start && !std::ptr::eq(child, inner) {
            collect_declarations(child, wanted, latest);
        }
    });
}

/// Record the last declaration of `wanted` that `node` leaves visible after it.
fn collect_declarations(node: &Node, wanted: Referent<'_>, latest: &mut Found) {
    if matches!(
        node.kind,
        // Names declared inside these end with them.
        NodeKind::Block { .. }
            | NodeKind::Subroutine { .. }
            | NodeKind::Method { .. }
            | NodeKind::Class { .. }
            | NodeKind::PhaseBlock { .. }
            | NodeKind::Package { .. }
            | NodeKind::If { .. }
            | NodeKind::While { .. }
            | NodeKind::For { .. }
            | NodeKind::Foreach { .. }
            | NodeKind::Given { .. }
            | NodeKind::When { .. }
            | NodeKind::Default { .. }
            | NodeKind::Try { .. }
    ) {
        return;
    }
    for item in declared_items(node) {
        each_declared(item, &mut |variable| {
            if let NodeKind::Variable { sigil, name } = &variable.kind
                && name == wanted.name
                && sigil.chars().eq([wanted.sigil])
                && latest.is_none_or(|(_, earlier)| earlier.0 <= variable.location.start)
            {
                *latest = Some((span(node), span(variable)));
            }
        });
    }
    node.for_each_child(|child| collect_declarations(child, wanted, latest));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Parser;

    /// `source` marks the cursor with `<>` and the expected variable with `«»`.
    /// Without `«»`, no declaration may be found.
    fn check(marked: &str) -> Result<(), Box<dyn std::error::Error>> {
        let mut source = String::new();
        let (mut cursor, mut start, mut end) = (None, None, None);
        let mut rest = marked;
        while let Some(character) = rest.chars().next() {
            let (mark, slot) = if rest.starts_with("<>") {
                ("<>", &mut cursor)
            } else if rest.starts_with("«") {
                ("«", &mut start)
            } else if rest.starts_with("»") {
                ("»", &mut end)
            } else {
                source.push(character);
                rest = &rest[character.len_utf8()..];
                continue;
            };
            *slot = Some(source.len());
            rest = &rest[mark.len()..];
        }
        let ast = Parser::new(&source).parse()?;
        let found = find_lexical_declaration(&ast, &source, cursor.ok_or("no cursor")?);
        assert_eq!(found.map(|found| found.variable), start.zip(end), "{marked}");
        Ok(())
    }

    #[test]
    fn finds_the_declaration_through_every_kind_of_code() -> Result<(), Box<dyn std::error::Error>>
    {
        for source in [
            "sub f { my («$s», $t) = @_; return 1 if $<>s eq $t; }",
            "sub f { my («$s», $t) = @_; $<>s->go(1) unless $t; }",
            "my «@a»; if (1) { 1 } elsif ($<>a[0]) { 2 }",
            "my «$x» = 1; my $y = { k => [ $<>x ] };",
            "my «$x» = 1; my $y = $x ? $<>x : 2;",
            "my «$x» = 1; my $y; $y = $<>x + 1;",
            "my «$x» = 1; eval { print $<>x; 1 } or do { 2 };",
            "my «$x» = 'a'; $<>x =~ s/a/b/;",
            "my «$x» = 1; my @l = map { $_ + $<>x } 1, 2;",
            "open(my «$fh», '<', 'f') or die; my $l = <$fh>; close($<>fh);",
            "while (my «$l» = next_one()) { print $<>l; }",
            "if ((my «$n» = f()) > 1) { print $<>n; }",
            "foreach my «$i» (1, 2) { print $<>i; }",
            "sub f («$self», $n) { return $<>self + $n }",
            "my («$a», $b) = (1, 2); my $c = sub { sub { $<>a } };",
        ] {
            check(source)?;
        }
        Ok(())
    }

    #[test]
    fn follows_perl_scoping() -> Result<(), Box<dyn std::error::Error>> {
        for source in [
            // The latest earlier declaration in the nearest scope.
            "my $x = 1; my «$x» = 2; print $<>x;",
            "my «$x» = 1; { my $x = 2; } print $<>x;",
            "my «$x» = 1; print $<>x; my $x = 2;",
            "my $y = do { my «$y» = 4; $<>y };",
            // Not visible in its own initializer or loop list.
            "my «$x» = 1; { my $x = $<>x + 1; }",
            "my «$x» = [1]; foreach my $x (@$<>x) { 1 }",
            // Ended with the block, loop or condition.
            "sub f { my $x = 1; } print $<>x;",
            "for my $i (1) { 1 } print $<>i;",
            "local $x = 1; print $<>x;",
            // The cursor on the declaration itself.
            "my $x = 1; { my «$<>x» = 2; }",
            "my ($a, «$<>b») = @_;",
            "our «$<>v» = 1;",
        ] {
            check(source)?;
        }
        Ok(())
    }

    #[test]
    fn tells_scalars_arrays_and_hashes_apart() -> Result<(), Box<dyn std::error::Error>> {
        for source in [
            "my $x; my «@x»; my %x; print $<>x[0];",
            "my $x; my @x; my «%x»; print $<>x{a};",
            "my $x; my «@x»; my %x; print $<>x [0];",
            "my $x; my @x; my «%x»; print $<>x {a};",
            "my $x; my @x; my «%x»; my @l = @<>x {'a', 'b'};",
            "my «$x»; my @x; my %x; print $<>x->[0];",
            "my «$x»; my @x; my %x; print $$<>x[0];",
            "my «$x»; my @x; my %x; print @$<>x;",
            "my $x; my @x; my «%x»; print @<>x{'a', 'b'};",
            "my $x; my «@x»; my %x; print $#<>x;",
        ] {
            check(source)?;
        }
        Ok(())
    }
}
