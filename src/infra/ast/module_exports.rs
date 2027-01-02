//! How a TypeScript or JavaScript module exports what it declares.
//!
//! `export default` and `export =` give the name of what they export to
//! nobody: a file that imports it need not spell that name anywhere.

use std::collections::VecDeque;
use std::sync::Mutex;

use tree_sitter::{Node, Parser, Tree};

use super::call_sites::scalar_start;
use super::{LineStarts, grammar};
use crate::infra::hash_content;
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

/// Whether the name at a position (1-indexed line and Unicode-scalar column) stands in a
/// list of what the module exports of its own scope, not of another module.
pub fn is_listed_export(content: &str, language: Language, at: (u32, u32)) -> bool {
    let listed = || {
        let at = LineStarts::new(content).byte(at.0, at.1)?;
        let tree = parse_module(content, language)?;
        let name = (tree.root_node()).named_descendant_for_byte_range(at, at + 1)?;
        let listed = (name.parent()).filter(|parent| parent.kind() == "export_specifier")?;
        let statement = listed.parent()?.parent()?;
        Some(statement.child_by_field_name("source").is_none())
    };
    listed().unwrap_or(false)
}

/// Where the name stands of a function or class that begins at a position
/// without one: what it is assigned to, as in `grow = () => 1`, or the `default`
/// of an `export default`, which begins with the statement or with its value.
pub fn name_given_to(
    content: &str,
    language: Language,
    (line, column): (u32, u32),
) -> Option<(u32, u32)> {
    let at = LineStarts::new(content).byte(line, column)?;
    let before = content[..at].trim_end();
    let may_be_given = before.ends_with(['=', ':']) || before.ends_with("default");
    if !may_be_given && !content[at..].starts_with("export") {
        return None;
    }
    let tree = parse_module(content, language)?;
    let first = tree.root_node().descendant_for_byte_range(at, at + 1)?;
    let begun = std::iter::successors(Some(first), Node::parent)
        .take_while(|node| node.start_byte() == at && node.kind() != "program");
    for node in begun {
        let parent = node.parent()?;
        let field = match parent.kind() {
            "variable_declarator" | "public_field_definition" => "name",
            "field_definition" => "property",
            "pair" => "key",
            "assignment_expression" => "left",
            _ => match default_keyword(node).or_else(|| default_keyword(parent)) {
                Some(keyword) => return Some(scalar_start(content, keyword)),
                None => continue,
            },
        };
        let given = parent.child_by_field_name(field)?;
        if given.start_byte() != at {
            let given = given.child_by_field_name("property").unwrap_or(given);
            return Some(scalar_start(content, given));
        }
    }
    None
}

/// The `default` of an `export default` of something that has no name.
fn default_keyword(export: Node) -> Option<Node> {
    let declared = export.child_by_field_name("declaration");
    let is_named = declared.is_some_and(|node| node.child_by_field_name("name").is_some());
    let mut cursor = export.walk();
    let keyword = export
        .children(&mut cursor)
        .find(|child| child.kind() == "default");
    keyword.filter(|_| export.kind() == "export_statement" && !is_named)
}

/// How many bytes of source to keep the trees of, each several times as large.
const KEPT_BYTES: usize = 1 << 20;

struct Kept {
    of: (Language, usize, u64),
    tree: Tree,
}

/// The tree of `content`. One question reads a file again for each thing it has
/// to know of it, and the next one often the same files, so the trees of those
/// read last are kept.
pub(super) fn parse_module(content: &str, language: Language) -> Option<Tree> {
    static KEPT: Mutex<VecDeque<Kept>> = Mutex::new(VecDeque::new());
    let kept = || KEPT.lock().expect("kept trees lock poisoned");

    let of = (language, content.len(), hash_content(content));
    let found = {
        let mut kept = kept();
        let at = kept.iter().position(|kept| kept.of == of);
        at.and_then(|at| kept.remove(at))
    };
    let tree = match found {
        Some(found) => found.tree,
        None => {
            let mut parser = Parser::new();
            parser.set_language(&grammar(language)?).ok()?;
            parser.parse(content, None)?
        }
    };
    let mut kept = kept();
    kept.push_front(Kept {
        of,
        tree: tree.clone(),
    });
    let mut bytes = 0;
    kept.retain(|kept| {
        bytes += kept.of.1;
        bytes <= KEPT_BYTES
    });
    Some(tree)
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
    fn a_function_without_a_name_has_the_one_it_is_given() {
        for (content, begins, name) in [
            ("class A { grow = (n) => n; }", "(n)", "grow"),
            ("class A { static grow = async n => n; }", "async", "grow"),
            ("const grow = function () {};", "function", "grow"),
            ("const a = { grow: () => 1 };", "() =>", "grow"),
            ("exports.grow = () => 1;", "() =>", "grow"),
            ("export default () => 1;", "() =>", "default"),
            ("export default () => 1;", "export", "default"),
            ("export default function () {}", "export", "default"),
            ("export default { a: 1 };", "export", "default"),
            ("export default function grow() {}", "export", ""),
            ("export const grow = 1;", "grow", ""),
            ("class A { grow() {} }", "grow", ""),
            ("use(() => 1);", "() =>", ""),
        ] {
            for language in [Language::TypeScript, Language::JavaScript] {
                let column = |text| content.find(text).unwrap() as u32 + 1;
                let expected = (!name.is_empty()).then(|| (1, column(name)));
                let found = name_given_to(content, language, (1, column(begins)));
                assert_eq!(found, expected, "{content}");
            }
        }
    }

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
