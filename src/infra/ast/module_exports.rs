//! How a TypeScript or JavaScript module exports what it declares.
//!
//! `export default` and `export =` give the name of what they export to
//! nobody: a file that imports it need not spell that name anywhere.

use tree_sitter::{Node, Parser, Tree};

use super::{LineStarts, grammar};
use crate::models::symbol::Language;

/// Whether other modules can import what a name stands for, and how.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ModuleExport {
    /// By an `export` of its declaration, of what holds it, or of its name.
    pub is_exported: bool,
    /// By `export default` or `export =`.
    pub is_nameless: bool,
}

/// How `content` exports what a name at `positions` (1-indexed line and
/// Unicode-scalar column) stands for: in declaring it, or by naming it alone.
/// A JavaScript module is taken to export it, as an assignment to `exports`
/// does unseen.
pub fn module_export(
    content: &str,
    language: Language,
    positions: impl IntoIterator<Item = (u32, u32)>,
) -> ModuleExport {
    let mut found = ModuleExport {
        is_exported: language == Language::JavaScript,
        is_nameless: false,
    };
    if !content.contains("export") {
        return found;
    }
    let Some(tree) = parse_module(content, language) else {
        return found;
    };
    let lines = LineStarts::new(content);
    let names = positions
        .into_iter()
        .filter_map(|(line, column)| lines.byte(line, column))
        .filter_map(|at| tree.root_node().named_descendant_for_byte_range(at, at + 1));
    for name in names {
        found.is_exported |= is_exported(name);
        found.is_nameless |= is_exported_nameless(name);
    }
    found
}

pub(super) fn parse_module(content: &str, language: Language) -> Option<Tree> {
    let mut parser = Parser::new();
    parser.set_language(&grammar(language)?).ok()?;
    parser.parse(content, None)
}

fn is_exported(name: Node) -> bool {
    let Some(parent) = name.parent() else {
        return false;
    };
    match parent.kind() {
        "export_specifier" | "export_statement" => true,
        _ if parent.child_by_field_name("name") != Some(name) => false,
        _ => std::iter::successors(Some(parent), Node::parent)
            .any(|above| above.kind() == "export_statement"),
    }
}

fn is_exported_nameless(name: Node) -> bool {
    let declared = name
        .parent()
        .filter(|parent| parent.child_by_field_name("name") == Some(name));
    let Some(export) = declared
        .unwrap_or(name)
        .parent()
        .filter(|parent| parent.kind() == "export_statement")
    else {
        return false;
    };
    let mut cursor = export.walk();
    export
        .children(&mut cursor)
        .any(|child| matches!(child.kind(), "default" | "="))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_export_is_told_from_what_stays_inside_and_from_one_without_a_name() {
        for (content, is_exported, is_nameless) in [
            ("export default function load() {}", true, true),
            ("export default abstract class load {}", true, true),
            ("const load = 1;\nexport default load;", true, true),
            ("function load() {}\nexport = load;", true, true),
            ("export function load() {}", true, false),
            ("export const load = 1;", true, false),
            ("export class Store { load() {} }", true, false),
            ("function load() {}\nexport { load as start };", true, false),
            (
                "function load() {}\nexport default run(load);",
                false,
                false,
            ),
            ("function load() {}\nexport const a = load();", false, false),
        ] {
            let positions = content.match_indices("load").map(|(at, _)| {
                let line = content[..at].matches('\n').count() as u32 + 1;
                let column = at - content[..at].rfind('\n').map_or(0, |newline| newline + 1);
                (line, column as u32 + 1)
            });
            assert_eq!(
                module_export(content, Language::TypeScript, positions),
                ModuleExport {
                    is_exported,
                    is_nameless
                },
                "{content}"
            );
        }
    }
}
