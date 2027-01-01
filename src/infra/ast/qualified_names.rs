//! The places where Python code reaches a name through something else: after a
//! dot, or as the keyword of an argument.

use tree_sitter::Node;

use super::LineStarts;
use super::call_sites::{python_callee, scalar_start};
use super::supertypes::{WrittenName, parse};
use crate::models::symbol::Language;

/// What holds a Python declaration, and so what it is reached through. What
/// holds a function holds its parameters, which a call may name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Holder {
    Module,
    Class(WrittenName),
    /// Of a local variable, which nothing reaches from elsewhere.
    Function,
}

/// What holds the name declared at a position. An attribute assigned through
/// `self` is its class's.
pub fn holder_of(content: &str, line: u32, column: u32) -> Option<Holder> {
    let tree = parse(content, Language::Python)?;
    let at = LineStarts::new(content).byte(line, column)?;
    let root = tree.root_node();
    let name = root.named_descendant_for_byte_range(at, at + 1)?;
    let is_attribute = (name.parent()).is_some_and(|parent| parent.kind() == "attribute");
    for node in std::iter::successors(name.parent(), Node::parent) {
        let holds = |part| {
            (node.child_by_field_name(part))
                .is_some_and(|part: Node| part.byte_range().contains(&name.start_byte()))
        };
        match node.kind() {
            _ if holds("name") => {}
            "class_definition" => {
                let class = node.child_by_field_name("name")?;
                return Some(Holder::Class(WrittenName::of(content, class)));
            }
            "function_definition" if !is_attribute && !holds("parameters") => {
                return Some(Holder::Function);
            }
            _ => {}
        }
    }
    Some(Holder::Module)
}

/// What an attribute is read of, by a place where a server says what it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Object {
    /// A name or an item, at whose type's declaration its attributes are.
    Value((u32, u32)),
    /// What calling the one named here gives, which is of that class if it is one.
    Made((u32, u32)),
    /// What another expression gives.
    Unnamed,
}

/// What the name at a position is an attribute of; `None` where it is of nothing.
pub fn object_of(content: &str, (line, column): (u32, u32)) -> Option<Object> {
    let tree = parse(content, Language::Python)?;
    let at = LineStarts::new(content).byte(line, column)?;
    let name = (tree.root_node()).named_descendant_for_byte_range(at, at + 1)?;
    let attribute = name.parent().filter(|parent| {
        parent.kind() == "attribute" && parent.child_by_field_name("attribute") == Some(name)
    })?;
    let object = attribute.child_by_field_name("object")?;
    let value = match object.kind() {
        "identifier" => Some(object),
        "attribute" => object.child_by_field_name("attribute"),
        // ty (1.5.0) has the type of an item at the bracket that closes it.
        "subscript" => object.child(object.child_count().checked_sub(1)?),
        _ => None,
    };
    let made = (object.kind() == "call")
        .then(|| object.child_by_field_name("function"))
        .flatten()
        .and_then(python_callee);
    let at = |node| scalar_start(content, node);
    Some(match (value, made) {
        (Some(value), _) => Object::Value(at(value)),
        (None, Some(made)) => Object::Made(at(made)),
        (None, None) => Object::Unnamed,
    })
}

/// Where `content` names `name` in `x.name` and in `f(name=…)`, each as a
/// 1-indexed line and Unicode-scalar column.
pub fn qualified_names(content: &str, name: &str) -> Vec<(u32, u32)> {
    if !may_qualify(content, name) {
        return Vec::new();
    }
    let Some(tree) = parse(content, Language::Python) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    let mut pending = vec![tree.root_node()];
    while let Some(node) = pending.pop() {
        let named = match node.kind() {
            "attribute" => node.child_by_field_name("attribute"),
            "keyword_argument" => node.child_by_field_name("name"),
            _ => None,
        };
        let named = named.filter(|named| &content[named.byte_range()] == name);
        found.extend(named.map(|named| scalar_start(content, named)));
        let mut cursor = node.walk();
        pending.extend(node.named_children(&mut cursor));
    }
    found.sort();
    found
}

/// Whether [`qualified_names`] may find `name` in `content`, told without parsing
/// it: where a dot comes before it or a `=` after. Lines may end between the two,
/// and a comment that ends one hides what it is, so next to one it may be either.
fn may_qualify(content: &str, name: &str) -> bool {
    let is_space = |c: char| c.is_whitespace() || c == '\\';
    content.match_indices(name).any(|(at, _)| {
        let line = content[..at].rfind('\n').map_or(0, |newline| newline + 1);
        let before = content[..at].trim_end_matches(is_space);
        let after = content[at + name.len()..].trim_start_matches(is_space);
        let is_after_comment = before.len() < line
            && (before.rsplit('\n').next()).is_some_and(|above| above.contains('#'));
        before.ends_with('.') || after.starts_with(['=', '#']) || is_after_comment
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOURCE: &str = "\
LIMIT = 1
class Item:
    price = 1
    def save(self, rate):
        local = rate
        self.saved = local
def total(first):
    for each in first:
        print(each.price, \"가😀\", each.price, price=f(price))
";

    #[test]
    fn a_declaration_is_held_by_its_class_or_module_or_by_a_function() {
        let held = |line, column| match holder_of(SOURCE, line, column) {
            Some(Holder::Class(class)) => class.name,
            Some(Holder::Module) => "module".into(),
            Some(Holder::Function) => "function".into(),
            None => "none".into(),
        };
        let declared = [
            (1, 1, "module"),
            (2, 7, "module"),
            (3, 5, "Item"),
            (4, 9, "Item"),
            (4, 20, "Item"),
            (5, 9, "function"),
            (6, 14, "Item"),
            (7, 5, "module"),
            (7, 11, "module"),
            (8, 9, "function"),
        ];
        for (line, column, holder) in declared {
            assert_eq!(held(line, column), holder, "{line}:{column}");
        }
    }

    #[test]
    fn an_object_is_told_by_where_a_server_says_what_it_is() {
        let source = "a.x\na.b.x\na[0].x\nm.C[int](1).x\n(a or b).x\nf(x=1)\nx\n";
        let object = |line, column| object_of(source, (line, column));
        assert_eq!(object(1, 3), Some(Object::Value((1, 1))));
        assert_eq!(object(2, 5), Some(Object::Value((2, 3))));
        assert_eq!(object(3, 6), Some(Object::Value((3, 4))));
        assert_eq!(object(4, 13), Some(Object::Made((4, 3))));
        assert_eq!(object(5, 10), Some(Object::Unnamed));
        assert_eq!(object(6, 3), None);
        assert_eq!(object(7, 1), None);
    }

    #[test]
    fn a_file_is_parsed_wherever_a_name_may_be_qualified() {
        for (source, places) in [
            ("print(x.price)\n", vec![(1, 9)]),
            ("f(x.\\\n  price)\n", vec![(2, 3)]),
            ("f(x.  # why\n  price)\n", vec![(2, 3)]),
            ("f(price  # why\n  =1)\n", vec![(1, 3)]),
            ("f(price\n  =1)\n", vec![(1, 3)]),
        ] {
            assert_eq!(qualified_names(source, "price"), places, "{source}");
        }
        assert!(!may_qualify(
            "price()\nf(price, 1)\n# x\nf(price)\n",
            "price"
        ));
    }

    #[test]
    fn a_name_is_qualified_after_a_dot_and_as_a_keyword() {
        assert_eq!(
            qualified_names(SOURCE, "price"),
            [(9, 20), (9, 38), (9, 45)]
        );
    }
}
