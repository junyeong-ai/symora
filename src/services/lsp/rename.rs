use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::error::LspError;
use crate::infra::ast::is_listed_export;
use crate::infra::lsp::protocol::{LspLocation, Position, PositionEncoding};
use crate::infra::lsp::{LspClient, LspFeature};
use crate::models::lsp::{
    FileChangeWithEdits, Indexed, PrepareRenameResult, RenameResult, TextEdit, path_to_uri,
    uri_to_path,
};
use crate::models::symbol::{Language, Location};

use super::beyond::{Declared, add_by_name, add_locations};
use super::converters::*;
use super::elsewhere::{Elsewhere, elsewhere};
use super::helpers::*;
use super::position::{PositionConverter, encoded_offset_to_byte};
use super::projects::{UsesOf, give_uses, references};
use super::service::{DefaultLspService, ensure_indexed};
use super::specializations::uses_of_specializations;

pub(super) async fn prepare_rename(
    service: &DefaultLspService,
    file: &Path,
    line: u32,
    column: u32,
) -> Result<Option<PrepareRenameResult>, LspError> {
    let max_file_size = service.max_file_size_bytes();
    let file = file.to_path_buf();
    let manager = Arc::clone(&service.manager);

    service
        .execute_with_retry(&file, |client| {
            let file = file.clone();
            let manager = Arc::clone(&manager);
            async move {
                let content = read_file_validated(&file, max_file_size).await?;
                let uri = path_to_uri(&file);
                client.sync_document(&uri, &content).await?;
                let _ = ensure_indexed(&client, &file, manager.root()).await?;

                let encoding = client.position_encoding().await;
                let params = serde_json::json!({
                    "textDocument": { "uri": uri },
                    "position": to_lsp_position(line, column, &content, encoding)
                });

                let result: Result<Option<serde_json::Value>, _> = client
                    .request("textDocument/prepareRename", Some(params))
                    .await;

                let value = match result {
                    Ok(Some(v)) if !v.is_null() => v,
                    Ok(_) => return Ok(None),
                    Err(e) => return Err(e),
                };

                fn extract_position(
                    pos: &serde_json::Value,
                ) -> Option<crate::models::lsp::Position> {
                    Some(crate::models::lsp::Position {
                        line: pos.get("line")?.as_u64()? as u32,
                        character: pos.get("character")?.as_u64()? as u32,
                    })
                }

                // Format 1: { placeholder, range } — only the placeholder is
                // used (it pre-fills the rename); the affected range is consumed
                // nowhere, so it is not carried.
                if let Some(placeholder) = value.get("placeholder").and_then(|p| p.as_str()) {
                    return Ok(Some(PrepareRenameResult {
                        placeholder: placeholder.to_string(),
                    }));
                }

                // Format 2: a bare Range — extract the placeholder from the
                // source span (wire offsets index the line's bytes).
                if let (Some(start), Some(end)) = (value.get("start"), value.get("end")) {
                    let start_pos = extract_position(start);
                    let end_pos = extract_position(end);
                    if let (Some(start_pos), Some(end_pos)) = (start_pos, end_pos) {
                        let placeholder = read_line_streaming(&file, start_pos.line)
                            .await
                            .and_then(|line| {
                                let s =
                                    encoded_offset_to_byte(encoding, &line, start_pos.character);
                                let e = encoded_offset_to_byte(encoding, &line, end_pos.character);
                                (s < e && e <= line.len()).then(|| line[s..e].to_string())
                            });

                        if let Some(placeholder) = placeholder {
                            return Ok(Some(PrepareRenameResult { placeholder }));
                        }
                    }
                }

                // Format 3: { defaultBehavior: true } — no placeholder text.
                if value.get("defaultBehavior").and_then(|v| v.as_bool()) == Some(true) {
                    return Ok(Some(PrepareRenameResult {
                        placeholder: String::new(),
                    }));
                }

                Ok(None)
            }
        })
        .await
}

/// The workspace edit that renames the symbol at a position, or `None` when
/// the server declines: nothing renameable is there. That is the protocol's
/// own answer to a position, not a failure of the exchange.
pub(super) async fn rename(
    service: &DefaultLspService,
    file: &Path,
    line: u32,
    column: u32,
    new_name: &str,
) -> Result<Indexed<Option<RenameResult>>, LspError> {
    let max_file_size = service.max_file_size_bytes();
    let uri = path_to_uri(file);
    let new_name = new_name.to_string();
    let file = file.to_path_buf();
    let manager = Arc::clone(&service.manager);
    // Taken before the first attempt and held through every retry and server
    // restart: a later attempt reading newer content would give an edit set
    // for text the caller never named a position in.
    let expected_hash =
        crate::infra::hash_content(&read_file_validated(&file, max_file_size).await?);

    service
        .execute_with_retry(&file, |client| {
            let uri = uri.clone();
            let new_name = new_name.clone();
            let file = file.clone();
            let manager = Arc::clone(&manager);
            async move {
                let content = read_file_validated(&file, max_file_size).await?;
                verify_document_snapshot(&file, &content, expected_hash)?;

                client.sync_document(&uri, &content).await?;
                let position =
                    to_lsp_position(line, column, &content, client.position_encoding().await);
                let mut given =
                    give_uses(&client, max_file_size, UsesOf::references(&file, position)).await?;
                let waited = ensure_indexed(&client, &file, manager.root()).await?;
                let indexing = client.indexing_query(waited.max(given.waited));
                let result = request_rename(&client, &file, position, &new_name).await;
                let is_refused = matches!(result, Err(LspError::ServerError { .. }));
                if is_refused && waited.is_none() && client.reads_no_crate_with(&file).await? {
                    return Err(LspError::UnsupportedEdit(
                        "The language server reads the file in no crate, as where a `#[cfg(…)]` \
                         leaves its module out of this build or none declares it, so it renames \
                         nothing there. Nothing was changed"
                            .to_string(),
                    ));
                }
                let result = result.map_err(|err| {
                    unsupported_if_unimplemented(err, &manager, &file, LspFeature::Rename)
                })?;
                let snapshots = client.validate_workspace_edit(&result).await?;
                verify_workspace_edit_target(&file, expected_hash, &snapshots)?;
                if result.is_null() {
                    return Ok(indexing.finish(None));
                }
                let encoding = client.position_encoding().await;
                let mut renamed = RenameResult {
                    changes: changes_of(&result, encoding, &snapshots)?,
                };
                rename_with_importers(&client, &mut renamed, &new_name, &snapshots).await?;
                let at = (line, column);
                // An alias is renamed where it is written alone.
                if let Some(declared) = Declared::at(&client, &file, &content, at).await?
                    && declared.places().any(|at| renamed.edits(at))
                {
                    let mut known = references(&client, &file, position, true).await?;
                    for other in elsewhere(&client, &declared, &known).await? {
                        let more = rename_elsewhere(&client, &other, &declared.at, &new_name);
                        renamed.add(more.await?);
                    }
                    // What the server renames of these is as it has it, but for ty,
                    // which leaves some that spell the name.
                    let answered = match declared.language() {
                        Language::Python => 0,
                        _ => known.len(),
                    };
                    let specialized = uses_of_specializations(&client, &declared).await?;
                    add_locations(&mut known, specialized);
                    let left_out = add_by_name(&client, &declared, &mut known).await?;
                    given.left_out.extend(left_out);
                    let mut converter = PositionConverter::new(encoding);
                    let mut beside = known.split_off(answered);
                    beside.retain(|at| {
                        let text = converter.text(&uri_to_path(&at.uri), &at.range);
                        text == Some(declared.name.as_str())
                    });
                    renamed.add(rename_as_written(&client, &beside, &new_name).await?);
                }
                Ok(indexing.finish(Some(renamed)).leaving_out(given.left_out))
            }
        })
        .await
}

/// The server's own edit, without those of a file that is gone ([`is_gone`]).
pub(super) async fn request_rename(
    client: &LspClient,
    file: &Path,
    position: Position,
    new_name: &str,
) -> Result<serde_json::Value, LspError> {
    let params = serde_json::json!({
        "textDocument": { "uri": path_to_uri(file) },
        "position": position,
        "newName": new_name
    });
    let mut edit: serde_json::Value = client.request("textDocument/rename", Some(params)).await?;
    if let Some(changes) = edit.get_mut("changes").and_then(|all| all.as_object_mut()) {
        changes.retain(|uri, _| !is_gone(uri));
    }
    if let Some(changes) = (edit.get_mut("documentChanges")).and_then(|all| all.as_array_mut()) {
        let of =
            |change: &serde_json::Value| change.pointer("/textDocument/uri")?.as_str().map(is_gone);
        changes.retain(|change| of(change) != Some(true));
    }
    Ok(edit)
}

pub(super) fn changes_of(
    result: &serde_json::Value,
    encoding: PositionEncoding,
    snapshots: &HashMap<PathBuf, String>,
) -> Result<Vec<FileChangeWithEdits>, LspError> {
    if let Some(kind) = find_resource_operation(result) {
        return Err(LspError::UnsupportedEdit(format!(
            "Rename requires a file {kind} operation, which symora does not \
             apply. Perform the file operation manually, then rename the \
             remaining references.",
        )));
    }
    parse_workspace_edit_snapshot(result, encoding, snapshots)
}

/// Rename with what it stands for each name that a list of a TypeScript or JavaScript
/// module's exports gives, where the importers of it are renamed. tsc (7.1.2) goes on
/// exporting the old name, as in `export { charge as pay }`, and renames them all the
/// same where the module exports the same thing by `default` too.
async fn rename_with_importers(
    client: &LspClient,
    renamed: &mut RenameResult,
    new_name: &str,
    snapshots: &HashMap<PathBuf, String>,
) -> Result<(), LspError> {
    let encoding = client.position_encoding().await;
    let keeps_old = format!("{new_name} as ");
    let mut listed = Vec::new();
    for change in &renamed.changes {
        let language = Language::from_path(&change.file);
        let is_read = matches!(language, Language::TypeScript | Language::JavaScript);
        let Some(content) = snapshots.get(&change.file).filter(|_| is_read) else {
            continue;
        };
        for edit in &change.edits {
            let at = (edit.range.start.line + 1, edit.range.start.character + 1);
            if edit.new_text.starts_with(&keeps_old) && is_listed_export(content, language, at) {
                let position = to_lsp_position(at.0, at.1, content, encoding);
                listed.push((change.file.clone(), edit.range.clone(), position));
            }
        }
    }
    for (file, range, position) in listed {
        let result = request_rename(client, &file, position, new_name).await?;
        let snapshots = client.validate_workspace_edit(&result).await?;
        let importers = RenameResult {
            changes: changes_of(&result, encoding, &snapshots)?,
        };
        let is_of_importer = |change: &FileChangeWithEdits, edit: &TextEdit| {
            (&change.file, &edit.range) != (&file, &range)
                && (renamed.changes.iter())
                    .filter(|known| known.file == change.file)
                    .any(|known| known.edits.iter().any(|known| known.range == edit.range))
        };
        let are_renamed = (importers.changes.iter())
            .any(|change| (change.edits.iter()).any(|edit| is_of_importer(change, edit)));
        if !are_renamed {
            continue;
        }
        renamed.add(importers);
        let edits = (renamed.changes.iter_mut())
            .filter(|change| change.file == file)
            .flat_map(|change| &mut change.edits);
        for edit in edits.filter(|edit| edit.range == range) {
            edit.new_text = new_name.to_string();
        }
    }
    Ok(())
}

/// The edits that rename a symbol in the crates or the build `other` stands
/// for. Asked at an import, rust-analyzer gives it an alias there and leaves the
/// declaration, so the uses are asked about in turn until an answer renames
/// that. Where they are imports alone, each takes the new name as it is.
async fn rename_elsewhere(
    client: &LspClient,
    other: &Elsewhere,
    declared: &Location,
    new_name: &str,
) -> Result<RenameResult, LspError> {
    let encoding = client.position_encoding().await;
    let is_rust = Language::from_path(&other.file) == Language::Rust;
    let uses = other.uses.iter().filter(|_| is_rust);
    let places = uses.map(|found| (uri_to_path(&found.uri), found.range.start));
    for (file, position) in std::iter::once((other.file.clone(), other.position)).chain(places) {
        let result = match request_rename(client, &file, position, new_name).await {
            Err(LspError::ServerError { .. }) if is_rust => continue,
            answer => answer?,
        };
        let snapshots = client.validate_workspace_edit(&result).await?;
        let renamed = RenameResult {
            changes: changes_of(&result, encoding, &snapshots)?,
        };
        if renamed.edits(declared) {
            return Ok(renamed);
        }
    }
    rename_as_written(client, &other.uses, new_name).await
}

/// The edits that write `new_name` over each of `uses`.
async fn rename_as_written(
    client: &LspClient,
    uses: &[LspLocation],
    new_name: &str,
) -> Result<RenameResult, LspError> {
    let mut edits: HashMap<&str, Vec<serde_json::Value>> = HashMap::new();
    for found in uses {
        let edit = serde_json::json!({ "range": found.range, "newText": new_name });
        edits.entry(&found.uri).or_default().push(edit);
    }
    let result = serde_json::json!({ "changes": edits });
    let snapshots = client.validate_workspace_edit(&result).await?;
    Ok(RenameResult {
        changes: changes_of(&result, client.position_encoding().await, &snapshots)?,
    })
}
