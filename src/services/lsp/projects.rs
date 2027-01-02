//! Giving a server the files a question is about.
//!
//! A server answers from the projects it has loaded and says nothing of the
//! rest. Most take the projects that can use a file ([`give_projects`]). tsc is
//! made to hold the workspace's projects ([`hold_projects`]), and of the files
//! beyond, those that may use a symbol are opened here. A file uses a symbol by
//! a name it spells, and the server lists each use it finds, an export or
//! import that renames the symbol among them. So the names are read off its
//! answer, the files that spell a new one are opened, and it is asked again
//! until neither adds anything. Where a use can be written with a name nothing
//! lists, every file beyond is.
//!
//! What is still not searched is named with the answer ([`LeftOut`]).
//!
//! [`give_projects`]: LspClient::give_projects
//! [`hold_projects`]: LspClient::hold_projects

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use futures::future::try_join_all;

use crate::error::LspError;
use crate::infra::ast::{LineStarts, is_identifier_char, module_export, names_in};
use crate::infra::file_filter::FileFilter;
use crate::infra::lsp::client::MAX_OPEN_DOCUMENTS;
use crate::infra::lsp::protocol::{LspLocation, Position, PositionEncoding};
use crate::infra::lsp::{LspClient, PackageImport, ProjectScope, WorkspacePackage};
use crate::models::lsp::{IndexingDegradation, LeftOut, LeftOutCause, path_to_uri, uri_to_path};
use crate::models::symbol::{Language, Location};
use crate::services::source_scan::{scan, spells_identifier};
use crate::services::symbols::NameWords;

use super::converters::convert_location;
use super::helpers::{
    parse_definitions, parse_location_response, read_file_validated, to_lsp_position,
};
use super::position::PositionConverter;
use super::qualified::definitions_by_qualifier;

pub(super) const REFERENCES: &str = "textDocument/references";
pub(super) const IMPLEMENTATIONS: &str = "textDocument/implementation";

pub(super) const DEFINITION: &str = "textDocument/definition";
pub(super) const TYPE_DEFINITION: &str = "textDocument/typeDefinition";

/// How many imports, or files, are asked about at once.
pub(super) const CONCURRENT_QUESTIONS: usize = 32;

/// How many places that name it are asked about in one file.
const ASKED_PER_FILE: usize = 5;

/// A symbol whose uses a server is asked for.
#[derive(Clone, Copy)]
pub(super) struct UsesOf<'a> {
    /// An open document.
    pub file: &'a Path,
    pub position: Position,
    /// The requests whose answers name the uses.
    pub questions: &'a [&'a str],
}

impl<'a> UsesOf<'a> {
    /// Its references.
    pub fn references(file: &'a Path, position: Position) -> Self {
        let questions = &[REFERENCES];
        Self {
            file,
            position,
            questions,
        }
    }
}

/// What came of giving a server the files that may use a symbol.
#[derive(Default)]
pub(super) struct GivenUses {
    waited: Option<IndexingDegradation>,
    pub left_out: Vec<LeftOut>,
}

impl GivenUses {
    /// The degradation of an answer about the symbol.
    pub fn degradation(&self) -> Option<IndexingDegradation> {
        let is_short = !self.left_out.is_empty();
        self.waited
            .max(is_short.then_some(IndexingDegradation::Partial))
    }
}

/// Have the server hold every file that may use the symbol.
pub(super) async fn give_uses(
    client: &LspClient,
    max_file_size: u64,
    of: UsesOf<'_>,
) -> Result<GivenUses, LspError> {
    if !client.searches_loaded_projects().await {
        let given = client.give_projects(of.file, ProjectScope::Using).await?;
        let mut files = Vec::new();
        if !given.left_out.is_empty() {
            let names = Names::of(client, of).await?;
            let sources = FileFilter::for_paths(client.root(), given.left_out)
                .discover_files(client.language().extensions())
                .files;
            files = files_matching(&sources, move |text| names.may_be_in(text)).await;
        }
        return Ok(GivenUses {
            waited: given.waited,
            left_out: not_given(files),
        });
    }
    let beyond = client.hold_projects().await?;
    let detached = detached_imports(client, of.file).await?;
    if beyond.is_empty() && detached.is_none() {
        return Ok(GivenUses::default());
    }
    let mut loader = Loader::new(client, max_file_size);
    loader.load(vec![of.file.to_path_buf()]).await?;
    let mut names = Names::default();
    loop {
        let found = Names::of(client, of).await?;
        let unseen = names.add(found);
        if names.is_nameless {
            loader.load(beyond.to_vec()).await?;
            break;
        }
        if unseen.is_empty() {
            break;
        }
        let spells = move |text: &str| unseen.iter().any(|name| spells_identifier(text, name));
        let spelling = files_matching(&beyond, spells).await;
        if !loader.load(spelling).await? {
            break;
        }
    }
    let mut left_out = not_given(loader.shortfall().await);
    if let Some((package, imports)) = detached
        && names.are_exported
    {
        left_out.extend(uses_through(client, of.file, &package, imports, &names).await?);
    }
    Ok(GivenUses {
        waited: None,
        left_out,
    })
}

/// Have the server hold every file that may declare what a workspace-symbol
/// `query` finds, as [`give_uses`] does for a symbol's uses. A file of a Cargo
/// workspace not linked is left out: what spells a word need not be a crate
/// that can be loaded.
pub(super) async fn hold_declarations(
    client: &LspClient,
    max_file_size: u64,
    query: &str,
) -> Result<Option<IndexingDegradation>, LspError> {
    let words = NameWords::of(query);
    let spells = move |text: &str| words.are_spelled_in(text);
    if !client.searches_loaded_projects().await {
        let indexed = client.index_builds().await?.waited;
        let unlinked = client.unlinked_packages().await?;
        if unlinked.is_empty() {
            return Ok(indexed);
        }
        let sources = FileFilter::for_paths(client.root(), unlinked)
            .discover_files(Language::Rust.extensions())
            .files;
        let spelling = files_matching(&sources, spells).await;
        return Ok((!spelling.is_empty()).then_some(IndexingDegradation::Partial));
    }
    let beyond = client.hold_projects().await?;
    let mut loader = Loader::new(client, max_file_size);
    let spelling = files_matching(&beyond, spells).await;
    loader.load(spelling).await?;
    let is_short = !loader.shortfall().await.is_empty();
    Ok(is_short.then_some(IndexingDegradation::Partial))
}

fn not_given(files: Vec<PathBuf>) -> Vec<LeftOut> {
    let cause = LeftOutCause::NotGiven;
    match files.is_empty() {
        true => Vec::new(),
        false => vec![LeftOut { files, cause }],
    }
}

/// Those of `files` whose text `matches`. The size cap is left to the
/// [`Loader`]: a file over it is a gap in the answer only where it matches.
pub(super) async fn files_matching(
    files: &[PathBuf],
    matches: impl Fn(&str) -> bool + Send + Sync + 'static,
) -> Vec<PathBuf> {
    let scan = scan(
        files.to_vec(),
        u64::MAX,
        crate::infra::deadline::current(),
        move |matching: &mut Vec<PathBuf>, file, text| {
            if matches(text) {
                matching.push(file.to_path_buf());
            }
        },
    )
    .await;
    let mut matching: Vec<PathBuf> = scan.gathered.into_iter().flatten().collect();
    matching.sort();
    matching
}

/// An import of a workspace package that does not lead to its source.
struct DetachedImport {
    import: PackageImport,
    /// Whether it leads anywhere, to a declaration the package was built to or
    /// to another copy of the package, and not to nothing, as before an install.
    is_resolved: bool,
}

/// The imports of the package `file` belongs to that do not lead to its
/// source; `None` where all do.
async fn detached_imports(
    client: &LspClient,
    file: &Path,
) -> Result<Option<(WorkspacePackage, Vec<DetachedImport>)>, LspError> {
    let Some((package, imports)) = client.package_imports(file).await else {
        return Ok(None);
    };
    let mut alike: BTreeMap<(String, PathBuf), Vec<PackageImport>> = BTreeMap::new();
    for import in imports {
        let resolution = (import.import.specifier.clone(), import.from.clone());
        alike.entry(resolution).or_default().push(import);
    }
    let alike: Vec<Vec<PackageImport>> = alike.into_values().collect();
    let filter = FileFilter::new(client.root());
    let mut detached = Vec::new();
    for asked in alike.chunks(CONCURRENT_QUESTIONS) {
        let led = try_join_all(asked.iter().map(|imports| async {
            let PackageImport { file, import, .. } = &imports[0];
            let Ok(content) = tokio::fs::read_to_string(file).await else {
                return Ok(None);
            };
            definition(client, file, &content, import.at).await
        }))
        .await?;
        for (imports, led) in asked.iter().zip(led) {
            if let Some(to) = &led {
                let is_own = package.holds(&to.file);
                if is_own && !is_built(&to.file, &filter) {
                    client.note_leads_to_source(&imports[0]).await;
                    continue;
                }
                if !is_own && package.copy_holding(&to.file).is_none() {
                    continue;
                }
            }
            let is_resolved = led.is_some();
            detached.extend(imports.iter().cloned().map(|import| DetachedImport {
                import,
                is_resolved,
            }));
        }
    }
    Ok((!detached.is_empty()).then_some((package, detached)))
}

/// The files that may use a symbol `declaring` holds by one of `names` through
/// `imports` of its package, by what the server makes of the name there.
async fn uses_through(
    client: &LspClient,
    declaring: &Path,
    package: &WorkspacePackage,
    imports: Vec<DetachedImport>,
    names: &Names,
) -> Result<Vec<LeftOut>, LspError> {
    let mut importing: BTreeMap<PathBuf, Vec<DetachedImport>> = BTreeMap::new();
    for import in imports {
        let file = import.import.file.clone();
        importing.entry(file).or_default().push(import);
    }
    let importing: Vec<(PathBuf, Vec<DetachedImport>)> = importing.into_iter().collect();
    let filter = FileFilter::new(client.root());
    let mut unresolved = Vec::new();
    let mut copied: BTreeMap<PathBuf, Vec<PathBuf>> = BTreeMap::new();
    let mut built: Vec<(Location, Vec<PathBuf>)> = Vec::new();
    for asked in importing.chunks(CONCURRENT_QUESTIONS) {
        let leads = try_join_all(
            (asked.iter()).map(|(file, imports)| lead_of(client, package, file, imports, names)),
        )
        .await?;
        for ((file, _), lead) in asked.iter().zip(leads) {
            match lead {
                Lead::Elsewhere => {}
                Lead::Nowhere => unresolved.push(file.clone()),
                Lead::Copy(directory) => copied.entry(directory).or_default().push(file.clone()),
                // Counted with what the answer is about, or another symbol.
                Lead::Package(to) if to.file == declaring || !is_built(&to.file, &filter) => {}
                Lead::Package(to) => match built.iter_mut().find(|(known, _)| *known == to) {
                    Some((_, files)) => files.push(file.clone()),
                    None => built.push((to, vec![file.clone()])),
                },
            }
        }
    }
    let mut left_out: Vec<LeftOut> = built
        .into_iter()
        .map(|(declaration, files)| LeftOut {
            files,
            cause: LeftOutCause::Built { declaration },
        })
        .collect();
    left_out.extend(copied.into_iter().map(|(directory, files)| LeftOut {
        files,
        cause: LeftOutCause::Copied {
            package: package.name.clone(),
            directory,
        },
    }));
    if !unresolved.is_empty() {
        left_out.push(LeftOut {
            files: unresolved,
            cause: LeftOutCause::Unresolved {
                package: package.name.clone(),
            },
        });
    }
    Ok(left_out)
}

/// What a name in an importing file is to the server.
enum Lead {
    /// Something of the file's own or of another package, or it is not there.
    Elsewhere,
    /// Something of an import that leads to nothing.
    Nowhere,
    /// Something of another copy of the package, which lies there.
    Copy(PathBuf),
    /// Something of the package.
    Package(Location),
}

async fn lead_of(
    client: &LspClient,
    package: &WorkspacePackage,
    file: &Path,
    imports: &[DetachedImport],
    names: &Names,
) -> Result<Lead, LspError> {
    let Ok(content) = tokio::fs::read_to_string(file).await else {
        return Ok(Lead::Elsewhere);
    };
    if !names.may_be_in(&content) {
        return Ok(Lead::Elsewhere);
    }
    let has_unresolved = imports.iter().any(|import| !import.is_resolved);
    let defaults = imports
        .iter()
        .filter(|_| names.is_nameless)
        .filter_map(|import| import.import.import.default);
    let named = names_in(&content, Language::from_path(file), &names.known);
    for at in defaults.chain(named.into_iter().take(ASKED_PER_FILE)) {
        match definition(client, file, &content, at).await? {
            None if has_unresolved => return Ok(Lead::Nowhere),
            None => {}
            Some(to) if to.file == file => {
                let is_import = imports.iter().any(|import| {
                    !import.is_resolved && import.import.import.lines.contains(&to.line)
                });
                if is_import {
                    return Ok(Lead::Nowhere);
                }
            }
            Some(to) if package.holds(&to.file) => return Ok(Lead::Package(to)),
            Some(to) => {
                if let Some(directory) = package.copy_holding(&to.file) {
                    return Ok(Lead::Copy(directory));
                }
            }
        }
    }
    Ok(Lead::Elsewhere)
}

/// Whether a package's `file` is made from its source, and not a part of it.
fn is_built(file: &Path, filter: &FileFilter) -> bool {
    let name = file.file_name().and_then(|name| name.to_str());
    let is_declaration = name.is_some_and(|name| {
        [".d.ts", ".d.mts", ".d.cts"]
            .iter()
            .any(|suffix| name.ends_with(suffix))
    });
    is_declaration || filter.is_ignored(file)
}

/// The first of [`definitions`].
async fn definition(
    client: &LspClient,
    file: &Path,
    content: &str,
    at: (u32, u32),
) -> Result<Option<Location>, LspError> {
    let named = definitions(client, file, content, at).await?;
    Ok(named.into_iter().next())
}

/// The definitions of what is at a 1-indexed line and Unicode-scalar column of
/// `file`: those the server names, or else those told by what it is reached through
/// ([`definitions_by_qualifier`]).
pub(super) async fn definitions(
    client: &LspClient,
    file: &Path,
    content: &str,
    at: (u32, u32),
) -> Result<Vec<Location>, LspError> {
    let named = named_by_server(client, DEFINITION, file, content, at).await?;
    if !named.is_empty() {
        return Ok(named);
    }
    let mut converter = PositionConverter::new(client.position_encoding().await);
    let by_qualifier = definitions_by_qualifier(client, file, content, at).await?;
    let located = |location| convert_location(location, &mut converter);
    Ok(by_qualifier.iter().map(located).collect())
}

/// What the server answers `method` with at a 1-indexed line and Unicode-scalar
/// column of `file`; nothing too where it fails to say, which leaves the place
/// out and the answer standing.
pub(super) async fn named_by_server(
    client: &LspClient,
    method: &str,
    file: &Path,
    content: &str,
    (line, column): (u32, u32),
) -> Result<Vec<Location>, LspError> {
    let encoding = client.position_encoding().await;
    let params = serde_json::json!({
        "textDocument": { "uri": path_to_uri(file) },
        "position": to_lsp_position(line, column, content, encoding),
    });
    let mut converter = PositionConverter::new(encoding);
    let named = match client.request(method, Some(params)).await {
        Ok(answer) => parse_definitions(answer, &mut converter)?,
        Err(LspError::ServerError { code, message }) => {
            tracing::debug!(
                "Nothing for {method} at {}:{line}: {message} ({code})",
                file.display()
            );
            return Ok(Vec::new());
        }
        Err(error) => return Err(error),
    };
    let located = |location| convert_location(location, &mut converter);
    Ok(named.iter().map(located).collect())
}

/// The references a server gives for what is at a wire position of `file`.
pub(super) async fn references(
    client: &LspClient,
    file: &Path,
    position: Position,
    include_declaration: bool,
) -> Result<Vec<LspLocation>, LspError> {
    let params = serde_json::json!({
        "textDocument": { "uri": path_to_uri(file) },
        "position": position,
        "context": { "includeDeclaration": include_declaration }
    });
    parse_location_response(client.request(REFERENCES, Some(params)).await?)
}

struct Loader<'a> {
    client: &'a LspClient,
    max_file_size: u64,
    given: HashSet<PathBuf>,
    /// Documents opened to hold a project, or a file no project includes.
    open: Vec<String>,
    /// The configuration files of the projects those documents hold.
    held: HashSet<String>,
    left_out: Vec<PathBuf>,
}

impl<'a> Loader<'a> {
    fn new(client: &'a LspClient, max_file_size: u64) -> Self {
        Self {
            client,
            max_file_size,
            given: HashSet::new(),
            open: Vec::new(),
            held: HashSet::new(),
            left_out: Vec::new(),
        }
    }

    /// Have the server hold the project of each of `files`; whether that gave
    /// it anything it had not been given here.
    async fn load(&mut self, files: Vec<PathBuf>) -> Result<bool, LspError> {
        let opened = self.open.len();
        for file in files {
            if self.given.insert(file.clone()) {
                self.give(&file).await?;
            }
        }
        Ok(self.open.len() > opened)
    }

    async fn give(&mut self, file: &Path) -> Result<(), LspError> {
        if let Some(project) = self.client.project_of(file).await?
            && self.held.contains(&project)
        {
            return Ok(());
        }
        if self.open.len() == MAX_OPEN_DOCUMENTS {
            self.left_out.push(file.to_path_buf());
            return Ok(());
        }
        let content = match read_file_validated(file, self.max_file_size).await {
            Ok(content) => content,
            Err(LspError::FileTooLarge { .. }) => {
                self.left_out.push(file.to_path_buf());
                return Ok(());
            }
            // Neither can the server read a file that is gone or holds no text.
            Err(_) => return Ok(()),
        };
        let uri = path_to_uri(file);
        self.client.sync_document(&uri, &content).await?;
        self.open.push(uri);
        // Asked again: while the file was closed the answer could be another
        // project that reads it, which its being open does not hold.
        self.held.extend(self.client.project_of(file).await?);
        Ok(())
    }

    /// The files left out, and those another command's documents have closed.
    async fn shortfall(self) -> Vec<PathBuf> {
        let mut files = self.left_out;
        files.extend(self.client.closed_among(&self.open).await);
        files.sort();
        files
    }
}

/// The names a symbol is used by.
#[derive(Debug, Default)]
struct Names {
    known: BTreeSet<String>,
    /// Whether a file can use it by a name none of its uses show: through a
    /// default export or an `export =`, or as a constructor, which is called
    /// by the name of its class.
    is_nameless: bool,
    /// Whether another module can import it, as far as its uses show.
    are_exported: bool,
}

impl Names {
    /// The names the server's answers show.
    async fn of(client: &LspClient, of: UsesOf<'_>) -> Result<Self, LspError> {
        let mut uses = Vec::new();
        for question in of.questions {
            let params = serde_json::json!({
                "textDocument": { "uri": path_to_uri(of.file) },
                "position": of.position,
                "context": { "includeDeclaration": true }
            });
            uses.extend(parse_location_response(
                client.request(question, Some(params)).await?,
            )?);
        }
        Ok(Self::written_at(&uses, client.position_encoding().await))
    }

    fn written_at(uses: &[LspLocation], encoding: PositionEncoding) -> Self {
        let mut converter = PositionConverter::new(encoding);
        let mut by_file: HashMap<PathBuf, Vec<Location>> = HashMap::new();
        for found in uses {
            let location = convert_location(found, &mut converter);
            by_file
                .entry(uri_to_path(&found.uri))
                .or_default()
                .push(location);
        }
        let mut names = Self::default();
        for (file, locations) in by_file {
            let Ok(content) = std::fs::read_to_string(&file) else {
                continue;
            };
            let lines = LineStarts::new(&content);
            for location in &locations {
                let end = location.end_line.zip(location.end_column);
                let Some(written) = lines
                    .byte(location.line, location.column)
                    .zip(end.and_then(|(line, column)| lines.byte(line, column)))
                    .and_then(|(start, end)| content.get(start..end))
                else {
                    continue;
                };
                let name = written.trim_matches(|c| matches!(c, '"' | '\'' | '`' | '#'));
                let is_identifier = !name.is_empty()
                    && name
                        .chars()
                        .all(|character| is_identifier_char(character) || character == '$');
                match is_identifier && !matches!(name, "default" | "constructor") {
                    true => _ = names.known.insert(name.to_string()),
                    false => names.is_nameless = true,
                }
            }
            let language = Language::from_path(&file);
            if matches!(language, Language::TypeScript | Language::JavaScript) {
                let positions = locations.iter().map(|use_| (use_.line, use_.column));
                let export = module_export(&content, language, positions);
                names.is_nameless |= export.is_nameless;
                names.are_exported |= export.is_exported;
            }
        }
        names
    }

    /// Add what `other` shows; the names among it that are new.
    fn add(&mut self, other: Self) -> BTreeSet<String> {
        let unseen: BTreeSet<String> = other.known.difference(&self.known).cloned().collect();
        self.known.extend(other.known);
        self.is_nameless |= other.is_nameless;
        self.are_exported |= other.are_exported;
        unseen
    }

    fn may_be_in(&self, text: &str) -> bool {
        self.is_nameless || self.known.iter().any(|name| spells_identifier(text, name))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::infra::lsp::protocol::Range;

    #[test]
    fn a_use_is_followed_by_the_name_written_there() {
        let dir = tempfile::tempdir().unwrap();
        let names = |content: &str, written: &str| {
            let file = dir.path().join("a.ts");
            std::fs::write(&file, content).unwrap();
            let at = content.find(written).unwrap();
            let wire = |byte: usize| content[..byte].encode_utf16().count() as u32;
            let uses = [LspLocation {
                uri: path_to_uri(&file),
                range: Range {
                    start: Position::new(0, wire(at)),
                    end: Position::new(0, wire(at + written.len())),
                },
                origin: None,
            }];
            let found = Names::written_at(&uses, PositionEncoding::Utf16);
            (found.known.into_iter().next(), found.is_nameless)
        };
        for (content, written, name, is_nameless) in [
            (
                "/* 한글 😀 */ export { area as 넓이 };",
                "넓이",
                Some("넓이"),
                false,
            ),
            ("const o = { \"$a\": 1 };", "\"$a\"", Some("$a"), false),
            ("class C { constructor() {} }", "constructor", None, true),
            ("export { area as default };", "default", None, true),
            (
                "export default function area() {}",
                "area",
                Some("area"),
                true,
            ),
            ("import \"./area.js\";", "\"./area.js\"", None, true),
        ] {
            let expected = (name.map(str::to_string), is_nameless);
            assert_eq!(names(content, written), expected, "{content}");
        }
    }
}
