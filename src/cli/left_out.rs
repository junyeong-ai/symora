//! What an answer about a symbol's uses does not cover, as its hints say it.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::cli::analysis::Anchor;
use crate::cli::response::LocationOutput;
use crate::cli::response::disclosure::name_to_look_at;
use crate::cli::utils::shell_arg;
use crate::models::lsp::{LeftOut, LeftOutCause};
use crate::models::symbol::Language;
use crate::services::lsp::helpers::ProjectSource;

/// A hint for each cause that keeps files out of an answer. An answer about
/// several symbols names once the files that no marker tells of ([`unmarked`]).
pub fn left_out_hints<'a>(
    left_out: impl IntoIterator<Item = &'a LeftOut>,
    root: &Path,
) -> Vec<String> {
    let mut hints = Vec::new();
    let mut unread: BTreeMap<&str, BTreeSet<&PathBuf>> = BTreeMap::new();
    let mut alike = [
        LeftOutCause::Given,
        LeftOutCause::Written,
        LeftOutCause::NotSource,
    ]
    .map(|cause| (cause, BTreeSet::new()));
    let mut outside: BTreeMap<&PathBuf, BTreeSet<&PathBuf>> = BTreeMap::new();
    for part in left_out {
        match &part.cause {
            LeftOutCause::Unread => {
                for file in &part.files {
                    unread.entry(unread_place(file)).or_default().insert(file);
                }
            }
            LeftOutCause::OutsideRoot { top } => {
                outside.entry(top).or_default().extend(&part.files)
            }
            cause => match alike.iter_mut().find(|(alike, _)| alike == cause) {
                Some((_, files)) => files.extend(&part.files),
                None => hints.push(hint_of(cause, &part.files, root)),
            },
        }
    }
    let unread = unread.into_values();
    hints.extend(unread.map(|files| hint_of(&LeftOutCause::Unread, files, root)));
    let alike = alike.into_iter().filter(|(_, files)| !files.is_empty());
    hints.extend(alike.map(|(cause, files)| hint_of(&cause, files, root)));
    hints.extend(outside.into_iter().map(|(top, files)| {
        let cause = LeftOutCause::OutsideRoot { top: top.clone() };
        hint_of(&cause, files, top)
    }));
    hints
}

/// Where the server of `file`'s language may name nothing.
fn unread_place(file: &Path) -> &'static str {
    match Language::from_path(file) {
        Language::Python => {
            "in code it takes not to run, on a value whose type it does not say, in a string or \
             as a keyword that a call hands on"
        }
        Language::TypeScript | Language::JavaScript => {
            "on a value whose type it does not say or in a string"
        }
        Language::Go => "in code it takes not to be built",
        _ => "in a macro's body or in code it takes not to be built",
    }
}

/// The part of what an answer leaves out that no marker beside its count says, or that
/// one remedy counts for every symbol asked about: `indexing` or a row's `refs_status`
/// says the rest.
pub fn unmarked(left_out: Vec<LeftOut>) -> impl Iterator<Item = LeftOut> {
    left_out.into_iter().filter(|part| {
        matches!(
            part.cause,
            LeftOutCause::Unread
                | LeftOutCause::Given
                | LeftOutCause::Written
                | LeftOutCause::NotSource
                | LeftOutCause::OutsideRoot { .. }
        )
    })
}

impl Anchor {
    /// [`left_out_hints`] of an answer about this anchor. A use of what a
    /// dependency declares asks about the project's uses of it, so those the
    /// dependency makes itself are not said.
    pub fn left_out_hints(&self, left_out: &[LeftOut], root: &Path) -> Vec<String> {
        let source = ProjectSource::of(root);
        let is_dependency = source.holds(&self.input.file) && !source.holds(&self.file);
        let said = left_out
            .iter()
            .filter(|part| !(is_dependency && part.cause == LeftOutCause::NotSource));
        left_out_hints(said, root)
    }
}

fn hint_of<'a>(
    cause: &LeftOutCause,
    files: impl IntoIterator<Item = &'a PathBuf>,
    root: &Path,
) -> String {
    let files: Vec<&PathBuf> = files.into_iter().collect();
    let place = files.first().map_or("", |file| unread_place(file));
    let remedy = match files.first().map(|file| Language::from_path(file)) {
        Some(Language::Python) => {
            "Install the package in the project's environment, or name the directory it is \
             imported from in `environment.root` of ty.toml,"
        }
        _ => "Install or build the workspace's packages",
    };
    let files: Vec<String> = files
        .into_iter()
        .map(|file| {
            file.strip_prefix(root)
                .unwrap_or(file)
                .display()
                .to_string()
        })
        .collect();
    let (count, named) = (files.len(), name_to_look_at(&files));
    match cause {
        LeftOutCause::NotGiven => format!(
            "{count} file(s) spell the name and were not given to the language server, so their \
             uses are not counted: {named}. Search the name in them with `rg`"
        ),
        LeftOutCause::Unresolved { package } => format!(
            "{count} file(s) use the name and import `{package}`, which resolves to nothing \
             there, so their uses are not counted: {named}. {remedy} and ask again, or search \
             the name in them with `rg`"
        ),
        LeftOutCause::Copied { package, directory } => format!(
            "{count} file(s) use the name and import `{package}`, which resolves to another copy \
             of it there ({}), so their uses are not counted: {named}. Install the workspace's \
             packages in this tree and ask again, or search the name in them with `rg`",
            directory.display()
        ),
        LeftOutCause::Built { declaration } => {
            let at = LocationOutput::from_location(declaration, root);
            let at = format!("{}:{}:{}", at.file, at.line, at.column);
            format!(
                "{count} file(s) import a built declaration of the package, where their uses \
                 are counted instead: {named}. List them: symora refs -- {}. A `declarationMap` \
                 in the package's tsconfig.json counts them here",
                shell_arg(&at)
            )
        }
        LeftOutCause::Unread => format!(
            "{count} file(s) spell the name where the language server names nothing, {place}, so \
             uses there are not counted: {named}. Search the name in them with `rg`"
        ),
        LeftOutCause::Given => format!(
            "{count} file(s) give what takes it a `**value`, which may hold it as a key and is \
             not counted: {named}. Read what those calls are given"
        ),
        LeftOutCause::Written => format!(
            "{count} file(s) write the path to it in a string or outside the code, which a \
             program may follow and is not counted: {named}. Search the name in them with `rg`"
        ),
        LeftOutCause::NotSource => format!(
            "{count} file(s) that are not the project's source, left out by its ignore rules or \
             outside its root, hold uses that are not counted: {named}"
        ),
        LeftOutCause::OutsideRoot { top } => format!(
            "{count} file(s) elsewhere in the repository may use it and are not read from this \
             directory, so their uses are not counted: {named}. Run the command in {} instead, \
             with the path from there",
            top.display()
        ),
    }
}
