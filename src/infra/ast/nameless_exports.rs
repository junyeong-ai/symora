//! TypeScript and JavaScript exports an import names as it likes.
//!
//! `export default` and `export =` give the name of what they export to
//! nobody: a file that imports it need not spell that name anywhere.

use tree_sitter::{Node, Parser};

use super::{LineStarts, grammar};
use crate::models::symbol::Language;

/// Whether `content` exports what a name at one of `positions` (1-indexed line
/// and Unicode-scalar column) stands for by `export default` or `export =`:
/// in declaring it, or by naming it alone.
pub fn exports_nameless(
    content: &str,
    language: Language,
    positions: impl IntoIterator<Item = (u32, u32)>,
) -> bool {
    if !content.contains("export") {
        return false;
    }
    let mut parser = Parser::new();
    let Some(tree) = grammar(language)
        .and_then(|grammar| parser.set_language(&grammar).ok())
        .and_then(|()| parser.parse(content, None))
    else {
        return false;
    };
    let lines = LineStarts::new(content);
    positions
        .into_iter()
        .filter_map(|(line, column)| lines.byte(line, column))
        .filter_map(|at| tree.root_node().named_descendant_for_byte_range(at, at + 1))
        .any(is_exported_nameless)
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
    fn a_name_an_import_need_not_spell_is_told_from_one_it_must() {
        for (content, nameless) in [
            ("export default function load() {}", true),
            ("export default abstract class load {}", true),
            ("const load = 1;\nexport default load;", true),
            ("function load() {}\nexport = load;", true),
            ("export function load() {}", false),
            ("export default run(load);", false),
            ("export default { load };", false),
            ("export { load };", false),
        ] {
            let positions = content.match_indices("load").map(|(at, _)| {
                let line = content[..at].matches('\n').count() as u32 + 1;
                let column = at - content[..at].rfind('\n').map_or(0, |newline| newline + 1);
                (line, column as u32 + 1)
            });
            assert_eq!(
                exports_nameless(content, Language::TypeScript, positions),
                nameless,
                "{content}"
            );
        }
    }
}
