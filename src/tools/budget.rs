/// Deterministic token estimator (~4 characters per token, rounded up).
pub fn estimate_tokens(text: &str) -> usize {
    let chars = text.chars().count();
    if chars == 0 {
        0
    } else {
        (chars + 3) / 4
    }
}

/// Hard-caps a string to stay within `budget_tokens` using ~4 chars/token.
pub fn clamp_to_budget(text: String, budget_tokens: usize) -> String {
    if estimate_tokens(&text) <= budget_tokens {
        return text;
    }
    let max_chars = budget_tokens.saturating_mul(4);
    if max_chars <= 20 {
        return text.chars().take(max_chars).collect();
    }
    let suffix = "\n...[truncated]";
    let keep = max_chars.saturating_sub(suffix.chars().count());
    let mut cut: String = text.chars().take(keep).collect();
    if let Some(last_nl) = cut.rfind('\n') {
        if last_nl > cut.len() / 2 {
            cut.truncate(last_nl);
        }
    }
    cut.push_str(suffix);
    cut
}
