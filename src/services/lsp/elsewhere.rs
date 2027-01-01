//! Asking a server about a symbol where its first answer does not reach.
//!
//! Two servers answer for one reading of a file and say nothing of the others.
//!
//! - rust-analyzer: a file is a module of each crate whose tree names it. A
//!   helper the integration tests share is one of every test, and a package
//!   that two Cargo workspaces build is a crate of both unless they resolve it
//!   alike. Asked at a declaration, it answers for one of those crates.
//! - gopls: a file belongs to the builds its name and its `//go:build` line
//!   let it into. Asked at a declaration, it answers for the machine's own.
//!
//! Asked at a use, either answers for the crate or the build the use is in. So
//! a symbol is asked about once more in each the first answer leaves out, at a
//! use found by its name.

use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};

use futures::future::try_join_all;

use crate::error::LspError;
use crate::infra::ast::{
    GoInterface, WrittenName, identifier_at, interface_at, methods_named, names_in,
};
use crate::infra::file_filter::FileFilter;
use crate::infra::lsp::LspClient;
use crate::infra::lsp::protocol::{LspLocation, Position};
use crate::models::lsp::{path_to_uri, uri_to_path};
use crate::models::symbol::{Language, Location};
use crate::services::source_scan::spells_identifier;

use super::beyond::Declared;
use super::helpers::{parse_location_response, to_lsp_position};
use super::patterns::written_at;
use super::projects::{
    CONCURRENT_QUESTIONS, DEFINITION, IMPLEMENTATIONS, definitions, files_matching,
    named_by_server, references,
};

const PARENT_MODULE: &str = "experimental/parentModule";

/// A use of a symbol where the answer at its declaration does not reach.
pub(super) struct Elsewhere {
    pub file: PathBuf,
    pub position: Position,
    /// What an answer there names: the uses in every crate or build read with
    /// that one, without the declaration.
    pub uses: Vec<LspLocation>,
}

/// One use of the symbol in each crate or build the references `answered` leave
/// out; none where the server answers for them all.
pub(super) async fn elsewhere(
    client: &LspClient,
    symbol: &Declared,
    answered: &[LspLocation],
) -> Result<Vec<Elsewhere>, LspError> {
    let Declared {
        at: declared, name, ..
    } = symbol;
    let by_crate = client.answers_for_one_crate().await;
    let spelling = match by_crate {
        true => in_crates(client, &declared.file, name).await?,
        false if client.answers_for_one_build().await => in_builds(client, name).await,
        false => Vec::new(),
    };
    let mut counted = files_of(answered);
    counted.insert(declared.file.clone());

    // gopls reads the tree again for each build an open file is of, and the
    // answer for one counts the rest of its files.
    let at_once = if by_crate { CONCURRENT_QUESTIONS } else { 1 };
    let names = BTreeSet::from([name.clone()]);
    let mut found = Vec::new();
    for asked in spelling.chunks(at_once) {
        let uncounted = asked.iter().filter(|file| !counted.contains(*file));
        let uses = try_join_all(uncounted.map(|file| first_use(client, file, &names, declared)));
        for (file, position) in uses.await?.into_iter().flatten() {
            if counted.contains(&file) {
                continue;
            }
            let uses = references(client, &file, position, false).await?;
            counted.extend(files_of(&uses));
            counted.insert(file.clone());
            found.push(Elsewhere {
                file,
                position,
                uses,
            });
        }
    }
    Ok(found)
}

/// What implements the Go interface, or the method of one, that `declared` declares
/// in the files that not every build takes in. gopls (0.25.0) answers for the
/// machine's own, and asked at one of those it says what that implements.
pub(super) async fn implementing_in_other_builds(
    client: &LspClient,
    declared: &Declared,
) -> Result<Vec<LspLocation>, LspError> {
    let mut found = Vec::new();
    if !client.answers_for_one_build().await {
        return Ok(found);
    }
    let content = tokio::fs::read_to_string(&declared.at.file).await?;
    let (method, is_type) = match interface_at(&content, (declared.at.line, declared.at.column)) {
        Some(GoInterface::Type { method }) => (method, true),
        Some(GoInterface::Method(method)) => (method, false),
        None => return Ok(found),
    };
    for file in in_builds(client, &method).await {
        let Ok(content) = tokio::fs::read_to_string(&file).await else {
            continue;
        };
        for declaring in methods_named(&content, &method) {
            client.sync_document(&path_to_uri(&file), &content).await?;
            let at = match is_type {
                true => declaring.receiver,
                false => declaring.at,
            };
            let named = named_by_server(client, IMPLEMENTATIONS, &file, &content, at).await?;
            if !named.iter().any(|of| declared.is_at(of)) {
                continue;
            }
            for at in named_by_server(client, DEFINITION, &file, &content, at).await? {
                let content = tokio::fs::read_to_string(&at.file).await?;
                let Some(name) = identifier_at(&content, (at.line, at.column)) else {
                    continue;
                };
                let name = WrittenName {
                    name: name.to_string(),
                    line: at.line,
                    column: at.column,
                };
                found.push(written_at(client, &at.file, &content, &name).await);
            }
        }
    }
    Ok(found)
}

/// The files that spell `name` in the packages that can use what `declaring`
/// holds, where more than one crate may hold that.
async fn in_crates(
    client: &LspClient,
    declaring: &Path,
    name: &str,
) -> Result<Vec<PathBuf>, LspError> {
    let Some(modules) = modules_above(client, declaring).await? else {
        return Ok(Vec::new());
    };
    let packages = client.packages_using(&modules).await?;
    let sources = FileFilter::for_paths(client.root(), packages)
        .discover_files(Language::Rust.extensions())
        .files;
    let name = name.to_string();
    Ok(files_matching(&sources, move |text| spells_identifier(text, &name)).await)
}

/// The files that spell `name` and that not every build takes in.
async fn in_builds(client: &LspClient, name: &str) -> Vec<PathBuf> {
    let constrained = client.blind_spots(name).await;
    let name = name.to_string();
    files_matching(&constrained, move |text| spells_identifier(text, &name)).await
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

/// The first place in `file` that names what `declared` declares. gopls reads
/// another build for a file of it that is open alone.
async fn first_use(
    client: &LspClient,
    file: &Path,
    names: &BTreeSet<String>,
    declared: &Location,
) -> Result<Option<(PathBuf, Position)>, LspError> {
    let Ok(content) = tokio::fs::read_to_string(file).await else {
        return Ok(None);
    };
    let language = Language::from_path(file);
    if language == Language::Go {
        client.sync_document(&path_to_uri(file), &content).await?;
    }
    for at in names_in(&content, language, names) {
        let leads = definitions(client, file, &content, at).await?;
        if leads.iter().any(|to| to.is_at(declared)) {
            let encoding = client.position_encoding().await;
            let position = to_lsp_position(at.0, at.1, &content, encoding);
            return Ok(Some((file.to_path_buf(), position)));
        }
    }
    Ok(None)
}

fn files_of(uses: &[LspLocation]) -> HashSet<PathBuf> {
    uses.iter().map(|found| uri_to_path(&found.uri)).collect()
}
