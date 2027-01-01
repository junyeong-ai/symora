//! The member a Python attribute reads, told by what its object is.
//!
//! At an attribute of an instance of a generic `@final` class, as in
//! `token.value`, ty (1.5.0) names nothing unless it is a method being called,
//! and a rename leaves even that call as it is. It does say what the object is,
//! so the attribute is that of the first class which declares it, from that one
//! upwards: its bases are read in the order they are written and each to its end,
//! which differs from Python's order where two of them share one above.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use futures::future::try_join_all;

use crate::error::LspError;
use crate::infra::ast::{
    Object, WrittenName, attribute_of, class_of_attribute, identifier_at, object_of,
    qualified_names, supertypes_of_type,
};
use crate::infra::file_filter::FileFilter;
use crate::infra::lsp::LspClient;
use crate::infra::lsp::protocol::LspLocation;
use crate::models::symbol::{Language, Location};
use crate::services::source_scan::spells_identifier;

use super::beyond::{Beside, Declared};
use super::converters::convert_location;
use super::patterns::written_at;
use super::position::PositionConverter;
use super::projects::{
    CONCURRENT_QUESTIONS, DEFINITION, TYPE_DEFINITION, files_matching, named_by_server,
};

/// An attribute of a class, which `class` is the one to declare.
pub(super) struct Member {
    pub class: Location,
    pub name: WrittenName,
}

/// The attribute `name` of what is of `class`.
pub(super) async fn member_of(
    client: &LspClient,
    class: Location,
    name: &str,
) -> Result<Option<Member>, LspError> {
    let mut pending = vec![class];
    let mut seen = HashSet::new();
    while let Some(class) = pending.pop() {
        let at = (class.line, class.column);
        if !seen.insert((class.file.clone(), at)) {
            continue;
        }
        let Ok(content) = tokio::fs::read_to_string(&class.file).await else {
            continue;
        };
        if let Some(name) = attribute_of(&content, at, name) {
            return Ok(Some(Member { class, name }));
        }
        let bases = supertypes_of_type(&content, Language::Python, at.0, at.1);
        for base in bases.into_iter().flat_map(|bases| bases.names).rev() {
            let base = (base.line, base.column);
            let named = named_by_server(client, DEFINITION, &class.file, &content, base).await?;
            pending.extend(named.into_iter().next());
        }
    }
    Ok(None)
}

/// The definitions of a Python attribute that the server names none of, by what
/// its object is.
pub(super) async fn definitions_by_object(
    client: &LspClient,
    file: &Path,
    content: &str,
    at: (u32, u32),
) -> Result<Vec<LspLocation>, LspError> {
    let mut named = Vec::new();
    if Language::from_path(file) == Language::Python
        && let Some(name) = identifier_at(content, at)
    {
        for Member { class, name } in members_at(client, file, content, at, name).await? {
            let declaring = tokio::fs::read_to_string(&class.file).await?;
            named.push(written_at(client, &class.file, &declaring, &name).await);
        }
    }
    Ok(named)
}

/// The members the attribute at a place may read, one for each class its object
/// may be of.
async fn members_at(
    client: &LspClient,
    file: &Path,
    content: &str,
    at: (u32, u32),
    name: &str,
) -> Result<Vec<Member>, LspError> {
    let (method, object) = match object_of(content, at) {
        Some(Object::Value(object)) => (TYPE_DEFINITION, object),
        Some(Object::Made(class)) => (DEFINITION, class),
        Some(Object::Unnamed) | None => return Ok(Vec::new()),
    };
    let mut members = Vec::new();
    for class in named_by_server(client, method, file, content, object).await? {
        members.extend(member_of(client, class, name).await?);
    }
    Ok(members)
}

/// The uses of what `declared` declares that `known` lacks since their object is
/// of a generic `@final` class, and the files that spell one of an object whose
/// class is not known.
pub(super) async fn uses_through_final_classes(
    client: &LspClient,
    declared: &Declared,
    known: &[LspLocation],
) -> Result<Beside, LspError> {
    let mut beside = Beside::default();
    if declared.language() != Language::Python {
        return Ok(beside);
    }
    let classes = client.final_generic_classes().await;
    if classes.is_empty() {
        return Ok(beside);
    }
    let content = tokio::fs::read_to_string(&declared.at.file).await?;
    let Some(owner) = class_of_attribute(&content, declared.at.line, declared.at.column) else {
        return Ok(beside);
    };
    let owner = Location::point(declared.at.file.clone(), owner.line, owner.column);
    if !is_read_through(client, classes, &declared.name, &owner).await? {
        return Ok(beside);
    }
    let mut converter = PositionConverter::new(client.position_encoding().await);
    let known: HashSet<(PathBuf, u32, u32)> = (known.iter())
        .map(|at| convert_location(at, &mut converter))
        .map(|at| (at.file, at.line, at.column))
        .collect();
    let sources = FileFilter::new(client.root())
        .discover_files(Language::Python.extensions())
        .files;
    let name = declared.name.clone();
    let spelling = files_matching(&sources, move |text| spells_identifier(text, &name)).await;
    for asked in spelling.chunks(CONCURRENT_QUESTIONS) {
        let found =
            (asked.iter()).map(|file| uses_in(client, file, &declared.name, &owner, &known));
        for more in try_join_all(found).await? {
            beside.uses.extend(more.uses);
            beside.unread.extend(more.unread);
        }
    }
    Ok(beside)
}

/// Whether an instance of one of `classes` has the `name` that `owner` declares.
async fn is_read_through(
    client: &LspClient,
    classes: Vec<Location>,
    name: &str,
    owner: &Location,
) -> Result<bool, LspError> {
    if classes.iter().any(|class| class.is_at(owner)) {
        return Ok(true);
    }
    for asked in classes.chunks(CONCURRENT_QUESTIONS) {
        let members = (asked.iter()).map(|class| member_of(client, class.clone(), name));
        let mut members = try_join_all(members).await?.into_iter().flatten();
        if members.any(|member| member.class.is_at(owner)) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The attributes `name` of `file` beside the `known` uses that the server names
/// nothing at and that are what `owner` declares.
async fn uses_in(
    client: &LspClient,
    file: &Path,
    name: &str,
    owner: &Location,
    known: &HashSet<(PathBuf, u32, u32)>,
) -> Result<Beside, LspError> {
    let mut beside = Beside::default();
    let Ok(content) = tokio::fs::read_to_string(file).await else {
        return Ok(beside);
    };
    let mut places = qualified_names(&content, name);
    places.retain(|&(line, column)| !known.contains(&(file.to_path_buf(), line, column)));
    for asked in places.chunks(CONCURRENT_QUESTIONS) {
        let named =
            (asked.iter()).map(|at| named_by_server(client, DEFINITION, file, &content, *at));
        let named = try_join_all(named).await?;
        for (&at, named) in asked.iter().zip(named) {
            if !named.is_empty() {
                continue;
            }
            let members = members_at(client, file, &content, at, name).await?;
            if members.iter().any(|member| member.class.is_at(owner)) {
                let name = WrittenName {
                    name: name.to_string(),
                    line: at.0,
                    column: at.1,
                };
                (beside.uses).push(written_at(client, file, &content, &name).await);
            } else if members.is_empty() && is_made(&content, at) {
                beside.unread.push(file.to_path_buf());
            }
        }
    }
    Ok(beside)
}

/// Whether the object of the attribute at a place is what an expression gives,
/// whose type the server says nowhere.
fn is_made(content: &str, at: (u32, u32)) -> bool {
    matches!(
        object_of(content, at),
        Some(Object::Made(_) | Object::Unnamed)
    )
}
