//! The declarations of a C++ template and its specializations, as the syntax tree
//! reads them.

use tree_sitter::Node;

use super::LineStarts;
use super::call_sites::scalar_start;
use super::supertypes::parse;
use crate::models::symbol::Language;

/// Where a template or a specialization of one is declared.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct TemplateDeclaration {
    /// Its name, by 1-indexed line and Unicode-scalar column: `Traits` in
    /// `template <typename T> struct Traits` and in `template <> struct Traits<int>`.
    pub at: (u32, u32),
    pub is_specialization: bool,
}

/// Every declaration in `content` of a template named `name`.
pub fn template_declarations(content: &str, name: &str) -> Vec<TemplateDeclaration> {
    let Some(tree) = parse(content, Language::Cpp) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    let mut pending = vec![tree.root_node()];
    while let Some(node) = pending.pop() {
        if node.kind() == "template_declaration"
            && let Some(declared) = declared_by(node)
            && &content[declared.byte_range()] == name
        {
            found.push(TemplateDeclaration {
                at: scalar_start(content, declared),
                is_specialization: is_specialized(declared),
            });
        }
        let mut cursor = node.walk();
        pending.extend(node.named_children(&mut cursor));
    }
    found.sort();
    found
}

/// Whether a template, and no specialization of one, is declared by the name at a
/// position of a C++ file.
pub fn is_primary_template_at(content: &str, line: u32, column: u32) -> bool {
    if !content.contains("template") {
        return false;
    }
    let (Some(tree), Some(at)) = (
        parse(content, Language::Cpp),
        LineStarts::new(content).byte(line, column),
    ) else {
        return false;
    };
    let named = tree.root_node().named_descendant_for_byte_range(at, at + 1);
    std::iter::successors(named, Node::parent)
        .find(|node| node.kind() == "template_declaration")
        .and_then(declared_by)
        .is_some_and(|declared| Some(declared) == named && !is_specialized(declared))
}

fn is_specialized(declared: Node) -> bool {
    let around = declared.parent().map(|around| around.kind());
    matches!(around, Some("template_type" | "template_function"))
}

/// The name of the class or the function that a `template_declaration` declares.
fn declared_by(template: Node) -> Option<Node> {
    let mut cursor = template.walk();
    let mut node = template.named_children(&mut cursor).last()?;
    loop {
        node = match node.kind() {
            "type_identifier" | "identifier" | "field_identifier" => return Some(node),
            "class_specifier"
            | "struct_specifier"
            | "union_specifier"
            | "template_type"
            | "template_function"
            | "template_method"
            | "qualified_identifier"
            | "alias_declaration" => node.child_by_field_name("name")?,
            "declaration" | "field_declaration" | "function_definition" => {
                // `template <> struct A<int> {};` in a class is a field of no name.
                (node.child_by_field_name("declarator"))
                    .or_else(|| node.child_by_field_name("type"))?
            }
            "init_declarator" | "function_declarator" | "pointer_declarator" => {
                node.child_by_field_name("declarator")?
            }
            "reference_declarator" => node.named_child(0)?,
            _ => return None,
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_template_is_told_from_its_specializations_and_from_what_uses_it() {
        let content = "template <typename T> struct Traits { T held; };\n\
                       template <> struct Traits<int>;\n\
                       template <typename T> struct Traits<T*> {};\n\
                       Traits<long> use(Traits<int> a);\n\
                       template <typename T> const T& size(const Traits<T>& a);\n\
                       template <> const int& size<int>(const Traits<int>& a) { return a.held; }\n\
                       template <typename T> T Traits<T*>::held = 0;\n";
        for (name, declared) in [
            (
                "Traits",
                &[((1, 30), false), ((2, 20), true), ((3, 30), true)][..],
            ),
            ("size", &[((5, 32), false), ((6, 24), true)]),
        ] {
            let found: Vec<_> = template_declarations(content, name)
                .into_iter()
                .map(|found| (found.at, found.is_specialization))
                .collect();
            assert_eq!(found, declared);
            for ((line, column), is_specialization) in found {
                let is_primary = is_primary_template_at(content, line, column);
                assert_eq!(is_primary, !is_specialization);
            }
        }
        assert!(!is_primary_template_at(content, 4, 1));
    }
}
