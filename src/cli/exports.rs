//! The entries of `__all__` that name a Python global, in every module of the
//! project that exports it.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use crate::error::LspError;
use crate::infra::ast::{PythonModule, WrittenName};
use crate::infra::file_filter::FileFilter;
use crate::models::symbol::{Language, Location};
use crate::services::lsp::LspService;
use crate::services::source_scan::spells_identifier;

/// The entries that name the global whose declaration and uses are at `places`:
/// in each module that binds it there, by declaring or importing it, and in
/// each that takes it from one of those through star imports, where nothing but
/// the entry writes its name. A file that cannot be read has none.
pub async fn exports_of(
    lsp: &dyn LspService,
    root: &Path,
    places: impl IntoIterator<Item = Location>,
) -> Result<Vec<(PathBuf, WrittenName)>, LspError> {
    let mut by_file: BTreeMap<PathBuf, Vec<(u32, u32)>> = BTreeMap::new();
    for at in places {
        by_file
            .entry(at.file)
            .or_default()
            .push((at.line, at.column));
    }
    let mut entries = Vec::new();
    let mut binding: BTreeMap<String, HashSet<PathBuf>> = BTreeMap::new();
    for (file, positions) in by_file {
        let Ok(content) = std::fs::read_to_string(&file) else {
            continue;
        };
        let Some(module) = PythonModule::read(&content) else {
            continue;
        };
        let globals = module.globals_at(positions);
        let listed = module.exports(&globals);
        entries.extend(listed.into_iter().map(|entry| (file.clone(), entry)));
        for name in globals {
            let modules = binding.entry(name.to_string()).or_default();
            modules.insert(file.clone());
        }
    }
    for (name, modules) in &binding {
        for file in star_exporters(root, name) {
            let Ok(content) = std::fs::read_to_string(&file) else {
                continue;
            };
            let Some(module) = PythonModule::read(&content) else {
                continue;
            };
            let listed = module.exports(&[name]);
            if !modules.contains(&file)
                && !listed.is_empty()
                && takes_from(lsp, &file, name, modules).await?
            {
                entries.extend(listed.into_iter().map(|entry| (file.clone(), entry)));
            }
        }
    }
    Ok(entries)
}

/// The project's files that may list `name` and take it through a star import.
fn star_exporters(root: &Path, name: &str) -> Vec<PathBuf> {
    let files = FileFilter::new(root)
        .discover_files(Language::Python.extensions())
        .files;
    let mut found: Vec<PathBuf> = crate::infra::in_shares(&files, |share| {
        share
            .filter(|file| {
                std::fs::read_to_string(file).is_ok_and(|content| {
                    content.contains("__all__")
                        && content.contains("import *")
                        && spells_identifier(&content, name)
                })
            })
            .cloned()
            .collect::<Vec<_>>()
    })
    .into_iter()
    .flatten()
    .collect();
    found.sort();
    found
}

/// Whether what `file` holds as `name` is what one of `modules` binds. The last
/// star import that gives the name decides, and a module that binds it itself
/// takes it from none.
async fn takes_from(
    lsp: &dyn LspService,
    file: &Path,
    name: &str,
    modules: &HashSet<PathBuf>,
) -> Result<bool, LspError> {
    let mut seen = HashSet::new();
    let mut pending = vec![file.to_path_buf()];
    while let Some(file) = pending.pop() {
        if modules.contains(&file) {
            return Ok(true);
        }
        let Ok(content) = std::fs::read_to_string(&file) else {
            continue;
        };
        let Some(module) = PythonModule::read(&content) else {
            continue;
        };
        if module.binds(name) {
            return Ok(false);
        }
        let star_imports = module.star_imports();
        for (line, column) in star_imports {
            let leads = lsp.goto_definition(&file, line, column).await?.data;
            pending.extend(
                leads
                    .map(|definition| definition.location.file)
                    .filter(|to| seen.insert(to.clone())),
            );
        }
    }
    Ok(false)
}
