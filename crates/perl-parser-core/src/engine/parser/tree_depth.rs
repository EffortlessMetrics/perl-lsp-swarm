//! Depth bound for the tree a parse returns.

use crate::ast::Node;
use crate::error::ParseError;

/// Deepest tree [`super::Parser::parse`] returns, counting the root as 1.
///
/// Many consumers walk the tree recursively. In a release build the hungriest
/// of them (opening and hovering a file) overflowed a 2 MiB thread at about
/// 1,400 levels. This stays below that, and above the 1,000-term expressions
/// the parser is required to accept. The language server gives its analysis
/// threads four times that stack for margin.
pub(crate) const MAX_TREE_DEPTH: usize = 1024;

/// Refuse a tree deeper than [`MAX_TREE_DEPTH`].
///
/// The recursion guards bound the parser's own stack, but operator chains such
/// as `$a . $b . $c ...` are built by loops and reach none of them. Checking
/// the finished tree covers every shape, so no consumer needs its own guard.
/// The walk is iterative because it runs on trees of any depth.
///
/// The whole tree is refused rather than cut short: rename and find-references
/// would treat a tree with missing parts as complete and skip occurrences.
pub(super) fn check(root: &Node) -> Result<(), ParseError> {
    let mut depth = 0;
    let mut location = root.location.end;
    let mut stack = vec![(root, 1_usize)];
    while let Some((node, level)) = stack.pop() {
        depth = depth.max(level);
        if level > MAX_TREE_DEPTH {
            location = location.min(node.location.start);
        }
        node.for_each_child(|child| stack.push((child, level + 1)));
    }
    if depth <= MAX_TREE_DEPTH {
        return Ok(());
    }
    Err(ParseError::TreeDepthExceeded { depth, max_depth: MAX_TREE_DEPTH, location })
}
