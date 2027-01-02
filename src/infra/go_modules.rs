//! The Go modules of a source tree, and which of them use which.
//!
//! A module builds against another's copy in the tree only where a `replace`
//! of its `go.mod` names the directory; without one it builds against a
//! published version. So what may use a module is read off the `go.mod` files.
//! `go mod edit` reads them, and one it cannot read builds nothing.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use futures::StreamExt;
use serde::Deserialize;

use super::environment::Environment;
use super::file_filter::FileFilter;

pub const MANIFEST: &str = "go.mod";

/// Whether `./...` at `root` takes in the package of `file`, as the `go` command reads it.
pub fn is_in_a_package(file: &Path, root: &Path) -> bool {
    let directories = file
        .parent()
        .and_then(|directory| directory.strip_prefix(root).ok());
    directories.is_some_and(|directories| {
        directories.iter().all(|name| {
            !name.as_encoded_bytes().starts_with(b".")
                && !name.as_encoded_bytes().starts_with(b"_")
                && name != "testdata"
                && name != "vendor"
        })
    })
}

/// How many manifests are read at once.
const CONCURRENT_READS: usize = 8;

#[derive(Debug, Default)]
pub struct GoModules(Vec<GoModule>);

#[derive(Debug)]
pub struct GoModule {
    pub directory: PathBuf,
    /// The Go version it asks for, `1.27.5`.
    version: String,
    /// The directories its `replace` directives name.
    replaces: Vec<PathBuf>,
}

/// The `go` command as a language server runs it: with the environment the
/// server was given.
#[derive(Debug, Clone)]
pub struct GoCommand(pub Environment);

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Manifest {
    #[serde(default)]
    go: String,
    #[serde(default)]
    replace: Option<Vec<Replace>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Replace {
    new: Replacement,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Replacement {
    path: String,
    /// Given for another module, and not for a directory.
    version: Option<String>,
}

impl GoCommand {
    /// What `go` prints when run with `args` in `directory`; `None` where it
    /// fails.
    pub async fn run(&self, directory: &Path, args: &[&str]) -> Option<String> {
        let mut command = tokio::process::Command::new("go");
        self.0.give_to(command.as_std_mut());
        let output = command
            .args(args)
            .current_dir(directory)
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .output()
            .await
            .inspect_err(|error| tracing::debug!("Cannot run go: {error}"))
            .ok()?;
        if !output.status.success() {
            tracing::debug!(
                "go {args:?} failed in {}: {}",
                directory.display(),
                String::from_utf8_lossy(&output.stderr)
            );
            return None;
        }
        String::from_utf8(output.stdout).ok()
    }

    /// The same command in the workspace of a `go.work` file.
    pub fn in_workspace(&self, file: &Path) -> Self {
        let file = ("GOWORK".to_string(), file.display().to_string());
        Self(self.0.clone().with([(&file.0, &file.1)]))
    }

    /// The directories of the modules the workspace around `directory` joins;
    /// `None` where no `go.work` is in effect there.
    pub async fn joined_around(&self, directory: &Path) -> Option<BTreeSet<PathBuf>> {
        let file = self.run(directory, &["env", "GOWORK"]).await?;
        if file.trim().is_empty() {
            return None;
        }
        let listed = self.run(directory, &["list", "-m", "-f", "{{.Dir}}"]).await;
        let directories = listed.iter().flat_map(|listed| listed.lines());
        Some(directories.map(|line| canonical(line.into())).collect())
    }
}

impl GoModules {
    /// The modules below `root` that the project does not ignore. A module
    /// alone in the tree is not read: nothing here uses it.
    pub async fn read(root: &Path, go: &GoCommand) -> Self {
        let manifests: Vec<PathBuf> = FileFilter::new(root)
            .discover_files(&["mod"])
            .files
            .into_iter()
            .filter(|file| file.file_name().is_some_and(|name| name == MANIFEST))
            .collect();
        if manifests.len() < 2 {
            return Self::default();
        }
        let read: Vec<Option<GoModule>> = futures::stream::iter(manifests)
            .map(|manifest| read_module(go.clone(), manifest))
            .buffered(CONCURRENT_READS)
            .collect()
            .await;
        Self(read.into_iter().flatten().collect())
    }

    pub fn at(&self, directory: &Path) -> Option<&GoModule> {
        self.0.iter().find(|module| module.directory == directory)
    }

    /// The module `file` belongs to.
    pub fn of(&self, file: &Path) -> Option<&GoModule> {
        let file = canonical(file.to_path_buf());
        self.0
            .iter()
            .filter(|module| file.starts_with(&module.directory))
            .max_by_key(|module| module.directory.components().count())
    }

    /// The other modules that use `module`, directly or through others.
    pub fn using(&self, module: &GoModule) -> Vec<&GoModule> {
        let mut seen = BTreeSet::from([module.directory.as_path()]);
        let mut pending = vec![module.directory.as_path()];
        let mut using = Vec::new();
        while let Some(used) = pending.pop() {
            for user in &self.0 {
                if user.replaces.iter().any(|replaced| replaced == used)
                    && seen.insert(&user.directory)
                {
                    pending.push(&user.directory);
                    using.push(user);
                }
            }
        }
        using
    }
}

impl GoModule {
    /// Whether its dependencies are kept beside it, which a workspace of
    /// several modules does not read.
    pub fn is_vendored(&self) -> bool {
        self.directory.join("vendor/modules.txt").is_file()
    }
}

/// The text of a `go.work` that joins `modules`.
pub fn workspace_of(modules: &[&GoModule]) -> String {
    let numbers = |version: &str| -> Vec<u32> {
        let parts = version.split('.');
        parts.map_while(|part| part.parse().ok()).collect()
    };
    let version = modules
        .iter()
        .map(|module| module.version.as_str())
        .max_by_key(|version| numbers(version))
        .filter(|version| !version.is_empty());
    let mut text = version.map_or(String::new(), |version| format!("go {version}\n"));
    for module in modules {
        let directory = module.directory.display().to_string();
        let directory = directory.replace('\\', "\\\\").replace('"', "\\\"");
        text.push_str(&format!("use \"{directory}\"\n"));
    }
    text
}

async fn read_module(go: GoCommand, manifest: PathBuf) -> Option<GoModule> {
    let directory = manifest.parent()?;
    let printed = go.run(directory, &["mod", "edit", "-json"]).await?;
    let read: Manifest = serde_json::from_str(&printed)
        .inspect_err(|error| tracing::debug!("Cannot read {}: {error}", manifest.display()))
        .ok()?;
    let replaces = read
        .replace
        .into_iter()
        .flatten()
        .filter(|replace| replace.new.version.is_none())
        .map(|replace| canonical(directory.join(replace.new.path)))
        .collect();
    Some(GoModule {
        directory: canonical(directory.to_path_buf()),
        version: read.go,
        replaces,
    })
}

fn canonical(path: PathBuf) -> PathBuf {
    path.canonicalize().unwrap_or(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Go reads an escape of Rust's, as `\\u{301}`, in no string.
    #[test]
    fn a_workspace_names_a_directory_as_go_reads_it() {
        let module = |directory: &str, version: &str| GoModule {
            directory: directory.into(),
            version: version.to_string(),
            replaces: Vec::new(),
        };
        let (accented, quoted) = (module("/De\u{301}v/a b", "1.9"), module("/a\"\\", "1.22.1"));
        assert_eq!(
            workspace_of(&[&accented, &quoted]),
            "go 1.22.1\nuse \"/De\u{301}v/a b\"\nuse \"/a\\\"\\\\\"\n"
        );
    }
}
