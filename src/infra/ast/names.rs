//! Whether a language can hold a name where another stands.

use std::ops::Range;

use super::LineStarts;
use super::module_exports::parse_module;
use crate::models::symbol::Language;

/// Whether `new_name` reads as a name in place of the one at a 1-indexed line
/// and Unicode-scalar column. Asked only of the languages whose server writes
/// whatever it is given, and of a name that is an identifier there: `true` of
/// any other. The TypeScript and JavaScript grammars take a reserved word for
/// the name of a declaration, so there it has to read as one by itself too,
/// which still passes the words reserved in strict mode alone, `let` and `yield`
/// among them.
pub fn can_hold_name(content: &str, language: Language, at: (u32, u32), new_name: &str) -> bool {
    let reads_reserved_words = match language {
        Language::Python => false,
        Language::TypeScript | Language::JavaScript => true,
        _ => return true,
    };
    let Some(at) = LineStarts::new(content).byte(at.0, at.1) else {
        return true;
    };
    let Some((kind, old)) =
        node_at(content, language, at).filter(|(kind, _)| kind.ends_with("identifier"))
    else {
        return true;
    };
    let is_property = |kind: &str| kind.ends_with("property_identifier");
    let renamed = [&content[..old.start], new_name, &content[old.end..]].concat();
    let is_name = !new_name.is_empty()
        && node_at(&renamed, language, old.start).is_some_and(|(now, range)| {
            range == (old.start..old.start + new_name.len())
                && (now == kind || is_property(&now) && is_property(&kind))
        });
    is_name
        && (!reads_reserved_words
            || is_property(&kind)
            || node_at(new_name, language, 0)
                .is_some_and(|(kind, range)| kind == "identifier" && range == (0..new_name.len())))
}

/// The kind and the span of the innermost node at a byte of `content`.
fn node_at(content: &str, language: Language, at: usize) -> Option<(String, Range<usize>)> {
    let tree = parse_module(content, language)?;
    let node = tree.root_node().descendant_for_byte_range(at, at + 1);
    node.map(|node| (node.kind().to_string(), node.byte_range()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_the_language_cannot_hold_is_told_from_one_it_can() {
        let python = "def total(x):\n    return x\n\nclass Item:\n    price: int\n";
        let typescript = "export function total(x: number) { return x; }\n\
            class Item { price = 1; #secret = 2; }\ntype Money = number;\n";
        for (content, language, at, held, refused) in [
            (
                python,
                Language::Python,
                (1, 5),
                &["sum_up", "match", "합계", "print"][..],
                &["class", "None", "a b", " a", "a.b", "1x", "x()", "", "a-b"][..],
            ),
            (python, Language::Python, (5, 5), &["cost"], &["def", "a b"]),
            (
                typescript,
                Language::TypeScript,
                (1, 17),
                &["sumUp", "$", "of", "합계"],
                &[
                    "class", "delete", "await", "a b", " a", "a.b", "1x", "#a", "",
                ],
            ),
            (
                typescript,
                Language::TypeScript,
                (2, 14),
                &["delete", "class", "cost"],
                &["a b", "1x", "a.b"],
            ),
            (
                typescript,
                Language::TypeScript,
                (2, 25),
                &["#a", "a"],
                &["a b"],
            ),
            (
                typescript,
                Language::TypeScript,
                (3, 6),
                &["Cash"],
                &["enum", "a b"],
            ),
            // gopls, rust-analyzer and clangd refuse such a name themselves.
            (
                "package a\n\nfunc f() {}\n",
                Language::Go,
                (3, 6),
                &["func"],
                &[],
            ),
        ] {
            for (names, expected) in [(held, true), (refused, false)] {
                for name in names {
                    let holds = can_hold_name(content, language, at, name);
                    assert_eq!(holds, expected, "{name:?} at {at:?} in {language:?}");
                }
            }
        }
    }
}
