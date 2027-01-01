//! What a Go file declares for its package, as the syntax tree reads it.
//!
//! One build of a package has one declaration of a name. So where another file of
//! the package declares it too, a build line or a file's name keeps the two apart,
//! and what uses the name runs either.

use tree_sitter::Node;

use super::LineStarts;
use super::call_sites::scalar_start;
use super::module_exports::parse_module;
use crate::models::symbol::Language;

/// Where `other`, a file beside that of `content`, declares for the same package
/// what stands declared at a 1-indexed line and Unicode-scalar column of `content`:
/// a function, a type, a variable or a constant of the package, or a method or a
/// field of the same type.
pub fn declared_in_package_too(content: &str, at: (u32, u32), other: &str) -> Option<(u32, u32)> {
    let tree = parse_module(content, Language::Go)?;
    let byte = LineStarts::new(content).byte(at.0, at.1)?;
    let declared = declarations(content, tree.root_node());
    let (name, _) = declared
        .into_iter()
        .find(|(_, node)| node.start_byte() == byte)?;
    let beside = parse_module(other, Language::Go)?;
    if package(content, tree.root_node())? != package(other, beside.root_node())? {
        return None;
    }
    declarations(other, beside.root_node())
        .into_iter()
        .find(|(other, _)| *other == name)
        .map(|(_, node)| scalar_start(other, node))
}

fn package<'a>(content: &'a str, file: Node) -> Option<&'a str> {
    let mut cursor = file.walk();
    let clause = (file.named_children(&mut cursor)).find(|node| node.kind() == "package_clause")?;
    Some(&content[clause.named_child(0)?.byte_range()])
}

/// The type that holds a declaration, if any, and its name.
type Name<'a> = (Option<&'a str>, &'a str);

fn declarations<'a, 't>(content: &'a str, file: Node<'t>) -> Vec<(Name<'a>, Node<'t>)> {
    let text = |node: Node| &content[node.byte_range()];
    let mut found = Vec::new();
    let mut pending = vec![(None, file)];
    while let Some((holder, node)) = pending.pop() {
        let mut cursor = node.walk();
        let mut add = |holder| {
            let names = node.children_by_field_name("name", &mut cursor);
            found.extend(names.map(|name| ((holder, text(name)), name)));
        };
        let mut inside = holder;
        match node.kind() {
            "function_declaration" => {
                add(None);
                continue;
            }
            "method_declaration" => {
                let receiver = node.child_by_field_name("receiver");
                add(receiver.and_then(received_type).map(text));
                continue;
            }
            "type_spec" | "type_alias" => {
                add(None);
                inside = node.child_by_field_name("name").map(text);
            }
            "var_spec" | "const_spec" => {
                add(None);
                continue;
            }
            "field_declaration" | "method_elem" => {
                add(holder);
                continue;
            }
            _ => {}
        }
        let mut cursor = node.walk();
        let children = node.named_children(&mut cursor);
        pending.extend(children.map(|child| (inside, child)));
    }
    found
}

/// The name of the type in a method's `receiver`, as `T` in `(t *T[K])`.
fn received_type(receiver: Node) -> Option<Node> {
    std::iter::successors(Some(receiver), |node| {
        node.child_by_field_name("type").or(node.named_child(0))
    })
    .find(|node| node.kind() == "type_identifier")
}

#[cfg(test)]
mod tests {
    use super::*;

    const WINDOWS: &str = "\
package a

var hook, other = 1, 2

type File struct {
\tfd   int
\tname struct{ fd int }
}

func (f *File) Close() { var local int; _ = local }

func Close() {}
";

    #[test]
    fn a_declaration_is_found_again_by_its_name_and_the_type_that_holds_it() {
        let unix = "package a\n\nfunc Close() {}\n\ntype File struct{ fd, n int }\n\n\
                    func (File) Close() {}\n\nconst (\n\tlocal = 1\n\thook = 2\n)\n";
        let too = |at| declared_in_package_too(WINDOWS, at, unix);
        assert_eq!(too((3, 5)), Some((11, 2)), "hook");
        assert_eq!(too((3, 11)), None, "other");
        assert_eq!(too((5, 6)), Some((5, 6)), "File");
        assert_eq!(too((6, 2)), Some((5, 19)), "File.fd");
        assert_eq!(too((7, 15)), None, "a field of a type without a name");
        assert_eq!(too((10, 16)), Some((7, 13)), "File.Close");
        assert_eq!(too((10, 30)), None, "a local variable");
        assert_eq!(too((12, 6)), Some((3, 6)), "Close");
        let test = unix.replace("package a", "package a_test");
        assert_eq!(declared_in_package_too(WINDOWS, (12, 6), &test), None);
    }
}
