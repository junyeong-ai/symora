use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::error::LspError;
use crate::infra::lsp::LspFeature;
use crate::infra::lsp::protocol::{
    CallHierarchyIncomingCall, CallHierarchyOutgoingCall, LspCallHierarchyItem, LspLocation,
};
use crate::models::lsp::{CallHierarchyItem, Indexed, path_to_uri};
use crate::models::symbol::{Language, Symbol, enclosing_callable};
use crate::services::symbols::SymbolExtractor;

use super::converters::*;
use super::crates::elsewhere;
use super::helpers::*;
use super::position::PositionConverter;
use super::projects::{GivenUses, UsesOf, give_uses};
use super::service::{DefaultLspService, ensure_indexed};

pub(super) async fn incoming_calls(
    service: &DefaultLspService,
    file: &Path,
    line: u32,
    column: u32,
) -> Result<Indexed<Vec<CallHierarchyItem>>, LspError> {
    call_hierarchy(service, file, line, column, true).await
}

pub(super) async fn outgoing_calls(
    service: &DefaultLspService,
    file: &Path,
    line: u32,
    column: u32,
) -> Result<Indexed<Vec<CallHierarchyItem>>, LspError> {
    call_hierarchy(service, file, line, column, false).await
}

async fn call_hierarchy(
    service: &DefaultLspService,
    file: &Path,
    line: u32,
    column: u32,
    incoming: bool,
) -> Result<Indexed<Vec<CallHierarchyItem>>, LspError> {
    let feature = if incoming {
        LspFeature::IncomingCalls
    } else {
        LspFeature::OutgoingCalls
    };

    let max_file_size = service.max_file_size_bytes();
    let file = file.to_path_buf();
    let manager = Arc::clone(&service.manager);

    service
        .execute_with_retry(&file, |client| {
            let file = file.clone();
            let manager = Arc::clone(&manager);
            async move {
                // Pre-flight: the static table only hints; if it says None but
                // this server advertises call hierarchy, attempt the request.
                check_feature_support_live(&manager, &client, &file, feature).await?;

                let content = read_file_validated(&file, max_file_size).await?;
                let uri = path_to_uri(&file);
                client.sync_document(&uri, &content).await?;
                let position =
                    to_lsp_position(line, column, &content, client.position_encoding().await);
                let mut given = match incoming {
                    true => {
                        give_uses(&client, max_file_size, UsesOf::references(&file, position))
                            .await?
                    }
                    // The file's own project resolves what it calls.
                    false => GivenUses::default(),
                };
                let waited = ensure_indexed(&client, &file, manager.root()).await?;
                let indexing = client.indexing_query(waited.max(given.degradation()));

                let prepare_params = serde_json::json!({
                    "textDocument": { "uri": uri },
                    "position": position
                });

                let items: Option<Vec<LspCallHierarchyItem>> = client
                    .request("textDocument/prepareCallHierarchy", Some(prepare_params))
                    .await
                    .map_err(|err| unsupported_if_unimplemented(err, &manager, &file, feature))?;

                let items = items.unwrap_or_default();
                if items.is_empty() {
                    // Post-flight: an empty prepare from a server that does NOT
                    // advertise the provider is a null-gap, not a real "no
                    // callers" — surface unsupported so callers fall back to
                    // references-derived. If it IS advertised, the empty is
                    // genuine and returned as-is.
                    if !client.feature_advertised(feature).await {
                        return Err(unsupported_error(&manager, &file, feature));
                    }
                    return Ok(indexing.finish(vec![]).leaving_out(given.left_out));
                }

                let follow_params = serde_json::json!({ "item": items.first().unwrap() });

                // Caller/callee positions arrive in the negotiated wire
                // encoding; decode them to native scalar columns, caching each
                // target file's lines (the anchor file is seeded).
                let mut conv = PositionConverter::new(client.position_encoding().await)
                    .with_content(&file, &content);

                if incoming {
                    let calls: Option<Vec<CallHierarchyIncomingCall>> = client
                        .request("callHierarchy/incomingCalls", Some(follow_params))
                        .await
                        .map_err(|err| {
                            unsupported_if_unimplemented(err, &manager, &file, feature)
                        })?;

                    let mut callers: Vec<CallHierarchyItem> = calls
                        .unwrap_or_default()
                        .into_iter()
                        .map(|c| {
                            let location = uri_range_to_location(
                                &c.from.uri,
                                &c.from.selection_range,
                                &mut conv,
                            );
                            CallHierarchyItem {
                                name: c.from.name,
                                kind: convert_symbol_kind(c.from.kind, &location.file),
                                location,
                                call_site: c
                                    .from_ranges
                                    .first()
                                    .map(|r| uri_range_to_location(&c.from.uri, r, &mut conv)),
                            }
                        })
                        .collect();
                    for other in elsewhere(&client, &file, &content, (line, column)).await? {
                        add_callers(&mut callers, &other.uses, &mut conv);
                    }
                    given
                        .left_out
                        .extend(ProjectSource::of(manager.root()).narrow(
                            &mut callers,
                            |caller| &caller.location,
                            (&file, line, column),
                        ));
                    Ok(indexing.finish(callers).leaving_out(given.left_out))
                } else {
                    let calls: Option<Vec<CallHierarchyOutgoingCall>> = client
                        .request("callHierarchy/outgoingCalls", Some(follow_params))
                        .await
                        .map_err(|err| {
                            unsupported_if_unimplemented(err, &manager, &file, feature)
                        })?;

                    Ok(indexing.finish(
                        calls
                            .unwrap_or_default()
                            .into_iter()
                            .map(|c| {
                                let location = uri_range_to_location(
                                    &c.to.uri,
                                    &c.to.selection_range,
                                    &mut conv,
                                );
                                CallHierarchyItem {
                                    name: c.to.name,
                                    kind: convert_symbol_kind(c.to.kind, &location.file),
                                    location,
                                    call_site: c
                                        .from_ranges
                                        .first()
                                        .map(|r| uri_range_to_location(&uri, r, &mut conv)),
                                }
                            })
                            .collect(),
                    ))
                }
            }
        })
        .await
}

/// Add to `callers` the functions `uses` lie in. The hierarchy answers for the
/// crate a declaration is read in wherever it is asked, and counts any use in a
/// function as a call from it, so the callers in another crate are read off the
/// uses there.
fn add_callers(
    callers: &mut Vec<CallHierarchyItem>,
    uses: &[LspLocation],
    conv: &mut PositionConverter,
) {
    let mut declared: HashMap<PathBuf, Vec<Symbol>> = HashMap::new();
    for found in uses {
        let call = convert_location(found, conv);
        let symbols = declared.entry(call.file.clone()).or_insert_with(|| {
            let content = std::fs::read_to_string(&call.file).unwrap_or_default();
            SymbolExtractor::shared().extract(&call.file, &content, Language::Rust)
        });
        let Some(caller) = enclosing_callable(symbols, call.line, Some(call.column)) else {
            continue;
        };
        let at = &caller.location;
        let is_known = callers.iter().any(|known| {
            let known = &known.location;
            (&known.file, known.line, known.column) == (&at.file, at.line, at.column)
        });
        if !is_known {
            callers.push(CallHierarchyItem {
                name: caller.name.clone(),
                kind: caller.kind,
                location: at.clone(),
                call_site: Some(call),
            });
        }
    }
}
