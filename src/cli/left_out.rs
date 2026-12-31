//! What an answer about a symbol's uses does not cover, as its hints say it.

use std::path::Path;

use crate::cli::response::LocationOutput;
use crate::cli::response::disclosure::name_some;
use crate::cli::utils::shell_arg;
use crate::models::lsp::{IndexingDegradation, LeftOut, LeftOutCause};
use crate::services::lsp::LspService;

/// A hint for each cause that keeps files out of an answer about the symbol at
/// `(line, column)` of `file`, whose marker is `indexing`.
pub async fn left_out_hints(
    lsp: &dyn LspService,
    root: &Path,
    (file, line, column): (&Path, u32, u32),
    indexing: Option<IndexingDegradation>,
) -> Vec<String> {
    if indexing != Some(IndexingDegradation::Partial) {
        return Vec::new();
    }
    match lsp.uses_left_out(file, line, column).await {
        Ok(left_out) => left_out.iter().map(|part| hint_of(part, root)).collect(),
        Err(error) => {
            tracing::debug!("Cannot name the files left out: {error}");
            Vec::new()
        }
    }
}

fn hint_of(left_out: &LeftOut, root: &Path) -> String {
    let files: Vec<String> = left_out
        .files
        .iter()
        .map(|file| {
            file.strip_prefix(root)
                .unwrap_or(file)
                .display()
                .to_string()
        })
        .collect();
    let (count, named) = (files.len(), name_some(&files));
    match &left_out.cause {
        LeftOutCause::NotGiven => format!(
            "{count} file(s) spell the name and were not given to the language server, so their \
             uses are not counted: {named}. Search the name in them with `rg`"
        ),
        LeftOutCause::Unresolved { package } => format!(
            "{count} file(s) use the name and import `{package}`, which resolves to nothing \
             there, so their uses are not counted: {named}. Install or build the workspace's \
             packages and ask again, or search the name in them with `rg`"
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
    }
}
