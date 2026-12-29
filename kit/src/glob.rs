/// Match all of `text` as in `doc.rules.v2`. A `*` matches any run of characters,
/// including an empty run. A `?` matches one Unicode scalar value.
pub fn glob(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while ti < text.len() {
        match pattern.get(pi) {
            Some('*') => {
                star = Some((pi, ti));
                pi += 1;
            }
            Some(&c) if c == '?' || c == text[ti] => {
                pi += 1;
                ti += 1;
            }
            _ => {
                // Retry after the last star, letting it consume one more character.
                let Some((sp, st)) = star else {
                    return false;
                };
                pi = sp + 1;
                ti = st + 1;
                star = Some((sp, ti));
            }
        }
    }
    pattern[pi..].iter().all(|&c| c == '*')
}

#[cfg(test)]
mod tests {
    use super::glob;

    #[test]
    fn globs_match_the_whole_text() {
        for (p, t) in [
            ("gemini-*-neon*", "gemini-4-neon"),
            ("gemini-*-neon*", "gemini-4.1-neon-preview"),
            ("gpt-*-sol", "gpt-6.2-sol"),
            ("*", ""),
            ("r?", "r7"),
            ("a*b*c", "aXbYbc"),
            ("", ""),
            ("**", ""),
            ("a*b", "ab"),
            ("?", "🦀"),
            ("??", "e\u{301}"),
        ] {
            assert!(glob(p, t), "{p:?} {t:?}");
        }
        for (p, t) in [
            ("gpt-*-sol", "gpt-6.2-solar"),
            ("gemini-*-carbon*", "gpt-6.3-astra"),
            ("r?", "r17"),
            ("", "x"),
            ("gpt", "GPT"),
            ("?", ""),
            ("*a", ""),
            ("a*", "ba"),
            ("??", "🦀"),
            ("?", "e\u{301}"),
        ] {
            assert!(!glob(p, t), "{p:?} {t:?}");
        }
    }
}
