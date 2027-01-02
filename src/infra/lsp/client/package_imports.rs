//! The imports by name of the packages a workspace holds.
//!
//! What such a name leads tsc to is up to `node_modules` and the package's own
//! `package.json`, so it need not be the source in the tree. The imports are
//! read here; where they lead is asked of the server.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use super::LspClient;
use super::tsc_projects::source_extensions;
use crate::infra::ast::{ModuleImport, module_imports};
use crate::infra::file_filter::has_extension;
use crate::infra::lsp::protocol::FileChangeType;
use crate::infra::lsp::watch::{FileChange, PathKind};
use crate::models::symbol::Language;

const MANIFEST: &str = "package.json";
const NODE_MODULES: &str = "node_modules";

/// A package of the workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspacePackage {
    pub name: String,
    version: Option<String>,
    pub directory: PathBuf,
}

/// An import of a package from outside it.
#[derive(Debug, Clone)]
pub struct PackageImport {
    pub file: PathBuf,
    /// The directory of the importing package, which decides with the
    /// specifier what the import leads to.
    pub from: PathBuf,
    pub import: ModuleImport,
}

#[derive(Default)]
pub(super) struct PackageImports {
    /// Counts the changes that can lead an import elsewhere, or name a package.
    resolutions: AtomicU64,
    /// The files that changed since their imports were read.
    edited: Mutex<BTreeSet<PathBuf>>,
    read: tokio::sync::Mutex<Read>,
}

#[derive(Default)]
struct Read {
    /// [`PackageImports::resolutions`] when the rest was started.
    resolved_at: u64,
    /// The imports of a package, by its directory and then by file.
    imports: HashMap<PathBuf, BTreeMap<PathBuf, Vec<PackageImport>>>,
    lead_to_source: HashSet<(String, PathBuf)>,
}

impl PackageImports {
    /// What an editor wrote a file by way of is gone too, and has an extension.
    pub(super) fn note(&self, changes: &[FileChange]) {
        let leads_elsewhere = |change: &FileChange| match change.kind {
            PathKind::Directory => true,
            PathKind::Unknown if change.path.extension().is_none() => true,
            PathKind::Unknown if is_package_place(&change.path) => true,
            PathKind::File | PathKind::Unknown => has_extension(&change.path, &["json"]),
        };
        if changes.iter().any(leads_elsewhere) {
            self.resolutions.fetch_add(1, Ordering::AcqRel);
        }
        let edited = changes
            .iter()
            .filter(|change| has_extension(&change.path, &source_extensions()));
        let mut known = self.edited.lock().expect("edited files lock poisoned");
        known.extend(edited.map(|change| change.path.clone()));
    }
}

/// The packages of the directories of a tree. A `package.json` without a name,
/// as one beside built files, makes none.
struct Packages<'a> {
    root: &'a Path,
    known: HashMap<PathBuf, Option<WorkspacePackage>>,
}

impl<'a> Packages<'a> {
    fn of(root: &'a Path) -> Self {
        Self {
            root,
            known: HashMap::new(),
        }
    }

    /// The nearest package at or above `directory`.
    fn around(&mut self, directory: &Path) -> Option<WorkspacePackage> {
        if let Some(known) = self.known.get(directory) {
            return known.clone();
        }
        let found = match package_in(directory) {
            Some(package) => Some(package),
            None if directory == self.root => None,
            None => directory.parent().and_then(|above| self.around(above)),
        };
        self.known.insert(directory.to_path_buf(), found.clone());
        found
    }
}

fn package_in(directory: &Path) -> Option<WorkspacePackage> {
    let manifest = std::fs::read_to_string(directory.join(MANIFEST)).ok()?;
    let manifest: serde_json::Value = serde_json::from_str(&manifest).ok()?;
    let field = |name: &str| Some(manifest.get(name)?.as_str()?.to_string());
    Some(WorkspacePackage {
        name: field("name")?,
        version: field("version"),
        directory: directory.to_path_buf(),
    })
}

impl WorkspacePackage {
    /// Whether `file` is this package's, and not one's within its directory.
    pub fn holds(&self, file: &Path) -> bool {
        file.starts_with(&self.directory)
            && (file.parent())
                .and_then(|directory| Packages::of(&self.directory).around(directory))
                .is_some_and(|package| package.directory == self.directory)
    }

    /// Where another copy of this package lies, for a `file` of it: that of
    /// another checkout, which a `node_modules` shared with it or found above
    /// this tree links to, or an installed one. An installed release of another
    /// version is none, since what imports that uses the release.
    pub fn copy_holding(&self, file: &Path) -> Option<PathBuf> {
        let holder = Packages::of(Path::new("/")).around(file.parent()?)?;
        let is_installed = holder
            .directory
            .components()
            .any(|component| component.as_os_str() == NODE_MODULES);
        let is_copy = holder.name == self.name
            && holder.directory != self.directory
            && (!is_installed || holder.version == self.version);
        is_copy.then_some(holder.directory)
    }
}

/// Whether `path` is where a package is installed, or holds such places: an
/// entry of a `node_modules` or of a scope in one, or either of the two.
fn is_package_place(path: &Path) -> bool {
    let begins = |name: &OsStr, with: u8| name.as_encoded_bytes().first() == Some(&with);
    let names: Vec<&OsStr> = path.iter().collect();
    let Some(at) = names.iter().rposition(|name| *name == NODE_MODULES) else {
        return false;
    };
    match names[at + 1..] {
        [] => true,
        [name] => !begins(name, b'.'),
        [scope, _] => begins(scope, b'@'),
        _ => false,
    }
}

/// Whether `changes` put a link where a package is installed, or may have
/// taken one from there. What is no directory in such a place is a link. So is
/// what left it, unless it is said to have been a directory, or a directory took
/// its place, as an update renames the old one away.
pub(super) fn touches_package_link(changes: &[FileChange]) -> bool {
    let is_directory_now = |path: &Path| {
        changes.iter().any(|change| {
            change.change == FileChangeType::Created
                && change.kind == PathKind::Directory
                && change.path == path
        })
    };
    changes.iter().any(|change| {
        change.kind != PathKind::Directory
            && is_package_place(&change.path)
            && !is_directory_now(&change.path)
    })
}

/// The imports of `package` in each of `files`, none for one of its own.
fn read_imports(
    root: &Path,
    package: &WorkspacePackage,
    files: Vec<PathBuf>,
) -> Vec<(PathBuf, Vec<PackageImport>)> {
    let mut packages = Packages::of(root);
    let files: Vec<(Option<PathBuf>, PathBuf)> = (files.into_iter())
        .map(|file| {
            let from = file
                .parent()
                .and_then(|directory| packages.around(directory));
            let from = from.map(|package| package.directory);
            (from.filter(|from| *from != package.directory), file)
        })
        .collect();
    let subpath = format!("{}/", package.name);
    let is_wanted = |specifier: &str| specifier == package.name || specifier.starts_with(&subpath);
    let imports_of = |from: &Path, file: &Path| {
        let content = std::fs::read_to_string(file).unwrap_or_default();
        let mut imports = module_imports(&content, Language::from_path(file), is_wanted);
        imports.sort_by_key(|import| import.at);
        let of_package = imports.into_iter().map(|import| PackageImport {
            file: file.to_path_buf(),
            from: from.to_path_buf(),
            import,
        });
        of_package.collect()
    };
    let shares = crate::infra::in_shares(&files, |share| {
        let read = share.map(|(from, file)| {
            let imports = from.as_ref().map(|from| imports_of(from, file));
            (file.clone(), imports.unwrap_or_default())
        });
        read.collect::<Vec<_>>()
    });
    shares.into_iter().flatten().collect()
}

impl LspClient {
    /// The package `file` belongs to and the imports of it that are not known
    /// to lead to its source; `None` for a file of no named package.
    pub async fn package_imports(
        &self,
        file: &Path,
    ) -> Option<(WorkspacePackage, Vec<PackageImport>)> {
        let mut read = self.package_imports.read.lock().await;
        let resolutions = self.package_imports.resolutions.load(Ordering::Acquire);
        if read.resolved_at != resolutions || !self.file_watching {
            *read = Read {
                resolved_at: resolutions,
                ..Read::default()
            };
        }
        let edited = std::mem::take(
            &mut *(self.package_imports.edited.lock()).expect("edited files lock poisoned"),
        );
        for imports in read.imports.values_mut() {
            imports.retain(|file, _| !edited.contains(file));
        }
        let package = Packages::of(&self.root).around(file.parent()?)?;
        let mut files = self.importing(&[package.name.clone()].into(), &[]).await;
        let known = read.imports.entry(package.directory.clone()).or_default();
        known.retain(|file, _| files.binary_search(file).is_ok());
        files.retain(|file| !known.contains_key(file));
        if !files.is_empty() {
            let (root, of) = (self.root.clone(), package.clone());
            let imports = tokio::task::spawn_blocking(move || read_imports(&root, &of, files))
                .await
                .unwrap_or_else(|error| std::panic::resume_unwind(error.into_panic()));
            known.extend(imports);
        }
        let is_unsettled = |import: &&PackageImport| {
            let resolution = (import.import.specifier.clone(), import.from.clone());
            !read.lead_to_source.contains(&resolution)
        };
        let imports = read.imports[&package.directory].values().flatten();
        let unsettled = imports.filter(is_unsettled).cloned().collect();
        Some((package, unsettled))
    }

    /// Take note that an import leads to the package's source, and so does
    /// every one of the same specifier in the same package.
    pub async fn note_leads_to_source(&self, import: &PackageImport) {
        let resolution = (import.import.specifier.clone(), import.from.clone());
        let mut read = self.package_imports.read.lock().await;
        read.lead_to_source.insert(resolution);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use FileChangeType::*;
    use PathKind::*;

    #[test]
    fn only_a_link_at_a_package_place_is_a_package_link() {
        let touches = |changes: &[(&str, FileChangeType, PathKind)]| {
            let changes: Vec<FileChange> = changes
                .iter()
                .map(|&(path, change, kind)| FileChange {
                    path: Path::new("/w").join(path),
                    change,
                    kind,
                })
                .collect();
            touches_package_link(&changes)
        };
        for place in [
            "node_modules",
            "node_modules/core",
            "app/node_modules/@acme",
            "node_modules/@acme/core",
            "node_modules/.pnpm/core@1.0.0/node_modules/dep",
        ] {
            assert!(touches(&[(place, Created, File)]), "{place}");
            assert!(touches(&[(place, Deleted, File)]), "{place}");
            assert!(touches(&[(place, Deleted, Unknown)]), "{place}");
            assert!(!touches(&[(place, Deleted, Directory)]), "{place}");
            let updated = [(place, Deleted, Unknown), (place, Created, Directory)];
            assert!(!touches(&updated), "{place}");
            let linked = [(place, Deleted, Directory), (place, Created, File)];
            assert!(touches(&linked), "{place}");
        }
        for other in [
            "src/core",
            "node_modules/.package-lock.json",
            "node_modules/.bin/tsc",
            "node_modules/core/index.js",
            "node_modules/@acme/core/index.js",
        ] {
            assert!(!touches(&[(other, Created, File)]), "{other}");
        }
    }
}
