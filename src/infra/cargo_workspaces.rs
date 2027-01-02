//! The Cargo workspaces of a source tree, and which of them use which.
//!
//! A tree can hold crates its root workspace leaves out: a fuzz target, a
//! code generator, a service with its own lock file. Such a crate can use
//! another's items only by depending on it, and on the copy in this tree only
//! by path, so what may use a crate is read off the manifests and no source is
//! searched. `cargo metadata` reads them. A manifest it cannot read builds
//! nothing, so nothing uses anything through it, and it is passed over.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use futures::StreamExt;
use serde::Deserialize;

use super::environment::Environment;
use super::file_filter::FileFilter;

pub const MANIFEST: &str = "Cargo.toml";

/// How many manifests are read at once.
const CONCURRENT_READS: usize = 8;

#[derive(Debug, Default)]
pub struct CargoWorkspaces(Vec<CargoWorkspace>);

#[derive(Debug)]
pub struct CargoWorkspace {
    pub manifest: PathBuf,
    /// A source file of the workspace, to ask a server about it by.
    pub source: PathBuf,
    pub packages: Vec<CargoPackage>,
}

#[derive(Debug)]
pub struct CargoPackage {
    pub directory: PathBuf,
    /// The directories of the packages it depends on by path.
    depends_on: Vec<PathBuf>,
}

#[derive(Deserialize)]
struct Metadata {
    packages: Vec<PackageMetadata>,
    workspace_root: PathBuf,
}

#[derive(Deserialize)]
struct PackageMetadata {
    manifest_path: PathBuf,
    dependencies: Vec<Dependency>,
    targets: Vec<Target>,
}

#[derive(Deserialize)]
struct Dependency {
    path: Option<PathBuf>,
}

#[derive(Deserialize)]
struct Target {
    src_path: PathBuf,
}

/// The manifests below `root` that the project does not ignore.
pub fn manifests(root: &Path) -> Vec<PathBuf> {
    FileFilter::new(root)
        .discover_files(&["toml"])
        .files
        .into_iter()
        .filter(|file| file.file_name().is_some_and(|name| name == MANIFEST))
        .collect()
}

impl CargoWorkspaces {
    /// The workspaces `manifests` belong to, as `cargo` reads them in `environment`.
    pub async fn read(root: &Path, manifests: Vec<PathBuf>, environment: &Environment) -> Self {
        let mut unread: Vec<PathBuf> = manifests.into_iter().map(canonical).collect();
        // A workspace's own manifest names its members, so it comes first.
        unread.sort_by_key(|manifest| (manifest.components().count(), manifest.clone()));
        unread.dedup();
        let mut found: Vec<CargoWorkspace> = Vec::new();
        while !unread.is_empty() {
            let depth = unread[0].components().count();
            let level = unread.partition_point(|manifest| manifest.components().count() == depth);
            let asked: Vec<PathBuf> = unread.drain(..level).collect();
            let read: Vec<Option<CargoWorkspace>> = futures::stream::iter(asked)
                .map(|manifest| read_workspace(root, manifest, environment))
                .buffered(CONCURRENT_READS)
                .collect()
                .await;
            for workspace in read.into_iter().flatten() {
                if found
                    .iter()
                    .all(|known| known.manifest != workspace.manifest)
                {
                    unread.retain(|manifest| !workspace.holds(manifest));
                    found.push(workspace);
                }
            }
        }
        Self(found)
    }

    pub fn iter(&self) -> impl Iterator<Item = &CargoWorkspace> {
        self.0.iter()
    }

    /// The workspace `file` belongs to: that of the innermost package around it.
    pub fn of(&self, file: &Path) -> Option<&CargoWorkspace> {
        self.package_of(file).map(|(workspace, _)| workspace)
    }

    /// The workspaces that can use what `file` declares: its own, and each with
    /// a package that depends on its package, directly or through others.
    pub fn using(&self, file: &Path) -> Vec<&CargoWorkspace> {
        let using = self.packages_using([file]);
        self.0
            .iter()
            .filter(|workspace| {
                workspace
                    .packages
                    .iter()
                    .any(|package| using.contains(package.directory.as_path()))
            })
            .collect()
    }

    /// The directories of the packages that can use what any of `files`
    /// declares: the package it belongs to, and each that depends on that.
    pub fn packages_using<'a>(&self, files: impl IntoIterator<Item = &'a Path>) -> HashSet<&Path> {
        let mut dependents: HashMap<&Path, Vec<&Path>> = HashMap::new();
        for package in self.0.iter().flat_map(|workspace| &workspace.packages) {
            for dependency in &package.depends_on {
                dependents
                    .entry(dependency)
                    .or_default()
                    .push(&package.directory);
            }
        }
        let own = files.into_iter().filter_map(|file| self.package_of(file));
        let mut using: HashSet<&Path> = own.map(|(_, own)| own.directory.as_path()).collect();
        let mut pending: Vec<&Path> = using.iter().copied().collect();
        while let Some(package) = pending.pop() {
            for dependent in dependents.get(package).into_iter().flatten() {
                if using.insert(dependent) {
                    pending.push(dependent);
                }
            }
        }
        using
    }

    fn package_of(&self, file: &Path) -> Option<(&CargoWorkspace, &CargoPackage)> {
        let file = canonical(file.to_path_buf());
        self.0
            .iter()
            .flat_map(|workspace| workspace.packages.iter().map(move |own| (workspace, own)))
            .filter(|(_, package)| file.starts_with(&package.directory))
            .max_by_key(|(_, package)| package.directory.components().count())
    }
}

impl CargoWorkspace {
    pub fn package_directories(&self) -> impl Iterator<Item = PathBuf> {
        self.packages
            .iter()
            .map(|package| package.directory.clone())
    }

    /// Whether `manifest` is the workspace's own or one of its packages'.
    pub fn holds(&self, manifest: &Path) -> bool {
        self.manifest == manifest
            || self
                .packages
                .iter()
                .any(|package| Some(package.directory.as_path()) == manifest.parent())
    }
}

async fn read_workspace(
    root: &Path,
    manifest: PathBuf,
    environment: &Environment,
) -> Option<CargoWorkspace> {
    let mut command = tokio::process::Command::new("cargo");
    environment.give_to(command.as_std_mut());
    let output = command
        .args([
            "metadata",
            "--no-deps",
            "--offline",
            "--format-version",
            "1",
        ])
        .arg("--manifest-path")
        .arg(&manifest)
        .current_dir(root)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .inspect_err(|error| tracing::debug!("Cannot run cargo metadata: {error}"))
        .ok()?;
    if !output.status.success() {
        tracing::debug!(
            "cargo cannot read {}: {}",
            manifest.display(),
            String::from_utf8_lossy(&output.stderr)
        );
        return None;
    }
    let metadata: Metadata = serde_json::from_slice(&output.stdout)
        .inspect_err(|error| tracing::debug!("Cannot read cargo metadata: {error}"))
        .ok()?;
    let manifest = canonical(metadata.workspace_root.join(MANIFEST));
    let patched = patched_paths(&manifest);
    let source = metadata
        .packages
        .iter()
        .flat_map(|package| &package.targets)
        .map(|target| target.src_path.clone())
        .next()?;
    let packages = metadata
        .packages
        .into_iter()
        .filter_map(|package| {
            Some(CargoPackage {
                directory: canonical(package.manifest_path.parent()?.to_path_buf()),
                depends_on: package
                    .dependencies
                    .into_iter()
                    .filter_map(|dependency| dependency.path.map(canonical))
                    .chain(patched.iter().cloned())
                    .collect(),
            })
        })
        .collect();
    Some(CargoWorkspace {
        manifest,
        source,
        packages,
    })
}

/// The directory of the crate that holds `file`, and the name others import it by.
pub fn crate_around(file: &Path) -> Option<(&Path, String)> {
    let above = file.ancestors().skip(1);
    let directory = above
        .into_iter()
        .find(|above| above.join(MANIFEST).is_file())?;
    let manifest = std::fs::read_to_string(directory.join(MANIFEST)).ok()?;
    let table: toml::Table = manifest.parse().ok()?;
    let named = |section: &str| table.get(section)?.get("name")?.as_str();
    let name = named("lib").or_else(|| named("package"))?;
    Some((directory, name.replace('-', "_")))
}

/// The packages a workspace's `[patch]` puts in place of published ones, which
/// `cargo metadata` lists as neither.
fn patched_paths(manifest: &Path) -> Vec<PathBuf> {
    let table: Option<toml::Table> = std::fs::read_to_string(manifest)
        .ok()
        .and_then(|content| content.parse().ok());
    let sources = table
        .as_ref()
        .and_then(|table| table.get("patch")?.as_table())
        .into_iter()
        .flat_map(|sources| sources.values());
    sources
        .filter_map(|source| source.as_table())
        .flat_map(|patches| patches.values())
        .filter_map(|patch| patch.get("path")?.as_str())
        .filter_map(|path| Some(canonical(manifest.parent()?.join(path))))
        .collect()
}

fn canonical(path: PathBuf) -> PathBuf {
    path.canonicalize().unwrap_or(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_crate_is_used_by_what_reaches_it_by_path() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let package = |directory: &str, rest: &str| {
            let directory = root.join(directory);
            std::fs::create_dir_all(directory.join("src")).unwrap();
            std::fs::write(directory.join("src/lib.rs"), "").unwrap();
            let name = directory.file_name().unwrap().to_str().unwrap();
            std::fs::write(
                directory.join(MANIFEST),
                format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n{rest}"),
            )
            .unwrap();
        };
        std::fs::write(
            root.join(MANIFEST),
            "[workspace]\nmembers = [\"core\", \"cli\"]\nexclude = [\"tools\"]\n",
        )
        .unwrap();
        package("core", "");
        package("cli", "[dependencies]\ncore = { path = \"../core\" }\n");
        package(
            "tools/through",
            "[dependencies]\ncli = { path = \"../../cli\" }\n",
        );
        package(
            "tools/patched",
            "[patch.crates-io]\ncore = { path = \"../../core\" }\n",
        );
        package("tools/apart", "");
        std::fs::create_dir_all(root.join("tools/template")).unwrap();
        std::fs::write(
            root.join("tools/template").join(MANIFEST),
            "[package]\nname = \"{{name}}\"\n",
        )
        .unwrap();

        let workspaces =
            CargoWorkspaces::read(&root, manifests(&root), &Environment::of_process()).await;
        let using = |file: &str| -> Vec<String> {
            workspaces
                .using(&root.join(file))
                .iter()
                .map(|workspace| {
                    let directory = workspace.manifest.parent().unwrap();
                    directory.strip_prefix(&root).unwrap().display().to_string()
                })
                .collect()
        };
        assert_eq!(workspaces.iter().count(), 4);
        let path = ("PATH".to_string(), "/nonexistent".to_string());
        let without_cargo = Environment::of_process().with([(&path.0, &path.1)]);
        let unread = CargoWorkspaces::read(&root, manifests(&root), &without_cargo).await;
        assert_eq!(unread.iter().count(), 0);
        assert_eq!(
            using("core/src/lib.rs"),
            ["", "tools/patched", "tools/through"]
        );
        assert_eq!(using("tools/through/src/lib.rs"), ["tools/through"]);
        assert_eq!(using("tools/apart/src/lib.rs"), ["tools/apart"]);
        assert!(using("tools/template/src/lib.rs").is_empty());
    }
}
