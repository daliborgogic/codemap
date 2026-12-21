use anyhow::{bail, Result};
use clap::{Parser, Subcommand};
use code_map::db::open_db;
use code_map::index::sync::sync_repo;
use code_map::lang::GrammarRegistry;
use code_map::mcp::run_stdio_server;
use code_map::tools::map_repo::{run_map_repo, MapRepoOptions, DEFAULT_MAP_BUDGET};
use code_map::tools::read_slice::{run_read_slice, ReadSliceOptions, DEFAULT_CONTEXT_LINES, DEFAULT_MAX_SLICE_LINES};
use code_map::tools::trace_symbol::{run_trace_symbol, TraceSymbolOptions, DEFAULT_TRACE_BUDGET};
use std::path::PathBuf;

#[derive(Debug, Parser)]
#[command(
    name = "code-map",
    version,
    about = "Local code indexing, dependency mapping, and token-budgeted slice reader"
)]
struct Cli {
    #[arg(long, default_value = ".", global = true)]
    root: PathBuf,

    #[arg(long, global = true)]
    db: Option<PathBuf>,

    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Incrementally synchronize the SQLite index with the working directory
    Sync,

    /// Return a token-budgeted skeleton map of the repository
    #[command(alias = "map_repo", alias = "map-repo")]
    Map {
        /// Optional path or term to focus ranking on (repeatable)
        #[arg(long)]
        focus: Vec<String>,

        /// Maximum token budget (~4 chars/token)
        #[arg(long, default_value_t = DEFAULT_MAP_BUDGET)]
        budget: usize,
    },

    /// Trace a symbol's definition, callers/callees, imports, and top 5 git co-changes
    #[command(alias = "trace_symbol", alias = "trace-symbol")]
    Trace {
        /// Symbol name or `path:symbol`
        #[arg(long)]
        name: String,

        /// Traversal depth (1 or 2)
        #[arg(long, default_value_t = 1)]
        depth: u8,

        /// Maximum token budget (~4 chars/token)
        #[arg(long, default_value_t = DEFAULT_TRACE_BUDGET)]
        budget: usize,
    },

    /// Read ONLY the requested symbol or line range (with >200-line outline guard)
    #[command(alias = "read_slice", alias = "read-slice")]
    Read {
        /// Relative file path inside the repository
        #[arg(long)]
        file: String,

        /// Symbol name (supports `Parent::method` or `Parent.method`)
        #[arg(long)]
        symbol: Option<String>,

        /// Explicit 1-based line range, e.g. `12-48`
        #[arg(long)]
        lines: Option<String>,

        /// Surrounding context lines before/after the slice
        #[arg(long, default_value_t = DEFAULT_CONTEXT_LINES)]
        context: usize,

        /// Include file import lines in the slice header even if long
        #[arg(long)]
        with_imports: bool,

        /// Bypass the >200-line outline guard and return full slice text
        #[arg(long)]
        force: bool,

        /// Line threshold for the non-interactive outline guard
        #[arg(long, default_value_t = DEFAULT_MAX_SLICE_LINES)]
        max_lines: usize,
    },

    /// Run a thin JSON-RPC 2.0 MCP server over stdio
    Mcp,
}

fn parse_line_range(raw: &str) -> Result<(usize, usize)> {
    let parts: Vec<&str> = raw.split('-').collect();
    if parts.len() != 2 {
        bail!("invalid --lines format '{raw}' (expected START-END, e.g. 12-48)");
    }
    let start: usize = parts[0]
        .trim()
        .parse()
        .map_err(|_| anyhow::anyhow!("invalid start line in '{raw}'"))?;
    let end: usize = parts[1]
        .trim()
        .parse()
        .map_err(|_| anyhow::anyhow!("invalid end line in '{raw}'"))?;
    if start == 0 || end == 0 || start > end {
        bail!("invalid line range '{raw}' (expected 1-based start <= end)");
    }
    Ok((start, end))
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let root = cli.root.canonicalize().unwrap_or(cli.root);
    let db_path = cli.db.unwrap_or_else(|| root.join(".code-map.db"));

    if matches!(cli.command, Commands::Mcp) {
        return run_stdio_server(&root, &db_path);
    }

    let mut conn = open_db(&db_path)?;
    let registry = GrammarRegistry::new();

    match cli.command {
        Commands::Sync => {
            let stats = sync_repo(&mut conn, &root, &registry)?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&stats)?);
            } else {
                println!(
                    "synced: scanned={} indexed={} deleted={} skipped_fast={} skipped_hash={} git_updated={}",
                    stats.scanned,
                    stats.indexed,
                    stats.deleted,
                    stats.skipped_fast,
                    stats.skipped_hash,
                    stats.git_updated
                );
            }
        }
        Commands::Map { focus, budget } => {
            let res = run_map_repo(&mut conn, &root, &registry, &MapRepoOptions { focus, budget })?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&res)?);
            } else {
                print!("{}", res.render_text());
            }
        }
        Commands::Trace { name, depth, budget } => {
            let res = run_trace_symbol(
                &mut conn,
                &root,
                &registry,
                &TraceSymbolOptions {
                    name,
                    depth,
                    budget,
                },
            )?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&res)?);
            } else {
                print!("{}", res.render_text());
            }
        }
        Commands::Read {
            file,
            symbol,
            lines,
            context,
            with_imports,
            force,
            max_lines,
        } => {
            let parsed_lines = match lines {
                Some(ref raw) => Some(parse_line_range(raw)?),
                None => None,
            };
            let res = run_read_slice(
                &mut conn,
                &root,
                &registry,
                &ReadSliceOptions {
                    file,
                    symbol,
                    lines: parsed_lines,
                    context,
                    with_imports,
                    force,
                    max_lines,
                },
            )?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&res)?);
            } else {
                print!("{}", res.render_text());
            }
        }
        Commands::Mcp => unreachable!(),
    }

    Ok(())
}
