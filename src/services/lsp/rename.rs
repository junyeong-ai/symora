use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::error::LspError;
use crate::infra::lsp::protocol::{Position, PositionEncoding};
use crate::infra::lsp::{LspClient, LspFeature};
use crate::models::lsp::{
    FileChangeWithEdits, Indexed, PrepareRenameResult, RenameResult, path_to_uri, uri_to_path,
};
use crate::models::symbol::Location;

use super::converters::*;
use super::crates::{Elsewhere, elsewhere};
use super::helpers::*;
use super::position::encoded_offset_to_byte;
use super::projects::{UsesOf, give_uses};
use super::service::{DefaultLspService, ensure_indexed};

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
                let given =
                    give_uses(&client, max_file_size, UsesOf::references(&file, position)).await?;
                let waited = ensure_indexed(&client, &file, manager.root()).await?;
                let indexing = client.indexing_query(waited.max(given.degradation()));
                let result = request_rename(&client, &file, position, &new_name)
                    .await
                    .map_err(|err| {
                        unsupported_if_unimplemented(err, &manager, &file, LspFeature::Rename)
                    })?;
                let snapshots = client.validate_workspace_edit(&result).await?;
                verify_workspace_edit_target(&file, expected_hash, &snapshots)?;
                if result.is_null() {
                    return Ok(indexing.finish(None));
                }
                let encoding = client.position_encoding().await;
                let mut changes = changes_of(&result, encoding, &snapshots)?;
                for other in elsewhere(&client, &file, &content, (line, column)).await? {
                    // An alias is renamed where it is written alone.
                    if !renames(&changes, &other.declared) {
                        break;
                    }
                    let more = rename_elsewhere(&client, &other, &new_name).await?;
                    add_changes(&mut changes, more);
                }
                Ok(indexing
                    .finish(Some(RenameResult { changes }))
                    .leaving_out(given.left_out))
            }
        })
        .await
}

async fn request_rename(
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
    client.request("textDocument/rename", Some(params)).await
}

fn changes_of(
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

/// The edits that rename a symbol in the crates `other` stands for. Asked at
/// an import, rust-analyzer gives it an alias there and leaves the declaration,
/// so the uses are asked about in turn until an answer renames that. Where they
/// are imports alone, each takes the new name as it is.
async fn rename_elsewhere(
    client: &LspClient,
    other: &Elsewhere,
    new_name: &str,
) -> Result<Vec<FileChangeWithEdits>, LspError> {
    let encoding = client.position_encoding().await;
    let uses = other.uses.iter();
    let places = uses.map(|found| (uri_to_path(&found.uri), found.range.start));
    for (file, position) in places {
        let result = match request_rename(client, &file, position, new_name).await {
            Err(LspError::ServerError { .. }) => continue,
            answer => answer?,
        };
        let snapshots = client.validate_workspace_edit(&result).await?;
        let changes = changes_of(&result, encoding, &snapshots)?;
        if renames(&changes, &other.declared) {
            return Ok(changes);
        }
    }
    let mut edits: HashMap<&str, Vec<serde_json::Value>> = HashMap::new();
    for found in &other.uses {
        let edit = serde_json::json!({ "range": found.range, "newText": new_name });
        edits.entry(&found.uri).or_default().push(edit);
    }
    let result = serde_json::json!({ "changes": edits });
    let snapshots = client.validate_workspace_edit(&result).await?;
    changes_of(&result, encoding, &snapshots)
}

/// Whether `changes` rename what `declared` declares.
fn renames(changes: &[FileChangeWithEdits], declared: &Location) -> bool {
    let mut declaring = changes.iter().filter(|change| change.file == declared.file);
    declaring.any(|change| {
        let mut starts = change.edits.iter().map(|edit| &edit.range.start);
        starts
            .any(|start| (start.line + 1, start.character + 1) == (declared.line, declared.column))
    })
}

/// Add to `changes` the edits of `more` it does not hold.
fn add_changes(changes: &mut Vec<FileChangeWithEdits>, more: Vec<FileChangeWithEdits>) {
    for change in more {
        let Some(known) = changes.iter_mut().find(|known| known.file == change.file) else {
            changes.push(change);
            continue;
        };
        for edit in change.edits {
            if !known.edits.iter().any(|known| known.range == edit.range) {
                known.edits.push(edit);
            }
        }
    }
}
