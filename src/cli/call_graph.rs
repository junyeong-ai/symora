//! Direction-parameterized call-graph traversal — the single BFS core
//! shared by blast-radius impact analysis (incoming/upward) and downward
//! reachability/path queries (outgoing). Walks the LSP call hierarchy with
//! each frontier's round-trips overlapped and a per-node fan-out cap. It
//! keeps a predecessor map so a path between two nodes can be reconstructed,
//! and surfaces the same honest lower-bound markers
//! (`max_depth_reached`, `truncated`, `indexing`) the impact surface already
//! relies on — it never synthesises an edge the language server did not
//! return.
//!
//! Determinism: each frontier and each node's neighbours are sorted by
//! `(file, line, column)` before traversal, so the discovered levels, the
//! first-writer-wins predecessor edges, and the reconstructed path are
//! identical for a fixed source state — daemon and direct agree.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};

use futures::StreamExt;

use crate::cli::analysis::runs_through_its_type;
use crate::cli::left_out::unmarked;
use crate::cli::utils::holder_of;
use crate::constants::defaults::{CALL_GRAPH_MAX_NEIGHBORS_PER_NODE, SERVER_QUERY_CONCURRENCY};
use crate::error::LspError;
use crate::infra::ast::supertypes::supertypes_of_type;
use crate::models::lsp::{CallHierarchyItem, Indexed, IndexingDegradation, LeftOut};
use crate::models::symbol::{Language, SymbolKind};
use crate::services::lsp::{LspService, helpers::ProjectSource};
use crate::services::symbols::SymbolExtractor;

/// Traversal direction over the LSP call hierarchy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    /// `incoming_calls` — who calls the anchor (upward, toward callers).
    Incoming,
    /// `outgoing_calls` — what the anchor calls (downward, toward callees).
    Outgoing,
}

/// Where a walk stops, short of the whole graph its anchor reaches.
#[derive(Debug, Clone, Copy)]
pub struct WalkConfig<'a> {
    /// How many hops from the anchor; `None` leaves the graph itself and the
    /// command's language-server budget as the only bounds.
    pub max_depth: Option<u32>,
    /// How many neighbours of one node before `truncated` is set.
    pub max_neighbors_per_node: usize,
    /// The node looked for: the walk ends with the hop that reaches it.
    pub until: Option<&'a NodeKey>,
}

impl Default for WalkConfig<'_> {
    fn default() -> Self {
        Self {
            max_depth: None,
            max_neighbors_per_node: CALL_GRAPH_MAX_NEIGHBORS_PER_NODE,
            until: None,
        }
    }
}

/// A node's stable key in the walk: its declaration position.
pub type NodeKey = (PathBuf, u32, u32);

/// The result of a direction-parameterized call-graph walk. Carries the
/// newly-discovered items per depth (so a consumer can classify and count
/// them), a predecessor map for path reconstruction, and the honest
/// lower-bound markers.
#[derive(Debug, Clone)]
pub struct CallGraphWalk {
    /// Newly-visited items at each depth; `levels[0]` is depth 1. One entry
    /// per depth actually traversed (possibly empty), so `levels.len()` is the
    /// depth reached.
    pub levels: Vec<Vec<CallHierarchyItem>>,
    /// First-writer-wins edge from each discovered node back to the node it
    /// was reached through. The anchor has one where the graph leads back to
    /// it.
    pub predecessor: HashMap<NodeKey, NodeKey>,
    /// The anchor as such a cycle names it. It is no discovery, so no level
    /// lists it.
    pub anchor_again: Option<CallHierarchyItem>,
    /// The walk stopped at the depth cap with nodes on its last level whose
    /// own neighbours it did not ask for, so the graph past the cap is
    /// unknown and the discovered one a lower bound. A graph that ends
    /// exactly at the cap reads the same; only a deeper walk tells them apart.
    pub max_depth_reached: bool,
    /// At least one node's neighbour list was cut at `max_neighbors_per_node`,
    /// so the discovered set is a lower bound.
    pub truncated: bool,
    /// Present when any hop ran under degraded workspace indexing — every
    /// count is then a lower bound.
    pub indexing: Option<IndexingDegradation>,
    /// What the hops leave out that `indexing` does not say ([`unmarked`]).
    pub left_out: Vec<LeftOut>,
    /// At least one hop's call-hierarchy request failed (LSP error/unavailable)
    /// and was treated as an empty neighbour set. The discovered graph — and any
    /// count derived from it — is therefore a lower bound.
    pub failed_hops: bool,
    /// At least one of those failed because the command's `lsp.timeout_secs`
    /// budget ran out, which a larger budget, not a retry alone, reaches.
    pub hops_timed_out: bool,
}

impl CallGraphWalk {
    /// The walk's own bounds or a failed hop left the discovered graph short
    /// of what the server holds.
    pub fn is_lower_bound(&self) -> bool {
        self.max_depth_reached || self.truncated || self.failed_hops
    }

    /// The hint a walk the command's budget cut short carries, naming
    /// `lsp.timeout_secs`, whose value is `secs`.
    pub fn timed_out_hint(&self, secs: u64) -> Option<String> {
        self.hops_timed_out
            .then(|| crate::cli::response::disclosure::LowerBound::WalkTimedOut { secs }.hint())
    }

    /// Depth actually reached (number of levels traversed).
    pub fn depth_reached(&self) -> u32 {
        self.levels.len() as u32
    }

    /// Reconstruct the shortest discovered path from `anchor` to `target` as
    /// the ordered node keys from the first hop through `target` (the anchor
    /// itself is excluded, unless the path leads back to it). Returns `None`
    /// when `target` was not reached.
    ///
    /// The path is shortest because BFS assigns each node its first
    /// (shallowest) predecessor, and deterministic because the frontier and
    /// neighbour orders are sorted during the walk.
    pub fn path_to(&self, anchor: &NodeKey, target: &NodeKey) -> Option<Vec<NodeKey>> {
        let mut chain = vec![target.clone()];
        let mut reached_from = self.predecessor.get(target)?;
        while reached_from != anchor {
            chain.push(reached_from.clone());
            reached_from = self.predecessor.get(reached_from)?;
        }
        chain.reverse();
        Some(chain)
    }
}

pub(crate) fn key_of(item: &CallHierarchyItem) -> NodeKey {
    (
        item.location.file.clone(),
        item.location.line,
        item.location.column,
    )
}

/// What a node calls. Python runs a class's constructor where the class is
/// called, and its server gives that call as one of the class, which calls
/// nothing itself: such a node's calls are its constructors'.
async fn calls_of(
    lsp: &dyn LspService,
    root: &Path,
    node: &NodeKey,
    kind: Option<SymbolKind>,
) -> Result<Indexed<Vec<CallHierarchyItem>>, LspError> {
    let constructors = match kind {
        Some(SymbolKind::Class) if Language::from_path(&node.0) == Language::Python => {
            constructors_of(lsp, root, node).await?
        }
        _ => Vec::new(),
    };
    if constructors.is_empty() {
        return lsp.outgoing_calls(&node.0, node.1, node.2).await;
    }
    let mut calls = Indexed::complete(Vec::new());
    for (file, line, column) in &constructors {
        let more = lsp.outgoing_calls(file, *line, *column).await?;
        calls.indexing = calls.indexing.max(more.indexing);
        calls.data.extend(more.data);
    }
    Ok(calls)
}

/// Where the constructors calling a Python class runs are declared: in the
/// class or, where it declares none, in the nearest class of the project it
/// inherits one from. None where that lies outside the project.
async fn constructors_of(
    lsp: &dyn LspService,
    root: &Path,
    class: &NodeKey,
) -> Result<Vec<NodeKey>, LspError> {
    let source = ProjectSource::of(root);
    let mut seen: HashSet<NodeKey> = HashSet::new();
    let mut pending = VecDeque::from([class.clone()]);
    while let Some(at) = pending.pop_front() {
        let (file, line, column) = &at;
        if !source.holds(file) || !seen.insert(at.clone()) {
            continue;
        }
        let content = std::fs::read_to_string(file)?;
        let members = SymbolExtractor::shared().extract_members(file, &content, Language::Python);
        let own: Vec<NodeKey> = members
            .iter()
            .filter(|member| runs_through_its_type(Language::Python, &member.name))
            .map(|member| (member.location.line, member.location.column))
            .filter(|(member_line, member_column)| {
                holder_of(&members, *member_line, *member_column).is_some_and(|holder| {
                    (holder.location.line, holder.location.column) == (*line, *column)
                })
            })
            .map(|(line, column)| (file.clone(), line, column))
            .collect();
        if !own.is_empty() {
            return Ok(own);
        }
        let above = supertypes_of_type(&content, Language::Python, *line, *column);
        for name in above.into_iter().flat_map(|above| above.names) {
            let definition = lsp.goto_definition(file, name.line, name.column).await?;
            pending.extend(definition.data.map(|definition| {
                let at = definition.location;
                (at.file, at.line, at.column)
            }));
        }
    }
    Ok(Vec::new())
}

/// Walk the call hierarchy from `anchor` in `direction`, breadth-first, as far
/// as `cfg` lets it. A node that is not the project's own source is found but
/// not walked past: a library's calls lead into the library, never back to the
/// project under `root`. Returns the discovered graph with honest lower-bound
/// markers — never an over-approximation.
pub async fn walk(
    lsp: &dyn LspService,
    root: &Path,
    anchor: NodeKey,
    direction: Direction,
    cfg: &WalkConfig<'_>,
) -> CallGraphWalk {
    let source = ProjectSource::of(root);
    let mut visited: HashSet<NodeKey> = HashSet::new();
    visited.insert(anchor.clone());

    let mut predecessor: HashMap<NodeKey, NodeKey> = HashMap::new();
    let mut anchor_again: Option<CallHierarchyItem> = None;
    let mut frontier: Vec<(NodeKey, Option<SymbolKind>)> = vec![(anchor.clone(), None)];
    let mut levels: Vec<Vec<CallHierarchyItem>> = Vec::new();
    let mut max_depth_reached = false;
    let mut truncated = false;
    let mut failed_hops = false;
    let mut hops_timed_out = false;
    // Aggregates the computation-time snapshot of every hop: if ANY hop ran
    // under degraded indexing the whole walk is a lower bound, and quiescence
    // landing mid-walk must not strip that.
    let mut indexing: Option<IndexingDegradation> = None;
    let mut left_out = Vec::new();

    for depth in 1.. {
        // Deterministic frontier order so the predecessor first-writer-wins
        // assignment and the reconstructed path are reproducible.
        frontier.sort_by(|(a, _), (b, _)| a.cmp(b));

        let neighbors_per_node: Vec<_> = futures::stream::iter(&frontier)
            .map(|(node, kind)| async move {
                match direction {
                    Direction::Incoming => lsp.incoming_calls(&node.0, node.1, node.2).await,
                    Direction::Outgoing => calls_of(lsp, root, node, *kind).await,
                }
            })
            .buffered(SERVER_QUERY_CONCURRENCY)
            .collect()
            .await;

        let mut level_items: Vec<CallHierarchyItem> = Vec::new();
        let mut next_frontier: Vec<(NodeKey, Option<SymbolKind>)> = Vec::new();

        for ((parent, _), neighbors) in frontier.iter().zip(neighbors_per_node) {
            let mut items = match neighbors {
                Ok(indexed) => {
                    indexing = indexing.max(indexed.indexing);
                    left_out.extend(unmarked(indexed.left_out));
                    indexed.data
                }
                // A failed hop is treated as empty so the walk can continue, but
                // it is NOT a genuine empty neighbour set — flag it so a derived
                // count degrades to a lower bound.
                Err(error) => {
                    failed_hops = true;
                    hops_timed_out |= matches!(error, LspError::Timeout(_));
                    Vec::new()
                }
            };
            if items.len() > cfg.max_neighbors_per_node {
                truncated = true;
            }
            // Sort before the cap so which neighbours survive truncation — and
            // their predecessor edges — are stable across runs.
            items.sort_by_key(key_of);
            for item in items.into_iter().take(cfg.max_neighbors_per_node) {
                let key = key_of(&item);
                if !visited.insert(key.clone()) {
                    if key == anchor && anchor_again.is_none() {
                        predecessor.insert(key, parent.clone());
                        anchor_again = Some(item);
                    }
                    continue;
                }
                predecessor.insert(key.clone(), parent.clone());
                if source.holds(&item.location.file) {
                    next_frontier.push((key, Some(item.kind)));
                }
                level_items.push(item);
            }
        }

        levels.push(level_items);

        if next_frontier.is_empty() || cfg.until.is_some_and(|node| predecessor.contains_key(node))
        {
            break;
        }
        // The final level's neighbours are never asked for, so whether any lie
        // past the depth is unknown, and a node left to ask counts as reaching
        // it.
        if cfg.max_depth.is_some_and(|max| depth >= max) {
            max_depth_reached = true;
            break;
        }
        frontier = next_frontier;
    }

    CallGraphWalk {
        levels,
        predecessor,
        anchor_again,
        max_depth_reached,
        truncated,
        indexing,
        left_out,
        failed_hops,
        hops_timed_out,
    }
}

/// Shared LSP test double for call-graph walks: answers `incoming_calls` /
/// `outgoing_calls` / `find_implementations` from fixed maps and panics on
/// any other method, which `walk` and `blast_radius::compute` must never
/// reach. Lives outside `mod tests` so both this module's and
/// `blast_radius`'s test suites use one definition.
#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use std::collections::{HashMap, HashSet};
    use std::path::Path;

    use async_trait::async_trait;

    use crate::error::LspError;
    use crate::models::lsp::{
        FindSymbolsOptions, HoverInfo, Indexed, PrepareRenameResult, RenameResult,
    };
    use crate::models::symbol::{Language, Location, Symbol, SymbolKind};

    /// Maps a `(line, column)` position to its neighbours in each direction,
    /// and answers the dynamic-dispatch probe with a fixed implementation set
    /// or a synthesised JSON-RPC error (`Err(code)`).
    pub(crate) struct CallGraphStub {
        pub incoming: HashMap<(u32, u32), Vec<CallHierarchyItem>>,
        pub outgoing: HashMap<(u32, u32), Vec<CallHierarchyItem>>,
        pub implementations: Result<Vec<Location>, i32>,
        /// Positions whose `incoming_calls`/`outgoing_calls` return an error,
        /// to exercise the swallowed-hop `failed_hops` lower-bound marker.
        pub errors: HashSet<(u32, u32)>,
        /// Positions whose hop the command's budget ran out on.
        pub timeouts: HashSet<(u32, u32)>,
    }

    impl CallGraphStub {
        fn hop_failure(&self, line: u32, column: u32) -> Option<LspError> {
            if self.timeouts.contains(&(line, column)) {
                return Some(LspError::timeout(
                    "LSP work exceeded its shared time budget",
                ));
            }
            self.errors
                .contains(&(line, column))
                .then(|| LspError::server_error_friendly(-32000, "stub hop error".to_string()))
        }
    }

    impl CallGraphStub {
        /// An outgoing-only stub (the reachability/path shape). The
        /// incoming-only shape is built as a struct literal by the
        /// blast-radius suite, which also sets `implementations`.
        pub(crate) fn outgoing(map: HashMap<(u32, u32), Vec<CallHierarchyItem>>) -> Self {
            Self {
                incoming: HashMap::new(),
                outgoing: map,
                implementations: Ok(vec![]),
                errors: HashSet::new(),
                timeouts: HashSet::new(),
            }
        }
    }

    /// A caller/callee item at `src/lib.rs:line:1`.
    pub(crate) fn node(line: u32) -> CallHierarchyItem {
        CallHierarchyItem {
            name: format!("node_{line}"),
            kind: SymbolKind::Function,
            location: Location::point(PathBuf::from("src/lib.rs"), line, 1),
            call_site: None,
        }
    }

    #[async_trait]
    impl LspService for CallGraphStub {
        async fn incoming_calls(
            &self,
            _file: &Path,
            line: u32,
            column: u32,
        ) -> Result<Indexed<Vec<CallHierarchyItem>>, LspError> {
            if let Some(failure) = self.hop_failure(line, column) {
                return Err(failure);
            }
            Ok(Indexed::complete(
                self.incoming
                    .get(&(line, column))
                    .cloned()
                    .unwrap_or_default(),
            ))
        }

        async fn outgoing_calls(
            &self,
            _file: &Path,
            line: u32,
            column: u32,
        ) -> Result<Indexed<Vec<CallHierarchyItem>>, LspError> {
            if let Some(failure) = self.hop_failure(line, column) {
                return Err(failure);
            }
            Ok(Indexed::complete(
                self.outgoing
                    .get(&(line, column))
                    .cloned()
                    .unwrap_or_default(),
            ))
        }

        async fn find_implementations(
            &self,
            _file: &Path,
            _line: u32,
            _column: u32,
        ) -> Result<Indexed<Vec<Location>>, LspError> {
            self.implementations
                .clone()
                .map(Indexed::complete)
                .map_err(|code| LspError::server_error_friendly(code, "stub error".to_string()))
        }

        async fn find_symbols(
            &self,
            _file: &Path,
            _options: FindSymbolsOptions,
        ) -> Result<Vec<Symbol>, LspError> {
            unreachable!()
        }
        async fn workspace_symbols(
            &self,
            _query: &str,
            _language: Language,
        ) -> Result<Indexed<Vec<Symbol>>, LspError> {
            unreachable!()
        }
        async fn find_references(
            &self,
            _file: &Path,
            _line: u32,
            _column: u32,
        ) -> Result<Indexed<Vec<Location>>, LspError> {
            unreachable!()
        }
        async fn goto_definition(
            &self,
            _file: &Path,
            _line: u32,
            _column: u32,
        ) -> Result<Indexed<Option<crate::models::lsp::Definition>>, LspError> {
            unreachable!()
        }
        async fn goto_type_definition(
            &self,
            _file: &Path,
            _line: u32,
            _column: u32,
        ) -> Result<Indexed<Vec<Location>>, LspError> {
            unreachable!()
        }
        async fn hover(
            &self,
            _file: &Path,
            _line: u32,
            _column: u32,
        ) -> Result<Indexed<Option<HoverInfo>>, LspError> {
            unreachable!()
        }
        async fn diagnostics(
            &self,
            _file: &Path,
        ) -> Result<crate::models::diagnostic::DiagnosticsReport, LspError> {
            unreachable!()
        }
        async fn prepare_rename(
            &self,
            _file: &Path,
            _line: u32,
            _column: u32,
        ) -> Result<Option<PrepareRenameResult>, LspError> {
            unreachable!()
        }
        async fn rename(
            &self,
            _file: &Path,
            _line: u32,
            _column: u32,
            _new_name: &str,
        ) -> Result<Indexed<Option<RenameResult>>, LspError> {
            unreachable!()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{CallGraphStub, node};
    use super::*;
    use std::collections::HashMap;

    fn anchor() -> NodeKey {
        (PathBuf::from("src/lib.rs"), 10, 5)
    }

    fn walk_outgoing(
        outgoing: HashMap<(u32, u32), Vec<CallHierarchyItem>>,
        cfg: WalkConfig,
    ) -> CallGraphWalk {
        let stub = CallGraphStub::outgoing(outgoing);
        tokio_test::block_on(walk(
            &stub,
            Path::new(""),
            anchor(),
            Direction::Outgoing,
            &cfg,
        ))
    }

    #[test]
    fn swallowed_interior_hop_error_sets_failed_hops() {
        // anchor (10,5) -> node_20 (20,1); node_20's own outgoing hop errors,
        // so the walk cannot see past it. The result must be flagged a lower
        // bound (`failed_hops`) rather than a clean, exhaustive empty.
        let mut outgoing = HashMap::new();
        outgoing.insert((10, 5), vec![node(20)]);
        let mut stub = CallGraphStub::outgoing(outgoing);
        stub.errors.insert((20, 1));
        // Depth > 1 so the walk actually issues node_20's (erroring) hop.
        let cfg = WalkConfig {
            max_depth: Some(3),
            ..Default::default()
        };
        let errored = tokio_test::block_on(walk(
            &stub,
            Path::new(""),
            anchor(),
            Direction::Outgoing,
            &cfg,
        ));
        assert!(
            errored.failed_hops,
            "a swallowed hop error must set the failed_hops lower-bound marker"
        );

        // The same shape without the error is a genuine, complete walk.
        let mut clean = HashMap::new();
        clean.insert((10, 5), vec![node(20)]);
        let clean_walk = walk_outgoing(
            clean,
            WalkConfig {
                max_depth: Some(3),
                ..Default::default()
            },
        );
        assert!(!clean_walk.failed_hops);
    }

    /// A hop the command's budget ran out on is told apart from one that
    /// failed otherwise, so the walk can say which a larger budget reaches:
    /// its hint names `lsp.timeout_secs`, and the other failure has none.
    #[test]
    fn a_hop_the_budget_ran_out_on_is_named_as_such() {
        let cfg = WalkConfig {
            max_depth: Some(3),
            ..Default::default()
        };
        let walked = |timed_out: bool| {
            let mut outgoing = HashMap::new();
            outgoing.insert((10, 5), vec![node(20)]);
            let mut stub = CallGraphStub::outgoing(outgoing);
            match timed_out {
                true => stub.timeouts.insert((20, 1)),
                false => stub.errors.insert((20, 1)),
            };
            tokio_test::block_on(walk(
                &stub,
                Path::new(""),
                anchor(),
                Direction::Outgoing,
                &cfg,
            ))
        };

        let spent = walked(true);
        assert!(spent.failed_hops && spent.hops_timed_out);
        let hint = spent.timed_out_hint(7).expect("a spent budget is named");
        assert!(hint.contains("lsp.timeout_secs = 7"), "{hint}");

        let failed = walked(false);
        assert!(failed.failed_hops && !failed.hops_timed_out);
        assert!(failed.timed_out_hint(7).is_none());
    }

    #[test]
    fn direction_selects_the_hop_method() {
        // The same key resolves through outgoing_calls under Outgoing; the
        // incoming map (which would answer differently) is never consulted.
        let mut outgoing = HashMap::new();
        outgoing.insert((10, 5), vec![node(20)]);
        let stub = CallGraphStub {
            incoming: {
                let mut m = HashMap::new();
                m.insert((10, 5), vec![node(99)]);
                m
            },
            outgoing,
            implementations: Ok(vec![]),
            errors: std::collections::HashSet::new(),
            timeouts: std::collections::HashSet::new(),
        };
        let out = tokio_test::block_on(walk(
            &stub,
            Path::new(""),
            anchor(),
            Direction::Outgoing,
            &WalkConfig::default(),
        ));
        assert_eq!(out.levels[0].len(), 1);
        assert_eq!(out.levels[0][0].location.line, 20);

        let inc = tokio_test::block_on(walk(
            &stub,
            Path::new(""),
            anchor(),
            Direction::Incoming,
            &WalkConfig::default(),
        ));
        assert_eq!(inc.levels[0][0].location.line, 99);
    }

    #[test]
    fn fan_out_over_cap_sets_truncated() {
        let mut outgoing = HashMap::new();
        outgoing.insert((10, 5), vec![node(20), node(30), node(40)]);
        let out = walk_outgoing(
            outgoing,
            WalkConfig {
                max_depth: Some(1),
                max_neighbors_per_node: 2,
                ..Default::default()
            },
        );
        assert_eq!(out.levels[0].len(), 2);
        assert!(out.truncated);
        // Deterministic survivors: lowest keys kept (lines 20, 30).
        let kept: Vec<u32> = out.levels[0].iter().map(|i| i.location.line).collect();
        assert_eq!(kept, vec![20, 30]);
    }

    #[test]
    fn bounded_not_reached_vs_clean_exhaustion() {
        // A chain anchor->20->30; depth 1 stops bounded (20 has more to give).
        let mut outgoing = HashMap::new();
        outgoing.insert((10, 5), vec![node(20)]);
        outgoing.insert((20, 1), vec![node(30)]);
        let bounded = walk_outgoing(
            outgoing.clone(),
            WalkConfig {
                max_depth: Some(1),
                max_neighbors_per_node: 8,
                ..Default::default()
            },
        );
        assert!(bounded.max_depth_reached, "depth cap hit with a node found");

        // Depth 3 over the same 2-hop chain exhausts before the cap.
        let exhausted = walk_outgoing(
            outgoing,
            WalkConfig {
                max_depth: Some(3),
                max_neighbors_per_node: 8,
                ..Default::default()
            },
        );
        assert!(
            !exhausted.max_depth_reached,
            "frontier emptied before the cap"
        );
        assert_eq!(exhausted.depth_reached(), 3); // levels: d1=[20], d2=[30], d3=[]
    }

    #[test]
    fn path_reconstruction_is_shortest_and_deterministic() {
        // Two routes to node 40: anchor->20->40 (len 2) and anchor->25->35->40
        // (len 3). BFS must report the length-2 chain, identically each run.
        let mut outgoing = HashMap::new();
        outgoing.insert((10, 5), vec![node(20), node(25)]);
        outgoing.insert((20, 1), vec![node(40)]);
        outgoing.insert((25, 1), vec![node(35)]);
        outgoing.insert((35, 1), vec![node(40)]);
        let target: NodeKey = (PathBuf::from("src/lib.rs"), 40, 1);

        let mut seen = std::collections::HashSet::new();
        for _ in 0..50 {
            let out = walk_outgoing(
                outgoing.clone(),
                WalkConfig {
                    max_depth: Some(5),
                    max_neighbors_per_node: 8,
                    ..Default::default()
                },
            );
            let chain = out.path_to(&anchor(), &target).expect("target reachable");
            let lines: Vec<u32> = chain.iter().map(|(_, l, _)| *l).collect();
            seen.insert(lines);
        }
        assert_eq!(seen.len(), 1, "path is deterministic across runs");
        assert_eq!(seen.into_iter().next().unwrap(), vec![20, 40]);
    }

    /// With no depth given the graph alone ends the walk, or the hop that
    /// reaches the node looked for: nothing past it is asked, which the
    /// failure waiting there would show.
    #[test]
    fn a_walk_ends_with_the_node_it_looks_for() {
        let chain: Vec<u32> = (2..=9).map(|n| n * 10).collect();
        let mut outgoing = HashMap::from([((10, 5), vec![node(20)])]);
        for hop in chain.windows(2) {
            outgoing.insert((hop[0], 1), vec![node(hop[1])]);
        }
        let mut stub = CallGraphStub::outgoing(outgoing);
        stub.errors.insert((90, 1));
        let to = |line| {
            let target: NodeKey = (PathBuf::from("src/lib.rs"), line, 1);
            let cfg = WalkConfig {
                until: Some(&target),
                ..Default::default()
            };
            let walked = tokio_test::block_on(walk(
                &stub,
                Path::new(""),
                anchor(),
                Direction::Outgoing,
                &cfg,
            ));
            let hops = walked.path_to(&anchor(), &target).map(|path| path.len());
            (hops, walked.failed_hops, walked.max_depth_reached)
        };
        assert_eq!(to(90), (Some(8), false, false));
        assert_eq!(to(999), (None, true, false));
    }

    /// A library's callable is found and not walked past, whether it lies
    /// outside the project or in a dependency directory under its root.
    #[test]
    fn a_library_is_not_walked_into() {
        let at = |file: &str, line: u32| {
            let mut item = node(line);
            item.location.file = PathBuf::from(file);
            item
        };
        let mut stub = CallGraphStub::outgoing(HashMap::from([(
            (10, 5),
            vec![
                at("/usr/lib/std.rs", 20),
                at("/repo/node_modules/dep/index.js", 30),
                at("/repo/src/lib.rs", 40),
            ],
        )]));
        stub.errors.extend([(20, 1), (30, 1)]);
        let walked = tokio_test::block_on(walk(
            &stub,
            Path::new("/repo"),
            anchor(),
            Direction::Outgoing,
            &WalkConfig::default(),
        ));
        assert_eq!(walked.levels[0].len(), 3);
        assert!(!walked.failed_hops, "a library's callable was asked about");
    }

    #[test]
    fn path_to_unreached_target_is_none() {
        let mut outgoing = HashMap::new();
        outgoing.insert((10, 5), vec![node(20)]);
        let out = walk_outgoing(
            outgoing,
            WalkConfig {
                max_depth: Some(3),
                max_neighbors_per_node: 8,
                ..Default::default()
            },
        );
        let missing: NodeKey = (PathBuf::from("src/lib.rs"), 999, 1);
        assert!(out.path_to(&anchor(), &missing).is_none());
        assert!(out.path_to(&anchor(), &anchor()).is_none());
    }

    /// A function that calls itself, or is called by one it calls, is reached
    /// from itself. It is still no discovery of the walk, so what counts the
    /// levels does not count it.
    #[test]
    fn a_cycle_is_a_path_back_to_the_anchor() {
        let back = || {
            let mut item = node(10);
            item.location.column = 5;
            item
        };
        for (outgoing, hops) in [
            (HashMap::from([((10, 5), vec![back()])]), 1),
            (
                HashMap::from([((10, 5), vec![node(20)]), ((20, 1), vec![back()])]),
                2,
            ),
        ] {
            let target = anchor();
            let cfg = WalkConfig {
                until: Some(&target),
                ..Default::default()
            };
            let out = walk_outgoing(outgoing, cfg);
            let path = out.path_to(&anchor(), &target).expect("a cycle");
            assert_eq!((path.len(), path.last()), (hops, Some(&target)));
            assert_eq!(out.levels.iter().flatten().count(), hops - 1);
        }
    }
}
