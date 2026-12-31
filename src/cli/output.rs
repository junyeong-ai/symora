use std::path::{Path, PathBuf};
use std::sync::Arc;

use clap::ValueEnum;
use serde::Serialize;

use super::errors::OutputError;
use super::response::Cutting;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
#[clap(rename_all = "lowercase")]
pub enum OutputFormat {
    /// Indented JSON.
    Pretty,
    /// JSON without indentation, a field or list item to a line.
    Compact,
}

impl OutputFormat {
    /// The JSON written where no format is requested: indented for a person
    /// at a terminal, and an item to a line for an agent, which reads a pipe
    /// through `head`, `cut` and `rg` as often as through a parser.
    fn for_stdout() -> Self {
        use std::io::IsTerminal;

        if std::io::stdout().is_terminal() {
            Self::Pretty
        } else {
            Self::Compact
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct OutputOptions {
    /// The JSON format asked for, if one was.
    pub format: Option<OutputFormat>,
    pub quiet: bool,
}

/// How a response becomes what is written.
type Render<'a> = &'a dyn Fn(&OutputContext, &serde_json::Value) -> String;

/// Where a formatted response is written: stdout, or a buffer a test reads.
pub trait OutputSink: Send + Sync {
    fn write_line(&self, line: &str);
}

pub struct StdoutSink;

impl OutputSink for StdoutSink {
    fn write_line(&self, line: &str) {
        println!("{line}");
    }
}

#[cfg(test)]
#[derive(Default, Clone)]
pub struct BufferedSink {
    lines: Arc<std::sync::Mutex<Vec<String>>>,
}

#[cfg(test)]
impl BufferedSink {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.lines.lock().expect("buffered sink poisoned"))
    }
}

#[cfg(test)]
impl OutputSink for BufferedSink {
    fn write_line(&self, line: &str) {
        self.lines
            .lock()
            .expect("buffered sink poisoned")
            .push(line.to_string());
    }
}

#[derive(Clone)]
pub struct OutputContext {
    root: PathBuf,
    options: OutputOptions,
    sink: Arc<dyn OutputSink>,
    /// Best-effort response size target used in `print_success`; 0 = off.
    /// Constructors leave it off — `App` is the single application point,
    /// above the daemon/direct mode boundary, so every surface agrees.
    max_response_chars: usize,
    /// Set once a handler reports a handled failure via `print_error`, which
    /// decides the process exit code. Clones share it, so a failure reported
    /// through any of them counts.
    errored: Arc<std::sync::atomic::AtomicBool>,
    /// Whole-config load failures captured once at `App` init (a malformed
    /// `.symora/config.toml` that `App` fell back from to defaults). Surfaced as
    /// a top-level `config_errors` array on whatever command the user actually
    /// ran — omitted when empty, so the common case is untouched — instead of
    /// the failure being visible only if they think to run `doctor`. Set above
    /// the daemon/direct mode boundary, so both modes disclose identically.
    config_errors: Vec<String>,
}

impl std::fmt::Debug for OutputContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OutputContext")
            .field("root", &self.root)
            .field("options", &self.options)
            .field("sink", &"<dyn OutputSink>")
            .field("max_response_chars", &self.max_response_chars)
            .field("errored", &self.errored())
            .finish()
    }
}

impl OutputContext {
    pub fn new(root: PathBuf, options: OutputOptions) -> Self {
        Self {
            root,
            options,
            sink: Arc::new(StdoutSink),
            max_response_chars: 0,
            errored: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            config_errors: Vec::new(),
        }
    }

    #[cfg(test)]
    pub fn with_sink(root: PathBuf, options: OutputOptions, sink: Arc<dyn OutputSink>) -> Self {
        Self {
            root,
            options,
            sink,
            max_response_chars: 0,
            errored: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            config_errors: Vec::new(),
        }
    }

    /// Carry whole-config load failures so every command discloses them. Set
    /// once by `App` at init; empty in the common (clean-config) case.
    pub fn with_config_errors(mut self, config_errors: Vec<String>) -> Self {
        self.config_errors = config_errors;
        self
    }

    pub fn with_max_response_chars(mut self, max_chars: usize) -> Self {
        self.max_response_chars = max_chars;
        self
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn relative_path(&self, path: &Path) -> String {
        path.strip_prefix(&self.root)
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| path.display().to_string())
    }

    pub fn format_path(path: &Path, root: &Path) -> String {
        path.strip_prefix(root)
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| path.display().to_string())
    }

    pub fn print_success<T: Serialize>(&self, data: T) {
        self.print_cut(data, &Cutting::default());
    }

    /// `print_success` for a response that carries source bodies at
    /// `body_paths`, and items whose own lists `relist` says how to list
    /// whole where the size target cuts them.
    pub fn print_source<T: Serialize>(&self, data: T, body_paths: &[String], relist: Option<&str>) {
        let cutting = Cutting {
            relist,
            ..Cutting::default()
        };
        self.print_response(data, body_paths, &cutting, &Self::json);
    }

    /// `print_source` for a symbol list whose reader asked for the source
    /// itself: as text ([`source_text`](super::source_text)), unless a JSON
    /// format was asked for.
    pub fn print_declarations<T: Serialize>(
        &self,
        data: T,
        body_paths: &[String],
        relist: Option<&str>,
    ) {
        let render: Render = match self.options.format {
            None => &|_, response| super::source_text::render(response),
            Some(_) => &Self::json,
        };
        let cutting = Cutting {
            relist,
            ..Cutting::default()
        };
        self.print_response(data, body_paths, &cutting, render);
    }

    /// `print_success` for a response the size target cuts by a policy of its
    /// own.
    pub fn print_cut<T: Serialize>(&self, data: T, cutting: &Cutting) {
        self.print_response(data, &[], cutting, &Self::json);
    }

    fn print_response<T: Serialize>(
        &self,
        data: T,
        body_paths: &[String],
        cutting: &Cutting,
        render: Render,
    ) {
        if self.options.quiet {
            return;
        }
        let mut response = match serde_json::to_value(data) {
            Ok(v) => v,
            Err(e) => {
                tracing::error!("Failed to serialize response data: {e}");
                serde_json::json!({})
            }
        };
        // Add disclosure before fitting so it counts toward the emitted size.
        // Source bodies and Section items may be omitted; configuration
        // failures remain visible in the fixed response envelope.
        self.inject_config_errors(&mut response);
        if self.max_response_chars > 0 {
            // Measure compact JSON so its display format does not change the
            // items; text is measured as itself.
            let compact = Self {
                options: OutputOptions {
                    format: Some(OutputFormat::Compact),
                    ..self.options
                },
                ..self.clone()
            };
            let measure =
                |value: &serde_json::Value| -> usize { render(&compact, value).chars().count() };
            crate::cli::response::fit_source_bodies(
                &mut response,
                body_paths,
                self.max_response_chars,
                &measure,
            );
            if crate::cli::response::fit_to_char_budget(
                &mut response,
                self.max_response_chars,
                cutting,
                &measure,
            ) {
                tracing::debug!("response fitted to output.max_response_chars");
            }
        }
        crate::cli::response::order_items_last(&mut response);
        self.sink.write_line(&render(self, &response));
    }

    pub fn print_error<E: Into<OutputError>>(&self, error: E) {
        let err: OutputError = error.into();
        // Categorical: the flag is keyed on the print_error path itself, never
        // on inspecting emitted JSON. A successful command that reports
        // diagnostics or an embedded `Section` error as DATA (via
        // print_success) is not a command failure and leaves this false.
        self.errored
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let mut response = serde_json::json!({ "error": err });
        self.inject_config_errors(&mut response);
        self.sink.write_line(&self.json(&response));
    }

    /// Surface captured whole-config load failures as a top-level
    /// `config_errors` array, first in the response because it qualifies all
    /// of it. Injected only when there are failures and the command did not
    /// already emit its own `config_errors` (doctor / config show own that
    /// key), so it never clobbers a command's report and stays absent in the
    /// clean-config common case.
    fn inject_config_errors(&self, response: &mut serde_json::Value) {
        if self.config_errors.is_empty() {
            return;
        }
        if let Some(obj) = response.as_object_mut()
            && !obj.contains_key("config_errors")
        {
            obj.shift_insert(
                0,
                "config_errors".to_string(),
                serde_json::json!(self.config_errors),
            );
        }
    }
}

impl OutputContext {
    /// True once any handler reported a handled failure via `print_error`.
    /// The single predicate behind the process exit code.
    pub fn errored(&self) -> bool {
        self.errored.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn json(&self, value: &serde_json::Value) -> String {
        match self.options.format.unwrap_or_else(OutputFormat::for_stdout) {
            OutputFormat::Pretty => {
                serde_json::to_string_pretty(value).expect("a JSON value serializes")
            }
            OutputFormat::Compact => by_line(value),
        }
    }
}

/// JSON with each field of the response, each object in an array, however
/// deeply nested, and each hint and suggested command starting a line, so a
/// line tool keeps or drops a whole item. The strings and numbers of any other
/// array share its line: a list of paths would otherwise push the items after
/// it out of a reader's `head`.
fn by_line(response: &serde_json::Value) -> String {
    fn write(value: &serde_json::Value, field: &str, outermost: bool, out: &mut String) {
        match value {
            serde_json::Value::Object(fields) => {
                out.push('{');
                for (index, (field, value)) in fields.iter().enumerate() {
                    if index > 0 {
                        out.push_str(if outermost { ",\n" } else { "," });
                    }
                    out.push_str(&leaf(&field.as_str().into()));
                    out.push(':');
                    write(value, field, false, out);
                }
                out.push('}');
            }
            serde_json::Value::Array(items) => {
                out.push('[');
                for (index, item) in items.iter().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    if item.is_object() || matches!(field, "hints" | "next_commands") {
                        out.push('\n');
                    }
                    write(item, "", false, out);
                }
                out.push(']');
            }
            _ => out.push_str(&leaf(value)),
        }
    }
    fn leaf(value: &serde_json::Value) -> String {
        serde_json::to_string(value).expect("a JSON value serializes")
    }
    let mut out = String::new();
    write(response, "", true, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_path_strips_root_prefix() {
        let ctx = OutputContext::new(PathBuf::from("/project"), OutputOptions::default());
        assert_eq!(
            ctx.relative_path(Path::new("/project/src/main.rs")),
            "src/main.rs"
        );
        assert_eq!(
            ctx.relative_path(Path::new("/other/file.rs")),
            "/other/file.rs"
        );
    }

    /// A reader that sees only the head of a response keeps what qualifies
    /// it: configuration failures lead, and a section's items follow every
    /// marker, the size fitter's own included.
    #[test]
    fn qualifiers_precede_the_items_they_qualify() {
        let buf = BufferedSink::new();
        let ctx = OutputContext::with_sink(
            PathBuf::from("/project"),
            OutputOptions {
                format: Some(OutputFormat::Compact),
                ..Default::default()
            },
            Arc::new(buf.clone()),
        )
        .with_config_errors(vec!["bad key".to_string()])
        .with_max_response_chars(300);
        let items: Vec<String> = (0..40).map(|i| format!("item-{i}")).collect();
        ctx.print_success(serde_json::json!({
            "count": 40,
            "showing": 40,
            "items": items,
            "indexing": "unconfirmed",
            "nested": { "count": 0, "showing": 0, "items": [], "hints": ["h"] },
        }));
        let captured = buf.take();
        let response: serde_json::Value = serde_json::from_str(&captured[0]).unwrap();
        let keys = |value: &serde_json::Value| -> Vec<String> {
            value.as_object().unwrap().keys().cloned().collect()
        };
        let top = keys(&response);
        assert_eq!(top.first().map(String::as_str), Some("config_errors"));
        assert_eq!(top.last().map(String::as_str), Some("items"));
        assert_eq!(response["truncated"], true, "{response}");
        assert_eq!(
            keys(&response["nested"]).last().map(String::as_str),
            Some("items")
        );
    }

    /// A line tool keeps whole items: each field, object and hint starts a
    /// line, a list of paths shares one, and the lines are the same JSON.
    #[test]
    fn an_item_is_written_to_a_line() {
        let response = serde_json::json!({
            "count": 2,
            "hints": ["first", "second"],
            "files": { "count": 2, "showing": 2, "items": ["a.py", "b.py"] },
            "changes": { "count": 2, "showing": 2, "items": [
                { "name": "x", "callers": { "count": 1, "items": [{ "name": "a\nb" }] } },
                { "name": "y" },
            ] },
        });
        let written = by_line(&response);
        assert_eq!(
            written.lines().collect::<Vec<_>>(),
            [
                r#"{"count":2,"#,
                r#""hints":["#,
                r#""first","#,
                r#""second"],"#,
                r#""files":{"count":2,"showing":2,"items":["a.py","b.py"]},"#,
                r#""changes":{"count":2,"showing":2,"items":["#,
                r#"{"name":"x","callers":{"count":1,"items":["#,
                r#"{"name":"a\nb"}]}},"#,
                r#"{"name":"y"}]}}"#,
            ]
        );
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&written).unwrap(),
            response
        );
    }

    #[test]
    fn buffered_sink_captures_print_success() {
        let buf = BufferedSink::new();
        let ctx = OutputContext::with_sink(
            PathBuf::from("/project"),
            OutputOptions {
                format: Some(OutputFormat::Compact),
                ..Default::default()
            },
            Arc::new(buf.clone()),
        );
        ctx.print_success(serde_json::json!({ "ok": true }));
        let captured = buf.take();
        assert_eq!(captured, vec![r#"{"ok":true}"#.to_string()]);
    }

    #[test]
    fn buffered_sink_captures_structured_error() {
        let buf = BufferedSink::new();
        let ctx = OutputContext::with_sink(
            PathBuf::from("/project"),
            OutputOptions {
                format: Some(OutputFormat::Compact),
                ..Default::default()
            },
            Arc::new(buf.clone()),
        );
        ctx.print_error(OutputError::not_found("missing"));
        let captured = buf.take();
        assert_eq!(captured.len(), 1);
        assert!(captured[0].contains("not_found"));
        assert!(captured[0].contains("missing"));
    }

    #[test]
    fn config_load_errors_surface_on_every_command_but_omit_when_clean() {
        // Clean config: no field, so the common case forces no defensive parse.
        let clean = OutputContext::new(PathBuf::from("/project"), OutputOptions::default());
        let mut v = serde_json::json!({ "count": 0 });
        clean.inject_config_errors(&mut v);
        assert!(v.get("config_errors").is_none());

        // A captured load failure surfaces on an arbitrary command's output...
        let buf = BufferedSink::new();
        let ctx = OutputContext::with_sink(
            PathBuf::from("/project"),
            OutputOptions {
                format: Some(OutputFormat::Compact),
                ..Default::default()
            },
            Arc::new(buf.clone()),
        )
        .with_config_errors(vec!["invalid TOML at line 3".to_string()]);
        ctx.print_success(serde_json::json!({ "count": 0, "items": [] }));
        let out = buf.take();
        assert!(out[0].contains(r#""config_errors":["invalid TOML at line 3"]"#));

        // ...and on a failing command's error envelope too.
        ctx.print_error(OutputError::not_found("x"));
        let out = buf.take();
        assert!(out[0].contains("config_errors"));
        assert!(out[0].contains("\"error\""));
    }

    #[test]
    fn config_errors_never_clobber_a_command_that_owns_the_key() {
        // doctor / config show emit their own config_errors; the output layer
        // must not overwrite them with the startup-load set.
        let ctx = OutputContext::new(PathBuf::from("/project"), OutputOptions::default())
            .with_config_errors(vec!["startup load failed".to_string()]);
        let mut v = serde_json::json!({ "config_errors": ["stanza rejected"] });
        ctx.inject_config_errors(&mut v);
        assert_eq!(v["config_errors"], serde_json::json!(["stanza rejected"]));
    }

    #[test]
    fn quiet_mode_suppresses_success() {
        let buf = BufferedSink::new();
        let ctx = OutputContext::with_sink(
            PathBuf::from("/project"),
            OutputOptions {
                quiet: true,
                ..Default::default()
            },
            Arc::new(buf.clone()),
        );
        ctx.print_success(serde_json::json!({ "ok": true }));
        assert!(buf.take().is_empty());
    }

    // The failure flag is the single predicate behind the exit code. It is
    // keyed on the print_error path, never on output content.

    #[test]
    fn print_error_sets_errored_print_success_does_not() {
        let ctx = OutputContext::new(PathBuf::from("/project"), OutputOptions::default());
        assert!(!ctx.errored());
        ctx.print_success(serde_json::json!({ "ok": true }));
        assert!(!ctx.errored(), "a successful response is not a failure");
        ctx.print_error(OutputError::not_found("missing".to_string()));
        assert!(ctx.errored());
    }

    #[test]
    fn quiet_mode_still_records_and_emits_errors() {
        // --quiet is "errors only": it suppresses success bodies but an error
        // is still emitted AND still flips the flag (so CI gets exit 2).
        let buf = BufferedSink::new();
        let ctx = OutputContext::with_sink(
            PathBuf::from("/project"),
            OutputOptions {
                quiet: true,
                ..Default::default()
            },
            Arc::new(buf.clone()),
        );
        ctx.print_error(OutputError::not_found("missing".to_string()));
        assert!(ctx.errored());
        assert!(!buf.take().is_empty(), "errors are shown under --quiet");
    }
}
