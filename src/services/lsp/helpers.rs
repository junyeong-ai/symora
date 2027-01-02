use std::path::{Path, PathBuf};

use std::collections::{BTreeSet, HashMap, HashSet};

use crate::error::LspError;
use crate::infra::ast::{is_brought_in_at, name_given_to};
use crate::infra::file_filter::FileFilter;
use crate::infra::lsp::protocol::{LspLocation, Position, PositionEncoding, error_codes};
use crate::infra::lsp::{
    LspClient, LspFeature, LspManager, SupportLevel, get_alternative_suggestion, get_support_level,
};
use crate::models::lsp::{LeftOut, LeftOutCause, uri_to_path};
use crate::models::symbol::{Language, Location, Symbol, SymbolKind};

use super::position::{PositionConverter, scalar_to_wire};

pub(super) async fn read_file_validated(
    file: &Path,
    max_file_size: u64,
) -> Result<String, LspError> {
    use tokio::io::AsyncReadExt;

    let max_size = max_file_size;
    let mut f = tokio::fs::File::open(file).await?;
    let metadata = f.metadata().await?;
    let file_size = metadata.len();

    if max_size != u64::MAX && file_size > max_size {
        return Err(LspError::FileTooLarge {
            path: file.display().to_string(),
            size_mb: file_size / 1024 / 1024,
            limit_mb: max_size / 1024 / 1024,
        });
    }

    // Pre-allocate buffer and read entire file
    let mut bytes = Vec::with_capacity(file_size as usize);
    f.read_to_end(&mut bytes).await?;

    // A null byte in the first 8KB is the same cheap test git uses to call a
    // file binary, and it settles the common case without decoding megabytes.
    let check_len = bytes.len().min(8192);
    let not_text = || LspError::FileNotText {
        path: file.display().to_string(),
    };
    if bytes[..check_len].contains(&0) {
        return Err(not_text());
    }

    String::from_utf8(bytes).map_err(|_| not_text())
}

pub(super) fn verify_document_snapshot(
    file: &Path,
    content: &str,
    expected_hash: u64,
) -> Result<(), LspError> {
    if crate::infra::hash_content(content) != expected_hash {
        return Err(LspError::ServerError {
            code: error_codes::CONTENT_MODIFIED,
            message: format!(
                "Edit request document changed: {}. Request fresh edits.",
                file.display()
            ),
        });
    }
    Ok(())
}

pub(super) fn verify_workspace_edit_target(
    file: &Path,
    expected_hash: u64,
    snapshots: &std::collections::HashMap<PathBuf, String>,
) -> Result<(), LspError> {
    let canonical = file.canonicalize()?;
    let mut found = false;
    for (path, content) in snapshots {
        if path == file || path.canonicalize()? == canonical {
            verify_document_snapshot(file, content, expected_hash)?;
            found = true;
        }
    }
    if !found {
        verify_document_snapshot(file, &std::fs::read_to_string(file)?, expected_hash)?;
    }
    Ok(())
}

pub(super) async fn read_line_streaming(file: &Path, target_line: u32) -> Option<String> {
    use tokio::io::{AsyncBufReadExt, BufReader};

    let file = tokio::fs::File::open(file).await.ok()?;
    let reader = BufReader::new(file);
    let mut lines = reader.lines();
    let mut line_num = 0u32;

    while let Ok(Some(line)) = lines.next_line().await {
        if line_num == target_line {
            return Some(line);
        }
        line_num += 1;
    }

    None
}

/// Build an LSP request position from a symora-native 1-indexed scalar
/// `(line, column)`, encoding the column for the wire so a position after a
/// non-BMP char on the line lands where the server expects it.
pub(super) fn to_lsp_position(
    line: u32,
    column: u32,
    content: &str,
    encoding: PositionEncoding,
) -> Position {
    let line0 = line.saturating_sub(1);
    let line_text = content.lines().nth(line0 as usize).unwrap_or("");
    let character = scalar_to_wire(encoding, line_text, column.saturating_sub(1));
    Position::new(line0, character)
}

/// The `FeatureNotSupported` error for a feature, naming the server and a
/// working alternative — the one place that shape is built, shared by the
/// live pre-flight gate and the post-flight reclassifier.
pub(super) fn unsupported_error(
    manager: &LspManager,
    file: &Path,
    feature: LspFeature,
) -> LspError {
    let lang = Language::from_path(file);
    LspError::feature_not_supported(
        lang,
        manager
            .config(lang)
            .map_or("unknown", |config| &config.display_name),
        feature.display_name(),
        &get_alternative_suggestion(lang, feature),
    )
}

/// Pre-flight gate that consults the live server. The static table is only a
/// hint: when it says None but the connected server advertises the provider,
/// the request proceeds. This turns a static false-negative into a correct
/// attempt; it never refuses a server the caps advertise, and never downgrades
/// a statically-supported feature — a stale supported row costs one request,
/// whose -32601 `unsupported_if_unimplemented` reports as this same error.
pub(super) async fn check_feature_support_live(
    manager: &LspManager,
    client: &LspClient,
    file: &Path,
    feature: LspFeature,
) -> Result<(), LspError> {
    let lang = Language::from_path(file);
    if get_support_level(lang, feature) != SupportLevel::None
        || client.feature_advertised(feature).await
    {
        return Ok(());
    }
    Err(unsupported_error(manager, file, feature))
}

/// Post-flight reclassifier for a request the server rejected as JSON-RPC
/// MethodNotFound: the server has just stated it lacks `feature`, so the error
/// becomes the same `FeatureNotSupported` the gates build, naming the server
/// and the alternative, whatever the static table claimed. Every other error
/// passes through unchanged.
pub(super) fn unsupported_if_unimplemented(
    err: LspError,
    manager: &LspManager,
    file: &Path,
    feature: LspFeature,
) -> LspError {
    match err {
        LspError::ServerError { code, .. } if code == error_codes::METHOD_NOT_FOUND => {
            unsupported_error(manager, file, feature)
        }
        other => other,
    }
}

pub(super) fn find_project_entry(
    root: &Path,
    language: Language,
    config: &crate::config::LspRuntimeConfig,
) -> Option<PathBuf> {
    if let Some(custom_files) = config.entry_files_for(language) {
        for pattern in custom_files {
            if pattern.contains('*') {
                if let Some(found) = find_file_by_glob(root, pattern) {
                    return Some(found);
                }
            } else {
                let path = root.join(pattern);
                if path.exists() {
                    return Some(path);
                }
            }
        }
    }

    let config_files: &[&str] = match language {
        Language::TypeScript | Language::JavaScript | Language::Vue => &[
            "tsconfig.json",
            "jsconfig.json",
            "angular.json",
            "next.config.js",
            "next.config.mjs",
            "next.config.ts",
            "nuxt.config.ts",
            "nuxt.config.js",
            "vite.config.ts",
            "vite.config.js",
            "package.json",
            "turbo.json",
            "nx.json",
            "lerna.json",
            "pnpm-workspace.yaml",
        ],
        Language::Python => &[
            "pyproject.toml",
            "setup.py",
            "setup.cfg",
            "poetry.lock",
            "uv.lock",
            "pdm.lock",
        ],
        Language::Rust => &["Cargo.toml"],
        Language::Go => &["go.work", "go.mod"],
        Language::Cpp => &["CMakeLists.txt", "meson.build", "Makefile"],
        Language::Zig => &["build.zig"],
        Language::Java | Language::Kotlin => &[
            "settings.gradle.kts",
            "settings.gradle",
            "build.gradle.kts",
            "build.gradle",
            "pom.xml",
            "WORKSPACE",
        ],
        Language::Scala => &[
            "build.sbt",
            "settings.gradle.kts",
            "settings.gradle",
            "build.gradle.kts",
            "build.gradle",
            "pom.xml",
        ],
        Language::Clojure => &["deps.edn", "project.clj"],
        Language::CSharp => &["*.sln", "*.csproj", "global.json"],
        Language::FSharp => &["*.sln", "*.fsproj", "global.json"],
        Language::Ruby => &["Gemfile", "*.gemspec", "Rakefile"],
        Language::PHP => &["composer.json"],
        Language::Perl => &["Makefile.PL", "cpanfile", "dist.ini"],
        Language::Lua => &["*.rockspec"],
        Language::Bash => &["Makefile"],
        Language::PowerShell => &["*.psd1"],
        Language::Haskell => &["package.yaml", "*.cabal", "stack.yaml", "cabal.project"],
        Language::Elixir => &["mix.exs"],
        Language::Erlang => &["rebar.config", "Makefile"],
        Language::OCaml => &["dune-project", "*.opam"],
        Language::Elm => &["elm.json"],
        Language::Swift => &["Package.swift", "*.xcodeproj", "*.xcworkspace"],
        Language::Dart => &["pubspec.yaml"],
        Language::Terraform => &["*.tf"],
        Language::Nix => &["flake.nix", "shell.nix", "default.nix"],
        Language::Julia => &["Project.toml"],
        Language::R => &["DESCRIPTION", "*.Rproj"],
        Language::Fortran => &["CMakeLists.txt", "Makefile"],
        Language::Markdown | Language::Yaml | Language::Toml | Language::Rego => &[],
        _ => &[],
    };

    for pattern in config_files {
        if pattern.contains('*') {
            if let Some(found) = find_file_by_glob(root, pattern) {
                return Some(found);
            }
        } else {
            let path = root.join(pattern);
            if path.exists() {
                return Some(path);
            }
        }
    }

    find_first_file(root, language)
}

fn find_file_by_glob(root: &Path, pattern: &str) -> Option<PathBuf> {
    let entries = std::fs::read_dir(root).ok()?;
    let pattern_suffix = pattern.trim_start_matches('*');

    for entry in entries.filter_map(Result::ok) {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str.ends_with(pattern_suffix) {
            return Some(entry.path());
        }
    }
    None
}

pub(super) fn find_first_file(root: &Path, language: Language) -> Option<PathBuf> {
    let filter = FileFilter::new(root);
    let extensions = language.extensions();
    let files = filter.discover_files(extensions).files;
    files.into_iter().next()
}

/// A definition-shaped answer — `Location`, `Location[]`, `LocationLink[]`
/// or `null` — read as the locations it names, none for `null`. An answer of
/// no such shape is the server's protocol failure, as an undecodable answer
/// to any other request is, never an answer that names nothing. What lies in a
/// file that is gone is left out ([`is_gone`]).
pub(super) fn parse_location_response(
    result: serde_json::Value,
) -> Result<Vec<LspLocation>, LspError> {
    use crate::infra::lsp::protocol::LocationLink;
    use serde_json::{Value, from_value};

    let link = |value: &Value| value.get("targetUri").is_some();
    let read = match &result {
        Value::Null => return Ok(Vec::new()),
        Value::Array(items) if items.first().is_some_and(link) => {
            from_value::<Vec<LocationLink>>(result)
                .map(|links| links.iter().map(LocationLink::to_location).collect())
        }
        Value::Array(_) => from_value::<Vec<LspLocation>>(result),
        single if link(single) => {
            from_value::<LocationLink>(result).map(|link| vec![link.to_location()])
        }
        _ => from_value::<LspLocation>(result).map(|location| vec![location]),
    };
    let mut named = read.map_err(|error| LspError::Protocol(error.to_string()))?;
    let mut known = HashMap::new();
    named.retain(|at| {
        !*known
            .entry(at.uri.clone())
            .or_insert_with(|| is_gone(&at.uri))
    });
    Ok(named)
}

/// [`parse_location_response`] of an answer that names definitions, each where
/// its name is written ([`place_at_names`]). clangd (21.0.0) names the
/// using-declaration that brings a name in before what the name is of, which alone is
/// declared.
pub(super) fn parse_definitions(
    answer: serde_json::Value,
    converter: &mut PositionConverter,
) -> Result<Vec<LspLocation>, LspError> {
    let mut named = parse_location_response(answer)?;
    if named.len() > 1 {
        let (brought_in, declared): (Vec<_>, Vec<_>) =
            (named.into_iter()).partition(|at| is_brought_in(at, converter));
        named = match declared.is_empty() {
            true => brought_in,
            false => declared,
        };
    }
    place_at_names(&mut named, converter);
    Ok(named)
}

/// Have each of the `declared` places start where its name does. ty (1.5.0) gives all
/// of `self.price` for an attribute that is only assigned so, and tsc (7.1.2) the
/// function itself for a member that is assigned one.
pub(super) fn place_at_names(declared: &mut [LspLocation], converter: &mut PositionConverter) {
    for at in declared {
        let file = uri_to_path(&at.uri);
        at.range.start = match Language::from_path(&file) {
            Language::Python => converter.last_name(&file, &at.range),
            Language::TypeScript | Language::JavaScript => {
                name_given_at(&file, &at.range.start, converter)
            }
            _ => continue,
        };
    }
}

fn is_brought_in(at: &LspLocation, converter: &mut PositionConverter) -> bool {
    let file = uri_to_path(&at.uri);
    if Language::from_path(&file) != Language::Cpp {
        return false;
    }
    let start = &at.range.start;
    let column = converter.scalar_offset(&file, start.line, start.character) + 1;
    std::fs::read_to_string(&file)
        .is_ok_and(|content| is_brought_in_at(&content, start.line + 1, column))
}

/// Where the name stands of what begins at `at` in a TypeScript or JavaScript
/// `file`: there, unless it has none of its own ([`name_given_to`]).
pub(super) fn name_given_at(
    file: &Path,
    at: &Position,
    converter: &mut PositionConverter,
) -> Position {
    let column = converter.scalar_offset(file, at.line, at.character) + 1;
    let given = std::fs::read_to_string(file).ok().and_then(|content| {
        let language = Language::from_path(file);
        let (line, column) = name_given_to(&content, language, (at.line + 1, column))?;
        Some(to_lsp_position(
            line,
            column,
            &content,
            converter.encoding(),
        ))
    });
    given.unwrap_or(*at)
}

/// Whether `uri` names a file that is not on disk. clangd goes on naming one
/// for as long as a compilation database lists it.
pub(super) fn is_gone(uri: &str) -> bool {
    uri.starts_with("file:") && !uri_to_path(uri).exists()
}

pub(super) fn create_file_level_symbol(file: &Path) -> Symbol {
    let name = file
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("unknown")
        .to_string();

    Symbol::new(
        name,
        SymbolKind::File,
        Location::point(file.to_path_buf(), 1, 1),
    )
}

pub fn dedup_symbols(symbols: Vec<Symbol>) -> Vec<Symbol> {
    let mut seen = HashSet::new();
    symbols
        .into_iter()
        .filter(|s| {
            let key = (
                s.name.clone(),
                s.kind,
                s.location.file.clone(),
                s.location.line,
                s.location.column,
            );
            seen.insert(key)
        })
        .collect()
}

/// Source-priority tier for a navigation candidate, best first. `Ignored` is
/// inside the project but left out of it by its ignore rules (`node_modules/`,
/// `target/`, …); `External` is outside the project root entirely.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum SourceTier {
    Project,
    Ignored,
    External,
}

/// Which files are source of the project itself, rather than a dependency or a
/// build output kept under its root or a file outside it: those its ignore
/// rules leave, so that a server's answer and a walk of the tree agree. Hidden
/// ones count, since a server that names one has read it as source.
pub(crate) struct ProjectSource {
    root: PathBuf,
    rules: FileFilter,
}

impl ProjectSource {
    pub(crate) fn of(root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
            rules: FileFilter::for_paths(root, vec![root.to_path_buf()]),
        }
    }

    pub(crate) fn holds(&self, path: &Path) -> bool {
        self.tier(path) == SourceTier::Project
    }

    /// Take out of `uses`, each at a `place`, those the project does not hold
    /// as source, and name their files. The declaration `asked` about is no
    /// use of itself.
    pub(super) fn narrow<T>(
        &self,
        uses: &mut Vec<T>,
        place: impl Fn(&T) -> &Location,
        (file, line, column): (&Path, u32, u32),
    ) -> Option<LeftOut> {
        let mut files = BTreeSet::new();
        uses.retain(|found| {
            let at = place(found);
            let is_source = self.holds(&at.file);
            if !is_source && !at.covers(file, line, column) {
                files.insert(at.file.clone());
            }
            is_source
        });
        (!files.is_empty()).then(|| LeftOut {
            files: files.into_iter().collect(),
            cause: LeftOutCause::NotSource,
        })
    }

    fn tier(&self, path: &Path) -> SourceTier {
        if !path.starts_with(&self.root) {
            SourceTier::External
        } else if self.rules.is_ignored(path) {
            SourceTier::Ignored
        } else {
            SourceTier::Project
        }
    }
}

/// The index of the definition candidate, among those at `uris`, that
/// navigation follows, by source priority: in-project source beats
/// vendored/generated paths inside the project, which beat locations outside
/// it. Within a tier, a TS/JS implementation beats its `.d.ts` declaration.
/// A lone vendored or external candidate is still chosen — a real location
/// is more honest than an empty result (invariant #4).
pub(super) fn select_best_definition<'a>(
    uris: impl IntoIterator<Item = &'a str>,
    project_root: &Path,
) -> Option<usize> {
    let source = ProjectSource::of(project_root);
    // On ties `min_by_key` keeps the first candidate, preserving server order.
    uris.into_iter()
        .enumerate()
        .min_by_key(|(_, uri)| (source.tier(&uri_to_path(uri)), uri.ends_with(".d.ts")))
        .map(|(index, _)| index)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// Each shape a definition request may be answered with names its
    /// locations, `null` none; an answer of no such shape fails as the
    /// server's protocol failure, since read as none it would say the symbol
    /// has no definition. A file that is gone holds none.
    #[test]
    fn a_location_answer_of_no_location_shape_is_a_protocol_failure() {
        use serde_json::json;
        let file = tempfile::NamedTempFile::new().unwrap();
        let here = crate::models::lsp::path_to_uri(file.path());
        let range =
            json!({"start": {"line": 1, "character": 4}, "end": {"line": 1, "character": 9}});
        let origin =
            json!({"start": {"line": 5, "character": 11}, "end": {"line": 5, "character": 16}});
        let location = json!({"uri": here, "range": range});
        let link = json!({
            "targetUri": here,
            "targetRange": {"start": {"line": 0, "character": 0}, "end": {"line": 2, "character": 0}},
            "targetSelectionRange": range,
            "originSelectionRange": origin,
        });
        let read = |answer: serde_json::Value| {
            parse_location_response(answer).map(|locations| {
                locations
                    .into_iter()
                    .map(|l| {
                        (
                            l.uri,
                            l.range.start.line,
                            l.range.start.character,
                            l.origin.is_some(),
                        )
                    })
                    .collect::<Vec<_>>()
            })
        };
        let named = vec![(here.clone(), 1, 4, false)];
        let linked = vec![(here.clone(), 1, 4, true)];
        assert_eq!(read(json!(null)).unwrap(), []);
        assert_eq!(read(json!([])).unwrap(), []);
        assert_eq!(read(location.clone()).unwrap(), named);
        assert_eq!(read(json!([location.clone()])).unwrap(), named);
        assert_eq!(read(link.clone()).unwrap(), linked);
        assert_eq!(read(json!([link])).unwrap(), linked);
        let gone = json!({"uri": "file:///gone/a.py", "range": range});
        assert_eq!(read(json!([gone, location])).unwrap(), named);

        for malformed in [
            json!([{"targetUri": here}]),
            json!({"targetUri": here}),
            json!([{"range": range}]),
            json!([1]),
            json!(here),
            json!(true),
        ] {
            assert!(
                matches!(read(malformed.clone()), Err(LspError::Protocol(_))),
                "{malformed} read as {:?}",
                read(malformed.clone())
            );
        }
    }

    #[test]
    fn edit_response_keeps_the_request_baseline_after_an_overlay_refresh() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("main.go");
        let request_content = "abc()\n";
        std::fs::write(&file, request_content).unwrap();
        let expected_hash = crate::infra::hash_content(request_content);
        let mut snapshots =
            std::collections::HashMap::from([(file.to_path_buf(), request_content.to_string())]);
        assert!(verify_workspace_edit_target(&file, expected_hash, &snapshots).is_ok());

        snapshots.insert(file.to_path_buf(), "prefixabc()\n".to_string());
        let error = verify_workspace_edit_target(&file, expected_hash, &snapshots).unwrap_err();
        assert_eq!(error.error_code(), error_codes::CONTENT_MODIFIED);
        assert!(error.to_string().contains("main.go"));
    }

    #[cfg(unix)]
    #[test]
    fn edit_response_checks_every_alias_of_the_request_document() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("main.go");
        let alias = dir.path().join("alias.go");
        std::fs::write(&file, "abc()\n").unwrap();
        std::os::unix::fs::symlink(&file, &alias).unwrap();
        let expected = crate::infra::hash_content("abc()\n");
        let snapshots = std::collections::HashMap::from([
            (file.clone(), "abc()\n".to_string()),
            (alias, "prefixabc()\n".to_string()),
        ]);
        assert_eq!(
            verify_workspace_edit_target(&file, expected, &snapshots)
                .unwrap_err()
                .error_code(),
            error_codes::CONTENT_MODIFIED
        );
    }

    #[test]
    fn edits_to_other_files_still_validate_the_request_document() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("main.go");
        let other = dir.path().join("other.go");
        std::fs::write(&file, "abc()\n").unwrap();
        std::fs::write(&other, "other()\n").unwrap();
        let expected = crate::infra::hash_content("abc()\n");
        let snapshots = std::collections::HashMap::from([(other, "other()\n".to_string())]);
        assert!(verify_workspace_edit_target(&file, expected, &snapshots).is_ok());
        std::fs::write(&file, "prefixabc()\n").unwrap();
        assert_eq!(
            verify_workspace_edit_target(&file, expected, &snapshots)
                .unwrap_err()
                .error_code(),
            error_codes::CONTENT_MODIFIED
        );
    }

    #[test]
    fn to_lsp_position_encodes_the_column_for_the_wire() {
        // ASCII line: scalar column and wire character coincide (1-indexed in,
        // 0-indexed out).
        let pos = to_lsp_position(1, 5, "fn main() {}", PositionEncoding::Utf16);
        assert_eq!(pos.line, 0);
        assert_eq!(pos.character, 4);

        // A non-BMP char before the column shifts the utf-16 wire offset: the
        // `;` after `let x = "😀"` is scalar column 11, utf-16 character 11.
        let line = "let x = \"😀\";";
        let pos = to_lsp_position(1, 11, line, PositionEncoding::Utf16);
        assert_eq!(pos.character, 11);
        // utf-8 wire offset for the same column is the byte offset, 13.
        let pos = to_lsp_position(1, 11, line, PositionEncoding::Utf8);
        assert_eq!(pos.character, 13);
    }

    #[test]
    fn select_best_definition_prefers_in_project_source_for_any_language() {
        let root = Path::new("/proj");
        let uris = [
            "file:///proj/vendor/dep/lib.go",
            "file:///usr/lib/go/fmt/print.go",
            "file:///proj/internal/svc/handler.go",
        ];
        assert_eq!(select_best_definition(uris, root), Some(2));
    }

    #[test]
    fn select_best_definition_returns_a_lone_external_candidate() {
        let root = Path::new("/proj");
        // A real external location beats an empty answer (invariant #4).
        assert_eq!(
            select_best_definition(["file:///usr/lib/python3/site-packages/os.py"], root),
            Some(0)
        );
        assert_eq!(select_best_definition([], root), None);
    }

    #[test]
    fn select_best_definition_demotes_d_ts_within_a_tier_only() {
        let root = Path::new("/proj");
        // Within in-project candidates the implementation wins over .d.ts…
        let uris = ["file:///proj/src/api.d.ts", "file:///proj/src/api.ts"];
        assert_eq!(select_best_definition(uris, root), Some(1));
        // …but an in-project .d.ts still beats a vendored implementation.
        let uris = [
            "file:///proj/node_modules/dep/index.js",
            "file:///proj/types/api.d.ts",
        ];
        assert_eq!(select_best_definition(uris, root), Some(1));
    }

    /// A directory named as a build output is source where the project's own
    /// rules leave it, and only there. The files of the uses taken out are
    /// named, and not that of the declaration asked about.
    #[test]
    fn uses_are_narrowed_to_what_the_projects_ignore_rules_leave() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let outside = PathBuf::from("/elsewhere/lib.rs");
        let narrowed = |asked: &Path| {
            let mut uses: Vec<Location> = [
                "src/targets.rs",
                "packages/env/a.ts",
                "out/a.js",
                ".config/a.ts",
            ]
            .iter()
            .map(|file| root.join(file))
            .chain([outside.clone()])
            .map(|file| Location::point(file, 1, 1))
            .collect();
            let left_out = ProjectSource::of(root)
                .narrow(&mut uses, |at| at, (asked, 1, 1))
                .expect("some are taken out");
            assert_eq!(left_out.cause, LeftOutCause::NotSource);
            let kept: Vec<PathBuf> = uses.into_iter().map(|at| at.file).collect();
            (kept, left_out.files)
        };
        let within =
            |files: &[&str]| -> Vec<PathBuf> { files.iter().map(|file| root.join(file)).collect() };
        let (kept, left_out) = narrowed(&outside);
        assert_eq!(kept, within(&["src/targets.rs", ".config/a.ts"]));
        assert_eq!(left_out, within(&["out/a.js", "packages/env/a.ts"]));

        std::fs::write(root.join(".gitignore"), "out/\n").unwrap();
        let (kept, left_out) = narrowed(&root.join("src/targets.rs"));
        assert_eq!(
            kept,
            within(&["src/targets.rs", "packages/env/a.ts", ".config/a.ts"])
        );
        let mut named = vec![outside.clone(), root.join("out/a.js")];
        named.sort();
        assert_eq!(left_out, named);
    }

    /// Bytes that are not UTF-8 text are named as that, not reported as a
    /// protocol failure: an agent walking a tree has to be able to tell a file
    /// it should skip from a tool that broke. Source carrying multibyte text is
    /// the case the check must not take for one.
    #[tokio::test]
    async fn bytes_that_are_not_text_are_named_rather_than_called_a_protocol_failure() {
        let dir = tempfile::tempdir().unwrap();

        let utf8 = dir.path().join("ok.py");
        std::fs::write(&utf8, "def 처리():\n    return '값'\n").unwrap();
        assert_eq!(
            read_file_validated(&utf8, u64::MAX).await.unwrap(),
            "def 처리():\n    return '값'\n"
        );

        for (name, bytes) in [
            (
                "legacy.py",
                b"# \xc7\xd1\xb1\xdb\ndef a():\n    pass\n".to_vec(),
            ),
            ("image.png", b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR".to_vec()),
        ] {
            let path = dir.path().join(name);
            std::fs::write(&path, &bytes).unwrap();
            match read_file_validated(&path, u64::MAX).await {
                Err(LspError::FileNotText { path: reported }) => {
                    assert_eq!(reported, path.display().to_string())
                }
                other => panic!("{name} was not reported as non-text: {other:?}"),
            }
        }
    }
}
