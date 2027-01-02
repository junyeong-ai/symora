use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};
use std::time::Duration;

use futures::future::join_all;
use tokio::sync::{OnceCell, mpsc, watch};

use super::client::LspClient;
use super::limit::{Command, ServerLimit};
use super::servers::{self, ServerConfig, ServerId, ServerLaunch};
use super::stamps::Stamps;
use super::watch::{Batch, FileChange, Markers, RawEvent, WorkspaceWatcher};
use crate::error::{LspError, UnreadInput};
use crate::infra::environment::{self, Environment};
use crate::models::symbol::Language;

/// Whom a pool's servers answer, which decides what keeping them takes.
pub enum PoolOwner {
    /// Commands until it is stopped. A file that changes on disk between two
    /// of them has to reach the servers, and the servers kept for the next
    /// one count toward the limit it shares with its other pools.
    Daemon {
        limit: Arc<ServerLimit>,
        /// Where the daemon is reached, so it is there for as long as the
        /// daemon answers.
        runtime_dir: PathBuf,
    },
    /// One command, exiting with it. Its servers read the disk as
    /// it is, and a watch would cost a walk of the whole tree for nothing.
    /// They are still offered file watching, so none watches the tree itself
    /// for changes the one answer could not use: a server not offered it
    /// starts its own watcher, which held rust-analyzer's readiness past the
    /// indexing wait a command allows.
    OneCommand,
}

/// Every section under this lock is synchronous, so a `StartSlot` can release
/// its entry from `Drop`.
pub(super) type Pool = Mutex<HashMap<ServerId, ClientState>>;

pub(super) enum ClientState {
    /// A start is in flight. Its `StartSlot` holds the sending half; the
    /// channel closes when the slot drops, whatever ended the start.
    Initializing(watch::Receiver<()>),
    Live {
        client: Arc<LspClient>,
    },
}

impl ClientState {
    fn live(client: Arc<LspClient>) -> Self {
        Self::Live { client }
    }

    pub(super) fn client(&self) -> Option<Arc<LspClient>> {
        match self {
            Self::Live { client } => Some(Arc::clone(client)),
            Self::Initializing(_) => None,
        }
    }

    /// Whether this entry's server may be following the disk through file
    /// watchers: one it registers only once told `initialized`, which a
    /// start tells it after the client has joined the pool.
    fn follows_the_disk(&self) -> bool {
        matches!(self, Self::Live { client } if client.initialized())
    }
}

/// A start's claim on its pool entry. The start runs as its own task, so a
/// caller that stops waiting neither cancels it nor strands the entry: the
/// slot either fills the entry with the started client or, dropped without
/// filling it — failure, panic, runtime shutdown — clears it. Either way the
/// channel closes and every waiter re-reads the pool.
struct StartSlot {
    manager: Arc<LspManager>,
    server: ServerId,
    done: watch::Sender<()>,
    command: Option<Arc<Command>>,
}

impl StartSlot {
    async fn run(self, launch: ServerLaunch) -> Result<Arc<LspClient>, LspError> {
        if let Some(command) = &self.command {
            command.make_room().await;
        }
        let mut admitted = None;
        let started = self
            .manager
            .spawn_server(self.server, &launch, |client| {
                self.fill(client);
                admitted = Some(Arc::clone(client));
            })
            .await;
        // A handshake that fails after the client joined the pool takes it
        // back out, so the next request starts another server.
        if started.is_err()
            && let Some(client) = admitted
        {
            self.manager.withdraw(self.server, &client);
        }
        started
    }

    /// Hand the client to the pool as its server is about to be told
    /// `initialized` — unless a shutdown or restart took the entry
    /// meanwhile. Then the caller keeps the only handle, and the server stops
    /// when that caller is done with it.
    fn fill(&self, client: &Arc<LspClient>) {
        let mut clients = self.manager.pool();
        if self.holds(&clients) {
            if let Some(command) = &self.command {
                command.hold(client);
            }
            clients.insert(self.server, ClientState::live(Arc::clone(client)));
        }
    }

    fn holds(&self, clients: &HashMap<ServerId, ClientState>) -> bool {
        matches!(
            clients.get(&self.server),
            Some(ClientState::Initializing(done)) if done.same_channel(&self.done.subscribe())
        )
    }
}

impl Drop for StartSlot {
    fn drop(&mut self) {
        let mut clients = self.manager.pool();
        if self.holds(&clients) {
            clients.remove(&self.server);
        }
    }
}

pub struct LspManager {
    root: PathBuf,
    clients: Arc<Pool>,
    configs: HashMap<Language, ServerConfig>,
    runtime_config: Arc<crate::config::LspRuntimeConfig>,
    owner: PoolOwner,
    /// Started with the first server, so every server that registers file
    /// watchers is told about changes from its start on. Servers starting
    /// together share one start: two walks of the tree would compete for the
    /// same watch budget.
    watcher: OnceCell<Mutex<WorkspaceWatcher>>,
    /// Those of that watch.
    markers: OnceLock<Arc<Markers>>,
    /// Since that watch began. Held while what they tell is passed on, so that a
    /// command that finds the sources as they were finds the servers told of them.
    stamps: tokio::sync::Mutex<Option<Stamps>>,
}

impl LspManager {
    pub fn new(
        root: PathBuf,
        runtime_config: Arc<crate::config::LspRuntimeConfig>,
        owner: PoolOwner,
    ) -> Self {
        let clients = Arc::default();
        if let PoolOwner::Daemon { limit, .. } = &owner {
            limit.count(&clients);
        }
        Self {
            root,
            owner,
            clients,
            configs: servers::merged(&runtime_config.servers),
            runtime_config,
            watcher: OnceCell::new(),
            markers: OnceLock::new(),
            stamps: tokio::sync::Mutex::default(),
        }
    }

    fn pool(&self) -> MutexGuard<'_, HashMap<ServerId, ClientState>> {
        self.clients.lock().expect("client pool lock poisoned")
    }

    /// The pooled client of a server, starting one when there is none.
    ///
    /// A client whose process has exited, or whose server was started under
    /// other ignore rules, is replaced. Concurrent callers share
    /// one start; the caller that triggered it receives its error, and a caller
    /// that only waited on a failed start makes its own attempt.
    async fn client_of(self: &Arc<Self>, server: ServerId) -> Result<Arc<LspClient>, LspError> {
        crate::infra::deadline::run(
            self.runtime_config.request_timeout(),
            self.client_of_inner(server),
        )
        .await
    }

    async fn client_of_inner(
        self: &Arc<Self>,
        server: ServerId,
    ) -> Result<Arc<LspClient>, LspError> {
        let command = match &self.owner {
            PoolOwner::Daemon { limit, .. } => Some(limit.running_command()),
            PoolOwner::OneCommand => None,
        };
        if let Some(command) = &command {
            let caught_up = || self.catch_up();
            command.caught_up.get_or_try_init(caught_up).await?;
        }
        loop {
            let pooled = self.pool().get(&server).map(|state| match state {
                ClientState::Live { client } => {
                    if let Some(command) = &command {
                        command.hold(client);
                    }
                    Ok(Arc::clone(client))
                }
                ClientState::Initializing(done) => Err(done.clone()),
            });

            match pooled {
                Some(Ok(client)) => {
                    if !client.is_running().await {
                        self.retire(server, &client);
                    } else if !client.follows_ignore_rules().await {
                        self.withdraw(server, &client);
                    } else {
                        client.hear_of_changes().await?;
                        return Ok(client);
                    }
                    continue;
                }
                Some(Err(mut starting)) => {
                    let _ = starting.changed().await;
                    continue;
                }
                None => {}
            }

            // Resolution is the only install gate: an executable we can
            // resolve is "installed", and spawning it is the truth test. It
            // comes before the claim, so a server that is not installed takes
            // no other's place.
            let launch = self
                .config(server.language)
                .ok_or_else(|| LspError::UnsupportedLanguage(format!("{:?}", server.language)))?
                .launch(&self.root)?;
            let Some(slot) = self.claim(server, command.clone()) else {
                continue;
            };
            let limit = self.runtime_config.request_timeout();
            return match tokio::spawn(crate::infra::deadline::scope(limit, slot.run(launch))).await
            {
                Ok(started) => started,
                Err(e) => std::panic::resume_unwind(e.into_panic()),
            };
        }
    }

    /// Claim the entry for a new start, unless another caller holds it.
    fn claim(
        self: &Arc<Self>,
        server: ServerId,
        command: Option<Arc<Command>>,
    ) -> Option<StartSlot> {
        let (done, starting) = watch::channel(());
        match self.pool().entry(server) {
            Entry::Occupied(_) => return None,
            Entry::Vacant(entry) => entry.insert(ClientState::Initializing(starting)),
        };
        Some(StartSlot {
            manager: Arc::clone(self),
            server,
            done,
            command,
        })
    }

    /// Drop a pooled client whose server exited, unless it was already
    /// replaced.
    fn retire(&self, server: ServerId, dead: &Arc<LspClient>) {
        if self.withdraw(server, dead) {
            tracing::warn!("{server} exited; starting a new one");
        }
    }

    /// Take `client` out of the pool if it is still the one pooled for
    /// `server`.
    fn withdraw(&self, server: ServerId, client: &Arc<LspClient>) -> bool {
        let mut clients = self.pool();
        let pooled = matches!(
            clients.get(&server),
            Some(ClientState::Live { client: pooled }) if Arc::ptr_eq(pooled, client)
        );
        if pooled {
            clients.remove(&server);
        }
        pooled
    }

    /// Start `server`, handing its client to `admit` before the server is told
    /// `initialized` (`LspClient::start`).
    async fn spawn_server(
        self: &Arc<Self>,
        server: ServerId,
        launch: &ServerLaunch,
        admit: impl FnOnce(&Arc<LspClient>),
    ) -> Result<Arc<LspClient>, LspError> {
        let offers_file_watching = match &self.owner {
            PoolOwner::OneCommand => true,
            PoolOwner::Daemon { runtime_dir, .. } => self.watch_workspace(runtime_dir).await,
        };
        let client = LspClient::new(
            server,
            self.root.clone(),
            Arc::clone(&self.runtime_config),
            offers_file_watching,
        );
        crate::infra::deadline::run(
            self.runtime_config.request_timeout(),
            client.start(launch, || admit(&client)),
        )
        .await?;

        tracing::info!("{server} started");
        Ok(client)
    }

    /// Whether the workspace is watched, starting the watch if it is not yet.
    /// A server that answers for as long as this pool stands is offered file
    /// watching only while a watch stands behind it, because a server offered
    /// it leaves the watching to the client.
    async fn watch_workspace(self: &Arc<Self>, runtime_dir: &Path) -> bool {
        let mut installed = None;
        let started = self
            .watcher
            .get_or_try_init(|| async {
                let (root, runtime_dir) = (self.root.clone(), runtime_dir.to_path_buf());
                let start = move || {
                    let (mut watcher, events, watch_root) = WorkspaceWatcher::start(&root)?;
                    let markers = Arc::new(watcher.watch_markers(&runtime_dir)?);
                    let stamps = Stamps::read(&root);
                    Ok::<_, notify::Error>((watcher, (events, watch_root, markers, stamps)))
                };
                let (watcher, rest) = tokio::task::spawn_blocking(start)
                    .await
                    .unwrap_or_else(|e| std::panic::resume_unwind(e.into_panic()))?;
                installed = Some(rest);
                Ok::<_, notify::Error>(Mutex::new(watcher))
            })
            .await;
        // Forwarding begins once the watcher is in place to follow what the
        // events report; until then they wait in the channel.
        if let Some((events, watch_root, markers, stamps)) = installed {
            *self.stamps.lock().await = Some(stamps);
            tokio::spawn(forward_file_changes(
                Arc::downgrade(self),
                events,
                watch_root,
                Arc::clone(&markers),
            ));
            let _ = self.markers.set(markers);
        }
        match started {
            Ok(_) => true,
            Err(e) => {
                tracing::warn!(
                    "Cannot watch {} ({e}); language servers will not see files change on disk",
                    self.root.display()
                );
                false
            }
        }
    }

    /// Wait until the servers are told what changed on disk before this call, so
    /// that a command run right after an edit is answered from it. Nothing is
    /// watched before the first server starts, which reads the disk as it is.
    async fn catch_up(self: &Arc<Self>) -> Result<(), LspError> {
        if let Some(markers) = self.markers.get() {
            markers.catch_up().await?;
            self.pass_on(Vec::new(), true).await;
        }
        Ok(())
    }

    /// Tell the servers what was `reported` of the files that are no source of the
    /// project, as what a build writes, and how the sources differ from what they were
    /// told last: asked for by a command, or where a report is of one. Returns whether a
    /// server was to hear any of the former, which nothing else tells of.
    async fn pass_on(self: &Arc<Self>, reported: Vec<FileChange>, is_asked: bool) -> bool {
        let this = Arc::clone(self);
        // It ends whoever stops waiting: what differs is found once.
        let passing = tokio::spawn(async move {
            let mut held = this.stamps.lock().await;
            let Some(mut stamps) = held.take() else {
                return false;
            };
            let (stamps, others, differing) = tokio::task::spawn_blocking(move || {
                let (others, of_sources): (Vec<_>, Vec<_>) =
                    (reported.into_iter()).partition(|change| stamps.leave_out(&change.path));
                let differing = match is_asked || !of_sources.is_empty() {
                    true => stamps.compare(),
                    false => Vec::new(),
                };
                (stamps, others, differing)
            })
            .await
            .unwrap_or_else(|e| std::panic::resume_unwind(e.into_panic()));
            *held = Some(stamps);
            let mut clients = this.pooled_clients().into_iter();
            let is_heard = clients.any(|(_, client)| client.watches(&others));
            this.apply_file_changes([differing, others].concat());
            is_heard
        });
        (passing.await).unwrap_or_else(|e| std::panic::resume_unwind(e.into_panic()))
    }

    /// Keep the watch over what a batch reports: follow what changed and
    /// report the files of each directory that appeared
    /// (`WorkspaceWatcher::follow`), and watch the tree afresh after a loss.
    fn follow(&self, mut batch: Batch, watch_root: &Path) -> Batch {
        let Some(watcher) = self.watcher.get() else {
            return batch;
        };
        let mut watcher = watcher.lock().expect("watcher lock poisoned");
        watcher.follow(&mut batch.changes, watch_root, &self.root);
        if batch.is_short
            && let Err(e) = watcher.rewatch(watch_root)
        {
            tracing::warn!(
                "Cannot watch {} again ({e}); language servers will not see every file \
                 change on disk",
                self.root.display()
            );
        }
        batch
    }

    fn apply_file_changes(&self, changes: Vec<FileChange>) {
        if changes.is_empty() {
            return;
        }
        super::client::note_workspace_content_changed();
        for (server, client) in self.pooled_clients() {
            if client.is_outdated_by(&changes) {
                // It stops with the last request it is answering, and
                // the next one starts another.
                self.withdraw(server, &client);
            } else {
                client.did_change_watched_files(&changes);
            }
        }
    }

    /// Stop the servers that were not told of a change that nothing tells of again.
    async fn start_over(&self) {
        tracing::warn!(
            "File watcher lost events under {}; restarting language servers",
            self.root.display()
        );
        super::client::note_workspace_content_changed();
        // A start still in flight is spared, in the pool or not: its server has
        // registered no file watcher, so none of the lost events was its to receive.
        self.stop(ClientState::follows_the_disk).await;
    }

    async fn shutdown_client(&self, server: ServerId) -> Result<(), LspError> {
        let client = self.pool().remove(&server).and_then(|state| state.client());

        if let Some(client) = client {
            client.shutdown().await?;
            tracing::info!("{server} stopped");
        }

        Ok(())
    }

    pub async fn restart_client(
        self: &Arc<Self>,
        server: ServerId,
    ) -> Result<Arc<LspClient>, LspError> {
        let environment = match self.peek_client(server) {
            Some(client) => client.environment(),
            None => Environment::current(),
        };
        if let Err(e) = self.shutdown_client(server).await {
            tracing::warn!("Error shutting down the {server} before restart: {e}");
        }
        tracing::info!("{server} restarting");
        environment::scope(environment, self.client_of(server)).await
    }

    pub async fn shutdown_all(&self) {
        self.stop(|_| true).await;
    }

    pub(crate) fn has_pending_start(&self) -> bool {
        self.pool()
            .values()
            .any(|state| matches!(state, ClientState::Initializing(_)))
    }

    /// Take every entry `which` selects out of the pool and stop its server.
    async fn stop(&self, mut which: impl FnMut(&ClientState) -> bool) -> usize {
        let stopping: Vec<Arc<LspClient>> = self
            .pool()
            .extract_if(|_, state| which(state))
            .filter_map(|(_, state)| state.client())
            .collect();

        let count = stopping.len();
        stop_servers(stopping).await;
        count
    }

    pub async fn cleanup_idle(&self, timeout: Duration) -> usize {
        self.stop(|state| match state {
            ClientState::Live { client } => client
                .unused_since()
                .is_some_and(|since| since.elapsed() > timeout),
            ClientState::Initializing(_) => false,
        })
        .await
    }

    /// The client of a server that is running; never starts one.
    pub fn peek_client(&self, server: ServerId) -> Option<Arc<LspClient>> {
        self.pool().get(&server).and_then(|state| state.client())
    }

    /// The clients of those of `language`'s servers that are running.
    pub fn peek_clients(&self, language: Language) -> Vec<Arc<LspClient>> {
        let pooled = self.pooled_clients().into_iter();
        let of_language = pooled.filter(|(server, _)| server.language == language);
        of_language.map(|(_, client)| client).collect()
    }

    pub fn supported_languages(&self) -> Vec<Language> {
        self.configs.keys().copied().collect()
    }

    pub async fn running_servers(&self) -> Vec<ServerId> {
        let candidates = self.pooled_clients();

        let mut running = Vec::new();
        for (server, client) in candidates {
            if client.is_running().await {
                running.push(server);
            }
        }
        running
    }

    pub async fn unhealthy_servers(&self) -> Vec<ServerId> {
        let candidates = self.pooled_clients();

        let mut unhealthy = Vec::new();
        for (server, client) in candidates {
            if !client.health_check().await {
                unhealthy.push(server);
            }
        }
        unhealthy
    }

    fn pooled_clients(&self) -> Vec<(ServerId, Arc<LspClient>)> {
        self.pool()
            .iter()
            .filter_map(|(server, state)| state.client().map(|c| (*server, c)))
            .collect()
    }

    pub fn root(&self) -> &PathBuf {
        &self.root
    }

    pub fn runtime_config(&self) -> &crate::config::LspRuntimeConfig {
        &self.runtime_config
    }

    pub fn config(&self, language: Language) -> Option<&ServerConfig> {
        self.configs.get(&language)
    }

    pub async fn execute_with_retry<F, T, Fut>(
        self: &Arc<Self>,
        server: ServerId,
        op: F,
    ) -> Result<T, LspError>
    where
        F: Fn(Arc<LspClient>) -> Fut,
        Fut: Future<Output = Result<T, LspError>>,
    {
        use crate::infra::retry::{RetryConfig, with_retry};

        let began = std::time::Instant::now();
        let outcome = crate::infra::deadline::run(
            self.runtime_config.request_timeout(),
            with_retry(&RetryConfig::default(), || async {
                let answer = loop {
                    let client = self.client_of(server).await?;
                    let answer = op(Arc::clone(&client)).await;
                    if !matches!(answer, Err(LspError::ServerStart(_))) {
                        break answer;
                    }
                    // It runs and serves nothing, for a reason that another may
                    // not meet: one started before this is replaced now, and the
                    // next command replaces one started for it.
                    self.withdraw(server, &client);
                    if client.created() > began {
                        break answer;
                    }
                };
                match answer {
                    Ok(result) => Ok(result),
                    Err(e) if e.needs_restart() && self.runtime_config.auto_restart => {
                        tracing::warn!("{server} error, restarting: {e}");
                        Err(e)
                    }
                    Err(e) => Err(e),
                }
            }),
        )
        .await;
        match outcome {
            Err(LspError::Timeout(mut timed_out)) => {
                timed_out.unread = self.unread_input(server, began);
                Err(LspError::Timeout(timed_out))
            }
            outcome => outcome,
        }
    }

    /// The input `server` has left unread since `began`, where
    /// this pool keeps its servers until stopped. A server that will not
    /// read is then kept, and every request meets it until the project is
    /// restarted; a pool that answers one command and exits takes it down
    /// with it, and the next command starts another.
    fn unread_input(&self, server: ServerId, began: std::time::Instant) -> Option<UnreadInput> {
        if matches!(self.owner, PoolOwner::OneCommand) {
            return None;
        }
        let untaken = self.peek_client(server)?.input_untaken_since(began)?;
        Some(UnreadInput {
            language: server.language,
            secs: untaken.as_secs(),
        })
    }
}

/// Stop servers that have left their pools, all of them at once.
pub(super) async fn stop_servers(clients: Vec<Arc<LspClient>>) {
    join_all(clients.into_iter().map(|client| async move {
        let language = client.language();
        match client.shutdown().await {
            Ok(()) => tracing::info!("{language:?} language server stopped"),
            Err(e) => tracing::warn!("Error shutting down {language:?} server: {e}"),
        }
    }))
    .await;
}

/// Forward each batch of watcher events to the pool until the watcher or the
/// pool is gone. Holds the pool weakly, so an idle project is not kept alive
/// by its own watch.
async fn forward_file_changes(
    manager: Weak<LspManager>,
    mut events: mpsc::UnboundedReceiver<RawEvent>,
    watch_root: PathBuf,
    markers: Arc<Markers>,
) {
    // Since a marker last passed: whether reports were lost, and whether a server was to
    // hear of a file that is no source. Those lost may have been of one, as where
    // packages are installed, and the sources are compared whatever is reported.
    let (mut is_short, mut is_heard) = (false, false);
    while let Some(first) = events.recv().await {
        let mut batch = vec![first];
        while let Ok(next) = events.try_recv() {
            batch.push(next);
        }
        let Some(manager) = manager.upgrade() else {
            break;
        };
        let marker = markers.last_in(&batch);
        let reduced = super::watch::reduce(batch, &watch_root, &manager.root);
        let following = Arc::clone(&manager);
        let root = watch_root.clone();
        let followed = tokio::task::spawn_blocking(move || following.follow(reduced, &root))
            .await
            .unwrap_or_else(|e| std::panic::resume_unwind(e.into_panic()));
        is_short |= followed.is_short;
        is_heard |= manager.pass_on(followed.changes, followed.is_short).await;
        if is_short && is_heard {
            manager.start_over().await;
            (is_short, is_heard) = (false, false);
        }
        if let Some(marker) = marker {
            markers.pass(marker);
            (is_short, is_heard) = (false, false);
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    impl LspManager {
        async fn of_symbols(
            self: &Arc<Self>,
            language: Language,
        ) -> Result<Arc<LspClient>, LspError> {
            self.client_of(ServerId::symbols(language)).await
        }
    }

    /// An idle limit no pause between two steps of a test reaches, however
    /// loaded the machine. A test that needs a client, project or daemon
    /// idle past it moves the last use back (`LspClient::age_use`) rather
    /// than waiting for it.
    pub(crate) const IDLE_LIMIT: Duration = Duration::from_secs(60);

    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_sends_exit_to_all_servers_before_waiting_for_processes() {
        let root = tempfile::tempdir().unwrap();
        let release = root.path().join("release");
        let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/lsp/configuration_server.py");
        // The order is read from what ran, so no shutdown bound may end before
        // this test's own wait does, however long a loaded machine takes to
        // schedule a server's answer or its exit.
        let progress = Duration::from_secs(2 * server_lifetime::START_BUDGET_SECS);
        let mut config = crate::config::LspRuntimeConfig::default();
        config.shutdown_wait = progress;
        config.exit_wait = progress;
        for language in [Language::Python, Language::Go] {
            config.servers.insert(
                language.lsp_id().into(),
                crate::models::config::ServerOverride {
                    command: Some("python3".into()),
                    args: Some(vec![
                        fixture.display().to_string(),
                        "--shutdown-barrier".into(),
                        root.path().join(language.lsp_id()).display().to_string(),
                        release.display().to_string(),
                    ]),
                    ..Default::default()
                },
            );
        }
        let manager = Arc::new(LspManager::new(
            root.path().to_path_buf(),
            Arc::new(config),
            PoolOwner::OneCommand,
        ));
        let python = manager.of_symbols(Language::Python).await.unwrap();
        let go = manager.of_symbols(Language::Go).await.unwrap();
        let stopping = tokio::spawn({
            let manager = Arc::clone(&manager);
            async move { manager.shutdown_all().await }
        });
        let told = tokio::time::timeout(progress, async {
            while !root.path().join("python").exists() || !root.path().join("go").exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        // A server holds in `exit` until released, so both still run when
        // both were told before the pool waited on either. Told one after
        // the other, the first was stopped before the second heard, so the
        // order is read from what ran rather than from how fast it acted.
        let both_held = told.is_ok()
            && ["python", "go"].into_iter().all(|server| {
                let pid = std::fs::read_to_string(root.path().join(server)).unwrap();
                std::process::Command::new("kill")
                    .args(["-0", pid.trim()])
                    .status()
                    .unwrap()
                    .success()
            });
        std::fs::write(release, "").unwrap();
        tokio::time::timeout(progress, stopping)
            .await
            .unwrap()
            .unwrap();
        assert!(
            both_held,
            "every server must receive exit before waiting for process termination"
        );
        assert!(!python.is_running().await);
        assert!(!go.is_running().await);
    }

    #[tokio::test]
    async fn idle_cleanup_never_removes_initializing_clients() {
        let manager = LspManager::new(
            PathBuf::from("/test"),
            Arc::default(),
            PoolOwner::OneCommand,
        );
        let (starting, done) = watch::channel(());
        manager.pool().insert(
            ServerId::symbols(Language::Go),
            ClientState::Initializing(done),
        );
        assert_eq!(manager.cleanup_idle(Duration::ZERO).await, 0);
        assert!(matches!(
            manager.pool().get(&ServerId::symbols(Language::Go)),
            Some(ClientState::Initializing(_))
        ));
        drop(starting);
    }

    /// A stand-in language server that records its pid and, like a real
    /// server, ignores stdin EOF — so a process that goes away was stopped
    /// by the client, never by its own shutdown logic. `exits` is the one
    /// exception, for a test about the pool rather than about stopping.
    /// Each keeps its stdout open for as long as it runs (`3>&1`), since the
    /// client takes a closed stdout for a server that exited. `deaf` stops
    /// reading a while before it answers `initialize`, so the client's `initialized`
    /// meets a closed pipe: a child that another test forks holds every pipe of this
    /// process until it runs its program. `stall` is `watch` reading nothing after it
    /// registers until the test resumes it ([`FakeServer::resume`]), as a
    /// server busy with one long request reads nothing. `record` writes
    /// down everything it is sent. Any of them holds its answer while the test
    /// holds the start ([`FakeServer::hold`]).
    #[cfg(unix)]
    pub(crate) mod server_lifetime {
        use super::*;
        use crate::infra::lsp::protocol::FileChangeType;
        use crate::infra::lsp::watch::{FileChange, PathKind};
        use std::time::Duration;

        /// The start budget the fakes run under. Generous enough for a shell
        /// script to start on a loaded machine; only a test that waits out a
        /// hanging start pays it in full. Every wait for the pool to make
        /// progress, or for its processes to go, allows twice that: a start
        /// outlives the caller that launched it by up to a budget.
        pub(crate) const START_BUDGET_SECS: u64 = 10;

        /// The budget of a test that waits a hanging start or an unanswered
        /// request out in full, short so the wait costs the suite little. An
        /// idle machine starts the fake within milliseconds; a loaded one
        /// can take longer than this, so a test that waits out a start runs
        /// through [`waited_out`], and one that waits out a request starts
        /// its server under [`START_BUDGET_SECS`] and holds only the request
        /// to this budget.
        const WAITED_OUT_SECS: u64 = 3;

        const FAKE_SERVER: &str = r#"#!/bin/sh
case "$1" in
  version|--version) echo "${NODE_OPTIONS:-fake-ls 1.0}"; exit 0 ;;
esac
echo $$ >> "$1"
if [ "$2" = env ]; then
  printf '%s\n%s\n%s\n' "$NODE_OPTIONS" "$PATH" "$HOME" > "$4"
  [ "$NODE_OPTIONS" = --max-old-space-size=2048 ] || exit 1
fi
case "$2" in
  reject) body='{"jsonrpc":"2.0","id":1,"error":{"code":-32603,"message":"no workspace"}}' ;;
  serve|watch|stall|exits|deaf|env|record) body='{"jsonrpc":"2.0","id":1,"result":{"capabilities":{}}}' ;;
  hang) exec sleep 600 ;;
esac
IFS= read -r _
[ "$3" = 0 ] || sleep "$3"
while [ -e "${1%/*}/hold" ]; do sleep 0.05; done
[ "$2" = deaf ] && exec 0<&- && sleep 0.2
printf 'Content-Length: %s\r\n\r\n%s' "${#body}" "$body"
[ "$2" = record ] && exec cat 3>&1 >"$4"
if [ "$2" = watch ] || [ "$2" = stall ]; then
  body='{"jsonrpc":"2.0","id":"w1","method":"client/registerCapability","params":{"registrations":[{"id":"go-files","method":"workspace/didChangeWatchedFiles","registerOptions":{"watchers":[{"globPattern":"**/*.go"}]}}]}}'
  printf 'Content-Length: %s\r\n\r\n%s' "${#body}" "$body"
  [ "$2" = stall ] && while [ ! -e "${1%/*}/resume" ]; do sleep 0.05; done
  exec cat 3>&1 >"$4"
fi
[ "$2" = exits ] && exec cat 3>&1 >/dev/null
exec sleep 600
"#;

        pub(crate) struct FakeServer {
            pub(crate) dir: tempfile::TempDir,
            runtime_dir: tempfile::TempDir,
        }

        impl FakeServer {
            pub(crate) fn new() -> Self {
                use std::os::unix::fs::PermissionsExt;
                let dir = tempfile::tempdir().unwrap();
                let script = dir.path().join("fake-ls");
                std::fs::write(&script, FAKE_SERVER).unwrap();
                std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
                let runtime_dir = tempfile::tempdir().unwrap();
                Self { dir, runtime_dir }
            }

            /// A pool whose Go server is the fake, answering `initialize`
            /// per `behavior` after `delay_secs`.
            fn manager(&self, behavior: &str, delay_secs: u32) -> Arc<LspManager> {
                self.manager_watching(behavior, delay_secs, self.daemon(&ServerLimit::new(1)))
            }

            /// The owner of a pool that shares `limit`.
            fn daemon(&self, limit: &Arc<ServerLimit>) -> PoolOwner {
                PoolOwner::Daemon {
                    limit: Arc::clone(limit),
                    runtime_dir: self.runtime_dir.path().to_path_buf(),
                }
            }

            fn manager_watching(
                &self,
                behavior: &str,
                delay_secs: u32,
                owner: PoolOwner,
            ) -> Arc<LspManager> {
                let budget = START_BUDGET_SECS + u64::from(delay_secs);
                self.budgeted(behavior, delay_secs, owner, budget)
            }

            fn budgeted(
                &self,
                behavior: &str,
                delay_secs: u32,
                owner: PoolOwner,
                budget_secs: u64,
            ) -> Arc<LspManager> {
                let mut config = crate::models::config::SymoraConfig::default();
                config.lsp.timeout_secs = budget_secs;
                config
                    .lsp
                    .servers
                    .insert("go".to_string(), self.server(behavior, delay_secs));
                Arc::new(LspManager::new(
                    self.dir.path().to_path_buf(),
                    Arc::new(crate::config::LspRuntimeConfig::from(&config)),
                    owner,
                ))
            }

            /// A daemon's pool that shares `limit`.
            fn sharing(&self, limit: &Arc<ServerLimit>) -> Arc<LspManager> {
                self.manager_watching("serve", 0, self.daemon(limit))
            }

            pub(crate) fn server(
                &self,
                behavior: &str,
                delay_secs: u32,
            ) -> crate::models::config::ServerOverride {
                crate::models::config::ServerOverride {
                    command: Some(self.dir.path().join("fake-ls").display().to_string()),
                    args: Some(vec![
                        self.dir.path().join("pids").display().to_string(),
                        behavior.to_string(),
                        delay_secs.to_string(),
                        self.received().display().to_string(),
                    ]),
                    tier: None,
                    env: None,
                    ..Default::default()
                }
            }

            /// Keep every server started from now on from answering
            /// `initialize` until [`Self::release`], so its start is in flight
            /// for as long as the test needs it to be.
            fn hold(&self) {
                std::fs::write(self.dir.path().join("hold"), "").unwrap();
            }

            fn release(&self) {
                std::fs::remove_file(self.dir.path().join("hold")).unwrap();
            }

            /// Let a `stall` server read its input again.
            fn resume(&self) {
                std::fs::write(self.dir.path().join("resume"), "").unwrap();
            }

            /// The ids of the requests the client told a recording server
            /// it cancelled, in the order it told them.
            fn cancelled_ids(&self) -> Vec<u64> {
                let received = std::fs::read_to_string(self.received()).unwrap_or_default();
                let marker = "\"method\":\"$/cancelRequest\",\"params\":{\"id\":";
                received
                    .match_indices(marker)
                    .map(|(at, _)| {
                        let digits: String = received[at + marker.len()..]
                            .chars()
                            .take_while(char::is_ascii_digit)
                            .collect();
                        digits.parse().unwrap()
                    })
                    .collect()
            }

            /// Everything the client wrote to a `watch` server after it
            /// registered its watcher.
            fn received(&self) -> PathBuf {
                self.dir.path().join("received")
            }

            async fn until_received(&self, needle: &str) {
                while !std::fs::read_to_string(self.received())
                    .unwrap_or_default()
                    .contains(needle)
                {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }

            fn pids(&self) -> Vec<u32> {
                std::fs::read_to_string(self.dir.path().join("pids"))
                    .unwrap_or_default()
                    .lines()
                    .map(|line| line.parse().unwrap())
                    .collect()
            }

            /// The process state `ps` reports, empty once the pid is reaped.
            /// A `ps` that cannot run would read as every process reaped.
            fn stat(pid: u32) -> String {
                let out = std::process::Command::new("ps")
                    .args(["-o", "stat=", "-p", &pid.to_string()])
                    .output()
                    .expect("ps observes the fake server's processes");
                String::from_utf8_lossy(&out.stdout).trim().to_string()
            }

            fn alive(pid: u32) -> bool {
                !Self::stat(pid).is_empty()
            }

            /// Whether a server this fake was asked to run got far enough to
            /// record itself.
            fn started(&self) -> bool {
                !self.pids().is_empty()
            }

            /// Whether a server this fake started is still running.
            pub(crate) fn serving(&self) -> bool {
                self.pids().into_iter().any(Self::alive)
            }

            async fn kill(pid: u32) {
                std::process::Command::new("kill")
                    .args(["-9", &pid.to_string()])
                    .status()
                    .unwrap();
                while !Self::stat(pid).is_empty() && !Self::stat(pid).starts_with('Z') {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }

            /// Every server this fake ever started has exited AND been
            /// reaped — a zombie still counts as a leak.
            pub(crate) async fn assert_all_gone(&self) {
                let pids = self.pids();
                assert!(!pids.is_empty(), "the fake server never started");
                let deadline =
                    tokio::time::Instant::now() + Duration::from_secs(2 * START_BUDGET_SECS);
                while pids.iter().any(|pid| Self::alive(*pid)) {
                    assert!(
                        tokio::time::Instant::now() < deadline,
                        "server processes outlived their handles: {:?}",
                        pids.iter()
                            .filter(|pid| Self::alive(**pid))
                            .collect::<Vec<_>>()
                    );
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }
        }

        /// Runs `scenario` under [`WAITED_OUT_SECS`] and, when it returns
        /// `false` because its fake had not [started](FakeServer::started)
        /// while there was budget left, once more under [`START_BUDGET_SECS`].
        /// The scenario judges that from the fake, never from what the pool
        /// answered, so a pool that gives up before its server starts fails
        /// under either budget.
        async fn waited_out(scenario: impl AsyncFn(u64) -> bool) {
            if !scenario(WAITED_OUT_SECS).await {
                assert!(
                    scenario(START_BUDGET_SECS).await,
                    "the start ended before its server recorded itself, \
                     even under the full start budget"
                );
            }
        }

        /// A command that asked `manager` for its server and runs until it is
        /// [ended](end), as one between two of its requests does.
        async fn asking(
            limit: &Arc<ServerLimit>,
            manager: &Arc<LspManager>,
        ) -> (Arc<LspClient>, tokio::task::JoinHandle<()>) {
            let (given, client) = tokio::sync::oneshot::channel();
            let (limit, manager) = (Arc::clone(limit), Arc::clone(manager));
            let command = tokio::spawn(async move {
                let asked = async {
                    let client = manager.of_symbols(Language::Go).await.unwrap();
                    given.send(client).ok().unwrap();
                    std::future::pending().await
                };
                limit.one_command(asked).await
            });
            (bounded(client).await.unwrap(), command)
        }

        async fn end(command: tokio::task::JoinHandle<()>) {
            command.abort();
            assert!(command.await.unwrap_err().is_cancelled());
        }

        async fn bounded<T>(future: impl std::future::Future<Output = T>) -> T {
            tokio::time::timeout(Duration::from_secs(2 * START_BUDGET_SECS), future)
                .await
                .expect("the pool stopped making progress")
        }

        #[tokio::test]
        async fn server_env_reaches_manager_and_workspace_probe() {
            let fake = FakeServer::new();
            let mut config = crate::models::config::SymoraConfig::default();
            let mut server = fake.server("env", 0);
            server.env = Some(std::collections::BTreeMap::from([
                (
                    "NODE_OPTIONS".to_string(),
                    "--max-old-space-size=2048".to_string(),
                ),
                ("HOME".to_string(), "/server-home".to_string()),
            ]));
            config.lsp.servers.insert("go".to_string(), server);
            let runtime = Arc::new(crate::config::LspRuntimeConfig::from(&config));
            let manager = Arc::new(LspManager::new(
                fake.dir.path().to_path_buf(),
                Arc::clone(&runtime),
                PoolOwner::OneCommand,
            ));
            let client = bounded(manager.of_symbols(Language::Go)).await.unwrap();
            let expected = format!(
                "--max-old-space-size=2048\n{}\n/server-home\n",
                std::env::var("PATH").unwrap()
            );
            assert_eq!(std::fs::read_to_string(fake.received()).unwrap(), expected);
            client.shutdown().await.unwrap();
            std::fs::remove_file(fake.received()).unwrap();
            let launch = manager
                .config(Language::Go)
                .unwrap()
                .launch(fake.dir.path())
                .unwrap();
            assert!(
                crate::infra::lsp::health::serves_workspace(
                    Language::Go,
                    &launch,
                    fake.dir.path(),
                    runtime,
                    Duration::from_secs(START_BUDGET_SECS),
                )
                .await
            );
            assert_eq!(std::fs::read_to_string(fake.received()).unwrap(), expected);
            assert_eq!(fake.pids().len(), 2);
        }

        #[test]
        fn server_env_reaches_version_probe() {
            let fake = FakeServer::new();
            let mut server = fake.server("env", 0);
            server.env = Some(std::collections::BTreeMap::from([(
                "NODE_OPTIONS".to_string(),
                "--max-old-space-size=2048".to_string(),
            )]));
            let servers = servers::merged(&std::collections::BTreeMap::from([(
                "go".to_string(),
                server,
            )]));
            assert_eq!(
                servers[&Language::Go]
                    .probe_version(fake.dir.path())
                    .as_deref(),
                Some("--max-old-space-size=2048")
            );
        }

        #[tokio::test]
        async fn idle_cleanup_spares_a_server_until_the_last_command_that_asked_it_ends() {
            let fake = FakeServer::new();
            let limit = ServerLimit::new(1);
            let manager = fake.sharing(&limit);
            let (client, first) = asking(&limit, &manager).await;
            let (_, second) = asking(&limit, &manager).await;
            client.age_use(2 * IDLE_LIMIT);
            assert_eq!(manager.cleanup_idle(Duration::ZERO).await, 0);
            end(first).await;
            assert_eq!(manager.cleanup_idle(Duration::ZERO).await, 0);
            assert!(client.is_running().await);
            end(second).await;
            // Idle from the command's end, not from its request.
            assert_eq!(manager.cleanup_idle(IDLE_LIMIT).await, 0);
            client.age_use(2 * IDLE_LIMIT);
            manager
                .peek_client(ServerId::symbols(Language::Go))
                .unwrap();
            assert_eq!(bounded(manager.cleanup_idle(IDLE_LIMIT)).await, 1);
            fake.assert_all_gone().await;
        }

        #[tokio::test]
        async fn idle_cleanup_stops_and_replaces_an_unused_server() {
            let fake = FakeServer::new();
            let manager = fake.manager("serve", 0);
            let client = bounded(manager.of_symbols(Language::Go)).await.unwrap();
            assert_eq!(bounded(manager.cleanup_idle(Duration::ZERO)).await, 1);
            assert!(!client.is_running().await);
            let replacement = bounded(manager.of_symbols(Language::Go)).await.unwrap();
            assert!(!Arc::ptr_eq(&client, &replacement));
            assert!(replacement.is_running().await);
            assert_eq!(fake.pids().len(), 2);
            drop((client, replacement, manager));
            fake.assert_all_gone().await;
        }

        #[tokio::test]
        async fn a_start_over_the_limit_first_stops_the_server_unused_longest() {
            let fakes = [(); 3].map(|()| FakeServer::new());
            let limit = ServerLimit::new(2);
            let managers = fakes.each_ref().map(|fake| fake.sharing(&limit));
            for asked in [0, 1, 0, 2] {
                bounded(managers[asked].of_symbols(Language::Go))
                    .await
                    .unwrap();
            }
            assert_eq!(
                fakes.each_ref().map(FakeServer::serving),
                [true, false, true]
            );
        }

        #[tokio::test]
        async fn a_server_a_package_link_outdates_is_kept_for_its_callers_alone() {
            let fake = FakeServer::new();
            let mut config = crate::models::config::SymoraConfig::default();
            config.lsp.timeout_secs = START_BUDGET_SECS;
            let typescript = fake.server("serve", 0);
            config.lsp.servers.insert("typescript".into(), typescript);
            let manager = Arc::new(LspManager::new(
                fake.dir.path().to_path_buf(),
                Arc::new(crate::config::LspRuntimeConfig::from(&config)),
                fake.daemon(&ServerLimit::new(1)),
            ));
            let linked = vec![FileChange {
                path: fake.dir.path().join("node_modules/core"),
                change: FileChangeType::Created,
                kind: PathKind::File,
            }];
            let asked = bounded(manager.of_symbols(Language::TypeScript))
                .await
                .unwrap();
            manager.apply_file_changes(linked);
            let next = bounded(manager.of_symbols(Language::TypeScript))
                .await
                .unwrap();
            assert!(!Arc::ptr_eq(&asked, &next));
            assert!(asked.is_running().await);
            drop(asked);
            bounded(async {
                while fake
                    .pids()
                    .into_iter()
                    .filter(|pid| FakeServer::alive(*pid))
                    .count()
                    > 1
                {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await;
            assert!(next.is_running().await);
        }

        /// The rules are asked of every file they are read from, and another
        /// server is worth starting only where it would be told otherwise.
        #[tokio::test]
        async fn a_server_is_replaced_once_the_ignore_rules_it_was_started_under_change() {
            let fake = FakeServer::new();
            let root = fake.dir.path();
            let git = |args: &[&str]| {
                let status = std::process::Command::new("git")
                    .current_dir(root)
                    .args(args)
                    .status();
                assert!(status.unwrap().success(), "git {args:?}");
            };
            for dir in ["pkg/build", "pkg/made"] {
                std::fs::create_dir_all(root.join(dir)).unwrap();
            }
            std::fs::write(root.join("pkg/build/job.go"), "package build\n").unwrap();
            let manager = fake.manager("serve", 0);
            let asked = async || bounded(manager.of_symbols(Language::Go)).await.unwrap();

            let first = asked().await;
            assert!(Arc::ptr_eq(&first, &asked().await));
            git(&["init", "-q"]);
            git(&["add", "pkg"]);
            let tracked = asked().await;
            assert!(!Arc::ptr_eq(&first, &tracked));
            std::fs::write(root.join("pkg/.gitignore"), "*.log\n").unwrap();
            std::fs::write(root.join(".gitignore"), "/pkg/made/\n").unwrap();
            let ignored = asked().await;
            assert!(!Arc::ptr_eq(&tracked, &ignored));
            std::fs::write(root.join("pkg/.gitignore"), "*.log\n*.tmp\n").unwrap();
            assert!(Arc::ptr_eq(&ignored, &asked().await));
            std::fs::write(root.join("pkg/.gitignore"), "!made/\n").unwrap();
            assert!(!Arc::ptr_eq(&ignored, &asked().await));
        }

        #[tokio::test]
        async fn a_server_that_is_not_installed_takes_no_place() {
            let fake = FakeServer::new();
            let limit = ServerLimit::new(1);
            let manager = fake.sharing(&limit);
            bounded(manager.of_symbols(Language::Go)).await.unwrap();

            let absent = FakeServer::new();
            let other = absent.sharing(&limit);
            std::fs::remove_file(absent.dir.path().join("fake-ls")).unwrap();
            assert!(matches!(
                bounded(other.of_symbols(Language::Go)).await,
                Err(LspError::ServerNotInstalled { .. })
            ));
            assert!(fake.serving());
        }

        /// Its caller gave up, so no command's end is left to bring the count
        /// back when the start is done.
        #[tokio::test]
        async fn a_start_its_caller_abandoned_is_stopped_where_it_is_over_the_limit() {
            let (used, abandoned) = (FakeServer::new(), FakeServer::new());
            let limit = ServerLimit::new(1);
            let manager = used.sharing(&limit);
            let (_, running) = asking(&limit, &manager).await;

            let other = abandoned.sharing(&limit);
            abandoned.hold();
            let start = tokio::spawn({
                let (limit, other) = (Arc::clone(&limit), Arc::clone(&other));
                async move {
                    let asked = async { drop(other.of_symbols(Language::Go).await) };
                    limit.one_command(asked).await
                }
            });
            bounded(async {
                while !abandoned.started() {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await;
            end(start).await;
            abandoned.release();
            abandoned.assert_all_gone().await;
            assert!(used.serving());
            end(running).await;
            assert!(used.serving());
        }

        #[tokio::test]
        async fn a_server_that_rejects_initialize_is_terminated() {
            let fake = FakeServer::new();
            let manager = fake.manager("reject", 0);
            for _ in 0..3 {
                assert!(bounded(manager.of_symbols(Language::Go)).await.is_err());
            }
            assert_eq!(fake.pids().len(), 3);
            fake.assert_all_gone().await;
        }

        #[tokio::test]
        async fn an_abandoned_start_neither_leaks_nor_blocks_the_next_caller() {
            waited_out(async |budget| {
                let fake = FakeServer::new();
                let manager = fake.budgeted("hang", 0, fake.daemon(&ServerLimit::new(1)), budget);
                let begun = tokio::time::Instant::now();
                // Abandoned once the server has run, so the leak check below is
                // about a process that existed rather than one the start budget
                // killed before it could record itself.
                let finished = bounded(async {
                    let start = manager.of_symbols(Language::Go);
                    tokio::pin!(start);
                    loop {
                        tokio::select! {
                            result = &mut start => break Some(result),
                            () = tokio::time::sleep(Duration::from_millis(20)) => {
                                if fake.started() {
                                    break None;
                                }
                            }
                        }
                    }
                })
                .await;
                let is_waited_out = begun.elapsed() >= Duration::from_secs(budget);
                if !fake.started() || finished.is_some() && is_waited_out {
                    return false;
                }
                assert!(
                    finished.is_none(),
                    "a hanging start finished before it was abandoned"
                );

                assert!(bounded(manager.of_symbols(Language::Go)).await.is_err());
                fake.assert_all_gone().await;
                true
            })
            .await;
        }

        #[tokio::test]
        async fn a_start_outlives_the_caller_that_triggered_it() {
            let fake = FakeServer::new();
            let manager = fake.manager("serve", 1);
            let abandoned =
                tokio::time::timeout(Duration::from_millis(200), manager.of_symbols(Language::Go))
                    .await;
            assert!(abandoned.is_err());

            let client = bounded(manager.of_symbols(Language::Go)).await.unwrap();
            assert!(client.is_running().await);
            assert_eq!(
                fake.pids().len(),
                1,
                "the second caller joined the first start"
            );

            drop((client, manager));
            fake.assert_all_gone().await;
        }

        #[tokio::test]
        async fn starting_over_stops_started_servers_but_not_one_still_starting() {
            let fake = FakeServer::new();
            let manager = fake.manager("exits", 0);
            let started = bounded(manager.of_symbols(Language::Go)).await.unwrap();
            manager.start_over().await;
            assert!(!started.is_running().await, "a started server is stopped");

            fake.hold();
            let starting = tokio::spawn({
                let manager = Arc::clone(&manager);
                async move { manager.of_symbols(Language::Go).await }
            });
            bounded(async {
                while fake.pids().len() < 2 {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await;
            manager.start_over().await;
            fake.release();
            let finished = bounded(starting).await.unwrap().unwrap();

            let next = bounded(manager.of_symbols(Language::Go)).await.unwrap();
            assert!(
                Arc::ptr_eq(&finished, &next),
                "the start in flight joined the pool"
            );
            assert_eq!(fake.pids().len(), 2);

            drop((started, finished, next, manager));
            fake.assert_all_gone().await;
        }

        /// A server that registers file watchers once told `initialized`
        /// finds its client in the pool already, so no change is forwarded
        /// past it. Holding `admit` open shows whether `initialized` was
        /// written first.
        #[tokio::test]
        async fn a_server_is_told_initialized_only_once_its_client_is_admitted() {
            let fake = FakeServer::new();
            let manager = fake.manager("watch", 0);
            let received = fake.received();
            let mut told_before_admitted = None;
            let go = manager.config(Language::Go).unwrap();
            let launch = go.launch(manager.root()).unwrap();
            let client =
                bounded(
                    manager.spawn_server(ServerId::symbols(Language::Go), &launch, |_| {
                        // Long enough for the server to record anything sent to it.
                        std::thread::sleep(Duration::from_millis(300));
                        told_before_admitted = Some(
                            std::fs::read_to_string(&received)
                                .unwrap_or_default()
                                .contains("\"method\":\"initialized\""),
                        );
                    }),
                )
                .await
                .unwrap();

            assert_eq!(told_before_admitted, Some(false));
            bounded(fake.until_received("\"method\":\"initialized\"")).await;

            drop((client, manager));
            fake.assert_all_gone().await;
        }

        /// On macOS a child that another test starts as the pipe is made keeps it for
        /// good, and the handshake then succeeds. Such a start is made again.
        #[tokio::test]
        async fn a_handshake_that_fails_after_admission_leaves_no_client_pooled() {
            for _ in 0..5 {
                let fake = FakeServer::new();
                let manager = fake.manager("deaf", 0);
                let is_started = bounded(manager.of_symbols(Language::Go)).await.is_ok();
                let pooled = manager.peek_client(ServerId::symbols(Language::Go));
                let is_pooled = pooled.is_some();

                drop((pooled, manager));
                fake.assert_all_gone().await;
                if !is_started {
                    assert!(!is_pooled, "the failed start left its client in the pool");
                    return;
                }
            }
            panic!("no handshake failed");
        }

        /// A rescan stops the servers that may have missed events, and a
        /// client admitted to the pool is not one until its server is told
        /// `initialized`.
        #[tokio::test]
        async fn a_client_follows_the_disk_only_once_its_server_is_told_initialized() {
            let fake = FakeServer::new();
            let manager = fake.manager("serve", 0);
            let mut while_admitted = None;
            let go = manager.config(Language::Go).unwrap();
            let launch = go.launch(manager.root()).unwrap();
            let client = bounded(manager.spawn_server(
                ServerId::symbols(Language::Go),
                &launch,
                |client| {
                    while_admitted = Some(ClientState::live(Arc::clone(client)).follows_the_disk());
                },
            ))
            .await
            .unwrap();

            assert_eq!(while_admitted, Some(false));
            assert!(ClientState::live(Arc::clone(&client)).follows_the_disk());

            drop((client, manager));
            fake.assert_all_gone().await;
        }

        #[tokio::test]
        async fn a_dead_server_is_replaced() {
            let fake = FakeServer::new();
            let manager = fake.manager("serve", 0);
            bounded(manager.of_symbols(Language::Go)).await.unwrap();
            FakeServer::kill(fake.pids()[0]).await;

            let replacement = bounded(manager.of_symbols(Language::Go)).await.unwrap();
            assert!(replacement.is_running().await);
            assert_eq!(fake.pids().len(), 2);

            drop((replacement, manager));
            fake.assert_all_gone().await;
        }

        #[tokio::test]
        async fn a_change_on_disk_reaches_the_server_with_the_next_command() {
            let fake = FakeServer::new();
            let manager = fake.manager("watch", 0);
            let client = bounded(manager.of_symbols(Language::Go)).await.unwrap();
            bounded(fake.until_received("\"id\":\"w1\"")).await;

            std::fs::write(fake.dir.path().join("notes.txt"), "").unwrap();
            std::fs::write(fake.dir.path().join("main.go"), "package main\n").unwrap();
            bounded(manager.of_symbols(Language::Go)).await.unwrap();
            bounded(fake.until_received("main.go")).await;

            let received = std::fs::read_to_string(fake.received()).unwrap();
            assert!(received.contains("\"method\":\"workspace/didChangeWatchedFiles\""));
            assert!(
                !received.contains("notes.txt"),
                "only what the watcher registered for is sent"
            );

            drop((client, manager));
            fake.assert_all_gone().await;
        }

        /// A frame whose caller stops waiting while the server reads
        /// nothing — busy with one long request — is still written whole,
        /// and the server is still the pooled one once it reads again, and
        /// hears every change made meanwhile. Closing its input when the
        /// caller's budget ran out took it for an exited server and replaced
        /// it with a cold one. The server starts under the full start budget;
        /// only the frame's caller is held to a short one.
        #[tokio::test]
        async fn a_server_that_reads_late_is_kept_and_hears_every_change() {
            let fake = FakeServer::new();
            let manager = fake.manager("stall", 0);
            let client = bounded(manager.of_symbols(Language::Go)).await.unwrap();

            // Several times what a pipe holds (64 KiB on Linux and macOS),
            // so its caller gives up with most of it unwritten.
            let payload = format!("{}frame-end", "x".repeat(256 * 1024));
            let sent = crate::infra::deadline::scope(
                Duration::from_millis(500),
                client.notify(
                    "test/large",
                    Some(serde_json::json!({ "payload": payload })),
                ),
            );
            assert!(matches!(bounded(sent).await, Err(LspError::Timeout(_))));
            std::fs::write(fake.dir.path().join("changed.go"), "").unwrap();
            tokio::time::sleep(Duration::from_millis(500)).await;
            fake.resume();

            let again = bounded(manager.of_symbols(Language::Go)).await.unwrap();
            assert!(Arc::ptr_eq(&client, &again), "the server was replaced");
            bounded(fake.until_received("frame-end\"}}")).await;
            bounded(fake.until_received("changed.go")).await;
            assert_eq!(fake.pids().len(), 1);

            drop((client, again, manager));
            fake.assert_all_gone().await;
        }

        /// The remedy a hover's timeout carries. The pool's servers start
        /// under the full start budget; only the hover is held to the short
        /// one it is waited out under.
        async fn hover_hint(manager: &Arc<LspManager>) -> String {
            let hover =
                manager.execute_with_retry(ServerId::symbols(Language::Go), |client| async move {
                    client
                        .request::<serde_json::Value>("textDocument/hover", None)
                        .await
                });
            let error = bounded(crate::infra::deadline::scope(
                Duration::from_secs(WAITED_OUT_SECS),
                hover,
            ))
            .await
            .unwrap_err();
            let output = crate::cli::errors::OutputError::from(error);
            assert_eq!(output.code, crate::cli::errors::ErrorCode::Timeout);
            output.hint.expect("a timeout carries a remedy")
        }

        /// A request that times out while the server has taken none of its
        /// input, with input waiting for it, says so and names the restart:
        /// the server is kept, so a retry meets it again.
        #[tokio::test]
        async fn a_timeout_where_the_server_stopped_reading_names_the_restart() {
            let fake = FakeServer::new();
            let manager = fake.manager("stall", 0);
            let client = bounded(manager.of_symbols(Language::Go)).await.unwrap();
            // Several times what a pipe holds, so the watch fills it.
            let name = "n".repeat(200);
            for index in 0..400 {
                std::fs::write(fake.dir.path().join(format!("{name}{index}.go")), "").unwrap();
            }
            bounded(async {
                while client
                    .input_untaken_since(std::time::Instant::now())
                    .is_none()
                {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await;

            let hint = hover_hint(&manager).await;
            assert!(hint.contains("has taken none of its input"), "{hint}");
            assert!(hint.contains("symora daemon restart --project"), "{hint}");

            fake.resume();
            drop((client, manager));
            fake.assert_all_gone().await;
        }

        /// A request that times out while the server took what it was sent
        /// says to retry once the server is warm: nothing showed it stopped
        /// reading, only that it had not answered yet.
        #[tokio::test]
        async fn a_timeout_where_the_server_took_its_input_advises_a_retry() {
            let fake = FakeServer::new();
            let manager = fake.manager("serve", 0);
            let client = bounded(manager.of_symbols(Language::Go)).await.unwrap();

            let hint = hover_hint(&manager).await;
            assert!(hint.contains("retry once it has warmed up"), "{hint}");
            assert!(!hint.contains("restart"), "{hint}");

            drop((client, manager));
            fake.assert_all_gone().await;
        }

        /// Every abandoned request is cancelled at the server, in the order it
        /// was abandoned.
        #[tokio::test]
        async fn an_abandoned_request_is_cancelled_at_the_server() {
            // Ids: initialize 1, find-references 2, hover 3.
            let fake = FakeServer::new();
            let manager = fake.manager_watching("record", 0, PoolOwner::OneCommand);
            let client = bounded(manager.of_symbols(Language::Go)).await.unwrap();
            for method in ["textDocument/references", "textDocument/hover"] {
                let sent = format!("\"method\":\"{method}\"");
                let request = client.request::<serde_json::Value>(method, None);
                tokio::pin!(request);
                bounded(async {
                    tokio::select! {
                        _ = &mut request => panic!("{method} answered"),
                        () = fake.until_received(&sent) => {}
                    }
                })
                .await;
            }
            bounded(fake.until_received("\"params\":{\"id\":3}")).await;
            assert_eq!(fake.cancelled_ids(), [2, 3]);

            drop((client, manager));
            fake.assert_all_gone().await;
        }

        #[tokio::test]
        async fn a_tsx_file_is_opened_as_typescriptreact() {
            let fake = FakeServer::new();
            let mut config = crate::models::config::SymoraConfig::default();
            config.lsp.timeout_secs = START_BUDGET_SECS;
            config
                .lsp
                .servers
                .insert("typescript".to_string(), fake.server("watch", 0));
            let manager = Arc::new(LspManager::new(
                fake.dir.path().to_path_buf(),
                Arc::new(crate::config::LspRuntimeConfig::from(&config)),
                PoolOwner::OneCommand,
            ));
            let client = bounded(manager.of_symbols(Language::TypeScript))
                .await
                .unwrap();
            let file = fake.dir.path().join("badge.tsx");
            let content = "export const Badge = () => <span />;\n";
            std::fs::write(&file, content).unwrap();

            bounded(client.sync_document(&crate::models::lsp::path_to_uri(&file), content))
                .await
                .unwrap();
            bounded(fake.until_received("\"languageId\":\"typescriptreact\"")).await;

            drop((client, manager));
            fake.assert_all_gone().await;
        }

        #[tokio::test]
        async fn a_one_shot_pool_offers_file_watching_without_watching() {
            let fake = FakeServer::new();
            let manager = fake.manager_watching("watch", 0, PoolOwner::OneCommand);
            let client = bounded(manager.of_symbols(Language::Go)).await.unwrap();
            bounded(fake.until_received("\"didChangeWatchedFiles\":{\"dynamicRegistration\":true"))
                .await;
            bounded(fake.until_received("\"id\":\"w1\"")).await;

            assert!(manager.watcher.get().is_none());

            drop((client, manager));
            fake.assert_all_gone().await;
        }

        #[tokio::test]
        async fn a_directory_moved_in_reaches_the_server_file_by_file() {
            let fake = FakeServer::new();
            let manager = fake.manager("watch", 0);
            let client = bounded(manager.of_symbols(Language::Go)).await.unwrap();
            bounded(fake.until_received("\"id\":\"w1\"")).await;

            let outside = tempfile::tempdir().unwrap();
            std::fs::create_dir(outside.path().join("pkg")).unwrap();
            std::fs::write(outside.path().join("pkg/main.go"), "package pkg\n").unwrap();
            std::fs::rename(outside.path().join("pkg"), fake.dir.path().join("pkg")).unwrap();
            bounded(manager.of_symbols(Language::Go)).await.unwrap();
            bounded(fake.until_received("pkg/main.go")).await;

            drop((client, manager));
            fake.assert_all_gone().await;
        }

        #[tokio::test]
        async fn dropping_the_pool_terminates_its_servers() {
            let fake = FakeServer::new();
            let manager = fake.manager("serve", 0);
            bounded(manager.of_symbols(Language::Go)).await.unwrap();

            drop(manager);
            fake.assert_all_gone().await;
        }
    }
}
