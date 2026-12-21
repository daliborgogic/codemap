use anyhow::Result;
use rusqlite::Transaction;
use std::path::Path;

/// Phase 1 stub — full deterministic edge resolver implemented in Phase 2.
pub fn resolve_edges(_tx: &Transaction<'_>, _root: &Path) -> Result<()> {
    Ok(())
}
