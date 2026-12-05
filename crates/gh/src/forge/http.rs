use crate::{Result, invalid};

/// Split `input` on `delim` only when outside `<...>` angle brackets and `"..."` quoted strings.
fn split_outside_angles_and_quotes(input: &str, delim: char) -> Result<Vec<&str>> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut in_angles = false;
    let mut in_quotes = false;
    let mut escaped = false;

    for (idx, ch) in input.char_indices() {
        if in_quotes {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_quotes = false;
            }
        } else if in_angles {
            if ch == '>' {
                in_angles = false;
            }
        } else {
            match ch {
                '<' => in_angles = true,
                '"' => in_quotes = true,
                c if c == delim => {
                    parts.push(&input[start..idx]);
                    start = idx + c.len_utf8();
                }
                _ => {}
            }
        }
    }

    if in_angles || in_quotes || escaped {
        return Err(invalid("malformed Link header"));
    }
    parts.push(&input[start..]);
    Ok(parts)
}

/// Unquote an RFC 8288 parameter value (`"..."` with `\"`/`\\` escapes, or bare token).
fn unquote_link_param(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if let Some(inner) = trimmed.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        let mut out = String::with_capacity(inner.len());
        let mut escaped = false;
        for ch in inner.chars() {
            if escaped {
                out.push(ch);
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else {
                out.push(ch);
            }
        }
        if escaped {
            return Err(invalid("malformed Link header parameter"));
        }
        Ok(out)
    } else if trimmed.starts_with('"') || trimmed.ends_with('"') {
        Err(invalid("malformed Link header parameter"))
    } else {
        Ok(trimmed.to_string())
    }
}

/// Extract all targets with a quoted or unquoted `next` relation from a single RFC 8288 `Link` header field.
///
/// Parses `,` link boundaries and `;` parameter boundaries strictly outside `<...>` targets
/// and `"..."` quoted parameter values, so cursors containing commas or quoted parameters
/// containing commas/semicolons are preserved intact.
pub(crate) fn parse_next_links(header: &str) -> Result<Vec<String>> {
    let mut targets = Vec::new();
    for raw_part in split_outside_angles_and_quotes(header, ',')? {
        let part = raw_part.trim();
        if part.is_empty() {
            continue;
        }
        let Some(after_open) = part.strip_prefix('<') else {
            continue;
        };
        let Some(gt_idx) = after_open.find('>') else {
            return Err(invalid("malformed Link header"));
        };
        let target = after_open[..gt_idx].trim();
        let params_str = after_open[gt_idx + 1..].trim();
        let mut is_next = false;
        for raw_param in split_outside_angles_and_quotes(params_str, ';')? {
            let param = raw_param.trim();
            if param.is_empty() {
                continue;
            }
            let Some((k, v)) = param.split_once('=') else {
                continue;
            };
            if k.trim().eq_ignore_ascii_case("rel") {
                let unquoted = unquote_link_param(v)?;
                if unquoted
                    .split_whitespace()
                    .any(|token| token.eq_ignore_ascii_case("next"))
                {
                    is_next = true;
                }
            }
        }
        if is_next {
            if target.is_empty() {
                return Err(invalid("empty pagination continuation URL in Link header"));
            }
            targets.push(target.to_string());
        }
    }
    Ok(targets)
}
