//! The names a file calls, as its syntax tree reads them.
//!
//! A reference a language server reports is a position and nothing else: it
//! does not say whether the name there is called, annotated, imported or
//! passed along. Where a question turns on that — which references to a
//! Python class construct it, and so run its `__init__` — the parse tree
//! answers it, never the text around the position, which cannot tell
//! `Circle(` in a call from the same characters in a string, a comment or a
//! decorator's argument list.
//!
//! Only languages with a written rule are read; every other one returns
//! `None`, so a caller can tell "no call here" from "not read".

use std::collections::HashSet;

use tree_sitter::Node;

use super::module_exports::parse_module;
use crate::models::symbol::Language;

/// The 1-indexed line and Unicode-scalar column of every name `content`
/// calls: `f` in `f(x)`, `Circle` in `shapes.Circle(2.0)`, in `Box[int](x)`, in
/// `new shapes.Circle()`, in `<shapes.Circle />` and, of a Rust macro, both its own
/// and those among its arguments. `None` where no rule for `language` is written, or
/// the file does not parse.
pub fn called_names(content: &str, language: Language) -> Option<HashSet<(u32, u32)>> {
    let is_read = matches!(
        language,
        Language::Python
            | Language::TypeScript
            | Language::JavaScript
            | Language::Cpp
            | Language::Rust
            | Language::Go
    );
    if !is_read {
        return None;
    }
    let tree = parse_module(content, language)?;
    let mut called = HashSet::new();
    let mut pending = vec![tree.root_node()];
    while let Some(node) = pending.pop() {
        let name = match node.kind() {
            "call" => (node.child_by_field_name("function")).and_then(python_callee),
            "call_expression" => node.child_by_field_name("function").and_then(last_callee),
            "token_tree" => before_arguments(content, node),
            "new_expression" => (node.child_by_field_name("constructor")).and_then(last_callee),
            "jsx_opening_element" | "jsx_self_closing_element" => (node
                .child_by_field_name("name"))
            .filter(|name| !is_markup(content, *name))
            .and_then(last_callee),
            _ => None,
        };
        called.extend(name.map(|name| scalar_start(content, name)));
        let mut cursor = node.walk();
        pending.extend(node.named_children(&mut cursor));
    }
    Some(called)
}

/// Whether an element of this `name` is the page's own, as `<div>`, and no component:
/// JSX tells the two apart by a small first letter.
fn is_markup(content: &str, name: Node) -> bool {
    name.kind() == "identifier"
        && content[name.byte_range()].starts_with(|first: char| first.is_ascii_lowercase())
}

/// The name right before `arguments` of a macro, or in parentheses, among the tokens
/// that are all a macro is given: `assert` and `f` in `assert!(f(1))`, and not `f` in
/// `fn f()`.
fn before_arguments<'a>(content: &str, arguments: Node<'a>) -> Option<Node<'a>> {
    let name = arguments.prev_sibling()?;
    let before = name.prev_sibling();
    if name.kind() == "!" {
        return before.and_then(last_callee);
    }
    let declares = before.is_some_and(|word| word.kind() == "fn");
    let is_call = content[arguments.byte_range()].starts_with('(') && name.kind() == "identifier";
    (is_call && !declares).then_some(name)
}

/// The name an expression of another language calls: itself, or the last one of an
/// access or a qualified name.
fn last_callee(function: Node) -> Option<Node> {
    let last = match function.kind() {
        "identifier" | "field_identifier" | "property_identifier" => return Some(function),
        "member_expression" => function.child_by_field_name("property"),
        "field_expression" | "selector_expression" => function.child_by_field_name("field"),
        "qualified_identifier" | "scoped_identifier" | "template_function" | "template_method" => {
            function.child_by_field_name("name")
        }
        "generic_function" => function.child_by_field_name("function"),
        "non_null_expression" | "parenthesized_expression" => function.named_child(0),
        _ => None,
    };
    last.and_then(last_callee)
}

/// The name a Python call's `function` calls: itself where it is a name, the
/// attribute a member access ends in, and what a subscript (a generic's
/// parameters) is applied to. A call of anything else — a call's result, a
/// lambda — calls no name.
pub(super) fn python_callee(function: Node) -> Option<Node> {
    match function.kind() {
        "identifier" => Some(function),
        "attribute" => function
            .child_by_field_name("attribute")
            .filter(|name| name.kind() == "identifier"),
        "subscript" => function
            .child_by_field_name("value")
            .and_then(python_callee),
        _ => None,
    }
}

/// Where a node starts, as a 1-indexed line and Unicode-scalar column.
pub(super) fn scalar_start(content: &str, node: Node) -> (u32, u32) {
    let point = node.start_position();
    let byte = node.start_byte();
    let line_start = byte.saturating_sub(point.column);
    let column = content
        .get(line_start..byte)
        .map(|prefix| prefix.chars().count() as u32)
        .unwrap_or(point.column as u32)
        + 1;
    (point.row as u32 + 1, column)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn called(content: &str) -> Vec<(u32, u32)> {
        called_in(content, Language::Python)
    }

    fn called_in(content: &str, language: Language) -> Vec<(u32, u32)> {
        let mut names: Vec<(u32, u32)> = called_names(content, language)
            .expect("the language has a rule")
            .into_iter()
            .collect();
        names.sort();
        names
    }

    /// A class called by its name, through a module or with generic
    /// parameters is called; the same name annotated, imported, passed or
    /// written in a string or a comment is not.
    #[test]
    fn a_python_name_is_called_only_where_a_call_expression_calls_it() {
        let content = "from shapes import Circle\n\
                       import shapes\n\
                       def make(x: Circle) -> Circle:\n\
                       \x20   register(Circle)\n\
                       \x20   s = \"Circle(1)\"  # Circle(2)\n\
                       \x20   return Circle(1)\n\
                       a = shapes.Circle(2)\n\
                       b = Box[int](3)\n\
                       c = make(Circle)(4)\n";
        assert_eq!(
            called(content),
            [(4, 5), (6, 12), (7, 12), (8, 5), (9, 5)],
            "register, Circle, shapes.Circle, Box and make"
        );
    }

    #[test]
    fn a_typescript_name_is_called_by_a_call_a_construction_and_an_element() {
        let content = "import { run } from \"./a\";\n\
                       run(run);\n\
                       const a = new shapes.Circle(2);\n\
                       a.grow!(1);\n\
                       const b = <Panel><a.Item value={run} /><div /></Panel>;\n\
                       type T = Circle;\n";
        assert_eq!(
            called_in(content, Language::TypeScript),
            [(2, 1), (3, 22), (4, 3), (5, 12), (5, 21)],
            "run, shapes.Circle, a.grow, Panel and a.Item"
        );
    }

    #[test]
    fn a_cpp_name_is_called_by_a_call_and_a_macro_s_use_alike() {
        let content =
            "void f(S& s, S* p) { run(1); ns::run<int>(2); s.go(); p->go<int>(); CHECK(s); }\n";
        assert_eq!(
            called_in(content, Language::Cpp),
            [(1, 22), (1, 34), (1, 49), (1, 58), (1, 69)],
            "run, ns::run, s.go, p->go and CHECK"
        );
    }

    #[test]
    fn a_rust_name_is_called_among_a_macro_s_arguments_too() {
        let content = "fn f() { run(1); a::run::<u8>(2); s.go(3); }\n\
                       fn g() { a::m!(s.ok(run(4)), \"run(5)\"); m! { fn run() {} n![!(x)] } }\n";
        assert_eq!(
            called_in(content, Language::Rust),
            [
                (1, 10),
                (1, 21),
                (1, 37),
                (2, 13),
                (2, 18),
                (2, 21),
                (2, 41),
                (2, 58),
            ],
            "run, a::run, s.go, a::m, s.ok, run, m and n"
        );
    }

    #[test]
    fn a_go_name_is_called_by_itself_and_as_a_field() {
        let content =
            "package a\n\nfunc f(c C) { run(run); c.Hook(1); (c.run)(); _ = C{Hook: run} }\n";
        assert_eq!(
            called_in(content, Language::Go),
            [(3, 15), (3, 27), (3, 39)],
            "run, c.Hook and c.run"
        );
    }

    /// The column is counted in Unicode scalars, as a server's position is
    /// decoded, not in the bytes before the name.
    #[test]
    fn a_called_names_column_counts_characters_not_bytes() {
        assert_eq!(called("é = 1; Circle(1)\n"), [(1, 8)]);
    }

    #[test]
    fn a_language_without_a_rule_is_not_read() {
        assert!(called_names("fun main() { f() }\n", Language::Kotlin).is_none());
    }
}
