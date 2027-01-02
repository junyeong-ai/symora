//! What the sources of a tree, and the packages installed in it, were on disk when the
//! servers were last told of them.
//!
//! A system reports changes late where it is busy and drops those it cannot keep up with,
//! FSEvents now and then without a word, as where a branch is switched. A server told by
//! reports alone goes on answering from before, so these are compared.

use std::collections::{HashMap, HashSet};
use std::fs::Metadata;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use super::protocol::FileChangeType;
use super::watch::{FileChange, PathKind, files_under};
use crate::infra::file_filter::{FileFilter, PolicySources, package_directories};
use crate::infra::in_shares;

pub struct Stamps {
    root: PathBuf,
    rules: FileFilter,
    rules_read: PolicySources,
    /// Of each file, link and directory that the rules keep, and of each package.
    of: HashMap<PathBuf, Stamp>,
    /// The directories that hold packages, those of a scope such as `@acme` among them.
    installed_into: HashSet<PathBuf>,
}

/// What any write to a path leaves different.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stamp {
    is_directory: bool,
    length: u64,
    written: Option<SystemTime>,
    /// The inode, and when it last changed, which no tool sets back.
    #[cfg(unix)]
    inode: (u64, i64, i64),
}

impl Stamp {
    fn of(metadata: &Metadata) -> Self {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Self {
            is_directory: metadata.is_dir(),
            length: metadata.len(),
            written: metadata.modified().ok(),
            #[cfg(unix)]
            inode: (metadata.ino(), metadata.ctime(), metadata.ctime_nsec()),
        }
    }

    fn kind(&self) -> PathKind {
        match self.is_directory {
            true => PathKind::Directory,
            false => PathKind::File,
        }
    }
}

impl Stamps {
    pub fn read(root: &Path) -> Self {
        let rules = FileFilter::new(root);
        let (mut entries, left_out) = rules.entries();
        let mut installed_into = HashSet::new();
        let mut pending: Vec<PathBuf> = left_out
            .iter()
            .flat_map(|directory| package_directories(directory))
            .collect();
        while let Some(directory) = pending.pop() {
            let packages = std::fs::read_dir(&directory).into_iter().flatten();
            for package in packages.flatten() {
                let Ok(metadata) = package.metadata() else {
                    continue;
                };
                let name = package.file_name();
                if metadata.is_dir() && name.as_encoded_bytes().starts_with(b"@") {
                    pending.push(package.path());
                } else if name != "__pycache__" {
                    entries.push((package.path(), metadata));
                }
            }
            entries.extend(
                directory
                    .metadata()
                    .map(|metadata| (directory.clone(), metadata)),
            );
            installed_into.insert(directory);
        }
        Self {
            root: root.to_path_buf(),
            rules_read: rules.sources(),
            of: (entries.into_iter())
                .map(|(path, metadata)| (path, Stamp::of(&metadata)))
                .collect(),
            installed_into,
            rules,
        }
    }

    /// Whether `path`, which may be gone, is none of these: a change to it is known by
    /// its report alone.
    pub fn leave_out(&self, path: &Path) -> bool {
        self.rules.leaves_out(path) && !self.installed_into.contains(path) && !self.is_package(path)
    }

    fn is_package(&self, path: &Path) -> bool {
        let holds = |directory| self.installed_into.contains(directory);
        path.parent().is_some_and(holds) && !holds(path)
    }

    /// Take the sources as they are now, and say what changed. The tree is walked only
    /// where a directory holds other entries than before.
    pub fn compare(&mut self) -> Vec<FileChange> {
        let known: Vec<(&PathBuf, &Stamp)> = self.of.iter().collect();
        let differing = in_shares(&known, |share| {
            let differing = share.filter_map(|(path, known)| {
                let now = path.symlink_metadata().ok();
                let now = now.as_ref().map(Stamp::of);
                (now.as_ref() != Some(*known)).then(|| ((*path).clone(), now))
            });
            differing.collect::<Vec<_>>()
        });
        let differing: Vec<(PathBuf, Option<Stamp>)> = differing.into_iter().flatten().collect();
        let holds_others = |(path, now): &(PathBuf, Option<Stamp>)| {
            self.of[path].is_directory || now.is_none_or(|now| now.is_directory)
        };
        if self.rules_read.stand() && !differing.iter().any(holds_others) {
            let mut changes = Vec::new();
            for (path, now) in differing {
                changes.push(change(&path, FileChangeType::Changed, PathKind::File));
                self.of.extend(now.map(|now| (path, now)));
            }
            return changes;
        }
        let now = Self::read(&self.root);
        let before = std::mem::replace(self, now);
        before.changes_to(self)
    }

    fn changes_to(&self, now: &Self) -> Vec<FileChange> {
        let told = |stamps: &Self, path: &Path| {
            let kind = stamps.of.get(path)?.kind();
            (kind == PathKind::File || stamps.is_package(path)).then_some(kind)
        };
        let mut changes = Vec::new();
        for path in self.of.keys() {
            if let Some(was) = told(self, path)
                && told(now, path) != Some(was)
            {
                changes.push(change(path, FileChangeType::Deleted, was));
            }
        }
        for (path, stamp) in &now.of {
            let Some(kind) = told(now, path).filter(|_| self.of.get(path) != Some(stamp)) else {
                continue;
            };
            let is_new = told(self, path) != Some(kind);
            if is_new {
                changes.push(change(path, FileChangeType::Created, kind));
            }
            let within = match kind {
                PathKind::File => vec![path.clone()],
                _ => files_under(path, &self.root),
            };
            for file in within {
                if kind != PathKind::File {
                    changes.push(change(&file, FileChangeType::Created, PathKind::File));
                }
                // A server that started since may hold the file, and hears that it changed.
                changes.push(change(&file, FileChangeType::Changed, PathKind::File));
            }
        }
        changes
    }
}

fn change(path: &Path, change: FileChangeType, kind: PathKind) -> FileChange {
    FileChange {
        path: path.to_path_buf(),
        change,
        kind,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_changed_is_told_by_what_is_on_disk() {
        let root = tempfile::tempdir().unwrap();
        let at = |name: &str| root.path().join(name);
        let write = |name: &str, text: &str| {
            std::fs::create_dir_all(at(name).parent().unwrap()).unwrap();
            std::fs::write(at(name), text).unwrap();
        };
        write(".gitignore", "out/\nenv/\n");
        write("a.py", "one");
        write("pkg/b.py", "");
        write("pkg/c.py", "");
        write("out/made.py", "");
        write("node_modules/@acme/core/index.js", "");
        write("env/pyvenv.cfg", "");
        write("env/lib/python3.15/site-packages/lib1.py", "");
        std::fs::create_dir(at("empty")).unwrap();
        let mut stamps = Stamps::read(root.path());
        let mut changed = || {
            let changes = stamps.compare().into_iter().map(|change| {
                let path = change.path.strip_prefix(root.path()).unwrap();
                format!("{} {:?}", path.display(), change.change)
            });
            let mut changes: Vec<String> = changes.collect();
            changes.sort();
            changes
        };
        assert!(changed().is_empty());

        // As long as before, and its time set back.
        let written = at("a.py").metadata().unwrap().modified().unwrap();
        write("a.py", "two");
        let file = std::fs::File::options().write(true).open(at("a.py"));
        file.unwrap().set_modified(written).unwrap();
        assert_eq!(changed(), ["a.py Changed"]);

        write("empty/new.py", "");
        write("out/made.py", "again");
        std::fs::remove_file(at("pkg/b.py")).unwrap();
        std::fs::rename(at("pkg/c.py"), at("pkg/d.py")).unwrap();
        assert_eq!(
            changed(),
            [
                "empty/new.py Changed",
                "empty/new.py Created",
                "pkg/b.py Deleted",
                "pkg/c.py Deleted",
                "pkg/d.py Changed",
                "pkg/d.py Created",
            ]
        );

        write("node_modules/@acme/core/index.js", "again");
        write("node_modules/@acme/price/index.js", "");
        write("env/lib/python3.15/site-packages/lib1.py", "again");
        std::fs::remove_dir_all(at("node_modules/@acme/core")).unwrap();
        assert_eq!(
            changed(),
            [
                "env/lib/python3.15/site-packages/lib1.py Changed",
                "node_modules/@acme/core Deleted",
                "node_modules/@acme/price Created",
                "node_modules/@acme/price/index.js Changed",
                "node_modules/@acme/price/index.js Created",
            ]
        );

        write(".gitignore", "env/\npkg/\n");
        assert_eq!(
            changed(),
            [
                "out/made.py Changed",
                "out/made.py Created",
                "pkg/d.py Deleted",
            ]
        );
        assert!(changed().is_empty());
    }
}
