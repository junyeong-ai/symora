use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::error::LspError;
use crate::infra::ast::{called_names, reads_calls};
use crate::infra::lsp::LspFeature;
use crate::infra::lsp::protocol::{
    CallHierarchyIncomingCall, CallHierarchyOutgoingCall, LspCallHierarchyItem, LspLocation,
};
use crate::models::lsp::{CallHierarchyItem, Indexed, path_to_uri};
use crate::models::symbol::{Language, Location, Symbol, SymbolKind, enclosing_callable};
use crate::services::symbols::SymbolExtractor;

use super::beyond::{Declared, beyond};
use super::converters::*;
use super::helpers::*;
use super::position::PositionConverter;
use super::projects::{GivenUses, UsesOf, give_uses, references};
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
                // An empty answer from a server that does not advertise the
                // provider is a gap, for which callers are read off references.
                if items.is_empty() && !client.feature_advertised(feature).await {
                    return Err(unsupported_error(&manager, &file, feature));
                }

                // Caller/callee positions arrive in the negotiated wire
                // encoding; decode them to native scalar columns, caching each
                // target file's lines (the anchor file is seeded).
                let mut conv = PositionConverter::new(client.position_encoding().await)
                    .with_content(&file, &content);

                if incoming {
                    let calls: Option<Vec<CallHierarchyIncomingCall>> = match items.first() {
                        Some(item) => client
                            .request(
                                "callHierarchy/incomingCalls",
                                Some(serde_json::json!({ "item": item })),
                            )
                            .await
                            .map_err(|err| {
                                unsupported_if_unimplemented(err, &manager, &file, feature)
                            })?,
                        None => None,
                    };

                    let mut callers: Vec<CallHierarchyItem> = calls
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|c| !is_gone(&c.from.uri))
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
                    // A hierarchy leaves functions out with nothing to say so: tsc's
                    // (7.1.2) one without a name, as `{ start: () => 1 }` holds, and
                    // one asked about at an overload, and clangd's every macro.
                    if callers.is_empty() && reads_calls(Language::from_path(&file)) {
                        let answered = references(&client, &file, position, false).await?;
                        add_callers(&mut callers, &answered, &mut conv);
                    }
                    let at = (line, column);
                    if let Some(declared) = Declared::at(&client, &file, &content, at).await? {
                        let answered = references(&client, &file, position, false).await?;
                        let more = beyond(&client, &declared, &answered).await?;
                        // rust-analyzer's references count the functions a
                        // `#[cfg]` keeps out of its build, and its hierarchy none.
                        if declared.language() == Language::Rust {
                            add_callers(&mut callers, &answered, &mut conv);
                        }
                        add_callers(&mut callers, &more.uses, &mut conv);
                        given.left_out.extend(more.left_out);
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
                    let calls: Option<Vec<CallHierarchyOutgoingCall>> = match items.first() {
                        Some(item) => client
                            .request(
                                "callHierarchy/outgoingCalls",
                                Some(serde_json::json!({ "item": item })),
                            )
                            .await
                            .map_err(|err| {
                                unsupported_if_unimplemented(err, &manager, &file, feature)
                            })?,
                        None => None,
                    };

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

/// Add to `callers` the functions `uses` lie in. rust-analyzer and gopls count
/// any use in a function as a call from it. ty and tsc count calls alone, and
/// one that lies in no function as its module's.
fn add_callers(
    callers: &mut Vec<CallHierarchyItem>,
    uses: &[LspLocation],
    conv: &mut PositionConverter,
) {
    struct Source {
        symbols: Vec<Symbol>,
        calls: Option<HashSet<(u32, u32)>>,
    }
    let mut read: HashMap<PathBuf, Source> = HashMap::new();
    for found in uses {
        let call = convert_location(found, conv);
        let language = Language::from_path(&call.file);
        let source = read.entry(call.file.clone()).or_insert_with(|| {
            let content = std::fs::read_to_string(&call.file).unwrap_or_default();
            Source {
                symbols: SymbolExtractor::shared().extract(&call.file, &content, language),
                calls: called_names(&content, language),
            }
        });
        if (source.calls.as_ref()).is_some_and(|calls| !calls.contains(&(call.line, call.column))) {
            continue;
        }
        let caller = match enclosing_callable(&source.symbols, call.line, Some(call.column)) {
            Some(caller) => (caller.name.clone(), caller.kind, caller.location.clone()),
            None => {
                let module = match language {
                    Language::Python => python_module_name(&call.file),
                    Language::TypeScript | Language::JavaScript => {
                        let name = call.file.file_name().unwrap_or_default();
                        name.to_string_lossy().into_owned()
                    }
                    _ => continue,
                };
                let location = Location::point(call.file.clone(), 1, 1);
                (module, SymbolKind::Module, location)
            }
        };
        let (name, kind, location) = caller;
        if !callers.iter().any(|known| known.location.is_at(&location)) {
            callers.push(CallHierarchyItem {
                name,
                kind,
                location,
                call_site: Some(call),
            });
        }
    }
}

/// What ty calls the module `file` is: by its directory where it is a package.
fn python_module_name(file: &Path) -> String {
    let named = match file.file_stem() {
        Some(stem) if stem == "__init__" => file.parent().and_then(Path::file_name),
        stem => stem,
    };
    named.unwrap_or_default().to_string_lossy().into_owned()
}
