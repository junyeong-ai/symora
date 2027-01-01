//! Where a file spells a name and its language server may find no use of it.

use tree_sitter::Node;

use super::call_sites::scalar_start;
use super::supertypes::parse;
use crate::models::symbol::Language;

/// Each place as a 1-indexed line and Unicode-scalar column.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct UnreadNames {
    /// In the body of a macro, which stands for no code until it is expanded:
    /// a server finds the use where the macro is called, if at all.
    pub in_macros: Vec<(u32, u32)>,
    /// In code a build may leave out, where a server reads the rest: between
    /// `#if` and `#endif`, or under a `#[cfg(…)]`, `#[cfg(test)]` apart, which
    /// rust-analyzer reads.
    pub in_conditions: Vec<(u32, u32)>,
}

/// The places of `content` that spell `name` so; none in a language that has
/// neither macros nor conditions, or whose server was not checked.
pub fn unread_names(content: &str, language: Language, name: &str) -> UnreadNames {
    let mut found = UnreadNames::default();
    let marks: &[&str] = match language {
        Language::Rust => &["macro_rules!", "#[cfg("],
        Language::Cpp => &["#"],
        _ => return found,
    };
    if !marks.iter().any(|mark| content.contains(mark)) {
        return found;
    }
    let Some(tree) = parse(content, language) else {
        return found;
    };
    let mut pending = vec![(tree.root_node(), Region::Read)];
    while let Some((node, region)) = pending.pop() {
        match node.kind() {
            "preproc_arg" => found.in_macros.extend(in_body(content, node, name)),
            kind if kind.ends_with("identifier") && &content[node.byte_range()] == name => {
                match region {
                    Region::Read => {}
                    Region::Macro => found.in_macros.push(scalar_start(content, node)),
                    Region::Condition => found.in_conditions.push(scalar_start(content, node)),
                }
            }
            _ => {}
        }
        let region = match node.kind() {
            "preproc_if" | "preproc_ifdef" if !is_include_guard(content, node) => Region::Condition,
            _ => region,
        };
        let is_macro_rule = node.kind() == "macro_rule";
        let mut is_conditional = false;
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            let region = match region {
                _ if node.child_by_field_name("right") == Some(child) && is_macro_rule => {
                    Region::Macro
                }
                Region::Read if is_conditional => Region::Condition,
                region => region,
            };
            pending.push((child, region));
            match child.kind() {
                "attribute_item" => {
                    let text = &content[child.byte_range()];
                    is_conditional |= text.starts_with("#[cfg(") && text != "#[cfg(test)]";
                }
                _ if child.is_extra() => {}
                _ => is_conditional = false,
            }
        }
    }
    found.in_macros.sort();
    found.in_conditions.sort();
    found
}

#[derive(Clone, Copy)]
enum Region {
    Read,
    Macro,
    Condition,
}

/// `#ifndef A_H` right before `#define A_H`, which leaves nothing out.
fn is_include_guard(content: &str, condition: Node) -> bool {
    let named = |node: Node| {
        node.child_by_field_name("name")
            .map(|name| &content[name.byte_range()])
    };
    let mut cursor = condition.walk();
    let defined = condition
        .named_children(&mut cursor)
        .find(|child| child.kind() == "preproc_def");
    content[condition.byte_range()].starts_with("#ifndef")
        && defined.is_some_and(|defined| named(defined) == named(condition))
}

/// Where `body`, the text a C macro stands for, spells `name`. The grammar leaves
/// it unread, and it is no whole program, whose names are found all the same.
fn in_body(content: &str, body: Node, name: &str) -> Vec<(u32, u32)> {
    let text = &content[body.byte_range()];
    let (row, column) = scalar_start(content, body);
    let Some(tree) = parse(text, Language::Cpp) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    let mut pending = vec![tree.root_node()];
    while let Some(node) = pending.pop() {
        if node.kind().ends_with("identifier") && &text[node.byte_range()] == name {
            let at = scalar_start(text, node);
            let before = if at.0 == 1 { column - 1 } else { 0 };
            found.push((row + at.0 - 1, before + at.1));
        }
        let mut cursor = node.walk();
        pending.extend(node.named_children(&mut cursor));
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_is_unread_in_a_macro_body_and_in_code_a_build_may_leave_out() {
        let rust = "\
fn read() { total(1); }
#[cfg(test)]
fn test() { total(2); }
#[cfg(windows)]
// Notes.
fn windows() { total(3); }
fn mixed() {
    #[cfg(unix)]
    total(4);
    total(5);
}
macro_rules! total { ($total:expr) => { $crate::total($total) + \"total\" } }
fn called() { twice!(total(6)); }
";
        assert_eq!(
            unread_names(rust, Language::Rust, "total"),
            UnreadNames {
                in_macros: vec![(12, 49)],
                in_conditions: vec![(6, 16), (9, 5)],
            }
        );
        let c = "\
#ifndef A_H
#define A_H
#define total(x) (shop::total(x) + subtotal + \\
    total) // total
int read = total(1);
#if defined(X)
int one = total(2);
#else
int other = total(3);
#endif
#endif
";
        assert_eq!(
            unread_names(c, Language::Cpp, "total"),
            UnreadNames {
                in_macros: vec![(3, 25), (4, 5)],
                in_conditions: vec![(7, 11), (9, 13)],
            }
        );
    }
}
