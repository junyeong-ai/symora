//! The uses of a C++ template through its specializations.
//!
//! Where `template <> struct Traits<int>` is declared, clangd (21.0.0) has
//! `Traits<int>` be of that and not of `Traits`. Asked about the template it leaves
//! such uses out, and a rename of it edits the declaration of each specialization
//! and none of what uses one.

use std::path::Path;

use futures::future::try_join_all;

use crate::error::LspError;
use crate::infra::ast::{TemplateDeclaration, is_primary_template_at, template_declarations};
use crate::infra::file_filter::FileFilter;
use crate::infra::lsp::LspClient;
use crate::infra::lsp::protocol::{LspLocation, Position};
use crate::models::lsp::{RenameResult, path_to_uri};
use crate::models::symbol::{Language, Location};
use crate::services::source_scan::spells_identifier;

use super::beyond::{Declared, add_locations};
use super::helpers::to_lsp_position;
use super::projects::{CONCURRENT_QUESTIONS, files_matching, references};
use super::rename::{changes_of, request_rename};

/// Whether `declared` is a template all of whose specializations are it, as each
/// of them is not.
pub(super) async fn is_primary_template(declared: &Declared) -> bool {
    let content = tokio::fs::read_to_string(&declared.at.file).await;
    declared.language() == Language::Cpp
        && content.is_ok_and(|content| {
            is_primary_template_at(&content, declared.at.line, declared.at.column)
        })
}

/// The uses of every other declaration of the template that `declared` is one of,
/// with those declarations; none where it is of no template.
pub(super) async fn uses_of_specializations(
    client: &LspClient,
    declared: &Declared,
) -> Result<Vec<LspLocation>, LspError> {
    let mut uses = Vec::new();
    if declared.language() != Language::Cpp {
        return Ok(uses);
    }
    let sources = FileFilter::new(client.root())
        .discover_files(Language::Cpp.extensions())
        .files;
    let name = declared.name.clone();
    let may_declare = move |text: &str| text.contains("template") && spells_identifier(text, &name);
    let mut declaring = Vec::new();
    for file in files_matching(&sources, may_declare).await? {
        if let Ok(content) = tokio::fs::read_to_string(&file).await {
            let declarations = template_declarations(&content, &declared.name);
            declaring.push((file, content, declarations));
        }
    }
    let is_template = declaring.iter().any(|(file, _, declarations)| {
        (declarations.iter())
            .map(|found| Location::point(file.clone(), found.at.0, found.at.1))
            .any(|at| declared.is_at(&at))
    });
    if !is_template {
        return Ok(uses);
    }
    // clangd reads each file by itself, and some again since it keeps few.
    for asked in declaring.chunks(CONCURRENT_QUESTIONS) {
        let found = (asked.iter()).map(|(file, content, declarations)| {
            uses_of_each(client, file, content, declarations, declared)
        });
        for more in try_join_all(found).await? {
            add_locations(&mut uses, more);
        }
    }
    Ok(uses)
}

/// The uses of each of `declarations`, which `file` holds, but `declared`.
async fn uses_of_each(
    client: &LspClient,
    file: &Path,
    content: &str,
    declarations: &[TemplateDeclaration],
    declared: &Declared,
) -> Result<Vec<LspLocation>, LspError> {
    let mut uses = Vec::new();
    if declarations.is_empty() {
        return Ok(uses);
    }
    client.sync_document(&path_to_uri(file), content).await?;
    let encoding = client.position_encoding().await;
    for TemplateDeclaration { at, .. } in declarations {
        if (file, *at) == (&*declared.at.file, (declared.at.line, declared.at.column)) {
            continue;
        }
        let position = to_lsp_position(at.0, at.1, content, encoding);
        if is_of_one_template(client, file, position, declared).await? {
            uses.extend(references(client, file, position, true).await?);
        }
    }
    Ok(uses)
}

/// Whether what is declared at a place is the template `declared` is, or a
/// specialization of it: clangd renames either with the other. One of the same name
/// may be of another template, as `std::hash<Key>` is beside one's own `hash`.
async fn is_of_one_template(
    client: &LspClient,
    file: &Path,
    position: Position,
    declared: &Declared,
) -> Result<bool, LspError> {
    let other = format!("{}_", declared.name);
    let edit = match request_rename(client, file, position, &other).await {
        Err(LspError::ServerError { .. }) => return Ok(false),
        edit => edit?,
    };
    let snapshots = client.validate_workspace_edit(&edit).await?;
    let encoding = client.position_encoding().await;
    let renamed = RenameResult {
        changes: changes_of(&edit, encoding, &snapshots)?,
    };
    Ok(declared.places().any(|at| renamed.edits(at)))
}
