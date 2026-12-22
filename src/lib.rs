//! # Symora
//!
//! Symbol-centric code intelligence for AI coding agents.
//!
//! Symora combines LSP-driven semantic navigation and tree-sitter grammars
//! into a single, machine-consumable JSON surface. The primary consumer is
//! an AI agent invoking commands through a shell.
//!
//! ## Crate layout
//!
//! - [`app`] — runtime composition (services, output, config)
//! - [`cli`] — command surface, output contract, analysis helpers
//! - [`services`] — LSP, AST, configuration, source search
//! - [`infra`] — file filtering, LSP transport, AST parser pool
//! - [`models`] — domain types shared across layers
//! - [`error`] — strongly-typed error enums per service
//!
//! Layer rule: `cli` depends on `services`, which depend on `infra` and
//! `models`. `services` and below never import from `cli`.
//!
//! ## Output contract
//!
//! Every command emits a single JSON document on stdout. List-shaped
//! responses use [`cli::response::Section`]. Errors go through
//! [`cli::OutputError`] with a stable [`cli::ErrorCode`] taxonomy so
//! agents can branch on classification rather than parsing prose.

pub mod app;
pub mod cli;
pub mod config;
pub mod constants;
#[cfg(unix)]
pub mod daemon;
pub mod error;
pub mod infra;
pub mod models;
pub mod services;
pub mod utils;
