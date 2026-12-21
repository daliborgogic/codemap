use anyhow::Result;
use rusqlite::Connection;
use std::path::Path;

/// Phase 1 stub — full incremental git co-change parser implemented in Phase 2.
pub fn sync_co_changes(_conn: &mut Connection, _root: &Path) -> Result<bool> {
    Ok(false)
}
