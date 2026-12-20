//! What a response says about its own shortfalls.
//!
//! A list answer is rarely the whole truth: an index built over paths nobody
//! could read, a walk turned away partway, a page that filled, a language
//! whose server never answered. Every one of those is a fact about the answer
//! plus a remedy that has to work against the tree as it is now, and the two
//! halves are one decision — which is why they are produced together here
//! rather than assembled per command.
//!
//! The vocabulary divides along two axes that must not be folded together:
//! [`LowerBound`] says the answer does not hold everything ITS SOURCES held,
//! and [`Uncovered`] says a LANGUAGE is missing from its domain. Currency —
//! whether a source is itself up to date — is neither, and is carried by
//! `stale`, `backend`, and `search index status`.

use std::collections::HashSet;
use std::io::Read;
use std::path::{Path, PathBuf};

use super::{CoverageGap, Section, SymbolSource};
use crate::cli::OutputContext;
use crate::cli::utils::shell_arg;
use crate::error::{LspError, StoreError};
use crate::models::symbol::{Language, PathPattern, SymbolKind};
use crate::services::store::{TreeCurrency, UnreadPath};

/// Why a language is missing from an answer, as a stable marker an agent
/// branches on — install a server, retry a timeout, narrow with `--lang`,
/// or build the index. The wire spelling is the published contract; the
/// enum keeps the set closed so every surface of a disclosure dispatches on
/// the same values instead of comparing strings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CoverageReason {
    /// Outside the search index's scope, on a route that answers from the
    /// index alone and so cannot ask anything else.
    NotIndexed,
    ServerNotInstalled,
    /// The run confined itself to sources that need no language server, so
    /// none was asked for the languages they do not reach. The remedy is
    /// the caller's own constraint, not the environment.
    NotConsulted,
    TimedOut,
    /// A capability gap — `is_unsupported` covers both the static table and
    /// a runtime JSON-RPC method-not-found — matching the central error
    /// classifier.
    Unsupported,
    Unavailable,
    /// Enough candidates came from other languages, so this one was never
    /// queried. Narrowing the query to it is the remedy.
    NotSearched,
    /// The Python server's interpreter installs the workspace member holding
    /// the declaration from outside the project, or as a copy in its
    /// site-packages, so every import of it resolves to that copy and the answer's cross-file part is a lower
    /// bound ([`crate::cli::python_members`]). No retry clears it; building
    /// the tree's own environment does.
    MemberShadowed,
    /// The Python server was handed no interpreter and picked its own, and
    /// nothing symora can read shows it resolving the workspace member
    /// holding the declaration to this tree, so the answer's cross-file part
    /// is not established. The same remedy as [`Self::MemberShadowed`].
    MemberUnresolved,
}

impl CoverageReason {
    pub fn of(err: &LspError) -> Self {
        match err {
            LspError::ServerNotInstalled { .. } => Self::ServerNotInstalled,
            LspError::ServerNotConsulted => Self::NotConsulted,
            LspError::Timeout(_) => Self::TimedOut,
            LspError::UnsupportedLanguage(_) => Self::Unsupported,
            e if e.is_unsupported() => Self::Unsupported,
            _ => Self::Unavailable,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotIndexed => "not_indexed",
            Self::ServerNotInstalled => "server_not_installed",
            Self::NotConsulted => "not_consulted",
            Self::TimedOut => "timed_out",
            Self::Unsupported => "unsupported",
            Self::Unavailable => "unavailable",
            Self::NotSearched => "not_searched",
            Self::MemberShadowed => "member_shadowed",
            Self::MemberUnresolved => "member_unresolved",
        }
    }
}

/// A language an answer could not cover, paired with why. Typed so every
/// surface of the disclosure — the structured gap an agent branches on, the
/// prose hint, the follow-up command — is derived from this one value, and
/// none of them can name a language or a cause the others do not.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Uncovered {
    pub language: Language,
    pub reason: CoverageReason,
    /// The failure in its own words, kept for `unavailable` — the one reason
    /// that does not say what went wrong.
    pub message: Option<String>,
    /// Why a `not_consulted` language's server was not asked: the search's
    /// budget went on an index build that did not complete within it, rather
    /// than `--deterministic` confining the run. Nothing failed, so the
    /// build is the remedy, not the server.
    pub budget_spent: bool,
}

impl Uncovered {
    fn failed(language: Language, err: &LspError) -> Self {
        let reason = CoverageReason::of(err);
        Self {
            language,
            reason,
            message: (reason == CoverageReason::Unavailable).then(|| {
                err.to_string()
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .to_string()
            }),
            budget_spent: false,
        }
    }

    fn not_reached(language: Language, reason: CoverageReason) -> Self {
        Self {
            language,
            reason,
            message: None,
            budget_spent: false,
        }
    }

    /// A server was there and its lookup did not come back.
    fn lookup_failed(&self) -> bool {
        matches!(
            self.reason,
            CoverageReason::Unavailable | CoverageReason::TimedOut
        )
    }
}

impl From<&Uncovered> for CoverageGap {
    fn from(uncovered: &Uncovered) -> Self {
        Self {
            language: uncovered.language.lsp_id().to_string(),
            reason: uncovered.reason.as_str().to_string(),
            message: uncovered.message.clone(),
        }
    }
}

/// The gaps in the order they are worth reading: a server whose lookup
/// failed is a problem to fix, and a language the index could hold but was
/// not asked about is one a build cures, while a language no server is
/// installed for is usually just one the project does not work in.
fn by_consequence(shortfall: &[Uncovered]) -> Vec<&Uncovered> {
    let mut ordered: Vec<&Uncovered> = shortfall.iter().collect();
    ordered.sort_by_key(|gap| {
        let index_cures = gap.reason == CoverageReason::NotConsulted
            && crate::services::symbols::SymbolExtractor::is_supported(gap.language);
        (!gap.lookup_failed(), !index_cures)
    });
    ordered
}

/// Whether the route asked language servers for what the index could not
/// answer, and with what outcome.
pub enum LiveLookup<'a> {
    Ran {
        failures: &'a [(Language, LspError)],
        /// Languages the fan-out never reached — neither a failure nor an
        /// answer, and silent unless recorded here.
        skipped: &'a [Language],
    },
    /// The route answers from the index alone — a wildcard is matched
    /// against the index's own rows — so a language the index holds was
    /// searched, and one it does not hold is beyond this answer entirely.
    /// It carries the requested set because it is the only variant that reads
    /// one: a route that ran a fan-out names what it could not cover, while
    /// this one has to subtract from what was asked for.
    NotRun { requested: &'a [Language] },
    /// The search's budget went on an index build that did not complete
    /// within it, so nothing was left to ask a server with, and none was
    /// asked: a language the index would answer for and one it would not
    /// are alike unasked, and neither failed.
    BudgetSpent { requested: &'a [Language] },
}

/// The languages an answer cannot vouch for: requested, outside what the
/// answer speaks for, and not answered live either — because their lookup
/// failed, because the fan-out never reached them, or because the route
/// makes no live lookup at all. What an answer speaks for is the caller's
/// to state: a route that consults a language server is vouched only where
/// the index actually answered, while one that reads the index alone speaks
/// for everything the index holds. Sorted by language id for deterministic
/// output.
pub fn coverage_shortfall(answered_for: &[Language], live: LiveLookup<'_>) -> Vec<Uncovered> {
    let mut gaps: Vec<Uncovered> = match live {
        LiveLookup::Ran { failures, skipped } => failures
            .iter()
            .filter(|(language, _)| !answered_for.contains(language))
            .map(|(language, err)| Uncovered::failed(*language, err))
            .chain(
                skipped
                    .iter()
                    .filter(|language| !answered_for.contains(language))
                    .map(|language| Uncovered::not_reached(*language, CoverageReason::NotSearched)),
            )
            .collect(),
        LiveLookup::NotRun { requested } => requested
            .iter()
            .filter(|language| !answered_for.contains(language))
            .map(|language| Uncovered::not_reached(*language, CoverageReason::NotIndexed))
            .collect(),
        LiveLookup::BudgetSpent { requested } => requested
            .iter()
            .filter(|language| !answered_for.contains(language))
            .map(|language| Uncovered {
                budget_spent: true,
                ..Uncovered::not_reached(*language, CoverageReason::NotConsulted)
            })
            .collect(),
    };
    gaps.sort_by_key(|gap| gap.language.lsp_id());
    gaps.dedup_by_key(|gap| gap.language);
    gaps
}

/// Why a search's `count` is a lower bound rather than the whole match set.
///
/// Each variant is something the command could not see all of, and each has a
/// different remedy, so the flag an agent branches on
/// ([`Section::incomplete`](crate::cli::response::Section)) always travels
/// with a sentence naming which one it was.
///
/// The set is closed over one axis only: whether the answer holds everything
/// ITS SOURCES held. Whether a source is itself current is the other axis and
/// does not belong here — an index-backed count is exact for the build behind
/// it, and a build older than the working tree is what `stale`, `backend:
/// "index"`, and `search index build` are for. Folding the two together would
/// mark every index hit, which is most of them, and a marker that is almost
/// always set is one an agent learns to skip.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LowerBound {
    /// The index that answered was built while these paths could not be read,
    /// so its rows are a subset of what its scope claims. They are named
    /// rather than counted because a count leaves the reader nowhere to look
    /// and no way to tell which languages it kept out.
    IndexBuiltOverUnreadPaths {
        paths: Vec<String>,
        /// Whether another build can reach them — asked of the tree when the
        /// bound was made (see [`index_holes_bound`]), because that is the
        /// only thing that settles it. A rebuild reaches a path only if
        /// something can read it now, and prescribing one over a hole that is
        /// still blocked sends a reader around a loop that cannot change the
        /// fact printed beside it.
        repairable: bool,
    },
    /// The scan itself could not read these paths — a file it could not open,
    /// a directory it could not enter, or one whose read failed partway. Named
    /// for the same reason a build's are: a count tells a reader the answer is
    /// short and gives them nowhere to look, and no command can fix a
    /// permission it cannot point at.
    ScanCouldNotReadPaths(Vec<String>),
    /// Live and indexed results overlap while at least one source was not
    /// materialised whole, so their union can be bounded from below but not
    /// counted: deduplication settles the overlap only while both sets are in
    /// hand.
    UnmergedOverlap,
    /// Widening a path query into document symbols stopped at its own cap, so
    /// files it had already reached were never opened.
    LiveWideningCapped,
    /// The index page filled before the index ran out of rows, so what lay
    /// beyond it never reached the answer. Kept apart from the live cap
    /// because the same flag raises both but by different routes.
    IndexPageCapped,
    /// A file the widening reached could not be described by a language
    /// server, so whatever it holds is missing from the answer. Kept apart
    /// from the cap because raising a limit does not make a server answer.
    LiveFileNotDescribed,
    /// Analysis stopped at this many symbols whose references are counted,
    /// or as many deletions, before running out of candidates, so the ones
    /// past the cap are absent from every count. Kept apart from a failed
    /// analysis because raising the cap reaches them, where a failure is what
    /// retrying is for.
    AnalysisCapped {
        symbols: usize,
        /// The files it left unmeasured in full: those it refused a row of
        /// and those it stopped before.
        files: Vec<String>,
    },
    /// The command's language-server budget (`lsp.timeout_secs`, in seconds)
    /// ran out before every count was taken, so the rows marked `timed_out`
    /// carry none. Kept apart from the cap because a larger budget, not a
    /// larger cap, reaches them.
    AnalysisTimedOut {
        secs: u64,
        /// How the command asks for less at a time, where it can, as
        /// [`DIFF_IN_PARTS`] does for a `diff-impact`: a smaller ask spends
        /// the same budget on fewer rows.
        narrowing: Option<&'static str>,
    },
    /// The command's language-server budget (`lsp.timeout_secs`, in seconds)
    /// ran out on a hop of a call-graph walk, so `failed_hops` marks hops
    /// that hold nothing because no answer came, not because there is none.
    WalkTimedOut {
        secs: u64,
    },
    SourceSearchTimedOut {
        secs: u64,
    },
    /// A language server answered these languages for the whole workspace and
    /// the answer was confined to the requested paths afterwards, so matches
    /// inside them that a capped answer held back are not counted.
    LiveAnswerNarrowed {
        languages: Vec<Language>,
        /// Whether a build can take the server's place: every language has a
        /// symbol extractor and nothing stands in the way of building, so the
        /// index answers the confined search exactly.
        indexable: bool,
    },
    /// The query names a computed member (`[key]`) and nothing that encloses
    /// it. No language server search lists one, so these languages were never
    /// asked.
    LiveNameUnasked {
        languages: Vec<Language>,
        /// Whether a build can answer for them, as for a narrowed answer.
        indexable: bool,
    },
}

/// How a `diff-impact` that a cap or budget cut short asks for less at a
/// time: the same analysis, over fewer of the files the diff changes.
pub const DIFF_IN_PARTS: &str = "measure the diff a part at a time with --path";

impl LowerBound {
    pub fn hint(&self) -> String {
        match self {
            Self::IndexBuiltOverUnreadPaths { paths, .. } => format!(
                "The index was built while {} path(s) could not be read ({}), so anything they \
                 hold is absent from it and the count is a lower bound",
                paths.len(),
                name_some(paths)
            ),
            Self::ScanCouldNotReadPaths(paths) => format!(
                "{} path(s) could not be read while scanning the tree ({}), so anything they hold \
                 is absent from the answer and the count is a lower bound",
                paths.len(),
                name_some(paths)
            ),
            Self::UnmergedOverlap => "Live and indexed results overlap and one of them was not \
                 read whole, so the count is a lower bound on their union"
                .to_string(),
            Self::LiveFileNotDescribed => "A file the search widened into could not be described \
                 by its language server, so what it holds is missing from the count"
                .to_string(),
            Self::LiveWideningCapped => "The search stopped widening into more files before it \
                 ran out of them, so the count is a lower bound; raise --limit to widen further"
                .to_string(),
            Self::IndexPageCapped => "The index held more rows than this page asked for, so the \
                 count is a lower bound; raise --limit to reach them"
                .to_string(),
            Self::AnalysisCapped { symbols, files } => format!(
                "Analysis stopped at {symbols} symbol(s) whose references are counted, or \
                 as many deletions, before running out of candidates, so those past the cap \
                 are missing from the counts and {} are not measured in full; raise \
                 --max-symbols, or {DIFF_IN_PARTS}, to reach them",
                name_some(files)
            ),
            Self::AnalysisTimedOut { secs, narrowing } => format!(
                "The language-server budget (lsp.timeout_secs = {secs}) ran out before every \
                 count was taken, so rows marked timed_out carry none; raise timeout_secs under \
                 [lsp] in .symora/config.toml{} to take them",
                narrowing.map_or(String::new(), |narrowing| format!(", or {narrowing},"))
            ),
            Self::SourceSearchTimedOut { secs } => format!(
                "The search budget (lsp.timeout_secs = {secs}) ran out before every file was read, so the count is a lower bound; narrow the search with --path or --lang"
            ),
            Self::WalkTimedOut { secs } => format!(
                "The language-server budget (lsp.timeout_secs = {secs}) ran out before every \
                 hop of the call graph was answered, so the hops failed_hops marks hold none and \
                 the counts are a lower bound; raise timeout_secs under [lsp] in \
                 .symora/config.toml to walk them"
            ),
            Self::LiveAnswerNarrowed {
                languages,
                indexable,
            } => format!(
                "The language server answered {} for the whole workspace and the answer was \
                 confined to --path afterwards, so matches a capped answer held back are not \
                 counted{}",
                languages
                    .iter()
                    .map(|language| language.lsp_id())
                    .collect::<Vec<_>>()
                    .join(", "),
                if *indexable {
                    "; a built index answers a confined search exactly"
                } else {
                    ""
                }
            ),
            Self::LiveNameUnasked {
                languages,
                indexable,
            } => format!(
                "No language server search lists a computed member, and nothing in the query \
                 encloses this one, so {} went unasked; name what encloses it, as in \
                 `Class/[key]`, to search live{}",
                languages
                    .iter()
                    .map(|language| language.lsp_id())
                    .collect::<Vec<_>>()
                    .join(", "),
                if *indexable {
                    ", or build the index, which holds it by name"
                } else {
                    ""
                }
            ),
        }
    }

    pub fn next_command(&self) -> Option<String> {
        match self {
            Self::IndexBuiltOverUnreadPaths { repairable, .. } => {
                repairable.then(|| "symora search index build --force".to_string())
            }
            Self::LiveAnswerNarrowed { indexable, .. }
            | Self::LiveNameUnasked { indexable, .. } => {
                indexable.then(|| "symora search index build".to_string())
            }
            Self::ScanCouldNotReadPaths(_)
            | Self::UnmergedOverlap
            | Self::LiveWideningCapped
            | Self::IndexPageCapped
            | Self::LiveFileNotDescribed
            | Self::AnalysisCapped { .. }
            | Self::AnalysisTimedOut { .. }
            | Self::WalkTimedOut { .. }
            | Self::SourceSearchTimedOut { .. } => None,
        }
    }
}

/// The stale backing files a page reported, said the way a response says paths.
///
/// A page is a superset of the items an answer emits — ranking, filters, and
/// the limit all cut into it — so a page holding one stale row and one fresh
/// one says nothing about an answer that kept only the fresh one. Comparing
/// against the emitted rows is what narrows the claim to them, and that needs
/// the paths in the form those rows carry.
pub fn relative_stale_files(ctx: &OutputContext, files: &[String]) -> HashSet<String> {
    relative_paths(ctx, files).into_iter().collect()
}

/// Which entry point routed the call to live workspace symbols. An empty
/// result's failure disclosure keys its remedy off this — the honest next
/// command depends on why the index was skipped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkspaceSearchRoute {
    /// `--workspace-symbols` explicitly skipped the index.
    Forced,
    /// No build has completed, and the search started none: it builds one
    /// only for a repository's work tree, and never on a read-only MCP
    /// server. The live lookup is the fallback, the zero is workspace-only,
    /// and building the index is the remedy.
    IndexNotBuilt,
    /// No build completed within the search's budget, so the index had no
    /// completed state to answer from. The live lookup is the fallback, and
    /// the remedy is the build's own, stated by [`IndexAbsence::disclosure`]
    /// rather than prescribed again for each language.
    IndexRebuilding,
    /// The store could not be read, or no build had completed and the one
    /// the search ran failed. The live lookup is the whole answer, and the
    /// state is not one the index leaves on its own, so what it costs is
    /// disclosed separately by [`IndexAbsence::disclosure`].
    IndexUnreadable,
    /// A path-like query routed here; a built index still supplements
    /// the live results in the same call.
    PathQuery,
}

impl WorkspaceSearchRoute {
    /// Whether a built index may supplement the live answer. Only the
    /// path-query route: `--workspace-symbols` is a request to skip the index
    /// — honoring it is what makes the flag a way to get past a stale row —
    /// and the two index-less routes are here precisely because the index has
    /// no completed state to answer from.
    pub fn supplements_from_index(self) -> bool {
        matches!(self, Self::PathQuery)
    }
}

/// How the answer was built, which decides how a gap is worded and what
/// remedy follows it. A route that read the index steers to the surfaces
/// around it; one that could not steers to the reason it could not.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisclosureRoute {
    IndexConsulted,
    SourceScan,
    WorkspaceOnly(WorkspaceSearchRoute),
}

/// Put the shortfall into words and into a remedy. The set is decided in
/// one place and every surface reads it: the structured gaps an agent
/// branches on, the prose, and the follow-up commands cannot name a
/// language or a cause the others do not. What differs is the wording,
/// which turns on how the answer was built.
pub fn symbol_coverage_hints(shortfall: &[Uncovered], route: DisclosureRoute) -> Vec<String> {
    let mut hints: Vec<String> = by_consequence(shortfall)
        .into_iter()
        .map(|gap| {
            let lang = gap.language.lsp_id();
            match gap.reason {
                CoverageReason::NotIndexed => format!(
                    "This result is not authoritative for {lang}: the index does not hold it, and a wildcard query is answered from the index alone"
                ),
                CoverageReason::NotSearched => format!(
                    "This result is not authoritative for {lang}: enough matches came from other languages, so it was never searched — narrow the query with --lang {lang}"
                ),
                CoverageReason::NotConsulted if gap.budget_spent => format!(
                    "This result is not authoritative for {lang}: no language server was asked, since this search's budget went on an index build that did not complete within it"
                ),
                CoverageReason::NotConsulted => {
                    let index = match UnconsultedIndex::of(gap.language, route) {
                        UnconsultedIndex::NoExtractor => "the index does not extract it",
                        UnconsultedIndex::Skipped => "--workspace-symbols skipped the index",
                        UnconsultedIndex::NotHeld => "the index does not hold it",
                    };
                    format!(
                        "This result is not authoritative for {lang}: {index}, and --deterministic asked no language server"
                    )
                }
                reason => {
                    let why = match &gap.message {
                        Some(message) => format!(": {message}"),
                        None => format!(" ({})", reason.as_str()),
                    };
                    match route {
                        DisclosureRoute::IndexConsulted => format!(
                            "This result is not authoritative for {lang}: the index did not answer for it and its language server is unavailable{why}"
                        ),
                        DisclosureRoute::SourceScan => format!(
                            "This result is not authoritative for {lang}: file declarations could not be read{why}"
                        ),
                        DisclosureRoute::WorkspaceOnly(_) => format!(
                            "This result is not authoritative for {lang}: its workspace symbol lookup failed{why}"
                        ),
                    }
                }
            }
        })
        .collect();
    hints.truncate(2);
    hints
}

/// Why the index did not answer for a language `--deterministic` asked no
/// server about — which decides whether the index is the cure. A language
/// without an extractor never enters the index, a skipped index was the
/// caller's choice, and otherwise a build can put it there.
enum UnconsultedIndex {
    NoExtractor,
    Skipped,
    NotHeld,
}

impl UnconsultedIndex {
    fn of(language: Language, route: DisclosureRoute) -> Self {
        if !crate::services::symbols::SymbolExtractor::is_supported(language) {
            Self::NoExtractor
        } else if matches!(
            route,
            DisclosureRoute::WorkspaceOnly(WorkspaceSearchRoute::Forced)
        ) {
            Self::Skipped
        } else {
            Self::NotHeld
        }
    }
}

/// The part of a symbol query a literal text search can look for: the name
/// its path ends in as source spells it, without type parameters or
/// wildcards. A computed member (`[key]`) is spelled with its brackets.
///
/// A path-like query carries structure a symbol lookup understands and a
/// content search does not: `*` and `[` are matched literally there, and `/`
/// separates a container from what it holds. Handing the raw query to
/// `search content` offers a remedy that finds nothing. A pattern read two
/// ways ends in no one name, so it offers none.
pub fn literal_query(query: &str) -> Option<String> {
    let pattern = PathPattern::parse(query.trim());
    if pattern.literal.is_some() {
        return None;
    }
    let (_, name) = PathPattern::split_name(pattern.path);
    let name = match PathPattern::is_computed(name) {
        true => name,
        false => PathPattern::bare_name(name),
    };
    let candidate = name.trim_matches('*').trim();
    (!candidate.is_empty()).then(|| candidate.to_string())
}

/// The symbol search a disclosure's follow-ups re-run: the same query, in the
/// same language and kind, over the same paths, reading the same source. A
/// remedy changes only what it is about.
#[derive(Clone, Copy)]
pub struct SymbolRerun<'a> {
    pub query: &'a str,
    pub language: Option<&'a str>,
    pub kind: Option<SymbolKind>,
    pub within: &'a [PathBuf],
    pub source: SymbolSource,
}

/// The remedy for the first gap. A language that was never searched is
/// cured by asking for it, whatever the route; a language that could not
/// answer is cured by the route's own escape — a forced live lookup by
/// dropping the flag, an index the search did not build by building it, but
/// only where the extractor covers the language, since `search index build` can never
/// help one it does not.
pub fn symbol_coverage_next_commands(
    rerun: SymbolRerun<'_>,
    shortfall: &[Uncovered],
    route: DisclosureRoute,
) -> Vec<String> {
    let Some(gap) = by_consequence(shortfall).first().copied() else {
        return Vec::new();
    };
    let SymbolRerun {
        query,
        language,
        kind,
        within,
        source,
    } = rerun;
    let lang = gap.language.lsp_id();
    let asked_lang = language
        .map(|language| format!(" --lang={}", shell_arg(language)))
        .unwrap_or_default();
    let kind = kind
        .map(|kind| format!(" --kind={}", shell_arg(kind.as_str())))
        .unwrap_or_default();
    let paths = path_flags(within);
    let source = source.flag();
    if gap.reason == CoverageReason::NotSearched {
        return vec![format!(
            "symora search symbols --lang {lang}{kind}{paths}{source} -- {}",
            shell_arg(query)
        )];
    }
    // Nothing failed: the build that finishes the index is the remedy, and
    // the route's own fact names it.
    if gap.budget_spent {
        return Vec::new();
    }
    if gap.reason == CoverageReason::NotConsulted {
        return match UnconsultedIndex::of(gap.language, route) {
            UnconsultedIndex::NoExtractor => literal_query(query)
                .map(|literal| {
                    format!(
                        "symora search content --lang {lang}{paths} -- {}",
                        shell_arg(&literal)
                    )
                })
                .into_iter()
                .collect(),
            UnconsultedIndex::Skipped => {
                vec![format!(
                    "symora search symbols{asked_lang}{kind}{paths}{source} -- {}",
                    shell_arg(query)
                )]
            }
            UnconsultedIndex::NotHeld => match route {
                DisclosureRoute::WorkspaceOnly(
                    WorkspaceSearchRoute::IndexRebuilding | WorkspaceSearchRoute::IndexUnreadable,
                ) => Vec::new(),
                _ => vec!["symora search index build".to_string()],
            },
        };
    }
    match route {
        DisclosureRoute::IndexConsulted | DisclosureRoute::SourceScan => literal_query(query)
            .map(|literal| {
                format!(
                    "symora search content --lang {lang}{paths} -- {}",
                    shell_arg(&literal)
                )
            })
            .into_iter()
            .chain(std::iter::once(format!("symora doctor {lang}")))
            .collect(),
        DisclosureRoute::WorkspaceOnly(WorkspaceSearchRoute::Forced) => vec![
            format!(
                "symora search symbols{asked_lang}{kind}{paths}{source} -- {}",
                shell_arg(query)
            ),
            format!("symora doctor {lang}"),
        ],
        // The index cannot be asked to help yet, so the only remedy left is
        // the server's own; what to do about the index is stated by the route
        // — wait for the build, or read the failure `IndexAbsence::disclosure`
        // put beside this.
        DisclosureRoute::WorkspaceOnly(
            WorkspaceSearchRoute::IndexRebuilding | WorkspaceSearchRoute::IndexUnreadable,
        ) => {
            vec![format!("symora doctor {lang}")]
        }
        DisclosureRoute::WorkspaceOnly(
            WorkspaceSearchRoute::IndexNotBuilt | WorkspaceSearchRoute::PathQuery,
        ) => {
            if crate::services::symbols::SymbolExtractor::is_supported(gap.language) {
                vec![
                    "symora search index build".to_string(),
                    format!("symora doctor {lang}"),
                ]
            } else {
                vec![
                    format!(
                        "symora search content --lang {lang}{paths} -- {}",
                        shell_arg(query)
                    ),
                    format!("symora doctor {lang}"),
                ]
            }
        }
    }
}

/// `--path` flags that re-run a search over the paths it was confined to, each
/// led by a space; empty for a search confined to nothing.
pub fn path_flags(within: &[PathBuf]) -> String {
    within
        .iter()
        .map(|path| format!(" --path={}", shell_arg(&path.display().to_string())))
        .collect()
}

/// What cut a list's items short of its count. `truncated` says only that
/// fewer were shown than counted; the hint this makes says which cap did it
/// and how to see the rest, which differ by where the cap is set. The count
/// stays exact, so the remedy can name it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Cap {
    /// The command's own option, such as `--limit`, which the caller raises.
    Option(&'static str),
    /// A configuration key, `section.key`, the command has no option for.
    Config(&'static str),
    /// A fixed cap. The remedy is the clause naming what lists the rest,
    /// ending with the command that does, so it can be followed as written.
    Fixed(String),
}

impl Cap {
    pub fn hint(&self, showing: usize, count: usize) -> String {
        let cut = Self::cut(showing, count);
        match self {
            Self::Option(option) => {
                format!("{option} {cut} pass {option} {count} to list them all")
            }
            Self::Config(key) => {
                let (section, name) = key
                    .split_once('.')
                    .expect("a configuration key is section.key");
                format!(
                    "{key} {cut} raise {name} under [{section}] in .symora/config.toml to list \
                     them all"
                )
            }
            Self::Fixed(remedy) => format!("{} {remedy}", Self::stop(showing, count)),
        }
    }

    /// Whether `hint` is the hint a cap gave a list showing `showing` of
    /// `count`. Its remedy lists the rest by raising the cap, which no
    /// longer holds once the size fitter cuts that list: raising the cap
    /// asks for more of what the fitter cut. The fitter drops it there, and
    /// its own hint says what cut the list instead.
    pub fn gave(hint: &str, showing: usize, count: usize) -> bool {
        hint.contains(&format!(" {}", Self::cut(showing, count)))
            || hint.starts_with(&Self::stop(showing, count))
    }

    fn cut(showing: usize, count: usize) -> String {
        format!("cut this list at {showing} of {count};")
    }

    fn stop(showing: usize, count: usize) -> String {
        format!("This list stops at {showing} of {count};")
    }
}

/// Say what cut a list short of its count, after the section's own advice,
/// which leads with what makes the count itself a lower bound. A list shown
/// whole is left alone.
pub fn with_cap<T>(mut section: Section<T>, cap: Cap) -> Section<T> {
    if section.truncated {
        section.hints.push(cap.hint(section.showing, section.count));
    }
    section
}

/// The references a caller list was read off that named no caller: each
/// lies outside every function, method and constructor, at module level or
/// in a type's body, as an import, an annotation or a call made where the
/// module or type is defined does. The list is every callable holding the
/// rest, so it is not short of its own count; this says what it leaves out,
/// which a call hierarchy that names a module as a caller lists.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OutsideCallables {
    /// The references the callers were read off.
    pub references: usize,
    /// Those of them no callable holds.
    pub outside: usize,
}

impl OutsideCallables {
    /// Both lists' references, for callers read off two of them.
    pub fn and(self, other: Self) -> Self {
        Self {
            references: self.references + other.references,
            outside: self.outside + other.outside,
        }
    }

    /// The fact, where any reference named no caller.
    pub fn hint(self) -> Option<String> {
        (self.outside > 0).then(|| {
            format!(
                "{} of the {} references these callers were read off lie outside every \
                 function, method and constructor (an import, an annotation, a call at module \
                 level or in a type's body), so they name no caller",
                self.outside, self.references
            )
        })
    }
}

/// How much advice one answer carries. Two facts and two remedies is what an
/// agent acts on; a reader that has to pick from six picks none.
const ADVICE_LIMIT: usize = 2;

/// Lead a section's advice with what makes its count a lower bound.
///
/// The flag, the facts, and the remedies are set in one call because they are
/// one decision: `incomplete` may not be raised without naming the cause, and
/// a bound that gains a remedy must reach every surface that states its fact.
/// Each bound decides for itself whether it has a remedy worth offering — one
/// that cannot act on the fact beside it is withheld at the source, not here.
pub fn with_lower_bounds<T>(section: Section<T>, bounds: &[LowerBound]) -> Section<T> {
    if bounds.is_empty() {
        return section;
    }
    let mut hints: Vec<String> = bounds.iter().map(LowerBound::hint).collect();
    hints.extend(section.hints.iter().cloned());
    let mut next_commands: Vec<String> =
        bounds.iter().filter_map(LowerBound::next_command).collect();
    next_commands.extend(section.next_commands.iter().cloned());
    section
        .with_hints(hints)
        .with_next_commands(next_commands)
        .with_incomplete(true)
}

/// The reasons an answer's count is a lower bound, in the order that decides
/// what to do about them.
///
/// A path THIS RUN could not read and a path the last BUILD could not read
/// look alike, and often they are the same directory — but they are different
/// facts with different remedies, so neither can stand for the other. Both are
/// said, present tense first: what cannot be read now is nearer to what the
/// reader has to do than what could not be read when the index was built, and
/// under a cap it is the one worth keeping. The repetition when they ARE the
/// same directory is the cheaper error — a reader absorbs a fact stated twice.
///
/// Whether the build's hole is still worth a rebuild is not decided here; see
/// [`index_holes_bound`], which asks the tree.
pub fn ordered_bounds(scan: Option<LowerBound>, from_index: Vec<LowerBound>) -> Vec<LowerBound> {
    scan.into_iter().chain(from_index).collect()
}

/// Attach the shortfall's prose and remedy to a section. Every route ends
/// here, so a gap reaches `coverage_gaps` and the prose from the same value
/// and neither can name a language the other does not. The structured field
/// carries every gap; the prose carries as many as the cap allows, leading
/// with whatever changes the answer's meaning most.
///
/// `route_facts` are what the ROUTE has to admit — an index it could not
/// consult, a wildcard matched against the index alone — each with the command
/// that acts on it.
///
/// This is the capped sibling of [`with_lower_bounds`], and the cap is why the
/// advice is assembled as (fact, remedies) entries rather than as two lists:
/// dropping whole entries is what keeps a command from outliving the fact that
/// motivates it. Two lists cut independently would leave a remedy standing
/// under a sentence that does not prescribe it.
pub fn with_coverage_disclosure<T>(
    section: Section<T>,
    shortfall: &[Uncovered],
    rerun: SymbolRerun<'_>,
    route: DisclosureRoute,
    lower_bounds: &[LowerBound],
    route_facts: &[(String, String)],
) -> Section<T> {
    if shortfall.is_empty() && route_facts.is_empty() && lower_bounds.is_empty() {
        return section;
    }
    // Ordered by how much each changes what the answer means: a count that is
    // a lower bound first, then what the route itself could not do, then what
    // was not covered — and the search's own advice for narrowing last, since
    // it is only worth taking once the reader knows what they are narrowing.
    let mut advice: Vec<(String, Vec<String>)> = lower_bounds
        .iter()
        .map(|bound| (bound.hint(), bound.next_command().into_iter().collect()))
        .collect();
    advice.extend(
        route_facts
            .iter()
            .map(|(fact, remedy)| (fact.clone(), vec![remedy.clone()])),
    );
    let mut gaps = symbol_coverage_hints(shortfall, route).into_iter();
    if let Some(first) = gaps.next() {
        // The remedies answer the first gap, so they travel with it.
        advice.push((
            first,
            symbol_coverage_next_commands(rerun, shortfall, route),
        ));
        advice.extend(gaps.map(|hint| (hint, Vec::new())));
    }
    advice.truncate(ADVICE_LIMIT);

    let mut hints: Vec<String> = advice.iter().map(|(fact, _)| fact.clone()).collect();
    let mut commands: Vec<String> = advice
        .into_iter()
        .flat_map(|(_, remedies)| remedies)
        .collect();
    // The section's own are not a pair — its hints steer the query and its
    // commands follow the results — so they fill whatever room is left.
    hints.extend(section.hints.iter().cloned());
    commands.extend(section.next_commands.iter().cloned());
    // Two facts can share a remedy; it is offered once, in its first place.
    let mut offered = HashSet::new();
    commands.retain(|command| offered.insert(command.clone()));
    hints.truncate(ADVICE_LIMIT);
    commands.truncate(ADVICE_LIMIT);
    let section = section.with_hints(hints).with_next_commands(commands);
    // Raised, never cleared — same as [`with_lower_bounds`], and same as the
    // early return above. Nothing here knows why a caller marked a count short
    // for a reason that is not a bound.
    match lower_bounds.is_empty() {
        true => section,
        false => section.with_incomplete(true),
    }
}

/// Why the index took no part in a symbol search's answer.
///
/// A symbol search reads an index only once one has had its build: in a
/// repository's work tree it builds one where no build has completed, and
/// anywhere it waits for the build that owns one, within its own budget.
/// What is left to answer around is a tree or a server the search would not
/// build for, a budget that ran out before a build completed, a build of its
/// own that failed, or a store it could not read — each routes the live
/// lookup that answers in the index's place and says what the absence cost.
/// A daemon that was never reached is none of them: the store said nothing,
/// so it is reported as itself.
///
/// Every route that falls back to live symbols derives both from here, so two
/// surfaces meeting the same store state cannot prescribe opposite remedies —
/// which is what happened while one asserted "the index was consulted" and
/// the other read the outcome.
#[derive(Debug)]
pub enum IndexAbsence {
    /// No build has completed, and the search started none: the project
    /// root is in no repository's work tree, so a build is left to the caller.
    NotBuilt {
        /// Why the root is not in a work tree, in git's own words.
        outside_work_tree: String,
    },
    /// No build has completed, and the search may start none: it runs on a
    /// read-only MCP server, which writes nothing, so the build is left to
    /// the CLI or a full-profile server.
    ReadOnly,
    /// No build completed within the search's budget, `lsp.timeout_secs`: its
    /// own build, or one it found running, was unfinished when the budget ran
    /// out. The build goes on — a daemon's runs on past its caller's budget,
    /// and one cut off in process resumes with the next build — so the next
    /// search continues it and `search index build` finishes it, in either
    /// mode.
    Unfinished { budget_secs: u64 },
    /// No build had completed, and the one the search ran failed.
    BuildFailed(StoreError),
    /// The store refused the read itself.
    Unreadable(StoreError),
    /// The store was never reached — see [`StoreError::describes_the_store`].
    Unreachable(StoreError),
}

impl IndexAbsence {
    /// The route the live lookup takes in the index's place; `None` where
    /// there is nothing to route around.
    pub fn route(&self) -> Option<WorkspaceSearchRoute> {
        match self {
            Self::NotBuilt { .. } | Self::ReadOnly => Some(WorkspaceSearchRoute::IndexNotBuilt),
            Self::Unfinished { .. } => Some(WorkspaceSearchRoute::IndexRebuilding),
            Self::BuildFailed(_) | Self::Unreadable(_) => {
                Some(WorkspaceSearchRoute::IndexUnreadable)
            }
            Self::Unreachable(_) => None,
        }
    }

    /// What the absence costs the answer, and the command that acts on it.
    /// Not a language gap — nothing is missing from the answer's domain — but
    /// a bare result would otherwise read as one the index confirmed.
    ///
    /// An index the search would not build is cured by building it. A failed
    /// build is not: the same run just tried. The name's text is what still
    /// answers without an index or a server, so a content search for it is
    /// the remedy where the query spells one.
    pub fn disclosure(&self, rerun: SymbolRerun<'_>) -> Option<(String, String)> {
        match self {
            Self::NotBuilt { outside_work_tree } => Some((
                format!(
                    "No search index has been built here, and a search builds one only for a git \
                     work tree, which the project root is not ({outside_work_tree}), so the index \
                     took no part in this answer"
                ),
                "symora search index build".to_string(),
            )),
            // `build_index` is hidden there, so the build is named as the
            // command run elsewhere, which the server's agent asks for.
            Self::ReadOnly => Some((
                "No search index has been built here, and a search on a read-only MCP server \
                 builds none, so the index took no part in this answer; 'symora search index \
                 build' run outside this server, or a full-profile server's search, builds it"
                    .to_string(),
                "symora search index build".to_string(),
            )),
            Self::Unfinished { budget_secs } => Some((
                format!(
                    "No build of the search index completed within this search's {budget_secs}s \
                     budget (lsp.timeout_secs), so the index took no part in this answer; the \
                     next search continues the build, and 'symora search index build' finishes it"
                ),
                "symora search index build".to_string(),
            )),
            Self::BuildFailed(error) => Some((
                format!(
                    "The search index could not be built in .symora/, so it took no part in this \
                     answer ({error})"
                ),
                literal_query(rerun.query)
                    .map(|literal| {
                        format!(
                            "symora search content{}{} -- {}",
                            rerun
                                .language
                                .map(|language| format!(" --lang={}", shell_arg(language)))
                                .unwrap_or_default(),
                            path_flags(rerun.within),
                            shell_arg(&literal)
                        )
                    })
                    .unwrap_or_else(|| "symora search index status".to_string()),
            )),
            Self::Unreadable(error) => index_unavailable_disclosure(error),
            Self::Unreachable(_) => None,
        }
    }

    /// The failure as the error a route that cannot answer around it reports.
    pub fn into_error(self) -> StoreError {
        match self {
            Self::NotBuilt { .. } | Self::ReadOnly => StoreError::NotInitialized,
            Self::Unfinished { .. } => StoreError::Rebuilding,
            Self::BuildFailed(error) | Self::Unreadable(error) | Self::Unreachable(error) => error,
        }
    }
}

/// What an index this answer could not consult costs it.
///
/// Not a language gap — nothing is missing from the answer's domain, and each
/// surface already says what DID answer through `backend` and its coverage —
/// but a bare result would otherwise read as one the index confirmed.
/// `NotInitialized` is the exception: a content search answers an index that
/// was never built by scanning the tree, which costs its answer nothing, and a
/// symbol search builds one before it reads.
pub fn index_unavailable_disclosure(error: &StoreError) -> Option<(String, String)> {
    match error {
        StoreError::NotInitialized => None,
        StoreError::Rebuilding => Some(index_rebuilding_disclosure()),
        other => Some((
            format!(
                "The search index could not be read, so it took no part in this answer ({other})"
            ),
            "symora search index status".to_string(),
        )),
    }
}

/// The unread paths a build recorded, said the way every other path in a
/// response is said.
///
/// They are stored absolute so a later refresh can match one against the row
/// it repaired; a reader wants them where its own files are.
pub fn relative_unread_paths(ctx: &OutputContext, paths: &[UnreadPath]) -> Vec<UnreadPath> {
    paths
        .iter()
        .map(|unread| UnreadPath {
            path: ctx.relative_path(Path::new(&unread.path)),
            is_file: unread.is_file,
        })
        .collect()
}

/// Qualify an answer the index took part in, for the languages whose files
/// the index may no longer match. A zero the index joined is qualified too,
/// whatever a language server answered beside it: a server's readiness
/// covers the files its own project model holds, and a file the index has
/// not read yet may be outside it.
pub async fn index_currency_disclosure(
    store: &dyn crate::services::store::StoreService,
    currency: &TreeCurrency,
    languages: &[Language],
) -> Vec<(String, String)> {
    if languages.is_empty() {
        return Vec::new();
    }
    let (qualified, state) = match currency {
        TreeCurrency::Current => return Vec::new(),
        TreeCurrency::Behind(behind) => (
            languages
                .iter()
                .copied()
                .filter(|language| behind.contains(language))
                .collect::<Vec<_>>(),
            "is behind the working tree",
        ),
        TreeCurrency::Unknown => (
            languages.to_vec(),
            "cannot be compared with the working tree",
        ),
    };
    if qualified.is_empty() {
        return Vec::new();
    }
    if store
        .index_status()
        .await
        .is_ok_and(|status| status.is_indexing)
    {
        return vec![(
            "The index is being rebuilt; these results describe the previous indexed snapshot"
                .to_string(),
            "symora search index status".to_string(),
        )];
    }
    let languages = qualified
        .iter()
        .map(|language| language.lsp_id())
        .collect::<Vec<_>>()
        .join(", ");
    vec![(
        format!(
            "The index {state} for {languages}; results describe the indexed snapshot and may \
             omit symbols or content added since the last build"
        ),
        "symora search index build".to_string(),
    )]
}

/// What an index that did not answer a language costs a symbol answer a
/// language server gave for it alone without confirming workspace readiness:
/// the answer may be short, and a build that takes the language in answers it
/// without waiting on the server. Said where the index answered and its last
/// build left the language out; a search the index took no part in says so,
/// and names its remedy, through [`IndexAbsence`]. Nothing to say for a language whose server confirmed
/// readiness or that the index cannot extract, nor on a route that did not
/// consult the index.
pub fn unindexed_live_disclosure(
    route: DisclosureRoute,
    degraded: &[Language],
    covered: &[Language],
) -> Option<(String, String)> {
    let unindexed: Vec<&str> = degraded
        .iter()
        .filter(|language| {
            !covered.contains(language)
                && crate::services::symbols::SymbolExtractor::is_supported(**language)
        })
        .map(|language| language.lsp_id())
        .collect();
    if route != DisclosureRoute::IndexConsulted || unindexed.is_empty() {
        return None;
    }
    let languages = unindexed.join(", ");
    Some((
        format!(
            "The last index build left out {languages}, so this answer rests on a language \
             server that did not confirm workspace readiness for it; a build without --lang \
             indexes {languages} and answers without waiting for it"
        ),
        "symora search index build".to_string(),
    ))
}

/// What it means that `server`, which reports no workspace readiness, was
/// started during the command its workspace-wide answers are for
/// (`infra::request`), and what gets the whole answer. The fact is when the
/// server started; the shortfall is that pyright answers from its open
/// documents until it has enumerated the workspace (`client::indexing`), and
/// the answer keeps its `indexing` marker either way.
pub fn cold_server_hint(server: &str) -> String {
    format!(
        "{server} was started during this command and reports no workspace readiness: until it \
         has read the workspace it answers references, callers, implementations and workspace \
         symbols from its open files alone, so the answer can be far short. Re-run once it has \
         had time to read it: a daemon keeps it running, while in process (SYMORA_NO_DAEMON) \
         every run starts it cold"
    )
}

/// What a rebuilding index costs an answer that could not consult it. Its
/// remedy is to wait, which is the whole difference from an index that simply
/// could not be read.
pub fn index_rebuilding_disclosure() -> (String, String) {
    (
        "The search index is being rebuilt, so it took no part in this answer".to_string(),
        "symora search index status".to_string(),
    )
}

/// The reason an index-backed count is a lower bound, if it is one.
///
/// A build that could not read some paths left their symbols out of an index
/// whose scope still names their language. That bounds an answer exactly when
/// the answer takes the index as its AUTHORITY for a language — which is the
/// same set that stops the language from appearing in `coverage_gaps`, so the
/// two disclosures are read off one fact. An index that vouched for nothing
/// was not consulted as an authority, and its holes are not this answer's.
///
/// The paths arrive as the build stored them, absolute, because that is what
/// the tree can be asked about; the bound carries them the way a response says
/// paths.
pub fn index_holes_bound(
    ctx: &OutputContext,
    unread_paths: &[UnreadPath],
    answered_from_index: &[Language],
) -> Vec<LowerBound> {
    if unread_paths.is_empty() || answered_from_index.is_empty() {
        return Vec::new();
    }
    // A path that names its own language cannot hold another's, so an answer
    // for languages none of them names is not short on their account.
    if let Some(languages) = languages_behind(unread_paths)
        && !answered_from_index
            .iter()
            .any(|language| languages.contains(language))
    {
        return Vec::new();
    }
    vec![LowerBound::IndexBuiltOverUnreadPaths {
        repairable: unread_paths
            .iter()
            .any(|unread| readable_now(Path::new(&unread.path))),
        paths: relative_unread_paths(ctx, unread_paths)
            .into_iter()
            .map(|unread| unread.path)
            .collect(),
    }]
}

/// What left a row without its reference count or its callers, named in a
/// hint beside the row's status. A spent budget is not one: the timed-out
/// hint names it with the budget and the narrower run. Nor is a server the
/// run chose not to consult, where nothing failed.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum RowFailure {
    /// The language server reads no position as the declaration, so nothing
    /// was asked about it.
    Unplaced,
    /// A query failed, in the words and with the remedy the same failure has
    /// as a command's error.
    Query {
        message: String,
        hint: Option<String>,
    },
    /// A file holding one of the references, whose callables the callers are
    /// read off, could not be read.
    Unread { file: String, message: String },
}

impl RowFailure {
    /// The failure `error` is, where the answer names it.
    pub fn of(error: &LspError) -> Option<Self> {
        match error {
            LspError::Timeout(timed_out) if timed_out.unread.is_none() => None,
            LspError::ServerNotConsulted => None,
            error => {
                let mapped = crate::cli::OutputError::from(error);
                Some(Self::Query {
                    message: mapped.message,
                    hint: mapped.hint,
                })
            }
        }
    }

    /// One hint per failure, naming the rows it left without what `missing`
    /// says (`references were counted`, `callers were listed`).
    pub fn hints<'a>(
        missing: &str,
        rows: impl IntoIterator<Item = (String, &'a RowFailure)>,
    ) -> Vec<String> {
        let mut by_failure: std::collections::BTreeMap<&RowFailure, Vec<String>> =
            std::collections::BTreeMap::new();
        for (row, failure) in rows {
            by_failure.entry(failure).or_default().push(row);
        }
        by_failure
            .into_iter()
            .map(|(failure, rows)| failure.hint(missing, &name_some(&rows)))
            .collect()
    }

    fn hint(&self, missing: &str, rows: &str) -> String {
        match self {
            Self::Unplaced => format!(
                "No {missing} for {rows}: the language server's symbols lack these \
                 declarations, and no definition it names at their positions is one of them, \
                 so nothing could be asked about them."
            ),
            Self::Query { message, hint } => {
                let failed = format!(
                    "No {missing} for {rows}: {}.",
                    message.trim_end_matches('.')
                );
                match hint {
                    Some(hint) => format!("{failed} {hint}"),
                    None => failed,
                }
            }
            Self::Unread { file, message } => format!(
                "No {missing} for {rows}: {file}, which holds one of their references, could \
                 not be read: {}.",
                message.trim_end_matches('.')
            ),
        }
    }
}

/// Whether a rebuild can clear the hole this path left in the index.
///
/// Asked of the tree, because the tree is what decides it, and asked the way
/// the rebuild's own walk asks, so the answer is about that walk and not about
/// this process. `symlink_metadata` rather than `metadata`: the
/// walk does not follow links, so what one points at is a different path's
/// question, and following one here could lead the probe outside the project
/// or onto a pipe, where an open never returns.
///
/// It is asked rather than inferred from what else the command found: a scan's
/// own shortfall names what IT could not read, and the routes that never scan
/// have no such list — so inferring it would make the advice depend on which
/// route asked rather than on the tree, and `--lang`, which only narrows a
/// search, would decide whether a rebuild is prescribed.
fn readable_now(path: &Path) -> bool {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        // Gone, so the next build finds nothing there to miss.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return true,
        // Not even its name can be read, so neither can the build.
        Err(_) => return false,
    };
    if meta.is_dir() {
        std::fs::read_dir(path).is_ok()
    } else if meta.is_file() {
        // Read, not merely open: a file that opens and then fails to read is
        // recorded as a hole again, so the rebuild would leave the disclosure
        // exactly where it found it. One byte, because reading the file is the
        // work the remedy exists to do — a mount that fails partway is still
        // called repairable, and the cost of that is one rebuild, where the
        // cost of reading every hole here is paid on every search.
        std::fs::File::open(path).is_ok_and(|mut file| file.read(&mut [0]).is_ok())
    } else {
        // A link or a special file: the walk descends neither and reads
        // neither, so the next build clears the hole whatever this process
        // could do with it. Opening one is also how a probe hangs.
        true
    }
}
/// Name the paths a disclosure is about, keeping the sentence bounded.
///
/// A build can be turned away from more paths than a hint can hold, and a hint
/// nobody reads to the end is a hint that names nothing. Enough of them to act
/// on, then the count of the rest.
pub fn name_some(paths: &[String]) -> String {
    const NAMED: usize = 3;
    let named = paths.iter().take(NAMED).cloned().collect::<Vec<_>>();
    match paths.len().saturating_sub(named.len()) {
        0 => named.join(", "),
        rest => format!("{} and {rest} more", named.join(", ")),
    }
}

/// The languages an index's unread paths can be keeping matches from, or
/// `None` when they could be keeping matches from any of them.
///
/// A FILE's name settles its language, and the index derives a file's language
/// from that same name — so a `.py` file a build could not open leaves no Rust
/// row missing, and one whose name names no language leaves no row missing at
/// all. Anything the walk could not ENTER is not a file it read a name for: it
/// can hold any language, and one of those is enough to leave every language
/// in doubt.
fn languages_behind(unread_paths: &[UnreadPath]) -> Option<Vec<Language>> {
    let mut languages = Vec::new();
    for unread in unread_paths {
        // Not a file the walk read a name for, so its name settles nothing.
        if !unread.is_file {
            return None;
        }
        match Language::from_path(Path::new(&unread.path)) {
            // A name that names no language keeps no language's rows out: the
            // index would have had no symbol row for such a file either.
            Language::Unknown => {}
            language => {
                if !languages.contains(&language) {
                    languages.push(language);
                }
            }
        }
    }
    Some(languages)
}

/// Paths as a disclosure carries them: one string each, in a stable order so
/// two runs over the same tree word the shortfall alike.
pub fn as_paths(paths: &[PathBuf]) -> Vec<String> {
    let mut named: Vec<String> = paths.iter().map(|p| p.display().to_string()).collect();
    named.sort();
    named.dedup();
    named
}

/// The scan's own unread paths, said the way every other path in a response is.
pub fn relative_paths(ctx: &OutputContext, paths: &[String]) -> Vec<String> {
    paths
        .iter()
        .map(|path| ctx.relative_path(Path::new(path)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A failure is named once for the rows it left; a spent budget and a
    /// server the run chose not to consult are not failures to name, while a
    /// server that stopped reading keeps the restart its error gives.
    #[test]
    fn a_row_failure_is_named_once_for_the_rows_it_left() {
        assert_eq!(RowFailure::of(&LspError::timeout("spent")), None);
        assert_eq!(RowFailure::of(&LspError::ServerNotConsulted), None);
        let stuck = LspError::Timeout(crate::error::TimedOut {
            message: "spent".into(),
            unread: Some(crate::error::UnreadInput {
                language: Language::Python,
                secs: 61,
            }),
        });
        assert!(matches!(
            RowFailure::of(&stuck),
            Some(RowFailure::Query { hint: Some(hint), .. }) if hint.contains("daemon restart --project")
        ));

        let failed = RowFailure::of(&LspError::ServerError {
            code: -32603,
            message: "boom".into(),
        })
        .unwrap();
        let rows = [
            ("one (a.py:1)".to_string(), &failed),
            ("two (a.py:5)".to_string(), &RowFailure::Unplaced),
            ("three (a.py:9)".to_string(), &failed),
        ];
        assert_eq!(
            RowFailure::hints("references were counted", rows),
            [
                "No references were counted for two (a.py:5): the language server's symbols \
                 lack these declarations, and no definition it names at their positions is \
                 one of them, so nothing could be asked about them.",
                "No references were counted for one (a.py:1), three (a.py:9): Server error \
                 [-32603]: boom.",
            ]
        );
        let unread = RowFailure::Unread {
            file: "b.py".into(),
            message: "Server not installed: x.".into(),
        };
        assert_eq!(
            RowFailure::hints(
                "callers were listed",
                [("one (a.py:1)".to_string(), &unread)]
            ),
            [
                "No callers were listed for one (a.py:1): b.py, which holds one of their \
              references, could not be read: Server not installed: x."
            ]
        );
    }

    /// A list cut short of its count says what cut it and how to see the
    /// rest, after its own advice; one shown whole says nothing.
    #[test]
    fn a_capped_list_names_its_cap_and_how_to_see_the_rest() {
        let capped = |cap| {
            with_cap(
                Section::with_total(vec![1, 2], 7).with_hints(vec!["own".to_string()]),
                cap,
            )
            .hints
        };
        assert_eq!(
            capped(Cap::Option("--limit")),
            [
                "own",
                "--limit cut this list at 2 of 7; pass --limit 7 to list them all"
            ]
        );
        assert_eq!(
            capped(Cap::Config("lsp.calls_limit"))[1],
            "lsp.calls_limit cut this list at 2 of 7; raise calls_limit under [lsp] in \
             .symora/config.toml to list them all"
        );
        let fixed = &capped(Cap::Fixed(format!(
            "every declaration: symora symbols -- {}",
            shell_arg("src/a b.rs")
        )))[1];
        assert_eq!(
            fixed,
            "This list stops at 2 of 7; every declaration: symora symbols -- 'src/a b.rs'"
        );
        crate::cli::assert_named_commands_parse(fixed);

        let whole = with_cap(Section::new(vec![1, 2]), Cap::Option("--limit"));
        assert!(whole.hints.is_empty());
    }

    /// The size fitter recognizes the hint each cap gave the list it cuts,
    /// and only that list's: another list's cap and other advice stay.
    #[test]
    fn a_caps_hint_is_known_by_the_list_it_cut() {
        for cap in [
            Cap::Option("--limit"),
            Cap::Config("lsp.calls_limit"),
            Cap::Fixed("every declaration: symora symbols -- a.rs".to_string()),
        ] {
            let hint = cap.hint(2, 7);
            assert!(Cap::gave(&hint, 2, 7), "{hint}");
            assert!(!Cap::gave(&hint, 2, 70), "{hint}");
            assert!(!Cap::gave(&hint, 12, 7), "{hint}");
        }
        assert!(!Cap::gave(
            "Response exceeded output.max_response_chars (20000)",
            2,
            7
        ));
    }

    fn rerun(query: &str) -> SymbolRerun<'_> {
        SymbolRerun {
            query,
            language: None,
            kind: None,
            within: &[],
            source: SymbolSource::Location,
        }
    }

    #[test]
    fn an_unconsulted_language_is_cured_by_the_index_only_where_it_can_hold_it() {
        use crate::services::symbols::SymbolExtractor;

        let gap = |language| {
            [Uncovered::not_reached(
                language,
                CoverageReason::NotConsulted,
            )]
        };
        let route = |route| DisclosureRoute::WorkspaceOnly(route);
        assert!(SymbolExtractor::is_supported(Language::Rust));
        let rust = gap(Language::Rust);

        // An index whose last build was narrowed to other languages, and one
        // a search outside a work tree did not build.
        let narrowed = DisclosureRoute::IndexConsulted;
        for unbuilt in [narrowed, route(WorkspaceSearchRoute::IndexNotBuilt)] {
            assert_eq!(
                symbol_coverage_next_commands(rerun("alpha"), &rust, unbuilt),
                ["symora search index build"]
            );
            assert!(
                symbol_coverage_hints(&rust, unbuilt)[0].contains("the index does not hold it")
            );
        }

        let forced = route(WorkspaceSearchRoute::Forced);
        assert_eq!(
            symbol_coverage_next_commands(rerun("alpha"), &rust, forced),
            ["symora search symbols -- 'alpha'"]
        );
        assert!(
            symbol_coverage_hints(&rust, forced)[0]
                .contains("--workspace-symbols skipped the index")
        );

        // Neither a build still running nor one that just failed is cured by
        // starting another.
        for absent in [
            WorkspaceSearchRoute::IndexRebuilding,
            WorkspaceSearchRoute::IndexUnreadable,
        ] {
            assert!(
                symbol_coverage_next_commands(rerun("alpha"), &rust, route(absent)).is_empty(),
                "{absent:?}"
            );
        }

        let unextracted = Language::all()
            .into_iter()
            .find(|language| !SymbolExtractor::is_supported(*language))
            .expect("a language the index does not extract");
        let other = gap(unextracted);
        assert_eq!(
            symbol_coverage_next_commands(rerun("alpha"), &other, narrowed),
            [format!(
                "symora search content --lang {} -- 'alpha'",
                unextracted.lsp_id()
            )]
        );
        assert!(
            symbol_coverage_hints(&other, narrowed)[0].contains("the index does not extract it")
        );

        let mixed = [
            Uncovered::not_reached(Language::Css, CoverageReason::NotConsulted),
            Uncovered::not_reached(Language::Html, CoverageReason::NotConsulted),
            Uncovered::not_reached(Language::Rust, CoverageReason::NotConsulted),
        ];
        assert!(!SymbolExtractor::is_supported(Language::Css));
        assert!(!SymbolExtractor::is_supported(Language::Html));
        assert_eq!(
            symbol_coverage_next_commands(rerun("alpha"), &mixed, narrowed),
            ["symora search index build"],
            "the build that cures the project's own language leads"
        );
        assert!(symbol_coverage_hints(&mixed, narrowed)[0].contains("for rust"));
    }

    /// A content search is offered the name a symbol path ends in, as source
    /// spells it, and nothing where the path ends in no one name.
    #[test]
    fn a_content_search_is_offered_the_name_source_spells() {
        assert_eq!(literal_query("Shape/area[method]").as_deref(), Some("area"));
        assert_eq!(literal_query("*/area*").as_deref(), Some("area"));
        assert_eq!(
            literal_query("Derived/operator/").as_deref(),
            Some("operator/")
        );
        assert_eq!(
            literal_query("C/[Symbol.iterator]").as_deref(),
            Some("[Symbol.iterator]")
        );
        assert_eq!(literal_query("Grid/[]=").as_deref(), Some("[]="));
        assert_eq!(literal_query("C/[key]"), None);
        assert_eq!(literal_query("*"), None);
    }

    /// A server that is installed and fails is the gap to read first, in its
    /// own words: languages with no server at all sort ahead of it by name,
    /// and would otherwise fill the hints and pick the remedy.
    #[test]
    fn a_failed_server_leads_the_disclosure_and_says_why() {
        let failures = [
            (
                Language::Css,
                LspError::ServerNotInstalled {
                    name: "css".to_string(),
                    searched: Vec::new(),
                    install_hint: "npm".to_string(),
                },
            ),
            (
                Language::Html,
                LspError::ServerNotInstalled {
                    name: "html".to_string(),
                    searched: Vec::new(),
                    install_hint: "npm".to_string(),
                },
            ),
            (
                Language::JavaScript,
                LspError::ServerStart(
                    "javascript language server: Could not find a valid TypeScript installation\n  at stack"
                        .to_string(),
                ),
            ),
        ];
        let shortfall = coverage_shortfall(
            &[],
            LiveLookup::Ran {
                failures: &failures,
                skipped: &[],
            },
        );
        let gaps: Vec<CoverageGap> = shortfall.iter().map(CoverageGap::from).collect();
        assert_eq!(
            gaps.iter().map(|g| g.language.as_str()).collect::<Vec<_>>(),
            ["css", "html", "javascript"],
            "the structured list keeps its order"
        );
        assert_eq!(gaps[0].message, None);
        assert_eq!(
            gaps[2].message.as_deref(),
            Some(
                "Failed to start server: javascript language server: Could not find a valid \
                 TypeScript installation"
            )
        );

        let route = DisclosureRoute::WorkspaceOnly(WorkspaceSearchRoute::Forced);
        let hints = symbol_coverage_hints(&shortfall, route);
        assert!(
            hints[0].contains("javascript") && hints[0].contains("valid TypeScript installation"),
            "{hints:?}"
        );
        assert!(
            symbol_coverage_next_commands(rerun("q"), &shortfall, route)
                .contains(&"symora doctor javascript".to_string())
        );
    }

    /// Every way the index stays out of a symbol answer that the search
    /// can answer around and a build would not cure, each made fresh.
    fn absences() -> Vec<IndexAbsence> {
        vec![
            IndexAbsence::BuildFailed(StoreError::Io(std::io::Error::other("boom"))),
            IndexAbsence::BuildFailed(StoreError::Busy),
            IndexAbsence::Unreadable(StoreError::Corrupt("boom".to_string())),
            IndexAbsence::Unreadable(StoreError::Busy),
            IndexAbsence::Unreadable(StoreError::Io(std::io::Error::other("boom"))),
        ]
    }

    /// An index that did not answer took no part in the answer, and each
    /// reason it did not has its own remedy. Read from the store outcome
    /// here — a surface that asserted the route instead prescribed narrowing
    /// a result the index had never produced. None of them is cured by
    /// starting a build: the search gave the index its build before it
    /// answered around it.
    #[test]
    fn an_index_that_did_not_answer_never_reads_as_one_that_did() {
        let shortfall = [Uncovered::not_reached(
            Language::Rust,
            CoverageReason::ServerNotInstalled,
        )];
        let build = "symora search index build".to_string();
        for absence in absences() {
            let route = absence.route().expect("a store state has a route");
            let commands = symbol_coverage_next_commands(
                rerun("alpha"),
                &shortfall,
                DisclosureRoute::WorkspaceOnly(route),
            );
            let (fact, remedy) = absence
                .disclosure(rerun("alpha"))
                .expect("a store state costs the answer something");
            assert!(
                !commands.contains(&build) && remedy != build,
                "{absence:?} is not cured by starting a build"
            );
            assert!(fact.contains("took no part in this answer"), "{fact}");
            assert_ne!(
                commands,
                symbol_coverage_next_commands(
                    rerun("alpha"),
                    &shortfall,
                    DisclosureRoute::IndexConsulted
                ),
                "{absence:?} left the index out of the answer, so it may not be steered \
                 as though the index had narrowed one"
            );
        }
    }

    /// Each absence says which it was, because each has a different remedy: a
    /// build the budget left unfinished is finished by an explicit build, and
    /// a build that failed leaves the name's text, which a content search
    /// reads without an index or a server.
    #[test]
    fn an_absent_index_names_what_kept_it_out() {
        let (declined, build) = IndexAbsence::NotBuilt {
            outside_work_tree: "fatal: not a git repository".to_string(),
        }
        .disclosure(rerun("alpha"))
        .unwrap();
        assert!(
            declined.contains("only for a git work tree")
                && declined.contains("fatal: not a git repository")
                && declined.contains("took no part in this answer"),
            "{declined}"
        );
        assert_eq!(
            build, "symora search index build",
            "an index the search would not build is the caller's to build"
        );

        let unfinished = IndexAbsence::Unfinished { budget_secs: 5 };
        let (fact, finish) = unfinished.disclosure(rerun("alpha")).unwrap();
        assert!(
            fact.contains("within this search's 5s budget (lsp.timeout_secs)")
                && fact.contains("took no part in this answer"),
            "{fact}"
        );
        assert_eq!(
            finish, "symora search index build",
            "the build a budget left unfinished is finished by an explicit one"
        );
        // No server was asked, so no language failed: each is unconsulted,
        // with an extractor or without one, and the build beside the fact is
        // the only remedy.
        let shortfall = coverage_shortfall(
            &[],
            LiveLookup::BudgetSpent {
                requested: &[Language::Html, Language::Rust],
            },
        );
        assert!(
            shortfall
                .iter()
                .all(|gap| gap.reason == CoverageReason::NotConsulted),
            "{shortfall:?}"
        );
        let route = DisclosureRoute::WorkspaceOnly(unfinished.route().unwrap());
        assert!(
            symbol_coverage_next_commands(rerun("alpha"), &shortfall, route).is_empty(),
            "the build is prescribed once, beside the fact, and nothing else is"
        );
        let hints = symbol_coverage_hints(&shortfall, route);
        assert!(
            hints
                .iter()
                .all(|hint| hint.contains("no language server was asked")),
            "{hints:?}"
        );

        let failed =
            IndexAbsence::BuildFailed(StoreError::Io(std::io::Error::other("Permission denied")));
        let within = [PathBuf::from("src")];
        let (fact, remedy) = failed
            .disclosure(SymbolRerun {
                language: Some("rust"),
                within: &within,
                ..rerun("Shape/area")
            })
            .unwrap();
        assert!(
            fact.contains("could not be built") && fact.contains("Permission denied"),
            "{fact}"
        );
        assert_eq!(
            remedy, "symora search content --lang='rust' --path='src' -- 'area'",
            "the content search re-runs the search's own scope for the name it ends in"
        );

        let (unread, _) = IndexAbsence::Unreadable(StoreError::Busy)
            .disclosure(rerun("alpha"))
            .unwrap();
        assert!(unread.contains("could not be read"), "{unread}");
    }

    /// `--workspace-symbols` is how a caller gets an answer that owes nothing
    /// to the index — including a stale row the index still holds for a
    /// symbol the working tree no longer has. A route that supplements it
    /// anyway returns exactly the data the flag was used to avoid.
    #[test]
    fn only_a_path_query_lets_the_index_supplement_a_live_answer() {
        assert!(WorkspaceSearchRoute::PathQuery.supplements_from_index());
        assert!(!WorkspaceSearchRoute::Forced.supplements_from_index());
        assert!(!WorkspaceSearchRoute::IndexNotBuilt.supplements_from_index());
        assert!(!WorkspaceSearchRoute::IndexRebuilding.supplements_from_index());
        assert!(!WorkspaceSearchRoute::IndexUnreadable.supplements_from_index());
    }

    /// A route that asked the index and was refused is no longer the route
    /// that asked. `PathQuery` prescribes a build, which is exactly wrong for
    /// an index still building or one whose build just failed — so the route
    /// a failed supplement leaves behind is always derived from what kept the
    /// index out, and can never be one that would ask again.
    #[test]
    fn a_refused_supplement_never_leaves_the_route_that_asked_for_it() {
        let declined = IndexAbsence::NotBuilt {
            outside_work_tree: "fatal: not a git repository".to_string(),
        };
        for absence in absences().into_iter().chain([declined]) {
            let route = absence.route().expect("a store state has a route");
            assert!(
                !route.supplements_from_index(),
                "{absence:?} left a route that would ask the index again"
            );
        }

        // A transport failure is not a store state, so it has no route at all
        // — it is reported as itself rather than answered around.
        let unreachable = IndexAbsence::Unreachable(StoreError::Unreachable(Box::new(
            crate::error::LspError::NotConnected,
        )));
        assert!(unreachable.route().is_none());
        assert!(unreachable.disclosure(rerun("alpha")).is_none());
    }

    /// A build's holes and this run's holes can be different directories: one
    /// blocked while the index was built and since fixed, another blocked
    /// only now. Collapsing them to the build's statement leaves `--force` as
    /// the only suggestion, and `--force` cannot read a path that is blocked
    /// today — it just builds another holed index. The present-tense fact
    /// leads because it is the one with something to do about it.
    #[test]
    fn a_present_hole_is_never_spoken_for_by_a_past_one() {
        let from_index = vec![LowerBound::IndexBuiltOverUnreadPaths {
            paths: vec!["src/one".to_string()],
            repairable: true,
        }];
        let from_detection = Some(LowerBound::ScanCouldNotReadPaths(vec![
            "src/p0".to_string(),
        ]));

        assert_eq!(
            ordered_bounds(from_detection.clone(), from_index.clone()),
            vec![
                LowerBound::ScanCouldNotReadPaths(vec!["src/p0".to_string()]),
                LowerBound::IndexBuiltOverUnreadPaths {
                    paths: vec!["src/one".to_string()],
                    repairable: true,
                }
            ],
            "both are said, and what cannot be read now comes first"
        );
        assert_eq!(
            ordered_bounds(None, from_index.clone()),
            from_index,
            "a build's holes still stand on their own"
        );
        assert_eq!(
            ordered_bounds(from_detection.clone(), Vec::new()),
            Vec::from_iter(from_detection)
        );
        assert!(ordered_bounds(None, Vec::new()).is_empty());
    }

    /// A build that could not read some paths leaves an index short for
    /// languages its scope still names. That bounds an answer only where the
    /// index was the authority — a language looked up live instead does not
    /// inherit the index's holes, and neither does one nothing was published
    /// from.
    /// A context rooted where the paths are relative to, so a bound names them
    /// the way a response does.
    fn ctx_at(root: &std::path::Path) -> crate::cli::OutputContext {
        crate::cli::OutputContext::new(root.to_path_buf(), Default::default())
    }

    fn dir(path: &str) -> UnreadPath {
        UnreadPath {
            path: path.to_string(),
            is_file: false,
        }
    }

    fn file(path: &str) -> UnreadPath {
        UnreadPath {
            path: path.to_string(),
            is_file: true,
        }
    }

    #[test]
    fn an_index_built_over_unread_paths_bounds_only_what_it_answered_for() {
        let ctx = ctx_at(std::path::Path::new("/"));
        let blocked = vec![dir("src/blocked"), file("src/b.rs")];
        let bound = index_holes_bound(&ctx, &blocked, &[Language::Rust]);
        assert!(matches!(
            bound.as_slice(),
            [LowerBound::IndexBuiltOverUnreadPaths { paths, .. }]
                if paths == &["src/blocked".to_string(), "src/b.rs".to_string()]
        ));
        assert!(index_holes_bound(&ctx, &[], &[Language::Rust]).is_empty());
        assert!(
            index_holes_bound(&ctx, &blocked, &[]).is_empty(),
            "an answer that looked every language up live rests on no claim of the index's"
        );
    }

    /// A path names its own language, and the index derives a file's language
    /// from the same name — so a build turned away from Python files left no
    /// Rust row missing, and saying otherwise sends an agent to rebuild over a
    /// hole that was never in its way. A path that names no language (a
    /// directory, or a file without an extension) could hold any of them, and
    /// one of those puts every language back in doubt.
    /// A FILE's name settles its language, because the index derives a file's
    /// language from the same name. A directory's name settles nothing, and
    /// nothing can re-derive the difference later — the path is unreadable
    /// then too — which is why the walk records which it saw. Read off the
    /// name alone, a directory called `generated.py` would be taken for Python
    /// and a Rust answer would go unqualified.
    #[test]
    fn a_hole_bounds_only_the_languages_its_paths_could_hold() {
        let ctx = ctx_at(std::path::Path::new("/"));
        assert!(
            index_holes_bound(&ctx, &[file("src/a.py")], &[Language::Rust]).is_empty(),
            "a Python file cannot be a Rust answer's shortfall"
        );
        assert_eq!(
            index_holes_bound(&ctx, &[file("src/a.py")], &[Language::Python]).len(),
            1,
            "it is exactly the Python answer's shortfall"
        );
        assert!(
            index_holes_bound(&ctx, &[file("src/notes")], &[Language::Rust]).is_empty(),
            "a file whose name names no language has no symbol row to be missing"
        );
        assert_eq!(
            index_holes_bound(&ctx, &[dir("src/generated.py")], &[Language::Rust]).len(),
            1,
            "a directory could hold anything, whatever it is called"
        );
        assert_eq!(
            index_holes_bound(
                &ctx,
                &[file("src/a.py"), dir("src/blocked")],
                &[Language::Rust]
            )
            .len(),
            1,
            "one unattributable path is enough"
        );
    }

    /// The cap drops whole entries. A remedy that outlives the sentence
    /// explaining it is a command an agent runs against a fact it was never
    /// told: a rebuild prescribed under two hints that both say the tree
    /// cannot be read.
    #[test]
    fn a_cap_never_leaves_a_remedy_without_its_fact() {
        let bounds = vec![
            LowerBound::ScanCouldNotReadPaths(vec!["src/blocked".to_string()]),
            LowerBound::IndexBuiltOverUnreadPaths {
                paths: vec!["src/blocked".to_string()],
                repairable: false,
            },
        ];
        let wildcard = [(
            "Wildcards are matched against the index alone".to_string(),
            "symora search index build".to_string(),
        )];
        let section = with_coverage_disclosure(
            Section::with_total(Vec::<()>::new(), 0),
            &[],
            rerun("zzz*"),
            DisclosureRoute::IndexConsulted,
            &bounds,
            &wildcard,
        );

        assert_eq!(section.hints.len(), ADVICE_LIMIT, "{:?}", section.hints);
        assert!(
            section.next_commands.is_empty(),
            "the wildcard's fact did not fit, so neither does its remedy: {:?}",
            section.next_commands
        );
        assert!(section.incomplete);

        // With room for it, the pair arrives whole.
        let section = with_coverage_disclosure(
            Section::with_total(Vec::<()>::new(), 0),
            &[],
            rerun("zzz*"),
            DisclosureRoute::IndexConsulted,
            &bounds[..1],
            &wildcard,
        );
        assert_eq!(section.hints.len(), 2);
        assert_eq!(
            section.next_commands,
            vec!["symora search index build".to_string()]
        );
    }

    /// A rebuild reaches a path only if something can read it now, so whether
    /// `--force` is worth offering is a question about the tree — asked of the
    /// tree, and not inferred from what else the same command happened to
    /// walk. The fact is stated either way; only the command that cannot act
    /// on it is withheld.
    #[test]
    fn a_remedy_the_tree_has_disproved_is_not_offered() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir(root.join("blocked")).unwrap();
        std::fs::write(root.join("blocked/a.rs"), "fn a() {}\n").unwrap();
        std::fs::create_dir(root.join("open")).unwrap();
        std::fs::set_permissions(root.join("blocked"), std::fs::Permissions::from_mode(0o000))
            .unwrap();

        // Probed against the tree, never read off the value under test: a
        // guard that consults the answer takes a defect for the environment.
        let mode_bites = std::fs::read_dir(root.join("blocked")).is_err();

        let ctx = ctx_at(root);
        let dir_at = |name: &str| UnreadPath {
            path: root.join(name).display().to_string(),
            is_file: false,
        };
        let commands = |unread: &[UnreadPath]| {
            index_holes_bound(&ctx, unread, &[Language::Rust])
                .iter()
                .filter_map(LowerBound::next_command)
                .collect::<Vec<_>>()
        };

        let over_a_blocked_path = commands(&[dir_at("blocked")]);
        let over_a_readable_path = commands(&[dir_at("open")]);
        let over_a_vanished_path = commands(&[dir_at("gone")]);
        let over_both = commands(&[dir_at("blocked"), dir_at("open")]);
        std::fs::set_permissions(root.join("blocked"), std::fs::Permissions::from_mode(0o755))
            .unwrap();

        assert_eq!(
            over_a_readable_path,
            vec!["symora search index build --force".to_string()],
            "the hole is reachable now, so a rebuild clears it"
        );
        assert_eq!(
            over_a_vanished_path,
            vec!["symora search index build --force".to_string()],
            "a path that is gone leaves the next build nothing to miss"
        );
        if mode_bites {
            assert!(
                over_a_blocked_path.is_empty(),
                "a rebuild has no more way in than this probe did"
            );
            assert_eq!(
                over_both.len(),
                1,
                "one reachable hole is worth a rebuild even beside one that is not"
            );
        }

        // The fact is stated whether or not the remedy is.
        let bound = index_holes_bound(&ctx, &[dir_at("open")], &[Language::Rust]);
        assert!(bound[0].hint().contains("could not be read"));
    }

    #[test]
    fn coverage_reason_classifies_method_not_found_as_unsupported() {
        // A server that does not implement workspace/symbol returns -32601 —
        // permanent, so it must read as unsupported, not a retryable failure.
        let reason = |err| CoverageReason::of(&err).as_str();
        assert_eq!(
            reason(LspError::ServerError {
                code: -32601,
                message: "method not found".to_string(),
            }),
            "unsupported"
        );
        assert_eq!(reason(LspError::timeout("slow".to_string())), "timed_out");
        assert_eq!(
            reason(LspError::ServerNotInstalled {
                name: "x".to_string(),
                searched: Vec::new(),
                install_hint: "y".to_string(),
            }),
            "server_not_installed"
        );
        // Any other server error stays the generic catch-all.
        assert_eq!(
            reason(LspError::ServerError {
                code: -32603,
                message: "internal".to_string(),
            }),
            "unavailable"
        );
    }
}
