use crate::graph::ranking::rank_files_and_symbols_limited;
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
    let budget = opts.budget.max(64);
    let max_candidate_files = (budget / 25).clamp(16, 80);
    let ranked = rank_files_and_symbols_limited(conn, &opts.focus, Some(max_candidate_files))?;

    // Top-down budget-aware packing: aim for ~8-12 rich top files instead of either
    // 100+ 1-line stubs OR 3 files dumping every unrelated private helper.
    let budget_chars = budget.saturating_mul(4);
    let overhead_chars = 160usize; // header + optional omitted-files footer
    let mut remaining_chars = budget_chars.saturating_sub(overhead_chars);
    let per_file_cap = if ranked.files.len() >= 4 {
        (budget_chars / 7).clamp(260, 820)
    } else if ranked.files.len() >= 2 {
        (budget_chars * 45 / 100).max(260)
    } else {
        budget_chars
    };
    let max_syms_per_file = if ranked.files.len() >= 4 { 8 } else { usize::MAX };

    let mut files_out: Vec<MapFile> = Vec::new();
    let mut included_symbols = 0usize;

    for rf in ranked.files {
        let header_chars = format!(
            "\n{} ({}, {}L, +99 more)\n",
            rf.file.path, rf.file.language, rf.file.line_count
        )
        .chars()
        .count();
        if remaining_chars < header_chars + 16 {
            break;
        }

        let mut sorted_syms = rf.symbols;
        sorted_syms.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| a.symbol.start_line.cmp(&b.symbol.start_line))
                .then_with(|| a.symbol.name.cmp(&b.symbol.name))
        });

        let total_file_syms = sorted_syms.len();
        let file_budget = remaining_chars.min(per_file_cap);
        let mut used_in_file = header_chars;
        let mut chosen: Vec<MapSymbol> = Vec::new();

        for rs in sorted_syms {
            // Keep all direct focus hits (rs.score >= 10.0) up to file_budget; cap filler symbols.
            if chosen.len() >= max_syms_per_file && rs.score < 10.0 {
                break;
            }
            let line_chars = format!(
                "  L{}-L{} [{}] {}\n",
                rs.symbol.start_line, rs.symbol.end_line, rs.symbol.kind, rs.symbol.signature
            )
            .chars()
            .count();
            if used_in_file + line_chars <= file_budget {
                used_in_file += line_chars;
                chosen.push(MapSymbol {
                    name: rs.symbol.name,
                    kind: rs.symbol.kind,
                    signature: rs.symbol.signature,
                    start_line: rs.symbol.start_line,
                    end_line: rs.symbol.end_line,
                    is_exported: rs.symbol.is_exported,
                });
            }
        }

        // Skip non-empty files that couldn't fit even their highest-ranked symbol.
        if chosen.is_empty() && total_file_syms > 0 {
            continue;
        }

        chosen.sort_by(|a, b| {
            a.start_line
                .cmp(&b.start_line)
                .then_with(|| a.name.cmp(&b.name))
        });

        let omitted = total_file_syms.saturating_sub(chosen.len());
        included_symbols += chosen.len();
        remaining_chars = remaining_chars.saturating_sub(used_in_file);

        files_out.push(MapFile {
            path: rf.file.path,
            language: rf.file.language,
            line_count: rf.file.line_count,
            score: (rf.score * 10000.0).round() / 10000.0,
            matched_focus: rf.matched_focus,
            symbols: chosen,
            omitted_symbols: omitted,
        });
    }

    let mut current = MapRepoResult {
        focus: opts.focus.clone(),
        budget_tokens: budget,
        estimated_tokens: 0,
        total_files: ranked.total_files,
        included_files: files_out.len(),
        omitted_files: ranked.total_files.saturating_sub(files_out.len()),
        total_symbols: ranked.total_symbols,
        included_symbols,
        files: files_out,
    };
    current.estimated_tokens = estimate_tokens(&current.render_text_unclamped());

    // Exact residual trim in case overhead estimate was slightly tight.
    while current.estimated_tokens > budget && !current.files.is_empty() {
        let last = current.files.pop().unwrap();
        current.included_symbols = current.included_symbols.saturating_sub(last.symbols.len());
        current.included_files = current.files.len();
        current.omitted_files = current.total_files.saturating_sub(current.included_files);
        current.estimated_tokens = estimate_tokens(&current.render_text_unclamped());
    }

    let rendered = current.render_text();
    current.estimated_tokens = estimate_tokens(&rendered);
    Ok(current)
}
