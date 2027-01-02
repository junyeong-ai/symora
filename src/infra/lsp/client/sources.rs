//! What the text of each source of a tree tells whatever symbol is asked about: where a
//! server may read past a use, and what a Python, TypeScript or JavaScript file imports.
//!
//! Each file is read once, and again after it changes. A command that asks about many
//! symbols, or one that follows an edit, would otherwise read the whole tree.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use super::LspClient;
use super::tsc_projects::source_extensions;
use crate::infra::ast::{
    WrittenName, attributes_read_past, final_generic_classes, imported_words, is_identifier_char,
    may_leave_names_unread,
};
use crate::infra::file_filter::{FileFilter, has_extension};
use crate::infra::go_builds::is_constrained;
use crate::infra::hash_content;
use crate::infra::lsp::watch::{FileChange, PathKind};
use crate::models::symbol::{Language, Location};

#[derive(Default)]
pub(super) struct Sources {
    /// The paths that changed since the files were last read.
    changed: Mutex<BTreeSet<PathBuf>>,
    /// Counts the times a file came, went or imported something else.
    reshaped: AtomicU64,
    read: tokio::sync::Mutex<Option<ReadSources>>,
}

#[derive(Default)]
struct ReadSources {
    files: BTreeMap<Arc<Path>, ReadSource>,
    /// The files that hold each word in an import, or after a dot of what one gives.
    importing: HashMap<Arc<str>, Vec<Arc<Path>>>,
}

#[derive(Default)]
struct ReadSource {
    read_past: Option<Names>,
    final_generic_classes: Vec<Location>,
    /// Its words of [`ReadSources::importing`], in order.
    imported: Vec<Arc<str>>,
    spelled: Spelled,
}

/// The identifiers a text spells, as their hashes, in order: one it does not spell may
/// be taken for another that it does, and none is missed.
#[derive(Default)]
struct Spelled(Box<[u32]>);

impl Spelled {
    fn of(text: &str) -> Self {
        let mut hashes: Vec<u32> = hashes_of(text).collect();
        hashes.sort_unstable();
        hashes.dedup();
        Self(hashes.into())
    }

    fn may_hold(&self, name: &str) -> bool {
        hashes_of(name).all(|hash| self.0.binary_search(&hash).is_ok())
    }
}

fn hashes_of(text: &str) -> impl Iterator<Item = u32> {
    let words = text.split(|c| !is_identifier_char(c));
    (words.filter(|word| !word.is_empty())).map(|word| hash_content(word) as u32)
}

/// The names of the symbols a server may read past in a file.
enum Names {
    Any,
    These(BTreeSet<String>),
}

impl Sources {
    pub(super) fn note(&self, changes: &[FileChange], language: Language) {
        let concerns = |change: &FileChange| {
            change.kind != PathKind::File || has_extension(&change.path, &extensions_of(language))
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
                }
                sources
            }
        };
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
        let mut edited = Vec::new();
        let mut imported = Vec::new();
        let (mut is_reshaped, mut may_be_new) = (false, false);
        for path in changed {
            match self.forget(path) {
                Some(before) if path.is_file() => {
                    edited.push(path.clone());
                    imported.push(before.imported);
                }
                before => {
                    is_reshaped |= before.is_some();
                    may_be_new |= path.exists();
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
        is_reshaped |= (edited.iter().zip(&imported))
            .any(|(file, before)| self.files[file.as_path()].imported != *before);
        if !may_be_new {
            return (self, is_reshaped);
        }
        let (sources, has_new) = self.with_new(root, language);
        (sources, is_reshaped || has_new)
    }

    /// These with the sources below `root` that are not among them, and whether there
    /// are any.
    fn with_new(mut self, root: &Path, language: Language) -> (Self, bool) {
        let mut sources = FileFilter::new(root)
            .discover_files(&extensions_of(language))
            .files;
        sources.retain(|file| !self.files.contains_key(file.as_path()));
        self.read(&sources, language);
        (self, !sources.is_empty())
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

/// What is told of one file, and the words it imports.
fn read_source(file: &Path, language: Language) -> (ReadSource, BTreeSet<String>) {
    let Ok(text) = std::fs::read_to_string(file) else {
        return Default::default();
    };
    let classes = match language {
        Language::Python => final_generic_classes(&text),
        _ => Vec::new(),
    };
    let place = |class: WrittenName| Location::point(file.to_path_buf(), class.line, class.column);
    let source = ReadSource {
        read_past: names_read_past(language, file, &text),
        final_generic_classes: classes.into_iter().map(place).collect(),
        imported: Vec::new(),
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
