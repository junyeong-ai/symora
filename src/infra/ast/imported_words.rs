//! What a file takes of other modules, told without parsing it.

use std::collections::BTreeSet;
use std::path::Path;

use super::{is_identifier_char, taken_of, words_of_module_imports, words_of_python_imports};
use crate::models::symbol::Language;

/// Every word of what `file` imports, or takes after a dot from that: names, and those
/// of the modules and packages that hold them. What gives all it holds is told by
/// [`star_of`]. Of what it imports by a relative path,
/// only that of a module `within` a directory, where one is given. Empty in a language
/// whose imports are not read.
pub fn imported_words(file: &Path, content: &str, within: Option<&Path>) -> BTreeSet<String> {
    let mut words = match Language::from_path(file) {
        Language::Python => words_of_python_imports(file, content, within),
        Language::TypeScript | Language::JavaScript => {
            words_of_module_imports(file, content, within)
        }
        Language::Go => return words_of_go_imports(content),
        Language::Rust => return words_of_rust_paths(content),
        _ => return BTreeSet::new(),
    };
    words.extend(taken_of(content, &words));
    words
}

/// What stands for everything of the package or module `name` among [`imported_words`]:
/// after `from shop import *` a file may use any name without importing it.
pub fn star_of(name: &str) -> String {
    format!("{name}.*")
}

/// Whether a module at `path` may give what one below `directory` declares: it lies
/// there, or is a package that holds the directory.
pub(super) fn may_lead_within(path: &Path, directory: &Path) -> bool {
    path.starts_with(directory) || directory.starts_with(path)
}

/// The parts of each path that Go code imports.
fn words_of_go_imports(content: &str) -> BTreeSet<String> {
    let mut words = BTreeSet::new();
    let mut is_grouped = false;
    for line in content.lines().map(str::trim) {
        let opens = line.starts_with("import");
        if !(opens || is_grouped) {
            continue;
        }
        let path = line.split('"').nth(1).unwrap_or_default();
        words.extend(path.split('/').map(str::to_string));
        is_grouped = (is_grouped || line.contains('(')) && !line.starts_with(')');
    }
    words
}

/// The names beside each `::` of Rust code, and those in the braces after one.
fn words_of_rust_paths(content: &str) -> BTreeSet<String> {
    let mut words = BTreeSet::new();
    for (at, separator) in content.match_indices("::") {
        let before = content[..at].trim_end_matches(is_identifier_char).len();
        let after = &content[at + separator.len()..];
        let is_end = |c: char| match after.starts_with('{') {
            true => c == ';',
            false => !is_identifier_char(c),
        };
        let after = &after[..after.find(is_end).unwrap_or(after.len())];
        let named = after.split(|c| !is_identifier_char(c));
        words.extend(named.chain([&content[before..at]]).map(str::to_string));
    }
    for (at, keyword) in content.match_indices("use ") {
        let named = &content[at + keyword.len()..];
        let named = &named[..named.find(';').unwrap_or(named.len())];
        for path in paths_of(named.trim()).filter(|path| path.contains('*')) {
            let path = path.trim_start().trim_start_matches("::");
            words.extend(path.split(|c| !is_identifier_char(c)).next().map(star_of));
        }
    }
    words
}

/// The paths that a `use` of Rust names: those in the braces it is whole of, or one.
fn paths_of(named: &str) -> impl Iterator<Item = &str> {
    let group = named.strip_prefix('{').and_then(|it| it.strip_suffix('}'));
    let mut depth = 0;
    group.unwrap_or(named).split(move |c| {
        depth += i32::from(c == '{') - i32::from(c == '}');
        c == ',' && depth == 0
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_an_import_takes_is_read_in_each_language() {
        let words = |file: &str, content: &str, taken: &[&str], not: &[&str]| {
            let words = imported_words(Path::new(file), content, None);
            let holds = |word: &&str| words.contains(*word);
            assert!(taken.iter().all(holds), "{file}: {words:?}");
            assert!(!not.iter().any(holds), "{file}: {words:?}");
        };
        words(
            "a.py",
            "from shop.prices import (\n    pay,\n)\nimport shop\nshop.charge(own)\n",
            &["prices", "pay", "charge"],
            &["own", "shop.*"],
        );
        words("a.py", "from big.shop import *\n", &["shop.*"], &["big.*"]);
        words(
            "a.ts",
            "import { pay } from \"@acme/prices\";\nimport * as shop from \"shop\";\nshop.charge(own);\n",
            &["prices", "pay", "charge"],
            &["own"],
        );
        words(
            "a.rs",
            "use {prices::{pay, *}, std::fmt};\nuse ::shop::*;\nuse {own::a, b};\n",
            &["prices.*", "shop.*", "pay"],
            &["std.*", "own.*", ".*"],
        );
        words(
            "a.go",
            "package main\n\nimport \"ex.com/shop\"\n\nimport (\n\t\"fmt\"\n\tp \"ex.com/prices\"\n)\n\nvar own = \"text\"\n",
            &["shop", "prices", "fmt"],
            &["own", "text"],
        );
        words(
            "a.rs",
            "use shop::{prices::Price, pay};\nfn own() { shop::charge(1); }\n",
            &["shop", "prices", "Price", "pay", "charge"],
            &["own", "shop.*"],
        );
        for glob in ["shop::prices::*", "shop::{prices::*, Price}", "::shop::{*}"] {
            let content = format!("pub use {glob};\n");
            words("a.rs", &content, &["shop.*"], &["prices.*"]);
        }
    }

    /// A relative path tells which module it is of.
    #[test]
    fn a_relative_import_of_a_module_elsewhere_gives_nothing_of_a_directory() {
        let within = Some(Path::new("/r/lib"));
        for (file, content) in [
            ("/r/a.ts", "import { pay } from \"./lib/a.js\";\n"),
            ("/r/app/a.ts", "export { pay } from \"../lib/a\";\n"),
            ("/r/app/a.ts", "import { pay } from \"lib\";\n"),
            ("/r/a.py", "from .lib.a import (\n    pay,\n)\n"),
            ("/r/app/a.py", "from ..lib import pay\n"),
            ("/r/a.py", "from . import pay\n"),
            ("/r/app/a.py", "from lib import pay\n"),
        ] {
            let words = imported_words(Path::new(file), content, within);
            assert!(words.contains("pay"), "{file}: {content}");
        }
        for (file, content) in [
            ("/r/app/a.ts", "import { pay } from \"./lib/a.js\";\n"),
            ("/r/app/a.py", "from .lib import (\n    pay,\n)\n"),
            ("/r/app/a.py", "from . import pay\n"),
        ] {
            let words = imported_words(Path::new(file), content, within);
            assert!(!words.contains("pay"), "{file}: {content}");
        }
    }
}
