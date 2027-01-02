//! What the text of each source of a tree tells whatever symbol is asked about: where a
//! server may read past a use, and what a Python, TypeScript or JavaScript file imports.
//! Of a tree of Python the other files a program may read are told of too: they name its
//! functions, as `pyproject.toml` does.
//!
//! Each file is read once, and again after it changes. A command that asks about many
//! symbols, or one that follows an edit, would otherwise read the whole tree.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use super::LspClient;
use super::tsc_projects::source_extensions;
use crate::infra::ast::{
    WrittenName, attributes_read_past, files_reached, final_generic_classes, imported_words,
    may_leave_names_unread, modules_imported,
};
use crate::infra::file_filter::{FileFilter, has_extension, is_read_by_programs};
use crate::infra::go_builds::is_constrained;
use crate::infra::lsp::watch::{FileChange, PathKind};
use crate::infra::spelled::Spelled;
use crate::models::symbol::{Language, Location};

#[derive(Default)]
pub(super) struct Sources {
    /// The paths that changed since the files were last read.
    changed: Mutex<BTreeSet<PathBuf>>,
    /// Counts the times a file came, went or imported something else.
    reshaped: AtomicU64,
    /// Whether a manifest changed that may name a package of JavaScript otherwise.
    may_be_renamed: AtomicBool,
    read: tokio::sync::Mutex<Option<ReadSources>>,
}

#[derive(Default)]
struct ReadSources {
    files: BTreeMap<Arc<Path>, ReadSource>,
    /// The files that hold each word in an import, or after a dot of what one gives.
    importing: HashMap<Arc<str>, Vec<Arc<Path>>>,
    /// What was told of each module since an import last changed ([`files_reached`]).
    reached: Mutex<HashMap<PathBuf, HashMap<Arc<Path>, bool>>>,
}

#[derive(Default)]
struct ReadSource {
    read_past: Option<Names>,
    final_generic_classes: Vec<Location>,
    /// Its words of [`ReadSources::importing`], in order.
    imported: Vec<Arc<str>>,
    /// Those it imports ([`modules_imported`]).
    modules: Box<[PathBuf]>,
    spelled: Spelled,
}

/// The names of the symbols a server may read past in a file.
enum Names {
    Any,
    These(BTreeSet<String>),
}

impl Sources {
    pub(super) fn note(&self, changes: &[FileChange], language: Language) {
        if changes
            .iter()
            .any(|change| change.path.ends_with("package.json"))
        {
            self.may_be_renamed.store(true, Ordering::Release);
        }
        let concerns = |change: &FileChange| {
            change.kind != PathKind::File || is_told_of(&change.path, language)
        };
        let changed = changes.iter().filter(|change| concerns(change));
        let mut known = self.changed.lock().expect("changed paths lock poisoned");
        known.extend(changed.map(|change| change.path.clone()));
    }
}

impl LspClient {
    /// The files where the server may read past a use of a symbol named `name`: a Python
    /// one that names it by a keyword or a string ([`attributes_read_past`]), one of Rust
    /// or C++ with a macro or conditional code, and a Go file that some builds leave out.
    pub async fn blind_spots(&self, name: &str) -> Vec<PathBuf> {
        let may_name = |source: &ReadSource| match &source.read_past {
            Some(Names::Any) => source.spelled.may_hold(name),
            Some(Names::These(names)) => names.contains(name),
            None => false,
        };
        let of_name = |sources: &ReadSources| {
            let spots = (sources.files.iter()).filter(|(_, source)| may_name(source));
            spots.map(|(file, _)| file.to_path_buf()).collect()
        };
        self.with_sources(of_name).await
    }

    /// The files that may spell every one of `names`, those that are no source included.
    pub async fn spelling(&self, names: &[&str]) -> Vec<PathBuf> {
        let of_names = |sources: &ReadSources| {
            let files = sources.files.iter();
            let may_spell =
                files.filter(|(_, source)| names.iter().all(|name| source.spelled.may_hold(name)));
            may_spell.map(|(file, _)| file.to_path_buf()).collect()
        };
        self.with_sources(of_names).await
    }

    /// The Python classes whose instances' attributes ty names nothing at.
    pub async fn final_generic_classes(&self) -> Vec<Location> {
        let classes = |sources: &ReadSources| {
            let sources = sources.files.values();
            let classes = sources.flat_map(|source| &source.final_generic_classes);
            classes.cloned().collect()
        };
        self.with_sources(classes).await
    }

    /// The files that may import one of `names`, as a module or from one, or take it
    /// after a dot from what they import, and that may spell every one of `spelled`.
    pub async fn importing(&self, names: &BTreeSet<String>, spelled: &[String]) -> Vec<PathBuf> {
        let of_names = |sources: &ReadSources| {
            let files = (names.iter()).filter_map(|name| sources.importing.get(name.as_str()));
            let files: BTreeSet<&Arc<Path>> = files.flatten().collect();
            let may_spell = |file: &&Arc<Path>| {
                let source = &sources.files[*file];
                spelled.iter().all(|name| source.spelled.may_hold(name))
            };
            let files = files.into_iter().filter(may_spell);
            files.map(|file| file.to_path_buf()).collect()
        };
        self.with_sources(of_names).await
    }

    /// The files that may spell `name` among those an object made of what `module` declares
    /// may come to through imports, each with whether it imports that module or a package
    /// around it ([`files_reached`]).
    pub async fn reached_from(&self, module: &Path, name: &str) -> Vec<(PathBuf, bool)> {
        let reached = |sources: &ReadSources| {
            let mut known = sources.reached.lock().expect("reached files lock poisoned");
            let reached = known.entry(module.to_path_buf()).or_insert_with(|| {
                let importing =
                    |word: &str| (sources.importing.get(word)).map_or(&[][..], Vec::as_slice);
                let imported = |file: &Path| &*sources.files[file].modules;
                files_reached(module, importing, imported)
            });
            let reached = reached.iter();
            let may_spell = reached.filter(|(file, _)| sources.files[*file].spelled.may_hold(name));
            may_spell
                .map(|(file, is_direct)| (file.to_path_buf(), *is_direct))
                .collect()
        };
        self.with_sources(reached).await
    }

    /// Counts the times a source came, went or imported something else.
    pub(super) async fn sources_reshaped(&self) -> u64 {
        self.with_sources(|_| self.sources.reshaped.load(Ordering::Acquire))
            .await
    }

    async fn with_sources<T>(&self, answer: impl FnOnce(&ReadSources) -> T) -> T {
        let mut read = self.sources.read.lock().await;
        let changed = std::mem::take(
            &mut *(self.sources.changed.lock()).expect("changed paths lock poisoned"),
        );
        let known = read.take().filter(|_| self.file_watching);
        let sources = match known {
            Some(known) if changed.is_empty() => known,
            known => {
                let (root, language) = (self.root.clone(), self.language);
                let (sources, is_reshaped) = tokio::task::spawn_blocking(move || match known {
                    Some(known) => known.following(&changed, &root, language),
                    None => (ReadSources::default().with_new(&root, language).0, true),
                })
                .await
                .unwrap_or_else(|error| std::panic::resume_unwind(error.into_panic()));
                if is_reshaped {
                    self.sources.reshaped.fetch_add(1, Ordering::AcqRel);
                    self.sources.may_be_renamed.store(true, Ordering::Release);
                }
                sources
            }
        };
        if self.sources.may_be_renamed.swap(false, Ordering::AcqRel) {
            let mut reached = sources.reached.lock().expect("reached files lock poisoned");
            reached.clear();
        }
        answer(read.insert(sources))
    }
}

impl ReadSources {
    /// These after what is at each of the `changed` paths, or below it, changed, and
    /// whether a file came, went or imports something else.
    fn following(
        mut self,
        changed: &BTreeSet<PathBuf>,
        root: &Path,
        language: Language,
    ) -> (Self, bool) {
        let (mut edited, mut imported, mut new) = (Vec::new(), Vec::new(), Vec::new());
        let (mut is_reshaped, mut has_new_directory) = (false, false);
        let rules = FileFilter::new(root);
        for path in changed {
            match self.forget(path) {
                Some(before) if path.is_file() => {
                    edited.push(path.clone());
                    imported.push((before.imported, before.modules));
                }
                before => {
                    is_reshaped |= before.is_some();
                    match path.is_file() {
                        _ if !path.exists() || rules.is_ignored(path) => {}
                        true => new.push(path.clone()),
                        false => has_new_directory = true,
                    }
                }
            }
            let from = (Bound::Included(path.as_path()), Bound::Unbounded);
            let below = (self.files.range::<Path, _>(from))
                .map(|(file, _)| Arc::clone(file))
                .take_while(|file| file.starts_with(path));
            for file in below.collect::<Vec<_>>() {
                is_reshaped |= self.forget(&file).is_some();
            }
        }
        self.read(&edited, language);
        self.read(&new, language);
        let extensions = extensions_of(language);
        is_reshaped |= new.iter().any(|file| has_extension(file, &extensions));
        is_reshaped |= (edited.iter().zip(&imported)).any(|(file, (words, modules))| {
            let now = &self.files[file.as_path()];
            now.imported != *words || now.modules != *modules
        });
        if !has_new_directory {
            return (self, is_reshaped);
        }
        let (sources, has_new) = self.with_new(root, language);
        (sources, is_reshaped || has_new)
    }

    /// These with the sources below `root` that are not among them, and whether there
    /// are any.
    fn with_new(mut self, root: &Path, language: Language) -> (Self, bool) {
        let extensions = match language {
            Language::Python => Vec::new(),
            _ => extensions_of(language),
        };
        let mut files = FileFilter::new(root).discover_files(&extensions).files;
        files.retain(|file| is_told_of(file, language) && !self.files.contains_key(file.as_path()));
        self.read(&files, language);
        let extensions = extensions_of(language);
        let has_new_source = files.iter().any(|file| has_extension(file, &extensions));
        (self, has_new_source)
    }

    fn forget(&mut self, file: &Path) -> Option<ReadSource> {
        let source = self.files.remove(file)?;
        for word in &source.imported {
            if let Some(files) = self.importing.get_mut(word) {
                files.retain(|importing| **importing != *file);
            }
        }
        Some(source)
    }

    fn read(&mut self, files: &[PathBuf], language: Language) {
        let shares = crate::infra::in_shares(files, |share| {
            share
                .map(|file| (Arc::from(file.as_path()), read_source(file, language)))
                .collect::<Vec<(Arc<Path>, _)>>()
        });
        for (file, (mut source, words)) in shares.into_iter().flatten() {
            for word in words {
                let word = match self.importing.get_key_value(word.as_str()) {
                    Some((known, _)) => Arc::clone(known),
                    None => Arc::from(word),
                };
                let files = self.importing.entry(Arc::clone(&word)).or_default();
                files.push(Arc::clone(&file));
                source.imported.push(word);
            }
            self.files.insert(file, source);
        }
    }
}

/// Whether `file` is told of for a server of `language`.
fn is_told_of(file: &Path, language: Language) -> bool {
    has_extension(file, &extensions_of(language))
        || language == Language::Python && is_read_by_programs(file)
}

/// What is told of one file, and the words it imports.
fn read_source(file: &Path, language: Language) -> (ReadSource, BTreeSet<String>) {
    let Ok(text) = std::fs::read_to_string(file) else {
        return Default::default();
    };
    if !has_extension(file, &extensions_of(language)) {
        let source = ReadSource {
            spelled: Spelled::of(&text),
            ..ReadSource::default()
        };
        return (source, BTreeSet::new());
    }
    let classes = match language {
        Language::Python => final_generic_classes(&text),
        _ => Vec::new(),
    };
    let place = |class: WrittenName| Location::point(file.to_path_buf(), class.line, class.column);
    let source = ReadSource {
        read_past: names_read_past(language, file, &text),
        final_generic_classes: classes.into_iter().map(place).collect(),
        imported: Vec::new(),
        modules: modules_imported(file, &text).into(),
        spelled: Spelled::of(&text),
    };
    // No other server is asked by what a file imports.
    let words = match language {
        Language::Python | Language::TypeScript | Language::JavaScript => {
            imported_words(file, &text, None)
        }
        _ => BTreeSet::new(),
    };
    (source, words)
}

/// The extensions of the files a server of `language` reads.
fn extensions_of(language: Language) -> Vec<&'static str> {
    match language {
        Language::TypeScript | Language::JavaScript => source_extensions(),
        _ => language.extensions().to_vec(),
    }
}

fn names_read_past(language: Language, file: &Path, text: &str) -> Option<Names> {
    match language {
        Language::Python => {
            let attributes = attributes_read_past(text);
            (!attributes.is_empty()).then_some(Names::These(attributes))
        }
        Language::Rust | Language::Cpp => {
            may_leave_names_unread(text, language).then_some(Names::Any)
        }
        Language::Go => is_constrained(file, text).then_some(Names::Any),
        _ => None,
    }
}
