//! The strings of a Python module that name what it declares, as the syntax tree
//! reads them. An entry of `__all__` names a global of the module, `T = TypeVar("T")`
//! what it is assigned to, and an entry of `__match_args__` an attribute of its class.
//! Its server (ty 1.5.0) gives none among the references nor in a rename, so what
//! renames or removes the one alone leaves `from module import *` failing, a type
//! checker refusing the other or `case Order(total)` matching nothing.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use tree_sitter::{Node, Tree};

use super::call_sites::{python_callee, scalar_start};
use super::class_attributes::{ClassAttribute, attribute_at, attribute_of};
use super::imported_words::{may_lead_within, star_of};
use super::supertypes::{WrittenName, parse};
use super::{LineStarts, is_identifier_char};
use crate::models::symbol::Language;

/// What is given, first, the name of the variable its result is assigned to:
/// the typing specification asks that they match, and `pickle` finds a class by
/// it.
const TAKES_ITS_OWN_NAME: [&str; 13] = [
    "TypeVar",
    "TypeVarTuple",
    "ParamSpec",
    "TypeAliasType",
    "NewType",
    "TypedDict",
    "NamedTuple",
    "namedtuple",
    "Enum",
    "IntEnum",
    "StrEnum",
    "Flag",
    "IntFlag",
];

/// The name the module that `file` is is imported by: a package's is its directory's.
pub fn module_name(file: &Path) -> String {
    let named = match file.file_stem() {
        Some(stem) if stem == "__init__" => file.parent().and_then(Path::file_name),
        stem => stem,
    };
    named.unwrap_or_default().to_string_lossy().into_owned()
}

/// A module's globals and what it lists of them.
pub struct PythonModule<'a> {
    content: &'a str,
    tree: Tree,
}

impl<'a> PythonModule<'a> {
    pub fn read(content: &'a str) -> Option<Self> {
        let tree = parse(content, Language::Python)?;
        Some(Self { content, tree })
    }

    /// The globals bound at `positions` (1-indexed line and Unicode-scalar
    /// column): by a `def`, `class`, `type` or assignment, or by importing one
    /// from another module. A position that binds none, as a method's does, has
    /// none.
    pub fn globals_at(&self, positions: impl IntoIterator<Item = (u32, u32)>) -> Vec<&'a str> {
        let lines = LineStarts::new(self.content);
        positions
            .into_iter()
            .filter_map(|(line, column)| lines.byte(line, column))
            .filter_map(|at| {
                let name = (self.tree.root_node()).named_descendant_for_byte_range(at, at + 1)?;
                let statement = binding_global(name)?;
                (statement.kind() != "import_statement").then_some(name)
            })
            .map(|name| &self.content[name.byte_range()])
            .collect()
    }

    pub fn binds(&self, name: &str) -> bool {
        self.place_of(name).is_some()
    }

    /// Where the module first binds the global `name`.
    pub fn place_of(&self, name: &str) -> Option<(u32, u32)> {
        let mut places = Vec::new();
        self.each_identifier(|node| {
            if &self.content[node.byte_range()] == name && binding_global(node).is_some() {
                places.push(scalar_start(self.content, node));
            }
        });
        places.into_iter().min()
    }

    /// Where the import that holds a position takes each name of a module.
    pub fn taken_by_import_at(&self, (line, column): (u32, u32)) -> Vec<(u32, u32)> {
        let at = LineStarts::new(self.content).byte(line, column);
        let root = self.tree.root_node();
        let name = at.and_then(|at| root.named_descendant_for_byte_range(at, at + 1));
        let import = std::iter::successors(name, Node::parent)
            .find(|node| node.kind() == "import_from_statement");
        let Some(import) = import else {
            return Vec::new();
        };
        let mut cursor = import.walk();
        let taken = import.children_by_field_name("name", &mut cursor);
        taken
            .map(|name| {
                scalar_start(
                    self.content,
                    name.child_by_field_name("name").unwrap_or(name),
                )
            })
            .collect()
    }

    /// Whether what stands at a position is what an import takes, or a module it names.
    pub fn is_imported_at(&self, (line, column): (u32, u32)) -> bool {
        let at = LineStarts::new(self.content).byte(line, column);
        let root = self.tree.root_node();
        let name = at.and_then(|at| root.named_descendant_for_byte_range(at, at + 1));
        std::iter::successors(name, Node::parent)
            .take(4)
            .any(|node| matches!(node.kind(), "import_statement" | "import_from_statement"))
    }

    fn each_identifier(&self, mut visit: impl FnMut(Node<'_>)) {
        let mut pending = vec![self.tree.root_node()];
        while let Some(node) = pending.pop() {
            if node.kind() == "identifier" {
                visit(node);
            }
            let mut cursor = node.walk();
            pending.extend(node.named_children(&mut cursor));
        }
    }

    /// Where a `from … import name` binds a global to `name`, as it is given.
    pub fn globals_imported(&self, name: &str) -> Vec<(u32, u32)> {
        let mut found = Vec::new();
        self.each_statement(|node| {
            if node.kind() == "import_from_statement" {
                let mut cursor = node.walk();
                let given = node.children_by_field_name("name", &mut cursor);
                let given = given.filter(|given| &self.content[given.byte_range()] == name);
                found.extend(given.map(|given| scalar_start(self.content, given)));
            }
        });
        found.sort();
        found
    }

    /// Where each `from … import *` names its module, by the last word of it.
    pub fn star_imports(&self) -> Vec<(u32, u32)> {
        let mut modules = Vec::new();
        self.each_statement(|node| {
            let mut cursor = node.walk();
            let is_star = node.kind() == "import_from_statement"
                && node
                    .named_children(&mut cursor)
                    .any(|child| child.kind() == "wildcard_import");
            let module = node.child_by_field_name("module_name").filter(|_| is_star);
            let last = module.map(|mut module| {
                let mut cursor = module.walk();
                while let Some(part) = module.named_children(&mut cursor).last() {
                    module = part;
                }
                module
            });
            modules.extend(last.map(|name| scalar_start(self.content, name)));
        });
        modules.sort();
        modules
    }

    /// The `__all__` entries naming one of `globals`.
    pub fn exports(&self, globals: &[&str]) -> Vec<WrittenName> {
        let text = |node: Node| &self.content[node.byte_range()];
        let mut entries = Vec::new();
        self.each_statement(|node| {
            let listed = match node.kind() {
                "assignment" | "augmented_assignment" => node
                    .child_by_field_name("left")
                    .filter(|left| text(*left) == "__all__")
                    .and_then(|_| node.child_by_field_name("right")),
                "call" => node
                    .child_by_field_name("function")
                    .filter(|method| ["__all__.extend", "__all__.append"].contains(&text(*method)))
                    .and_then(|_| node.child_by_field_name("arguments")),
                _ => None,
            };
            let named = listed.into_iter().flat_map(strings_in);
            entries.extend(
                named
                    .filter(|entry| globals.contains(&text(*entry)))
                    .map(|entry| WrittenName::of(self.content, entry)),
            );
        });
        entries.sort_by_key(|entry| (entry.line, entry.column));
        entries
    }

    /// The strings that name once more what is declared at one of `positions`: a
    /// variable in what makes its value ([`TAKES_ITS_OWN_NAME`]), and an attribute in
    /// the `__match_args__` of its class.
    pub fn repeated_at(&self, positions: impl IntoIterator<Item = (u32, u32)>) -> Vec<WrittenName> {
        let lines = LineStarts::new(self.content);
        let text = |node: Node| &self.content[node.byte_range()];
        let root = self.tree.root_node();
        let repeated = positions.into_iter().filter_map(|(line, column)| {
            if let Some(attribute) = attribute_at(self.content, (line, column))
                && let Some(entry) = self.match_argument(&attribute)
            {
                return Some(entry);
            }
            let at = lines.byte(line, column)?;
            let name = root.named_descendant_for_byte_range(at, at + 1)?;
            let assignment = name.parent().filter(|parent| {
                parent.kind() == "assignment" && parent.child_by_field_name("left") == Some(name)
            })?;
            let call = assignment.child_by_field_name("right")?;
            let made_by = call
                .child_by_field_name("function")
                .and_then(python_callee)?;
            let arguments = call.child_by_field_name("arguments")?;
            let mut cursor = arguments.walk();
            let first = (arguments.named_children(&mut cursor))
                .find(|argument| argument.kind() != "comment")?;
            let given = (first.kind() == "string").then(|| first.named_child(1))??;
            (TAKES_ITS_OWN_NAME.contains(&text(made_by)) && text(given) == text(name))
                .then(|| WrittenName::of(self.content, given))
        });
        repeated.collect()
    }

    /// Whether the strings of the module, but for those that tell a reader of it, write a
    /// path to `name`: one that leads to it ([`leads_to`]), or one that is it beside one
    /// that leads to what holds it, as `("shop.orders", "make")`. A string that
    /// `is_counted`, by where it starts, is known for a use of it.
    pub fn writes_path(
        &self,
        name: &str,
        holders: &BTreeSet<String>,
        is_counted: impl Fn((u32, u32)) -> bool,
    ) -> bool {
        let (mut has_name, mut has_holder) = (false, false);
        let mut pending = vec![self.tree.root_node()];
        while let Some(node) = pending.pop() {
            // A docstring tells a reader, and no program.
            let is_told = node.kind() == "expression_statement"
                && (node.named_child(0)).is_some_and(|only| only.kind() == "string");
            if is_told {
                continue;
            }
            if node.kind() == "string_content" {
                let text = &self.content[node.byte_range()];
                has_name |= text == name && !is_counted(scalar_start(self.content, node));
                has_holder |=
                    (text.rsplit_once('.')).is_some_and(|(_, last)| holders.contains(last));
                if has_name && has_holder || leads_to(text, name, holders) {
                    return true;
                }
            }
            let mut cursor = node.walk();
            pending.extend(node.named_children(&mut cursor));
        }
        false
    }

    /// Each string's text, and where it starts.
    pub fn strings(&self) -> Vec<(&'a str, (u32, u32))> {
        let mut found = Vec::new();
        let mut pending = vec![self.tree.root_node()];
        while let Some(node) = pending.pop() {
            if node.kind() == "string_content" {
                found.push((
                    &self.content[node.byte_range()],
                    scalar_start(self.content, node),
                ));
            }
            let mut cursor = node.walk();
            pending.extend(node.named_children(&mut cursor));
        }
        found
    }

    fn match_argument(&self, attribute: &ClassAttribute) -> Option<WrittenName> {
        let at = (attribute.class.line, attribute.class.column);
        let listed = attribute_of(self.content, at, "__match_args__")?.name;
        let at = LineStarts::new(self.content).byte(listed.line, listed.column)?;
        let assignment = (self.tree.root_node())
            .named_descendant_for_byte_range(at, at + 1)?
            .parent()?;
        let entries = assignment.child_by_field_name("right").map(strings_in)?;
        let named = |entry: &Node| self.content[entry.byte_range()] == attribute.name.name;
        let entry = entries.into_iter().find(named)?;
        Some(WrittenName::of(self.content, entry))
    }

    /// Visit each node of the code the module itself runs, which no function's
    /// or class's body is.
    fn each_statement(&self, mut visit: impl FnMut(Node<'_>)) {
        let mut pending = vec![self.tree.root_node()];
        while let Some(node) = pending.pop() {
            if matches!(node.kind(), "function_definition" | "class_definition") {
                continue;
            }
            visit(node);
            let mut cursor = node.walk();
            pending.extend(node.named_children(&mut cursor));
        }
    }
}

/// Whether `text` writes a path, its steps apart by `.` or `:`, that comes to `name` from
/// one of `holders`.
pub fn leads_to(text: &str, name: &str, holders: &BTreeSet<String>) -> bool {
    text.match_indices(name).any(|(at, _)| {
        let holder = text[..at].strip_suffix(['.', ':']).map(|before| {
            let start = before.trim_end_matches(is_identifier_char).len();
            &before[start..]
        });
        !text[at + name.len()..].starts_with(is_identifier_char)
            && holder.is_some_and(|holder| holders.contains(holder))
    })
}

/// An import as it is written.
pub(super) struct ImportStatement<'a> {
    /// Its first line, counted from 1.
    line: u32,
    /// Its lines without their comments, the first from its margin on.
    code: Vec<&'a str>,
}

impl<'a> ImportStatement<'a> {
    fn words(&self) -> impl Iterator<Item = &'a str> {
        let words = (self.code.iter()).flat_map(|code| code.split(|c| !is_identifier_char(c)));
        words.filter(|word| !word.is_empty())
    }

    /// Whether it takes all that the module it names holds.
    fn is_star(&self) -> bool {
        self.code.iter().any(|code| code.trim_end().ends_with('*'))
    }

    /// The modules it names by dotted names, each with the byte of the first line it
    /// starts at: the one it takes names from, or those it imports.
    pub(super) fn modules(&self) -> Vec<(&'a str, usize)> {
        let first = self.code[0];
        let opens = first.trim_start();
        let margin = first.len() - opens.len();
        let (rest, is_one) = match (opens.strip_prefix("from "), opens.strip_prefix("import ")) {
            (Some(rest), _) => (rest, true),
            (_, Some(rest)) => (rest, false),
            _ => return Vec::new(),
        };
        let mut at = margin + opens.len() - rest.len();
        let mut modules = Vec::new();
        for part in rest.split(',').take(if is_one { 1 } else { usize::MAX }) {
            if let Some(name) = part.split_whitespace().next() {
                modules.push((name, at + part.len() - part.trim_start().len()));
            }
            at += part.len() + 1;
        }
        modules
    }
}

/// The imports of `content`, told without parsing it: each from a line that opens with
/// `import` or `from` to the end of a bracket it opens or a backslash goes on from.
pub(super) fn import_statements(content: &str) -> Vec<ImportStatement<'_>> {
    let mut statements: Vec<ImportStatement> = Vec::new();
    let (mut goes_on, mut is_bracketed) = (false, false);
    for (index, line) in content.lines().enumerate() {
        let opens = ["import ", "from "]
            .iter()
            .any(|word| line.trim_start().starts_with(word));
        if !(opens || goes_on) {
            continue;
        }
        let code = line.split('#').next().unwrap_or_default();
        match statements.last_mut().filter(|_| goes_on) {
            Some(statement) => statement.code.push(code),
            None => statements.push(ImportStatement {
                line: index as u32 + 1,
                code: vec![code],
            }),
        }
        is_bracketed = (is_bracketed || code.contains('(')) && !code.contains(')');
        goes_on = is_bracketed || code.trim_end().ends_with('\\');
    }
    statements
}

/// Every word of the imports of the code of `file` ([`import_statements`]). Of the
/// relative ones, those of a module outside `within` are passed over, where that is
/// given.
pub fn words_of_python_imports(
    file: &Path,
    content: &str,
    within: Option<&Path>,
) -> BTreeSet<String> {
    let mut words = BTreeSet::new();
    for statement in import_statements(content) {
        let named = statement.modules().first().map_or("", |(name, _)| *name);
        let module = relative_module(file, named);
        if let (Some(within), Some(module)) = (within, &module)
            && !may_lead_within(module, within)
        {
            continue;
        }
        words.extend(statement.words().map(str::to_string));
        if statement.is_star() {
            let of_path = module.as_deref().and_then(Path::file_name);
            let last = of_path.map_or_else(
                || named.rsplit('.').next().unwrap_or_default().into(),
                |name| name.to_string_lossy(),
            );
            words.insert(star_of(&last));
        }
    }
    words
}

/// The modules that the absolute imports of `content` that hold one of `names` are of,
/// each with the 1-indexed line and Unicode-scalar column of the last word of its name.
pub fn python_modules_giving<'a>(
    content: &'a str,
    names: &BTreeSet<String>,
) -> Vec<(&'a str, (u32, u32))> {
    let mut found = Vec::new();
    for statement in import_statements(content) {
        let is_given = statement.words().any(|word| names.contains(word));
        for (module, at) in statement.modules() {
            let last = module.rsplit('.').next().unwrap_or_default();
            let is_star = statement.is_star() && names.contains(&star_of(last));
            if (is_given || is_star) && !module.starts_with('.') {
                let last = at + module.rfind('.').map_or(0, |dot| dot + 1);
                let column = statement.code[0][..last].chars().count() as u32 + 1;
                found.push((module, (statement.line, column)));
            }
        }
    }
    found
}

/// The path, without an extension, of the module that an import of `file` names
/// relatively, as `..models`.
pub(super) fn relative_module(file: &Path, named: &str) -> Option<PathBuf> {
    let name = named.trim_start_matches('.');
    let above = named.len() - name.len();
    let package = file.ancestors().nth(above).filter(|_| above > 0)?;
    let steps = name.split('.').filter(|step| !step.is_empty());
    Some(steps.fold(package.to_path_buf(), |module, step| module.join(step)))
}

/// The statement of a module that binds a global to an identifier. `import a.b`
/// binds `a`.
fn binding_global(mut name: Node) -> Option<Node> {
    if name.kind() != "identifier" {
        return None;
    }
    let mut parent = name.parent()?;
    // `a, b = …` and `type A = …` hold the name one level down.
    while matches!(parent.kind(), "pattern_list" | "tuple_pattern" | "type")
        && let Some(holder) = parent.parent()
    {
        (name, parent) = (parent, holder);
    }
    let field = |node: Node, field: &str, child: Node| {
        let mut cursor = node.walk();
        node.children_by_field_name(field, &mut cursor)
            .any(|named| named == child)
    };
    let statement = match parent.kind() {
        "function_definition" | "class_definition" if field(parent, "name", name) => parent,
        "assignment" | "type_alias_statement" if field(parent, "left", name) => parent,
        "aliased_import" if field(parent, "alias", name) => parent,
        "dotted_name" => parent.parent().filter(|import| {
            field(*import, "name", parent)
                && match import.kind() {
                    "import_from_statement" => true,
                    "import_statement" => parent.named_child(0) == Some(name),
                    _ => false,
                }
        })?,
        _ => return None,
    };
    std::iter::successors(statement.parent(), |node| node.parent())
        .all(|holder| !matches!(holder.kind(), "function_definition" | "class_definition"))
        .then_some(statement)
}

/// The text of each string a list of names is written with, in whatever
/// lists and sums of lists hold it.
fn strings_in(node: Node) -> Vec<Node> {
    let mut cursor = node.walk();
    let children = node.named_children(&mut cursor);
    match node.kind() {
        "string" => children
            .filter(|child| child.kind() == "string_content")
            .collect(),
        "list" | "tuple" | "parenthesized_expression" | "binary_operator" | "argument_list" => {
            children.flat_map(strings_in).collect()
        }
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The entries naming what is bound at the one line spelled `at`, whose
    /// global is the last word `name` on it.
    fn entries(content: &str, at: &str, name: &str) -> Vec<(u32, u32)> {
        let (row, line) = content
            .lines()
            .enumerate()
            .find(|(_, line)| *line == at)
            .unwrap();
        let column = line[..line.rfind(name).unwrap()].chars().count();
        let module = PythonModule::read(content).unwrap();
        let globals = module.globals_at([(row as u32 + 1, column as u32 + 1)]);
        module
            .exports(&globals)
            .into_iter()
            .map(|entry| {
                assert_eq!(entry.name, name);
                (entry.line, entry.column)
            })
            .collect()
    }

    #[test]
    fn a_path_is_written_by_a_string_that_leads_to_the_name_or_by_one_for_each_part() {
        let holders = ["orders".to_string(), "Order".to_string()].into();
        let writes = |content: &str| {
            let module = PythonModule::read(content).unwrap();
            module.writes_path("make", &holders, |at| at == (2, 2))
        };
        for content in [
            "patch('shop.orders.make')\n",
            "a = {'x': \"shop.orders:make\"}\n",
            "a = f'{at}.Order.make()'\n",
            "PATHS = [('shop.orders', 'make')]\n",
            "getattr(import_module(\".orders\"), 'make')\n",
        ] {
            assert!(writes(content), "{content}");
        }
        for content in [
            "\"\"\"See shop.orders.make.\"\"\"\n",
            "# 'shop.orders.make'\norders.make()\n",
            "a = 'shop.orders.maker', 'reorders.make', 'orders make'\n",
            "a = ('orders', 'make')\n",
            "a = ('shop.orders',\n'make')\n",
        ] {
            assert!(!writes(content), "{content}");
        }
    }

    #[test]
    fn an_attribute_is_repeated_where_its_class_lists_what_a_pattern_takes() {
        let content = "\
class A:
    __match_args__: tuple[str, ...] = (\"x\", 'y')
    x: int
    def __init__(self): self.y = y; self.z = z
class B:
    x: int
";
        let module = PythonModule::read(content).unwrap();
        let repeated = module.repeated_at([(3, 5), (4, 30), (4, 42), (6, 5)]);
        let repeated: Vec<_> = repeated
            .iter()
            .map(|name| (&*name.name, name.column))
            .collect();
        assert_eq!(repeated, [("x", 41), ("y", 46)]);
    }

    #[test]
    fn a_name_is_repeated_where_a_typing_construct_or_a_factory_is_given_it() {
        let content = "\
T = TypeVar(\"T\", bound=int)
Id: type = typing.NewType(  # so
    'Id', int)
Kind = Enum(\"Other\", \"A\")
name = column(\"name\")
class A:
    Row = namedtuple(\"Row\", [\"x\"])
";
        let module = PythonModule::read(content).unwrap();
        let at = [(1, 1), (2, 1), (4, 1), (5, 1), (7, 5)];
        let repeated = module.repeated_at(at).into_iter();
        let repeated: Vec<_> = repeated
            .map(|name| (name.name, name.line, name.column))
            .collect();
        let expected = [("T", 1, 14), ("Id", 3, 6), ("Row", 7, 23)];
        assert_eq!(
            repeated,
            expected.map(|(name, line, column)| (name.to_string(), line, column))
        );
    }

    #[test]
    fn every_way_a_module_lists_its_exports_is_read() {
        let content = "\
from core import one as run
__all__ = [\"é😀\", \"run\", \"runner\"]
__all__ += ('run',) + other.__all__
__all__.extend([\"run\"])
__all__.append(\"run\")
names = [\"run\"]
def local():
    __all__ = [\"run\"]
";
        assert_eq!(
            entries(content, "from core import one as run", "run"),
            [(2, 19), (3, 14), (4, 18), (5, 17)]
        );
    }

    #[test]
    fn an_entry_names_only_what_the_module_binds() {
        let listed = |statement: &str, name: &str| {
            let content = format!("__all__: list[str] = [\"run\"]\n{statement}\n");
            let at = statement.lines().last().unwrap();
            !entries(&content, at, name).is_empty()
        };
        for binding in [
            "def run(): ...",
            "@cached\ndef run(): ...",
            "class run: ...",
            "run = 1",
            "run: int = 1",
            "stop, run = 1, 2",
            "type run = int",
            "from core import run",
            "from core import (other, run)",
            "try:\n    from core import run",
        ] {
            assert!(listed(binding, "run"), "{binding}");
        }
        for other in [
            "class A:\n    def run(self): ...",
            "class A:\n    run = 1",
            "def f():\n    run = 1",
            "def f():\n    from core import run",
            "a.run = 1",
            "a: run = 1",
            "import run",
            "f(run)",
        ] {
            assert!(!listed(other, "run"), "{other}");
        }
        let renamed = "__all__ = [\"run\"]\nfrom core import run as start\n";
        let module = PythonModule::read(renamed).unwrap();
        assert!(module.globals_at([(2, 18)]).is_empty());
    }

    #[test]
    fn what_a_module_declares_is_told_from_what_it_imports() {
        let content = "\
import json, os.path
import core.run as go
from pkg.core import total as t, Item
LIMIT, rest = 1, 2
type Alias = int
def run():
    from .near import total
    local = 1
class A:
    price = 1
";
        let module = PythonModule::read(content).unwrap();
        let bound = [
            "json", "os", "go", "t", "Item", "LIMIT", "rest", "Alias", "run", "A",
        ];
        for name in bound {
            assert!(module.binds(name), "{name}");
        }
        for name in ["path", "core", "pkg", "total", "local", "price"] {
            assert!(!module.binds(name), "{name}");
        }
        for (_, line) in content
            .lines()
            .enumerate()
            .filter(|(_, line)| line.contains("import"))
        {
            let words = words_of_python_imports(Path::new("a.py"), line, None);
            assert!(
                line.split([' ', ',', '.'])
                    .all(|word| word.is_empty() || words.contains(word))
            );
        }
        let split = "from a import (b,  # c\n  d\n)\ne = 1\nimport \\\n  f\nimportant = g\n";
        let words = words_of_python_imports(Path::new("a.py"), split, None);
        for word in ["a", "b", "d", "f"] {
            assert!(words.contains(word), "{word}");
        }
        assert!(["c", "e", "g"].iter().all(|word| !words.contains(*word)));
    }

    #[test]
    fn a_star_import_is_asked_about_at_the_last_word_of_its_module() {
        let content = "\
é = 1; from pkg.core import *
try:
    from .near import *
except ImportError:
    from core import run
def local():
    from other import *
";
        let module = PythonModule::read(content).unwrap();
        assert_eq!(module.star_imports(), [(1, 17), (3, 11)]);
    }
}
