//! Giving a server the files a question is about.
//!
//! rust-analyzer and tsc answer from the projects they have loaded and say
//! nothing of the rest. rust-analyzer is linked the workspaces that can use a
//! file ([`link_projects`]). tsc is made to hold the workspace's projects
//! ([`hold_projects`]), and of the files beyond, those that may use a symbol
//! are opened here. A file uses a symbol by a name it spells, and the server
//! lists each use it finds, an export or import that renames the symbol among
//! them. So the names are read off its answer, the files that spell a new one
//! are opened, and it is asked again until neither adds anything. Where a use
//! can be written with a name nothing lists, every file beyond is.
//!
//! [`link_projects`]: LspClient::link_projects
//! [`hold_projects`]: LspClient::hold_projects

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::error::LspError;
use crate::infra::ast::{LineStarts, exports_nameless};
use crate::infra::file_filter::FileFilter;
use crate::infra::lsp::client::MAX_OPEN_DOCUMENTS;
use crate::infra::lsp::protocol::{LspLocation, Position, PositionEncoding};
use crate::infra::lsp::{LspClient, WorkspaceScope};
use crate::models::lsp::{IndexingDegradation, path_to_uri};
use crate::models::symbol::{Language, Location};
use crate::services::source_scan::{is_identifier_char, scan, spells_identifier};
use crate::services::symbols::NameWords;

use super::converters::convert_location;
use super::helpers::{parse_location_response, read_file_validated};
use super::position::PositionConverter;

pub(super) const REFERENCES: &str = "textDocument/references";
pub(super) const IMPLEMENTATIONS: &str = "textDocument/implementation";

/// Have the server hold every file that may use the symbol at `position` of
/// `file`, an open document, as its answers to `questions` name the uses.
/// Returns the degradation the answer has where it could not be given them all;
/// `None` for a server that searches the workspace by itself.
pub(super) async fn hold_uses(
    client: &LspClient,
    max_file_size: u64,
    file: &Path,
    position: Position,
    questions: &[&str],
) -> Result<Option<IndexingDegradation>, LspError> {
    if !client.searches_loaded_projects().await {
        return client.link_projects(file, WorkspaceScope::Using).await;
    }
    let beyond = client.hold_projects().await?;
    if beyond.is_empty() {
        return Ok(None);
    }
    let encoding = client.position_encoding().await;
    let mut loader = Loader::new(client, max_file_size);
    loader.load(vec![file.to_path_buf()]).await?;
    let mut known = BTreeSet::new();
    loop {
        let mut uses = Vec::new();
        for question in questions {
            let params = serde_json::json!({
                "textDocument": { "uri": path_to_uri(file) },
                "position": position,
                "context": { "includeDeclaration": true }
            });
            uses.extend(parse_location_response(
                client.request(question, Some(params)).await?,
            )?);
        }
        let Some(names) = names_of(&uses, encoding) else {
            loader.load(beyond.to_vec()).await?;
            break;
        };
        let unseen: Vec<String> = names.difference(&known).cloned().collect();
        if unseen.is_empty() {
            break;
        }
        known.extend(names);
        let spells = move |text: &str| unseen.iter().any(|name| spells_identifier(text, name));
        let spelling = files_whose_text(&beyond, max_file_size, spells).await;
        if !loader.load(spelling).await? {
            break;
        }
    }
    Ok(loader.shortfall().await)
}

/// Have the server hold every file that may declare what a workspace-symbol
/// `query` finds, as [`hold_uses`] does for a symbol's uses. A file of a Cargo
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
        let unlinked = client.unlinked_packages().await?;
        if unlinked.is_empty() {
            return Ok(None);
        }
        let sources = FileFilter::for_paths(client.root(), unlinked)
            .discover_files(Language::Rust.extensions())
            .files;
        let spelling = files_whose_text(&sources, max_file_size, spells).await;
        return Ok((!spelling.is_empty()).then_some(IndexingDegradation::Partial));
    }
    let beyond = client.hold_projects().await?;
    let mut loader = Loader::new(client, max_file_size);
    let spelling = files_whose_text(&beyond, max_file_size, spells).await;
    loader.load(spelling).await?;
    Ok(loader.shortfall().await)
}

/// Those of `files` whose text `matches`, and those over the size cap, whose
/// text may.
async fn files_whose_text(
    files: &[PathBuf],
    max_file_size: u64,
    matches: impl Fn(&str) -> bool + Send + Sync + 'static,
) -> Vec<PathBuf> {
    let scan = scan(
        files.to_vec(),
        max_file_size,
        crate::infra::deadline::current(),
        move |matching: &mut Vec<PathBuf>, file, text| {
            if matches(text) {
                matching.push(file.to_path_buf());
            }
        },
    )
    .await;
    let mut matching: Vec<PathBuf> = scan.gathered.into_iter().flatten().collect();
    matching.extend(scan.oversized);
    matching.sort();
    matching
}

struct Loader<'a> {
    client: &'a LspClient,
    max_file_size: u64,
    given: HashSet<PathBuf>,
    /// Documents opened to hold a project, or a file no project includes.
    open: Vec<String>,
    /// The configuration files of the projects those documents hold.
    held: HashSet<String>,
    left_out: bool,
}

impl<'a> Loader<'a> {
    fn new(client: &'a LspClient, max_file_size: u64) -> Self {
        Self {
            client,
            max_file_size,
            given: HashSet::new(),
            open: Vec::new(),
            held: HashSet::new(),
            left_out: false,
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
            self.left_out = true;
            return Ok(());
        }
        let content = match read_file_validated(file, self.max_file_size).await {
            Ok(content) => content,
            Err(LspError::FileTooLarge { .. }) => {
                self.left_out = true;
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

    /// [`IndexingDegradation::Partial`] where a file was left out, or another
    /// command's documents have closed one of those opened here.
    async fn shortfall(&self) -> Option<IndexingDegradation> {
        (self.left_out || !self.client.holds_open(&self.open).await)
            .then_some(IndexingDegradation::Partial)
    }
}

/// The names the `uses` of a symbol are written with; `None` where a file can
/// use it by a name none of them shows: through a default export or an
/// `export =`, or as a constructor, which is called by the name of its class.
fn names_of(uses: &[LspLocation], encoding: PositionEncoding) -> Option<BTreeSet<String>> {
    let mut converter = PositionConverter::new(encoding);
    let mut by_file: HashMap<PathBuf, Vec<Location>> = HashMap::new();
    for found in uses {
        let location = convert_location(found, &mut converter);
        by_file
            .entry(location.file.clone())
            .or_default()
            .push(location);
    }
    let mut names = BTreeSet::new();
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
            if !is_identifier || matches!(name, "default" | "constructor") {
                return None;
            }
            names.insert(name.to_string());
        }
        let positions = locations.iter().map(|use_| (use_.line, use_.column));
        if exports_nameless(&content, Language::from_path(&file), positions) {
            return None;
        }
    }
    Some(names)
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
            names_of(&uses, PositionEncoding::Utf16)
                .map(|names| names.into_iter().collect::<Vec<_>>())
        };
        for (content, written, name) in [
            (
                "/* 한글 😀 */ export { area as 넓이 };",
                "넓이",
                Some("넓이"),
            ),
            ("const o = { \"$a\": 1 };", "\"$a\"", Some("$a")),
            ("class C { constructor() {} }", "constructor", None),
            ("export { area as default };", "default", None),
            ("export default function area() {}", "area", None),
            ("import \"./area.js\";", "\"./area.js\"", None),
        ] {
            let expected = name.map(|name| vec![name.to_string()]);
            assert_eq!(names(content, written), expected, "{content}");
        }
    }
}
