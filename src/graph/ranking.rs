use crate::db::queries::{
    count_total_symbols, load_all_files, load_exported_counts_by_file, load_resolved_file_edges,
    load_symbols_for_files, search_fts, FileRow, SymbolRow,
};
use anyhow::Result;
use rusqlite::Connection;
use std::collections::{HashMap, HashSet};

const PAGERANK_ITERS: usize = 20;
const DAMPING: f64 = 0.85;

#[derive(Debug, Clone)]
pub struct RankedSymbol {
    pub symbol: SymbolRow,
    pub score: f64,
}

#[derive(Debug, Clone)]
pub struct RankedFile {
    pub file: FileRow,
    pub score: f64,
    pub symbols: Vec<RankedSymbol>,
    pub matched_focus: bool,
}

#[derive(Debug, Clone)]
pub struct RankedRepo {
    pub files: Vec<RankedFile>,
    pub total_files: usize,
    pub total_symbols: usize,
}

pub fn rank_files_and_symbols(conn: &Connection, focus: &[String]) -> Result<RankedRepo> {
    rank_files_and_symbols_limited(conn, focus, None)
}

/// Ranks repository files via aggregated resolved-edge PageRank + FTS5 + git co-changes,
/// then loads full symbol rows ONLY for the top `max_files` entries (huge speedup on 1k+ file repos).
pub fn rank_files_and_symbols_limited(
    conn: &Connection,
    focus: &[String],
    max_files: Option<usize>,
) -> Result<RankedRepo> {
    let files = load_all_files(conn)?;
    let total_files = files.len();
    let total_symbols = count_total_symbols(conn)?;
    if total_files == 0 {
        return Ok(RankedRepo {
            files: Vec::new(),
            total_files: 0,
            total_symbols,
        });
    }

    let edge_groups = load_resolved_file_edges(conn)?;
    let exported_by_file = load_exported_counts_by_file(conn)?;

    let mut id_to_idx: HashMap<i64, usize> = HashMap::with_capacity(total_files);
    let mut path_to_idx: HashMap<String, usize> = HashMap::with_capacity(total_files);
    for (idx, f) in files.iter().enumerate() {
        id_to_idx.insert(f.id, idx);
        path_to_idx.insert(f.path.clone(), idx);
    }

    // Build weighted graph from aggregated resolved file-to-file edges only.
    let mut adj: Vec<Vec<(usize, f64)>> = vec![Vec::new(); total_files];
    for (src_id, tgt_id, kind, count) in edge_groups {
        if let (Some(&u), Some(&v)) = (id_to_idx.get(&src_id), id_to_idx.get(&tgt_id)) {
            if u != v {
                let base_w = match kind.as_str() {
                    "imports" => 1.0,
                    "calls" | "extends" | "implements" => 1.25,
                    "references" => 0.9,
                    _ => 0.7,
                };
                // Diminishing returns for repeated calls between the same file pair.
                let w = base_w * (count as f64).ln_1p();
                adj[u].push((v, w));
                adj[v].push((u, w * 0.35));
            }
        }
    }

    let out_sum: Vec<f64> = adj
        .iter()
        .map(|nbrs| nbrs.iter().map(|(_, w)| *w).sum::<f64>())
        .collect();

    let active_focus: Vec<String> = focus
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let has_focus = !active_focus.is_empty();

    let mut file_seed = vec![0.0_f64; total_files];
    let mut symbol_boost: HashMap<i64, f64> = HashMap::new();
    let mut matched_files: HashSet<usize> = HashSet::new();

    if has_focus {
        for term in &active_focus {
            let term_lower = term.to_lowercase();
            // 1. Exact/substring file path matches
            for (idx, f) in files.iter().enumerate() {
                let p_lower = f.path.to_lowercase();
                if p_lower == term_lower {
                    file_seed[idx] += 10.0;
                    matched_files.insert(idx);
                } else if p_lower.contains(&term_lower) {
                    file_seed[idx] += 4.5;
                    matched_files.insert(idx);
                }
            }
            // 2. FTS5 symbol matches
            for hit in search_fts(conn, term, 200)? {
                if let Some(&idx) = id_to_idx.get(&hit.file_id) {
                    let w = hit.score.min(12.0);
                    file_seed[idx] += w;
                    matched_files.insert(idx);
                    *symbol_boost.entry(hit.symbol_id).or_default() += w;
                }
            }
        }
    }

    let seed_sum: f64 = file_seed.iter().sum();
    let teleport: Vec<f64> = if seed_sum > 0.0 {
        file_seed.iter().map(|v| v / seed_sum).collect()
    } else {
        let u = 1.0 / total_files as f64;
        vec![u; total_files]
    };

    // Personalized PageRank (or uniform PageRank when no focus).
    let mut rank = teleport.clone();
    for _ in 0..PAGERANK_ITERS {
        let mut next: Vec<f64> = teleport.iter().map(|t| (1.0 - DAMPING) * t).collect();
        let mut dangling = 0.0_f64;
        for u in 0..total_files {
            if out_sum[u] == 0.0 {
                dangling += rank[u];
            } else {
                let share = DAMPING * rank[u] / out_sum[u];
                for &(v, w) in &adj[u] {
                    next[v] += share * w;
                }
            }
        }
        if dangling > 0.0 {
            for v in 0..total_files {
                next[v] += DAMPING * dangling * teleport[v];
            }
        }
        rank = next;
    }

    // Add 1-hop git co-change boost from seeded files when focus is active.
    if has_focus && seed_sum > 0.0 {
        let mut stmt = conn.prepare("SELECT file_a, file_b, weight FROM co_changes")?;
        let rows = stmt.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, f64>(2)?))
        })?;
        for row in rows {
            let (a, b, w) = row?;
            if let (Some(&ia), Some(&ib)) = (path_to_idx.get(&a), path_to_idx.get(&b)) {
                let factor = (1.0 + w).ln() * 0.25;
                if file_seed[ia] > 0.0 {
                    rank[ib] += (file_seed[ia] / seed_sum) * factor;
                }
                if file_seed[ib] > 0.0 {
                    rank[ia] += (file_seed[ib] / seed_sum) * factor;
                }
            }
        }
    }

    let mut ranked_files: Vec<RankedFile> = files
        .into_iter()
        .enumerate()
        .map(|(idx, file)| {
            let exp_cnt = exported_by_file.get(&file.id).copied().unwrap_or(0);
            let density_boost = (exp_cnt as f64).ln_1p() * 0.005;
            let direct_bonus = if seed_sum > 0.0 && matched_files.contains(&idx) {
                (file_seed[idx] / seed_sum) * 0.5
            } else {
                0.0
            };
            let score = rank[idx] + density_boost + direct_bonus;
            RankedFile {
                file,
                score,
                symbols: Vec::new(),
                matched_focus: matched_files.contains(&idx),
            }
        })
        .collect();

    // Deterministic sort: score DESC, path ASC.
    ranked_files.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.file.path.cmp(&b.file.path))
    });

    if let Some(limit) = max_files {
        ranked_files.truncate(limit);
    }

    // Load and score symbols ONLY for the retained files.
    let target_ids: Vec<i64> = ranked_files.iter().map(|rf| rf.file.id).collect();
    let mut pos_by_file_id: HashMap<i64, usize> = HashMap::with_capacity(target_ids.len());
    for (pos, rf) in ranked_files.iter().enumerate() {
        pos_by_file_id.insert(rf.file.id, pos);
    }

    for sym in load_symbols_for_files(conn, &target_ids)? {
        let Some(&pos) = pos_by_file_id.get(&sym.file_id) else {
            continue;
        };
        let direct = symbol_boost.get(&sym.id).copied().unwrap_or(0.0);
        let exported = if sym.is_exported { 2.0 } else { 0.0 };
        let top_level = if sym.parent_symbol_id.is_none() { 1.0 } else { 0.0 };
        let kind_prio = match sym.kind.as_str() {
            "table" | "virtual_table" | "view" => 1.8,
            "route" => 1.7,
            "interface" | "trait" | "class" | "struct" | "enum" => 1.5,
            "function" => 1.3,
            "type" => 1.1,
            "method" => 0.9,
            "index" | "trigger" => 0.8,
            "const" | "macro" => 0.6,
            "mod" | "impl" => 0.3,
            _ => 0.5,
        };
        let score = direct * 10.0 + exported + top_level + kind_prio;
        ranked_files[pos].symbols.push(RankedSymbol { symbol: sym, score });
    }

    Ok(RankedRepo {
        files: ranked_files,
        total_files,
        total_symbols,
    })
}
