//! Outgoing (downward) call hierarchy. Three query modes over one shared
//! traversal core (`cli::call_graph`):
//!
//! - direct (default): the anchor's immediate callees — single hop.
//! - `--depth N`: every callable reached within N hops, "what does this
//!   transitively call?".
//! - `--to <loc>`: the shortest call *chain* from the anchor to a target,
//!   "how does this function reach that one?". Each of its hops is a call the
//!   server resolved, so a chain found stands; finding none is no proof that
//!   there is none, since every server's call graph leaves calls out.
//!
//! Upward (incoming) transitive reachability is deliberately NOT offered
//! here: `impact` already walks the incoming graph depth-bounded with the
//! same markers, and a second door to it would be a parallel surface.

use std::collections::HashMap;

use anyhow::Result;
use clap::Args;
use serde::Serialize;

use crate::app::App;
use crate::cli::analysis::Anchor;
use crate::cli::call_graph::{self, Direction, NodeKey, WalkConfig, key_of};
use crate::cli::commands::common::{Reach, anchor_of, execute_list};
use crate::cli::python_members::{Qualifier, qualifier};
use crate::cli::response::disclosure::{Cap, with_cap};
use crate::cli::response::{
    CallHierarchyOutput, CoverageGap, LocationOutput, NOT_CALLABLE, Section,
};
use crate::cli::utils::shell_arg;
use crate::cli::{LocationArg, ParsedLocation};
use crate::models::lsp::{CallHierarchyItem, FindSymbolsOptions, IndexingDegradation};
use crate::models::symbol::Symbol;
use crate::services::lsp::helpers::ProjectSource;

#[derive(Args, Debug)]
pub struct CalleesArgs {
    #[command(flatten)]
    pub loc: LocationArg,

    /// Maximum results
    #[arg(long)]
    pub limit: Option<usize>,

    /// List every callable reached within this many hops, the project's own
    /// first, instead of the direct callees. With --to, how many hops to look
    /// for a chain within [default: as many as the calls go]
    #[arg(long)]
    pub depth: Option<u32>,

    /// Shortest call chain FROM the anchor TO this target (`file:line[:col]`):
    /// "how does this function reach that one?"
    #[arg(long)]
    pub to: Option<String>,
}

/// Downward reachable set: every callee reachable within `depth`, deduped to
/// its shallowest discovery, with the traversal's honest lower-bound markers.
#[derive(Debug, Serialize)]
struct CalleesReachOutput {
    /// Depth actually reached.
    depth: u32,
    /// The walk stopped at the depth cap with callees still unexplored — a
    /// deeper `--depth` may surface more. The set is a lower bound.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    max_depth_reached: bool,
    /// At least one node's callee list hit the per-node fan-out cap, so the
    /// set is a lower bound.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    callees_truncated: bool,
    /// At least one hop's callee query failed and was treated as empty, so the
    /// reachable set is a lower bound. Any of these three causes sets the
    /// section's `incomplete`.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    failed_hops: bool,
    /// The anchor (from-position) did not resolve to a listed symbol:
    /// "binding" (a declaration the tree does not list; the set is exactly
    /// its), "not_a_symbol" (read OK, denotes nothing), or "unavailable" (a
    /// read failed). Omitted when resolved. For the last two the reachable set
    /// is not authoritatively "no callees". One shared `*_status` vocabulary
    /// across every surface (`AnchorResolution::as_status`).
    #[serde(skip_serializing_if = "Option::is_none")]
    anchor_status: Option<&'static str>,
    #[serde(flatten)]
    section: Section<CallHierarchyOutput>,
}

/// Shortest-call-chain answer for a `--to` query.
#[derive(Debug, Serialize)]
struct CalleesPathOutput {
    /// The (resolved) target the chain was sought to.
    target: LocationOutput,
    /// Whether a chain of calls the server resolved leads there. `false` says
    /// only that none was found: the markers and hints say what cut the search
    /// short or what no search sees.
    found: bool,
    /// Depth actually reached.
    depth: u32,
    /// `--depth` ended the search with callees still unexplored.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    max_depth_reached: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    callees_truncated: bool,
    /// A hop's callee query failed and was treated as empty.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    failed_hops: bool,
    /// The `--to` target did not resolve to a verified symbol: "not_a_symbol" or
    /// "unavailable" (omitted when resolved), or resolved to one that is no
    /// function, method or constructor and no chain was found to it:
    /// "not_callable". Same `*_status` vocabulary as `anchor_status`.
    #[serde(skip_serializing_if = "Option::is_none")]
    target_status: Option<&'static str>,
    /// The anchor (from-position) did not resolve to a verified symbol:
    /// "not_a_symbol" or "unavailable" (omitted when resolved), or is no
    /// function, method or constructor and no chain was found from it:
    /// "not_callable".
    #[serde(skip_serializing_if = "Option::is_none")]
    anchor_status: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    indexing: Option<IndexingDegradation>,
    /// An endpoint lies in a workspace member the Python server resolves
    /// elsewhere (`member_shadowed`) or is not known to resolve here
    /// (`member_unresolved`): calls crossing into it may reach another
    /// checkout's copy.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    coverage_gaps: Vec<CoverageGap>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    hints: Vec<String>,
    /// The ordered frames from the first hop through the target, where one was
    /// found.
    #[serde(skip_serializing_if = "Option::is_none")]
    chain: Option<Vec<CallHierarchyOutput>>,
}

pub async fn execute(args: CalleesArgs, app: &App) -> Result<()> {
    let limit = args.limit.unwrap_or(app.config().lsp.calls_limit);

    if let Some(to) = args.to {
        let depth = args.depth.map(|depth| depth.max(1));
        return execute_path(app, args.loc, &to, depth).await;
    }

    match args.depth {
        Some(depth) if depth > 1 => execute_reach(app, args.loc, depth, limit).await,
        // Direct callees, a single hop.
        _ => {
            execute_list(
                app,
                args.loc,
                limit,
                "callees",
                Reach::Outbound,
                |file, line, col| async move { app.lsp.outgoing_calls(&file, line, col).await },
                |c, root| CallHierarchyOutput::callee(&c, root),
            )
            .await
        }
    }
}

/// Probe the anchor's outgoing calls once so a capability gap (the server
/// lacks call hierarchy) or a transient error surfaces honestly, exactly as
/// single-hop callees does, instead of the walk silently swallowing it into a
/// misleading empty/not-reached answer.
async fn probe_outgoing(app: &App, file: &std::path::Path, line: u32, column: u32) -> Result<()> {
    if let Err(e) = app.lsp.outgoing_calls(file, line, column).await {
        app.output.print_error(e);
        return Err(anyhow::anyhow!("probe failed"));
    }
    Ok(())
}

async fn execute_reach(app: &App, loc: LocationArg, depth: u32, limit: usize) -> Result<()> {
    let ctx = &app.output;
    let loc = loc.parse()?.resolve(None)?;
    let anchor = match anchor_of(app, &loc, FindSymbolsOptions::default().with_depth(10)).await {
        Ok(anchor) => anchor,
        Err(e) => {
            ctx.print_error(e);
            return Ok(());
        }
    };

    if probe_outgoing(app, &anchor.file, anchor.line, anchor.column)
        .await
        .is_err()
    {
        return Ok(());
    }

    let walk = call_graph::walk(
        app.lsp.as_ref(),
        ctx.root(),
        (anchor.file.clone(), anchor.line, anchor.column),
        Direction::Outgoing,
        &WalkConfig {
            max_depth: Some(depth),
            ..Default::default()
        },
    )
    .await;

    // The project's own callables lead, each part nearest first, so a cut
    // list loses the library's before them.
    let mut reachable: Vec<&CallHierarchyItem> = walk.levels.iter().flatten().collect();
    let source = ProjectSource::of(ctx.root());
    reachable.sort_by_key(|callee| !source.holds(&callee.location.file));
    let total = reachable.len();
    let items: Vec<CallHierarchyOutput> = reachable
        .iter()
        .take(limit)
        .map(|c| CallHierarchyOutput::callee(c, ctx.root()))
        .collect();

    let member = qualifier(app, &anchor.file);
    let mut hints = Vec::from_iter(walk.timed_out_hint(app.config().lsp.timeout_secs));
    hints.extend(member.iter().map(|q| q.hint.clone()));
    hints.extend(anchor.anchor_hints(ctx.root(), "callees"));

    ctx.print_success(CalleesReachOutput {
        section: with_cap(
            Section::with_total(items, total)
                .with_hints(hints)
                .with_indexing(walk.indexing)
                .with_incomplete(walk.is_lower_bound())
                .with_coverage_gaps(member.iter().map(Qualifier::coverage_gap).collect()),
            Cap::Option("--limit"),
        ),
        depth: walk.depth_reached(),
        max_depth_reached: walk.max_depth_reached,
        callees_truncated: walk.truncated,
        failed_hops: walk.failed_hops,
        anchor_status: anchor.resolution.as_status(),
    });

    Ok(())
}

async fn execute_path(app: &App, loc: LocationArg, to: &str, depth: Option<u32>) -> Result<()> {
    let ctx = &app.output;
    let loc = loc.parse()?.resolve(None)?;
    let target_loc = ParsedLocation::parse(to)?.resolve(None)?;

    let options = FindSymbolsOptions::default().with_depth(10);
    let endpoints = match anchor_of(app, &loc, options.clone()).await {
        Ok(anchor) => anchor_of(app, &target_loc, options)
            .await
            .map(|target| (anchor, target)),
        Err(e) => Err(e),
    };
    let (anchor, target) = match endpoints {
        Ok(endpoints) => endpoints,
        Err(e) => {
            ctx.print_error(e);
            return Ok(());
        }
    };

    if probe_outgoing(app, &anchor.file, anchor.line, anchor.column)
        .await
        .is_err()
    {
        return Ok(());
    }

    let anchor_key: NodeKey = (anchor.file.clone(), anchor.line, anchor.column);
    let target_key: NodeKey = (target.file.clone(), target.line, target.column);

    let walk = call_graph::walk(
        app.lsp.as_ref(),
        ctx.root(),
        anchor_key.clone(),
        Direction::Outgoing,
        &WalkConfig {
            max_depth: depth,
            until: Some(&target_key),
            ..Default::default()
        },
    )
    .await;

    // Looking a path up needs an exact key, so a binding qualifies: the tree
    // does not list it, but the position names it precisely. An endpoint that
    // is not a symbol has a phantom key that could coincidentally be reached,
    // and one whose symbols could not be read was never resolved to its
    // declaration, so a path from it would not be the path the user meant.
    let chain_keys = if target.is_declaration() && anchor.is_declaration() {
        walk.path_to(&anchor_key, &target_key)
    } else {
        None
    };

    // A call chain runs between functions, methods and constructors. A symbol
    // of another kind can still be a node of its server's call graph — a
    // TypeScript class `new` constructs, a constant holding a function — so a
    // chain found through one stands, but finding none says nothing about it,
    // since most such symbols, an enum or a field, no call reaches at all.
    let uncallable = |endpoint: &Anchor| -> Option<Symbol> {
        endpoint
            .symbol
            .clone()
            .filter(|symbol| !symbol.kind.is_callable() && chain_keys.is_none())
    };
    let (uncallable_anchor, uncallable_target) = (uncallable(&anchor), uncallable(&target));
    let mut members: Vec<Qualifier> = Vec::new();
    for endpoint in [&anchor, &target] {
        if let Some(found) = qualifier(app, &endpoint.file)
            && !members.iter().any(|q| q.gap == found.gap)
        {
            members.push(found);
        }
    }

    let chain = chain_keys.map(|keys| -> Vec<CallHierarchyOutput> {
        // Resolve each frame's key back to its discovered item for names.
        let item_by_key: HashMap<NodeKey, &CallHierarchyItem> = walk
            .levels
            .iter()
            .flatten()
            .chain(&walk.anchor_again)
            .map(|it| (key_of(it), it))
            .collect();
        // Every path key is a discovered node, so it must resolve in
        // item_by_key. Use map + expect (not filter_map) so a future drift in
        // the levels/predecessor invariant fails loudly instead of emitting a
        // silently-gapped chain.
        keys.iter()
            .map(|k| {
                let it = item_by_key
                    .get(k)
                    .expect("path key must resolve to a discovered call-graph item");
                CallHierarchyOutput::callee(it, ctx.root())
            })
            .collect()
    });
    let found = chain.is_some();

    let mut hints = Vec::from_iter(walk.timed_out_hint(app.config().lsp.timeout_secs));
    hints.extend(members.iter().map(|q| q.hint.clone()));
    hints.extend(anchor.endpoint_hints(
        "from-position",
        ctx.root(),
        "anchor at a declaration (e.g. a `symora search symbols` result)",
    ));
    hints.extend(target.endpoint_hints(
        "--to target",
        ctx.root(),
        "point --to at a declaration (e.g. a `symora search symbols` result)",
    ));
    hints.extend(uncallable_anchor.as_ref().map(uncallable_anchor_hint));
    let target_at = format!(
        "{}:{}:{}",
        ctx.relative_path(&target.file),
        target.line,
        target.column
    );
    hints.extend(
        uncallable_target
            .as_ref()
            .map(|symbol| uncallable_target_hint(symbol, &target_at)),
    );
    let target_status = endpoint_status(&target, uncallable_target.is_some());
    let anchor_status = endpoint_status(&anchor, uncallable_anchor.is_some());
    // An endpoint no call reaches is why there is no chain, and its own hint
    // says so.
    if !found && target_status.is_none() && anchor_status.is_none() {
        hints.push(no_chain_hint(&target_at));
    }

    ctx.print_success(CalleesPathOutput {
        target: LocationOutput::from_path(&target.file, target.line, target.column, ctx.root()),
        found,
        chain,
        depth: walk.depth_reached(),
        max_depth_reached: walk.max_depth_reached,
        callees_truncated: walk.truncated && !found,
        failed_hops: walk.failed_hops && !found,
        target_status,
        anchor_status,
        indexing: walk.indexing.filter(|_| !found),
        coverage_gaps: members.iter().map(Qualifier::coverage_gap).collect(),
        hints,
    });

    Ok(())
}

/// `at` is the target's position, where its uses are asked for.
fn no_chain_hint(at: &str) -> String {
    format!(
        "No chain of calls the language server resolves leads to the target, which does not show \
         there is none: a call graph can leave out a function passed as a value, a call inside a \
         macro, and what runs behind an interface, a property or a decorator. Every function \
         that uses the target: symora callers --from-references -- {}",
        shell_arg(at)
    )
}

fn uncallable_anchor_hint(symbol: &Symbol) -> String {
    format!(
        "The from-position `{}` ({}) is no function, method or constructor, so no chain found \
         from it says nothing of what it reaches; start from a function, method or constructor",
        symbol.name, symbol.kind
    )
}

/// `at` is the target's position, where its uses are asked for.
fn uncallable_target_hint(symbol: &Symbol, at: &str) -> String {
    format!(
        "The --to target `{}` ({}) is no function, method or constructor, so no chain found to \
         it says nothing of reaching it. Where it is used: symora refs -- {}",
        symbol.name,
        symbol.kind,
        shell_arg(at)
    )
}

/// What `callees --to` says of an endpoint it found no chain between: its
/// resolution where it resolved to nothing, and otherwise `not_callable` for
/// one a call does not reach.
fn endpoint_status(endpoint: &Anchor, uncallable: bool) -> Option<&'static str> {
    endpoint
        .resolution
        .as_status()
        .or(uncallable.then_some(NOT_CALLABLE))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_uncallable_target_is_sent_to_its_uses() {
        let symbol = Symbol::new(
            "ErrorCode".to_string(),
            crate::models::symbol::SymbolKind::Enum,
            crate::models::symbol::Location::point(std::path::PathBuf::from("/p/e.rs"), 8, 10),
        );
        let hint = uncallable_target_hint(&symbol, "src/e.rs:8:10");
        assert!(
            hint.starts_with("The --to target `ErrorCode` (enum)"),
            "{hint}"
        );
        assert!(hint.ends_with("symora refs -- 'src/e.rs:8:10'"), "{hint}");
        crate::cli::assert_named_commands_parse(&hint);
    }

    fn frame(name: &str, line: u32) -> CallHierarchyOutput {
        CallHierarchyOutput {
            name: name.to_string(),
            kind: "function".to_string(),
            location: LocationOutput {
                file: "src/lib.rs".to_string(),
                line,
                column: 1,
                end_line: None,
                end_column: None,
                snippet: None,
                degraded_column: None,
            },
            call_site: None,
            body: None,
            body_omitted: None,
        }
    }

    #[test]
    fn no_chain_is_sent_to_the_targets_uses() {
        let hint = no_chain_hint("src/e.rs:8:10");
        assert!(
            hint.ends_with("symora callers --from-references -- 'src/e.rs:8:10'"),
            "{hint}"
        );
        crate::cli::assert_named_commands_parse(&hint);
    }

    #[test]
    fn reach_output_flattens_section_and_omits_false_markers() {
        let out = CalleesReachOutput {
            section: Section::with_total(vec![frame("a", 20), frame("b", 30)], 2),
            depth: 2,
            max_depth_reached: false,
            callees_truncated: false,
            failed_hops: false,
            anchor_status: None,
        };
        let v = serde_json::to_value(out).unwrap();
        // Section fields are flattened beside the reach-specific ones.
        assert_eq!(v["count"], 2);
        assert_eq!(v["showing"], 2);
        assert_eq!(v["items"].as_array().unwrap().len(), 2);
        assert_eq!(v["depth"], 2);
        assert!(v.get("max_depth_reached").is_none());
        assert!(v.get("callees_truncated").is_none());
    }

    #[test]
    fn reach_output_surfaces_lower_bound_markers_when_set() {
        let out = CalleesReachOutput {
            section: Section::with_total(vec![frame("a", 20)], 5).with_incomplete(true),
            depth: 3,
            max_depth_reached: true,
            callees_truncated: true,
            failed_hops: false,
            anchor_status: None,
        };
        let v = serde_json::to_value(out).unwrap();
        assert_eq!(v["max_depth_reached"], true);
        assert_eq!(v["callees_truncated"], true);
        assert_eq!(v["incomplete"], true);
        // Section's own truncation (showing < count) is a distinct concept and
        // still reported.
        assert_eq!(v["truncated"], true);
    }
}
