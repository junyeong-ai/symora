use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::Instant;

use crate::daemon::params::{FileParams, RenameParams, WorkspaceSymbolParams};
use crate::daemon::protocol::RpcError;
use crate::daemon::wire::{self, RenameResponse, SymbolsResponse};
use crate::models::lsp::FindSymbolsOptions;
use crate::models::symbol::Language;
use crate::services::lsp::LspService;

use super::config::DaemonRuntimeConfig;
use super::context::{ProjectContext, ProjectsMap};
use super::dispatch::{parse_params, to_json};

pub(super) async fn handle_status(
    projects: &ProjectsMap,
    config: &DaemonRuntimeConfig,
    start_time: Instant,
) -> Result<serde_json::Value, RpcError> {
    let contexts: Vec<(PathBuf, u64)> = projects
        .read()
        .await
        .iter()
        .map(|(path, context)| (path.clone(), context.request_count.load(Ordering::Relaxed)))
        .collect();

    let active: Vec<_> = contexts
        .iter()
        .map(|(path, request_count)| {
            serde_json::json!({
                "project": path.display().to_string(),
                "requests": request_count,
            })
        })
        .collect();

    Ok(serde_json::json!({
        "running": true,
        "pid": std::process::id(),
        "uptime_secs": start_time.elapsed().as_secs(),
        "socket_path": config.socket_path.display().to_string(),
        "active_projects": active.len(),
        "projects": active,
    }))
}

pub(super) async fn handle_find_symbols(
    params: &serde_json::Value,
    ctx: &ProjectContext,
) -> Result<serde_json::Value, RpcError> {
    let p: FileParams = parse_params(params)?;

    let options = FindSymbolsOptions {
        include_body: p.body,
        depth: p.depth,
    };

    let symbols = ctx
        .lsp
        .find_symbols(Path::new(&p.file), options)
        .await
        .map_err(RpcError::from)?;

    to_json(SymbolsResponse {
        count: symbols.len(),
        symbols: symbols.iter().map(wire::Symbol::from).collect(),
        // Document symbols are a single-file query; the indexing marker
        // belongs to workspace-dependent answers only.
        indexing: None,
    })
    .map_err(RpcError::from)
}

pub(super) async fn handle_workspace_symbols(
    params: &serde_json::Value,
    ctx: &ProjectContext,
) -> Result<serde_json::Value, RpcError> {
    let p: WorkspaceSymbolParams = parse_params(params)?;

    let language = p
        .language
        .as_deref()
        .map(Language::parse_or_default)
        .unwrap_or(Language::Unknown);

    let result = ctx
        .lsp
        .workspace_symbols(&p.query, language)
        .await
        .map_err(RpcError::from)?;

    to_json(SymbolsResponse {
        count: result.data.len(),
        symbols: result.data.iter().map(wire::Symbol::from).collect(),
        indexing: result.indexing,
    })
    .map_err(RpcError::from)
}

// A rename only COMPUTES workspace edits: the requesting process writes them
// after this response returns, then notes each file written, which lands back
// here. Touching the symbol cache before the bytes change would accomplish
// nothing.

pub(super) async fn handle_rename(
    params: &serde_json::Value,
    ctx: &ProjectContext,
) -> Result<serde_json::Value, RpcError> {
    let p: RenameParams = parse_params(params)?;

    let result = ctx
        .lsp
        .rename(Path::new(&p.file), p.line, p.column, &p.new_name)
        .await
        .map_err(RpcError::from)?;

    to_json(RenameResponse {
        changes: result
            .data
            .map(|result| result.changes.iter().map(wire::FileChange::from).collect()),
        indexing: result.indexing,
        left_out: result.left_out,
    })
    .map_err(RpcError::from)
}

/// Bring the daemon's language layer in line with files the requesting
/// process just wrote: symbol-cache invalidation, workspace-generation
/// bump, and a live server's overlay sync + save — the daemon-side half
/// of the edit flow's `note_files_edited`.
pub(super) async fn handle_note_files_edited(
    params: &serde_json::Value,
    ctx: &ProjectContext,
) -> Result<serde_json::Value, RpcError> {
    let p: crate::daemon::params::EditedFilesParams = parse_params(params)?;

    let paths: Vec<PathBuf> = p.files.iter().map(PathBuf::from).collect();
    ctx.lsp.note_files_edited(&paths).await;
    Ok(serde_json::json!({"noted": true}))
}
