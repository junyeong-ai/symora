//! Where source reads as a syntax error.

use tree_sitter::Node;

use super::module_exports::parse_module;
use crate::models::symbol::Language;

/// What a source first holds that its language does not read, and the byte it is at.
enum SyntaxError {
    Unread(usize),
    /// What Python refuses and its grammar lets pass ([`python_error`]).
    Passed(usize),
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
        SyntaxError::Passed(at) => at,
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
        if language == Language::Python
            && let Some(at) = python_error(content, node)
        {
            return Some(SyntaxError::Passed(at));
        }
        let mut cursor = node.walk();
        let children: Vec<Node> = node.children(&mut cursor).collect();
        pending.extend(children.into_iter().rev());
    }
    None
}

/// Where Python refuses `node`, which the grammar reads: as a body with no statement in
/// it, as one whose lines are not indented alike, or outside what it belongs in.
fn python_error(content: &str, node: Node) -> Option<usize> {
    let mut cursor = node.walk();
    let held: Vec<Node> = (node.named_children(&mut cursor))
        .filter(|child| child.kind() != "comment")
        .collect();
    let indented = |node: &Node| {
        let line = content[..node.start_byte()]
            .rfind('\n')
            .map_or(0, |newline| newline + 1);
        let indent = &content[line..node.start_byte()];
        indent.trim().is_empty().then_some(indent)
    };
    let strays = |expected: Option<&str>, lines: &[Node]| {
        let is_stray = |line: &&Node| {
            indented(line).is_some_and(|indent| expected.is_some_and(|expected| indent != expected))
        };
        lines.iter().find(is_stray).map(Node::start_byte)
    };
    match node.kind() {
        "block" if held.is_empty() => Some(node.start_byte()),
        "block" => strays(held.iter().find_map(indented), &held),
        "module" => strays(Some(""), &held),
        "if_statement"
        | "for_statement"
        | "while_statement"
        | "try_statement"
        | "decorated_definition" => {
            let is_line = |node: &Node| {
                node.kind().ends_with("_clause") || node.kind().ends_with("_definition")
            };
            let lines: Vec<Node> = held.into_iter().filter(is_line).collect();
            strays(indented(&node), &lines)
        }
        "return_statement" | "yield" | "await" | "break_statement" | "continue_statement" => {
            (!is_in_its_place(node)).then(|| node.start_byte())
        }
        _ => None,
    }
}

/// Whether Python reads a statement such as `return` where it stands. An `await` of no
/// function is that of a notebook.
fn is_in_its_place(node: Node) -> bool {
    let is_of_a_loop = matches!(node.kind(), "break_statement" | "continue_statement");
    let mut within = node;
    while let Some(around) = within.parent() {
        match around.kind() {
            "for_statement" | "while_statement" if is_of_a_loop => {
                if within.kind() != "else_clause" {
                    return true;
                }
            }
            "function_definition" if node.kind() == "await" => {
                return around.child(0).is_some_and(|first| first.kind() == "async");
            }
            "function_definition" | "lambda" => return !is_of_a_loop,
            "class_definition" => return false,
            _ => {}
        }
        within = around;
    }
    node.kind() == "await"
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
            python("def f():\n    a = 1\n      b = 2\n", Some((3, 7))),
            python("def f():\n        a = 1\n    b = 2\n", Some((3, 5))),
            python("a = 1\n  b = 2\n", Some((2, 3))),
            python("if x:\n\ta = 1\n        b = 2\n", Some((3, 9))),
            python("if x:\n    a = 1\n  else:\n    b = 1\n", Some((3, 3))),
            python("class A:\n    @d\n      def f(self): ...\n", Some((3, 7))),
            python("def f():\n    a = 1\nreturn a\n", Some((3, 1))),
            python("class A:\n    return 1\n", Some((2, 5))),
            python("for x in y:\n    pass\nelse:\n    break\n", Some((4, 5))),
            python(
                "for x in y:\n    def g():\n        continue\n",
                Some((3, 9)),
            ),
            python("def f():\n    await g()\n", Some((2, 5))),
            python(
                "def f(): a = 1; return a\n\n\nasync def g():\n      # odd\n    a = [\n  1,\n    ]\n  # odd\n    \
                 await a; yield a\n    while a:\n        for b in a: break\n        else: continue\n\n\n\
                 @d\nclass A:\n    f = lambda: (yield)\n\n    @d\n    def g(self):\n        try:\n            \
                 return 1\n        except E: pass\n        finally:\n            pass\n\n\nawait g()\n",
                None,
            ),
            rust("fn a() {\n    \"漢🦀\"; b();\n}\n", Some((2, 13))),
            rust("fn a( {}\n", None),
            (Language::Cpp, "int a();\n", "API int a() NOEXCEPT;\n", None),
        ] {
            assert_eq!(syntax_error_made(before, after, language), at, "{after}");
        }
    }
}
