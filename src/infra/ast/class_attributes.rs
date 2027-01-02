//! The attributes a Python class declares, as the syntax tree reads them.

use tree_sitter::Node;

use super::LineStarts;
use super::supertypes::{WrittenName, parse};
use crate::models::symbol::Language;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum DeclaredAs {
    Method,
    /// By a name of the class's body.
    Field,
    /// Through `self` in one of its methods, and nowhere in its body.
    Assigned,
}

/// An attribute, and the class that declares it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassAttribute {
    pub class: WrittenName,
    pub name: WrittenName,
    pub declared_as: DeclaredAs,
}

/// The attribute declared at a position.
pub fn attribute_at(content: &str, (line, column): (u32, u32)) -> Option<ClassAttribute> {
    let tree = parse(content, Language::Python)?;
    let at = LineStarts::new(content).byte(line, column)?;
    let name = (tree.root_node()).named_descendant_for_byte_range(at, at + 1)?;
    let class = std::iter::successors(name.parent(), Node::parent)
        .find(|node| node.kind() == "class_definition")?;
    let mut declared = attributes(content, class).into_iter();
    let (_, declared_as) = declared.find(|(attribute, _)| *attribute == name)?;
    attribute(content, class, name, declared_as)
}

/// The attribute `name` that the class named at a position declares itself.
pub fn attribute_of(
    content: &str,
    (line, column): (u32, u32),
    name: &str,
) -> Option<ClassAttribute> {
    let tree = parse(content, Language::Python)?;
    let at = LineStarts::new(content).byte(line, column)?;
    let class = (tree.root_node())
        .named_descendant_for_byte_range(at, at + 1)?
        .parent()
        .filter(|class| class.kind() == "class_definition")?;
    let declared = attributes(content, class).into_iter();
    let named = declared.filter(|(attribute, _)| &content[attribute.byte_range()] == name);
    let in_body = |declared_as: DeclaredAs| declared_as != DeclaredAs::Assigned;
    let (name, declared_as) =
        named.min_by_key(|(attribute, how)| (!in_body(*how), attribute.start_byte()))?;
    attribute(content, class, name, declared_as)
}

fn attribute(
    content: &str,
    class: Node,
    name: Node,
    declared_as: DeclaredAs,
) -> Option<ClassAttribute> {
    Some(ClassAttribute {
        class: WrittenName::of(content, class.child_by_field_name("name")?),
        name: WrittenName::of(content, name),
        declared_as,
    })
}

/// The names of the attributes `class` declares, as they are written, under a
/// condition of its body too, as a stub declares those of one Python version.
fn attributes<'t>(content: &str, class: Node<'t>) -> Vec<(Node<'t>, DeclaredAs)> {
    let mut names = Vec::new();
    let mut pending: Vec<Node> = class.child_by_field_name("body").into_iter().collect();
    while let Some(node) = pending.pop() {
        match node.kind() {
            "class_definition" => {}
            "function_definition" => {
                let method = node.child_by_field_name("name");
                names.extend(method.map(|name| (name, DeclaredAs::Method)));
                let assigned = through_self(content, node).into_iter();
                names.extend(assigned.map(|name| (name, DeclaredAs::Assigned)));
            }
            "assignment" => {
                let assigned = node.child_by_field_name("left");
                let field = assigned.filter(|name| name.kind() == "identifier");
                names.extend(field.map(|name| (name, DeclaredAs::Field)));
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
    let mut pending = vec![(body, false)];
    while let Some((node, is_target)) = pending.pop() {
        if is_target
            && node.kind() == "attribute"
            && let Some(object) = node.child_by_field_name("object")
            && content[object.byte_range()] == content[first.byte_range()]
        {
            names.extend(node.child_by_field_name("attribute"));
        }
        let assigned = match node.kind() {
            "class_definition" => continue,
            "assignment" | "augmented_assignment" | "for_statement" => {
                node.child_by_field_name("left")
            }
            "as_pattern" => node.child_by_field_name("alias"),
            _ => None,
        };
        let holds_targets = is_target
            && matches!(
                node.kind(),
                "pattern_list" | "tuple_pattern" | "list_pattern" | "as_pattern_target"
            );
        let mut cursor = node.walk();
        let children = node.named_children(&mut cursor);
        pending.extend(children.map(|child| (child, holds_targets || Some(child) == assigned)));
    }
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOURCE: &str = "\
class Item:
    def __init__(this, rate):
        this.rate = rate
        other.size = 1
        this.price = 2
        this.seen += 1
        this.one, [this.two, x] = 1, [2, 3]
        for this.each in this.read: ...
        with open(this.path) as this.file: ...
    price: int
    if x: tag = 1
    @property
    def cost(self): ...
";

    #[test]
    fn a_class_declares_what_its_body_and_its_methods_assign() {
        use DeclaredAs::*;
        for (name, line, column, expected) in [
            ("price", 10, 5, Some(Field)),
            ("tag", 11, 11, Some(Field)),
            ("cost", 13, 9, Some(Method)),
            ("rate", 3, 14, Some(Assigned)),
            ("seen", 6, 14, Some(Assigned)),
            ("one", 7, 14, Some(Assigned)),
            ("two", 7, 25, Some(Assigned)),
            ("each", 8, 18, Some(Assigned)),
            ("file", 9, 38, Some(Assigned)),
            ("size", 4, 15, None),
            ("read", 8, 31, None),
            ("path", 9, 24, None),
        ] {
            let found = attribute_of(SOURCE, (1, 7), name);
            assert_eq!(found.as_ref().map(|found| found.declared_as), expected);
            let at = attribute_at(SOURCE, (line, column));
            assert_eq!(at, found, "{name}");
            assert!(at.is_none_or(|at| at.class.name == "Item" && at.name.name == name));
        }
    }
}
