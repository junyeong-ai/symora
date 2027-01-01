//! The files where a server may read past a use.
//!
//! What makes a file one is the same whatever symbol is asked about. So they are
//! found once and kept until a source changes: a command that asks about many
//! symbols would otherwise read the whole tree for each of them.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use super::LspClient;
use crate::infra::ast::{final_generic_classes, keywords_in_case_clauses, may_leave_names_unread};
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
            change.kind != PathKind::File || has_extension(&change.path, language.extensions())
        };
        if changes.iter().any(concerns) {
            self.changes.fetch_add(1, Ordering::AcqRel);
        }
    }
}

impl LspClient {
    /// The files where the server may read past a use of a symbol named `name`:
    /// a Python class pattern with that keyword, a macro or conditional code in
    /// Rust and C++, and a Go file that some builds leave out.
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

fn find(root: &Path, language: Language, at: u64) -> Found {
    let sources = FileFilter::new(root)
        .discover_files(language.extensions())
        .files;
    let shares = crate::infra::in_shares(&sources, |share| {
        let (mut spots, mut classes) = (Vec::new(), Vec::new());
        for file in share {
            let Ok(text) = std::fs::read_to_string(file) else {
                continue;
            };
            let names = names_read_past(language, file, &text);
            spots.extend(names.map(|names| BlindSpot {
                file: file.clone(),
                names,
            }));
            if language == Language::Python {
                let named = final_generic_classes(&text).into_iter();
                classes.extend(
                    named.map(|class| Location::point(file.clone(), class.line, class.column)),
                );
            }
        }
        (spots, classes)
    });
    let (spots, classes): (Vec<_>, Vec<_>) = shares.into_iter().unzip();
    Found {
        at,
        spots: spots.into_iter().flatten().collect(),
        final_generic_classes: classes.into_iter().flatten().collect(),
    }
}

fn names_read_past(language: Language, file: &Path, text: &str) -> Option<Names> {
    match language {
        Language::Python => {
            let keywords = keywords_in_case_clauses(text);
            (!keywords.is_empty()).then_some(Names::These(keywords))
        }
        Language::Rust | Language::Cpp => {
            may_leave_names_unread(text, language).then_some(Names::Any)
        }
        Language::Go => is_constrained(file, text).then_some(Names::Any),
        _ => None,
    }
}
