//! The attributes a Python class pattern names, as the syntax tree reads them.
//!
//! `case Item(price=p)` reads the attribute `price` of what it matches. ty
//! (1.5.0) names nothing at such a keyword, and only the class before it.

use std::collections::BTreeSet;

use tree_sitter::Node;

use super::supertypes::{WrittenName, parse};
use super::{LineStarts, is_identifier_char};
use crate::models::symbol::Language;

/// A keyword of a class pattern, and the name its class is written by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatternKeyword {
    pub class: WrittenName,
    pub keyword: WrittenName,
}

/// Every keyword `name` of a class pattern in `content`.
pub fn pattern_keywords(content: &str, name: &str) -> Vec<PatternKeyword> {
    let Some(tree) = parse(content, Language::Python) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    let mut pending = vec![tree.root_node()];
    while let Some(node) = pending.pop() {
        let mut cursor = node.walk();
        let children: Vec<Node> = node.named_children(&mut cursor).collect();
        if node.kind() == "class_pattern"
            && let Some(class) = children.first().and_then(last_child)
        {
            let keywords = (children.iter())
                .filter_map(|pattern| pattern.named_child(0))
                .filter(|pattern| pattern.kind() == "keyword_pattern")
                .filter_map(|pattern| pattern.named_child(0))
                .filter(|keyword| &content[keyword.byte_range()] == name);
            found.extend(keywords.map(|keyword| PatternKeyword {
                class: WrittenName::of(content, class),
                keyword: WrittenName::of(content, keyword),
            }));
        }
        pending.extend(children);
    }
    found.sort_by_key(|found| (found.keyword.line, found.keyword.column));
    found
}

/// Every name [`pattern_keywords`] may find in `content`, told without parsing
/// it: each written before a `=` between a `case` that opens a line and the colon
/// that closes its clause. The guard's are among them, and so are those after a
/// variable named `case`.
pub fn keywords_in_case_clauses(content: &str) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    for (at, word) in content.match_indices("case") {
        let line = content[..at].rsplit('\n').next().unwrap_or_default();
        let clause = &content[at + word.len()..];
        let is_word = !clause.starts_with(is_identifier_char);
        let begins_none = (clause.trim_start()).starts_with(['=', '.', ',', ')', ']', ':']);
        if line.trim_start().is_empty() && is_word && !begins_none {
            read_keywords(clause, &mut names);
        }
    }
    names
}

fn read_keywords(clause: &str, names: &mut BTreeSet<String>) {
    let mut rest = clause;
    let mut depth = 0_usize;
    while let Some(first) = rest.chars().next() {
        let length = match first {
            ':' if depth == 0 => return,
            '#' => rest.find('\n').unwrap_or(rest.len()),
            '"' | '\'' => string_length(rest, first),
            _ if is_identifier_char(first) => {
                let end = (rest.find(|c| !is_identifier_char(c))).unwrap_or(rest.len());
                let after = rest[end..].trim_start();
                if after.starts_with('=') && !after.starts_with("==") {
                    names.insert(rest[..end].to_string());
                }
                end
            }
            _ => {
                match first {
                    '(' | '[' | '{' => depth += 1,
                    ')' | ']' | '}' => depth = depth.saturating_sub(1),
                    _ => {}
                }
                first.len_utf8()
            }
        };
        rest = &rest[length..];
    }
}

/// The length of the string literal `text` starts with, which `quote` opens.
fn string_length(text: &str, quote: char) -> usize {
    let mut is_escaped = false;
    for (at, c) in text.char_indices().skip(1) {
        match c {
            _ if is_escaped => is_escaped = false,
            '\\' => is_escaped = true,
            _ if c == quote => return at + 1,
            _ => {}
        }
    }
    text.len()
}

/// The class whose attribute is declared at a position: in its body, or through
/// `self` in one of its methods. A method is none unless it is decorated, as a
/// property is.
pub fn class_of_attribute(content: &str, line: u32, column: u32) -> Option<WrittenName> {
    let tree = parse(content, Language::Python)?;
    let at = LineStarts::new(content).byte(line, column)?;
    let name = tree
        .root_node()
        .named_descendant_for_byte_range(at, at + 1)?;
    std::iter::successors(name.parent(), Node::parent)
        .find(|node| node.kind() == "class_definition")
        .filter(|class| attributes(content, *class).contains(&name))
        .and_then(|class| class.child_by_field_name("name"))
        .map(|class| WrittenName::of(content, class))
}

/// Whether the class named at a position declares the attribute `name` itself.
pub fn declares_attribute(content: &str, (line, column): (u32, u32), name: &str) -> bool {
    let Some(tree) = parse(content, Language::Python) else {
        return false;
    };
    (LineStarts::new(content).byte(line, column))
        .and_then(|at| tree.root_node().named_descendant_for_byte_range(at, at + 1))
        .and_then(|class| class.parent())
        .filter(|class| class.kind() == "class_definition")
        .is_some_and(|class| {
            let mut declared = attributes(content, class).into_iter();
            declared.any(|attribute| &content[attribute.byte_range()] == name)
        })
}

/// The names of the attributes `class` declares, under a condition of its body
/// too, as a stub declares those of one Python version.
fn attributes<'t>(content: &str, class: Node<'t>) -> Vec<Node<'t>> {
    let mut names = Vec::new();
    let mut pending: Vec<Node> = class.child_by_field_name("body").into_iter().collect();
    while let Some(node) = pending.pop() {
        match node.kind() {
            "class_definition" => {}
            "decorated_definition" => {
                let method = node.child_by_field_name("definition");
                let method = method.filter(|method| method.kind() == "function_definition");
                names.extend(method.and_then(|method| method.child_by_field_name("name")));
                names.extend(
                    method
                        .into_iter()
                        .flat_map(|method| through_self(content, method)),
                );
            }
            "function_definition" => names.extend(through_self(content, node)),
            "assignment" => {
                let assigned = node.child_by_field_name("left");
                names.extend(assigned.filter(|name| name.kind() == "identifier"));
            }
            _ => {
                let mut cursor = node.walk();
                pending.extend(node.named_children(&mut cursor));
            }
        }
    }
    names
}

/// The attributes `method` assigns to its first parameter.
fn through_self<'t>(content: &str, method: Node<'t>) -> Vec<Node<'t>> {
    let mut names = Vec::new();
    let first = (method.child_by_field_name("parameters"))
        .and_then(|parameters| parameters.named_child(0))
        .filter(|first| first.kind() == "identifier");
    let (Some(first), Some(body)) = (first, method.child_by_field_name("body")) else {
        return names;
    };
    let mut pending = vec![body];
    while let Some(node) = pending.pop() {
        if let Some(assigned) = node
            .child_by_field_name("left")
            .filter(|_| node.kind() == "assignment")
            && assigned.kind() == "attribute"
            && let Some(object) = assigned.child_by_field_name("object")
            && content[object.byte_range()] == content[first.byte_range()]
        {
            names.extend(assigned.child_by_field_name("attribute"));
        }
        let mut cursor = node.walk();
        pending.extend(
            node.named_children(&mut cursor)
                .filter(|child| child.kind() != "class_definition"),
        );
    }
    names
}

fn last_child<'t>(name: &Node<'t>) -> Option<Node<'t>> {
    let count = name.named_child_count() as u32;
    name.named_child(count.checked_sub(1)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOURCE: &str = "\
class Item:
    price: int
    if x: tag = 1
    def __init__(this, rate):
        this.rate = rate
        other.size = 1
    @property
    def cost(self): ...
    def save(self): ...

match x:
    case m.Item(1, price=p, tag=Item(price=1)) if f(price=1):
        x = Item(price=2)
    case {\"k\": Item(price=q) | Item(rate=q)}:
        pass
";

    #[test]
    fn only_the_keywords_of_a_class_pattern_are_read() {
        let of = |name: &str| -> Vec<(u32, u32, u32)> {
            pattern_keywords(SOURCE, name)
                .into_iter()
                .map(|found| (found.keyword.line, found.class.column, found.keyword.column))
                .collect()
        };
        assert_eq!(of("price"), [(12, 12, 20), (12, 33, 38), (14, 16, 21)]);
        assert_eq!(of("rate"), [(14, 32, 37)]);
    }

    #[test]
    fn a_keyword_is_told_without_parsing_wherever_a_clause_may_hold_one() {
        let source = "\
match x:
    case Item(tag=\"a: (\", price=1): pass
    case (
        Item(  # don't: (
            rate = {'k\\': [': v}, cost=C(size=1),
        )
    ) if f(guard=1) and a == b:
        inner(call=1)
    case\\
        Item(after=1): pass
case = Item(assigned=1)
cases(other=1); case(same_line=1)
";
        let names = keywords_in_case_clauses(source);
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        assert_eq!(
            names,
            ["after", "cost", "guard", "price", "rate", "size", "tag"]
        );
    }

    #[test]
    fn a_class_declares_what_its_body_and_its_methods_assign() {
        let holds = |name: &str| declares_attribute(SOURCE, (1, 7), name);
        for (name, line, column, is_attribute) in [
            ("price", 2, 5, true),
            ("tag", 3, 11, true),
            ("rate", 5, 14, true),
            ("size", 6, 15, false),
            ("cost", 8, 9, true),
            ("save", 9, 9, false),
        ] {
            assert_eq!(holds(name), is_attribute, "{name}");
            let class = class_of_attribute(SOURCE, line, column).map(|class| class.name);
            assert_eq!(class.as_deref(), is_attribute.then_some("Item"), "{name}");
        }
    }
}
