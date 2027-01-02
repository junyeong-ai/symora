//! Where source reads as a syntax error.

use tree_sitter::Node;

use super::module_exports::parse_module;
use crate::models::symbol::Language;

/// What a source first holds that its language does not read, and the byte it is at.
enum SyntaxError {
    Unread(usize),
    /// A body of Python with no statement in it, which the grammar lets pass.
    EmptySuite(usize),
}

/// The first place (1-indexed line and Unicode-scalar column) where `after` holds a
/// syntax error, if `before`, which it was edited from, holds none. What was told of a
/// source that held one already could be of that, or of syntax its grammar is behind.
/// None is told of C and C++, whose macros a grammar reads for errors.
pub fn syntax_error_made(before: &str, after: &str, language: Language) -> Option<(u32, u32)> {
    if language == Language::Cpp {
        return None;
    }
    let made = syntax_error(after, language)?;
    if syntax_error(before, language).is_some() {
        return None;
    }
    let at = match made {
        SyntaxError::EmptySuite(at) => at,
        // A parser takes into an error what stands before it, up to the whole file.
        SyntaxError::Unread(at) => at.max(first_difference(before, after)),
    };
    let before = &after[..at];
    let line_start = before.rfind('\n').map_or(0, |newline| newline + 1);
    let line = before.matches('\n').count() as u32 + 1;
    let column = before[line_start..].chars().count() as u32 + 1;
    Some((line, column))
}

/// The byte of `after` where it first differs from `before`.
fn first_difference(before: &str, after: &str) -> usize {
    let mut same = before.chars();
    after
        .char_indices()
        .find(|(_, character)| same.next() != Some(*character))
        .map_or(after.len(), |(at, _)| at)
}

fn syntax_error(content: &str, language: Language) -> Option<SyntaxError> {
    let tree = parse_module(content, language)?;
    let mut pending = vec![tree.root_node()];
    while let Some(node) = pending.pop() {
        if node.is_error() || node.is_missing() {
            return Some(SyntaxError::Unread(node.start_byte()));
        }
        if is_empty_suite(node, language) {
            return Some(SyntaxError::EmptySuite(node.start_byte()));
        }
        let mut cursor = node.walk();
        let children: Vec<Node> = node.children(&mut cursor).collect();
        pending.extend(children.into_iter().rev());
    }
    None
}

fn is_empty_suite(node: Node, language: Language) -> bool {
    let mut cursor = node.walk();
    language == Language::Python
        && node.kind() == "block"
        && node
            .named_children(&mut cursor)
            .all(|child| child.kind() == "comment")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_error_an_edit_makes_is_placed() {
        let python = "class A:\n    def run(self):\n        return 1\n\n\ndef f(): ...\n";
        let python = |after, at| (Language::Python, python, after, at);
        let rust = |before, at| {
            (
                Language::Rust,
                before,
                "fn a() {\n    \"漢🦀\"; b(;\n}\n",
                at,
            )
        };
        for (language, before, after, at) in [
            python("class A:\n\n\ndef f(): ...\n", Some((1, 9))),
            python("class A:\n    # later\n\n\ndef f(): ...\n", Some((1, 9))),
            // The grammar reads none of this file, from its first character on.
            python(
                "class A:\n    def run(self):\n        return (\n\n\ndef f(): ...\n",
                Some((3, 16)),
            ),
            python("class A:\n    \"\"\"Text.\"\"\"\n", None),
            rust("fn a() {\n    \"漢🦀\"; b();\n}\n", Some((2, 13))),
            rust("fn a( {}\n", None),
            (Language::Cpp, "int a();\n", "API int a() NOEXCEPT;\n", None),
        ] {
            assert_eq!(syntax_error_made(before, after, language), at, "{after}");
        }
    }
}
