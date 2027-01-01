use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::daemon::params::{FileParams, PositionParams, ProjectParams};
use crate::daemon::protocol::{Request, RpcError, methods};
use crate::daemon::wire;
use crate::error::LspError;
use crate::services::lsp::LspService;

use super::Instance;
use super::config::DaemonRuntimeConfig;
use super::context::{ProjectContext, ProjectLease, Projects, get_context, restart_project};
use super::handlers;

const NON_LSP_REQUEST_TIMEOUT: Duration = Duration::from_secs(600);

pub(super) async fn dispatch(
    request: Request,
    projects: &Projects,
    config: &DaemonRuntimeConfig,
    instance: &Instance,
) -> Result<serde_json::Value, RpcError> {
    let received = Instant::now();
    let caller_budget = request.timeout_ms.map(Duration::from_millis);
    // A request bound to the daemon that answered its command's first one
    // is that daemon's to answer: here, none of its state stands behind the
    // earlier answers, so nothing of it is done.
    if request
        .instance
        .as_deref()
        .is_some_and(|bound| bound != &*instance.id)
    {
        return Err(RpcError::from(&LspError::DaemonReplaced(request.method)));
    }
    match request.method.as_str() {
        // `version` lets the client detect a daemon left over from a
        // different binary and restart it before any wire exchange, so the
        // wire format never needs cross-version compatibility.
        methods::PING => Ok(serde_json::json!({
            "pong": true,
            "version": env!("CARGO_PKG_VERSION"),
            "build": crate::daemon::protocol::BUILD_ID,
        })),
        methods::SHUTDOWN => Ok(serde_json::json!({"shutting_down": true})),
        methods::STATUS => tokio::time::timeout(
            NON_LSP_REQUEST_TIMEOUT,
            handlers::handle_status(projects, config, instance.started),
        )
        .await
        .map_err(timeout_error)?,
        methods::RESTART_PROJECT => {
            let params = request.params.unwrap_or(serde_json::json!({}));
            let p: ProjectParams = parse_params(&params)?;
            Ok(to_json(
                tokio::time::timeout(
                    NON_LSP_REQUEST_TIMEOUT,
                    restart_project(projects, &p.project),
                )
                .await
                .map_err(timeout_error)?,
            )?)
        }
        _ => {
            let params = request.params.unwrap_or(serde_json::json!({}));
            let p: ProjectParams = parse_params(&params)?;
            let ctx = get_context(projects, &p.project).await?;
            let configured = request_timeout(&request.method, &ctx);
            let timeout = caller_budget
                .map_or(configured, |budget| budget.min(configured))
                .saturating_sub(received.elapsed());
            if timeout.is_zero() {
                return Err(RpcError::from(&LspError::timeout(
                    "Caller time budget expired".to_string(),
                )));
            }
            crate::infra::deadline::scope(
                timeout,
                tokio::time::timeout(timeout, dispatch_project(&request.method, &params, &ctx)),
            )
            .await
            .map_err(timeout_error)?
        }
    }
}

fn timeout_error(_: tokio::time::error::Elapsed) -> RpcError {
    RpcError::from(&LspError::timeout("Request timed out".to_string()))
}

fn request_timeout(method: &str, ctx: &ProjectContext) -> Duration {
    crate::daemon::lsp_request_timeout(&ctx.config, method).unwrap_or(NON_LSP_REQUEST_TIMEOUT)
}

async fn dispatch_project(
    method: &str,
    params: &serde_json::Value,
    lease: &ProjectLease,
) -> Result<serde_json::Value, RpcError> {
    let ctx: Arc<ProjectContext> = Arc::clone(lease);
    match method {
        // Symbol operations
        methods::FIND_SYMBOLS => handlers::handle_find_symbols(params, &ctx).await,
        methods::WORKSPACE_SYMBOLS => handlers::handle_workspace_symbols(params, &ctx).await,

        // Position-based operations
        methods::FIND_REFERENCES => {
            handle_position(params, Arc::clone(&ctx), |ctx, f, l, c| async move {
                to_json(wire::ReferencesResponse::from(
                    ctx.lsp.find_references(&f, l, c).await?,
                ))
            })
            .await
        }

        methods::GOTO_DEFINITION => {
            handle_position(params, Arc::clone(&ctx), |ctx, f, l, c| async move {
                to_json(wire::DefinitionResponse::from_definition(
                    ctx.lsp.goto_definition(&f, l, c).await?,
                ))
            })
            .await
        }

        methods::GOTO_TYPE_DEFINITION => {
            handle_position(params, Arc::clone(&ctx), |ctx, f, l, c| async move {
                to_json(wire::TypeDefinitionsResponse::from(
                    ctx.lsp.goto_type_definition(&f, l, c).await?,
                ))
            })
            .await
        }

        methods::FIND_IMPLEMENTATIONS => {
            handle_position(params, Arc::clone(&ctx), |ctx, f, l, c| async move {
                to_json(wire::ImplementationsResponse::from(
                    ctx.lsp.find_implementations(&f, l, c).await?,
                ))
            })
            .await
        }

        methods::HOVER => {
            handle_position(params, Arc::clone(&ctx), |ctx, f, l, c| async move {
                to_json(wire::HoverResponse::from_hover(
                    ctx.lsp.hover(&f, l, c).await?,
                ))
            })
            .await
        }

        methods::INCOMING_CALLS => {
            handle_position(params, Arc::clone(&ctx), |ctx, f, l, c| async move {
                to_json(wire::CallsResponse::from(
                    ctx.lsp.incoming_calls(&f, l, c).await?,
                ))
            })
            .await
        }

        methods::OUTGOING_CALLS => {
            handle_position(params, Arc::clone(&ctx), |ctx, f, l, c| async move {
                to_json(wire::CallsResponse::from(
                    ctx.lsp.outgoing_calls(&f, l, c).await?,
                ))
            })
            .await
        }

        methods::PREPARE_RENAME => {
            handle_position(params, Arc::clone(&ctx), |ctx, f, l, c| async move {
                let result = ctx.lsp.prepare_rename(&f, l, c).await?;
                to_json(wire::PrepareRenameResponse {
                    placeholder: result.map(|r| r.placeholder),
                })
            })
            .await
        }

        // File-based operations
        methods::DIAGNOSTICS => {
            handle_file(params, Arc::clone(&ctx), |ctx, f| async move {
                to_json(wire::DiagnosticsResponse::from(
                    ctx.lsp.diagnostics(&f).await?,
                ))
            })
            .await
        }

        // Special operations
        methods::RENAME => handlers::handle_rename(params, &ctx).await,

        // Post-edit notes
        methods::NOTE_FILES_EDITED => handlers::handle_note_files_edited(params, &ctx).await,

        _ => Err(RpcError::method_not_found(method)),
    }
}

pub(super) fn parse_params<T: DeserializeOwned>(params: &serde_json::Value) -> Result<T, RpcError> {
    serde_json::from_value(params.clone()).map_err(|e| RpcError::invalid_params(&e.to_string()))
}

pub(super) fn to_json<T: Serialize>(value: T) -> Result<serde_json::Value, LspError> {
    serde_json::to_value(value).map_err(|e| LspError::Protocol(e.to_string()))
}

async fn handle_position<F, Fut>(
    params: &serde_json::Value,
    ctx: Arc<ProjectContext>,
    handler: F,
) -> Result<serde_json::Value, RpcError>
where
    F: FnOnce(Arc<ProjectContext>, PathBuf, u32, u32) -> Fut,
    Fut: std::future::Future<Output = Result<serde_json::Value, LspError>>,
{
    let p: PositionParams = parse_params(params)?;
    handler(ctx, PathBuf::from(p.file), p.line, p.column)
        .await
        .map_err(RpcError::from)
}

async fn handle_file<F, Fut>(
    params: &serde_json::Value,
    ctx: Arc<ProjectContext>,
    handler: F,
) -> Result<serde_json::Value, RpcError>
where
    F: FnOnce(Arc<ProjectContext>, PathBuf) -> Fut,
    Fut: std::future::Future<Output = Result<serde_json::Value, LspError>>,
{
    let p: FileParams = parse_params(params)?;
    handler(ctx, PathBuf::from(p.file))
        .await
        .map_err(RpcError::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A project whose Go server is missing, whatever the machine has.
    fn project(timeout: u64) -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join(".symora")).unwrap();
        std::fs::write(
            root.path().join(".symora/config.toml"),
            format!(
                "[lsp]\ntimeout_secs = {timeout}\n\
                 [lsp.servers.go]\ncommand = \"/nonexistent/gopls\"\n"
            ),
        )
        .unwrap();
        root
    }

    /// A request is bounded by its own project's configuration as the request
    /// reads it, never by another project's or by an earlier reading.
    #[tokio::test]
    async fn request_bounds_use_each_project_config_as_the_request_reads_it() {
        let first = project(10);
        let projects = Projects::new(1, first.path());
        let second = project(100);
        for (root, seconds) in [(&first, 10), (&second, 100)] {
            let ctx = get_context(&projects, root.path().to_str().unwrap())
                .await
                .unwrap();
            assert_eq!(
                request_timeout(methods::HOVER, &ctx),
                Duration::from_secs(seconds)
            );
            std::fs::write(
                root.path().join(".symora/config.toml"),
                "[lsp]\ntimeout_secs = 1\n",
            )
            .unwrap();
            let edited = get_context(&projects, root.path().to_str().unwrap())
                .await
                .unwrap();
            assert_eq!(
                request_timeout(methods::HOVER, &edited),
                Duration::from_secs(1)
            );
        }
        assert_eq!(projects.read().await.len(), 2);
    }

    #[tokio::test]
    async fn client_and_server_share_the_configured_lsp_budget() {
        let root = project(60);
        let ctx = ProjectContext::load(root.path());
        assert_eq!(
            request_timeout(methods::WORKSPACE_SYMBOLS, &ctx),
            Duration::from_secs(60)
        );
        assert_eq!(
            crate::daemon::client::calculate_timeout(&ctx.config, methods::WORKSPACE_SYMBOLS),
            Duration::from_secs(60)
        );
    }

    #[tokio::test]
    async fn lsp_budget_is_language_independent_and_other_bounds_stay_fixed() {
        let root = project(10);
        let ctx = ProjectContext::load(root.path());
        assert_eq!(
            request_timeout(methods::WORKSPACE_SYMBOLS, &ctx),
            Duration::from_secs(10)
        );
        assert_eq!(
            crate::daemon::client::calculate_timeout(&ctx.config, methods::WORKSPACE_SYMBOLS),
            Duration::from_secs(10)
        );
        for method in [
            methods::PING,
            methods::STATUS,
            methods::SHUTDOWN,
            methods::NOTE_FILES_EDITED,
        ] {
            assert_eq!(
                request_timeout(method, &ctx),
                Duration::from_secs(600),
                "{method}"
            );
        }
    }

    #[tokio::test]
    async fn project_request_is_counted_once_in_status() {
        let root = project(60);
        let config = DaemonRuntimeConfig::load().unwrap();
        let projects = Projects::new(1, root.path());
        let params = serde_json::json!({"project": root.path(), "files": []});
        let start = Instance::new();
        for count in 1..=2 {
            let result = dispatch(
                Request::new(count, methods::NOTE_FILES_EDITED, Some(params.clone())),
                &projects,
                &config,
                &start,
            )
            .await
            .unwrap();
            assert_eq!(result["noted"], true);
            let status = dispatch(
                Request::new(3, methods::STATUS, None),
                &projects,
                &config,
                &start,
            )
            .await
            .unwrap();
            assert_eq!(status["active_projects"], 1);
            assert_eq!(
                status["projects"][0]["project"],
                root.path().to_str().unwrap()
            );
            assert_eq!(status["projects"][0]["requests"], count);
        }
    }

    #[test]
    fn project_lease_lives_until_response_or_cancellation() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            for cancel in [false, true] {
                let root = project(60);
                // Installed, so its start waits for the one blocking thread.
                std::fs::write(
                    root.path().join(".symora/config.toml"),
                    "[lsp.servers.go]\ncommand = \"false\"\n",
                )
                .unwrap();
                let config = DaemonRuntimeConfig::load().unwrap();
                let projects = Projects::new(1, root.path());
                let (release, wait) = std::sync::mpsc::channel();
                let (started, ready) = std::sync::mpsc::channel();
                let blocker = tokio::task::spawn_blocking(move || {
                    started.send(()).unwrap();
                    wait.recv().unwrap();
                });
                ready.recv().unwrap();
                let instance = Instance::new();
                let mut request = Box::pin(dispatch(
                    Request::new(
                        1,
                        methods::HOVER,
                        Some(serde_json::json!({
                            "project": root.path(), "file": "main.go", "line": 1, "column": 1
                        })),
                    ),
                    &projects,
                    &config,
                    &instance,
                ));
                std::future::poll_fn(|cx| {
                    assert!(std::future::Future::poll(request.as_mut(), cx).is_pending());
                    std::task::Poll::Ready(())
                })
                .await;
                let ctx = Arc::clone(projects.read().await.get(root.path()).unwrap());
                tokio::time::sleep(Duration::from_millis(2)).await;
                assert!(!ctx.is_idle(Duration::ZERO));
                if cancel {
                    drop(request);
                    release.send(()).unwrap();
                } else {
                    release.send(()).unwrap();
                    let _ = request.await;
                }
                blocker.await.unwrap();
                // A start outlives the request that was cancelled.
                tokio::time::timeout(Duration::from_secs(10), async {
                    while !ctx.is_idle(Duration::ZERO) {
                        tokio::time::sleep(Duration::from_millis(2)).await;
                    }
                })
                .await
                .expect("the lease outlived its request");
            }
        });
    }

    #[tokio::test]
    async fn system_requests_create_no_project_context() {
        let root = project(60);
        let config = DaemonRuntimeConfig::load().unwrap();
        let projects = Projects::new(1, root.path());
        for method in [methods::PING, methods::STATUS, methods::SHUTDOWN] {
            for params in [None, Some(serde_json::json!({"project": root.path()}))] {
                dispatch(
                    Request::new(1, method, params),
                    &projects,
                    &config,
                    &Instance::new(),
                )
                .await
                .unwrap();
                assert!(projects.read().await.is_empty(), "{method}");
            }
        }
    }
    #[tokio::test]
    async fn an_expired_caller_budget_returns_a_typed_timeout() {
        let root = project(60);
        let projects = Projects::new(1, root.path());
        let mut request = Request::new(
            1,
            methods::HOVER,
            Some(serde_json::json!({
                "project": root.path().to_str().unwrap(), "file": "main.go", "line": 1, "column": 1
            })),
        );
        request.timeout_ms = Some(0);
        let error = dispatch(
            request,
            &projects,
            &DaemonRuntimeConfig {
                socket_path: root.path().join("daemon.sock"),
                pid_path: root.path().join("daemon.pid"),
                lock_path: root.path().join("daemon.lock"),
                bind_lock_path: root.path().join("bind.lock"),
                idle_timeout: Duration::from_secs(60),
                max_concurrent: 1,
                max_servers: 1,
            },
            &Instance::new(),
        )
        .await
        .unwrap_err();
        assert_eq!(error.code, LspError::timeout(String::new()).error_code());
    }
}
