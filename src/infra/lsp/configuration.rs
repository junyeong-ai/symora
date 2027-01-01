use std::path::Path;

use serde_json::{Value, json};

use crate::config::LspRuntimeConfig;
use crate::infra::environment::Environment;
use crate::infra::file_filter::{FileFilter, PolicySources};
use crate::models::symbol::Language;

use super::init_options;
use super::servers::ServerId;

pub const CONFIGURATION_METHOD: &str = "workspace/didChangeConfiguration";

/// The section rust-analyzer asks for.
pub const RUST_ANALYZER: &str = "rust-analyzer";

pub struct ServerConfiguration {
    pub initialization_options: Option<Value>,
    pub settings: Value,
    pub ignore_sources: PolicySources,
}

impl ServerConfiguration {
    pub fn resolve(
        server: ServerId,
        root: &Path,
        config: &LspRuntimeConfig,
        environment: &Environment,
    ) -> Self {
        let language = server.language;
        let filter = FileFilter::new(root);
        let mut initialization_options = init_options::init_options(language, &filter, environment);
        let mut settings =
            init_options::settings(server, &filter, environment).unwrap_or_else(|| json!({}));
        if let Some(overrides) = config.servers.get(language.lsp_id()) {
            if let Some(options) = &overrides.initialization_options {
                merge(
                    initialization_options.get_or_insert_with(|| json!({})),
                    Value::Object(options.clone()),
                );
            }
            if let Some(overrides) = &overrides.settings {
                merge(&mut settings, Value::Object(overrides.clone()));
            }
        }
        // rust-analyzer drops the options it was started with for the section
        // it is answered, so that section holds them too.
        if language == Language::Rust {
            let mut options = initialization_options.clone().unwrap_or_default();
            if let Some(section) = settings.get(RUST_ANALYZER) {
                merge(&mut options, section.clone());
            }
            settings[RUST_ANALYZER] = options;
        }
        Self {
            initialization_options,
            settings,
            ignore_sources: filter.sources(),
        }
    }

    pub fn says_the_same_as(&self, other: &Self) -> bool {
        self.settings == other.settings
            && self.initialization_options == other.initialization_options
    }
}

fn merge(base: &mut Value, overlay: Value) {
    match (base, overlay) {
        (Value::Object(base), Value::Object(overlay)) => {
            for (key, value) in overlay {
                match base.get_mut(&key) {
                    Some(base) => merge(base, value),
                    None => {
                        base.insert(key, value);
                    }
                }
            }
        }
        (base, overlay) => *base = overlay,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The two channels carry a server's defaults apart, and what the user
    /// sets on one stays there: an object is merged, any other value replaced.
    #[test]
    fn independent_lsp_channels_preserve_defaults_and_explicit_values() {
        let root = tempfile::tempdir().unwrap();
        let mut config = LspRuntimeConfig::default();
        config.servers.insert(
            "python".into(),
            crate::models::config::ServerOverride {
                initialization_options: Some(
                    json!({"logLevel": "trace"}).as_object().unwrap().clone(),
                ),
                settings: Some(
                    json!({"ty": {"configuration": {
                        "environment": {"extra-paths": ["packages/core/src"]},
                        "src": {"exclude": []}
                    }}})
                    .as_object()
                    .unwrap()
                    .clone(),
                ),
                ..Default::default()
            },
        );
        let resolved = ServerConfiguration::resolve(
            ServerId::symbols(Language::Python),
            root.path(),
            &config,
            &Environment::of_process(),
        );
        assert_eq!(
            resolved.initialization_options,
            Some(json!({"logLevel": "trace"}))
        );
        let configuration = &resolved.settings["ty"]["configuration"];
        assert_eq!(
            configuration["environment"]["extra-paths"],
            json!(["packages/core/src"])
        );
        assert_eq!(configuration["src"]["exclude"], json!([]));
        assert_eq!(configuration["src"]["include"], json!(["**"]));
        let rust = ServerConfiguration::resolve(
            ServerId::symbols(Language::Rust),
            root.path(),
            &config,
            &Environment::of_process(),
        );
        assert!(rust.settings.get("ty").is_none());
    }

    #[test]
    fn the_section_rust_analyzer_asks_for_keeps_what_it_was_started_with() {
        let root = tempfile::tempdir().unwrap();
        let mut config = LspRuntimeConfig::default();
        let object = |value: Value| value.as_object().unwrap().clone();
        config.servers.insert(
            "rust".into(),
            crate::models::config::ServerOverride {
                initialization_options: Some(object(json!({"cargo": {"target": "wasm32"}}))),
                settings: Some(object(
                    json!({"rust-analyzer": {"procMacro": {"enable": false}}}),
                )),
                ..Default::default()
            },
        );
        let section = &ServerConfiguration::resolve(
            ServerId::symbols(Language::Rust),
            root.path(),
            &config,
            &Environment::of_process(),
        )
        .settings[RUST_ANALYZER];
        assert_eq!(section["cargo"]["target"], "wasm32");
        assert_eq!(section["cargo"]["features"], "all");
        assert_eq!(section["procMacro"]["enable"], false);
    }

    #[test]
    fn explicit_options_work_without_builtin_options() {
        let root = tempfile::tempdir().unwrap();
        let mut config = LspRuntimeConfig::default();
        assert!(
            ServerConfiguration::resolve(
                ServerId::symbols(Language::Cpp),
                root.path(),
                &config,
                &Environment::of_process()
            )
            .initialization_options
            .is_none()
        );
        config.servers.insert(
            "cpp".into(),
            crate::models::config::ServerOverride {
                initialization_options: Some(
                    json!({"fallbackFlags": ["-std=c++20"]})
                        .as_object()
                        .unwrap()
                        .clone(),
                ),
                settings: Some(
                    json!({"clangd": {"trace": "verbose"}})
                        .as_object()
                        .unwrap()
                        .clone(),
                ),
                ..Default::default()
            },
        );
        let resolved = ServerConfiguration::resolve(
            ServerId::symbols(Language::Cpp),
            root.path(),
            &config,
            &Environment::of_process(),
        );
        assert_eq!(
            resolved.initialization_options,
            Some(json!({"fallbackFlags": ["-std=c++20"]}))
        );
        assert_eq!(resolved.settings, json!({"clangd": {"trace": "verbose"}}));
    }
}
