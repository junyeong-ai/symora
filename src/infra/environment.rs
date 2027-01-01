//! The environment a command runs in.
//!
//! A daemon answers commands run in other shells than the one it was started
//! from, and a version manager gives each project a `PATH` of its own. So a
//! command sends its environment along, and a language server started for it is
//! started in that one, as it is where the command runs without a daemon.

use std::collections::BTreeMap;
use std::future::Future;

use serde::{Deserialize, Serialize};

tokio::task_local! {
    static OF_COMMAND: Environment;
}

/// Variables and their values. One that is not UTF-8 is left out.
#[derive(Clone, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Environment(BTreeMap<String, String>);

impl Environment {
    /// The one of the command being answered: of this process, unless a daemon
    /// answers it for another ([`scope`]).
    pub fn current() -> Self {
        OF_COMMAND
            .try_with(Self::clone)
            .unwrap_or_else(|_| Self::of_process())
    }

    pub fn of_process() -> Self {
        let variables = std::env::vars_os();
        let read = variables.filter_map(|(name, value)| {
            Some((name.into_string().ok()?, value.into_string().ok()?))
        });
        Self(read.collect())
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        self.0.get(name).map(String::as_str)
    }

    /// This one with `more` set over it.
    pub fn with<'a>(mut self, more: impl IntoIterator<Item = (&'a String, &'a String)>) -> Self {
        let more = more.into_iter();
        self.0
            .extend(more.map(|(name, value)| (name.clone(), value.clone())));
        self
    }

    /// Have `command` run in this one alone.
    pub fn give_to(&self, command: &mut std::process::Command) {
        command.env_clear().envs(&self.0);
    }
}

/// The names alone: a value may be a secret.
impl std::fmt::Debug for Environment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_set().entries(self.0.keys()).finish()
    }
}

/// Run `command` as one run in `environment`.
pub async fn scope<F: Future>(environment: Environment, command: F) -> F::Output {
    OF_COMMAND.scope(environment, command).await
}
