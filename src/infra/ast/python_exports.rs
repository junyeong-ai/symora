//! The entries of a Python module's `__all__`. Each names a global of the
//! module in a string, which its server (ty 1.5.0) gives neither among the
//! global's references nor in its rename, so what renames or removes the
//! global alone leaves `from module import *` failing.
//!
//! A module that takes the name through a star import writes it nowhere but
//! in its `__all__`, so nothing there says which declaration the entry names,
//! and it is not read.

use tree_sitter::Node;

use super::LineStarts;
use super::supertypes::{WrittenName, parse};
use crate::models::symbol::Language;

/// The `__all__` entries of `content`, a Python file, naming a global bound
/// at one of `positions` (1-indexed line and Unicode-scalar column): by its
/// `def`, `class`, `type` or assignment, or by importing it from another module.
/// A position that binds no global, as a method's does, has none.
pub fn python_exports(
    content: &str,
    positions: impl IntoIterator<Item = (u32, u32)>,
) -> Vec<WrittenName> {
    if !content.contains("__all__") {
        return Vec::new();
    }
    let Some(tree) = parse(content, Language::Python) else {
        return Vec::new();
    };
    let lines = LineStarts::new(content);
    let globals: Vec<&str> = positions
        .into_iter()
        .filter_map(|(line, column)| lines.byte(line, column))
        .filter_map(|at| {
            tree.root_node()
                .named_descendant_for_byte_range(at, at + 1)
                .filter(|name| name.kind() == "identifier" && binds_global(*name))
        })
        .map(|name| &content[name.byte_range()])
        .collect();
    if globals.is_empty() {
        return Vec::new();
    }
    let mut entries = Vec::new();
    let mut pending = vec![tree.root_node()];
    while let Some(node) = pending.pop() {
        let listed = match node.kind() {
            "function_definition" | "class_definition" => continue,
            "assignment" | "augmented_assignment" => node
                .child_by_field_name("left")
                .filter(|left| &content[left.byte_range()] == "__all__")
                .and_then(|_| node.child_by_field_name("right")),
            "call" => node
                .child_by_field_name("function")
                .filter(|method| {
                    ["__all__.extend", "__all__.append"].contains(&&content[method.byte_range()])
                })
                .and_then(|_| node.child_by_field_name("arguments")),
            _ => None,
        };
        match listed {
            Some(listed) => entries.extend(
                strings_in(listed)
                    .into_iter()
                    .filter(|text| globals.contains(&&content[text.byte_range()]))
                    .map(|text| WrittenName::of(content, text)),
            ),
            None => {
                let mut cursor = node.walk();
                pending.extend(node.named_children(&mut cursor));
            }
        }
    }
    entries.sort_by_key(|entry| (entry.line, entry.column));
    entries
}

/// Whether an identifier is where a module binds one of its globals.
fn binds_global(mut name: Node) -> bool {
    let Some(mut parent) = name.parent() else {
        return false;
    };
    // `a, b = …` and `type A = …` hold the name one level down.
    while matches!(parent.kind(), "pattern_list" | "tuple_pattern" | "type")
        && let Some(holder) = parent.parent()
    {
        (name, parent) = (parent, holder);
    }
    let field = |node: Node, field: &str, child: Node| {
        let mut cursor = node.walk();
        node.children_by_field_name(field, &mut cursor)
            .any(|named| named == child)
    };
    let statement = match parent.kind() {
        "function_definition" | "class_definition" if field(parent, "name", name) => parent,
        "assignment" | "type_alias_statement" if field(parent, "left", name) => parent,
        "aliased_import" if field(parent, "alias", name) => parent,
        "dotted_name" => match parent.parent() {
            Some(import)
                if import.kind() == "import_from_statement" && field(import, "name", parent) =>
            {
                import
            }
            _ => return false,
        },
        _ => return false,
    };
    std::iter::successors(statement.parent(), |node| node.parent())
        .all(|holder| !matches!(holder.kind(), "function_definition" | "class_definition"))
}

/// The text of each string a list of names is written with, in whatever
/// lists and sums of lists hold it.
fn strings_in(node: Node) -> Vec<Node> {
    let mut cursor = node.walk();
    let children = node.named_children(&mut cursor);
    match node.kind() {
        "string" => children
            .filter(|child| child.kind() == "string_content")
            .collect(),
        "list" | "tuple" | "parenthesized_expression" | "binary_operator" | "argument_list" => {
            children.flat_map(strings_in).collect()
        }
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The entries naming what is bound at the one line spelled `at`, whose
    /// global is the last word `name` on it.
    fn entries(content: &str, at: &str, name: &str) -> Vec<(u32, u32)> {
        let (row, line) = content
            .lines()
            .enumerate()
            .find(|(_, line)| *line == at)
            .unwrap();
        let column = line[..line.rfind(name).unwrap()].chars().count();
        python_exports(content, [(row as u32 + 1, column as u32 + 1)])
            .into_iter()
            .map(|entry| {
                assert_eq!(entry.name, name);
                (entry.line, entry.column)
            })
            .collect()
    }

    #[test]
    fn every_way_a_module_lists_its_exports_is_read() {
        let content = "\
from core import one as run
__all__ = [\"é😀\", \"run\", \"runner\"]
__all__ += ('run',) + other.__all__
__all__.extend([\"run\"])
__all__.append(\"run\")
names = [\"run\"]
def local():
    __all__ = [\"run\"]
";
        assert_eq!(
            entries(content, "from core import one as run", "run"),
            [(2, 19), (3, 14), (4, 18), (5, 17)]
        );
    }

    #[test]
    fn an_entry_names_only_what_the_module_binds() {
        let listed = |statement: &str, name: &str| {
            let content = format!("__all__: list[str] = [\"run\"]\n{statement}\n");
            let at = statement.lines().last().unwrap();
            !entries(&content, at, name).is_empty()
        };
        for binding in [
            "def run(): ...",
            "@cached\ndef run(): ...",
            "class run: ...",
            "run = 1",
            "run: int = 1",
            "stop, run = 1, 2",
            "type run = int",
            "from core import run",
            "from core import (other, run)",
            "try:\n    from core import run",
        ] {
            assert!(listed(binding, "run"), "{binding}");
        }
        for other in [
            "class A:\n    def run(self): ...",
            "class A:\n    run = 1",
            "def f():\n    run = 1",
            "def f():\n    from core import run",
            "a.run = 1",
            "a: run = 1",
            "import run",
            "f(run)",
        ] {
            assert!(!listed(other, "run"), "{other}");
        }
        let renamed = "__all__ = [\"run\"]\nfrom core import run as start\n";
        assert!(python_exports(renamed, [(2, 18)]).is_empty());
    }
}
