//! The files where ty reads no use since it takes their code not to run.
//!
//! In code after a `return`, for another version of Python, or for a value of a
//! type it cannot have, ty (1.5.0) knows the type of nothing. It names nothing
//! then at an attribute or a keyword, and leaves it out of every answer with
//! nothing to say so, where it still finds a name written alone. Its diagnostics
//! tell which code that is, of a file that is open.

use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};

use futures::future::try_join_all;

use crate::error::LspError;
use crate::infra::ast::{Holder, holder_of, qualified_names};
use crate::infra::lsp::LspClient;
use crate::infra::lsp::protocol::{LspDiagnosticTag, LspLocation, Position};
use crate::models::lsp::{path_to_uri, uri_to_path};
use crate::services::source_scan::spells_identifier;

use super::beyond::Declared;
use super::helpers::{ProjectSource, to_lsp_position};
use super::info::read_fresh_diagnostics;
use super::projects::{CONCURRENT_QUESTIONS, DEFINITION, named_by_server, references};

/// Those that spell the name of a Python symbol in such code, beside the
/// `known` uses: of the file that declares it, those with a known use and, for
/// a member, those that name its class. In another, what is spelled there may
/// as well be of anything else.
pub(super) async fn spelling_in_unreachable_code(
    client: &LspClient,
    declared: &Declared,
    known: &[LspLocation],
) -> Result<Vec<PathBuf>, LspError> {
    let at = &declared.at;
    let content = tokio::fs::read_to_string(&at.file).await?;
    let mut related: BTreeSet<PathBuf> = known.iter().map(|at| uri_to_path(&at.uri)).collect();
    related.insert(at.file.clone());
    match holder_of(&content, at.line, at.column) {
        Some(Holder::Class(class)) => {
            let encoding = client.position_encoding().await;
            let class = to_lsp_position(class.line, class.column, &content, encoding);
            let naming = references(client, &at.file, class, false).await?;
            related.extend(naming.iter().map(|at| uri_to_path(&at.uri)));
        }
        Some(Holder::Module) => {}
        Some(Holder::Function) | None => return Ok(Vec::new()),
    }
    let source = ProjectSource::of(client.root());
    let related: Vec<PathBuf> = (related.into_iter())
        .filter(|file| source.holds(file))
        .collect();
    let known: HashSet<(PathBuf, u32, u32)> = known
        .iter()
        .map(|at| (uri_to_path(&at.uri), at.range.start))
        .map(|(file, at)| (file, at.line, at.character))
        .collect();
    let mut found = Vec::new();
    for asked in related.chunks(CONCURRENT_QUESTIONS) {
        let spelled =
            (asked.iter()).map(|file| is_spelled_in(client, file, &declared.name, &known));
        let spelled = try_join_all(spelled).await?;
        found.extend(
            asked
                .iter()
                .zip(spelled)
                .filter(|(_, is_spelled)| *is_spelled),
        );
    }
    Ok(found.into_iter().map(|(file, _)| file.clone()).collect())
}

/// Whether code of `file` that ty takes not to run spells `name` beside the
/// `known` uses.
async fn is_spelled_in(
    client: &LspClient,
    file: &Path,
    name: &str,
    known: &HashSet<(PathBuf, u32, u32)>,
) -> Result<bool, LspError> {
    let Ok(content) = tokio::fs::read_to_string(file).await else {
        return Ok(false);
    };
    if !spells_identifier(&content, name) {
        return Ok(false);
    }
    let encoding = client.position_encoding().await;
    let on_wire = |(line, column)| to_lsp_position(line, column, &content, encoding);
    let places: Vec<(u32, u32)> = qualified_names(&content, name)
        .into_iter()
        .filter(|place| {
            let at = on_wire(*place);
            !known.contains(&(file.to_path_buf(), at.line, at.character))
        })
        .collect();
    let mut unnamed: Vec<Position> = Vec::new();
    for asked in places.chunks(CONCURRENT_QUESTIONS) {
        let named =
            (asked.iter()).map(|at| named_by_server(client, DEFINITION, file, &content, *at));
        let named = try_join_all(named).await?;
        let places = asked.iter().zip(named);
        unnamed.extend(
            places
                .filter(|(_, named)| named.is_empty())
                .map(|(place, _)| on_wire(*place)),
        );
    }
    if unnamed.is_empty() {
        return Ok(false);
    }
    let uri = path_to_uri(file);
    let before = client.publish_seq_snapshot();
    let version = client.sync_document(&uri, &content).await?;
    let budget = client.config().diagnostics_wait;
    let Some(diagnostics) = read_fresh_diagnostics(client, &uri, version, before, budget).await?
    else {
        return Ok(true);
    };
    let not_run = (diagnostics.iter())
        .filter(|diagnostic| diagnostic.tags.contains(&LspDiagnosticTag::Unnecessary))
        .map(|diagnostic| &diagnostic.range);
    let holds = |range: &crate::infra::lsp::protocol::Range, at: &Position| {
        let key = |at: &Position| (at.line, at.character);
        (key(&range.start)..key(&range.end)).contains(&key(at))
    };
    Ok(not_run
        .into_iter()
        .any(|range| unnamed.iter().any(|at| holds(range, at))))
}
