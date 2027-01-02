use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::future::try_join_all;

use crate::error::LspError;
use crate::infra::ast::{called_names, identifier_at, module_imports};
use crate::infra::lsp::protocol::{
    CallHierarchyIncomingCall, CallHierarchyOutgoingCall, LspCallHierarchyItem, LspLocation,
};
use crate::infra::lsp::{LspClient, LspFeature};
use crate::models::lsp::{CallHierarchyItem, Indexed, path_to_uri};
use crate::models::symbol::{
    Language, Location, Symbol, SymbolKind, enclosing_callable, symbols_over,
};
use crate::services::symbols::SymbolExtractor;

use super::beyond::{Declared, beyond};
use super::converters::*;
use super::helpers::*;
use super::position::PositionConverter;
use super::projects::{
    CONCURRENT_QUESTIONS, GivenUses, UsesOf, definitions, give_uses, references,
};
use super::service::{DefaultLspService, ensure_indexed};

const PREPARE: &str = "textDocument/prepareCallHierarchy";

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

                let items: Result<Option<Vec<LspCallHierarchyItem>>, LspError> =
                    client.request(PREPARE, Some(prepare_params)).await;
                let language = Language::from_path(&file);
                // gopls refuses what is no function, where others name nothing: a
                // variable or a field may hold one all the same.
                let refused =
                    language == Language::Go && matches!(items, Err(LspError::ServerError { .. }));
                let items = match refused {
                    true => None,
                    false => items.map_err(|err| {
                        unsupported_if_unimplemented(err, &manager, &file, feature)
                    })?,
                };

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
                    // Of no function there are calls alone: a tuple struct or a macro has
                    // them, and a type named in a signature does not.
                    let calls_alone = items.is_empty() || counts_calls_alone(language);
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
                    // one asked about at an overload.
                    if callers.is_empty() && (refused || counts_calls_alone(language)) {
                        let answered = references(&client, &file, position, false).await?;
                        add_callers(&mut callers, &answered, true, &mut conv);
                    }
                    let at = (line, column);
                    if let Some(declared) = Declared::at(&client, &file, &content, at).await? {
                        let answered = references(&client, &file, position, false).await?;
                        let more = beyond(&client, &declared, &answered).await?;
                        // rust-analyzer's references count the functions a
                        // `#[cfg]` keeps out of its build, and clangd's the calls of an
                        // override through what it overrides. Their hierarchies hold
                        // none of them.
                        if matches!(language, Language::Rust | Language::Cpp) {
                            add_callers(&mut callers, &answered, calls_alone, &mut conv);
                        }
                        add_callers(&mut callers, &more.uses, calls_alone, &mut conv);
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

                    let mut counted = Vec::new();
                    let mut callees = Vec::new();
                    for call in calls.unwrap_or_default() {
                        let sites = (call.from_ranges.iter())
                            .map(|range| uri_range_to_location(&uri, range, &mut conv));
                        let sites: Vec<Location> = sites.collect();
                        let callee = CallHierarchyItem {
                            call_site: sites.first().cloned(),
                            ..item_of(call.to, &mut conv)
                        };
                        counted.extend(sites.into_iter().map(|site| (callee.name.clone(), site)));
                        callees.push(callee);
                    }
                    let asked = Location::point(file.clone(), line, column);
                    let left_out = calls_beside(&counted, &asked, &content);
                    for asked in left_out.chunks(CONCURRENT_QUESTIONS) {
                        let called = asked
                            .iter()
                            .map(|at| callee_at(&client, &file, &content, *at));
                        for callee in try_join_all(called).await?.into_iter().flatten() {
                            let is_known =
                                |known: &CallHierarchyItem| known.location.is_at(&callee.location);
                            if !callees.iter().any(is_known) {
                                callees.push(callee);
                            }
                        }
                    }
                    Ok(indexing.finish(callees))
                }
            }
        })
        .await
}

fn item_of(item: LspCallHierarchyItem, conv: &mut PositionConverter) -> CallHierarchyItem {
    let location = uri_range_to_location(&item.uri, &item.selection_range, conv);
    CallHierarchyItem {
        name: item.name,
        kind: convert_symbol_kind(item.kind, &location.file),
        location,
        call_site: None,
    }
}

/// Where the function `asked` for calls something beside the `counted` calls, as
/// its source has them. A hierarchy leaves calls out with nothing to say so:
/// rust-analyzer's (1.101.0) those among a macro's arguments and all in a function
/// its build leaves out, tsc's (7.1.2) those of a function without a name of its
/// own, and clangd's those of a macro.
fn calls_beside(
    counted: &[(String, Location)],
    asked: &Location,
    content: &str,
) -> Vec<(u32, u32)> {
    let language = Language::from_path(&asked.file);
    let Some(called) = called_names(content, language) else {
        return Vec::new();
    };
    let symbols = SymbolExtractor::shared().extract(&asked.file, content, language);
    let over = symbols_over(&symbols, asked.line, Some(asked.column));
    let Some(own) = over.into_iter().find(|symbol| symbol.location.is_at(asked)) else {
        return Vec::new();
    };
    // clangd has what a macro calls be called where the macro is.
    let is_counted = |line, column| {
        let name = identifier_at(content, (line, column));
        (counted.iter())
            .any(|(called, site)| site.spans(line, column) && name == Some(called.as_str()))
    };
    let is_left_out = |&(line, column): &(u32, u32)| {
        // One in a function inside this one is that one's.
        let runs_in = enclosing_callable(&symbols, line, Some(column));
        own.location.spans(line, column)
            && runs_in.is_none_or(|runs_in| runs_in.location.spans(asked.line, asked.column))
            && !is_counted(line, column)
    };
    let mut places: Vec<(u32, u32)> = called.into_iter().filter(is_left_out).collect();
    places.sort();
    places
}

/// What is called at a 1-indexed line and Unicode-scalar column of `file`: as the
/// server names it, or else the declaration in the project that it leads to. One
/// inside a function is a parameter or a local, and no function of its own, and an
/// import is of a module that is not there.
async fn callee_at(
    client: &LspClient,
    file: &Path,
    content: &str,
    (line, column): (u32, u32),
) -> Result<Option<CallHierarchyItem>, LspError> {
    let encoding = client.position_encoding().await;
    let params = serde_json::json!({
        "textDocument": { "uri": path_to_uri(file) },
        "position": to_lsp_position(line, column, content, encoding),
    });
    let call_site = Some(Location::point(file.to_path_buf(), line, column));
    let named: Option<Vec<LspCallHierarchyItem>> = match client.request(PREPARE, Some(params)).await
    {
        Ok(named) => named,
        Err(LspError::ServerError { .. }) => None,
        Err(error) => return Err(error),
    };
    if let Some(item) = named.into_iter().flatten().next() {
        let mut conv = PositionConverter::new(encoding);
        return Ok(Some(CallHierarchyItem {
            call_site,
            ..item_of(item, &mut conv)
        }));
    }
    let leads = definitions(client, file, content, (line, column)).await?;
    let source = ProjectSource::of(client.root());
    let Some(location) = leads.into_iter().next().filter(|to| source.holds(&to.file)) else {
        return Ok(None);
    };
    let Ok(declaring) = tokio::fs::read_to_string(&location.file).await else {
        return Ok(None);
    };
    let language = Language::from_path(&location.file);
    let symbols = SymbolExtractor::shared().extract(&location.file, &declaring, language);
    let over = symbols_over(&symbols, location.line, Some(location.column));
    let (listed, around): (Vec<&Symbol>, Vec<&Symbol>) =
        (over.into_iter()).partition(|symbol| symbol.location.is_at(&location));
    let kind = (listed.first()).map_or(SymbolKind::Function, |symbol| symbol.kind);
    let is_local = around.iter().any(|symbol| symbol.kind.is_callable());
    let is_imported = module_imports(&declaring, language, |_| true)
        .iter()
        .any(|import| import.lines.contains(&location.line));
    if is_imported || is_local && !listed.iter().any(|symbol| symbol.kind.is_callable()) {
        return Ok(None);
    }
    let name = identifier_at(&declaring, (location.line, location.column));
    Ok(name.map(|name| CallHierarchyItem {
        name: name.to_string(),
        kind,
        location,
        call_site,
    }))
}

/// Whether the call hierarchy of `language`'s server holds no function that uses
/// another without calling it. rust-analyzer's and gopls's do.
fn counts_calls_alone(language: Language) -> bool {
    matches!(
        language,
        Language::Python | Language::TypeScript | Language::JavaScript | Language::Cpp
    )
}

/// Add to `callers` the functions `uses` lie in, those of calls if `calls_alone`. ty
/// and tsc count a call that lies in no function as its module's.
fn add_callers(
    callers: &mut Vec<CallHierarchyItem>,
    uses: &[LspLocation],
    calls_alone: bool,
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
                calls: calls_alone
                    .then(|| called_names(&content, language))
                    .flatten(),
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
