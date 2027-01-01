use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use super::LspManager;
use super::client::LspClient;
use super::servers::ServerId;
use crate::config::LspRuntimeConfig;
use crate::models::symbol::Language;

/// Whether the resolved launch can serve `root`, decided by the protocol's
/// own handshake.
///
/// This is the only measurement that answers the question an agent asks of
/// `doctor` — a file existing on PATH does not make a server, and a version
/// flag can be answered by a shim that recurses, by a wrapper that never
/// launches, or by an unrelated executable a config override points at. The
/// handshake either returns capabilities or it does not, so nothing here
/// has to be inferred.
pub async fn serves_workspace(
    language: Language,
    launch: &super::servers::ServerLaunch,
    root: &std::path::Path,
    config: Arc<LspRuntimeConfig>,
    timeout: Duration,
) -> bool {
    let client = LspClient::new(
        ServerId::symbols(language),
        root.to_path_buf(),
        config,
        false,
    );
    let started = tokio::time::timeout(timeout, client.start(launch, || {})).await;
    let _ = client.shutdown().await;
    matches!(started, Ok(Ok(())))
}

/// Per-server failure bookkeeping for one monitor run. `consecutive` counts
/// unhealthy checks toward the next restart; `restarts` counts restart cycles
/// that have NOT yet led to recovery and is what bounds the storm — only a
/// genuine recovery clears it. `abandoned` holds the servers whose
/// give-up has been logged, so it is logged once rather than on every tick.
#[derive(Default)]
struct FailureTracker {
    consecutive: HashMap<ServerId, u32>,
    restarts: HashMap<ServerId, u32>,
    abandoned: HashSet<ServerId>,
}

pub struct HealthMonitor {
    manager: Arc<LspManager>,
    check_interval: Duration,
    failure_threshold: u32,
    /// After this many restart cycles without recovery, auto-restart is
    /// abandoned — bounding the restart storm a permanently-broken server
    /// would otherwise sustain.
    max_restart_attempts: u32,
    shutdown: Arc<AtomicBool>,
}

impl HealthMonitor {
    pub fn new(manager: Arc<LspManager>) -> Self {
        Self {
            manager,
            check_interval: Duration::from_secs(30),
            failure_threshold: 3,
            max_restart_attempts: 3,
            shutdown: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn shutdown_signal(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.shutdown)
    }

    pub async fn run(self: Arc<Self>) {
        let mut interval = tokio::time::interval(self.check_interval);
        let mut tracker = FailureTracker::default();

        while !self.shutdown.load(Ordering::Relaxed) {
            interval.tick().await;
            if self.shutdown.load(Ordering::Relaxed) {
                break;
            }
            self.check_and_recover(&mut tracker).await;
        }
        tracing::debug!("Health monitor stopped");
    }

    async fn check_and_recover(&self, tracker: &mut FailureTracker) {
        let unhealthy = self.manager.unhealthy_servers().await;
        let running = self.manager.running_servers().await;

        // Recovery: a healthy server clears all of its failure bookkeeping,
        // a prior give-up included.
        for server in &running {
            if !unhealthy.contains(server) {
                tracker.consecutive.remove(server);
                tracker.restarts.remove(server);
                tracker.abandoned.remove(server);
            }
        }

        if !self.manager.runtime_config().auto_restart {
            return;
        }

        for server in unhealthy {
            let count = tracker.consecutive.entry(server).or_insert(0);
            *count += 1;
            if *count < self.failure_threshold {
                continue;
            }

            let attempts = tracker.restarts.entry(server).or_insert(0);
            if *attempts >= self.max_restart_attempts {
                // Give up: stop restarting and say why — but only once, so a
                // permanently-broken server neither restarts nor floods the log
                // on every subsequent tick.
                if tracker.abandoned.insert(server) {
                    let reason = format!(
                        "language server stayed unhealthy after {} restart attempts; \
                         auto-restart abandoned — run `symora daemon restart --project` after fixing it",
                        attempts
                    );
                    tracing::error!("{server} giving up: {reason}");
                }
                tracker.consecutive.remove(&server);
                continue;
            }

            *attempts += 1;
            tracing::warn!(
                "{server} unhealthy ({} consecutive failures), restart attempt {}/{}",
                count,
                attempts,
                self.max_restart_attempts
            );
            // Reset the consecutive count regardless of the restart's immediate
            // outcome: we re-accumulate over the next `failure_threshold` checks
            // before restarting again, and `restarts` (cleared only on recovery)
            // is what bounds the total attempts.
            if let Err(e) = self.manager.restart_client(server).await {
                // The restart failed to spawn/initialize, so the manager dropped
                // the client from the pool — this server will NOT reappear in
                // `unhealthy_servers` next tick, and would silently vanish
                // instead of ever reaching the give-up branch above. It already
                // failed `failure_threshold` health checks, so a failed restart
                // on top is a broken server, not a transient blip: say so now,
                // once. Recovery still clears it when a later start succeeds and
                // the monitor sees it healthy.
                if tracker.abandoned.insert(server) {
                    let reason =
                        format!("language server failed to start ({e}); auto-restart abandoned");
                    tracing::error!("{server} giving up: {reason}");
                }
            }
            tracker.consecutive.remove(&server);
        }
    }
}
