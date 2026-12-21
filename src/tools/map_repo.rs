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
    pub fn render_text_unclamped(&self) -> String {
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

        out
    }

    pub fn render_text(&self) -> String {
        clamp_to_budget(self.render_text_unclamped(), self.budget_tokens)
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
        header_chars: usize,
        syms: Vec<(crate::graph::ranking::RankedSymbol, bool, usize)>,
    }

    let mut states: Vec<FileState> = ranked
        .files
        .into_iter()
        .map(|rf| {
            // Reserve ~14 chars per file for optional `, +NN more` suffix while estimating.
            let header_chars = format!("\n{} ({}, {}L, +99 more)\n", rf.file.path, rf.file.language, rf.file.line_count)
                .chars()
                .count();
            let syms = rf
                .symbols
                .into_iter()
                .map(|s| {
                    let line_chars = format!(
                        "  L{}-L{} [{}] {}\n",
                        s.symbol.start_line, s.symbol.end_line, s.symbol.kind, s.symbol.signature
                    )
                    .chars()
                    .count();
                    (s, true, line_chars)
                })
                .collect();
            FileState {
                path: rf.file.path,
                language: rf.file.language,
                line_count: rf.file.line_count,
                score: rf.score,
                matched_focus: rf.matched_focus,
                header_chars,
                syms,
            }
        })
        .collect();

    // Base header + footer allowance (~140 chars).
    let base_chars: usize = 160;
    let budget_chars = budget.saturating_mul(4);
    let mut total_chars: usize = base_chars
        + states
            .iter()
            .map(|st| st.header_chars + st.syms.iter().map(|(_, _, lc)| *lc).sum::<usize>())
            .sum::<usize>();

    let mut file_limit = states.len();

    if total_chars > budget_chars {
        // Phase A: drop lower-ranked symbols first, prioritizing symbols in higher-ranked / focused files.
        let mut drop_candidates: Vec<(usize, usize, f64)> = Vec::new();
        for (fi, st) in states.iter().enumerate() {
            let file_weight = 1.0 + st.score * 20.0 + if st.matched_focus { 2.0 } else { 0.0 };
            for (si, (rs, _, _)) in st.syms.iter().enumerate() {
                let keep_value = file_weight * (1.0 + rs.score);
                drop_candidates.push((fi, si, keep_value));
            }
        }
        drop_candidates.sort_by(|a, b| {
            a.2.total_cmp(&b.2)
                .then_with(|| b.0.cmp(&a.0))
                .then_with(|| b.1.cmp(&a.1))
        });

        let mut kept_per_file: Vec<usize> = states.iter().map(|st| st.syms.len()).collect();

        // First drop symbols from files that have >1 symbol, or from low-ranked non-focus files.
        for (fi, si, _) in &drop_candidates {
            if total_chars <= budget_chars {
                break;
            }
            if kept_per_file[*fi] <= 1 && states[*fi].matched_focus {
                continue;
            }
            let lc = states[*fi].syms[*si].2;
            if states[*fi].syms[*si].1 {
                states[*fi].syms[*si].1 = false;
                total_chars = total_chars.saturating_sub(lc);
                kept_per_file[*fi] -= 1;
            }
        }

        // Drop trailing empty files (files that lost all symbols) before touching focused symbols.
        while file_limit > 0 && kept_per_file[file_limit - 1] == 0 {
            let fi = file_limit - 1;
            total_chars = total_chars.saturating_sub(states[fi].header_chars);
            file_limit -= 1;
        }

        // Phase B: if still over budget, drop lowest-ranked files from the end.
        while total_chars > budget_chars && file_limit > 0 {
            let fi = file_limit - 1;
            let file_sym_chars: usize = states[fi]
                .syms
                .iter()
                .filter(|(_, keep, _)| *keep)
                .map(|(_, _, lc)| *lc)
                .sum();
            total_chars = total_chars.saturating_sub(states[fi].header_chars + file_sym_chars);
            file_limit -= 1;
        }
    }

    // Build final result ONCE (O(N)), then trim exact residual if formatting differed by a few chars.
    let build = |states: &[FileState], file_limit: usize| -> MapRepoResult {
        let mut files_out = Vec::with_capacity(file_limit);
        let mut included_symbols = 0usize;
        for st in &states[..file_limit] {
            let mut syms_out = Vec::new();
            let mut omitted = 0usize;
            for (rs, keep, _) in &st.syms {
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
        res.estimated_tokens = estimate_tokens(&res.render_text_unclamped());
        res
    };

    let mut current = build(&states, file_limit);
    while current.estimated_tokens > budget && file_limit > 0 {
        file_limit -= 1;
        current = build(&states, file_limit);
    }

    let rendered = current.render_text();
    current.estimated_tokens = estimate_tokens(&rendered);
    Ok(current)
}
