use anyhow::Result;
use clap::{Parser, Subcommand};
use code_map::db::open_db;
use code_map::index::sync::sync_repo;
use code_map::lang::GrammarRegistry;
use std::path::PathBuf;

#[derive(Debug, Parser)]
#[command(name = "code-map", about = "Local code indexing, dependency mapping, and surgical slice reader")]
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
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let root = cli.root.canonicalize().unwrap_or(cli.root);
    let db_path = cli.db.unwrap_or_else(|| root.join(".code-map.db"));

    match cli.command {
        Commands::Sync => {
            let mut conn = open_db(&db_path)?;
            let registry = GrammarRegistry::new();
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
    }

    Ok(())
}
