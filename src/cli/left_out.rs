//! What an answer about a symbol's uses does not cover, as its hints say it.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use crate::cli::analysis::Anchor;
use crate::cli::response::LocationOutput;
use crate::cli::response::disclosure::name_some;
use crate::cli::utils::shell_arg;
use crate::models::lsp::{LeftOut, LeftOutCause};
use crate::services::lsp::helpers::ProjectSource;

/// A hint for each cause that keeps files out of an answer. An answer about
/// several symbols names once the files that no marker tells of ([`unmarked`]).
pub fn left_out_hints<'a>(
    left_out: impl IntoIterator<Item = &'a LeftOut>,
    root: &Path,
) -> Vec<String> {
    let mut hints = Vec::new();
    let mut unread: BTreeSet<&PathBuf> = BTreeSet::new();
    let mut beyond: BTreeSet<&PathBuf> = BTreeSet::new();
    for part in left_out {
        match part.cause {
            LeftOutCause::Unread => unread.extend(&part.files),
            LeftOutCause::NotSource => beyond.extend(&part.files),
            _ => hints.push(hint_of(&part.cause, &part.files, root)),
        }
    }
    for (cause, files) in [
        (LeftOutCause::Unread, unread),
        (LeftOutCause::NotSource, beyond),
    ] {
        if !files.is_empty() {
            hints.push(hint_of(&cause, files, root));
        }
    }
    hints
}

/// The part of what an answer leaves out that no marker beside its count says:
/// `indexing` or a row's `refs_status` says the rest.
pub fn unmarked(left_out: Vec<LeftOut>) -> impl Iterator<Item = LeftOut> {
    left_out
        .into_iter()
        .filter(|part| matches!(part.cause, LeftOutCause::Unread | LeftOutCause::NotSource))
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
    let files: Vec<String> = files
        .into_iter()
        .map(|file| {
            file.strip_prefix(root)
                .unwrap_or(file)
                .display()
                .to_string()
        })
        .collect();
    let (count, named) = (files.len(), name_some(&files));
    match cause {
        LeftOutCause::NotGiven => format!(
            "{count} file(s) spell the name and were not given to the language server, so their \
             uses are not counted: {named}. Search the name in them with `rg`"
        ),
        LeftOutCause::Unresolved { package } => format!(
            "{count} file(s) use the name and import `{package}`, which resolves to nothing \
             there, so their uses are not counted: {named}. Install or build the workspace's \
             packages and ask again, or search the name in them with `rg`"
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
            "{count} file(s) spell the name where the language server names nothing, in a macro's \
             body, in code it takes not to be built or run, or on a value whose type it does not \
             say, so uses there are not counted: {named}. Search the name in them with `rg`"
        ),
        LeftOutCause::NotSource => format!(
            "{count} file(s) that are not the project's source, left out by its ignore rules or \
             outside its root, hold uses that are not counted: {named}"
        ),
    }
}
