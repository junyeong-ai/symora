//! The name an import gives a symbol, as the syntax tree reads it.

use tree_sitter::Node;

use super::supertypes::{WrittenName, parse};
use super::{LineStarts, is_identifier_char};
use crate::models::symbol::Language;

/// The name each import gives the symbol it names at one of `positions`
/// (1-indexed line and Unicode-scalar column), where it gives one: `t` for
/// `total` in `from core import total as t` and in `use core::total as t`.
pub fn import_aliases(
    content: &str,
    language: Language,
    positions: impl IntoIterator<Item = (u32, u32)>,
) -> Vec<WrittenName> {
    let lines = LineStarts::new(content);
    let candidates: Vec<usize> = (positions.into_iter())
        .filter_map(|(line, column)| lines.byte(line, column))
        .filter(|at| may_be_renamed(&content[*at..]))
        .collect();
    if candidates.is_empty() {
        return Vec::new();
    }
    let Some(tree) = parse(content, language) else {
        return Vec::new();
    };
    candidates
        .into_iter()
        .filter_map(|at| tree.root_node().named_descendant_for_byte_range(at, at + 1))
        .filter_map(alias_of)
        .map(|alias| WrittenName::of(content, alias))
        // `use core::Saver as _` gives no name to write.
        .filter(|alias| alias.name != "_")
        .collect()
}

/// Whether what stands at a position is a name that an import gives: `t` in `from core
/// import total as t`.
pub fn is_alias_at(content: &str, language: Language, (line, column): (u32, u32)) -> bool {
    let tree = parse(content, language);
    let at = LineStarts::new(content).byte(line, column);
    let name = (tree.as_ref().zip(at))
        .and_then(|(tree, at)| tree.root_node().named_descendant_for_byte_range(at, at + 1));
    name.is_some_and(|name| {
        name.parent()
            .is_some_and(|import| import.child_by_field_name("alias") == Some(name))
    })
}

/// Whether the word `as` comes after the name `text` starts with, past comments
/// and line ends. Most names are imported without, which spares parsing a file.
fn may_be_renamed(text: &str) -> bool {
    let mut rest = text.trim_start_matches(is_identifier_char).trim_start();
    while ["#", "//", "/*", "\\"]
        .iter()
        .any(|mark| rest.starts_with(mark))
    {
        let after = match rest.strip_prefix("/*") {
            Some(comment) => comment.split_once("*/"),
            None => rest.split_once('\n'),
        };
        rest = after.map_or("", |(_, after)| after.trim_start());
    }
    let after = rest.strip_prefix("as");
    after.is_some_and(|after| !after.starts_with(is_identifier_char))
}

fn alias_of(mut name: Node) -> Option<Node> {
    let mut parent = name.parent()?;
    // `a.b` and `a::b` end in the name of what they lead to.
    while matches!(parent.kind(), "dotted_name" | "scoped_identifier")
        && parent.end_byte() == name.end_byte()
    {
        (name, parent) = (parent, parent.parent()?);
    }
    let alias = parent.child_by_field_name("alias")?;
    let is_import = matches!(parent.kind(), "aliased_import" | "use_as_clause");
    (is_import && alias != name).then_some(alias)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The alias each import gives `total`, wherever `content` writes it.
    fn aliases(content: &str, language: Language) -> Vec<(String, u32, u32)> {
        let positions = content.lines().enumerate().flat_map(|(row, line)| {
            line.match_indices("total")
                .map(move |(at, _)| (row as u32 + 1, line[..at].chars().count() as u32 + 1))
        });
        import_aliases(content, language, positions.collect::<Vec<_>>())
            .into_iter()
            .map(|alias| (alias.name, alias.line, alias.column))
            .collect()
    }

    #[test]
    fn only_an_import_that_renames_gives_an_alias() {
        let python = "\
from core import total as t
from core import (one, total as  # why
    spread, total)
import pkg.total as module
from core import other as total
é = 1; from core import total as total
with total as held: ...
total as_
";
        assert_eq!(
            aliases(python, Language::Python),
            [
                ("t".to_string(), 1, 27),
                ("spread".to_string(), 3, 5),
                ("module".to_string(), 4, 21),
                ("total".to_string(), 6, 34),
            ]
        );
        let is_alias = |at| is_alias_at(python, Language::Python, at);
        assert!(is_alias((1, 27)) && is_alias((6, 34)));
        assert!(!is_alias((1, 18)) && !is_alias((3, 13)) && !is_alias((6, 25)));
        let rust = "\
use core::total as t;
pub use crate::{one::total as
    spread, total, self as total};
use core::total as _;
fn f() { total as u8; }
";
        assert_eq!(
            aliases(rust, Language::Rust),
            [("t".to_string(), 1, 20), ("spread".to_string(), 3, 5)]
        );
    }
}
