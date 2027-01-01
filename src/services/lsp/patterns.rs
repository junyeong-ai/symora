//! The uses of a Python attribute as a keyword of a class pattern.
//!
//! ty (1.5.0) names nothing at `price` in `case Item(price=p)` and leaves it out
//! of the attribute's references and of its rename, after which the pattern
//! matches nothing and no error says so. It does name the class, so a keyword
//! is the attribute of the first class that declares it, from that one upwards:
//! its bases are read in the order they are written and each to its end, which
//! differs from Python's order where two of them share one above.

use std::collections::HashSet;
use std::path::Path;

use futures::future::try_join_all;

use crate::error::LspError;
use crate::infra::ast::{
    WrittenName, class_of_attribute, declares_attribute, pattern_keywords, supertypes_of_type,
};
use crate::infra::file_filter::FileFilter;
use crate::infra::lsp::LspClient;
use crate::infra::lsp::protocol::{LspLocation, Range};
use crate::models::lsp::path_to_uri;
use crate::models::symbol::{Language, Location};
use crate::services::source_scan::spells_identifier;

use super::beyond::Declared;
use super::helpers::to_lsp_position;
use super::projects::{CONCURRENT_QUESTIONS, definitions, files_matching};

pub(super) async fn uses_in_patterns(
    client: &LspClient,
    declared: &Declared,
) -> Result<Vec<LspLocation>, LspError> {
    if declared.language() != Language::Python {
        return Ok(Vec::new());
    }
    let content = tokio::fs::read_to_string(&declared.at.file).await?;
    let Some(class) = class_of_attribute(&content, declared.at.line, declared.at.column) else {
        return Ok(Vec::new());
    };
    let owner = Location::point(declared.at.file.clone(), class.line, class.column);
    let sources = FileFilter::new(client.root())
        .discover_files(Language::Python.extensions())
        .files;
    let name = declared.name.clone();
    let spelling = files_matching(&sources, move |_, text| {
        text.contains("case ") && spells_identifier(text, &name)
    })
    .await;
    let mut found = Vec::new();
    for asked in spelling.chunks(CONCURRENT_QUESTIONS) {
        let uses = (asked.iter()).map(|file| keywords_in(client, file, &declared.name, &owner));
        found.extend(try_join_all(uses).await?.into_iter().flatten());
    }
    Ok(found)
}

/// The keywords `name` of `file` that read the attribute `owner` declares.
async fn keywords_in(
    client: &LspClient,
    file: &Path,
    name: &str,
    owner: &Location,
) -> Result<Vec<LspLocation>, LspError> {
    let Ok(content) = tokio::fs::read_to_string(file).await else {
        return Ok(Vec::new());
    };
    let mut found = Vec::new();
    for used in pattern_keywords(&content, name) {
        if is_declared_by(client, file, &content, used.class, name, owner).await? {
            found.push(written_at(client, file, &content, &used.keyword).await);
        }
    }
    Ok(found)
}

/// Whether the attribute `name` of the class written at `class` is the one
/// `owner` declares.
async fn is_declared_by(
    client: &LspClient,
    file: &Path,
    content: &str,
    class: WrittenName,
    name: &str,
    owner: &Location,
) -> Result<bool, LspError> {
    let led = |named: Vec<Location>| named.into_iter().next();
    let first = definitions(client, file, content, (class.line, class.column)).await?;
    let mut pending: Vec<Location> = led(first).into_iter().collect();
    let mut seen = HashSet::new();
    while let Some(class) = pending.pop() {
        if class.is_at(owner) {
            return Ok(true);
        }
        let at = (class.line, class.column);
        if !seen.insert((class.file.clone(), at)) {
            continue;
        }
        let Ok(content) = tokio::fs::read_to_string(&class.file).await else {
            continue;
        };
        if declares_attribute(&content, at, name) {
            return Ok(false);
        }
        let bases = supertypes_of_type(&content, Language::Python, at.0, at.1);
        for base in bases.into_iter().flat_map(|bases| bases.names).rev() {
            let base = (base.line, base.column);
            pending.extend(led(definitions(client, &class.file, &content, base).await?));
        }
    }
    Ok(false)
}

/// The place `name` is written at in `file`, as a server would give it.
pub(super) async fn written_at(
    client: &LspClient,
    file: &Path,
    content: &str,
    name: &WrittenName,
) -> LspLocation {
    let encoding = client.position_encoding().await;
    let end = name.column + name.name.chars().count() as u32;
    let at = |column| to_lsp_position(name.line, column, content, encoding);
    LspLocation {
        uri: path_to_uri(file),
        range: Range::new(at(name.column), at(end)),
        origin: None,
    }
}
