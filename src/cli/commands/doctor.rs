use std::path::Path;

use anyhow::Result;
use clap::Args;
use serde::Serialize;

use std::sync::Arc;

use futures::future::join_all;

use crate::app::App;
use crate::cli::OutputError;
use crate::cli::python_members::{Interpreter, MemberGap, PythonMembers};
use crate::cli::response::Section;
use crate::config::LspRuntimeConfig;
use crate::infra::ast::grammar;
use crate::infra::lsp::health::serves_workspace;
use crate::infra::lsp::servers::{self, Platform, ServerSource, check_all_servers};
use crate::models::symbol::Language;
use crate::services::symbols::SymbolExtractor;

#[derive(Args, Debug)]
pub struct DoctorArgs {
    /// Check only specific language
    #[arg(value_name = "LANGUAGE")]
    pub language: Option<String>,
}

#[derive(Serialize)]
struct DoctorOutput {
    platform: String,
    /// Config problems affecting this report: rejected [lsp.servers]
    /// stanzas — non-canonical keys, unknown fields, mistyped values —
    /// (recorded at load, never applied) and/or a whole-config load
    /// failure (the report then reflects builtin defaults).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    config_errors: Vec<String>,
    summary: Summary,
    languages: Vec<LanguageStatus>,
}

#[derive(Serialize)]
struct LanguageStatus {
    language: String,
    server: String,
    /// An executable resolves at the effective command. This is a fact
    /// about the filesystem: a version-manager shim, a wrapper that cannot
    /// launch, and a working server all satisfy it alike.
    installed: bool,
    /// Whether a fresh server completed the LSP handshake. This does not
    /// verify import resolution or workspace indexing completeness.
    serves: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<String>,
    tier: String,
    /// Static build facts, independent of server install state: whether a
    /// compiled-in grammar reads this language's declarations, and whether
    /// `edit pattern` can match in it. Always emitted — `false` is the
    /// load-bearing value.
    symbol_extraction: bool,
    pattern_edit: bool,
    /// Some("config") iff an [lsp.servers] override applies — what the
    /// next server start will use. Omitted for builtin servers; that
    /// absence is how an agent detects an override that did not apply.
    #[serde(skip_serializing_if = "Option::is_none")]
    source: Option<String>,
    /// Effective spawn command; present iff `source` is present.
    #[serde(skip_serializing_if = "Option::is_none")]
    command: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    install: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    python_interpreter: Option<PythonInterpreter>,
    /// The root's uv workspace members whose cross-file answers that
    /// interpreter does not establish here: installed from outside the
    /// project or as a site-packages copy (`member_shadowed`), or every
    /// member where the server is configured with no interpreter that exists
    /// (`member_unresolved`). Omitted where none is.
    #[serde(skip_serializing_if = "Option::is_none")]
    member_gaps: Option<Section<MemberGapOutput>>,
}

#[derive(Serialize)]
struct MemberGapOutput {
    name: String,
    path: String,
    reason: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    installed_from: Option<String>,
}

/// The Python row's member gaps, with the hint naming the cause and the
/// remedy.
fn member_gaps(members: &PythonMembers) -> Option<Section<MemberGapOutput>> {
    let gaps: Vec<&MemberGap> = members.gaps().iter().collect();
    let hint = members.summary_hint(&gaps)?;
    let items = gaps
        .into_iter()
        .map(|gap| MemberGapOutput {
            name: gap.name.clone(),
            path: gap.path.clone(),
            reason: gap.reason.as_str(),
            installed_from: gap
                .installed_from
                .as_ref()
                .map(|from| from.display().to_string()),
        })
        .collect();
    Some(Section::new(items).with_hints(vec![hint]))
}

#[derive(Serialize)]
#[serde(tag = "source", rename_all = "snake_case")]
enum PythonInterpreter {
    Settings { python_path: serde_json::Value },
    ProjectConfiguration { python_path: String },
    ProjectEnvironment { python_path: String },
    ServerDefault,
}

fn python_interpreter(root: &Path, config: &LspRuntimeConfig) -> PythonInterpreter {
    match Interpreter::selected(root, config) {
        Interpreter::Settings(python_path) => PythonInterpreter::Settings { python_path },
        Interpreter::ProjectConfiguration(path) => PythonInterpreter::ProjectConfiguration {
            python_path: path.to_string_lossy().into_owned(),
        },
        Interpreter::ProjectEnvironment(path) => PythonInterpreter::ProjectEnvironment {
            python_path: path.to_string_lossy().into_owned(),
        },
        Interpreter::ServerDefault => PythonInterpreter::ServerDefault,
    }
}

#[derive(Serialize)]
struct Summary {
    total: usize,
    /// Servers verified to serve this workspace — what an agent counts on,
    /// as distinct from how many binaries happen to be present.
    serving: usize,
    missing: usize,
}

pub async fn execute(args: DoctorArgs, app: &App) -> Result<()> {
    let ctx = &app.output;

    // Re-load through the same ConfigService every command uses, so the
    // report reflects on-disk config and can disclose load failures that
    // App::new falls back from silently.
    let (config, config_errors) = match app.config_service.load(false).await {
        Ok(config) => {
            let errors = config.problems();
            (config, errors)
        }
        Err(e) => (
            crate::models::config::SymoraConfig::default(),
            vec![e.to_string()],
        ),
    };
    // Resolved through the same parser every `--lang` uses, so one
    // vocabulary addresses a language across the whole CLI. A substring
    // match reached both too far and not far enough: `java` also answered
    // for javascript, while `ts` answered for nothing.
    let requested = match args.language.as_deref().map(str::parse::<Language>) {
        Some(Ok(language)) => Some(language),
        Some(Err(_)) => {
            ctx.print_error(
                OutputError::invalid(format!(
                    "Unknown language: {}",
                    args.language.unwrap_or_default()
                ))
                .with_hint("Run `symora doctor` with no argument to list every language id."),
            );
            return Ok(());
        }
        None => None,
    };

    // Narrow before probing: a single-language report must not pay for
    // spawning every other language's server.
    let configs = servers::merged(&config.lsp.servers);
    let all_servers: Vec<_> = check_all_servers(configs.clone(), app.root())
        .into_iter()
        .filter(|s| requested.is_none_or(|language| s.language == language))
        .collect();

    // Whether a server serves is settled one way, by the handshake, for
    // every server alike. A version flag is not a substitute: several
    // builtin entries spawn a general-purpose runtime that loads the server
    // from a separately-installed package, and the runtime answers
    // `--version` whether or not that package is there.
    //
    // Handshakes are independent, and a server that never answers costs its
    // whole tier budget — run them together so one unresponsive server
    // delays the report by its own timeout rather than by everyone else's.
    // A server's version probe runs beside its handshake for the same
    // reason, under the same budget.
    let runtime = Arc::new(LspRuntimeConfig::from(&config));
    let probed = join_all(all_servers.iter().map(|server| {
        let runtime = Arc::clone(&runtime);
        let probe = configs[&server.language].clone();
        let root = app.root().to_path_buf();
        async move {
            let Some(launch) = &server.launch else {
                return (false, None);
            };
            let version = tokio::task::spawn_blocking(move || probe.probe_version(&root));
            let serves = serves_workspace(
                server.language,
                launch,
                app.root(),
                runtime,
                server.init_timeout,
            );
            let (serves, version) = tokio::join!(serves, version);
            match version {
                Ok(version) => (serves, version),
                Err(e) => std::panic::resume_unwind(e.into_panic()),
            }
        }
    }))
    .await;

    let languages: Vec<LanguageStatus> = all_servers
        .into_iter()
        .zip(probed)
        .map(|(s, (serves, version))| {
            let overridden = s.source == ServerSource::Config;
            let install = if serves {
                None
            } else if s.installed {
                let outdated = match overridden {
                    true => String::new(),
                    false => format!(", or a release too old to serve: {}", s.install_instruction),
                };
                Some(format!(
                    "`{}` resolves but does not serve this workspace — run it directly to \
                     see why (a version-manager shim that cannot dispatch, a missing \
                     toolchain the server needs{outdated}). A repaired project setting \
                     applies from the next request; a change to the daemon's inherited \
                     environment requires a full `symora daemon restart`",
                    s.command
                ))
            } else if overridden {
                Some(format!(
                    "fix [lsp.servers.{}]: command `{}` not found or not executable — \
                     correct the path or remove the override to fall back to the builtin \
                     server",
                    s.language, s.command
                ))
            } else {
                Some(s.install_instruction.to_string())
            };
            LanguageStatus {
                language: s.language.to_string(),
                server: s.name,
                installed: s.installed,
                serves,
                version,
                tier: s.tier.as_str().to_string(),
                symbol_extraction: SymbolExtractor::is_supported(s.language),
                pattern_edit: grammar(s.language).is_some(),
                source: overridden.then(|| "config".to_string()),
                command: overridden.then_some(s.command),
                install,
                python_interpreter: (s.language == Language::Python)
                    .then(|| python_interpreter(app.root(), &runtime)),
                member_gaps: (s.language == Language::Python)
                    .then(|| member_gaps(&PythonMembers::read(app.root(), &runtime)))
                    .flatten(),
            }
        })
        .collect();

    let serving = languages.iter().filter(|l| l.serves).count();
    let total = languages.len();

    let response = DoctorOutput {
        platform: platform_to_string(Platform::current()),
        summary: Summary {
            total,
            serving,
            missing: total - serving,
        },
        languages,
        config_errors,
    };

    ctx.print_success(response);
    Ok(())
}

fn platform_to_string(platform: Platform) -> String {
    match platform {
        Platform::MacOS => "macos",
        Platform::Linux => "linux",
        Platform::Windows => "windows",
    }
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::symbol::Language;

    /// A language whose grammar states declarations as generic calls or blocks
    /// takes a pattern edit but gives no declarations. The row must say both,
    /// with `false` emitted rather than omitted.
    #[test]
    fn language_rows_always_carry_the_capability_booleans() {
        let language = Language::all()
            .into_iter()
            .find(|language| {
                grammar(*language).is_some() && !SymbolExtractor::is_supported(*language)
            })
            .expect("a grammar with no extraction query");
        let status = LanguageStatus {
            language: language.to_string(),
            server: "any".to_string(),
            installed: false,
            serves: false,
            version: None,
            tier: "fast".to_string(),
            symbol_extraction: SymbolExtractor::is_supported(language),
            pattern_edit: grammar(language).is_some(),
            source: None,
            command: None,
            install: None,
            python_interpreter: None,
            member_gaps: None,
        };
        let value = serde_json::to_value(&status).unwrap();
        assert_eq!(value["symbol_extraction"], false);
        assert_eq!(value["pattern_edit"], true);
    }

    /// A binary resolving and a server working are different facts, and the
    /// row states both: a version-manager shim satisfies the first while
    /// failing the second, and an agent that read only `installed` would
    /// plan a whole session around a language it cannot navigate.
    #[test]
    fn a_resolved_binary_that_does_not_serve_is_reported_as_such() {
        let status = LanguageStatus {
            language: "rust".to_string(),
            server: "rust-analyzer".to_string(),
            installed: true,
            serves: false,
            version: None,
            tier: "fast".to_string(),
            symbol_extraction: true,
            pattern_edit: true,
            source: None,
            command: None,
            install: Some("`rust-analyzer` resolves but does not serve".to_string()),
            python_interpreter: None,
            member_gaps: None,
        };
        let value = serde_json::to_value(&status).unwrap();
        assert_eq!(value["installed"], true);
        assert_eq!(value["serves"], false);
        assert!(value["install"].is_string());
    }

    #[test]
    fn interpreter_report_distinguishes_settings_discovery_and_server_defaults() {
        let root = tempfile::tempdir().unwrap();
        let mut config = LspRuntimeConfig::default();
        let report = |config: &LspRuntimeConfig| {
            serde_json::to_value(python_interpreter(root.path(), config)).unwrap()
        };
        assert_eq!(
            report(&config),
            serde_json::json!({"source": "server_default"})
        );

        let bin = root
            .path()
            .join(".venv")
            .join(if cfg!(windows) { "Scripts" } else { "bin" });
        std::fs::create_dir_all(&bin).unwrap();
        let interpreter = bin.join(if cfg!(windows) {
            "python.exe"
        } else {
            "python"
        });
        std::fs::write(&interpreter, "").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&interpreter, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let discovered = report(&config);
        assert_eq!(discovered["source"], "project_environment");
        assert_eq!(
            Path::new(discovered["python_path"].as_str().unwrap()),
            interpreter.canonicalize().unwrap()
        );

        config.servers.insert(
            "python".into(),
            crate::models::config::ServerOverride {
                settings: Some(
                    serde_json::json!({"ty": {"configuration": {"environment": {
                        "python": "/explicit/python"
                    }}}})
                    .as_object()
                    .unwrap()
                    .clone(),
                ),
                ..Default::default()
            },
        );
        assert_eq!(
            report(&config),
            serde_json::json!({
                "source": "settings", "python_path": "/explicit/python"
            })
        );
    }
}
