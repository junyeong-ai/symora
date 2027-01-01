//! The uses of a C or C++ type that clangd has be of what names the type again.
//!
//! After `using shop::Item;` clangd (21.0.0) has every `Item` be of that line, and
//! after `typedef struct node node;` every `node` without `struct`. Asked about the
//! type it names the line and none of them, a rename leaves them as they are, and a
//! class derived from `Item` is no subtype. A typedef's are its references. Those of
//! a using-declaration are in no answer, but what such a name leads to still ends in
//! the type, so each place that spells it is asked where it leads.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};

use futures::future::try_join_all;

use crate::error::LspError;
use crate::infra::ast::{
    WrittenName, is_brought_in_at, names_in, subtype_at, tags_with_typedef, unread_names,
};
use crate::infra::file_filter::FileFilter;
use crate::infra::lsp::LspClient;
use crate::infra::lsp::protocol::LspLocation;
use crate::models::lsp::{path_to_uri, uri_to_path};
use crate::models::symbol::{Language, Location};
use crate::services::source_scan::spells_identifier;

use super::beyond::Declared;
use super::converters::convert_location;
use super::helpers::to_lsp_position;
use super::patterns::written_at;
use super::position::PositionConverter;
use super::projects::{CONCURRENT_QUESTIONS, definitions, files_matching, references};

/// The most files asked where a header brings the name in. clangd has to parse
/// each, and any file that spells the name may include the header.
const MAX_INCLUDING: usize = 32;

#[derive(Default)]
pub(super) struct ByUsing {
    pub uses: Vec<LspLocation>,
    /// The files that spell the name and were not asked.
    pub unasked: Vec<PathBuf>,
}

/// The uses of what `declared` declares that `known` lacks since a
/// using-declaration among them brings its name in.
pub(super) async fn uses_by_using(
    client: &LspClient,
    declared: &Declared,
    known: &[LspLocation],
) -> Result<ByUsing, LspError> {
    let mut found = ByUsing::default();
    if declared.language() != Language::Cpp {
        return Ok(found);
    }
    let mut converter = PositionConverter::new(client.position_encoding().await);
    let known: Vec<Location> = known
        .iter()
        .map(|at| convert_location(at, &mut converter))
        .collect();
    let bringing = files_bringing_in(&known).await;
    let mut files: Vec<PathBuf> = bringing.iter().cloned().collect();
    if bringing.iter().any(|file| !is_unit(file)) {
        let sources = FileFilter::new(client.root())
            .discover_files(Language::Cpp.extensions())
            .files;
        let name = declared.name.clone();
        let spelling = files_matching(&sources, move |text| spells_identifier(text, &name)).await;
        files.extend(spelling.into_iter().filter(|file| !bringing.contains(file)));
        found.unasked = files.split_off(files.len().min(bringing.len() + MAX_INCLUDING));
    }
    for asked in files.chunks(CONCURRENT_QUESTIONS) {
        let uses = asked
            .iter()
            .map(|file| uses_in(client, file, declared, &known));
        found
            .uses
            .extend(try_join_all(uses).await?.into_iter().flatten());
    }
    Ok(found)
}

/// The files where one of `known` stands in a using-declaration.
async fn files_bringing_in(known: &[Location]) -> BTreeSet<PathBuf> {
    let mut bringing = BTreeSet::new();
    let files: BTreeSet<&PathBuf> = known.iter().map(|at| &at.file).collect();
    for file in files {
        let Ok(content) = tokio::fs::read_to_string(file).await else {
            continue;
        };
        let mut uses = known.iter().filter(|at| at.file == *file);
        if uses.any(|at| is_brought_in_at(&content, at.line, at.column)) {
            bringing.insert(file.clone());
        }
    }
    bringing
}

/// Whether `file` is compiled by itself, so that no other sees what it brings in.
fn is_unit(file: &Path) -> bool {
    let extension = file.extension().and_then(|extension| extension.to_str());
    matches!(extension, Some("c" | "cc" | "cpp" | "cxx"))
}

async fn uses_in(
    client: &LspClient,
    file: &Path,
    declared: &Declared,
    known: &[Location],
) -> Result<Vec<LspLocation>, LspError> {
    let Ok(content) = tokio::fs::read_to_string(file).await else {
        return Ok(Vec::new());
    };
    client.sync_document(&path_to_uri(file), &content).await?;
    let known: HashSet<(u32, u32)> = (known.iter())
        .chain([&declared.at])
        .filter(|at| at.file == file)
        .map(|at| (at.line, at.column))
        .collect();
    let names = BTreeSet::from([declared.name.clone()]);
    let mut places = names_in(&content, Language::Cpp, &names);
    places.retain(|place| !known.contains(place));
    let conditional = unread_names(&content, Language::Cpp, &declared.name).in_conditions;
    let mut uses = Vec::new();
    for asked in places.chunks(CONCURRENT_QUESTIONS) {
        let leads = asked
            .iter()
            .map(|at| definitions(client, file, &content, *at));
        let leads = try_join_all(leads).await?;
        for (&at, leads) in asked.iter().zip(leads) {
            let is_use = leads.iter().any(|to| to.is_at(&declared.at));
            if !is_use
                || conditional.contains(&at) && !is_compiled(client, file, &content, at).await?
            {
                continue;
            }
            let name = WrittenName {
                name: declared.name.clone(),
                line: at.0,
                column: at.1,
            };
            uses.push(written_at(client, file, &content, &name).await);
        }
    }
    Ok(uses)
}

/// Whether the build takes in the code at a place. Where it does not, clangd
/// leads a name to whatever is spelled the same, and says nothing of what it is.
async fn is_compiled(
    client: &LspClient,
    file: &Path,
    content: &str,
    (line, column): (u32, u32),
) -> Result<bool, LspError> {
    let params = serde_json::json!({
        "textDocument": { "uri": path_to_uri(file) },
        "position": to_lsp_position(line, column, content, client.position_encoding().await),
    });
    let said: Option<serde_json::Value> =
        client.request("textDocument/hover", Some(params)).await?;
    Ok(said.is_some())
}

/// The uses of a C type by the name a typedef gives it, where that is its own:
/// `node` is the type that `struct node` is after `typedef struct node node;`, and a
/// server has each be a symbol by itself. Asked about either, both are answered.
pub(super) async fn uses_by_typedef(
    client: &LspClient,
    declared: &Declared,
    known: &[LspLocation],
) -> Result<Vec<LspLocation>, LspError> {
    if declared.language() != Language::Cpp {
        return Ok(Vec::new());
    }
    let encoding = client.position_encoding().await;
    let mut converter = PositionConverter::new(encoding);
    let mut named: BTreeMap<PathBuf, HashSet<(u32, u32)>> = BTreeMap::new();
    let places = known.iter().map(|at| convert_location(at, &mut converter));
    for at in places.chain([declared.at.clone()]) {
        let in_file = named.entry(at.file).or_default();
        in_file.insert((at.line, at.column));
    }
    for (file, named) in named {
        let Ok(content) = tokio::fs::read_to_string(&file).await else {
            continue;
        };
        let pairs = tags_with_typedef(&content, &declared.name).into_iter();
        let other = pairs.flat_map(|[tag, alias]| {
            let other = |one, other| named.contains(&one).then_some(other);
            other(tag, alias).or(other(alias, tag))
        });
        if let Some((line, column)) = other.into_iter().next() {
            client.sync_document(&path_to_uri(&file), &content).await?;
            let other = to_lsp_position(line, column, &content, encoding);
            return references(client, &file, other, true).await;
        }
    }
    Ok(Vec::new())
}

/// The types derived from the one declared at a position of `file` by a name that
/// a using-declaration brings in.
pub(super) async fn derived_by_using(
    client: &LspClient,
    file: &Path,
    content: &str,
    at: (u32, u32),
) -> Result<Vec<LspLocation>, LspError> {
    if Language::from_path(file) != Language::Cpp {
        return Ok(Vec::new());
    }
    let Some(declared) = Declared::at(client, file, content, at).await? else {
        return Ok(Vec::new());
    };
    let position = to_lsp_position(at.0, at.1, content, client.position_encoding().await);
    let answered = references(client, file, position, true).await?;
    let mut converter = PositionConverter::new(client.position_encoding().await);
    let mut derived = Vec::new();
    for used in uses_by_using(client, &declared, &answered).await?.uses {
        let file = uri_to_path(&used.uri);
        let Ok(content) = tokio::fs::read_to_string(&file).await else {
            continue;
        };
        let at = convert_location(&used, &mut converter);
        if let Some(subtype) = subtype_at(&content, at.line, at.column) {
            derived.push(written_at(client, &file, &content, &subtype).await);
        }
    }
    Ok(derived)
}
