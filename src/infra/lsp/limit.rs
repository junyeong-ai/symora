use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use tokio::sync::OnceCell;

use super::client::{ClientHold, LspClient};
use super::manager::{Pool, stop_servers};

tokio::task_local! {
    static COMMAND: Arc<Command>;
}

/// Keeps the language servers of the pools that share it, a daemon's projects,
/// to `max`, stopping the one unused longest first, whichever project it
/// serves.
///
/// A server that a running command asked is never stopped for it, and no
/// command waits for another to end: while commands use every server, a start
/// takes the count over `max`, and it comes back within it as they end.
pub struct ServerLimit {
    max: usize,
    /// Taken before any pool's lock, and never while one is held.
    pools: Mutex<Vec<Weak<Pool>>>,
}

impl ServerLimit {
    pub fn new(max: usize) -> Arc<Self> {
        Arc::new(Self {
            max,
            pools: Mutex::default(),
        })
    }

    /// Run `command` as one command: every server it asks stays in use until
    /// it ends. A server is asked many times over in one command, and one
    /// stopped between two of its requests would have to load the project
    /// again for the second.
    pub async fn one_command<F: Future>(self: &Arc<Self>, command: F) -> F::Output {
        COMMAND.scope(Arc::new(Command::new(self)), command).await
    }

    /// The command being run, or one of its own for work outside any.
    pub(super) fn running_command(self: &Arc<Self>) -> Arc<Command> {
        COMMAND
            .try_with(Arc::clone)
            .unwrap_or_else(|_| Arc::new(Command::new(self)))
    }

    pub(super) fn count(&self, pool: &Arc<Pool>) {
        let mut pools = self.pools();
        pools.retain(|pool| pool.strong_count() > 0);
        pools.push(Arc::downgrade(pool));
    }

    /// Take the servers over the limit out of their pools, for the caller to
    /// stop. A start holds its place in a pool from the moment it claims it,
    /// so it is counted, and is never taken itself.
    fn trim(&self) -> Vec<Arc<LspClient>> {
        let pools = self.pools();
        let pools: Vec<Arc<Pool>> = pools.iter().filter_map(Weak::upgrade).collect();
        let mut pools: Vec<_> = pools
            .iter()
            .map(|pool| pool.lock().expect("client pool lock poisoned"))
            .collect();
        let count: usize = pools.iter().map(|pool| pool.len()).sum();
        let mut unused: Vec<_> = pools
            .iter()
            .enumerate()
            .flat_map(|(at, pool)| {
                pool.iter().filter_map(move |(language, state)| {
                    Some((state.client()?.unused_since()?, at, *language))
                })
            })
            .collect();
        unused.sort_unstable_by_key(|(since, ..)| *since);
        unused
            .into_iter()
            .take(count.saturating_sub(self.max))
            .filter_map(|(_, at, language)| pools[at].remove(&language)?.client())
            .collect()
    }

    fn pools(&self) -> MutexGuard<'_, Vec<Weak<Pool>>> {
        self.pools.lock().expect("server limit lock poisoned")
    }
}

/// The servers one command has asked. Shared with each start the command
/// triggered, which outlives a caller that gave up on it.
pub(super) struct Command {
    limit: Arc<ServerLimit>,
    using: Mutex<Vec<ClientHold>>,
    /// Set once the watch of its project has reported what changed before it.
    pub(super) caught_up: OnceCell<()>,
}

impl Command {
    fn new(limit: &Arc<ServerLimit>) -> Self {
        Self {
            limit: Arc::clone(limit),
            using: Mutex::default(),
            caught_up: OnceCell::new(),
        }
    }

    /// Stop the servers over the limit, for a start that claimed its place.
    pub(super) async fn make_room(&self) {
        stop_servers(self.limit.trim()).await;
    }

    /// Keep `client` in use until this command ends. The caller holds the
    /// lock of the pool `client` is in, so no trim takes it out meanwhile.
    pub(super) fn hold(&self, client: &Arc<LspClient>) {
        let mut using = self.using.lock().expect("command lock poisoned");
        if !using.iter().any(|held| held.is_of(client)) {
            using.push(client.hold());
        }
    }
}

impl Drop for Command {
    fn drop(&mut self) {
        self.using.get_mut().expect("command lock poisoned").clear();
        let over = self.limit.trim();
        if !over.is_empty() {
            tokio::spawn(stop_servers(over));
        }
    }
}
