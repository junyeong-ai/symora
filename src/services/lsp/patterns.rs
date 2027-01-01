//! The uses of a Python attribute as a keyword of a class pattern.
//!
//! ty (1.5.0) names nothing at `price` in `case Item(price=p)` and leaves it out
//! of the attribute's references and of its rename, after which the pattern
//! matches nothing and no error says so. It does name the class, whose
//! attribute the keyword is ([`member_of`]).

use std::path::Path;

use futures::future::try_join_all;

use crate::error::LspError;
use crate::infra::ast::{WrittenName, class_of_attribute, pattern_keywords};
use crate::infra::lsp::LspClient;
use crate::infra::lsp::protocol::{LspLocation, Range};
use crate::models::lsp::path_to_uri;
use crate::models::symbol::{Language, Location};

use super::beyond::Declared;
use super::helpers::to_lsp_position;
use super::objects::member_of;
use super::projects::{CONCURRENT_QUESTIONS, definitions};

pub(super) async fn uses_in_patterns(
    client: &LspClient,
    declared: &Declared,
) -> Result<Vec<LspLocation>, LspError> {
    if declared.language() != Language::Python {
        return Ok(Vec::new());
    }
    let spelling = client.blind_spots(&declared.name).await;
    if spelling.is_empty() {
        return Ok(Vec::new());
    }
    let content = tokio::fs::read_to_string(&declared.at.file).await?;
    let Some(class) = class_of_attribute(&content, declared.at.line, declared.at.column) else {
        return Ok(Vec::new());
    };
    let owner = Location::point(declared.at.file.clone(), class.line, class.column);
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
        let class = (used.class.line, used.class.column);
        let named = definitions(client, file, &content, class).await?;
        let Some(class) = named.into_iter().next() else {
            continue;
        };
        let member = member_of(client, class, name).await?;
        if member.is_some_and(|member| member.class.is_at(owner)) {
            found.push(written_at(client, file, &content, &used.keyword).await);
        }
    }
    Ok(found)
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
