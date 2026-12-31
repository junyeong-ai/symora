//! Asking rust-analyzer about a symbol in every crate that holds it.
//!
//! A file is a module of each crate whose tree names it: a helper the
//! integration tests share is one of every test, and a package that two Cargo
//! workspaces build is a crate of both unless they resolve it alike.
//! rust-analyzer answers a question at a declaration for one of those crates,
//! reports itself ready, and says nothing of the others. At a use it answers
//! for the crate the use is in. So a symbol of such a file is asked about once
//! more in each crate the first answer leaves out, at a use found by its name.

use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};

use futures::future::try_join_all;

use crate::error::LspError;
use crate::infra::ast::{LineStarts, names_in};
use crate::infra::file_filter::FileFilter;
use crate::infra::lsp::LspClient;
use crate::infra::lsp::protocol::{LspLocation, Position};
use crate::models::lsp::{path_to_uri, uri_to_path};
use crate::models::symbol::{Language, Location};
use crate::services::source_scan::{is_identifier_char, spells_identifier};

use super::helpers::{parse_location_response, to_lsp_position};
use super::projects::{CONCURRENT_QUESTIONS, REFERENCES, definitions, files_whose_text};

const PARENT_MODULE: &str = "experimental/parentModule";

/// A use of a symbol in a crate the answer at its declaration leaves out.
pub(super) struct Elsewhere {
    /// The symbol's declaration, the same in each.
    pub declared: Location,
    pub file: PathBuf,
    pub position: Position,
    /// What an answer there names: the uses in every crate built with that
    /// one, without the declaration.
    pub uses: Vec<LspLocation>,
}

/// One use of the symbol at a 1-indexed line and Unicode-scalar column of
/// `file` in each crate left out of an answer given there; none where the
/// server answers for them all.
pub(super) async fn elsewhere(
    client: &LspClient,
    file: &Path,
    content: &str,
    at: (u32, u32),
) -> Result<Vec<Elsewhere>, LspError> {
    if !client.answers_for_one_crate().await {
        return Ok(Vec::new());
    }
    let declared = definitions(client, file, content, at).await?;
    let Some(declared) = declared.into_iter().next() else {
        return Ok(Vec::new());
    };
    let Some(modules) = modules_above(client, &declared.file).await? else {
        return Ok(Vec::new());
    };
    let Some(name) = name_at(&declared).await else {
        return Ok(Vec::new());
    };
    let encoding = client.position_encoding().await;
    let position = to_lsp_position(at.0, at.1, content, encoding);
    let mut counted = files_of(&references(client, file, position).await?);
    counted.insert(declared.file.clone());

    let packages = client.packages_using(&modules).await?;
    let sources = FileFilter::for_paths(client.root(), packages)
        .discover_files(Language::Rust.extensions())
        .files;
    let spelled = name.clone();
    let spelling = files_whose_text(&sources, move |text| spells_identifier(text, &spelled)).await;
    let names = BTreeSet::from([name]);
    let mut found = Vec::new();
    for asked in spelling.chunks(CONCURRENT_QUESTIONS) {
        let uncounted = asked.iter().filter(|file| !counted.contains(*file));
        let uses = try_join_all(uncounted.map(|file| first_use(client, file, &names, &declared)));
        for (file, position) in uses.await?.into_iter().flatten() {
            if counted.contains(&file) {
                continue;
            }
            let uses = references(client, &file, position).await?;
            counted.extend(files_of(&uses));
            counted.insert(file.clone());
            found.push(Elsewhere {
                declared: declared.clone(),
                file,
                position,
                uses,
            });
        }
    }
    Ok(found)
}

/// `file` and the files that declare it or a module above it, where more than
/// one crate may hold it: several places declare one of them, or several
/// workspaces build its package.
async fn modules_above(
    client: &LspClient,
    file: &Path,
) -> Result<Option<HashSet<PathBuf>>, LspError> {
    let mut is_shared = client.may_be_in_several_workspaces(file).await?;
    let mut modules = HashSet::from([file.to_path_buf()]);
    let mut pending = vec![file.to_path_buf()];
    while let Some(module) = pending.pop() {
        let params = serde_json::json!({
            "textDocument": { "uri": path_to_uri(&module) },
            "position": Position::new(0, 0),
        });
        let parents = match client.request(PARENT_MODULE, Some(params)).await {
            Ok(answer) => parse_location_response(answer)?,
            Err(LspError::ServerError { .. }) => {
                is_shared = true;
                continue;
            }
            Err(error) => return Err(error),
        };
        is_shared |= parents.len() > 1;
        for parent in files_of(&parents) {
            // The root of a crate has its manifest above it.
            let is_module = Language::from_path(&parent) == Language::Rust;
            if is_module && modules.insert(parent.clone()) {
                pending.push(parent);
            }
        }
    }
    Ok(is_shared.then_some(modules))
}

/// The first place in `file` that names what `declared` declares.
async fn first_use(
    client: &LspClient,
    file: &Path,
    names: &BTreeSet<String>,
    declared: &Location,
) -> Result<Option<(PathBuf, Position)>, LspError> {
    let Ok(content) = tokio::fs::read_to_string(file).await else {
        return Ok(None);
    };
    for at in names_in(&content, Language::Rust, names) {
        let leads = definitions(client, file, &content, at).await?;
        if leads.iter().any(|to| {
            (&to.file, to.line, to.column) == (&declared.file, declared.line, declared.column)
        }) {
            let encoding = client.position_encoding().await;
            let position = to_lsp_position(at.0, at.1, &content, encoding);
            return Ok(Some((file.to_path_buf(), position)));
        }
    }
    Ok(None)
}

/// The identifier at a declaration; `None` for one that has no name to spell.
async fn name_at(declared: &Location) -> Option<String> {
    let content = tokio::fs::read_to_string(&declared.file).await.ok()?;
    let start = LineStarts::new(&content).byte(declared.line, declared.column)?;
    let rest = &content[start..];
    let end = rest
        .find(|character| !is_identifier_char(character))
        .unwrap_or(rest.len());
    (end > 0).then(|| rest[..end].to_string())
}

async fn references(
    client: &LspClient,
    file: &Path,
    position: Position,
) -> Result<Vec<LspLocation>, LspError> {
    let params = serde_json::json!({
        "textDocument": { "uri": path_to_uri(file) },
        "position": position,
        "context": { "includeDeclaration": false }
    });
    parse_location_response(client.request(REFERENCES, Some(params)).await?)
}

fn files_of(uses: &[LspLocation]) -> HashSet<PathBuf> {
    uses.iter().map(|found| uri_to_path(&found.uri)).collect()
}
