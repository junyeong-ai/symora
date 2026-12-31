//! Outputs for the analysis commands (`impact`, `context`, `usage`,
//! `diff_impact`). Pure fact data — no heuristic judgements live here.

use std::collections::BTreeMap;
use std::path::Path;

use serde::Serialize;

use super::disclosure::{CoverageReason, RowFailure};
use super::{LocationOutput, PositionOutput, Section};
use crate::cli::analysis::Anchor;
use crate::cli::{LocationAnalysis, OutputContext};
use crate::error::LspError;
use crate::models::symbol::{Location, Symbol};
use crate::services::test_scope::TestScope;

/// Target symbol info (unified across `impact`, `context`, etc.).
#[derive(Debug, Serialize)]
pub struct TargetOutput {
    pub name: String,
    pub kind: String,
    pub file: String,
    pub line: u32,
    pub column: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body_omitted: Option<super::BodyOmission>,
    /// The unresolved-anchor disclosure, omitted when the target resolved: a
    /// placeholder carries `"binding"` (a declaration the symbol tree does
    /// not list — the placeholder sits at it), `"not_a_symbol"` (the position
    /// was checked and denotes nothing), or `"unavailable"` (a read failed, or
    /// the server was still loading its workspace).
    /// One shared `*_status` vocabulary across every surface (see
    /// `AnchorResolution::as_status`), so a placeholder is never mistaken for
    /// a resolved symbol and a read failure is never reported as "not a
    /// symbol".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub anchor_status: Option<&'static str>,
}

impl TargetOutput {
    pub fn new(name: String, kind: String, file: String, line: u32, column: u32) -> Self {
        Self {
            name,
            kind,
            file,
            line,
            column,
            signature: None,
            body: None,
            body_omitted: None,
            anchor_status: None,
        }
    }

    pub fn from_symbol(symbol: &Symbol, root: &Path) -> Self {
        let file = symbol
            .location
            .file
            .strip_prefix(root)
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| symbol.location.file.display().to_string());

        Self {
            name: symbol.name.clone(),
            kind: symbol.kind.to_string(),
            file,
            line: symbol.location.line,
            column: symbol.location.column,
            signature: None,
            body: None,
            body_omitted: None,
            anchor_status: None,
        }
    }

    pub fn with_signature(mut self, signature: Option<String>) -> Self {
        self.signature = signature;
        self
    }

    pub fn with_body(mut self, body: Option<String>) -> Self {
        self.body = body;
        self
    }

    /// The symbol `analysis` answered for, or a placeholder at its anchor
    /// whose `anchor_status` says why none resolved. A binding is named as
    /// the reference at its declaration writes it, where there is one; any
    /// other placeholder by its position, `symbol@line:col`.
    pub fn from_analysis(analysis: &LocationAnalysis, root: &Path) -> Self {
        Self::from_anchor(analysis.anchor(), analysis.binding_name(), root)
    }

    /// The symbol `anchor` resolved to, or the placeholder at it, as
    /// [`Self::from_analysis`] gives one; `binding_name` is what a binding is
    /// written as at its declaration, where that is known.
    pub fn from_anchor(anchor: &Anchor, binding_name: Option<&str>, root: &Path) -> Self {
        if let Some(symbol) = &anchor.symbol {
            return Self::from_symbol(symbol, root);
        }
        let file = anchor
            .file
            .strip_prefix(root)
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| anchor.file.display().to_string());
        let name = binding_name
            .map(str::to_string)
            .unwrap_or_else(|| format!("symbol@{}:{}", anchor.line, anchor.column));
        Self {
            anchor_status: anchor.resolution.as_status(),
            ..Self::new(
                name,
                "unknown".to_string(),
                file,
                anchor.line,
                anchor.column,
            )
        }
    }
}

/// Response for the `refs` command: the resolved target symbol plus its
/// reference list. `target` discloses what the input position resolved to —
/// the same honesty `impact`/`context`/`usage` already provide — so a
/// line-only query is self-describing without a second lookup. The
/// reference `Section` is flattened in, keeping the one list contract.
#[derive(Debug, Serialize)]
pub struct RefsOutput {
    pub target: TargetOutput,
    /// Carries the reference list's own `incomplete` — set when the language
    /// server's reference set omits the very usage the query was made from,
    /// so the count is a lower bound. The same disclosure `RefOutput` carries
    /// for `impact`/`context`.
    #[serde(flatten)]
    pub references: Section<LocationOutput>,
}

/// The `*_status` of a count taken under degraded workspace indexing, which
/// makes it a lower bound.
const INDEXING_DEGRADED: &str = "indexing_degraded";

/// The `callers_status` of callers read off the references to a symbol
/// rather than asked of the server's call hierarchy: the callables whose
/// code holds one, which a call or a use as a value both make one.
pub const REFERENCES_DERIVED: &str = "references_derived";

/// The `callers_status` of a changed symbol that is no function, method or
/// constructor, whose references are uses rather than calls, so none names a
/// caller.
pub const NOT_CALLABLE: &str = "not_callable";

/// `part` as a share of `whole`, to the hundredth, or `None` for a share of
/// nothing, which is not zero. Every ratio an answer states is this one
/// figure: counts are exact, so digits past the second carry nothing of
/// them, and computed in `f32` the share would print that type's rounding
/// error once the output layer widens it to JSON's `f64`
/// (`0.18518517911434174` for 5 of 27).
pub fn share(part: usize, whole: usize) -> Option<f64> {
    (whole > 0).then(|| (part as f64 / whole as f64 * 100.0).round() / 100.0)
}

/// A listed declaration's reference counts, as a `symbols --refs` or
/// `diff-impact` row carries them, or why none was taken.
pub enum ReferenceCount {
    Measured {
        total: usize,
        test_refs: Vec<Location>,
        prod: usize,
        degraded: bool,
    },
    /// None was taken, for `reason`, which `failure` names where the answer
    /// must.
    Missing {
        reason: CoverageReason,
        failure: Option<RowFailure>,
    },
}

impl ReferenceCount {
    /// What [`FileSymbols::references_of`](crate::cli::FileSymbols::references_of)
    /// came to: a declaration the server reads at no position was not asked
    /// about, which leaves its count `unavailable` as a failed query does.
    pub fn of(
        outcome: &Result<Option<LocationAnalysis>, LspError>,
        test_scope: &TestScope,
    ) -> Self {
        match outcome {
            Ok(Some(analysis)) => {
                let classified = analysis.classify(test_scope);
                Self::Measured {
                    total: classified.total,
                    test_refs: classified.test_refs.into_iter().cloned().collect(),
                    prod: classified.prod,
                    degraded: analysis.indexing().is_some(),
                }
            }
            Ok(None) => Self::Missing {
                reason: CoverageReason::Unavailable,
                failure: Some(RowFailure::Unplaced),
            },
            Err(error) => Self::Missing {
                reason: CoverageReason::of(error),
                failure: RowFailure::of(error),
            },
        }
    }

    /// The row's `refs_status`, absent from an authoritative count.
    pub fn status(&self) -> Option<&'static str> {
        match self {
            Self::Measured { degraded, .. } => degraded.then_some(INDEXING_DEGRADED),
            Self::Missing { reason, .. } => Some(reason.as_str()),
        }
    }

    /// The row's `refs_status` where the declaration's workspace member is
    /// one the Python server resolves elsewhere or is not known to resolve
    /// here (`member`, see [`crate::cli::python_members`]): a count taken is
    /// then a lower bound for that reason, which outranks degraded indexing,
    /// since retrying clears neither and only the member's names a remedy;
    /// a count not taken keeps why it was not.
    pub fn status_within(&self, member: Option<CoverageReason>) -> Option<&'static str> {
        match (self, member) {
            (Self::Measured { .. }, Some(member)) => Some(member.as_str()),
            _ => self.status(),
        }
    }
}

/// Reference statistics (counts, no judgements).
#[derive(Debug, Serialize)]
pub struct RefOutput {
    pub count: usize,
    pub test: usize,
    pub prod: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub files: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub modules: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_exported: Option<bool>,
    /// Present only when the reference query ran under degraded workspace
    /// indexing — the counts above are then a lower bound, not authoritative.
    /// The same disclosure the `refs` command carries on its references
    /// `Section`, kept here because `impact`/`context` summarize that query.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub indexing: Option<crate::models::lsp::IndexingDegradation>,
    /// Present (true) only when the language server's reference set omits
    /// the very usage the query was made from — the counts above are then a
    /// lower bound. Some servers leave out the usages of certain bindings
    /// (rust-analyzer does for the parameters of async functions); this is
    /// how the omission is disclosed on every surface that publishes the set.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub incomplete: bool,
}

/// A test that exercises a target, as a caller is given: at the test's own
/// declaration, with the reference it makes there as its `call_site`.
#[derive(Debug, Serialize)]
pub struct TestOutput {
    pub name: String,
    #[serde(flatten)]
    pub location: LocationOutput,
    pub call_site: PositionOutput,
}

/// The files whose test code holds `test_refs`, the most referring first. A
/// file of production code is among them where a test region of it holds one.
/// A test that reaches the declaration through another function holds no
/// reference to it, so its file is not among them.
pub fn test_files<'a>(
    test_refs: impl IntoIterator<Item = &'a Location>,
    root: &Path,
) -> Section<String> {
    let mut refs: BTreeMap<&Path, usize> = BTreeMap::new();
    for reference in test_refs {
        *refs.entry(&reference.file).or_insert(0) += 1;
    }
    let mut files: Vec<(&Path, usize)> = refs.into_iter().collect();
    files.sort_by_key(|(_, refs)| std::cmp::Reverse(*refs));
    Section::new(
        files
            .into_iter()
            .map(|(file, _)| OutputContext::format_path(file, root))
            .collect(),
    )
}

#[derive(Debug, Serialize)]
pub struct AffectedFileOutput {
    pub file: String,
    pub is_test: bool,
    pub refs: usize,
}

/// Response for the `impact` command.
#[derive(Debug, Serialize)]
pub struct ImpactOutput {
    pub target: TargetOutput,
    /// The target's workspace member, where the Python server resolves it
    /// elsewhere (`member_shadowed`) or is not known to resolve it here
    /// (`member_unresolved`): the counts below are then lower bounds that
    /// retrying does not raise, and `hints` names the remedy.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub coverage_gaps: Vec<super::CoverageGap>,
    pub refs: RefOutput,
    /// Direct and transitive caller counts by depth. Absent only when the
    /// LSP failed to start a call hierarchy at all.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blast_radius: Option<crate::cli::blast_radius::BlastRadius>,
    /// What the counts above do not settle. Omitted when they settle it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub hints: Vec<String>,
    /// Ready-to-run follow-ups, emitted only when a disclosure above says
    /// the analysis is incomplete (depth cap, unfolded dynamic dispatch,
    /// truncated file list) or concentrated in one file — never boilerplate.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub next_commands: Vec<String>,
    /// The files whose test code references the target ([`test_files`]).
    pub test_files: Section<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<AffectedFileOutput>,
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::cli::ParsedLocation;
    use crate::cli::analysis::Anchor;
    use crate::cli::utils::AnchorResolution;
    use crate::models::symbol::{Language, Location, SymbolKind};

    /// A ratio reaches the reader as the output layer emits it: through
    /// `serde_json::Value`, whose numbers are `f64`.
    #[test]
    fn a_share_is_emitted_to_the_hundredth() {
        let emitted = |part, whole| {
            serde_json::to_value(share(part, whole))
                .unwrap()
                .to_string()
        };
        assert_eq!(emitted(5, 27), "0.19");
        assert_eq!(emitted(1, 3), "0.33");
        assert_eq!(emitted(2, 3), "0.67");
        assert_eq!(emitted(3, 3), "1.0");
        assert_eq!(emitted(0, 4), "0.0");
        assert_eq!(share(0, 0), None, "a share of nothing is not zero");
    }

    #[test]
    fn a_test_file_is_listed_once_with_the_most_referring_first() {
        let at = |file: &str, line| Location::point(PathBuf::from(file), line, 1);
        let references = [
            at("/repo/tests/b.rs", 3),
            at("/repo/tests/a.rs", 3),
            at("/repo/tests/c.rs", 3),
            at("/repo/tests/c.rs", 9),
        ];

        let files = test_files(&references, Path::new("/repo"));

        assert_eq!(files.count, 3);
        assert_eq!(files.items, ["tests/c.rs", "tests/a.rs", "tests/b.rs"]);
    }

    fn analysis(
        symbol: Option<Symbol>,
        binding_name: Option<&str>,
        resolution: AnchorResolution,
    ) -> LocationAnalysis {
        let input = ParsedLocation {
            file: PathBuf::from("/proj/src/lib.rs"),
            line: 42,
            column: 7,
            column_explicit: true,
        };
        LocationAnalysis {
            anchor: Anchor {
                file: input.file.clone(),
                line: 42,
                column: 7,
                input,
                symbol,
                via_definition: false,
                hint: None,
                resolution,
            },
            binding_name: binding_name.map(str::to_string),
            language: Language::Rust,
            references: Vec::new(),
            indexing: None,
            left_out: Vec::new(),
            declaring_type: None,
            constructions: None,
        }
    }

    /// A count taken in a member the server resolves elsewhere carries the
    /// member's reason over degraded indexing; a count not taken keeps why.
    #[test]
    fn a_member_reason_qualifies_a_taken_count_only() {
        let measured = |degraded| ReferenceCount::Measured {
            total: 1,
            test_refs: Vec::new(),
            prod: 1,
            degraded,
        };
        let shadowed = Some(CoverageReason::MemberShadowed);
        assert_eq!(
            measured(true).status_within(shadowed),
            Some("member_shadowed")
        );
        assert_eq!(
            measured(false).status_within(Some(CoverageReason::MemberUnresolved)),
            Some("member_unresolved")
        );
        assert_eq!(measured(true).status_within(None), Some(INDEXING_DEGRADED));
        assert_eq!(measured(false).status_within(None), None);
        assert_eq!(
            ReferenceCount::Missing {
                reason: CoverageReason::TimedOut,
                failure: None,
            }
            .status_within(shadowed),
            Some("timed_out")
        );
    }

    #[test]
    fn anchor_status_is_omitted_for_a_real_symbol() {
        let symbol = Symbol::new(
            "process".to_string(),
            SymbolKind::Function,
            Location::point(PathBuf::from("/proj/src/lib.rs"), 42, 7),
        );
        let target = TargetOutput::from_analysis(
            &analysis(Some(symbol), None, AnchorResolution::Resolved),
            Path::new("/proj"),
        );
        let value = serde_json::to_value(&target).unwrap();

        assert_eq!(value["name"], "process");
        // A resolved symbol omits the anchor_status disclosure entirely.
        assert!(value.get("anchor_status").is_none());
    }

    /// A binding is named as its declaration is written, and by its position
    /// where that is not known; either way it stays a binding of no kind.
    #[test]
    fn a_binding_target_is_named_as_written() {
        for (written, name) in [(Some("carried"), "carried"), (None, "symbol@42:7")] {
            let target = TargetOutput::from_analysis(
                &analysis(None, written, AnchorResolution::Binding),
                Path::new("/proj"),
            );
            let value = serde_json::to_value(&target).unwrap();

            assert_eq!(value["name"], name);
            assert_eq!(value["kind"], "unknown");
            assert_eq!(value["anchor_status"], "binding");
        }
    }

    /// A position checked and found NOT to be a symbol: `anchor_status` is
    /// "not_a_symbol" on the placeholder — the empty answer is authoritative.
    #[test]
    fn fallback_target_discloses_not_a_symbol() {
        let target = TargetOutput::from_analysis(
            &analysis(None, None, AnchorResolution::NotASymbol),
            Path::new("/proj"),
        );
        let value = serde_json::to_value(&target).unwrap();

        assert_eq!(value["name"], "symbol@42:7");
        assert_eq!(value["kind"], "unknown");
        assert_eq!(value["anchor_status"], "not_a_symbol");
    }

    /// A symbol read that was unavailable: `anchor_status:"unavailable"`,
    /// distinct from "not_a_symbol" — the empty answer is "unknown", not an
    /// authoritative "not a symbol".
    #[test]
    fn fallback_target_discloses_unavailable_distinctly() {
        let target = TargetOutput::from_analysis(
            &analysis(
                None,
                None,
                AnchorResolution::Unavailable(crate::cli::utils::Unresolved::ReadFailed),
            ),
            Path::new("/proj"),
        );
        let value = serde_json::to_value(&target).unwrap();

        assert_eq!(value["anchor_status"], "unavailable");
    }

    #[test]
    fn refs_output_nests_target_and_flattens_the_section() {
        let symbol = Symbol::new(
            "process".to_string(),
            SymbolKind::Function,
            Location::point(PathBuf::from("/proj/src/lib.rs"), 42, 7),
        );
        let target = TargetOutput::from_symbol(&symbol, Path::new("/proj"))
            .with_signature(Some("fn process()".to_string()));
        let out = RefsOutput {
            target,
            references: crate::cli::response::Section::with_total(
                vec![crate::cli::response::LocationOutput::from_path(
                    Path::new("/proj/src/a.rs"),
                    1,
                    2,
                    Path::new("/proj"),
                )],
                1,
            ),
        };
        let value = serde_json::to_value(&out).unwrap();

        // `target` is nested and self-describing.
        assert_eq!(value["target"]["name"], "process");
        assert_eq!(value["target"]["signature"], "fn process()");
        // The reference Section is flattened to the top level (the one list
        // contract), not nested under a `references` key.
        assert_eq!(value["count"], 1);
        assert_eq!(value["showing"], 1);
        assert!(value["items"].is_array());
        assert!(
            value.get("references").is_none(),
            "section must be flattened, not nested under `references`"
        );
    }
}
