//! What git tracks of a tree, asked of the `git` command.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::SystemTime;

/// What would point git at another repository than the one around a tree. A
/// hook sets these, and a daemon keeps the environment it was started in.
const REPOSITORY_ENV: [&str; 4] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
];

/// The files git tracks under a directory, those of its submodules included.
/// Empty where no repository holds the directory.
#[derive(Default)]
pub struct Tracked {
    pub files: Vec<PathBuf>,
    directories: HashSet<PathBuf>,
}

impl Tracked {
    /// What git tracks under `root`, asked again once the index was written.
    pub fn under(root: &Path) -> Arc<Self> {
        type Known = HashMap<PathBuf, (SystemTime, Arc<Tracked>)>;
        static KNOWN: LazyLock<Mutex<Known>> = LazyLock::new(Mutex::default);

        let Some(written) = index_of(root).and_then(|index| last_written(&index)) else {
            return Arc::default();
        };
        let known = || KNOWN.lock().expect("tracked files lock poisoned");
        if let Some((at, tracked)) = known().get(root)
            && *at == written
        {
            return Arc::clone(tracked);
        }
        let tracked = Arc::new(Self::ask(root));
        known().insert(root.to_path_buf(), (written, Arc::clone(&tracked)));
        tracked
    }

    /// Whether git tracks `path` or a file beneath it.
    pub fn holds(&self, path: &Path) -> bool {
        self.directories.contains(path)
            || (self.files)
                .binary_search_by(|file| file.as_path().cmp(path))
                .is_ok()
    }

    fn ask(root: &Path) -> Self {
        let mut git = Command::new("git");
        for name in REPOSITORY_ENV {
            git.env_remove(name);
        }
        let listed = git
            .current_dir(root)
            .args(["ls-files", "-z", "--recurse-submodules"])
            .stdin(Stdio::null())
            .output();
        let said = match listed {
            Ok(output) if output.status.success() => {
                let names = output.stdout.split(|&byte| byte == 0);
                let mut files: Vec<PathBuf> = names
                    .filter(|name| !name.is_empty())
                    .map(|name| root.join(path_from_git(name)))
                    .collect();
                files.sort();
                let mut directories = HashSet::new();
                for file in &files {
                    for above in file.ancestors().skip(1) {
                        if above == root || !directories.insert(above.to_path_buf()) {
                            break;
                        }
                    }
                }
                return Self { files, directories };
            }
            Ok(output) => String::from_utf8_lossy(&output.stderr).trim().to_string(),
            Err(error) => error.to_string(),
        };
        tracing::warn!(
            "git does not say what it tracks under {} ({said}); files it tracks under a hidden \
             or an ignored name are left out",
            root.display()
        );
        Self::default()
    }
}

/// The top directory of the repository around `root`, or of the submodule.
pub fn top_of(root: &Path) -> Option<&Path> {
    root.ancestors().find(|dir| dir.join(".git").exists())
}

/// The index of the repository around `root`, which git writes anew when what
/// it tracks changes.
pub fn index_of(root: &Path) -> Option<PathBuf> {
    let entry = top_of(root)?.join(".git");
    if entry.is_dir() {
        return Some(entry.join("index"));
    }
    // A linked work tree or a submodule, whose directory lies elsewhere.
    let link = std::fs::read_to_string(&entry).ok()?;
    let directory = link.strip_prefix("gitdir: ")?.trim_end();
    Some(entry.with_file_name(directory).join("index"))
}

pub fn last_written(path: &Path) -> Option<SystemTime> {
    path.metadata().and_then(|meta| meta.modified()).ok()
}

/// A path from the bytes git prints for it: exact on Unix, where a file
/// name is any bytes, and decoded as UTF-8 elsewhere, where names are
/// Unicode.
pub fn path_from_git(bytes: &[u8]) -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        PathBuf::from(std::ffi::OsStr::from_bytes(bytes))
    }
    #[cfg(not(unix))]
    {
        PathBuf::from(String::from_utf8_lossy(bytes).into_owned())
    }
}
