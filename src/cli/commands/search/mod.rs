use std::path::PathBuf;

use anyhow::Result;
use clap::{Args, Subcommand};

use crate::app::App;
use crate::cli::response::SymbolSource;

mod common;
mod symbols;

pub use symbols::{SymbolQuery, execute_symbol_search};

#[derive(Args, Debug)]
#[command(
    after_long_help = "Use `search symbols` when you have a name but not its file, and `symbols` once\n\
                       you know the file. Text that names no declaration is a job for `rg`.\n\
                       Typical flow:\n  \
                       1. `symora search symbols auth`\n  \
                       2. `symora map file <match>`\n  \
                       3. `symora symbols <file>` or `symora search symbols <Class/method> --body`\n  \
                       4. `symora refs <loc>`\n"
)]
pub struct SearchArgs {
    #[command(subcommand)]
    pub command: SearchCommand,
}

#[derive(Subcommand, Debug)]
pub enum SearchCommand {
    /// Find declarations by name, path (`Class/method`) or pattern (`*Handler`)
    Symbols {
        /// Search query
        query: String,

        /// Search only symbols declared in these files or directories
        #[arg(short, long)]
        path: Option<Vec<PathBuf>>,

        /// Language filter
        #[arg(short, long = "lang")]
        language: Option<String>,

        /// Symbol kind filter (function, class, struct, impl, etc.)
        #[arg(short, long)]
        kind: Option<String>,

        /// Ask the language servers' own workspace search, which holds what no
        /// file spells: a declaration a macro or a build step generates
        #[arg(long)]
        workspace_symbols: bool,

        /// Attach each result's complete definition
        #[arg(long, conflicts_with = "signature")]
        body: bool,

        /// Attach each result's signature
        #[arg(long, conflicts_with = "body")]
        signature: bool,

        /// Maximum results
        #[arg(long)]
        limit: Option<usize>,
    },
}

pub async fn execute(args: SearchArgs, app: &App) -> Result<()> {
    let cfg = app.config();

    match args.command {
        SearchCommand::Symbols {
            query,
            path,
            language,
            kind,
            workspace_symbols,
            body,
            signature,
            limit,
        } => {
            let limit = limit.unwrap_or(cfg.search.limit);
            execute_symbol_search(
                app,
                SymbolQuery {
                    query: &query,
                    language: language.as_deref(),
                    kind: kind.as_deref(),
                    paths: path.as_deref(),
                    workspace_symbols,
                    source: SymbolSource::new(body, signature),
                    limit,
                },
            )
            .await
        }
    }
}
