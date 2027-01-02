//! Which files an object made of what one module declares may come to, by the imports that
//! lead there: `far` takes it from `hub`, which takes it from `core`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::module_imports::{names_of_module, package_of, paths_imported};
use super::python_exports::{import_statements, relative_module};
use crate::models::symbol::Language;

/// The modules that the code of a Python, TypeScript or JavaScript `file` imports, or takes
/// something from, each by its path without an extension: the whole of it for one named
/// relatively, and as it is named for another.
pub fn modules_imported(file: &Path, content: &str) -> Vec<PathBuf> {
    let mut modules = match Language::from_path(file) {
        Language::Python => {
            let statements = import_statements(content);
            let named = statements.iter().flat_map(|statement| statement.modules());
            let module = |(named, _): (&str, usize)| {
                relative_module(file, named).unwrap_or_else(|| named.split('.').collect())
            };
            named.map(module).collect()
        }
        Language::TypeScript | Language::JavaScript => paths_imported(file, content),
        _ => Vec::new(),
    };
    modules.sort();
    modules.dedup();
    modules
}

/// The files that import `module`, or one that does, and so on, each with whether it
/// imports that or a package around it. `importing` gives those whose imports hold a word
/// and `imported` what each names ([`modules_imported`]).
pub fn files_reached<'a>(
    module: &Path,
    importing: impl Fn(&str) -> &'a [Arc<Path>],
    imported: impl Fn(&Path) -> &'a [PathBuf],
) -> HashMap<Arc<Path>, bool> {
    let mut reached: HashMap<Arc<Path>, bool> = HashMap::new();
    let mut packages = Packages::default();
    let mut pending: Vec<Arc<Path>> = vec![module.into()];
    while let Some(file) = pending.pop() {
        // A package that holds the module may give what it declares.
        let is_package =
            (file.file_stem()).is_some_and(|stem| stem == "__init__" || stem == "index");
        let is_around = is_package
            && file
                .parent()
                .is_some_and(|around| module.starts_with(around));
        let is_direct = *file == *module || is_around;
        let (words, names) = match Language::from_path(&file) {
            Language::Python => names_in_python(&file),
            _ => packages.names_of(&file),
        };
        for importer in words.iter().flat_map(|word| importing(word)) {
            let known = reached.get(importer).copied();
            let is_news = known.is_none() || known == Some(false) && is_direct;
            if is_news
                && imported(importer)
                    .iter()
                    .any(|named| names(importer, named))
            {
                reached.insert(Arc::clone(importer), is_direct);
                if known.is_none() {
                    pending.push(Arc::clone(importer));
                }
            }
        }
    }
    reached
}

/// What tells that an import of a file, as [`modules_imported`] gives it, names a module.
type Names = Box<dyn Fn(&Path, &Path) -> bool>;

/// The words of which an import of the Python module `file` holds one, and what tells it.
fn names_in_python(file: &Path) -> (Vec<String>, Names) {
    let module = match file.file_stem().is_some_and(|stem| stem == "__init__") {
        true => file.parent().unwrap_or(file).to_path_buf(),
        false => file.with_extension(""),
    };
    let word = module.file_name().unwrap_or_default();
    let words = vec![word.to_string_lossy().into_owned()];
    let package = module.parent().unwrap_or(&module).to_path_buf();
    // `from shop import core` names the package, and the module as what it takes.
    let names = move |_: &Path, named: &Path| module.ends_with(named) || package.ends_with(named);
    (words, Box::new(names))
}

/// The names of the packages of JavaScript around the directories that were asked about.
#[derive(Default)]
struct Packages(HashMap<PathBuf, Option<String>>);

impl Packages {
    /// As [`names_in_python`], of a module of TypeScript or JavaScript, which a package is
    /// named for where it may give what the module declares. What names no package is led
    /// by a configuration, which is taken to put a directory in place of its first part, as
    /// `@lib/core` is led by `"@lib/*": ["src/*"]`.
    fn names_of(&mut self, file: &Path) -> (Vec<String>, Names) {
        let mut words = names_of_module(file);
        let paths: Vec<PathBuf> = (words.iter().map(PathBuf::from))
            .filter(|path| path.is_absolute())
            .collect();
        let package = file.parent().and_then(|directory| self.around(directory));
        words.extend(package.clone());
        let names = move |importer: &Path, named: &Path| {
            if named.is_absolute() {
                return paths.iter().any(|path| path == named);
            }
            let ends = |tail: &Path| paths.iter().any(|path| path.ends_with(tail));
            let text = named.to_string_lossy();
            let is_of_package = package.is_some() && package_of(&text) == package.as_deref();
            let within = match is_of_package {
                true => named.strip_prefix(package.as_deref().unwrap_or_default()),
                // `@/prices` and `#prices` are named by what a configuration says.
                false => Ok(Path::new(text.trim_start_matches(['@', '~', '#', '/']))),
            };
            let is_led = || {
                package_of(&text).is_some_and(|package| !is_installed(package, importer))
                    && text
                        .split_once('/')
                        .is_some_and(|(_, rest)| ends(Path::new(rest)))
            };
            ends(named)
                || within.is_ok_and(|within| {
                    is_of_package && within.as_os_str().is_empty() || ends(within)
                })
                || is_led()
        };
        (words, Box::new(names))
    }

    fn around(&mut self, directory: &Path) -> Option<String> {
        if let Some(known) = self.0.get(directory) {
            return known.clone();
        }
        let named = std::fs::read_to_string(directory.join("package.json"))
            .ok()
            .and_then(|manifest| serde_json::from_str::<serde_json::Value>(&manifest).ok())
            .and_then(|manifest| manifest["name"].as_str().map(str::to_string));
        let around = named.or_else(|| self.around(directory.parent()?));
        self.0.insert(directory.to_path_buf(), around.clone());
        around
    }
}

/// Whether `package` is installed where `importer` finds it.
fn is_installed(package: &str, importer: &Path) -> bool {
    let mut above = importer.ancestors().skip(1);
    above.any(|directory| directory.join("node_modules").join(package).is_dir())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::infra::ast::words_of_python_imports;

    #[test]
    fn a_module_of_javascript_is_named_by_its_path_its_package_or_an_alias() {
        let root = tempfile::tempdir().unwrap();
        let at = |file: &str| root.path().join(file);
        std::fs::create_dir_all(at("prices/src")).unwrap();
        std::fs::write(at("prices/package.json"), r#"{"name": "@shop/prices"}"#).unwrap();
        let names = |module: &str, importer: &str, content: &str| {
            let (_, names) = Packages::default().names_of(&at(module));
            let imported = modules_imported(&at(importer), content);
            imported.iter().any(|named| names(&at(importer), named))
        };
        std::fs::create_dir_all(at("node_modules/tools")).unwrap();
        let core = "prices/src/core.ts";
        for content in [
            "import { a } from \"../prices/src/core.ts\";",
            "export * from '../prices/src/core';",
            "const a = await import(\"@shop/prices\");",
            "import a from \"@shop/prices/core\";",
            "import a from \"@/src/core\";",
            "const a = require(\"#core.js\");",
            "import a from \"@lib/core\";",
            "import a from \"lib/src/core\";",
        ] {
            assert!(names(core, "app/a.ts", content), "{content}");
        }
        for content in [
            "import a from \"./core\";",
            "import a from \"@shop/other\";",
            "import a from \"@/lib/core\";",
            "import a from \"@shop/prices/more\";",
            "import a from \"prices\";",
            "import a from \"tools/core\";",
        ] {
            assert!(!names(core, "app/a.ts", content), "{content}");
        }
        let index = "import a from \"../prices/src\";";
        assert!(names("prices/src/index.ts", "app/a.ts", index));
    }

    #[test]
    fn an_object_comes_to_whoever_imports_who_imports_its_module() {
        let files = [
            ("/w/lib/shop/core.py", ""),
            (
                "/w/lib/shop/__init__.py",
                "from .core import Order as Order\n",
            ),
            ("/w/lib/shop/api.py", "from . import core\n"),
            ("/w/hub.py", "import shop.core as c\n"),
            ("/w/far.py", "from hub import make\n"),
            ("/w/top.py", "def go():\n    from shop import Order\n"),
            (
                "/w/both.py",
                "from hub import make\nfrom shop import Order\n",
            ),
            ("/w/other/core.py", ""),
            (
                "/w/apart.py",
                "from other.core import x\nimport core_tools\n",
            ),
        ];
        let words: HashMap<&str, _> = (files.iter())
            .map(|(file, text)| (*file, words_of_python_imports(Path::new(file), text, None)))
            .collect();
        let importing = |word: &str| -> &'static [Arc<Path>] {
            let importing = words.iter().filter(|(_, words)| words.contains(word));
            let files: Vec<Arc<Path>> = importing.map(|(file, _)| Path::new(file).into()).collect();
            files.leak()
        };
        let imported = |file: &Path| -> &'static [PathBuf] {
            let text = files
                .iter()
                .find(|(name, _)| Path::new(name) == file)
                .unwrap()
                .1;
            modules_imported(file, text).leak()
        };
        let core = Path::new("/w/lib/shop/core.py");
        let reached = files_reached(core, importing, imported);
        let mut reached: Vec<(&str, bool)> = (reached.iter())
            .map(|(file, is_direct)| (file.to_str().unwrap(), *is_direct))
            .collect();
        reached.sort();
        assert_eq!(
            reached,
            [
                ("/w/both.py", true),
                ("/w/far.py", false),
                ("/w/hub.py", true),
                ("/w/lib/shop/__init__.py", true),
                ("/w/lib/shop/api.py", true),
                ("/w/top.py", true),
            ]
        );
    }
}
