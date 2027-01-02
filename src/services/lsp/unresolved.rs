//! The Python files that import a symbol's module by a name that leads to nothing.
//!
//! A package that is not installed where the server looks for one, as the source below
//! `services/cart/src` is not before its environment is made, resolves for no file that
//! imports it, and the server names none of the uses there. TypeScript's are told from
//! its packages (`detached_imports` in [`projects`]).
//!
//! [`projects`]: super::projects

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};

use futures::future::try_join_all;

use super::beyond::Declared;
use super::projects::{CONCURRENT_QUESTIONS, DEFINITION, files_matching, named_by_server};
use super::traces::Traces;
use crate::error::LspError;
use crate::infra::ast::{PythonModule, python_modules_giving};
use crate::infra::lsp::LspClient;
use crate::infra::lsp::protocol::LspLocation;
use crate::models::lsp::{LeftOut, LeftOutCause, uri_to_path};
use crate::models::symbol::Language;

/// An import of a module by a name its path holds.
struct Import {
    file: PathBuf,
    at: (u32, u32),
    /// What the name is of, by its path without an extension.
    of: PathBuf,
}

/// The files that may use what `declared` declares by such an import, beside those of
/// the `known` uses.
pub(super) async fn importing_unresolved(
    client: &LspClient,
    declared: &Declared,
    known: &[LspLocation],
) -> Result<Vec<LeftOut>, LspError> {
    let module = &declared.at.file;
    if declared.language() != Language::Python || !module.starts_with(client.root()) {
        return Ok(Vec::new());
    }
    let content = tokio::fs::read_to_string(module).await?;
    let Some(traces) = Traces::of(&declared.at, &content, client.root()) else {
        return Ok(Vec::new());
    };
    let known: BTreeSet<PathBuf> = known.iter().map(|at| uri_to_path(&at.uri)).collect();
    let mut files = (client.importing(&traces.imported, &traces.spelled)).await;
    files.retain(|file| file != module && !known.contains(file));
    let imported = traces.imported.clone();
    let files = files_matching(&files, move |text| traces.are_spelled_in(text)).await?;

    // What a name leads to is the same for every file of a directory.
    let mut imports: BTreeMap<(String, PathBuf), Vec<Import>> = BTreeMap::new();
    for file in files {
        let Ok(content) = tokio::fs::read_to_string(&file).await else {
            continue;
        };
        for (name, at) in python_modules_giving(&content, &imported) {
            if let Some(of) = named_on(name, module) {
                let directory = file.parent().unwrap_or(Path::new("")).to_path_buf();
                let alike = imports.entry((name.to_string(), directory)).or_default();
                let file = file.clone();
                alike.push(Import { file, at, of });
            }
        }
    }
    let imports: Vec<((String, PathBuf), Vec<Import>)> = imports.into_iter().collect();
    let mut unresolved: HashMap<String, BTreeSet<PathBuf>> = HashMap::new();
    for asked in imports.chunks(CONCURRENT_QUESTIONS) {
        let leads = try_join_all((asked.iter()).map(|(_, alike)| unresolved_among(client, alike)));
        for (((name, _), _), files) in asked.iter().zip(leads.await?) {
            if !files.is_empty() {
                unresolved.entry(name.clone()).or_default().extend(files);
            }
        }
    }
    let mut left_out: Vec<LeftOut> = (unresolved.into_iter())
        .map(|(package, files)| LeftOut {
            files: files.into_iter().collect(),
            cause: LeftOutCause::Unresolved { package },
        })
        .collect();
    left_out.sort_by(|a, b| a.files.cmp(&b.files));
    Ok(left_out)
}

/// The files of `alike`, imports of one name from one directory, where it leads to
/// nothing from any. An example in a docstring reads as an import, and leads nowhere
/// either.
async fn unresolved_among(client: &LspClient, alike: &[Import]) -> Result<Vec<PathBuf>, LspError> {
    let mut files = Vec::new();
    for import in alike {
        let Ok(content) = tokio::fs::read_to_string(&import.file).await else {
            continue;
        };
        if is_resolved(client, import, &content).await? {
            return Ok(Vec::new());
        }
        if PythonModule::read(&content).is_some_and(|module| module.is_imported_at(import.at)) {
            files.push(import.file.clone());
        }
    }
    Ok(files)
}

/// Whether the server names where the module of `import` lies, or something taken of
/// it: a directory without an `__init__.py` is a package that lies in no file.
async fn is_resolved(client: &LspClient, import: &Import, content: &str) -> Result<bool, LspError> {
    let taken = || {
        let module = PythonModule::read(content);
        module.map_or_else(Vec::new, |module| module.taken_by_import_at(import.at))
    };
    let leads = async |at| {
        let named = named_by_server(client, DEFINITION, &import.file, content, at).await?;
        Ok::<_, LspError>(!named.is_empty())
    };
    if leads(import.at).await? {
        return Ok(true);
    }
    let taken = taken();
    for at in &taken {
        if leads(*at).await? {
            return Ok(true);
        }
    }
    // A star takes nothing of such a directory.
    Ok(taken.is_empty() && import.of.is_dir() && !import.of.join("__init__.py").is_file())
}

/// What the dotted `name` is of where it can be of the module at `path` or of a package
/// that holds it: its words follow one another on the path.
fn named_on(name: &str, path: &Path) -> Option<PathBuf> {
    let path = path.with_extension("");
    let steps: Vec<_> = path.components().collect();
    let words: Vec<&str> = name.split('.').map(str::trim).collect();
    let is_named = |steps: &[Component]| {
        let steps = steps.iter().map(|step| step.as_os_str());
        steps.eq(words.iter().map(OsStr::new))
    };
    let begins = steps.windows(words.len()).rposition(is_named)?;
    Some(steps[..begins + words.len()].iter().collect())
}
