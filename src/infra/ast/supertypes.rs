//! The supertypes a type's declaration names, and the Protocols a Python file
//! declares, as the syntax tree reads them.
//!
//! Only languages whose server was checked are read: Python, Rust, C++,
//! TypeScript and JavaScript.

use tree_sitter::{Node, Tree};

use super::LineStarts;
use super::call_sites::{python_callee, scalar_start};
use super::module_exports::parse_module;
use crate::models::symbol::Language;

/// A name as it is written, with its 1-indexed line and Unicode-scalar column.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WrittenName {
    pub name: String,
    pub line: u32,
    pub column: u32,
}

impl WrittenName {
    pub(super) fn of(content: &str, node: Node) -> Self {
        let (line, column) = scalar_start(content, node);
        Self {
            name: content[node.byte_range()].to_string(),
            line,
            column,
        }
    }
}

/// The supertypes a type's declaration writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamedSupertypes {
    pub names: Vec<WrittenName>,
    /// One is written as something other than a name, as a call is
    /// (`namedtuple(…)`), so it is in no `names`.
    pub unnamed: bool,
}

/// A Python class that names `Protocol` among its bases, which is what makes
/// it one (PEP 544), and what its body declares. An alias of `Protocol` is
/// not followed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PythonProtocol {
    pub class: WrittenName,
    pub methods: Vec<WrittenName>,
    /// Its annotated attributes, which a class has to hold too to satisfy it.
    pub attributes: Vec<String>,
}

/// The names of the Python classes that are `@final` and generic.
pub fn final_generic_classes(content: &str) -> Vec<WrittenName> {
    if !content.contains("final") {
        return Vec::new();
    }
    let Some(tree) = parse(content, Language::Python) else {
        return Vec::new();
    };
    let is_final = |decorator: &Node| {
        decorator.kind() == "decorator"
            && (decorator.named_child(0).and_then(last_name))
                .is_some_and(|name| &content[name.byte_range()] == "final")
    };
    let mut found = Vec::new();
    let mut pending = vec![tree.root_node()];
    while let Some(node) = pending.pop() {
        let mut cursor = node.walk();
        let children: Vec<Node> = node.named_children(&mut cursor).collect();
        if let Some(class) = node.child_by_field_name("definition")
            && class.kind() == "class_definition"
            && children.iter().any(is_final)
        {
            let bases = written_supertypes(class);
            let is_generic = class.child_by_field_name("type_parameters").is_some()
                || bases.iter().any(|base| base.kind() == "subscript");
            let name = class.child_by_field_name("name").filter(|_| is_generic);
            found.extend(name.map(|name| WrittenName::of(content, name)));
        }
        pending.extend(children);
    }
    found
}

/// The supertypes of the type whose body declares the member named at a
/// position; `None` where no type does, as none declares a function's local
/// function, and in a language not read here.
pub fn supertypes_of_member(
    content: &str,
    language: Language,
    line: u32,
    column: u32,
) -> Option<NamedSupertypes> {
    named_at(content, language, line, column, |name| {
        let mut node = name;
        while let Some(parent) = node.parent() {
            if is_type(parent) {
                return Some(parent);
            }
            if is_function_body(parent) {
                return None;
            }
            node = parent;
        }
        None
    })
}

/// The supertypes of the type whose own name stands at a position.
pub fn supertypes_of_type(
    content: &str,
    language: Language,
    line: u32,
    column: u32,
) -> Option<NamedSupertypes> {
    named_at(content, language, line, column, |name| {
        name.parent()
            .filter(|parent| is_type(*parent) && parent.child_by_field_name("name") == Some(name))
    })
}

/// The C++ class or struct that names the type at a position among its bases.
pub fn subtype_at(content: &str, line: u32, column: u32) -> Option<WrittenName> {
    let tree = parse(content, Language::Cpp)?;
    let at = LineStarts::new(content).byte(line, column)?;
    let named = tree
        .root_node()
        .named_descendant_for_byte_range(at, at + 1)?;
    let subtype = std::iter::successors(Some(named), Node::parent).find(|node| is_type(*node))?;
    let mut bases = written_supertypes(subtype)
        .into_iter()
        .filter_map(last_name);
    let name = subtype.child_by_field_name("name").and_then(last_name)?;
    (bases.any(|base| base == named)).then(|| WrittenName::of(content, name))
}

/// The tag `name` and the same name given to what it tags by a typedef, as the two
/// of `typedef struct node node;` are, wherever a C or C++ file writes them.
pub fn tags_with_typedef(content: &str, name: &str) -> Vec<[(u32, u32); 2]> {
    if !content.contains("typedef") {
        return Vec::new();
    }
    let Some(tree) = parse(content, Language::Cpp) else {
        return Vec::new();
    };
    let is_name = |node: &Node| &content[node.byte_range()] == name;
    let mut found = Vec::new();
    let mut pending = vec![tree.root_node()];
    while let Some(node) = pending.pop() {
        let mut cursor = node.walk();
        if node.kind() == "type_definition"
            && let Some(tagged) = node.child_by_field_name("type")
            && let Some(tag) = tagged.child_by_field_name("name").filter(is_name)
            && let Some(alias) =
                (node.children_by_field_name("declarator", &mut cursor)).find(is_name)
        {
            found.push([tag, alias].map(|name| scalar_start(content, name)));
        }
        pending.extend(node.named_children(&mut cursor));
    }
    found
}

/// Whether the name at a position of a C++ file is one a using-declaration brings
/// in, as `Item` in `using shop::Item;`.
pub fn is_brought_in_at(content: &str, line: u32, column: u32) -> bool {
    let written = content.lines().nth(line as usize - 1).unwrap_or_default();
    if !written.contains("using") {
        return false;
    }
    let Some(tree) = parse(content, Language::Cpp) else {
        return false;
    };
    let named = LineStarts::new(content)
        .byte(line, column)
        .and_then(|at| tree.root_node().named_descendant_for_byte_range(at, at + 1));
    std::iter::successors(named, Node::parent)
        .take_while(|node| node.kind() != "compound_statement")
        .find(|node| node.kind() == "using_declaration")
        .is_some_and(|using| !content[using.byte_range()].starts_with("using namespace"))
}

fn named_at<'t>(
    content: &str,
    language: Language,
    line: u32,
    column: u32,
    holder: impl for<'a> Fn(Node<'a>) -> Option<Node<'a>>,
) -> Option<NamedSupertypes> {
    let tree = parse(content, language)?;
    let at = LineStarts::new(content).byte(line, column)?;
    let node = tree
        .root_node()
        .named_descendant_for_byte_range(at, at + 1)
        .and_then(holder)?;
    let written = written_supertypes(node);
    let names: Vec<Node> = written.iter().copied().filter_map(last_name).collect();
    Some(NamedSupertypes {
        unnamed: names.len() < written.len(),
        names: names
            .into_iter()
            .map(|name| WrittenName::of(content, name))
            // Typing forms rather than classes: neither holds a member.
            .filter(|base| {
                language != Language::Python || !matches!(&*base.name, "Protocol" | "Generic")
            })
            .collect(),
    })
}

/// A use of a member through `super()`, and the class it is written in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SuperUse {
    pub class: WrittenName,
    pub member: WrittenName,
}

/// Every use of the member `name` through `super()` in `content`, a Python file.
pub fn super_uses(content: &str, name: &str) -> Vec<SuperUse> {
    if !content.contains("super") {
        return Vec::new();
    }
    let Some(tree) = parse(content, Language::Python) else {
        return Vec::new();
    };
    let text = |node: Node| &content[node.byte_range()];
    let mut uses = Vec::new();
    let mut pending = vec![(tree.root_node(), None)];
    while let Some((node, class)) = pending.pop() {
        let class = match node.kind() {
            "class_definition" => node.child_by_field_name("name"),
            _ => class,
        };
        let through = (node.kind() == "attribute")
            .then(|| node.child_by_field_name("object"))
            .flatten()
            .filter(|object| object.kind() == "call")
            .and_then(|call| call.child_by_field_name("function"));
        if through.is_some_and(|function| text(function) == "super")
            && let (Some(class), Some(member)) = (class, node.child_by_field_name("attribute"))
            && text(member) == name
        {
            uses.push(SuperUse {
                class: WrittenName::of(content, class),
                member: WrittenName::of(content, member),
            });
        }
        let mut cursor = node.walk();
        pending.extend(node.named_children(&mut cursor).map(|child| (child, class)));
    }
    uses.sort_by_key(|found| (found.member.line, found.member.column));
    uses
}

/// Every Protocol `content`, a Python file, declares.
pub fn python_protocols(content: &str) -> Vec<PythonProtocol> {
    let Some(tree) = parse(content, Language::Python) else {
        return Vec::new();
    };
    let mut protocols = Vec::new();
    let mut pending = vec![tree.root_node()];
    while let Some(node) = pending.pop() {
        if node.kind() == "class_definition"
            && let (Some(name), Some(body)) = (
                node.child_by_field_name("name"),
                node.child_by_field_name("body"),
            )
            && written_supertypes(node)
                .into_iter()
                .filter_map(last_name)
                .any(|base| &content[base.byte_range()] == "Protocol")
        {
            let mut protocol = PythonProtocol {
                class: WrittenName::of(content, name),
                methods: Vec::new(),
                attributes: Vec::new(),
            };
            let mut cursor = body.walk();
            for statement in body.named_children(&mut cursor) {
                let declared = match statement.kind() {
                    "decorated_definition" => statement.child_by_field_name("definition"),
                    "expression_statement" => statement.named_child(0),
                    _ => Some(statement),
                };
                let Some(declared) = declared else { continue };
                match declared.kind() {
                    "function_definition" => protocol.methods.extend(
                        declared
                            .child_by_field_name("name")
                            .map(|name| WrittenName::of(content, name)),
                    ),
                    "assignment" if declared.child_by_field_name("type").is_some() => {
                        protocol.attributes.extend(
                            declared
                                .child_by_field_name("left")
                                .map(|name| content[name.byte_range()].to_string()),
                        )
                    }
                    _ => {}
                }
            }
            protocols.push(protocol);
        }
        let mut cursor = node.walk();
        pending.extend(node.named_children(&mut cursor));
    }
    protocols.sort_by_key(|protocol| (protocol.class.line, protocol.class.column));
    protocols
}

pub(super) fn parse(content: &str, language: Language) -> Option<Tree> {
    match language {
        Language::Python
        | Language::Rust
        | Language::Cpp
        | Language::TypeScript
        | Language::JavaScript => parse_module(content, language),
        _ => None,
    }
}

/// A declaration that names supertypes and holds members. A Rust trait names
/// supertraits, whose members it cannot declare again, so it is none.
fn is_type(node: Node) -> bool {
    matches!(
        node.kind(),
        "class_definition"
            | "impl_item"
            | "class_specifier"
            | "struct_specifier"
            | "class_declaration"
            | "abstract_class_declaration"
            | "class"
            | "interface_declaration"
    )
}

fn is_function_body(node: Node) -> bool {
    match node.kind() {
        "compound_statement" => true,
        "block" => node
            .parent()
            .is_some_and(|parent| matches!(parent.kind(), "function_definition" | "function_item")),
        _ => false,
    }
}

/// What a type's declaration writes each of its supertypes as.
fn written_supertypes(node: Node) -> Vec<Node> {
    fn named_children(node: Node) -> Vec<Node> {
        let mut cursor = node.walk();
        node.named_children(&mut cursor).collect()
    }
    fn in_clauses<'t>(node: Node<'t>, written: &mut Vec<Node<'t>>) {
        for child in named_children(node) {
            match child.kind() {
                "base_class_clause"
                | "class_heritage"
                | "extends_clause"
                | "implements_clause"
                | "extends_type_clause" => in_clauses(child, written),
                _ => written.push(child),
            }
        }
    }
    let mut written = Vec::new();
    match node.kind() {
        "class_definition" => {
            let bases = node.child_by_field_name("superclasses");
            written.extend(bases.into_iter().flat_map(named_children));
        }
        "impl_item" => written.extend(node.child_by_field_name("trait")),
        _ => (named_children(node).into_iter())
            .filter(|child| child.kind().ends_with("_clause") || child.kind() == "class_heritage")
            .for_each(|clause| in_clauses(clause, &mut written)),
    }
    written.retain(|written| {
        !written.is_extra()
            && !matches!(
                written.kind(),
                "keyword_argument" | "access_specifier" | "type_arguments"
            )
    });
    written
}

/// The last name a supertype is written with: `Base` in `pkg.Base[T]`,
/// `Saver` in `impl store::Saver<T> for`.
fn last_name(written: Node) -> Option<Node> {
    match written.kind() {
        "type_identifier" => Some(written),
        "scoped_type_identifier"
        | "qualified_identifier"
        | "template_type"
        | "nested_type_identifier" => written.child_by_field_name("name").and_then(last_name),
        "generic_type" => (written.child_by_field_name("type"))
            .or_else(|| written.child_by_field_name("name"))
            .and_then(last_name),
        "member_expression" => written.child_by_field_name("property"),
        _ => python_callee(written),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_final_class_is_generic_by_a_parameter_or_a_base_that_takes_one() {
        let content = "\
@final
class A(Generic[T]): ...
@define
@typing.final
class B[U]: ...
@final
class C(Base): ...
class D(Generic[T]):
    @final
    class E(Base[int]): ...
    @final
    def final(self): ...
";
        let found = final_generic_classes(content);
        let mut names: Vec<(&str, u32)> = (found.iter())
            .map(|class| (class.name.as_str(), class.line))
            .collect();
        names.sort();
        assert_eq!(names, [("A", 2), ("B", 5), ("E", 10)]);
    }

    #[test]
    fn a_typedef_gives_a_c_type_its_own_name_again() {
        let content = "typedef struct node node;\n\
                       typedef struct { int w; } box;\n\
                       typedef enum kind { A, kind_b } *ptr, kind;\n\
                       typedef struct leaf { node *up; } leaf_t;\n";
        for (name, pairs) in [
            ("node", &[[(1, 16), (1, 21)]][..]),
            ("box", &[]),
            ("kind", &[[(3, 14), (3, 39)]]),
            ("leaf", &[]),
        ] {
            assert_eq!(tags_with_typedef(content, name), pairs, "{name}");
        }
    }

    #[test]
    fn a_typescript_type_names_what_it_extends_and_implements() {
        for (content, names, unnamed) in [
            ("class A extends B {}", &["B"][..], false),
            (
                "class A extends ns.B<T> implements C, D<E> {}",
                &["B", "C", "D"],
                false,
            ),
            ("abstract class A implements ns.C {}", &["C"], false),
            ("interface A extends B, C<T> {}", &["B", "C"], false),
            ("class A extends Mixed(B) {}", &[], true),
            ("class A {}", &[], false),
        ] {
            let column = content.find('A').unwrap() as u32 + 1;
            let named = supertypes_of_type(content, Language::TypeScript, 1, column).unwrap();
            let written: Vec<&str> = named.names.iter().map(|name| name.name.as_str()).collect();
            assert_eq!(
                (written.as_slice(), named.unnamed),
                (names, unnamed),
                "{content}"
            );
        }
        let script = supertypes_of_type("class A extends B {}", Language::JavaScript, 1, 7);
        assert_eq!(script.unwrap().names[0].name, "B");
    }

    /// A use is of the class whose body holds it, the innermost, whatever
    /// function or argument it stands in, and only through `super()` itself.
    #[test]
    fn a_use_through_super_is_of_the_class_it_is_written_in() {
        let content = "\
class A:
    é = 1; b = super().run
    class B:
        def run(self):
            return [super(B, self).run() for _ in x]
    def stop(self):
        super().stop(); self.run(); sup().run(); super().run.now
super().run()
";
        let uses: Vec<(String, u32, u32)> = super_uses(content, "run")
            .into_iter()
            .map(|found| (found.class.name, found.member.line, found.member.column))
            .collect();
        let expected = [("A", 2, 24), ("B", 5, 36), ("A", 7, 58)];
        assert_eq!(
            uses,
            expected.map(|(class, line, column)| (class.to_string(), line, column))
        );
    }

    /// The supertypes of the type declaring the member `save`, and whether one
    /// is written as no name; `None` where no type declares it.
    #[test]
    fn a_members_type_names_its_supertypes() {
        use Language::{Cpp, Python, Rust};

        type Named<'a> = Option<(&'a [(&'a str, u32, u32)], bool)>;
        let cases: [(Language, &str, Named); 10] = [
            (
                Python,
                "class 가게(pkg.Base[int], Mixin, metaclass=Meta):\n    @cached\n    \
                 def save(self): ...\n",
                Some((&[("Base", 1, 14), ("Mixin", 1, 25)], false)),
            ),
            (
                Rust,
                "impl<T> io::Saver<T> for Store {\n    fn save(&self) {}\n}\n",
                Some((&[("Saver", 1, 13)], false)),
            ),
            (
                Cpp,
                "struct Store : public ns::Saver, Box<int> {\n  \
                 bool save() override { return true; }\n};\n",
                Some((&[("Saver", 1, 27), ("Box", 1, 34)], false)),
            ),
            (
                Python,
                "class A(namedtuple('A', 'x'), B):\n    def save(self): ...\n",
                Some((&[("B", 1, 31)], true)),
            ),
            (
                Python,
                "class A(Generic[T], typing.Protocol):\n    def save(self): ...\n",
                Some((&[], false)),
            ),
            (
                Python,
                "def make():\n    class A(B):\n        def save(self): ...\n",
                Some((&[("B", 2, 13)], false)),
            ),
            (Rust, "impl S { fn save() {} }", Some((&[], false))),
            (Rust, "trait T: U { fn save(); }", None),
            (Python, "def save(): ...\n", None),
            (
                Python,
                "class A(B):\n    def f(self):\n        def save(): ...\n",
                None,
            ),
        ];
        for (language, content, expected) in cases {
            let before = &content[..content.find("save").unwrap()];
            let line = before.matches('\n').count() as u32 + 1;
            let column = before.rsplit('\n').next().unwrap().chars().count() as u32 + 1;
            let read = supertypes_of_member(content, language, line, column);
            let read = read.as_ref().map(|read| {
                let names = read.names.iter();
                let names: Vec<_> = names.map(|n| (&*n.name, n.line, n.column)).collect();
                (names, read.unnamed)
            });
            let expected = expected.map(|(names, unnamed)| (names.to_vec(), unnamed));
            assert_eq!(read, expected, "{content}");
        }
    }

    #[test]
    fn a_protocol_is_read_with_what_satisfying_it_takes() {
        let content = "class Saver(Protocol[T]):\n    path: str\n    LIMIT = 3\n    @property\n    \
                       def size(self) -> int: ...\n    def save(self) -> bool: ...\n\n\n\
                       class Base(typing.Protocol): ...\nclass Store(Saver): ...\n";
        let read = python_protocols(content);
        let names: Vec<&str> = read.iter().map(|p| p.class.name.as_str()).collect();
        assert_eq!(names, ["Saver", "Base"], "a subclass of one is none");
        let methods: Vec<(&str, u32, u32)> = read[0]
            .methods
            .iter()
            .map(|m| (m.name.as_str(), m.line, m.column))
            .collect();
        assert_eq!(methods, [("size", 5, 9), ("save", 6, 9)]);
        assert_eq!(read[0].attributes, ["path"]);
    }
}
