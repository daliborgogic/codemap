use crate::graph::ranking::rank_files_and_symbols;
use crate::index::sync::sync_repo;
use crate::lang::GrammarRegistry;
use crate::tools::budget::{clamp_to_budget, estimate_tokens};
use anyhow::Result;
use rusqlite::Connection;
use serde::Serialize;
use std::path::Path;

pub const DEFAULT_MAP_BUDGET: usize = 1500;

#[derive(Debug, Clone)]
pub struct MapRepoOptions {
    pub focus: Vec<String>,
    pub budget: usize,
}

impl Default for MapRepoOptions {
    fn default() -> Self {
        Self {
            focus: Vec::new(),
            budget: DEFAULT_MAP_BUDGET,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct MapSymbol {
    pub name: String,
    pub kind: String,
    pub signature: String,
    pub start_line: usize,
    pub end_line: usize,
    pub is_exported: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct MapFile {
    pub path: String,
    pub language: String,
    pub line_count: usize,
    pub score: f64,
    pub matched_focus: bool,
    pub symbols: Vec<MapSymbol>,
    pub omitted_symbols: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct MapRepoResult {
    pub focus: Vec<String>,
    pub budget_tokens: usize,
    pub estimated_tokens: usize,
    pub total_files: usize,
    pub included_files: usize,
    pub omitted_files: usize,
    pub total_symbols: usize,
    pub included_symbols: usize,
    pub files: Vec<MapFile>,
}

impl MapRepoResult {
    pub fn render_text(&self) -> String {
        let mut out = String::new();
        let focus_desc = if self.focus.is_empty() {
            "centrality".to_string()
        } else {
            self.focus.join(", ")
        };
        out.push_str(&format!(
            "# repo map [focus: {focus_desc}] ({}/{} files, {}/{} symbols, ~{}/{} tok)\n",
            self.included_files,
            self.total_files,
            self.included_symbols,
            self.total_symbols,
            self.estimated_tokens,
            self.budget_tokens
        ));

        for f in &self.files {
            out.push_str(&format!("\n{} ({}, {}L", f.path, f.language, f.line_count));
            if f.omitted_symbols > 0 {
                out.push_str(&format!(", +{} more", f.omitted_symbols));
            }
            out.push_str(")\n");
            for s in &f.symbols {
                out.push_str(&format!(
                    "  L{}-L{} [{}] {}\n",
                    s.start_line, s.end_line, s.kind, s.signature
                ));
            }
        }

        if self.omitted_files > 0 {
            out.push_str(&format!(
                "\n... ({} lower-ranked files omitted to fit budget)\n",
                self.omitted_files
            ));
        }

        clamp_to_budget(out, self.budget_tokens)
    }
}

pub fn run_map_repo(
    conn: &mut Connection,
    root: &Path,
    registry: &GrammarRegistry,
    opts: &MapRepoOptions,
) -> Result<MapRepoResult> {
    sync_repo(conn, root, registry)?;
    let ranked = rank_files_and_symbols(conn, &opts.focus)?;
    let budget = opts.budget.max(64);

    // Track per-file symbol inclusion flags; drop lowest-ranked symbols globally first,
    // then drop lowest-ranked files from the end until rendered output fits `budget`.
    struct FileState {
        path: String,
        language: String,
        line_count: usize,
        score: f64,
        matched_focus: bool,
        syms: Vec<(crate::graph::ranking::RankedSymbol, bool)>,
    }

    let mut states: Vec<FileState> = ranked
        .files
        .into_iter()
        .map(|rf| FileState {
            path: rf.file.path,
            language: rf.file.language,
            line_count: rf.file.line_count,
            score: rf.score,
            matched_focus: rf.matched_focus,
            syms: rf.symbols.into_iter().map(|s| (s, true)).collect(),
        })
        .collect();

    // Global drop order for symbols: lowest (file_score_rank, symbol_score) first,
    // while keeping each file's top symbol until file-dropping phase.
    let mut drop_candidates: Vec<(usize, usize, f64, f64)> = Vec::new();
    for (fi, st) in states.iter().enumerate() {
        for (si, (rs, _)) in st.syms.iter().enumerate() {
            drop_candidates.push((fi, si, rs.score, st.score));
        }
    }
    drop_candidates.sort_by(|a, b| {
        a.2.total_cmp(&b.2)
            .then_with(|| a.3.total_cmp(&b.3))
            .then_with(|| b.0.cmp(&a.0))
            .then_with(|| b.1.cmp(&a.1))
    });

    let build = |states: &[FileState], file_limit: usize| -> MapRepoResult {
        let mut files_out = Vec::with_capacity(file_limit);
        let mut included_symbols = 0usize;
        for st in &states[..file_limit] {
            let mut syms_out = Vec::new();
            let mut omitted = 0usize;
            for (rs, keep) in &st.syms {
                if *keep {
                    syms_out.push(MapSymbol {
                        name: rs.symbol.name.clone(),
                        kind: rs.symbol.kind.clone(),
                        signature: rs.symbol.signature.clone(),
                        start_line: rs.symbol.start_line,
                        end_line: rs.symbol.end_line,
                        is_exported: rs.symbol.is_exported,
                    });
                } else {
                    omitted += 1;
                }
            }
            // Keep display order inside each file deterministic by source line.
            syms_out.sort_by(|a, b| {
                a.start_line
                    .cmp(&b.start_line)
                    .then_with(|| a.name.cmp(&b.name))
            });
            included_symbols += syms_out.len();
            files_out.push(MapFile {
                path: st.path.clone(),
                language: st.language.clone(),
                line_count: st.line_count,
                score: (st.score * 10000.0).round() / 10000.0,
                matched_focus: st.matched_focus,
                symbols: syms_out,
                omitted_symbols: omitted,
            });
        }
        let mut res = MapRepoResult {
            focus: opts.focus.clone(),
            budget_tokens: budget,
            estimated_tokens: 0,
            total_files: ranked.total_files,
            included_files: file_limit,
            omitted_files: ranked.total_files.saturating_sub(file_limit),
            total_symbols: ranked.total_symbols,
            included_symbols,
            files: files_out,
        };
        res.estimated_tokens = estimate_tokens(&res.render_text());
        res
    };

    let mut file_limit = states.len();
    let mut current = build(&states, file_limit);

    if current.estimated_tokens > budget {
        // Phase A: iteratively drop lowest-ranked symbols (never removing the file's top symbol yet).
        let mut top_sym_per_file: Vec<Option<usize>> = states
            .iter()
            .map(|st| {
                st.syms
                    .iter()
                    .enumerate()
                    .max_by(|a, b| a.1 .0.score.total_cmp(&b.1 .0.score))
                    .map(|(i, _)| i)
            })
            .collect();

        // Batch drops slightly when far over budget to keep pruning O(log N) / sub-ms.
        let mut cursor = 0usize;
        while current.estimated_tokens > budget && cursor < drop_candidates.len() {
            let excess_chars = (current.estimated_tokens - budget) * 4;
            let batch = if excess_chars > 2000 {
                (excess_chars / 120).max(1)
            } else {
                1
            };
            let mut dropped_any = false;
            let mut count = 0usize;
            while cursor < drop_candidates.len() && count < batch {
                let (fi, si, _, _) = drop_candidates[cursor];
                cursor += 1;
                if top_sym_per_file[fi] == Some(si) {
                    continue;
                }
                if states[fi].syms[si].1 {
                    states[fi].syms[si].1 = false;
                    dropped_any = true;
                    count += 1;
                }
            }
            if !dropped_any {
                break;
            }
            current = build(&states, file_limit);
        }

        // Also clear remaining top symbols from lowest-ranked files if still over budget.
        for fi in (0..states.len()).rev() {
            if current.estimated_tokens <= budget {
                break;
            }
            if let Some(top_si) = top_sym_per_file[fi].take() {
                if states[fi].syms[top_si].1 {
                    states[fi].syms[top_si].1 = false;
                    current = build(&states, file_limit);
                }
            }
        }

        // Phase B: drop lowest-ranked files from the end.
        while current.estimated_tokens > budget && file_limit > 0 {
            file_limit -= 1;
            current = build(&states, file_limit);
        }
    }

    // Final exact token estimate after formatting.
    let rendered = current.render_text();
    current.estimated_tokens = estimate_tokens(&rendered);
    Ok(current)
}
