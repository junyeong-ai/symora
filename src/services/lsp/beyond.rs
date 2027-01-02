//! What a server's own answer about a symbol's uses leaves out.
//!
//! The uses it can be brought to name are added: those in another crate or
//! build ([`elsewhere`]), by a name that an import gives ([`uses_by_alias`]), a C++
//! using-declaration brings in ([`uses_by_using`]) or a C typedef repeats
//! ([`uses_by_typedef`]), through the specializations of a C++ template
//! ([`uses_of_specializations`]), and of a Python attribute where another class
//! assigns it ([`declared_as_one_with`]) or a name is told by what it is reached
//! through ([`uses_by_qualifier`]). Where it reads no use, the files that spell the
//! name are told ([`LeftOutCause::Unread`]), and so are those that give it as a keyword
//! without spelling it ([`LeftOutCause::Given`]) and that write a path to it
//! ([`writing_path`]).

use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};

use crate::error::LspError;
use crate::infra::ast::{
    WrittenName, identifier_at, names_in, parameter_in_overloads, unread_names,
};
use crate::infra::file_filter::FileFilter;
use crate::infra::lsp::LspClient;
use crate::infra::lsp::protocol::{LspLocation, Range};
use crate::models::lsp::{LeftOut, LeftOutCause, path_to_uri, uri_to_path};
use crate::models::symbol::{Language, Location};
use crate::services::source_scan::{scan, spells_identifier};

use super::aliases::uses_by_alias;
use super::attributes::declared_as_one_with;
use super::converters::convert_location;
use super::elsewhere::elsewhere;
use super::helpers::to_lsp_position;
use super::position::PositionConverter;
use super::projects::{definitions, files_matching, references};
use super::qualified::uses_by_qualifier;
use super::specializations::{is_primary_template, uses_of_specializations};
use super::stubs::declared_beside;
use super::unresolved::importing_unresolved;
use super::using_declarations::{uses_by_typedef, uses_by_using};
use super::written_paths::writing_path;

/// A symbol as it is declared.
pub(super) struct Declared {
    pub at: Location,
    /// Its other declarations: in C and C++ that of a class declared ahead of its
    /// definition, where clangd leads from either to the other and from a use to the
    /// definition, and in Python those of [`declared_as_one_with`], of the parameters
    /// of an overloaded function and of a stub ([`declared_beside`]).
    others: Vec<Location>,
    /// Those of `others` that [`declared_beside`] gives.
    pub beside: Vec<Location>,
    pub name: String,
}

impl Declared {
    /// What is at a 1-indexed line and Unicode-scalar column of `file`; `None`
    /// where the server names nothing there, where that has no name to spell,
    /// and in a language whose server's answer was not found to leave out uses.
    pub(super) async fn at(
        client: &LspClient,
        file: &Path,
        content: &str,
        at: (u32, u32),
    ) -> Result<Option<Self>, LspError> {
        let is_checked = matches!(
            Language::from_path(file),
            Language::Python
                | Language::TypeScript
                | Language::JavaScript
                | Language::Rust
                | Language::Go
                | Language::Cpp
        );
        if !is_checked {
            return Ok(None);
        }
        let named = definitions(client, file, content, at).await?;
        let at = match named.into_iter().next() {
            Some(at) => at,
            // In a file of no crate rust-analyzer names not even what is declared there.
            None if client.reads_no_crate_with(file).await? => {
                Location::point(file.to_path_buf(), at.0, at.1)
            }
            None => return Ok(None),
        };
        let Ok(content) = tokio::fs::read_to_string(&at.file).await else {
            return Ok(None);
        };
        let place = (at.line, at.column);
        let Some(name) = identifier_at(&content, place).map(str::to_string) else {
            return Ok(None);
        };
        let mut beside = Vec::new();
        let mut others = match Language::from_path(&at.file) {
            Language::Cpp => {
                // clangd answers of a file that is open alone.
                client
                    .sync_document(&path_to_uri(&at.file), &content)
                    .await?;
                definitions(client, &at.file, &content, place).await?
            }
            Language::Python => {
                let overloads = parameter_in_overloads(&content, place).into_iter();
                let in_file = |(line, column)| Location::point(at.file.clone(), line, column);
                let mut others = declared_as_one_with(client, &at, &content, &name).await?;
                others.extend(overloads.map(in_file));
                beside = declared_beside(&at, &content, &name).await;
                // A class that derives from either is known to the server by that one.
                for at in &beside {
                    let content = tokio::fs::read_to_string(&at.file).await?;
                    others.extend(declared_as_one_with(client, at, &content, &name).await?);
                }
                others.extend(beside.iter().cloned());
                others
            }
            _ => Vec::new(),
        };
        others.retain(|other| !other.is_at(&at));
        Ok(Some(Self {
            at,
            others,
            beside,
            name,
        }))
    }

    /// Whether `at` is where a declaration written twice is written, which is no use of it.
    pub(super) fn is_written_twice_at(&self, at: &Location) -> bool {
        let mut twice = self.beside.iter().chain([&self.at]);
        !self.beside.is_empty() && twice.any(|place| place.is_at(at))
    }

    /// Whether a name that leads to `to` is of what this declares.
    pub(super) fn is_at(&self, to: &Location) -> bool {
        self.places().any(|at| at.is_at(to))
    }

    pub(super) fn places(&self) -> impl Iterator<Item = &Location> {
        std::iter::once(&self.at).chain(&self.others)
    }

    pub(super) fn language(&self) -> Language {
        Language::from_path(&self.at.file)
    }
}

/// Uses the server leaves out, and files that may hold one that is not found.
#[derive(Default)]
pub(super) struct Beside {
    pub uses: Vec<LspLocation>,
    pub unread: Vec<PathBuf>,
    /// Those that may give it as a keyword without spelling it.
    pub given: Vec<PathBuf>,
}

pub(super) struct Beyond {
    pub uses: Vec<LspLocation>,
    pub left_out: Vec<LeftOut>,
}

/// What the references `answered` leave out of the uses of a symbol.
pub(super) async fn beyond(
    client: &LspClient,
    declared: &Declared,
    answered: &[LspLocation],
) -> Result<Beyond, LspError> {
    let mut known = answered.to_vec();
    for other in elsewhere(client, declared, answered).await? {
        add_locations(&mut known, other.uses);
    }
    let by_alias = uses_by_alias(client, declared, &known).await?;
    add_locations(&mut known, by_alias);
    if is_primary_template(declared).await {
        add_locations(&mut known, uses_of_specializations(client, declared).await?);
    }
    let mut left_out = add_by_name(client, declared, &mut known).await?;
    left_out.extend(writing_path(client, declared, &known).await?);
    Ok(Beyond {
        left_out,
        uses: known.split_off(answered.len()),
    })
}

/// Add to the `known` uses those by the symbol's own name that the server leaves
/// out of its references and of a rename alike, and tell of the files that spell
/// it where neither finds one.
pub(super) async fn add_by_name(
    client: &LspClient,
    declared: &Declared,
    known: &mut Vec<LspLocation>,
) -> Result<Vec<LeftOut>, LspError> {
    if declared.language() == Language::Python && !declared.others.is_empty() {
        for at in declared.places() {
            let content = tokio::fs::read_to_string(&at.file).await?;
            let encoding = client.position_encoding().await;
            let position = to_lsp_position(at.line, at.column, &content, encoding);
            add_locations(known, references(client, &at.file, position, true).await?);
        }
    }
    let by_qualifier = uses_by_qualifier(client, declared, known).await?;
    add_locations(known, by_qualifier.uses);
    let by_typedef = uses_by_typedef(client, declared, known).await?;
    add_locations(known, by_typedef);
    let by_using = uses_by_using(client, declared, known).await?;
    add_locations(known, by_using.uses);
    let files = [by_qualifier.unread, by_using.unread].concat();
    let mut left_out = importing_unresolved(client, declared, known).await?;
    left_out.extend(unread(client, declared, known, files).await?);
    left_out.extend((!by_qualifier.given.is_empty()).then_some(LeftOut {
        files: by_qualifier.given,
        cause: LeftOutCause::Given,
    }));
    Ok(left_out)
}

/// Add to `locations` those of `more` it does not hold.
pub(super) fn add_locations(locations: &mut Vec<LspLocation>, more: Vec<LspLocation>) {
    for location in more {
        let is_known = |known: &LspLocation| {
            (&known.uri, known.range.start) == (&location.uri, location.range.start)
        };
        if !locations.iter().any(is_known) {
            locations.push(location);
        }
    }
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

/// The files that spell the name where the server reads no use, beside the
/// `known` ones, with `files` among them. Until it has read the workspace it names
/// nothing anywhere, which says nothing of a file.
async fn unread(
    client: &LspClient,
    declared: &Declared,
    known: &[LspLocation],
    mut files: Vec<PathBuf>,
) -> Result<Option<LeftOut>, LspError> {
    if !client.answers_from_workspace() {
        return Ok(None);
    }
    files.extend(match declared.language() {
        Language::Rust => {
            let mut files = spelling_unbuilt(client, declared, known).await?;
            files.extend(spelling_in_no_crate(client, declared, known).await?);
            files
        }
        Language::Go | Language::Cpp => spelling_unbuilt(client, declared, known).await?,
        _ => Vec::new(),
    });
    files.sort();
    files.dedup();
    Ok((!files.is_empty()).then_some(LeftOut {
        files,
        cause: LeftOutCause::Unread,
    }))
}

/// Those that spell it in a macro's body, or in code a build may leave out. What
/// the server names there is asked of it: a build may take the code in, and
/// clangd finds a name's declaration by its spelling where none does.
async fn spelling_unbuilt(
    client: &LspClient,
    declared: &Declared,
    known: &[LspLocation],
) -> Result<Vec<PathBuf>, LspError> {
    let language = declared.language();
    let name = declared.name.clone();
    let scan = scan(
        client.blind_spots(&name).await,
        u64::MAX,
        crate::infra::deadline::current(),
        move |found: &mut Vec<_>, file, text| {
            if spells_identifier(text, &name) {
                found.push((file.to_path_buf(), unread_names(text, language, &name)));
            }
        },
    )
    .await;
    let mut converter = PositionConverter::new(client.position_encoding().await);
    let known: HashSet<(PathBuf, u32, u32)> = known
        .iter()
        .map(|found| convert_location(found, &mut converter))
        .map(|at| (at.file, at.line, at.column))
        .collect();
    let is_known = |at: &Location| known.contains(&(at.file.clone(), at.line, at.column));
    let mut files = Vec::new();
    for (file, names) in scan.gathered.into_iter().flatten() {
        let mut is_unread = !names.in_macros.is_empty();
        let places = names.in_conditions.into_iter();
        let mut places =
            places.filter(|(line, column)| !known.contains(&(file.clone(), *line, *column)));
        if !is_unread
            && let Some(first) = places.next()
            && let Ok(content) = tokio::fs::read_to_string(&file).await
        {
            // gopls reads a file of another build where it is open alone.
            if language == Language::Go {
                client.sync_document(&path_to_uri(&file), &content).await?;
            }
            for at in std::iter::once(first).chain(places) {
                let named = definitions(client, &file, &content, at).await?;
                is_unread =
                    named.is_empty() || named.iter().any(|to| declared.is_at(to) || is_known(to));
                if is_unread {
                    break;
                }
            }
        }
        if is_unread {
            files.push(file);
        }
    }
    Ok(files)
}

/// Those that spell it in a file of no crate: a module left out by a `#[cfg(…)]`,
/// whoever declares it, or a program that a test hands to the compiler.
async fn spelling_in_no_crate(
    client: &LspClient,
    declared: &Declared,
    known: &[LspLocation],
) -> Result<Vec<PathBuf>, LspError> {
    let using = HashSet::from([declared.at.file.clone()]);
    let packages = client.packages_using(&using).await?;
    let read: HashSet<PathBuf> = known.iter().map(|at| uri_to_path(&at.uri)).collect();
    let mut sources = FileFilter::for_paths(client.root(), packages)
        .discover_files(Language::Rust.extensions())
        .files;
    sources.retain(|file| !read.contains(file));
    let name = declared.name.clone();
    let spelling = files_matching(&sources, move |text| spells_identifier(text, &name)).await;
    let names = BTreeSet::from([declared.name.clone()]);
    let mut files = Vec::new();
    for file in client.in_no_crate(spelling).await? {
        let Ok(content) = tokio::fs::read_to_string(&file).await else {
            continue;
        };
        if let Some(first) = names_in(&content, Language::Rust, &names).first()
            && definitions(client, &file, &content, *first)
                .await?
                .is_empty()
        {
            files.push(file);
        }
    }
    Ok(files)
}
