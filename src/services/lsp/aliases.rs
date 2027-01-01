//! The uses of a symbol by a name an import gives it.
//!
//! `from core import total as t` and `use core::total as t` name the symbol
//! once, and every use after that spells `t`. tsc follows such a name. ty
//! (1.5.0) and rust-analyzer look for the symbol's own, so their answer ends at
//! the import and nothing in it says so. ty answers for the alias where it is
//! asked there. rust-analyzer answers there for the symbol's own name once
//! more, so the places that spell the alias are each asked what they name.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};

use futures::future::try_join_all;

use crate::error::LspError;
use crate::infra::ast::{WrittenName, import_aliases, names_in};
use crate::infra::file_filter::FileFilter;
use crate::infra::lsp::LspClient;
use crate::infra::lsp::protocol::LspLocation;
use crate::models::symbol::{Language, Location};
use crate::services::source_scan::spells_identifier;

use super::beyond::Declared;
use super::converters::convert_location;
use super::helpers::to_lsp_position;
use super::patterns::written_at;
use super::position::PositionConverter;
use super::projects::{CONCURRENT_QUESTIONS, definitions, files_matching, references};

/// The uses of a symbol by every name an import gives it, where `uses` are
/// those by its own.
pub(super) async fn uses_by_alias(
    client: &LspClient,
    declared: &Declared,
    uses: &[LspLocation],
) -> Result<Vec<LspLocation>, LspError> {
    let language = declared.language();
    if !matches!(language, Language::Python | Language::Rust) {
        return Ok(Vec::new());
    }
    let mut known: HashSet<String> = uses.iter().map(place).collect();
    let mut found = Vec::new();
    let mut pending = uses.to_vec();
    while !pending.is_empty() {
        let aliases = aliases_at(client, language, &pending).await;
        pending = Vec::new();
        for asked in aliases.chunks(CONCURRENT_QUESTIONS) {
            let answers = asked.iter().map(|(file, alias)| async move {
                match language {
                    Language::Python => {
                        let content = tokio::fs::read_to_string(file).await?;
                        let encoding = client.position_encoding().await;
                        let at = to_lsp_position(alias.line, alias.column, &content, encoding);
                        references(client, file, at, true).await
                    }
                    _ => places_naming(client, &declared.at, &alias.name).await,
                }
            });
            let new = try_join_all(answers).await?.into_iter().flatten();
            pending.extend(new.filter(|at| known.insert(place(at))));
        }
        found.extend(pending.iter().cloned());
    }
    Ok(found)
}

fn place(at: &LspLocation) -> String {
    let start = &at.range.start;
    format!("{}:{}:{}", at.uri, start.line, start.character)
}

/// The names the imports among `uses` give what they import, each once.
async fn aliases_at(
    client: &LspClient,
    language: Language,
    uses: &[LspLocation],
) -> Vec<(PathBuf, WrittenName)> {
    let mut converter = PositionConverter::new(client.position_encoding().await);
    let mut by_file: BTreeMap<PathBuf, Vec<(u32, u32)>> = BTreeMap::new();
    for found in uses {
        let at = convert_location(found, &mut converter);
        by_file
            .entry(at.file)
            .or_default()
            .push((at.line, at.column));
    }
    let mut aliases = Vec::new();
    for (file, positions) in by_file {
        let Ok(content) = tokio::fs::read_to_string(&file).await else {
            continue;
        };
        for alias in import_aliases(&content, language, positions) {
            aliases.push((file.clone(), alias));
        }
    }
    aliases
}

/// Every place of the workspace that spells `name` and means what `declared`
/// declares.
async fn places_naming(
    client: &LspClient,
    declared: &Location,
    name: &str,
) -> Result<Vec<LspLocation>, LspError> {
    let language = Language::from_path(&declared.file);
    let sources = FileFilter::new(client.root())
        .discover_files(language.extensions())
        .files;
    let spelled = name.to_string();
    let spelling = files_matching(&sources, move |_, text| spells_identifier(text, &spelled)).await;
    let mut found = Vec::new();
    for asked in spelling.chunks(CONCURRENT_QUESTIONS) {
        let named = asked
            .iter()
            .map(|file| places_in(client, file, name, declared));
        found.extend(try_join_all(named).await?.into_iter().flatten());
    }
    Ok(found)
}

/// The places of `file` that spell `name` and mean what `declared` declares.
async fn places_in(
    client: &LspClient,
    file: &Path,
    name: &str,
    declared: &Location,
) -> Result<Vec<LspLocation>, LspError> {
    let Ok(content) = tokio::fs::read_to_string(file).await else {
        return Ok(Vec::new());
    };
    let names = BTreeSet::from([name.to_string()]);
    let mut found = Vec::new();
    for (line, column) in names_in(&content, Language::from_path(file), &names) {
        let leads = definitions(client, file, &content, (line, column)).await?;
        if leads.iter().any(|to| to.is_at(declared)) {
            let name = WrittenName {
                name: name.to_string(),
                line,
                column,
            };
            found.push(written_at(client, file, &content, &name).await);
        }
    }
    Ok(found)
}
