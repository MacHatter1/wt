pub const MAX_AGENTS_POINTER_TOKENS: usize = 40;
pub const MAX_OPEN_TOKENS: usize = 200;
pub const MAX_INSPECT_TOKENS: usize = 250;
pub const MAX_RUN_PASS_TOKENS: usize = 80;
pub const MAX_RUN_FAIL_TOKENS: usize = 400;

/// Conservative deterministic token estimator for JSON and CLI output.
/// Uses max(chars / 3.5, punctuation-split word count) so budgets are never undercounted.
pub fn estimate_tokens(text: &str) -> usize {
    if text.is_empty() {
        return 0;
    }
    let by_chars = (text.chars().count() * 10).div_ceil(35);
    let mut by_pieces = 0usize;
    let mut in_word = false;
    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            if !in_word {
                by_pieces += 1;
                in_word = true;
            }
        } else {
            in_word = false;
            if !ch.is_whitespace() {
                by_pieces += 1;
            }
        }
    }
    by_chars.max(by_pieces / 2 + by_pieces % 2)
}

/// Asserts that `payload` fits within `max_tokens` (equality `<=` allowed).
pub fn assert_within_token_budget(
    label: &str,
    payload: &str,
    max_tokens: usize,
) -> Result<usize, String> {
    let tokens = estimate_tokens(payload);
    if tokens <= max_tokens {
        Ok(tokens)
    } else {
        Err(format!(
            "{label} exceeded token budget: {tokens} > {max_tokens} tokens\npayload: {payload}"
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_is_zero_tokens() {
        assert_eq!(estimate_tokens(""), 0);
        assert!(assert_within_token_budget("empty", "", 0).is_ok());
    }

    #[test]
    fn equality_boundary_passes() {
        let sample = "hello";
        let n = estimate_tokens(sample);
        assert!(assert_within_token_budget("exact", sample, n).is_ok());
        assert!(assert_within_token_budget("under", sample, n.saturating_sub(1)).is_err());
    }
}
