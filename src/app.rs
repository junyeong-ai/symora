use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::cli::{OutputContext, OutputOptions};
use crate::config::LspRuntimeConfig;
use crate::infra::lsp::PoolOwner;
use crate::models::config::SymoraConfig;
use crate::services::config::{ConfigService, DefaultConfigService};
#[cfg(unix)]
use crate::services::daemon_lsp::DaemonLspService;
use crate::services::lsp::{
    DefaultLspService, DeterministicLspService, LspService, SurroundingsLspService,
};

pub struct App {
    root: PathBuf,
    pub(crate) output: OutputContext,
    pub(crate) lsp: Arc<dyn LspService + Send + Sync>,
    pub(crate) config_service: Arc<dyn ConfigService>,
    pub(crate) config: SymoraConfig,
    test_scope: crate::services::TestScope,
}

/// How a run reaches the language servers it answers from.
#[derive(Debug, Clone, Copy, Default)]
pub struct Wiring {
    /// Forward to a `symora daemon` rather than starting servers in this
    /// process.
    pub use_daemon: bool,
    /// Never consult a language server: answer from the compiled-in grammars
    /// and file scans. The tier is then an input rather than an outcome,
    /// which is what makes two machines with different servers installed agree
    /// on the same tree.
    pub deterministic: bool,
}

/// The configuration a run answers under, and why any of it was not applied:
/// a default-backed answer must disclose settings that were not applied.
async fn read_config(service: &dyn ConfigService) -> (SymoraConfig, Vec<String>) {
    match service.load(false).await {
        Ok(config) => {
            let errors = config.problems();
            (config, errors)
        }
        Err(e) => {
            tracing::warn!("config load failed, falling back to defaults: {e}");
            (SymoraConfig::default(), vec![e.to_string()])
        }
    }
}

impl App {
    pub async fn new(output_options: OutputOptions, wiring: Wiring) -> anyhow::Result<Self> {
        Self::new_at(std::env::current_dir()?, output_options, wiring).await
    }

    /// Build an `App` rooted at an explicit path. `new` is this seeded with
    /// the current directory; rooting elsewhere lets a caller drive a
    /// specific tree without mutating process-global cwd.
    pub(crate) async fn new_at(
        root: PathBuf,
        output_options: OutputOptions,
        wiring: Wiring,
    ) -> anyhow::Result<Self> {
        tracing::debug!("Initializing Symora at {:?}", root);

        let config_service = Arc::new(DefaultConfigService::new(&root));
        let (config, config_errors) = read_config(config_service.as_ref()).await;

        #[cfg(unix)]
        let use_daemon =
            wiring.use_daemon && crate::daemon::DaemonClient::new(&root)?.can_start_daemon();
        #[cfg(not(unix))]
        let use_daemon = false;

        let in_process = || {
            Arc::new(DefaultLspService::new(
                &root,
                Arc::new(LspRuntimeConfig::from(&config)),
                PoolOwner::OneCommand,
            )) as Arc<dyn LspService + Send + Sync>
        };
        #[cfg(unix)]
        let lsp = match use_daemon {
            true => Arc::new(DaemonLspService::new(&root)?) as Arc<dyn LspService + Send + Sync>,
            false => in_process(),
        };
        #[cfg(not(unix))]
        let lsp = in_process();
        let lsp = match wiring.deterministic {
            true => Arc::new(DeterministicLspService::new(lsp)),
            false => SurroundingsLspService::around(&root, lsp),
        };

        tracing::info!(
            "Symora initialized (daemon: {})",
            if use_daemon { "enabled" } else { "disabled" }
        );

        let output = OutputContext::new(root.clone(), output_options)
            .with_max_response_chars(config.output.max_response_chars)
            .with_config_errors(config_errors);
        let test_scope = crate::services::TestScope::from_config(&config.test).with_root(&root);
        Ok(Self {
            root,
            output,
            lsp,
            config_service,
            config,
            test_scope,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn config(&self) -> &SymoraConfig {
        &self.config
    }

    pub fn test_scope(&self) -> &crate::services::TestScope {
        &self.test_scope
    }

    /// True once a handler reported a handled failure via `print_error`.
    /// Exposed publicly so the binary crate's `main` can set a non-zero exit
    /// code (the field on `OutputContext` is `pub(crate)`).
    pub fn errored(&self) -> bool {
        self.output.errored()
    }

    /// Report a failure a command returned rather than printed, through the
    /// same output layer, for the binary crate's `main`.
    pub fn report_error(&self, error: anyhow::Error) {
        self.output.print_error(error);
    }

    /// Ask the language servers this process started to exit, for the
    /// binary crate's `main` once the command has answered.
    pub async fn shutdown(&self) {
        self.lsp.shutdown().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::LspError;
    use crate::models::lsp::FindSymbolsOptions;

    /// Confinement is a property of the run, not of how the run reaches its
    /// services, so it is applied above the daemon boundary. Wrapping only one
    /// branch would leave `--deterministic` a silent no-op on the side that is
    /// the default here — the answer would consult a server while claiming it
    /// had not. Only the decorator raises `ServerNotConsulted`, so nothing
    /// else can satisfy this.
    #[tokio::test]
    async fn confinement_holds_on_both_sides_of_the_mode_boundary() {
        let home = tempfile::tempdir().expect("tempdir");
        let _home = crate::services::dist::paths::test_home::TestHome::new(home.path());
        for use_daemon in [false, true] {
            let dir = tempfile::tempdir().expect("tempdir");
            #[cfg(unix)]
            if use_daemon {
                assert!(
                    crate::daemon::DaemonClient::new(dir.path())
                        .unwrap()
                        .can_start_daemon(),
                    "no daemon could serve this home, so the run would wire in process"
                );
            }
            let app = App::new_at(
                dir.path().to_path_buf(),
                OutputOptions::default(),
                Wiring {
                    use_daemon,
                    deterministic: true,
                },
            )
            .await
            .expect("app init");

            let answer = app
                .lsp
                .find_symbols(&dir.path().join("a.rs"), FindSymbolsOptions::default())
                .await;

            assert!(
                matches!(answer, Err(LspError::ServerNotConsulted)),
                "a confined run reached past the decorator with use_daemon={use_daemon}"
            );
        }
    }
}
