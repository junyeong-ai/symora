use anyhow::Result;
use clap::Args;

use crate::app::App;
use crate::cli::LocationArg;
use crate::cli::analysis::LocationAnalysis;
use crate::cli::python_members::{Qualifier, qualifier};
use crate::cli::response::disclosure::{Cap, with_cap};
use crate::cli::response::{LocationOutput, RefsOutput, Section, TargetOutput};
use crate::cli::supertypes::{Given, Supertypes};
use crate::cli::symbol_discovery::is_single_file_concentration;
use crate::cli::utils::{read_line_at, read_lines_around, shell_arg, text_search};
use crate::models::lsp::FindSymbolsOptions;

use super::common::{anchor_of, lsp_error_at};

#[derive(Args, Debug)]
pub struct RefsArgs {
    #[command(flatten)]
    pub loc: LocationArg,

    /// Include source code snippet
    #[arg(long)]
    pub snippet: bool,

    /// Include N lines of surrounding context (overrides --snippet)
    #[arg(long)]
    pub context: Option<usize>,

    /// Maximum results
    #[arg(long)]
    pub limit: Option<usize>,
}

pub async fn execute(args: RefsArgs, app: &App) -> Result<()> {
    let ctx = &app.output;
    let cfg = app.config();
    let limit = args.limit.unwrap_or(cfg.lsp.refs_limit);
    let loc = args.loc.parse()?.resolve(None)?;

    let analysis = match anchor_of(
        app,
        &loc,
        FindSymbolsOptions::default().with_body().with_depth(10),
    )
    .await
    {
        Ok(anchor) => LocationAnalysis::for_anchor(app.lsp.as_ref(), anchor, ctx.root()).await,
        Err(e) => Err(e),
    };
    match analysis {
        Ok(analysis) => {
            let root = ctx.root();
            let usages = analysis.references();
            let total = usages.len();

            let items: Vec<LocationOutput> = usages
                .iter()
                .take(limit)
                .map(|l| {
                    let mut output = LocationOutput::from_location(l, root);
                    if let Some(n) = args.context {
                        if let Ok(s) = read_lines_around(&l.file, l.line, n) {
                            output.snippet = Some(s);
                        }
                    } else if args.snippet
                        && let Ok(s) = read_line_at(&l.file, l.line)
                    {
                        output.snippet = Some(s);
                    }
                    output
                })
                .collect();

            // Disclose the symbol the input resolved to. The signature reuses
            // the body the anchor's symbol read already fetched, so it costs no
            // extra lookup; it is surfaced once at the top level, never per
            // reference.
            let target = TargetOutput::from_analysis(&analysis, root).with_signature(
                analysis
                    .target()
                    .and_then(|target| target.signature.clone()),
            );

            let anchor = format!(
                "{}:{}:{}",
                ctx.relative_path(&analysis.anchor().file),
                analysis.anchor().line,
                analysis.anchor().column,
            );
            let declared = analysis
                .target()
                .filter(|_| analysis.anchor().is_resolved())
                .map(|symbol| symbol.name.as_str());
            let next_commands = refs_next_commands(&items, total, limit, &anchor, declared);
            // Captured when the reference query ran (LocationAnalysis),
            // not re-read here — quiescence landing mid-request must not
            // strip the marker from a lower-bound answer.
            let indexing = analysis.indexing();
            let incomplete = analysis.omits_input(root);
            // The lower-bound cause leads, ahead of the anchor's own hints:
            // what the position resolved to matters less than the count being
            // short, and the contract has this cause lead on every surface.
            // A member the server resolves elsewhere is a cause no retry
            // clears, so it leads.
            let member = qualifier(app, &analysis.anchor().file);
            let mut hints: Vec<String> = member.iter().map(|q| q.hint.clone()).collect();
            if incomplete {
                hints.push(format!(
                    "The language server's reference set for this declaration does not include \
                     the position given ({}:{}:{}), which is a usage of it; the count is a lower \
                     bound — the server left out at least that usage",
                    ctx.relative_path(&analysis.anchor().input.file),
                    analysis.anchor().input.line,
                    analysis.anchor().input.column,
                ));
            }
            hints.extend(analysis.left_out_hints(root));
            hints.extend(analysis.member_reach_hint());
            hints.extend(
                Supertypes::new(app.lsp.as_ref(), root)
                    .hints_of(&analysis, Given::References)
                    .await,
            );
            hints.extend(analysis.anchor().inbound_hints(root, "references"));
            ctx.print_success(RefsOutput {
                target,
                references: with_cap(
                    Section::with_total(items, total)
                        .with_hints(hints)
                        .with_next_commands(next_commands)
                        .with_indexing(indexing)
                        .with_incomplete(incomplete)
                        .with_coverage_gaps(member.iter().map(Qualifier::coverage_gap).collect()),
                    Cap::Option("--limit"),
                ),
            });
        }
        Err(e) => ctx.print_error(lsp_error_at(e, &ctx.relative_path(&loc.file))),
    }

    Ok(())
}

/// Gated follow-up commands for a reference list, in fixed priority order:
/// no usages at all of a declaration leaves what a text search for its name
/// can still find — a name registered by string, reached by reflection, or
/// serialized, none of which a reference names (a binding or a position that
/// resolved to nothing has no declared name); a truncated multi-file spread is summarized
/// whole by one `impact` call (cheaper than re-paying the reference query
/// with a raised limit); a multi-reference set concentrated in one file —
/// whether complete or truncated — reads best through `context --all`
/// there. The truncation gate requires the spread (`unique_files > 1`) so a
/// single-file truncation steers to `context`, never bouncing between
/// `refs` and `impact`.
fn refs_next_commands(
    items: &[LocationOutput],
    total: usize,
    limit: usize,
    anchor: &str,
    declared: Option<&str>,
) -> Vec<String> {
    let anchor = shell_arg(anchor);
    let unique_files = items
        .iter()
        .map(|item| item.file.as_str())
        .collect::<std::collections::HashSet<_>>()
        .len();

    let mut commands = Vec::new();
    if total == 0
        && let Some(name) = declared
    {
        commands.push(text_search(name));
    }
    if total > limit && unique_files > 1 {
        commands.push(format!("symora impact -- {anchor}"));
    }
    if is_single_file_concentration(unique_files, total) {
        commands.push(format!("symora context --all -- {anchor}"));
    }
    commands.truncate(2);
    commands
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(file: &str, line: u32) -> LocationOutput {
        LocationOutput {
            file: file.to_string(),
            line,
            column: 5,
            end_line: None,
            end_column: None,
            snippet: None,
            degraded_column: None,
        }
    }

    #[test]
    fn no_usages_steers_to_a_text_search_for_the_name() {
        assert_eq!(
            refs_next_commands(&[], 0, 20, "src/main.rs:10:5", Some("main")),
            vec!["rg -nwF --hidden --glob='!.git' -- 'main' ."]
        );
    }

    /// A zero from a position that resolved to no declaration has no name to
    /// search for.
    #[test]
    fn an_unanchored_zero_is_not_steered_to_a_text_search() {
        assert!(refs_next_commands(&[], 0, 20, "src/main.rs:10:900", None).is_empty());
    }

    /// One genuine usage is an answer, not a dead end — the list already
    /// holds what a broader search would find.
    #[test]
    fn a_single_usage_emits_nothing() {
        let items = vec![item("src/main.rs", 10)];
        assert!(refs_next_commands(&items, 1, 20, "src/main.rs:10:5", Some("main")).is_empty());
    }

    #[test]
    fn multi_file_truncation_steers_to_impact() {
        let items = vec![item("src/a.rs", 1), item("src/b.rs", 2)];
        assert_eq!(
            refs_next_commands(&items, 30, 20, "src/main.rs:10:5", Some("main")),
            vec!["symora impact -- 'src/main.rs:10:5'"]
        );
    }

    #[test]
    fn single_file_truncation_steers_to_context_not_impact() {
        let items = vec![item("src/a.rs", 1), item("src/a.rs", 2)];
        assert_eq!(
            refs_next_commands(&items, 30, 20, "src/main.rs:10:5", Some("main")),
            vec!["symora context --all -- 'src/main.rs:10:5'"]
        );
    }

    #[test]
    fn single_file_concentration_steers_to_context() {
        let items = vec![
            item("src/a.rs", 1),
            item("src/a.rs", 2),
            item("src/a.rs", 3),
        ];
        assert_eq!(
            refs_next_commands(&items, 3, 20, "src/main.rs:10:5", Some("main")),
            vec!["symora context --all -- 'src/main.rs:10:5'"]
        );
    }

    #[test]
    fn complete_multi_file_spread_emits_nothing() {
        let items = vec![
            item("src/a.rs", 1),
            item("src/b.rs", 2),
            item("src/a.rs", 3),
        ];
        assert!(refs_next_commands(&items, 3, 20, "src/main.rs:10:5", Some("main")).is_empty());
    }
}
