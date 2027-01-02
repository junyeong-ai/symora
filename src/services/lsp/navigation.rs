use std::path::Path;
use std::sync::Arc;

use crate::error::LspError;
use crate::infra::lsp::protocol::{
    LspLocation, TextDocumentIdentifier, TextDocumentPositionParams,
};
use crate::infra::lsp::{LspClient, LspFeature};
use crate::models::lsp::{Definition, Indexed, path_to_uri};
use crate::models::symbol::Location;

use super::beyond::{Declared, add_locations, beyond};
use super::converters::*;
use super::elsewhere::{Elsewhere, elsewhere, implementing_in_other_builds};
use super::helpers::*;
use super::position::PositionConverter;
use super::projects::{
    DEFINITION, IMPLEMENTATIONS, REFERENCES, TYPE_DEFINITION, UsesOf, give_uses, references,
};
use super::qualified::definitions_by_qualifier;
use super::service::{DefaultLspService, ensure_indexed};
use super::using_declarations::derived_by_using;

pub(super) async fn find_references(
    service: &DefaultLspService,
    file: &Path,
    line: u32,
    column: u32,
) -> Result<Indexed<Vec<Location>>, LspError> {
    let max_file_size = service.max_file_size_bytes();
    let file = file.to_path_buf();
    let manager = Arc::clone(&service.manager);

    service
        .execute_with_retry(&file, |client| {
            let file = file.clone();
            let manager = Arc::clone(&manager);
            async move {
                let content = read_file_validated(&file, max_file_size).await?;
                let uri = path_to_uri(&file);
                client.sync_document(&uri, &content).await?;
                let position =
                    to_lsp_position(line, column, &content, client.position_encoding().await);
                let mut given =
                    give_uses(&client, max_file_size, UsesOf::references(&file, position)).await?;
                let waited = ensure_indexed(&client, &file, manager.root()).await?;
                let indexing = client.indexing_query(waited.max(given.waited));

                let params = serde_json::json!({
                    "textDocument": { "uri": uri },
                    "position": position,
                    "context": { "includeDeclaration": true }
                });

                let result: serde_json::Value = client
                    .request(REFERENCES, Some(params))
                    .await
                    .map_err(|err| {
                        unsupported_if_unimplemented(
                            err,
                            &manager,
                            &file,
                            LspFeature::FindReferences,
                        )
                    })?;

                let mut locations = parse_location_response(result)?;
                let at = (line, column);
                let declared = Declared::at(&client, &file, &content, at).await?;
                if let Some(declared) = &declared {
                    let more = beyond(&client, declared, &locations).await?;
                    locations.extend(more.uses);
                    given.left_out.extend(more.left_out);
                }

                let mut conv = PositionConverter::new(client.position_encoding().await)
                    .with_content(&file, &content);
                let mut uses: Vec<Location> = locations
                    .iter()
                    .map(|l| convert_location(l, &mut conv))
                    .collect();
                if let Some(declared) = &declared {
                    uses.retain(|at| !declared.is_written_twice_at(at));
                }
                given
                    .left_out
                    .extend(ProjectSource::of(manager.root()).narrow(
                        &mut uses,
                        |at| at,
                        (&file, line, column),
                    ));
                Ok(indexing.finish(uses).leaving_out(given.left_out))
            }
        })
        .await
}

pub(super) async fn goto_definition(
    service: &DefaultLspService,
    file: &Path,
    line: u32,
    column: u32,
) -> Result<Indexed<Option<Definition>>, LspError> {
    let named = goto_locations(
        service,
        file,
        line,
        column,
        DEFINITION,
        LspFeature::GotoDefinition,
    )
    .await?;
    let best = select_best_definition(
        named.data.iter().map(|(wire, _)| wire.uri.as_str()),
        service.manager.root(),
    );
    let definition = best.map(|index| {
        let (wire, location) = &named.data[index];
        // The server said the queried token is its own definition when the
        // target starts inside the origin token it identified at the query
        // position. A plain-Location server names no origin; the one thing
        // it can still say that way is a definition of the exact queried
        // position to itself. Same-file is judged on the PARSED path — a
        // raw URI comparison would split on percent-encoding choices the
        // two sides are free to make differently (`(`, `,`, `+`, …).
        let is_self = location.file == file
            && match &wire.origin {
                Some(origin) => {
                    (origin.start.line, origin.start.character)
                        <= (wire.range.start.line, wire.range.start.character)
                        && (wire.range.start.line, wire.range.start.character)
                            < (origin.end.line, origin.end.character)
                }
                None => (location.line, location.column) == (line, column),
            };
        Definition {
            location: location.clone(),
            is_self,
            candidates: named.data.iter().map(|(_, named)| named.clone()).collect(),
        }
    });
    Ok(Indexed::new(definition, named.indexing))
}

pub(super) async fn goto_type_definition(
    service: &DefaultLspService,
    file: &Path,
    line: u32,
    column: u32,
) -> Result<Indexed<Vec<Location>>, LspError> {
    let named = goto_locations(
        service,
        file,
        line,
        column,
        TYPE_DEFINITION,
        LspFeature::GotoTypeDefinition,
    )
    .await?;
    // A composite type names one definition per type it is built from
    // (rust-analyzer answers `Vec<Foo>` with `Vec`, `Foo` and `Global`), so
    // the first alone would drop the project's own type behind a library's.
    let mut types: Vec<Location> = Vec::with_capacity(named.data.len());
    for (_, location) in named.data {
        if !types.contains(&location) {
            types.push(location);
        }
    }
    Ok(Indexed::new(types, named.indexing))
}

/// Every location a navigation request names at a position, in the server's
/// order: as the server sent it, which keeps the origin a `LocationLink`
/// names, and decoded.
async fn goto_locations(
    service: &DefaultLspService,
    file: &Path,
    line: u32,
    column: u32,
    method: &'static str,
    feature: LspFeature,
) -> Result<Indexed<Vec<(LspLocation, Location)>>, LspError> {
    let max_file_size = service.max_file_size_bytes();
    let file = file.to_path_buf();
    let manager = Arc::clone(&service.manager);

    service
        .execute_with_retry(&file, |client| {
            let file = file.clone();
            let manager = Arc::clone(&manager);
            async move {
                let content = read_file_validated(&file, max_file_size).await?;
                let uri = path_to_uri(&file);
                client.sync_document(&uri, &content).await?;
                let waited = ensure_indexed(&client, &file, manager.root()).await?;
                let indexing = client.indexing_query(waited);

                let params = TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier::new(&uri),
                    position: to_lsp_position(
                        line,
                        column,
                        &content,
                        client.position_encoding().await,
                    ),
                };

                let result: serde_json::Value = client
                    .request(method, Some(serde_json::to_value(params)?))
                    .await
                    .map_err(|err| unsupported_if_unimplemented(err, &manager, &file, feature))?;

                // Each target is decoded from the wire encoding here, where the
                // client (and so the encoding) is in scope.
                let mut conv = PositionConverter::new(client.position_encoding().await);
                let mut named = parse_definitions(result, &mut conv)?;
                if named.is_empty() && method == DEFINITION {
                    let at = (line, column);
                    named = definitions_by_qualifier(&client, &file, &content, at).await?;
                }
                let named = named.into_iter().map(|loc| {
                    let decoded = convert_location(&loc, &mut conv);
                    (loc, decoded)
                });
                Ok(indexing.finish(named.collect()))
            }
        })
        .await
}

pub(super) async fn find_implementations(
    service: &DefaultLspService,
    file: &Path,
    line: u32,
    column: u32,
) -> Result<Indexed<Vec<Location>>, LspError> {
    let max_file_size = service.max_file_size_bytes();
    let file = file.to_path_buf();
    let manager = Arc::clone(&service.manager);

    service
        .execute_with_retry(&file, |client| {
            let file = file.clone();
            let manager = Arc::clone(&manager);
            async move {
                check_feature_support_live(
                    &manager,
                    &client,
                    &file,
                    LspFeature::FindImplementations,
                )
                .await?;

                let content = read_file_validated(&file, max_file_size).await?;
                let uri = path_to_uri(&file);
                client.sync_document(&uri, &content).await?;
                let position =
                    to_lsp_position(line, column, &content, client.position_encoding().await);
                let of = UsesOf {
                    file: &file,
                    position,
                    // A type that extends an implementation spells that one's
                    // name rather than the symbol's.
                    questions: &[REFERENCES, IMPLEMENTATIONS],
                };
                let given = give_uses(&client, max_file_size, of).await?;
                let waited = ensure_indexed(&client, &file, manager.root()).await?;
                let indexing = client.indexing_query(waited.max(given.waited));

                let params = TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier::new(&uri),
                    position,
                };

                let result: serde_json::Value = client
                    .request(IMPLEMENTATIONS, Some(serde_json::to_value(params)?))
                    .await
                    .map_err(|err| {
                        unsupported_if_unimplemented(
                            err,
                            &manager,
                            &file,
                            LspFeature::FindImplementations,
                        )
                    })?;

                let mut locs = parse_location_response(result)?;
                for other in elsewhere_of(&client, &file, &content, (line, column)).await? {
                    let params = TextDocumentPositionParams {
                        text_document: TextDocumentIdentifier::new(path_to_uri(&other.file)),
                        position: other.position,
                    };
                    let answer = client
                        .request(IMPLEMENTATIONS, Some(serde_json::to_value(params)?))
                        .await?;
                    add_locations(&mut locs, parse_location_response(answer)?);
                }
                let at = (line, column);
                let declared = Declared::at(&client, &file, &content, at).await?;
                if let Some(declared) = &declared {
                    let more = implementing_in_other_builds(&client, declared).await?;
                    add_locations(&mut locs, more);
                    let encoding = client.position_encoding().await;
                    for at in &declared.beside {
                        let content = read_file_validated(&at.file, max_file_size).await?;
                        let params = TextDocumentPositionParams {
                            text_document: TextDocumentIdentifier::new(path_to_uri(&at.file)),
                            position: to_lsp_position(at.line, at.column, &content, encoding),
                        };
                        let answer = client
                            .request(IMPLEMENTATIONS, Some(serde_json::to_value(params)?))
                            .await?;
                        add_locations(&mut locs, parse_location_response(answer)?);
                    }
                }
                let derived = derived_by_using(&client, &file, &content, (line, column)).await?;
                add_locations(&mut locs, derived);
                // Post-flight null-gap: an empty implementation result from a
                // server that doesn't advertise the provider is unsupported, not
                // "no implementations".
                if locs.is_empty()
                    && !client
                        .feature_advertised(LspFeature::FindImplementations)
                        .await
                {
                    return Err(unsupported_error(
                        &manager,
                        &file,
                        LspFeature::FindImplementations,
                    ));
                }

                let mut conv = PositionConverter::new(client.position_encoding().await)
                    .with_content(&file, &content);
                place_at_names(&mut locs, &mut conv);
                // ty and tsc list a declaration among its own implementations,
                // and rust-analyzer one it derives as often as it is derived.
                let mut found: Vec<Location> = Vec::with_capacity(locs.len());
                for at in locs.iter().map(|l| convert_location(l, &mut conv)) {
                    let is_itself = at.covers(&file, line, column)
                        || (declared.as_ref())
                            .is_some_and(|declared| declared.is_written_twice_at(&at));
                    if !is_itself && !found.iter().any(|known| at.is_at(known)) {
                        found.push(at);
                    }
                }
                Ok(indexing.finish(found).leaving_out(given.left_out))
            }
        })
        .await
}

/// [`elsewhere`] of what is at a position whose references were not asked for.
async fn elsewhere_of(
    client: &LspClient,
    file: &Path,
    content: &str,
    at: (u32, u32),
) -> Result<Vec<Elsewhere>, LspError> {
    let Some(declared) = Declared::at(client, file, content, at).await? else {
        return Ok(Vec::new());
    };
    let position = to_lsp_position(at.0, at.1, content, client.position_encoding().await);
    let answered = references(client, file, position, true).await?;
    elsewhere(client, &declared, &answered).await
}
