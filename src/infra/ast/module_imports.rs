//! The modules a TypeScript or JavaScript file names in its imports.

use std::collections::BTreeSet;
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};

use tree_sitter::Node;

use super::imported_words::may_lead_within;
use super::is_identifier_char;
use super::module_exports::parse_module;
use crate::models::symbol::Language;

/// The module a directory is imported as.
const INDEX: &str = "index";

/// An `import`, `export … from`, `import()` or `require` of a module.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleImport {
    /// The module as written, without its quotes.
    pub specifier: String,
    /// Where `specifier` starts, by 1-indexed line and Unicode-scalar column.
    pub at: (u32, u32),
    /// The name the module's default export is given.
    pub default: Option<(u32, u32)>,
    /// The lines of the statement that imports it.
    pub lines: RangeInclusive<u32>,
}

/// The imports of `content` whose specifier `is_wanted`. One that takes nothing
/// from its module, as that of a stylesheet, is none of them.
pub fn module_imports(
    content: &str,
    language: Language,
    is_wanted: impl Fn(&str) -> bool,
) -> Vec<ModuleImport> {
    let Some(tree) = parse_module(content, language) else {
        return Vec::new();
    };
    let mut imports = Vec::new();
    let mut pending = vec![tree.root_node()];
    while let Some(node) = pending.pop() {
        if node.kind() == "string"
            && let Some(specifier) = node.named_child(0).map(|text| &content[text.byte_range()])
            && names_a_module(node, content)
            && is_wanted(specifier)
        {
            imports.push(import_at(node, specifier, content));
        }
        let mut cursor = node.walk();
        pending.extend(node.children(&mut cursor));
    }
    imports.sort_by_key(|import| import.at);
    imports
}

fn names_a_module(string: Node, content: &str) -> bool {
    let Some(parent) = string.parent() else {
        return false;
    };
    match parent.kind() {
        "import_statement" => parent.named_child_count() > 1,
        "export_statement" | "import_require_clause" => true,
        "arguments" => (parent.parent())
            .and_then(|call| call.child_by_field_name("function"))
            .is_some_and(|called| matches!(&content[called.byte_range()], "import" | "require")),
        _ => false,
    }
}

fn import_at(string: Node, specifier: &str, content: &str) -> ModuleImport {
    let statement = std::iter::successors(Some(string), Node::parent)
        .take_while(|node| !matches!(node.kind(), "program" | "statement_block"))
        .last()
        .unwrap_or(string);
    let (line, quote) = position(string, content);
    ModuleImport {
        specifier: specifier.to_string(),
        at: (line, quote + 1),
        default: default_of(statement, content).map(|name| position(name, content)),
        lines: statement.start_position().row as u32 + 1..=statement.end_position().row as u32 + 1,
    }
}

/// The words that imports name the module at `file` by ([`word_of`]).
pub fn names_of_module(file: &Path) -> Vec<String> {
    let path = file.to_string_lossy();
    let path = Path::new(without_extension(&path));
    let directory = path.parent().filter(|_| path.ends_with(INDEX));
    let paths = [Some(path), directory].into_iter().flatten();
    let words = |path: &Path| {
        let last = path.file_name().unwrap_or_default().to_string_lossy();
        [path.to_string_lossy().into_owned(), last.into_owned()]
    };
    paths.flat_map(words).collect()
}

/// What tells which module `specifier` names where `file` imports it: the path to it of
/// a relative one, and of another, which a configuration or a package leads to its
/// module, the last part without a sign before it, as `#core` has. Neither has the
/// extension of a source file.
fn word_of(file: &Path, specifier: &str) -> String {
    let specifier = without_extension(specifier);
    let (path, name) = specifier.rsplit_once('/').unwrap_or(("", specifier));
    if !is_relative(specifier) {
        return name.trim_start_matches(['@', '~', '#']).to_string();
    }
    let mut module = file.parent().unwrap_or(Path::new("")).to_path_buf();
    for part in path.split('/').chain([name]) {
        match part {
            "" | "." => {}
            ".." => _ = module.pop(),
            part => module.push(part),
        }
    }
    module.to_string_lossy().into_owned()
}

/// `specifier` without the extension of a source file, or of one that declares what
/// another holds, where it has one.
fn without_extension(specifier: &str) -> &str {
    let is_source = |extension: &str| {
        [Language::TypeScript, Language::JavaScript]
            .iter()
            .any(|language| language.extensions().contains(&extension))
    };
    match specifier.rsplit_once('.') {
        Some((name, extension)) if is_source(extension) => name.strip_suffix(".d").unwrap_or(name),
        _ => specifier,
    }
}

/// What the code of `file` imports: the path to a module that it names relatively, and
/// what it names any other by, told without parsing it.
pub(super) fn paths_imported(file: &Path, content: &str) -> Vec<PathBuf> {
    let path = |specifier: &str| match is_relative(specifier) {
        true => PathBuf::from(word_of(file, specifier)),
        false => PathBuf::from(without_extension(specifier)),
    };
    let imports = imports_told(content).into_iter();
    imports.map(|(_, specifier)| path(specifier)).collect()
}

/// The package that `specifier` names, by itself or a module of it: two parts of a
/// scoped one, as `@acme/core`, and one of another.
pub(super) fn package_of(specifier: &str) -> Option<&str> {
    let parts = 1 + usize::from(specifier.starts_with('@'));
    let end = (specifier.match_indices('/').nth(parts - 1)).map_or(specifier.len(), |(at, _)| at);
    (!is_relative(specifier)).then(|| &specifier[..end])
}

fn is_relative(specifier: &str) -> bool {
    matches!(specifier.split('/').next(), Some("." | ".."))
}

/// Every name that the imports of `file` take, each module by its word ([`word_of`]) and
/// each package by its name, told without parsing it. Of the imports by a relative path,
/// those of a module outside `within` are passed over, where that is given.
pub fn words_of_module_imports(
    file: &Path,
    content: &str,
    within: Option<&Path>,
) -> BTreeSet<String> {
    let mut words = BTreeSet::new();
    for (named, specifier) in imports_told(content) {
        let module = word_of(file, specifier);
        let is_beyond =
            |within| is_relative(specifier) && !may_lead_within(Path::new(&module), within);
        if within.is_some_and(is_beyond) {
            continue;
        }
        let named = named.split(|c| !is_identifier_char(c));
        words.extend(named.filter(|word| !word.is_empty()).map(str::to_string));
        words.insert(module);
        words.extend(package_of(specifier).map(str::to_string));
    }
    words
}

/// What each quoted path that an import can be of stands after, back to the word its
/// statement opens with, and the path.
fn imports_told(content: &str) -> Vec<(&str, &str)> {
    let mut imports = Vec::new();
    let mut after = 0;
    for (quote, mark) in content.match_indices(['"', '\'']) {
        if quote < after {
            continue;
        }
        let before = content[after..quote].trim_end();
        let called = before.strip_suffix('(').map(str::trim_end);
        let takes = match called {
            Some(called) => ["require", "import"]
                .iter()
                .any(|word| called.ends_with(word)),
            None => ["from", "import"].iter().any(|word| before.ends_with(word)),
        };
        let rest = &content[quote + 1..];
        let Some(end) = rest.find(mark).filter(|_| takes) else {
            continue;
        };
        let opens = ["import", "export", "const", "let", "var"]
            .iter()
            .filter_map(|word| before.rfind(&format!("{word} ")))
            .max();
        imports.push((&before[opens.unwrap_or(before.len())..], &rest[..end]));
        after = quote + 1 + end + 1;
    }
    imports
}

/// Whether an import gives the file `name`.
pub fn imports_name(content: &str, language: Language, name: &str) -> bool {
    let Some(tree) = parse_module(content, language) else {
        return false;
    };
    let mut pending = vec![tree.root_node()];
    while let Some(node) = pending.pop() {
        let given = match node.kind() {
            "program" | "import_statement" | "import_clause" | "named_imports" => None,
            "namespace_import" | "import_require_clause" => node.named_child(0),
            "import_specifier" => {
                (node.child_by_field_name("alias")).or_else(|| node.child_by_field_name("name"))
            }
            "identifier" => Some(node),
            _ => continue,
        };
        if given.is_some_and(|given| &content[given.byte_range()] == name) {
            return true;
        }
        if given.is_none() {
            let mut cursor = node.walk();
            pending.extend(node.named_children(&mut cursor));
        }
    }
    false
}

/// Where the code of `content` names one of `names`, in order: a comment or a
/// string that spells one does not.
pub fn names_in(content: &str, language: Language, names: &BTreeSet<String>) -> Vec<(u32, u32)> {
    let Some(tree) = parse_module(content, language) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    let mut pending = vec![tree.root_node()];
    while let Some(node) = pending.pop() {
        if node.kind().ends_with("identifier") && names.contains(&content[node.byte_range()]) {
            found.push(position(node, content));
        }
        let mut cursor = node.walk();
        pending.extend(node.children(&mut cursor));
    }
    found.sort();
    found
}

fn position(node: Node, content: &str) -> (u32, u32) {
    let (byte, point) = (node.start_byte(), node.start_position());
    let before = &content[byte - point.column..byte];
    (point.row as u32 + 1, before.chars().count() as u32 + 1)
}

/// `Box` in `import Box from` and in `import { default as Box } from`.
fn default_of<'a>(statement: Node<'a>, content: &str) -> Option<Node<'a>> {
    let mut cursor = statement.walk();
    let clause = statement
        .named_children(&mut cursor)
        .find(|child| child.kind() == "import_clause")?;
    let mut cursor = clause.walk();
    let bindings: Vec<Node> = clause.named_children(&mut cursor).collect();
    if let Some(name) = bindings.iter().find(|child| child.kind() == "identifier") {
        return Some(*name);
    }
    let named = bindings
        .iter()
        .find(|child| child.kind() == "named_imports")?;
    let mut cursor = named.walk();
    named
        .named_children(&mut cursor)
        .find(|specifier| {
            let name = specifier.child_by_field_name("name");
            name.is_some_and(|name| &content[name.byte_range()] == "default")
        })
        .and_then(|specifier| specifier.child_by_field_name("alias"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_names_an_import_gives_are_told_from_those_it_takes() {
        let content = "import Box, { area, size as 크기 } from \"a\";\n\
                       import * as all from \"b\";\nimport old = require(\"c\");\n\
                       import type { Kind } from \"d\";\nconst local = area(1);\n";
        let imports = |name| imports_name(content, Language::TypeScript, name);
        for name in ["Box", "area", "크기", "all", "old", "Kind"] {
            assert!(imports(name), "{name}");
        }
        for name in ["size", "local", "a"] {
            assert!(!imports(name), "{name}");
        }
    }

    #[test]
    fn every_way_to_import_a_module_is_read_and_a_string_beside_them_is_not() {
        let content = "import Box, { area } from \"a\";\n\
                       /* 한 */ import { default as Late } from 'a/more';\n\
                       import type * as all from \"a\";\n\
                       export { area } from \"a\";\n\
                       const more =\n  await import(\"a\");\n\
                       const { area: b } = require(\"a\");\n\
                       const text = \"a\"; run(\"a\");\n\
                       import \"a\";\n\
                       import other from \"ab\";\n";
        let found: Vec<_> = module_imports(content, Language::TypeScript, |name| {
            name == "a" || name.starts_with("a/")
        })
        .into_iter()
        .map(|import| (import.at, import.default, import.lines))
        .collect();
        assert_eq!(
            found,
            [
                ((1, 28), Some((1, 8)), 1..=1),
                ((2, 42), Some((2, 29)), 2..=2),
                ((3, 28), None, 3..=3),
                ((4, 23), None, 4..=4),
                ((6, 17), None, 5..=6),
                ((7, 30), None, 7..=7),
            ]
        );
    }

    #[test]
    fn what_an_import_takes_is_told_by_its_name_and_its_module_by_its_path() {
        let content = "// don't\n\
                       import area, { area as a, type Box } from \"./shape.js\";\n\
                       export {\n  area } from '../lib/shape';\n\
                       const { area: b,\n  Box: c } = require( '@x/shape/more' );\n\
                       const d = await import('..'); const e = \"other\" + area;\n\
                       import * as all from './a.test';\n";
        let file = Path::new("/src/lib/use.ts");
        let words = words_of_module_imports(file, content, None);
        for word in ["area", "Box", "/src/lib/shape", "more", "@x/shape", "/src"] {
            assert!(words.contains(word), "{word}: {words:?}");
        }
        assert!(!words.contains("other"), "{words:?}");
        let within = words_of_module_imports(file, content, Some(Path::new("/src/lib/shape")));
        assert!(!within.contains("/src/lib/a.test"), "{within:?}");
        let paths = [
            "/src/lib/shape",
            "/src/lib/shape",
            "@x/shape/more",
            "/src",
            "/src/lib/a.test",
        ];
        assert_eq!(paths_imported(file, content), paths.map(PathBuf::from));
        for (module, named) in [
            ("/src/lib/shape.ts", ["/src/lib/shape", "shape"]),
            ("/src/types/theme.d.ts", ["/src/types/theme", "theme"]),
        ] {
            assert_eq!(names_of_module(Path::new(module)), named);
        }
        let index = names_of_module(Path::new("/src/types/index.d.mts"));
        assert!(index.contains(&"/src/types".to_string()), "{index:?}");
    }

    #[test]
    fn a_name_is_found_in_code_and_not_in_what_only_spells_it() {
        let content = "// area\nconst a = \"area\", b = { area: 1, area2: 2 };\n\
                       /* 한 */ all.area(`area ${area}`) as Box;\n\
                       const c = <Box size={{ area }}>area</Box>;\n";
        let names = ["area", "Box"].map(str::to_string).into();
        assert_eq!(
            names_in(content, Language::TypeScript, &names),
            [
                (2, 25),
                (3, 13),
                (3, 26),
                (3, 37),
                (4, 12),
                (4, 24),
                (4, 38)
            ]
        );
    }
}
