use anyhow::Result;
use clap::Args;

use crate::app::App;
use crate::cli::LocationArg;
use crate::cli::analysis::LocationAnalysis;
use crate::cli::blast_radius::{self, BlastRadius, DispatchStatus};
use crate::cli::call_graph::WalkConfig;
use crate::cli::python_members::{Qualifier, qualifier};
use crate::cli::response::disclosure::LowerBound;
use crate::cli::response::{
    AffectedFileOutput, ImpactOutput, RefOutput, TargetOutput, TestCoverageOutput,
};
use crate::cli::supertypes::{Given, Supertypes};
use crate::cli::symbol_discovery::is_single_file_concentration;
use crate::cli::utils::shell_arg;
use crate::constants::defaults::{CALL_GRAPH_MAX_DEPTH, IMPACT_DEFAULT_DEPTH, IMPACT_FILES_LIMIT};
use crate::models::lsp::FindSymbolsOptions;

use super::common::anchor_of;

#[derive(Args, Debug)]
pub struct ImpactArgs {
    #[command(flatten)]
    pub loc: LocationArg,

    /// Maximum affected files to list
    #[arg(long, default_value_t = IMPACT_FILES_LIMIT)]
    pub limit: usize,

    /// Transitive caller depth (1 = direct callers only, max 3).
    /// Each extra hop costs an LSP round-trip per caller, so prefer 1
    /// for surveys and 2-3 only when ranking blast radius matters.
    #[arg(long, default_value_t = IMPACT_DEFAULT_DEPTH)]
    pub depth: u32,
}

pub async fn execute(args: ImpactArgs, app: &App) -> Result<()> {
    let ctx = &app.output;
    let loc = args.loc.parse()?.resolve(None)?;
    let test_scope = app.test_scope();
    let root = ctx.root();
    let depth = args.depth.clamp(1, CALL_GRAPH_MAX_DEPTH);
    let limit = normalize_limit(args.limit);

    let analysis = match anchor_of(
        app,
        &loc,
        FindSymbolsOptions::default().with_body().with_depth(10),
    )
    .await
    {
        Ok(anchor) => LocationAnalysis::for_anchor(app.lsp.as_ref(), anchor, root).await,
        Err(e) => Err(e),
    };
    match analysis {
        Ok(analysis) => {
            let classified = analysis.classify(test_scope);

            let mut affected_files: Vec<AffectedFileOutput> = classified
                .file_counts
                .into_iter()
                .map(|(path, (is_test, refs))| AffectedFileOutput {
                    file: ctx.relative_path(&path),
                    is_test,
                    refs,
                })
                .collect();
            rank_affected_files(&mut affected_files);
            let total_files = affected_files.len();
            affected_files.truncate(limit);

            let test_files: Vec<String> = classified
                .test_refs
                .iter()
                .map(|r| ctx.relative_path(&r.file))
                .collect::<std::collections::BTreeSet<_>>()
                .into_iter()
                .collect();

            let target = TargetOutput::from_analysis(&analysis, root);

            let exported = analysis.is_exported();
            let anchor_kind = analysis.target().map(|symbol| symbol.kind);

            let blast_radius = blast_radius::compute(
                app.lsp.as_ref(),
                &analysis.anchor.file,
                analysis.anchor.line,
                analysis.anchor.column,
                anchor_kind,
                test_scope,
                &WalkConfig {
                    max_depth: depth,
                    ..Default::default()
                },
            )
            .await
            .ok();

            let anchor = format!(
                "{}:{}:{}",
                ctx.relative_path(&analysis.anchor.file),
                analysis.anchor.line,
                analysis.anchor.column,
            );
            let next_commands = impact_next_commands(
                &anchor,
                total_files,
                limit,
                classified.total,
                depth,
                blast_radius.as_ref(),
            );

            let member = qualifier(app, &analysis.anchor.file);
            // A caller graph the budget cut short leads: its counts are a
            // lower bound for a reason a larger budget, not a retry, settles.
            let walk_timed_out = blast_radius
                .as_ref()
                .filter(|radius| radius.hops_timed_out)
                .map(|_| {
                    LowerBound::WalkTimedOut {
                        secs: app.config().lsp.timeout_secs,
                    }
                    .hint()
                });
            let uncounted = Supertypes::new(app.lsp.as_ref(), root)
                .hints_of(&analysis, Given::ReferencesAndCallers)
                .await;
            let response = ImpactOutput {
                hints: walk_timed_out
                    .into_iter()
                    .chain(member.iter().map(|q| q.hint.clone()))
                    .chain(analysis.member_reach_hint())
                    .chain(uncounted)
                    .chain(analysis.anchor().outside_project_hint(root, "references"))
                    .collect(),
                coverage_gaps: member.iter().map(Qualifier::coverage_gap).collect(),
                target,
                refs: RefOutput {
                    count: classified.total,
                    test: classified.test,
                    prod: classified.prod,
                    files: Some(total_files),
                    modules: Some(classified.unique_modules),
                    is_exported: exported,
                    // The reference counts come from the same find_references
                    // query; disclose its degradation so a warming-index lower
                    // bound is never read as an authoritative count.
                    indexing: analysis.indexing(),
                    incomplete: analysis.omits_input(root),
                },
                coverage: TestCoverageOutput {
                    count: classified.test,
                    files: test_files,
                },
                files: affected_files,
                blast_radius,
                next_commands,
            };

            ctx.print_success(response);
        }
        Err(e) => ctx.print_error(e),
    }

    Ok(())
}

/// Gated follow-up commands, in fixed priority order. Every gate keys off
/// a disclosure the output already carries: `max_depth_reached` means the
/// walk did not look past its final level, so one more depth widens a graph
/// not known to be complete (silent at `CALL_GRAPH_MAX_DEPTH`); an `incomplete`
/// dynamic dispatch means `find_implementations` returned a non-empty set,
/// so the steered command enumerates exactly the unfolded implementations
/// (`unavailable` is excluded — that lookup already failed, steering to it
/// would dead-end); a truncated file list re-runs with the exact total, so
/// the complete re-run can never re-fire the gate; a single-file
/// concentration reads best through the snippeted reference list there.
/// An `impact` re-run carries the call's other flag whenever it differs
/// from its default, so following one suggestion never silently resets
/// the other dimension and re-fires its gate. Both flags arrive
/// normalized (`depth` clamped to 1..=`CALL_GRAPH_MAX_DEPTH`, `limit`
/// floored at 1 where args are read), so a carried flag is always a
/// value worth re-running with.
/// `--limit 0` would empty the file list and make every re-run
/// suggestion carry an always-truncating flag; floor it at the input
/// boundary, like `depth`.
fn normalize_limit(limit: usize) -> usize {
    limit.max(1)
}

/// Most-referenced first, path as the tiebreak. The rows arrive in hash-map
/// order and a truncation follows, so the comparator must be a total order
/// (paths are unique) — a bare count sort would let arrival order pick which
/// equal-count files survive the cap, a different answer every run.
fn rank_affected_files(files: &mut [AffectedFileOutput]) {
    files.sort_by(|a, b| b.refs.cmp(&a.refs).then_with(|| a.file.cmp(&b.file)));
}

fn impact_next_commands(
    anchor: &str,
    total_files: usize,
    limit: usize,
    total_refs: usize,
    depth: u32,
    blast_radius: Option<&BlastRadius>,
) -> Vec<String> {
    let anchor = shell_arg(anchor);
    let limit_flag = if limit == IMPACT_FILES_LIMIT {
        String::new()
    } else {
        format!(" --limit {limit}")
    };
    let depth_flag = if depth == IMPACT_DEFAULT_DEPTH {
        String::new()
    } else {
        format!(" --depth {depth}")
    };

    let mut commands = Vec::new();
    if blast_radius.is_some_and(|b| b.max_depth_reached) && depth < CALL_GRAPH_MAX_DEPTH {
        commands.push(format!(
            "symora impact --depth {}{limit_flag} -- {anchor}",
            depth + 1
        ));
    }
    if blast_radius
        .and_then(|b| b.dynamic_dispatch)
        .is_some_and(|d| d.status == DispatchStatus::Incomplete)
    {
        commands.push(format!("symora implementations -- {anchor}"));
    }
    if total_files > limit {
        commands.push(format!(
            "symora impact --limit {total_files}{depth_flag} -- {anchor}"
        ));
    }
    if is_single_file_concentration(total_files, total_refs) {
        commands.push(format!("symora refs --snippet -- {anchor}"));
    }
    commands.truncate(3);
    commands
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::blast_radius::DynamicDispatch;

    fn radius(max_depth_reached: bool, dispatch: Option<DispatchStatus>) -> BlastRadius {
        BlastRadius {
            direct_callers: 2,
            transitive_callers: 4,
            depth: 1,
            max_depth_reached,
            callers_truncated: false,
            indexing: None,
            failed_hops: false,
            hops_timed_out: false,
            incomplete: max_depth_reached,
            dynamic_dispatch: dispatch.map(|status| DynamicDispatch {
                status,
                implementations: (status == DispatchStatus::Incomplete).then_some(2),
            }),
            callers_by_depth: vec![],
            test_caller_ratio: None,
        }
    }

    #[test]
    fn depth_gate_reruns_one_deeper() {
        let radius = radius(true, None);
        let commands = impact_next_commands("src/main.rs:10:5", 3, 50, 8, 1, Some(&radius));
        assert_eq!(
            commands,
            vec!["symora impact --depth 2 -- 'src/main.rs:10:5'"]
        );
    }

    #[test]
    fn depth_gate_silent_at_max() {
        let radius = radius(true, None);
        let commands = impact_next_commands(
            "src/main.rs:10:5",
            3,
            50,
            8,
            CALL_GRAPH_MAX_DEPTH,
            Some(&radius),
        );
        assert!(commands.is_empty());
    }

    #[test]
    fn incomplete_dispatch_steers_to_implementations() {
        let incomplete = radius(false, Some(DispatchStatus::Incomplete));
        assert_eq!(
            impact_next_commands("src/main.rs:10:5", 3, 50, 8, 1, Some(&incomplete)),
            vec!["symora implementations -- 'src/main.rs:10:5'"]
        );

        let unavailable = radius(false, Some(DispatchStatus::Unavailable));
        assert!(
            impact_next_commands("src/main.rs:10:5", 3, 50, 8, 1, Some(&unavailable)).is_empty()
        );
    }

    #[test]
    fn files_truncation_reruns_with_exact_limit() {
        let commands = impact_next_commands("src/main.rs:10:5", 80, 50, 200, 1, None);
        assert_eq!(
            commands,
            vec!["symora impact --limit 80 -- 'src/main.rs:10:5'"]
        );
    }

    /// Each `impact` re-run carries the other flag's non-default value, so
    /// an agent following one suggestion can't oscillate between the
    /// depth and limit gates.
    #[test]
    fn depth_rerun_carries_non_default_limit() {
        let radius = radius(true, None);
        let commands = impact_next_commands("src/main.rs:10:5", 3, 10, 8, 1, Some(&radius));
        assert_eq!(
            commands,
            vec!["symora impact --depth 2 --limit 10 -- 'src/main.rs:10:5'"]
        );
    }

    #[test]
    fn limit_rerun_carries_non_default_depth() {
        let commands = impact_next_commands("src/main.rs:10:5", 80, 50, 200, 2, None);
        assert_eq!(
            commands,
            vec!["symora impact --limit 80 --depth 2 -- 'src/main.rs:10:5'"]
        );
    }

    #[test]
    fn concentration_steers_to_refs_snippet() {
        let commands = impact_next_commands("src/main.rs:10:5", 1, 50, 5, 1, None);
        assert_eq!(
            commands,
            vec!["symora refs --snippet -- 'src/main.rs:10:5'"]
        );
    }

    #[test]
    fn commands_cap_at_three_in_fixed_order() {
        let radius = radius(true, Some(DispatchStatus::Incomplete));
        let commands = impact_next_commands("src/main.rs:10:5", 2, 1, 5, 1, Some(&radius));
        assert_eq!(
            commands,
            vec![
                "symora impact --depth 2 --limit 1 -- 'src/main.rs:10:5'",
                "symora implementations -- 'src/main.rs:10:5'",
                "symora impact --limit 2 -- 'src/main.rs:10:5'",
            ]
        );
    }

    /// `--limit 0` is floored to 1 where args are read, so even with the
    /// depth and limit gates firing together no suggestion can carry
    /// `--limit 0` back into a loop of always-truncated re-runs.
    #[test]
    fn zero_limit_is_normalized_before_both_gates() {
        let normalized = normalize_limit(0);
        let radius = radius(true, None);
        let commands = impact_next_commands("src/main.rs:10:5", 3, normalized, 8, 1, Some(&radius));
        assert_eq!(
            commands,
            vec![
                "symora impact --depth 2 --limit 1 -- 'src/main.rs:10:5'",
                "symora impact --limit 3 -- 'src/main.rs:10:5'",
            ]
        );
        assert!(commands.iter().all(|c| !c.contains("--limit 0")));
    }

    #[test]
    fn nothing_fires_emits_empty() {
        let radius = radius(false, None);
        assert!(impact_next_commands("src/main.rs:10:5", 3, 50, 8, 1, Some(&radius)).is_empty());
        assert!(impact_next_commands("src/main.rs:10:5", 3, 50, 8, 1, None).is_empty());
    }

    fn affected(file: &str, refs: usize) -> AffectedFileOutput {
        AffectedFileOutput {
            file: file.to_string(),
            is_test: false,
            refs,
        }
    }

    /// Equal-count files rank by path, so the order — and which files a
    /// `--limit` keeps — is the same whatever order the counts arrived in.
    #[test]
    fn equal_count_files_rank_the_same_from_any_arrival_order() {
        let mut one = vec![
            affected("b.rs", 2),
            affected("a.rs", 2),
            affected("c.rs", 5),
        ];
        let mut other = vec![
            affected("a.rs", 2),
            affected("c.rs", 5),
            affected("b.rs", 2),
        ];

        rank_affected_files(&mut one);
        rank_affected_files(&mut other);

        let order: Vec<&str> = one.iter().map(|f| f.file.as_str()).collect();
        assert_eq!(order, ["c.rs", "a.rs", "b.rs"]);
        assert_eq!(
            order,
            other.iter().map(|f| f.file.as_str()).collect::<Vec<_>>()
        );
    }
}
