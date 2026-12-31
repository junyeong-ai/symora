use std::path::Path;
use std::sync::Arc;

use crate::error::LspError;
use crate::infra::lsp::LspFeature;
use crate::models::lsp::{Indexed, PrepareRenameResult, RenameResult, path_to_uri};

use super::converters::*;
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

    let Indexed {
        data: (result, encoding, snapshots),
        indexing,
    } = service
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
                let loaded = give_uses(&client, max_file_size, UsesOf::references(&file, position))
                    .await?
                    .degradation();
                let waited = ensure_indexed(&client, &file, manager.root()).await?;
                let indexing = client.indexing_query(waited.max(loaded));
                let params = serde_json::json!({
                    "textDocument": { "uri": uri },
                    "position": position,
                    "newName": new_name
                });
                let result: serde_json::Value = client
                    .request("textDocument/rename", Some(params))
                    .await
                    .map_err(|err| {
                        unsupported_if_unimplemented(err, &manager, &file, LspFeature::Rename)
                    })?;
                let snapshots = client.validate_workspace_edit(&result).await?;
                verify_workspace_edit_target(&file, expected_hash, &snapshots)?;
                Ok(indexing.finish((result, client.position_encoding().await, snapshots)))
            }
        })
        .await?;

    if result.is_null() {
        return Ok(Indexed::new(None, indexing));
    }

    if let Some(kind) = find_resource_operation(&result) {
        return Err(LspError::UnsupportedEdit(format!(
            "Rename requires a file {kind} operation, which symora does not \
             apply. Perform the file operation manually, then rename the \
             remaining references.",
        )));
    }

    let changes = parse_workspace_edit_snapshot(&result, encoding, &snapshots)?;
    Ok(Indexed::new(Some(RenameResult { changes }), indexing))
}
