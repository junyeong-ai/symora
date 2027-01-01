mod config;
mod connection;
mod context;
mod dispatch;
mod handlers;

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures::future::join_all;
use tokio::net::{UnixListener, UnixStream};
use tokio_util::task::TaskTracker;

use crate::daemon::proves_no_listener;
use crate::infra::file_lock::FileLock;
use tokio::sync::{Semaphore, watch};

pub use config::DaemonRuntimeConfig;
use connection::handle_connection;
use context::{ProjectContext, Projects};

/// How long a daemon that has stopped serving waits for the requests it was
/// working on to be answered before it stops their language servers and
/// exits. A request's own budget, `lsp.timeout_secs`, ends most of them
/// sooner; this bounds the rest, so a stopped or replaced daemon lingers no
/// longer.
/// A request still running at the bound is answered `DaemonStopping`.
const DRAIN_LIMIT: Duration = Duration::from_secs(10);

/// How long the answers given at [`DRAIN_LIMIT`] have to be written. A client
/// that stopped reading cannot hold the daemon past it.
const REFUSAL_GRACE: Duration = Duration::from_secs(1);

struct ConnectionUseState {
    connections: usize,
    last_used: Instant,
}

struct ConnectionUse(Arc<Mutex<ConnectionUseState>>);

impl ConnectionUse {
    fn acquire(usage: &Arc<Mutex<ConnectionUseState>>) -> Self {
        let mut state = usage.lock().expect("daemon connection usage lock poisoned");
        state.last_used = Instant::now();
        state.connections += 1;
        Self(Arc::clone(usage))
    }
}

impl Drop for ConnectionUse {
    fn drop(&mut self) {
        let mut state = self
            .0
            .lock()
            .expect("daemon connection usage lock poisoned");
        state.last_used = Instant::now();
        state.connections -= 1;
    }
}

/// This daemon process as its callers tell it apart: when it began, and an
/// identity no other daemon process shares, before or after it, which binds
/// the requests of one command to it ([`crate::daemon::client::one_command`]).
#[derive(Debug, Clone)]
pub(super) struct Instance {
    pub(super) started: Instant,
    pub(super) id: Arc<str>,
}

impl Instance {
    fn new() -> Self {
        // A process id is reused once its process has exited, so its start
        // makes it this process's; the count tells apart servers one process
        // starts, as tests do.
        static STARTED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let since_epoch = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let count = STARTED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Self {
            started: Instant::now(),
            id: format!("{}-{since_epoch}-{count}", std::process::id()).into(),
        }
    }
}

pub struct DaemonServer {
    config: Arc<DaemonRuntimeConfig>,
    projects: Arc<Projects>,
    semaphore: Arc<Semaphore>,
    instance: Instance,
    connection_usage: Arc<Mutex<ConnectionUseState>>,
    /// Level-triggered, so the signal is a state rather than an event: an
    /// observer that subscribes after the flag is already set still sees it
    /// (`wait_for` checks the current value before waiting). Serving must
    /// stop everywhere at once — the socket is released when the accept loop
    /// breaks, and a replacement daemon binds it — so an observer that
    /// subscribes a moment late must not be the one connection that keeps
    /// answering for projects the replacement now owns.
    shutdown: watch::Sender<bool>,
    /// Every accepted connection's task, which stopping waits for
    /// ([`Self::drain`]).
    connections: TaskTracker,
    /// Set once the drain has run to its bound: a request a connection is
    /// still working on is then answered `DaemonStopping`.
    abandon: watch::Sender<bool>,
}

impl DaemonServer {
    pub fn new(config: DaemonRuntimeConfig) -> Self {
        let (shutdown, _) = watch::channel(false);
        let semaphore = Arc::new(Semaphore::new(config.max_concurrent));
        Self {
            projects: Projects::new(config.max_servers, config.runtime_dir()),
            config: Arc::new(config),
            semaphore,
            instance: Instance::new(),
            connection_usage: Arc::new(Mutex::new(ConnectionUseState {
                connections: 0,
                last_used: Instant::now(),
            })),
            shutdown,
            connections: TaskTracker::new(),
            abandon: watch::channel(false).0,
        }
    }

    /// Bind the daemon socket, refusing to displace a daemon that holds
    /// it. The socket file is a claim, not a fact: a path nobody answers on
    /// is the leftover of a process that died, and is replaced. Probing and
    /// binding happen under one lock, so a live listener — or a server
    /// mid-claim — keeps the path and this process exits rather than leave
    /// two daemons behind, one of them unreachable.
    async fn claim_socket(&self) -> Result<UnixListener, std::io::Error> {
        let already_serving = || {
            std::io::Error::new(
                std::io::ErrorKind::AddrInUse,
                format!(
                    "a daemon is already listening on {}",
                    self.config.socket_path.display()
                ),
            )
        };

        let Some(_claim) = FileLock::exclusive(&self.config.bind_lock_path)? else {
            return Err(already_serving());
        };
        match tokio::net::UnixStream::connect(&self.config.socket_path).await {
            Ok(_) => return Err(already_serving()),
            // Only a failure that proves no listener licenses replacement;
            // unlinking one this process merely could not reach would
            // strand the daemon still bound to it.
            Err(e) if !proves_no_listener(&e) => return Err(e),
            Err(_) => {}
        }
        let _ = tokio::fs::remove_file(&self.config.socket_path).await;
        UnixListener::bind(&self.config.socket_path)
    }

    pub async fn run(&self) -> Result<(), std::io::Error> {
        self.setup_socket_dir().await?;

        let listener = self.claim_socket().await?;

        #[cfg(unix)]
        {
            let perms = std::fs::Permissions::from_mode(0o600);
            tokio::fs::set_permissions(&self.config.socket_path, perms).await?;
        }

        tracing::info!("Daemon listening on {:?}", self.config.socket_path);
        self.write_pid_file().await?;

        let mut shutdown_rx = self.shutdown.subscribe();
        let cleanup_period = Duration::from_secs(60);
        // The first tick waits one period: startup has nothing to clean up,
        // and a zero idle timeout would retire the daemon before its first
        // connection.
        let mut cleanup_interval =
            tokio::time::interval_at(tokio::time::Instant::now() + cleanup_period, cleanup_period);
        cleanup_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            // Ordered: shutdown ends serving as early as it can be seen,
            // then the cleanup tick, then acceptance. Cleanup is ready once a
            // minute and returns, so putting it ahead of `accept` costs an
            // arriving connection nothing; the reverse order would let a
            // permanently ready accept queue starve idle-server eviction for
            // as long as the load lasts.
            tokio::select! {
                biased;
                _ = shutdown_rx.wait_for(|stopping| *stopping) => {
                    tracing::info!("Shutdown signal received");
                    break;
                }
                _ = cleanup_interval.tick() => {
                    self.cleanup_idle_servers().await;
                }
                result = listener.accept() => {
                    match result {
                        Ok((stream, _)) => self.spawn_connection_handler(stream),
                        Err(e) => tracing::warn!("Failed to accept connection: {}", e),
                    }
                }
            }
        }

        // Serving ends here, so the socket is released here — before the
        // drain and teardown below, which wait for the requests in progress
        // and shut down every project's language servers, and can take many
        // times longer than the client's wait. A bound listener answers
        // connections whether or not anything is being served, so holding it
        // across teardown makes a
        // daemon that has stopped look like one that never did, and a
        // successful shutdown gets reported as a timeout. Nothing here
        // unlinks the path: the next daemon settles it under the bind lock,
        // once it has confirmed nobody answers.
        drop(listener);
        self.drain().await;
        self.cleanup().await;
        Ok(())
    }

    /// Wait for what every accepted connection owes: the answer to a request
    /// it is working on, and to one it had queued, `DaemonStopping`. The
    /// language servers run on meanwhile, so a request in progress is
    /// answered as it would have been rather than cancelled by their stop,
    /// and the process, which exits once this returns, cuts no answer off
    /// while it is being written. At [`DRAIN_LIMIT`] what is still running is
    /// answered `DaemonStopping` instead.
    async fn drain(&self) {
        self.connections.close();
        if tokio::time::timeout(DRAIN_LIMIT, self.connections.wait())
            .await
            .is_ok()
        {
            return;
        }
        tracing::warn!(
            "{} connection(s) still unanswered {:?} after shutdown; answering them as stopping",
            self.connections.len(),
            DRAIN_LIMIT
        );
        self.abandon.send_replace(true);
        let _ = tokio::time::timeout(REFUSAL_GRACE, self.connections.wait()).await;
    }

    async fn setup_socket_dir(&self) -> Result<(), std::io::Error> {
        if let Some(parent) = self.config.socket_path.parent() {
            tokio::fs::create_dir_all(parent).await?;
            #[cfg(unix)]
            {
                let perms = std::fs::Permissions::from_mode(0o700);
                tokio::fs::set_permissions(parent, perms).await?;
            }
        }
        Ok(())
    }

    fn spawn_connection_handler(&self, stream: UnixStream) {
        let projects = Arc::clone(&self.projects);
        let semaphore = Arc::clone(&self.semaphore);
        let config = Arc::clone(&self.config);
        let instance = self.instance.clone();
        let shutdown = self.shutdown.clone();
        let abandon = self.abandon.subscribe();
        // Count before spawning: cleanup runs on this same task, so the exit
        // check cannot miss an accepted connection.
        let usage = ConnectionUse::acquire(&self.connection_usage);

        self.connections.spawn(async move {
            let _usage = usage;
            // A command keeps its connections open until it ends
            // (`one_command` in the client), and they close with its process
            // however it ends, so a connection's servers are in use for as
            // long as it stays open.
            let servers = Arc::clone(&projects.servers);
            let serving = handle_connection(
                stream, projects, semaphore, config, instance, shutdown, abandon,
            );
            if let Err(e) = servers.one_command(serving).await {
                tracing::warn!("Connection error: {}", e);
            }
        });
    }

    async fn write_pid_file(&self) -> Result<(), std::io::Error> {
        tokio::fs::write(&self.config.pid_path, std::process::id().to_string()).await?;
        #[cfg(unix)]
        {
            let perms = std::fs::Permissions::from_mode(0o600);
            tokio::fs::set_permissions(&self.config.pid_path, perms).await?;
        }
        Ok(())
    }

    async fn cleanup_idle_servers(&self) {
        let (contexts, idle_paths): (Vec<(PathBuf, Arc<ProjectContext>)>, Vec<PathBuf>) = {
            let projects = self.projects.read().await;
            let contexts = projects
                .iter()
                .map(|(p, c)| (p.clone(), Arc::clone(c)))
                .collect();
            let idle = projects
                .iter()
                .filter(|(_, ctx)| ctx.is_idle(self.config.idle_timeout))
                .map(|(p, _)| p.clone())
                .collect();
            (contexts, idle)
        };

        join_all(contexts.iter().map(|(_, ctx)| async move {
            ctx.retire_predecessor().await;
            ctx.lsp.cleanup_idle(self.config.idle_timeout).await;
            let cache_expired = ctx.lsp.cleanup_expired_caches().await;
            if cache_expired > 0 {
                tracing::debug!("Cleaned up {} expired cache entries", cache_expired);
            }
        }))
        .await;

        let idle: Vec<_> = if idle_paths.is_empty() {
            Vec::new()
        } else {
            let mut projects = self.projects.write().await;
            let still_idle: Vec<_> = idle_paths
                .into_iter()
                .filter(|path| {
                    projects
                        .get(path)
                        .is_some_and(|ctx| ctx.is_idle(self.config.idle_timeout))
                })
                .collect();
            still_idle
                .into_iter()
                .filter_map(|path| projects.remove(&path).map(|ctx| (path, ctx)))
                .collect()
        };

        join_all(idle.into_iter().map(|(path, ctx)| async move {
            ctx.stop().await;
            tracing::info!("Removed idle project: {:?}", path);
        }))
        .await;

        let projects = self.projects.read().await;
        let usage = self
            .connection_usage
            .lock()
            .expect("daemon connection usage lock poisoned");
        if projects.is_empty()
            && usage.connections == 0
            && usage.last_used.elapsed() >= self.config.idle_timeout
        {
            self.shutdown();
        }
    }

    /// Flush what this daemon owns exclusively. The socket and pid files
    /// are claims the NEXT daemon settles when it binds, never removed
    /// here: a teardown slow enough to overlap a successor would otherwise
    /// delete the successor's socket and strand it.
    async fn cleanup(&self) {
        let contexts: Vec<_> = self.projects.read().await.values().cloned().collect();
        join_all(contexts.iter().map(|ctx| ctx.stop())).await;
    }

    pub fn shutdown(&self) {
        self.shutdown.send_replace(true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::infra::lsp::manager::tests::IDLE_LIMIT;
    use context::get_context;

    fn idle_test_server(root: &std::path::Path) -> DaemonServer {
        DaemonServer::new(DaemonRuntimeConfig {
            socket_path: root.join("daemon.sock"),
            pid_path: root.join("daemon.pid"),
            lock_path: root.join("daemon.lock"),
            bind_lock_path: root.join("daemon.bind.lock"),
            idle_timeout: IDLE_LIMIT,
            max_concurrent: 1,
            max_servers: 1,
        })
    }

    fn expire_connections(server: &DaemonServer) {
        server
            .connection_usage
            .lock()
            .expect("daemon connection usage lock poisoned")
            .last_used = Instant::now() - 2 * IDLE_LIMIT;
    }

    /// Stopping waits for every accepted connection until its bound, and
    /// there gives up what is still running — which then answers as stopping
    /// — rather than waiting for it any longer.
    #[tokio::test(start_paused = true)]
    async fn the_drain_waits_for_its_connections_until_its_bound() {
        let root = tempfile::tempdir().unwrap();
        let server = idle_test_server(root.path());
        let answering = server
            .connections
            .spawn(tokio::time::sleep(DRAIN_LIMIT / 2));
        let started = tokio::time::Instant::now();
        server.drain().await;
        assert!(answering.is_finished());
        assert_eq!(started.elapsed(), DRAIN_LIMIT / 2);
        assert!(!*server.abandon.borrow(), "nothing was given up");

        let server = idle_test_server(root.path());
        let mut abandon = server.abandon.subscribe();
        let stuck = server.connections.spawn(async move {
            let _ = abandon.wait_for(|given_up| *given_up).await;
        });
        let started = tokio::time::Instant::now();
        server.drain().await;
        assert!(stuck.is_finished(), "the stuck connection was not given up");
        assert_eq!(started.elapsed(), DRAIN_LIMIT);
    }

    #[tokio::test]
    async fn cleanup_shuts_down_empty_expired_daemon() {
        let root = tempfile::tempdir().unwrap();
        let server = idle_test_server(root.path());
        server.cleanup_idle_servers().await;
        assert!(!*server.shutdown.borrow());
        expire_connections(&server);
        server.cleanup_idle_servers().await;
        assert!(*server.shutdown.borrow());
    }

    #[tokio::test]
    async fn cleanup_keeps_daemon_with_unleased_or_leased_project() {
        let root = tempfile::tempdir().unwrap();
        for leased in [false, true] {
            let server = idle_test_server(root.path());
            let lease = get_context(&server.projects, root.path().to_str().unwrap())
                .await
                .unwrap();
            let lease = leased.then_some(lease);
            expire_connections(&server);
            server.cleanup_idle_servers().await;
            assert_eq!(server.projects.read().await.len(), 1);
            assert!(!*server.shutdown.borrow());
            drop(lease);
        }
    }

    #[tokio::test]
    async fn accepted_connection_defers_expiry_until_after_close() {
        let root = tempfile::tempdir().unwrap();
        let server = idle_test_server(root.path());
        let (client, server_end) = UnixStream::pair().unwrap();
        expire_connections(&server);
        let acquired_after = Instant::now();
        server.spawn_connection_handler(server_end);
        server.cleanup_idle_servers().await;
        assert!(!*server.shutdown.borrow());
        {
            let usage = server
                .connection_usage
                .lock()
                .expect("daemon connection usage lock poisoned");
            assert_eq!(usage.connections, 1);
            assert!(usage.last_used >= acquired_after);
        }
        expire_connections(&server);
        server.cleanup_idle_servers().await;
        assert!(!*server.shutdown.borrow());
        let released_after = Instant::now();
        drop(client);
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                if server
                    .connection_usage
                    .lock()
                    .expect("daemon connection usage lock poisoned")
                    .connections
                    == 0
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the closed connection was never released");
        assert!(
            server
                .connection_usage
                .lock()
                .expect("daemon connection usage lock poisoned")
                .last_used
                >= released_after
        );
        server.cleanup_idle_servers().await;
        assert!(!*server.shutdown.borrow());
        expire_connections(&server);
        server.cleanup_idle_servers().await;
        assert!(*server.shutdown.borrow());
    }

    /// A connection's servers stay in use between its requests, so another
    /// project's start goes over the limit rather than stop one, and the
    /// count is back within it once the connection closes.
    #[tokio::test]
    async fn a_connection_keeps_its_servers_until_it_closes() {
        use crate::daemon::protocol::{Request, Response, methods};
        use crate::infra::lsp::manager::tests::server_lifetime::{FakeServer, START_BUDGET_SECS};
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let runtime = tempfile::tempdir().unwrap();
        let server = idle_test_server(runtime.path());
        let ask = async |project: &FakeServer| {
            let root = project.dir.path();
            let mut config = crate::models::config::SymoraConfig::default();
            config.lsp.timeout_secs = START_BUDGET_SECS;
            // The fake publishes nothing, so a read that waits for nothing
            // is answered as soon as the server has started.
            config.lsp.diagnostics_wait_ms = 0;
            config
                .lsp
                .servers
                .insert("go".to_string(), project.server("serve", 0));
            std::fs::create_dir(root.join(".symora")).unwrap();
            std::fs::write(
                root.join(".symora/config.toml"),
                toml::to_string(&config).unwrap(),
            )
            .unwrap();
            std::fs::write(root.join("main.go"), "package main\n").unwrap();

            let (client, server_end) = UnixStream::pair().unwrap();
            server.spawn_connection_handler(server_end);
            let mut client = BufReader::new(client);
            let diagnostics = Request::new(
                1,
                methods::DIAGNOSTICS,
                Some(serde_json::json!({"project": root, "file": root.join("main.go")})),
            );
            let request = format!("{}\n", serde_json::to_string(&diagnostics).unwrap());
            client.write_all(request.as_bytes()).await.unwrap();
            let mut line = String::new();
            let answer = client.read_line(&mut line);
            tokio::time::timeout(Duration::from_secs(2 * START_BUDGET_SECS), answer)
                .await
                .expect("the request was never answered")
                .unwrap();
            let response: Response = serde_json::from_str(&line).unwrap();
            assert!(response.error.is_none(), "{line}");
            client
        };

        let (first, second) = (FakeServer::new(), FakeServer::new());
        let command = ask(&first).await;
        let _other = ask(&second).await;
        assert!(first.serving() && second.serving());
        drop(command);
        first.assert_all_gone().await;
        assert!(second.serving());
    }

    #[tokio::test]
    async fn cleanup_stops_unused_servers_in_a_leased_project() {
        use crate::infra::lsp::PoolOwner;
        use crate::infra::lsp::manager::tests::server_lifetime::{FakeServer, START_BUDGET_SECS};
        use crate::services::lsp::{DefaultLspService, LspService};

        let fake = FakeServer::new();
        let root = fake.dir.path();
        let file = root.join("main.go");
        std::fs::write(&file, "package main\n").unwrap();
        let mut config = crate::models::config::SymoraConfig::default();
        config.lsp.timeout_secs = START_BUDGET_SECS;
        // The fake publishes nothing, so a diagnostics read that waits for
        // nothing starts its server and leaves it unused without waiting
        // anything out.
        config.lsp.diagnostics_wait_ms = 0;
        config
            .lsp
            .servers
            .insert("go".to_string(), fake.server("serve", 0));
        let mut ctx = ProjectContext::load(root);
        ctx.lsp = Arc::new(DefaultLspService::new(
            root,
            Arc::new(crate::config::LspRuntimeConfig::from(&config)),
            PoolOwner::OneCommand,
        ));
        let ctx = Arc::new(ctx);
        let server = DaemonServer::new(DaemonRuntimeConfig {
            socket_path: root.join("daemon.sock"),
            pid_path: root.join("daemon.pid"),
            lock_path: root.join("daemon.lock"),
            bind_lock_path: root.join("daemon.bind.lock"),
            idle_timeout: Duration::ZERO,
            max_concurrent: 1,
            max_servers: 1,
        });
        server
            .projects
            .write()
            .await
            .insert(root.to_path_buf(), Arc::clone(&ctx));
        let lease = get_context(&server.projects, root.to_str().unwrap())
            .await
            .unwrap();
        let read = tokio::time::timeout(Duration::from_secs(30), ctx.lsp.diagnostics(&file))
            .await
            .unwrap();
        assert!(read.is_ok(), "{read:?}");
        assert!(
            fake.serving(),
            "the read started no server for cleanup to stop"
        );
        tokio::time::timeout(Duration::from_secs(30), server.cleanup_idle_servers())
            .await
            .unwrap();
        assert!(Arc::ptr_eq(
            server.projects.read().await.get(root).unwrap(),
            &lease
        ));
        fake.assert_all_gone().await;
    }

    #[tokio::test]
    async fn cleanup_keeps_leased_projects_and_removes_idle_projects() {
        let root = tempfile::tempdir().unwrap();
        let busy = root.path().join("busy");
        let idle = root.path().join("idle");
        std::fs::create_dir(&busy).unwrap();
        std::fs::create_dir(&idle).unwrap();
        let server = DaemonServer::new(DaemonRuntimeConfig {
            socket_path: root.path().join("daemon.sock"),
            pid_path: root.path().join("daemon.pid"),
            lock_path: root.path().join("daemon.lock"),
            bind_lock_path: root.path().join("daemon.bind.lock"),
            idle_timeout: Duration::ZERO,
            max_concurrent: 1,
            max_servers: 1,
        });
        let lease = get_context(&server.projects, busy.to_str().unwrap())
            .await
            .unwrap();
        let unused = Arc::new(ProjectContext::load(&idle));
        server.projects.write().await.insert(idle.clone(), unused);
        tokio::time::sleep(Duration::from_millis(2)).await;
        server.cleanup_idle_servers().await;
        {
            let projects = server.projects.read().await;
            assert_eq!(projects.len(), 1);
            assert!(Arc::ptr_eq(projects.get(&busy).unwrap(), &lease));
            assert!(!projects.contains_key(&idle));
        }
        assert!(!*server.shutdown.borrow());
        drop(lease);
        tokio::time::sleep(Duration::from_millis(2)).await;
        server.cleanup_idle_servers().await;
        assert!(server.projects.read().await.is_empty());
        assert!(*server.shutdown.borrow());
    }
}
