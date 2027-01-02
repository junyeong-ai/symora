//! The project's file-ignore policy — the single authority for "does symora read
//! this path?".
//!
//! One predicate, [`FileFilter::is_ignored`], answers that question with full
//! per-directory `.gitignore` semantics (a nested `.gitignore` constrains only
//! its own subtree, exactly as git, ripgrep, and fd resolve it). Discovery does
//! not re-derive the policy: [`FileFilter::discover_files`] drives an
//! [`ignore::WalkBuilder`] as a pure traversal engine and delegates every
//! keep/prune decision back to the same `is_ignored`. Walk and single-path query
//! therefore cannot disagree — they are the same code (invariant 3).
//!
//! ## What counts as the policy
//!
//! What git tracks is source, whatever its name and whatever an ignore file
//! says, as it is to git. The rest is judged by what the project commits, so an
//! answer is reproducible across machines and CI:
//!
//! - the per-directory `.gitignore` tree (root and nested), resolved with real
//!   git precedence — a deeper file overrides a shallower one, `!` re-includes;
//! - a hidden name, unless the search names a path, which brings in the hidden
//!   ones within it;
//! - where packages are installed ([`INSTALLED_INTO`]);
//! - a built-in default set ([`DEFAULT_IGNORE_PATTERNS`]: `target`, `build`, …)
//!   applied ONLY when the project ships no root `.gitignore`, which is trusted to
//!   declare its own ignores. Such a name may be one the project chose, so one file
//!   git tracks in a directory has the rest of it read too, where a hidden or an
//!   ignored directory is read only as far as git tracks it.
//!
//! Left out even where git tracks it: what `.symora/ignore` names, for
//! symora-only exclusions; a tool's own hidden directory, one of the default
//! set (`.yarn` holds the bundled release a repository commits); and the
//! `.git` and `.symora` metadata.
//!
//! Machine-local git state — the global `core.excludesFile` and
//! `.git/info/exclude` — is deliberately NOT consulted: it would make an answer
//! depend on per-user, per-clone configuration that is never committed.

use std::collections::HashMap;
use std::fs::Metadata;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::SystemTime;

use ignore::gitignore::{Gitignore, GitignoreBuilder};
use ignore::{DirEntry, Match, WalkBuilder, WalkState};

use super::git::{self, Tracked, last_written};
use crate::models::symbol::Language;

/// Whether what `path` holds is written for a reader and no program.
pub fn is_document(path: &Path) -> bool {
    has_extension(path, &["md", "markdown", "mdx", "rst", "adoc", "txt"])
}

/// The most that a file which is no source holds: one of more is data.
const MAX_TEXT_BYTES: u64 = 1024 * 1024;

/// Whether a program may read what it is to run from `path`: settings, those written for
/// a shell or a deployment among them, and neither a document nor data. What `a.b` is in
/// the source of another language is of that.
pub fn is_read_by_programs(path: &Path) -> bool {
    let is_settings = matches!(
        Language::from_path(path),
        Language::Unknown
            | Language::Yaml
            | Language::Toml
            | Language::Json
            | Language::Terraform
            | Language::Nix
            | Language::Bash
            | Language::PowerShell
    );
    let is_data = || std::fs::metadata(path).is_ok_and(|file| file.len() > MAX_TEXT_BYTES);
    is_settings && !is_document(path) && !is_data()
}

/// Whether `path`'s extension is one of `extensions`, read without case the
/// way [`Language::from_extension`](crate::models::symbol::Language::from_extension)
/// reads one: `analysis.R` is an R file and `Widget.C` a C++ one.
pub fn has_extension(path: &Path, extensions: &[&str]) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            extensions
                .iter()
                .any(|listed| listed.eq_ignore_ascii_case(extension))
        })
}

/// What a walk of the tree found, and what it could not see.
///
/// A bare file list cannot distinguish "no such file" from "a directory that
/// would not open", and an answer built on one, which publishes its match count
/// as exact, is wrong in the second case. Pairing the two makes the difference
/// impossible to drop by accident.
#[derive(Default)]
pub struct Discovery {
    pub files: Vec<PathBuf>,
    /// Tree entries the walk could not read: a directory it could not enter
    /// or a file whose metadata it could not stat. Not a count of files —
    /// one unreadable directory hides everything beneath it.
    ///
    /// Paths rather than a tally, because an answer scoped to part of the
    /// tree has to ask whether the failure was in ITS part: a count alone
    /// makes a directory read as incomplete because an unrelated one would
    /// not open. A failure the walker could not place is recorded at the
    /// root, so it qualifies every scope rather than none.
    pub unreadable: Vec<PathBuf>,
}

/// The project's ignore policy, cheap to clone (a shared, lazily-populated
/// matcher cache behind an [`Arc`]).
///
/// A `FileFilter` is a **point-in-time snapshot** of the ignore policy. What it
/// reads from disk is cached for the instance's life and never re-checked: at
/// construction ([`FileFilter::new`]) it captures `.symora/ignore` and whether a
/// root `.gitignore` exists; every `.gitignore`'s *contents* — root and nested
/// alike — and what git tracks are read on first access and then cached. This
/// is correct for the way it is used — built per operation (a discovery, a
/// refresh batch, an exclude projection) and dropped — and mirrors how ripgrep
/// resolves its ignore state once per run. Adding or editing an ignore-source
/// file underneath a live instance is not observed; rebuild with
/// [`FileFilter::new`] after the tree's ignore files change. (Ordinary source
/// files appearing or disappearing *are* handled correctly — only the ignore
/// sources themselves are snapshotted.)
#[derive(Clone)]
pub struct FileFilter {
    inner: Arc<Policy>,
}

/// What a [`FileFilter`] judged by, to tell later whether it would judge alike.
pub struct PolicySources {
    root: PathBuf,
    /// The ignore files, each with when it was last written: `None` for one that
    /// is not there, or was written while the policy was read.
    ignore_files: Vec<(PathBuf, Option<SystemTime>)>,
    index: Option<(PathBuf, Option<SystemTime>)>,
    /// [`FileFilter::kept_files`].
    kept: Vec<PathBuf>,
}

impl PolicySources {
    /// Whether none was written since, nor a repository made around the root. A
    /// nested `.gitignore` that was not there is not noticed: short of a
    /// negation, it leaves out more.
    pub fn stand(&self) -> bool {
        let index = git::index_of(&self.root).map(|index| {
            let at = last_written(&index);
            (index, at)
        });
        index == self.index && self.ignore_files.iter().all(stands)
    }

    /// Whether these judge as `now` does, which was read since: git writes its
    /// index for every commit, and few change what is read. If so, `now` is what
    /// the index is compared with from here on.
    pub fn judge_as(&mut self, now: Self) -> bool {
        let alike = self.ignore_files.iter().all(stands) && self.kept == now.kept;
        if alike {
            self.index = now.index;
        }
        alike
    }
}

fn stands((file, written): &(PathBuf, Option<SystemTime>)) -> bool {
    last_written(file) == *written
}

/// The matchers and per-directory cache backing [`FileFilter`]. Shared by every
/// clone so the `.gitignore` of a directory is parsed at most once per process,
/// whether the query came from the walk or a single-path check.
struct Policy {
    root: PathBuf,
    created: SystemTime,
    explicit_paths: Option<Vec<PathBuf>>,
    /// `.symora/ignore`, rooted at the project root (a root-anchored source).
    symora_ignore: Option<Gitignore>,
    /// Whether the built-in [`DEFAULT_IGNORE_PATTERNS`] apply — true exactly when
    /// the project ships no root `.gitignore`.
    apply_defaults: bool,
    /// Git is asked once a path is met that something else leaves out.
    tracked: OnceLock<Arc<Tracked>>,
    /// `dir -> compiled .gitignore for that dir` (None = the dir has none),
    /// populated lazily so each directory's file is parsed at most once. The
    /// root `.gitignore` is just another entry, keyed by the root path.
    gitignore_cache: Mutex<HashMap<PathBuf, Option<Arc<Gitignore>>>>,
    /// `directory -> what its name and its ancestors' rules say of it` (see
    /// [`Policy::verdict`]). The top-down walk re-derives every ancestor
    /// directory of every file, so memoizing them collapses discovery from
    /// O(depth²) to ~O(depth) per entry on deep trees — a directory's verdict is
    /// computed once and reused by all its descendants. Only directories are
    /// stored: a file is a leaf, computed once, and never re-queried as an
    /// ancestor. Caching solely directory (`is_dir == true`) verdicts also keeps
    /// the key sound — the verdict depends on `is_dir` (a `build/` rule matches
    /// only directories), so a file query never reads a same-named directory's
    /// answer. Keyed by path alone, which allows borrow-based, allocation-free
    /// lookups.
    verdict_cache: Mutex<HashMap<PathBuf, Verdict>>,
}

/// What the name of a path element and the ignore files say of it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Verdict {
    Read,
    LeftOut,
    /// Left out, but for what git tracks.
    UnlessTracked,
    /// Left out by a default name, which is wrong of a directory git tracks
    /// anything in.
    ByDefaultName,
}

#[derive(PartialEq, Eq)]
enum Judged {
    Read,
    /// Read only because git tracks it.
    Kept,
    LeftOut,
}

impl FileFilter {
    /// Build the ignore policy for `root` — a point-in-time snapshot of the
    /// tree's ignore-source files (see the type doc); rebuild after they change.
    pub fn new(root: impl AsRef<Path>) -> Self {
        Self::scoped(root.as_ref(), None)
    }

    /// The policy confined to `paths`, hidden ones among them included.
    pub fn for_paths(root: &Path, paths: Vec<PathBuf>) -> Self {
        Self::scoped(root, Some(paths))
    }

    fn scoped(root: &Path, explicit_paths: Option<Vec<PathBuf>>) -> Self {
        let created = SystemTime::now();
        let root = root.to_path_buf();
        let symora_ignore = load_symora_ignore(&root);
        let apply_defaults = !root.join(".gitignore").is_file();
        Self {
            inner: Arc::new(Policy {
                root,
                created,
                explicit_paths,
                symora_ignore,
                apply_defaults,
                tracked: OnceLock::new(),
                gitignore_cache: Mutex::new(HashMap::new()),
                verdict_cache: Mutex::new(HashMap::new()),
            }),
        }
    }

    pub fn root(&self) -> &Path {
        &self.inner.root
    }

    /// What the answers so far were judged by.
    pub fn sources(&self) -> PolicySources {
        let policy = &self.inner;
        let kept = self.kept_files();
        let written = |file: PathBuf| {
            let at = last_written(&file).filter(|at| *at < policy.created);
            (file, at)
        };
        let nested = policy.gitignore_cache.lock().unwrap();
        let nested = (nested.iter())
            .filter(|(dir, rules)| rules.is_some() && **dir != policy.root)
            .map(|(dir, _)| dir.join(".gitignore"));
        PolicySources {
            root: policy.root.clone(),
            ignore_files: [".gitignore", ".symora/ignore"]
                .map(|name| policy.root.join(name))
                .into_iter()
                .chain(nested)
                .map(written)
                .collect(),
            index: git::index_of(&policy.root).map(written),
            kept,
        }
    }

    /// The files that are read only because git tracks them.
    pub fn kept_files(&self) -> Vec<PathBuf> {
        let policy = &self.inner;
        (policy.tracked().files.iter())
            .filter(|file| policy.judge(file, false) == Judged::Kept)
            .cloned()
            .collect()
    }

    /// Whether `path` is excluded by the policy. Stats the path to learn whether
    /// it is a directory (a `build/` rule matches directories only); a path that
    /// does not exist on disk is judged as a file. Discovery never relies on this
    /// stat — its walk threads the type the directory iterator already knows
    /// straight to the shared predicate, so the two never diverge for a real
    /// entry.
    pub fn is_ignored(&self, path: &Path) -> bool {
        self.inner.is_ignored(path, path.is_dir())
    }

    /// [`Self::is_ignored`] of a path that may be gone, which then was either kind.
    pub fn leaves_out(&self, path: &Path) -> bool {
        self.inner.is_ignored(path, false) || self.inner.is_ignored(path, true)
    }

    /// Every file under the root the policy keeps, sorted. With a non-empty
    /// `extensions` list only those extensions are returned; an empty list keeps
    /// every kept file regardless of extension.
    ///
    /// The `ignore` crate is used purely to traverse and prune — all of its own
    /// ignore handling is off, and `filter_entry` routes each entry through
    /// [`Self::is_ignored`], so an ignored directory is pruned (never descended)
    /// and the walk and the predicate stay identical by construction.
    ///
    /// Directories are opened from several threads: each open can wait far
    /// longer than it computes, on a busy machine or behind a security agent
    /// that inspects it, and one thread would wait for them in turn.
    pub fn discover_files(&self, extensions: &[&str]) -> Discovery {
        let found = Mutex::new(Discovery::default());
        self.walk(&Arc::default(), |entry| match entry {
            Ok(entry) => {
                let is_file = entry.file_type().is_some_and(|t| t.is_file());
                if is_file && (extensions.is_empty() || has_extension(entry.path(), extensions)) {
                    found.lock().unwrap().files.push(entry.into_path());
                }
            }
            Err(e) => {
                tracing::debug!("Skipping unreadable tree entry: {e}");
                // An entry that went away while the walk was running holds
                // nothing the answer can be short of — the same line every
                // surface that reads files draws.
                if e.io_error().is_none_or(crate::infra::hides_content) {
                    let path = walk_error_path(&e).unwrap_or_else(|| self.inner.root.clone());
                    found.lock().unwrap().unreadable.push(path);
                }
            }
        });
        let mut found = found.into_inner().unwrap();
        // Threads finish in any order, and explicit paths can overlap.
        for paths in [&mut found.files, &mut found.unreadable] {
            paths.sort();
            paths.dedup();
        }
        found
    }

    /// Every file, link and directory the policy keeps, each with what the disk says of
    /// it, and the directories it leaves out of those, in no order.
    pub fn entries(&self) -> (Vec<(PathBuf, Metadata)>, Vec<PathBuf>) {
        let kept = Mutex::new(Vec::new());
        let left_out = Arc::default();
        self.walk(&left_out, |entry| {
            let Ok(entry) = entry else { return };
            if let Ok(metadata) = entry.metadata() {
                kept.lock().unwrap().push((entry.into_path(), metadata));
            }
        });
        let left_out = std::mem::take(&mut *left_out.lock().unwrap());
        (kept.into_inner().unwrap(), left_out)
    }

    /// Visit the tree with the policy as the only filter, in no order, and add to
    /// `left_out` the directories that are not entered.
    fn walk(
        &self,
        left_out: &Arc<Mutex<Vec<PathBuf>>>,
        visit: impl Fn(Result<DirEntry, ignore::Error>) + Sync,
    ) {
        let policy = self.inner.clone();
        let left_out = Arc::clone(left_out);
        let roots = self
            .inner
            .explicit_paths
            .as_deref()
            .unwrap_or_else(|| std::slice::from_ref(&self.inner.root));
        let Some(first) = roots.first() else {
            return;
        };
        let mut builder = WalkBuilder::new(first);
        for root in &roots[1..] {
            builder.add(root);
        }
        let walker = builder
            // The crate is a traversal engine only: disable every built-in
            // filter (hidden, .ignore, all git ignore sources, parents) so the
            // policy is decided in exactly one place — `is_ignored`, via
            // `filter_entry`. An ignored directory returns false and is pruned,
            // never descended, matching git's "don't walk an ignored tree".
            .standard_filters(false)
            .filter_entry(move |entry| {
                let is_dir = entry.file_type().is_some_and(|t| t.is_dir());
                let is_ignored = policy.is_ignored(entry.path(), is_dir);
                if is_ignored && is_dir {
                    left_out.lock().unwrap().push(entry.path().to_path_buf());
                }
                !is_ignored
            })
            .build_parallel();

        walker.run(|| {
            Box::new(|entry| {
                visit(entry);
                WalkState::Continue
            })
        });
    }

    /// Whether the built-in defaults are suppressed because the project declares
    /// its own ignores — i.e. a root `.gitignore` is present. The LSP-exclude
    /// projection gates its default-directory tier on this exactly as
    /// [`Self::is_ignored`] does.
    pub(crate) fn has_gitignore(&self) -> bool {
        !self.inner.apply_defaults
    }

    /// Whether a directory of this NAME is ignored wherever it sits — by a
    /// tree-wide rule (an unanchored `build/` in the root `.gitignore` /
    /// `.symora/ignore`, or a built-in default), from which a negation or what
    /// git tracks may still keep one — as opposed to only at a
    /// specific path (an anchored `/build/`, or a rule in a *nested* `.gitignore`
    /// that binds only its own subtree).
    ///
    /// The LSP-exclude projection uses this to know whether `**/<name>` matches
    /// the same set [`Self::is_ignored`] does (`true` → the glob is exact;
    /// `false` → the ignore is local and must project to an exact path, or the
    /// server would over-exclude a same-named directory that is still
    /// walked). Only root-anchored sources are consulted, so a `src/` rule
    /// living in a nested `pkg/.gitignore` never makes `src` look ignored
    /// everywhere.
    pub(crate) fn dir_name_ignored_anywhere(&self, name: &str) -> bool {
        self.inner.dir_name_ignored_anywhere(name)
    }
}

impl Policy {
    fn is_ignored(&self, path: &Path, is_dir: bool) -> bool {
        self.judge(path, is_dir) == Judged::LeftOut
    }

    fn judge(&self, path: &Path, is_dir: bool) -> Judged {
        let Ok(rel) = path.strip_prefix(&self.root) else {
            return Judged::Read; // outside the project — not ours to judge
        };
        if rel.as_os_str().is_empty() {
            return Judged::Read; // the root itself
        }

        if rel
            .components()
            .any(|component| matches!(component.as_os_str().to_str(), Some(".git" | ".symora")))
        {
            return Judged::LeftOut;
        }

        // Walk the path's elements from the shallowest down to the leaf. The
        // first one left out decides, so an ignored ANCESTOR directory excludes
        // the whole path — and a `.gitignore` *inside* that ignored directory is
        // never consulted. This is git's rule that a parent's exclusion cannot be
        // undone by a negation deeper in the tree, and it is what keeps this
        // predicate identical to `discover_files`, which prunes the ignored
        // ancestor before it ever descends to read the nested file.
        let components: Vec<Component<'_>> = rel.components().collect();
        let last = components.len().saturating_sub(1);
        let mut element = self.root.clone();
        let mut judged = Judged::Read;
        let mut only_tracked = false;
        for (depth, component) in components.iter().enumerate() {
            element.push(component);
            match self.verdict(&element, depth < last || is_dir) {
                Verdict::LeftOut => return Judged::LeftOut,
                Verdict::Read if !only_tracked => continue,
                _ if !self.tracked().holds(&element) => return Judged::LeftOut,
                Verdict::UnlessTracked => only_tracked = true,
                Verdict::Read | Verdict::ByDefaultName => {}
            }
            judged = Judged::Kept;
        }
        judged
    }

    fn tracked(&self) -> &Tracked {
        self.tracked.get_or_init(|| Tracked::under(&self.root))
    }

    /// [`Self::verdict_of`], with directory verdicts memoized so a directory's
    /// answer is reused by every descendant the top-down walk later visits.
    fn verdict(&self, element: &Path, is_dir: bool) -> Verdict {
        // Files bypass the cache. They are leaves — never re-queried as an
        // ancestor — so caching them buys nothing, and skipping them keeps every
        // stored verdict an `is_dir == true` answer. That is what makes the
        // path-only key sound: a file query (`is_dir == false`) can never read a
        // same-named directory's verdict, and the two genuinely differ for a
        // directory-only rule like `build/`.
        if !is_dir {
            return self.verdict_of(element, false);
        }
        if let Some(&cached) = self.verdict_cache.lock().unwrap().get(element) {
            return cached;
        }
        let verdict = self.verdict_of(element, true);
        self.verdict_cache
            .lock()
            .unwrap()
            .insert(element.to_path_buf(), verdict);
        verdict
    }

    /// What is said of a single path element: by `.symora/ignore`, its being
    /// hidden, the `.gitignore` files of its ancestor directories (deepest first
    /// — a deeper file overrides a shallower one and a `!` re-includes), then the
    /// built-in defaults. Parent directories are handled by the caller's top-down
    /// walk, so each source is matched against this element exactly, never its
    /// parents.
    fn verdict_of(&self, element: &Path, is_dir: bool) -> Verdict {
        let name = (element.file_name())
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        let symora = match &self.symora_ignore {
            Some(rules) => rules.matched(element, is_dir),
            None => Match::None,
        };
        if symora.is_ignore() {
            return Verdict::LeftOut;
        }
        if self.explicit_paths.is_none()
            && element
                .components()
                .next_back()
                .is_some_and(is_hidden_component)
        {
            return match matches_default_pattern(name) {
                true => Verdict::LeftOut,
                false => Verdict::UnlessTracked,
            };
        }
        for dir in self.ancestor_dirs(element) {
            if let Some(gitignore) = self.dir_gitignore(dir) {
                match gitignore.matched(element, is_dir) {
                    Match::Ignore(_) => return Verdict::UnlessTracked,
                    Match::Whitelist(_) => return Verdict::Read,
                    Match::None => {}
                }
            }
        }
        match self.is_left_out_by_name(name) && !symora.is_whitelist() {
            true => Verdict::ByDefaultName,
            false => Verdict::Read,
        }
    }

    fn is_left_out_by_name(&self, name: &str) -> bool {
        INSTALLED_INTO.contains(&name) || self.apply_defaults && matches_default_pattern(name)
    }

    fn dir_name_ignored_anywhere(&self, name: &str) -> bool {
        // Probe the name nested under a synthetic, never-ignored parent: a
        // tree-wide rule (`build/`, no slash) still matches the relocated probe;
        // an anchored rule (`/build/`) does not, because the probe's first
        // component is the synthetic anchor, not `build`.
        let probe = Path::new("__symora_anchor_probe__").join(name);
        let probes_ignored =
            |gitignore: &Gitignore| matches!(gitignore.matched(&probe, true), Match::Ignore(_));
        if self
            .dir_gitignore(&self.root)
            .is_some_and(|g| probes_ignored(&g))
        {
            return true;
        }
        if self.symora_ignore.as_ref().is_some_and(probes_ignored) {
            return true;
        }
        self.is_left_out_by_name(name)
    }

    /// The directories from `path`'s parent up to and including the root, deepest
    /// first — the chain whose `.gitignore`s govern `path`. A directory's own
    /// `.gitignore` never decides its own fate, only its parent's does, so the
    /// chain starts at the parent.
    fn ancestor_dirs<'a>(&self, path: &'a Path) -> Vec<&'a Path> {
        let mut dirs = Vec::new();
        let mut current = path.parent();
        while let Some(dir) = current {
            if !dir.starts_with(&self.root) {
                break; // above the root
            }
            dirs.push(dir);
            if dir == self.root {
                break;
            }
            current = dir.parent();
        }
        dirs
    }

    /// The compiled `.gitignore` for `dir`, parsed once and cached. `None` when
    /// the directory has no `.gitignore`.
    fn dir_gitignore(&self, dir: &Path) -> Option<Arc<Gitignore>> {
        if let Some(cached) = self.gitignore_cache.lock().unwrap().get(dir) {
            return cached.clone();
        }
        // Parse outside the lock — never hold it across file I/O.
        let built = load_dir_gitignore(dir);
        self.gitignore_cache
            .lock()
            .unwrap()
            .insert(dir.to_path_buf(), built.clone());
        built
    }
}

/// Build the matcher for `.symora/ignore`, rooted at the project root so its
/// patterns are anchored there (a single root-level ignore file, not nested).
fn load_symora_ignore(root: &Path) -> Option<Gitignore> {
    let path = root.join(".symora").join("ignore");
    if !path.is_file() {
        return None;
    }
    let mut builder = GitignoreBuilder::new(root);
    if let Some(err) = builder.add(&path) {
        tracing::warn!("Failed to parse {}: {err}", path.display());
    }
    builder.build().ok()
}

/// Build the matcher for `dir/.gitignore`, rooted at `dir` so its patterns bind
/// `dir`'s subtree — the per-directory anchoring git applies.
fn load_dir_gitignore(dir: &Path) -> Option<Arc<Gitignore>> {
    let path = dir.join(".gitignore");
    if !path.is_file() {
        return None;
    }
    let mut builder = GitignoreBuilder::new(dir);
    if let Some(err) = builder.add(&path) {
        tracing::warn!("Failed to parse {}: {err}", path.display());
    }
    builder.build().ok().map(Arc::new)
}

fn is_hidden_component(component: Component<'_>) -> bool {
    matches!(component, Component::Normal(n) if n.to_str().is_some_and(|s| s.starts_with('.')))
}

/// Whether a single path *component* name matches the default ignore set. A
/// directory/file-name matcher, not a full-path substring matcher — callers
/// apply it per component so a file named `targets.rs` is not caught by `target`.
fn matches_default_pattern(name: &str) -> bool {
    DEFAULT_IGNORE_PATTERNS.iter().any(|p| {
        if let Some(suffix) = p.strip_prefix('*') {
            name.ends_with(suffix)
        } else {
            name == *p
        }
    })
}

/// The directories in `directory`, or itself, that packages are installed into: those
/// of a virtual environment lie in the `lib` of each Python it is for.
pub(crate) fn package_directories(directory: &Path) -> Vec<PathBuf> {
    let name = directory.file_name().unwrap_or_default();
    if INSTALLED_INTO.iter().any(|installed| name == *installed) {
        return vec![directory.to_path_buf()];
    }
    if !directory.join("pyvenv.cfg").is_file() {
        return Vec::new();
    }
    let of_windows = directory.join("Lib/site-packages");
    let pythons = std::fs::read_dir(directory.join("lib"))
        .into_iter()
        .flatten();
    (pythons.flatten())
        .map(|python| python.path().join("site-packages"))
        .chain([of_windows])
        .filter(|installed| installed.is_dir())
        .collect()
}

/// Where Node and Python look for what is installed. A virtual environment need not be
/// named by any `.gitignore`, and what it holds is never the project's source.
pub(crate) const INSTALLED_INTO: [&str; 3] = ["node_modules", "site-packages", "dist-packages"];

pub(crate) const DEFAULT_IGNORE_PATTERNS: &[&str] = &[
    // Dependencies
    "vendor",
    ".venv",
    "venv",
    "env",
    "__pycache__",
    ".pnp",
    ".pnp.cjs",
    ".pnp.loader.mjs",
    ".yarn",
    // Build outputs
    "target",
    "dist",
    "build",
    "out",
    ".next",
    ".nuxt",
    ".output",
    "coverage",
    // Gradle/Maven
    ".gradle",
    ".m2",
    "gradle-wrapper.jar",
    // Cache directories
    ".cache",
    ".parcel-cache",
    ".turbo",
    ".eslintcache",
    ".prettiercache",
    // Generated code
    "generated",
    "gen",
    ".generated",
    // Test artifacts
    ".pytest_cache",
    ".tox",
    "htmlcov",
    // Logs
    "logs",
    "*.log",
    // Temporary
    "tmp",
    "temp",
];

/// The path a walk error is about, when the walker could place it.
///
/// `ignore` wraps its errors — `WithDepth` and `WithLineNumber` around a
/// `WithPath`, in either order — so only unwrapping the outermost layer finds
/// a path on some errors and not others. A failure that names no path at all
/// is the caller's to place, and it places it at the root, where it qualifies
/// every scope rather than none.
fn walk_error_path(error: &ignore::Error) -> Option<std::path::PathBuf> {
    match error {
        ignore::Error::WithPath { path, .. } => Some(path.clone()),
        ignore::Error::WithDepth { err, .. } | ignore::Error::WithLineNumber { err, .. } => {
            walk_error_path(err)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    fn touch(path: &Path) {
        write(path, "");
    }

    fn write(path: &Path, contents: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, contents).unwrap();
    }

    fn git(root: &Path, args: &[&str]) {
        let status = std::process::Command::new("git")
            .current_dir(root)
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }

    #[test]
    fn root_gitignore_excludes_named_directory() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        fs::write(root.join(".gitignore"), "*.log\ntarget/\n").unwrap();
        touch(&root.join("main.rs"));
        touch(&root.join("debug.log"));
        fs::create_dir(root.join("target")).unwrap();
        touch(&root.join("target/app"));

        let filter = FileFilter::new(root);
        assert!(!filter.is_ignored(&root.join("main.rs")));
        assert!(filter.is_ignored(&root.join("debug.log")));
        assert!(filter.is_ignored(&root.join("target")));
        assert!(filter.is_ignored(&root.join("target/app")));
    }

    #[test]
    fn nested_gitignore_binds_only_its_own_subtree() {
        // The regression that started this: an unanchored `src/` in a NESTED
        // .gitignore must ignore only that package's src/, never every src/ in
        // the repo. fd/git scope it to the nested dir; the policy must too.
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        fs::write(root.join(".gitignore"), "node_modules/\n").unwrap();
        write(&root.join("packages/tokens/.gitignore"), "src/\n");
        touch(&root.join("packages/tokens/src/generated.ts"));
        touch(&root.join("apps/web/src/index.ts"));

        let filter = FileFilter::new(root);
        assert!(
            filter.is_ignored(&root.join("packages/tokens/src/generated.ts")),
            "the nested rule must ignore its own src/"
        );
        assert!(
            !filter.is_ignored(&root.join("apps/web/src/index.ts")),
            "a same-named src/ elsewhere must stay indexed"
        );

        let discovered = filter.discover_files(&["ts"]).files;
        assert!(
            discovered
                .iter()
                .any(|p| p.ends_with("apps/web/src/index.ts"))
        );
        assert!(
            !discovered
                .iter()
                .any(|p| p.ends_with("packages/tokens/src/generated.ts"))
        );
    }

    #[test]
    fn deeper_negation_reincludes() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        fs::write(root.join(".gitignore"), "build/\n").unwrap();
        write(&root.join("src/.gitignore"), "!build/\n");
        touch(&root.join("build/out.js"));
        touch(&root.join("src/build/keep.js"));

        let filter = FileFilter::new(root);
        assert!(filter.is_ignored(&root.join("build")));
        assert!(!filter.is_ignored(&root.join("src/build")));
        assert!(!filter.is_ignored(&root.join("src/build/keep.js")));
    }

    #[test]
    fn ignored_parent_cannot_be_reincluded_from_within() {
        // git rule: once a directory is excluded, a `!` negation in a
        // `.gitignore` *inside* it has no effect — and the walk never even
        // descends to read that nested file. The single-path query MUST agree
        // with the walk: both treat `foo/bar.rs` as excluded.
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        fs::write(root.join(".gitignore"), "foo/\n").unwrap();
        write(&root.join("foo/.gitignore"), "!bar.rs\n");
        touch(&root.join("foo/bar.rs"));
        touch(&root.join("keep.rs"));

        let filter = FileFilter::new(root);
        assert!(
            filter.is_ignored(&root.join("foo/bar.rs")),
            "an ignored parent excludes its contents; the nested !bar.rs is inert"
        );
        assert!(filter.is_ignored(&root.join("foo")));

        let discovered = filter.discover_files(&["rs"]).files;
        assert!(discovered.iter().any(|p| p.ends_with("keep.rs")));
        assert!(
            !discovered.iter().any(|p| p.ends_with("bar.rs")),
            "discover_files and is_ignored must agree — single authority"
        );
    }

    #[test]
    fn root_negation_under_ignored_dir_is_inert() {
        // `a/` then `!a/b/` at the root: git keeps `a/` (and all of it) ignored —
        // the negation of a path under an excluded directory does not re-include.
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        fs::write(root.join(".gitignore"), "a/\n!a/b/\n").unwrap();
        touch(&root.join("a/b/c.rs"));

        let filter = FileFilter::new(root);
        assert!(filter.is_ignored(&root.join("a")));
        assert!(filter.is_ignored(&root.join("a/b")));
        assert!(filter.is_ignored(&root.join("a/b/c.rs")));
    }

    #[test]
    fn dir_only_rule_survives_a_path_materializing() {
        // A directory-only rule (`build/`) matches a directory but not a
        // non-directory of the same name, so the verdict depends on `is_dir`.
        // Querying the path before it exists (stat → not a directory) must never
        // poison the answer the walk needs once the directory is real — the memo
        // must not share a slot between a file query and a directory query.
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        fs::write(root.join(".gitignore"), "build/\n").unwrap();
        let filter = FileFilter::new(root);

        // `build` does not exist yet → judged as a file → the dir-only rule misses.
        assert!(!filter.is_ignored(&root.join("build")));

        // It materializes as a directory; the SAME instance must now ignore it
        // and its contents, with no stale verdict carried over from the query above.
        fs::create_dir(root.join("build")).unwrap();
        touch(&root.join("build/out.o"));
        assert!(
            filter.is_ignored(&root.join("build")),
            "a dir-only rule must match once the directory exists"
        );
        assert!(filter.is_ignored(&root.join("build/out.o")));
    }

    #[test]
    fn symora_ignore_is_honored() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        fs::create_dir(root.join(".symora")).unwrap();
        fs::write(root.join(".symora/ignore"), "*.test.rs\n").unwrap();
        touch(&root.join("main.rs"));
        touch(&root.join("main.test.rs"));

        let filter = FileFilter::new(root);
        assert!(!filter.is_ignored(&root.join("main.rs")));
        assert!(filter.is_ignored(&root.join("main.test.rs")));
    }

    #[test]
    fn defaults_apply_only_without_a_root_gitignore() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        let installed = [
            root.join("node_modules/pkg/index.js"),
            root.join("env/lib/python3.15/site-packages/pkg.py"),
        ];
        for file in installed.iter().chain([&root.join("build/made.rs")]) {
            touch(file);
        }
        touch(&root.join("main.rs"));

        let filter = FileFilter::new(root);
        assert!(filter.is_ignored(&root.join("build")));
        assert!(!filter.is_ignored(&root.join("main.rs")));
        assert!(!filter.has_gitignore());

        // The project's own policy is authoritative, which need not say that what
        // is installed is not its source.
        fs::write(root.join(".gitignore"), "secrets/\n").unwrap();
        let filter = FileFilter::new(root);
        assert!(!filter.is_ignored(&root.join("build")));
        assert!(filter.has_gitignore());
        assert!(installed.iter().all(|file| filter.is_ignored(file)));
    }

    /// What is read of the code in `files` under a root git holds, whose own
    /// repository lies above it. Those before `|` are tracked.
    fn read_of(files: &str) -> Vec<String> {
        let temp = TempDir::new().unwrap();
        let root = temp.path().join("service");
        let (tracked, others) = files.split_once('|').unwrap();
        let write_all = |files: &str| {
            for file in files.split_whitespace() {
                let (name, text) = file.split_once('=').unwrap_or((file, ""));
                write(&root.join(name), &text.replace(',', "\n"));
            }
        };
        write_all(tracked);
        git(temp.path(), &["init", "-q"]);
        git(temp.path(), &["add", "-Af"]);
        write_all(others);
        let read = FileFilter::new(&root).discover_files(&["py"]).files;
        (read.iter())
            .map(|file| file.strip_prefix(&root).unwrap().display().to_string())
            .collect()
    }

    #[test]
    fn what_git_tracks_is_read_under_any_name() {
        // A default name is a guess, and one tracked file shows it wrong.
        assert_eq!(
            read_of("src/build/a.py | src/build/b.py src/build/tmp/c.py build/d.py"),
            ["src/build/a.py", "src/build/b.py"]
        );
        // An ignore file is no guess, nor is it one that a hidden directory can
        // hold an environment or another work tree.
        assert_eq!(
            read_of(".gitignore=lib/,!.venv/ web/lib/a.py | web/lib/b.py lib/c.py"),
            ["web/lib/a.py"]
        );
        assert_eq!(
            read_of(".gitignore= .ci/x/a.py | .ci/x/b.py .ci/trees/c/d.py .venv/e.py .f.py"),
            [".ci/x/a.py"]
        );
        assert_eq!(
            read_of(".gitignore= .yarn/a.py b.py .ci/c.py .symora/ignore=b.py,.ci/ d.py |"),
            ["d.py"]
        );
    }

    #[test]
    fn hidden_entries_are_left_out_without_a_repository() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        touch(&root.join(".git/config"));
        touch(&root.join(".symora/edit.lock"));
        touch(&root.join("src/.hidden/x.rs"));
        touch(&root.join("src/main.rs"));

        let filter = FileFilter::new(root);
        assert!(filter.is_ignored(&root.join(".git/config")));
        assert!(filter.is_ignored(&root.join(".symora/edit.lock")));
        assert!(filter.is_ignored(&root.join("src/.hidden/x.rs")));
        assert!(!filter.is_ignored(&root.join("src/main.rs")));
    }

    #[test]
    fn dir_name_ignored_anywhere_distinguishes_tree_wide_from_local() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        fs::write(root.join(".gitignore"), "build/\n/dist/\n").unwrap();
        write(&root.join("pkg/.gitignore"), "src/\n");

        let filter = FileFilter::new(root);
        // Unanchored root rule → ignored wherever it sits.
        assert!(filter.dir_name_ignored_anywhere("build"));
        // Anchored root rule → only at its path, not "anywhere".
        assert!(!filter.dir_name_ignored_anywhere("dist"));
        // Rule lives in a nested .gitignore → never tree-wide.
        assert!(!filter.dir_name_ignored_anywhere("src"));
    }

    #[test]
    fn dir_name_ignored_anywhere_covers_defaults_without_gitignore() {
        let temp = TempDir::new().unwrap();
        let filter = FileFilter::new(temp.path());
        assert!(filter.dir_name_ignored_anywhere("node_modules"));
        assert!(filter.dir_name_ignored_anywhere("target"));
        assert!(!filter.dir_name_ignored_anywhere("src"));
    }

    #[test]
    fn discover_respects_extensions_and_prunes_ignored_trees() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        fs::write(root.join(".gitignore"), "node_modules/\n").unwrap();
        touch(&root.join("a.rs"));
        touch(&root.join("b.ts"));
        touch(&root.join("c.R"));
        touch(&root.join("node_modules/dep/index.js"));

        let filter = FileFilter::new(root);
        let rs = filter.discover_files(&["rs"]).files;
        assert_eq!(rs.len(), 1);
        assert!(rs[0].ends_with("a.rs"));
        let r = filter.discover_files(&["r"]).files;
        assert_eq!(r.len(), 1, "an extension is read without case");

        let all = filter.discover_files(&[]).files;
        assert!(all.iter().any(|p| p.ends_with("a.rs")));
        assert!(all.iter().any(|p| p.ends_with("b.ts")));
        assert!(
            !all.iter()
                .any(|p| p.to_string_lossy().contains("node_modules"))
        );
    }
}
