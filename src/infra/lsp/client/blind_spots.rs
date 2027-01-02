//! The files where a server may read past a use, and what each Python, TypeScript and
//! JavaScript one imports.
//!
//! Both are the same whatever symbol is asked about. So they are found once and kept
//! until a source changes: a command that asks about many symbols would otherwise
//! read the whole tree for each of them.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use super::LspClient;
use super::tsc_projects::source_extensions;
use crate::infra::ast::{
    WrittenName, final_generic_classes, keywords_read_past, may_leave_names_unread, taken_of,
    words_of_module_imports, words_of_python_imports,
};
use crate::infra::file_filter::{FileFilter, has_extension};
use crate::infra::go_builds::is_constrained;
use crate::infra::lsp::watch::{FileChange, PathKind};
use crate::models::symbol::{Language, Location};

#[derive(Default)]
pub(super) struct BlindSpots {
    /// Counts the changes that can make a file one or stop it being one.
    changes: AtomicU64,
    found: tokio::sync::Mutex<Option<Found>>,
}

struct Found {
    /// [`BlindSpots::changes`] when they were looked for.
    at: u64,
    spots: Vec<BlindSpot>,
    final_generic_classes: Vec<Location>,
    /// The files that hold each word in an import, or after a dot of what one gives.
    importing: HashMap<String, Vec<PathBuf>>,
}

struct BlindSpot {
    file: PathBuf,
    names: Names,
}

/// The names of the symbols a server may read past in a file.
enum Names {
    Any,
    These(BTreeSet<String>),
}

impl BlindSpots {
    pub(super) fn note(&self, changes: &[FileChange], language: Language) {
        let concerns = |change: &FileChange| {
            change.kind != PathKind::File || has_extension(&change.path, &extensions_of(language))
        };
        if changes.iter().any(concerns) {
            self.changes.fetch_add(1, Ordering::AcqRel);
        }
    }
}

impl LspClient {
    /// The files where the server may read past a use of a symbol named `name`:
    /// a Python class pattern or a call that copies with changes with that keyword, a
    /// macro or conditional code in Rust and C++, and a Go file that some builds leave
    /// out.
    pub async fn blind_spots(&self, name: &str) -> Vec<PathBuf> {
        let may_name = |spot: &&BlindSpot| match &spot.names {
            Names::Any => true,
            Names::These(names) => names.contains(name),
        };
        let of_name = |found: &Found| {
            let spots = found.spots.iter().filter(may_name);
            spots.map(|spot| spot.file.clone()).collect()
        };
        self.with_found(of_name).await
    }

    /// The Python classes whose instances' attributes ty names nothing at.
    pub async fn final_generic_classes(&self) -> Vec<Location> {
        self.with_found(|found| found.final_generic_classes.clone())
            .await
    }

    /// The files that may import one of `names`, as a module or from one, or take it
    /// after a dot from what they import.
    pub async fn importing(&self, names: &BTreeSet<String>) -> Vec<PathBuf> {
        let of_names = |found: &Found| {
            let files = names.iter().filter_map(|name| found.importing.get(name));
            files.flatten().cloned().collect::<BTreeSet<PathBuf>>()
        };
        self.with_found(of_names).await.into_iter().collect()
    }

    async fn with_found<T>(&self, read: impl FnOnce(&Found) -> T) -> T {
        let mut found = self.blind_spots.found.lock().await;
        let changes = self.blind_spots.changes.load(Ordering::Acquire);
        let kept = found
            .take()
            .filter(|found| found.at == changes && self.file_watching);
        let found = found.insert(match kept {
            Some(kept) => kept,
            None => {
                let (root, language) = (self.root.clone(), self.language);
                tokio::task::spawn_blocking(move || find(&root, language, changes))
                    .await
                    .unwrap_or_else(|error| std::panic::resume_unwind(error.into_panic()))
            }
        });
        read(found)
    }
}

/// The extensions of the files a server of `language` reads.
fn extensions_of(language: Language) -> Vec<&'static str> {
    match language {
        Language::TypeScript | Language::JavaScript => source_extensions(),
        _ => language.extensions().to_vec(),
    }
}

fn find(root: &Path, language: Language, at: u64) -> Found {
    let sources = FileFilter::new(root)
        .discover_files(&extensions_of(language))
        .files;
    let shares = crate::infra::in_shares(&sources, |share| {
        let mut found = Found {
            at,
            spots: Vec::new(),
            final_generic_classes: Vec::new(),
            importing: HashMap::new(),
        };
        for file in share {
            let Ok(text) = std::fs::read_to_string(file) else {
                continue;
            };
            let names = names_read_past(language, file, &text);
            found.spots.extend(names.map(|names| BlindSpot {
                file: file.clone(),
                names,
            }));
            let words = match language {
                Language::Python => words_of_python_imports(&text),
                Language::TypeScript | Language::JavaScript => words_of_module_imports(file, &text),
                _ => BTreeSet::new(),
            };
            let taken = taken_of(&text, &words);
            for word in words.into_iter().chain(taken) {
                found.importing.entry(word).or_default().push(file.clone());
            }
            if language == Language::Python {
                let classes = final_generic_classes(&text).into_iter();
                let place =
                    |class: WrittenName| Location::point(file.clone(), class.line, class.column);
                found.final_generic_classes.extend(classes.map(place));
            }
        }
        found
    });
    let mut shares = shares.into_iter();
    let first = shares.next().expect("one share at least");
    shares.fold(first, |mut found, share| {
        found.spots.extend(share.spots);
        found
            .final_generic_classes
            .extend(share.final_generic_classes);
        for (word, files) in share.importing {
            found.importing.entry(word).or_default().extend(files);
        }
        found
    })
}

fn names_read_past(language: Language, file: &Path, text: &str) -> Option<Names> {
    match language {
        Language::Python => {
            let keywords = keywords_read_past(text);
            (!keywords.is_empty()).then_some(Names::These(keywords))
        }
        Language::Rust | Language::Cpp => {
            may_leave_names_unread(text, language).then_some(Names::Any)
        }
        Language::Go => is_constrained(file, text).then_some(Names::Any),
        _ => None,
    }
}
