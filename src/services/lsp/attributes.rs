//! The attribute of a Python object that several of its classes declare.
//!
//! What a class declares, one below it may set with `self.limit = 5`. That is the
//! same attribute of the same object, and ty (1.5.0) has it be another: whatever is
//! used of the lower class leads to the assignment, and is no reference to what the
//! upper one declares. So the references of each are those of all. A class whose body
//! declares the attribute again overrides it, as it would a method.

use std::collections::HashSet;
use std::path::PathBuf;

use crate::error::LspError;
use crate::infra::ast::{
    ClassAttribute, DeclaredAs, attribute_at, attribute_of, identifier_at, supertypes_of_type,
};
use crate::infra::lsp::LspClient;
use crate::models::symbol::{Language, Location};
use crate::services::source_scan::spells_identifier;

use super::helpers::ProjectSource;
use super::projects::{DEFINITION, IMPLEMENTATIONS, named_by_server};

/// An attribute by the class that declares it, and where.
#[derive(Debug, Clone)]
pub(super) struct Member {
    pub class: Location,
    pub name: Location,
    declared_as: DeclaredAs,
}

impl Member {
    fn of(file: PathBuf, attribute: &ClassAttribute) -> Self {
        let (class, name) = (&attribute.class, &attribute.name);
        Self {
            class: Location::point(file.clone(), class.line, class.column),
            name: Location::point(file, name.line, name.column),
            declared_as: attribute.declared_as,
        }
    }
}

/// The attribute `name` of an instance of `class`: that of the first which declares
/// it, from that one upwards. Bases are read in the order they are written and each
/// to its end, which differs from Python's order where two of them share one above.
pub(super) async fn member_of(
    client: &LspClient,
    class: Location,
    name: &str,
) -> Result<Option<Member>, LspError> {
    first_declaring(client, vec![class], name).await
}

/// The attribute `name` that `class` takes from what is above it.
pub(super) async fn member_above(
    client: &LspClient,
    class: &Location,
    name: &str,
) -> Result<Option<Member>, LspError> {
    let bases = bases_of(client, class).await?;
    first_declaring(client, bases, name).await
}

/// The first of `pending`, taken from its end, that declares `name` or whose bases
/// do.
async fn first_declaring(
    client: &LspClient,
    mut pending: Vec<Location>,
    name: &str,
) -> Result<Option<Member>, LspError> {
    let mut seen = HashSet::new();
    while let Some(class) = pending.pop() {
        let at = (class.line, class.column);
        if !seen.insert((class.file.clone(), at)) {
            continue;
        }
        let Ok(content) = tokio::fs::read_to_string(&class.file).await else {
            continue;
        };
        if let Some(attribute) = attribute_of(&content, at, name) {
            return Ok(Some(Member::of(class.file, &attribute)));
        }
        pending.extend(bases_of(client, &class).await?);
    }
    Ok(None)
}

/// The classes `class` names as its bases, the first of them last.
async fn bases_of(client: &LspClient, class: &Location) -> Result<Vec<Location>, LspError> {
    let Ok(content) = tokio::fs::read_to_string(&class.file).await else {
        return Ok(Vec::new());
    };
    let named = supertypes_of_type(&content, Language::Python, class.line, class.column);
    let mut bases = Vec::new();
    for base in named.into_iter().flat_map(|bases| bases.names).rev() {
        let at = (base.line, base.column);
        let led = named_by_server(client, DEFINITION, &class.file, &content, at).await?;
        bases.extend(led.into_iter().next());
    }
    Ok(bases)
}

/// What a class is derived from whose members are read by a key too, as `Color["RED"]` and
/// `row["total"]` are.
const READ_BY_KEY: [&str; 6] = ["TypedDict", "Enum", "IntEnum", "StrEnum", "Flag", "IntFlag"];

/// Whether the members of `class` are read by a key.
pub(super) async fn is_read_by_key(client: &LspClient, class: &Location) -> Result<bool, LspError> {
    let mut seen = HashSet::new();
    let mut pending = vec![class.clone()];
    while let Some(class) = pending.pop() {
        if !seen.insert((class.file.clone(), class.line)) {
            continue;
        }
        let Ok(content) = tokio::fs::read_to_string(&class.file).await else {
            continue;
        };
        let named = supertypes_of_type(&content, Language::Python, class.line, class.column);
        let names = named.into_iter().flat_map(|bases| bases.names);
        if names
            .into_iter()
            .any(|base| READ_BY_KEY.contains(&base.name.as_str()))
        {
            return Ok(true);
        }
        pending.extend(bases_of(client, &class).await?);
    }
    Ok(false)
}

/// Whether `at`, where the server says a value's type is declared, is that of one it does
/// not know: of what a function gives, where it names the function, or of none.
pub(super) fn is_untyped(at: &Location) -> bool {
    let Ok(content) = std::fs::read_to_string(&at.file) else {
        return true;
    };
    let is_type = supertypes_of_type(&content, Language::Python, at.line, at.column).is_some();
    let name = identifier_at(&content, (at.line, at.column));
    !is_type || matches!(name, Some("Any" | "Unknown"))
}

/// Where else the attribute declared at `at` is declared as the one it is there.
pub(super) async fn declared_as_one_with(
    client: &LspClient,
    at: &Location,
    content: &str,
    name: &str,
) -> Result<Vec<Location>, LspError> {
    let Some(attribute) = attribute_at(content, (at.line, at.column))
        .filter(|attribute| attribute.declared_as != DeclaredAs::Method)
    else {
        return Ok(Vec::new());
    };
    let source = ProjectSource::of(client.root());
    let asked = Member::of(at.file.clone(), &attribute);
    let top = topmost(client, &source, asked, name).await?;
    let mut declared = vec![top.name.clone()];
    let Ok(content) = tokio::fs::read_to_string(&top.class.file).await else {
        return Ok(Vec::new());
    };
    let (file, class) = (&top.class.file, (top.class.line, top.class.column));
    for class in named_by_server(client, IMPLEMENTATIONS, file, &content, class).await? {
        let Ok(content) = tokio::fs::read_to_string(&class.file).await else {
            continue;
        };
        if !source.holds(&class.file) || !spells_identifier(&content, name) {
            continue;
        }
        let own = attribute_of(&content, (class.line, class.column), name);
        if let Some(own) = own.filter(|own| own.declared_as == DeclaredAs::Assigned) {
            let own = Member::of(class.file, &own);
            let place = own.name.clone();
            let above = topmost(client, &source, own, name).await?;
            if above.name.is_at(&top.name) {
                declared.push(place);
            }
        }
    }
    declared.retain(|place| !place.is_at(at));
    Ok(declared)
}

/// The declaration that `member` is the same attribute as: of the class furthest
/// above that the project holds, past each that only assigns it.
async fn topmost(
    client: &LspClient,
    source: &ProjectSource,
    mut member: Member,
    name: &str,
) -> Result<Member, LspError> {
    while member.declared_as == DeclaredAs::Assigned {
        let above = member_above(client, &member.class, name).await?;
        match above {
            Some(above)
                if above.declared_as != DeclaredAs::Method && source.holds(&above.name.file) =>
            {
                member = above;
            }
            _ => break,
        }
    }
    Ok(member)
}
