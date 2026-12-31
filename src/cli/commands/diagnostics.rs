use std::path::PathBuf;

use anyhow::Result;
use clap::Args;
use serde::Serialize;

use crate::app::App;
use crate::cli::OutputError;
use crate::cli::resolve_project_file;
use crate::cli::response::{DiagnosticOutput, Section};
use crate::models::diagnostic::{DiagnosticSeverity, DiagnosticsStatus};

#[derive(Args, Debug)]
pub struct DiagnosticsArgs {
    /// File path to check
    pub file: PathBuf,

    /// Filter by severity (error, warning, info, hint)
    #[arg(long, short = 's', value_delimiter = ',')]
    pub severity: Option<Vec<String>>,
}

#[derive(Debug, Serialize)]
pub struct DiagnosticsOutput {
    pub file: String,
    /// Present only when the result is *not* authoritative:
    /// `unconfirmed` (server never confirmed analyzing this content) or
    /// `unsupported` (the language's server provides no diagnostics).
    /// Absent means the server confirmed the listed diagnostics.
    #[serde(skip_serializing_if = "DiagnosticsStatus::is_ok")]
    pub status: DiagnosticsStatus,
    /// The diagnostics list, flattened in as the shared list contract.
    #[serde(flatten)]
    pub diagnostics: Section<DiagnosticOutput>,
}

/// Parse and validate the raw severity filter. Unknown values are
/// rejected rather than dropped: a silently dropped term can filter
/// every diagnostic out and make a broken file look clean. Empty
/// segments (a trailing comma) are ignored; a filter made of only empty
/// segments is rejected as a caller error rather than read as "no
/// filter".
fn parse_severity_filter(
    raw: Option<&[String]>,
) -> Result<Option<Vec<DiagnosticSeverity>>, String> {
    let Some(raw) = raw else { return Ok(None) };
    let segments: Vec<&str> = raw
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    if segments.is_empty() {
        return Err(format!(
            "Unknown severity: '{}'. Valid: error, warning, info, hint",
            raw.join(",")
        ));
    }
    segments
        .into_iter()
        .map(str::parse::<DiagnosticSeverity>)
        .collect::<Result<Vec<_>, _>>()
        .map(Some)
}

pub async fn execute(args: DiagnosticsArgs, app: &App) -> Result<()> {
    let ctx = &app.output;

    let abs_file = match resolve_project_file(&args.file, app.root()) {
        Ok(p) => p,
        Err(e) => {
            ctx.print_error(e);
            return Ok(());
        }
    };

    let severity_filter = match parse_severity_filter(args.severity.as_deref()) {
        Ok(filter) => filter,
        Err(message) => {
            ctx.print_error(OutputError::invalid(message));
            return Ok(());
        }
    };

    match app.lsp.diagnostics(&abs_file).await {
        Ok(report) => {
            let status = report.status;
            let diagnostics = report
                .items
                .iter()
                .filter(|d| {
                    severity_filter
                        .as_ref()
                        .is_none_or(|filter| filter.contains(&d.severity))
                })
                .map(|d| DiagnosticOutput::of(d, ctx.root()))
                .collect();
            let response = DiagnosticsOutput {
                file: ctx.relative_path(&abs_file),
                status,
                diagnostics: Section::new(diagnostics),
            };
            ctx.print_success(response);
        }
        Err(e) => ctx.print_error(e),
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn output(status: DiagnosticsStatus) -> serde_json::Value {
        serde_json::to_value(DiagnosticsOutput {
            file: "src/lib.rs".into(),
            status,
            diagnostics: Section::new(vec![]),
        })
        .unwrap()
    }

    /// `status` appears exactly when the result is not authoritative —
    /// an agent that sees no `status` key may trust the list as-is.
    #[test]
    fn status_is_omitted_only_when_confirmed() {
        assert!(output(DiagnosticsStatus::Ok).get("status").is_none());
        assert_eq!(
            output(DiagnosticsStatus::Unconfirmed)["status"],
            "unconfirmed"
        );
        assert_eq!(
            output(DiagnosticsStatus::Unsupported)["status"],
            "unsupported"
        );
    }

    #[test]
    fn diagnostics_output_flattens_the_section_contract() {
        let value = output(DiagnosticsStatus::Ok);
        assert_eq!(value["file"], "src/lib.rs");
        assert_eq!(value["count"], 0);
        assert_eq!(value["showing"], 0);
        assert!(value["items"].is_array());
        assert!(
            value.get("diagnostics").is_none(),
            "section must be flattened, not nested under `diagnostics`"
        );
    }

    #[test]
    fn severity_filter_rejects_unknown_values() {
        let err = parse_severity_filter(Some(&["error".into(), "bogus".into()])).unwrap_err();
        assert!(err.contains("bogus"));
    }

    #[test]
    fn severity_filter_parses_aliases_and_trims() {
        let parsed = parse_severity_filter(Some(&[" warn ".into(), "E".into()]))
            .unwrap()
            .unwrap();
        assert_eq!(
            parsed,
            vec![DiagnosticSeverity::Warning, DiagnosticSeverity::Error]
        );
    }

    /// A trailing comma ("error,") splits into an empty segment — ignored,
    /// not parsed into an unknown-severity error.
    #[test]
    fn severity_filter_ignores_empty_segments() {
        let parsed = parse_severity_filter(Some(&["error".into(), "".into()]))
            .unwrap()
            .unwrap();
        assert_eq!(parsed, vec![DiagnosticSeverity::Error]);
    }

    /// An explicit filter of only empty segments is a caller error, not an
    /// absent filter — silently widening to everything would mask the typo.
    #[test]
    fn severity_filter_rejects_only_empty_segments() {
        let err = parse_severity_filter(Some(&["".into(), " ".into()])).unwrap_err();
        assert!(err.contains("Unknown severity"));
        assert!(err.contains("Valid: error, warning, info, hint"));
    }
}
