//! What a response says about its own shortfalls.
//!
//! A list answer is rarely the whole truth: a path the walk could not read, a
//! budget that ran out, a language whose server never answered. Each is a fact
//! about the answer plus, where one exists, a command that acts on it, and the
//! two halves are one decision, which is why they are produced together here
//! rather than assembled per command.
//!
//! The vocabulary divides along two axes that must not be folded together:
//! [`LowerBound`] says the answer does not hold everything ITS SOURCES held,
//! and [`Uncovered`] says a LANGUAGE is missing from its domain.

use std::path::{Path, PathBuf};

use super::{CoverageGap, Section, SymbolSource};
use crate::cli::OutputContext;
use crate::cli::utils::shell_arg;
use crate::error::LspError;
use crate::models::symbol::{Language, SymbolKind};

/// Why a language is missing from an answer, as a stable marker an agent
/// branches on: install a server, retry a timeout, narrow with `--lang`.
/// The wire spelling is the published contract; the enum keeps the set closed
/// so every surface of a disclosure dispatches on the same values instead of
/// comparing strings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CoverageReason {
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
    /// site-packages, so every import of it resolves to that copy and the
    /// answer's cross-file part is a lower bound
    /// ([`crate::cli::python_members`]). No retry clears it; building the
    /// tree's own environment does.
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
        }
    }

    /// A server was there and its lookup did not come back.
    fn lookup_failed(&self) -> bool {
        matches!(
            self.reason,
            CoverageReason::Unavailable | CoverageReason::TimedOut
        )
    }

    fn hint(&self, source: SearchSource) -> String {
        let lang = self.language.lsp_id();
        let why = match (self.reason, &self.message) {
            (CoverageReason::NotSearched, _) => {
                return format!(
                    "This result is not authoritative for {lang}: enough matches came from other \
                     languages, so it was never searched — narrow the query with --lang {lang}"
                );
            }
            (CoverageReason::NotConsulted, _) => {
                ": --deterministic asked no language server".to_string()
            }
            (_, Some(message)) => format!(": {message}"),
            (reason, None) => format!(" ({})", reason.as_str()),
        };
        match source {
            SearchSource::Files => format!(
                "This result is not authoritative for {lang}: files spell the query, and only its \
                 language server lists what they declare{why}"
            ),
            SearchSource::Servers => format!(
                "This result is not authoritative for {lang}: its workspace symbol lookup \
                 failed{why}"
            ),
        }
    }

    /// The commands that act on the gap: ask for the language nobody reached,
    /// ask the source that can answer without what failed, and look at the
    /// server that failed.
    fn next_commands(&self, rerun: SymbolRerun<'_>, source: SearchSource) -> Vec<String> {
        let lang = self.language.lsp_id();
        match (self.reason, source) {
            (CoverageReason::NotSearched, _) => vec![rerun.command(Some(lang), source)],
            (CoverageReason::NotConsulted, SearchSource::Files) => {
                vec![rerun.command(Some(lang), SearchSource::Files)]
            }
            (CoverageReason::NotConsulted, SearchSource::Servers) => {
                vec![rerun.command(rerun.language, SearchSource::Files)]
            }
            (_, SearchSource::Files) => vec![format!("symora doctor {lang}")],
            (_, SearchSource::Servers) => vec![
                rerun.command(rerun.language, SearchSource::Files),
                format!("symora doctor {lang}"),
            ],
        }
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

/// What a symbol search answers from, which decides how a gap in it is worded
/// and what fills it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchSource {
    /// The project's files, read as they are now.
    Files,
    /// The language servers' own workspace search (`--workspace-symbols`).
    Servers,
}

/// The languages an answer cannot vouch for: their lookup failed, or the
/// search never reached them. Sorted by language id for deterministic output.
pub fn coverage_shortfall(
    failures: &[(Language, LspError)],
    skipped: &[Language],
) -> Vec<Uncovered> {
    let mut gaps: Vec<Uncovered> = failures
        .iter()
        .map(|(language, err)| Uncovered::failed(*language, err))
        .chain(skipped.iter().map(|language| Uncovered {
            language: *language,
            reason: CoverageReason::NotSearched,
            message: None,
        }))
        .collect();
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
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LowerBound {
    /// The scan could not read these paths: a file it could not open, a
    /// directory it could not enter, or one whose read failed partway. Named
    /// rather than counted, since a count tells a reader the answer is short
    /// and gives them nowhere to look, and no command can fix a permission it
    /// cannot point at.
    ScanCouldNotReadPaths(Vec<String>),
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
    WalkTimedOut { secs: u64 },
    /// The same budget ran out before a search had read every file.
    SourceSearchTimedOut { secs: u64 },
    /// A language server answered these languages for the whole workspace and
    /// the answer was confined to the requested paths afterwards, so matches
    /// inside them that a capped answer held back are not counted.
    LiveAnswerNarrowed { languages: Vec<Language> },
}

/// How a `diff-impact` that a cap or budget cut short asks for less at a
/// time: the same analysis, over fewer of the files the diff changes.
pub const DIFF_IN_PARTS: &str = "measure the diff a part at a time with --path";

impl LowerBound {
    pub fn hint(&self) -> String {
        match self {
            Self::ScanCouldNotReadPaths(paths) => format!(
                "{} path(s) could not be read while scanning the tree ({}), so anything they hold \
                 is absent from the answer and the count is a lower bound",
                paths.len(),
                name_some(paths)
            ),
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
                "The search budget (lsp.timeout_secs = {secs}) ran out before every file was \
                 read, so the count is a lower bound; narrow the search with --path or --lang"
            ),
            Self::WalkTimedOut { secs } => format!(
                "The language-server budget (lsp.timeout_secs = {secs}) ran out before every \
                 hop of the call graph was answered, so the hops failed_hops marks hold none and \
                 the counts are a lower bound; raise timeout_secs under [lsp] in \
                 .symora/config.toml to walk them"
            ),
            Self::LiveAnswerNarrowed { languages } => format!(
                "The language server answered {} for the whole workspace and the answer was \
                 confined to --path afterwards, so matches a capped answer held back are not \
                 counted; without --workspace-symbols the search reads the files under --path \
                 itself",
                languages
                    .iter()
                    .map(|language| language.lsp_id())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }
    }
}

/// The symbol search a disclosure's follow-ups re-run: the same query, in the
/// same language and kind, over the same paths, attaching the same source. A
/// remedy changes only what it is about.
#[derive(Clone, Copy)]
pub struct SymbolRerun<'a> {
    pub query: &'a str,
    pub language: Option<&'a str>,
    pub kind: Option<SymbolKind>,
    pub within: &'a [PathBuf],
    pub source: SymbolSource,
}

impl SymbolRerun<'_> {
    fn command(&self, language: Option<&str>, source: SearchSource) -> String {
        let language = language
            .map(|language| format!(" --lang={}", shell_arg(language)))
            .unwrap_or_default();
        let kind = self
            .kind
            .map(|kind| format!(" --kind={}", shell_arg(kind.as_str())))
            .unwrap_or_default();
        let servers = match source {
            SearchSource::Files => "",
            SearchSource::Servers => " --workspace-symbols",
        };
        format!(
            "symora search symbols{language}{kind}{}{servers}{} -- {}",
            path_flags(self.within),
            self.source.flag(),
            shell_arg(self.query)
        )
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

/// Lead a symbol search's advice with what its answer could not see, so a gap
/// reaches `coverage_gaps` and the prose from the same value and neither can
/// name a language the other does not. The structured field carries every gap;
/// the prose carries as many as [`ADVICE_LIMIT`] allows, a count that is a
/// lower bound first, then the languages missing, a server that failed ahead
/// of one that is not there.
///
/// Advice is cut as (fact, remedies) entries rather than as two lists, which
/// keeps a command from outliving the fact that motivates it.
pub fn with_coverage_disclosure<T>(
    section: Section<T>,
    shortfall: &[Uncovered],
    rerun: SymbolRerun<'_>,
    source: SearchSource,
    lower_bounds: &[LowerBound],
) -> Section<T> {
    if shortfall.is_empty() && lower_bounds.is_empty() {
        return section;
    }
    let mut gaps: Vec<&Uncovered> = shortfall.iter().collect();
    gaps.sort_by_key(|gap| !gap.lookup_failed());
    let advice: Vec<(String, Vec<String>)> = lower_bounds
        .iter()
        .map(|bound| (bound.hint(), Vec::new()))
        .chain(
            gaps.into_iter()
                .map(|gap| (gap.hint(source), gap.next_commands(rerun, source))),
        )
        .take(ADVICE_LIMIT)
        .collect();
    let (mut hints, remedies): (Vec<String>, Vec<Vec<String>>) = advice.into_iter().unzip();
    let mut commands: Vec<String> = remedies.into_iter().flatten().collect();
    // The section's own are not a pair — its hints steer the query and its
    // commands follow the results — so they fill whatever room is left.
    hints.extend(section.hints.iter().cloned());
    commands.extend(section.next_commands.iter().cloned());
    // Two facts can share a remedy; it is offered once, in its first place.
    let mut offered = std::collections::HashSet::new();
    commands.retain(|command| offered.insert(command.clone()));
    hints.truncate(ADVICE_LIMIT);
    commands.truncate(ADVICE_LIMIT);
    let section = section.with_hints(hints).with_next_commands(commands);
    // Raised, never cleared: nothing here knows why a caller marked a count
    // short for a reason that is not a bound.
    match lower_bounds.is_empty() {
        true => section,
        false => section.with_incomplete(true),
    }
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

    fn not_installed(name: &str) -> LspError {
        LspError::ServerNotInstalled {
            name: name.to_string(),
            searched: Vec::new(),
            install_hint: "npm".to_string(),
        }
    }

    fn disclosed(
        shortfall: &[Uncovered],
        source: SearchSource,
        bounds: &[LowerBound],
    ) -> Section<()> {
        with_coverage_disclosure(
            Section::with_total(Vec::new(), 0),
            shortfall,
            rerun("alpha"),
            source,
            bounds,
        )
    }

    /// A server that is installed and fails is the gap to read first, in its
    /// own words: languages with no server at all sort ahead of it by name,
    /// and would otherwise fill the hints and pick the remedy.
    #[test]
    fn a_failed_server_leads_the_disclosure_and_says_why() {
        let failures = [
            (Language::Css, not_installed("css")),
            (Language::Html, not_installed("html")),
            (
                Language::JavaScript,
                LspError::ServerStart(
                    "javascript language server: no valid installation\n  at stack".to_string(),
                ),
            ),
        ];
        let shortfall = coverage_shortfall(&failures, &[]);
        let gaps: Vec<CoverageGap> = shortfall.iter().map(CoverageGap::from).collect();
        assert_eq!(
            gaps.iter().map(|g| g.language.as_str()).collect::<Vec<_>>(),
            ["css", "html", "javascript"],
            "the structured list keeps its order"
        );
        assert_eq!(gaps[0].message, None);
        assert_eq!(
            gaps[2].message.as_deref(),
            Some("Failed to start server: javascript language server: no valid installation")
        );

        let section = disclosed(&shortfall, SearchSource::Files, &[]);
        assert!(
            section.hints[0].contains("javascript")
                && section.hints[0].contains("no valid installation"),
            "{:?}",
            section.hints
        );
        assert_eq!(section.next_commands[0], "symora doctor javascript");
        assert!(!section.incomplete, "a language gap is not a lower bound");
    }

    /// A gap's first command reaches what the search did not: the language it
    /// stopped before, or the source that needs no server.
    #[test]
    fn a_gap_is_followed_by_the_search_that_fills_it() {
        let first = |shortfall: &[Uncovered], source| {
            let command = disclosed(shortfall, source, &[]).next_commands[0].clone();
            crate::cli::assert_named_commands_parse(&format!("run: {command}"));
            command
        };
        assert_eq!(
            first(
                &coverage_shortfall(&[], &[Language::Rust]),
                SearchSource::Servers
            ),
            "symora search symbols --lang='rust' --workspace-symbols -- 'alpha'"
        );
        let within = [PathBuf::from("src")];
        let narrowed = SymbolRerun {
            language: Some("go"),
            kind: Some(SymbolKind::Function),
            within: &within,
            source: SymbolSource::Body,
            ..rerun("alpha")
        };
        assert_eq!(
            narrowed.command(narrowed.language, SearchSource::Files),
            "symora search symbols --lang='go' --kind='function' --path='src' --body -- 'alpha'"
        );
        let confined = coverage_shortfall(&[(Language::Yaml, LspError::ServerNotConsulted)], &[]);
        assert_eq!(
            first(&confined, SearchSource::Files),
            "symora search symbols --lang='yaml' -- 'alpha'"
        );
        for shortfall in [
            confined,
            coverage_shortfall(&[(Language::Rust, LspError::timeout("slow"))], &[]),
        ] {
            assert_eq!(
                first(&shortfall, SearchSource::Servers),
                "symora search symbols -- 'alpha'"
            );
        }
    }

    /// A command an agent runs against a fact it was never told is worse than
    /// none, so a fact the cap drops takes its remedies with it.
    #[test]
    fn a_cap_never_leaves_a_remedy_without_its_fact() {
        let bounds = [
            LowerBound::ScanCouldNotReadPaths(vec!["src/blocked".to_string()]),
            LowerBound::SourceSearchTimedOut { secs: 60 },
        ];
        let shortfall = coverage_shortfall(&[(Language::Css, not_installed("css"))], &[]);

        let section = disclosed(&shortfall, SearchSource::Files, &bounds);
        assert_eq!(section.hints.len(), ADVICE_LIMIT, "{:?}", section.hints);
        assert!(
            section.next_commands.is_empty(),
            "{:?}",
            section.next_commands
        );
        assert!(section.incomplete);

        let section = disclosed(&shortfall, SearchSource::Files, &bounds[..1]);
        assert_eq!(section.hints.len(), 2);
        assert_eq!(section.next_commands, ["symora doctor css"]);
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
