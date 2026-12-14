/// A path against one glob, as git's `glob` pathspec reads it: `*` and `?` stay within
/// a component, a `**` component crosses directories, and a pattern with no wildcard
/// also names everything under it.
fn glob(pattern: &[&str], path: &[&str]) -> bool {
    match (pattern.split_first(), path.split_first()) {
        (None, None) => true,
        (Some((&"**", rest)), _) => {
            glob(rest, path)
                || path
                    .split_first()
                    .is_some_and(|(_, tail)| glob(pattern, tail))
        }
        (Some((p, rest)), Some((c, tail))) => component(p, c) && glob(rest, tail),
        (None, Some(_)) => false,
        (Some(_), None) => false,
    }
}

fn component(pattern: &str, name: &str) -> bool {
    match pattern.chars().next() {
        None => name.is_empty(),
        Some('*') => (0..=name.len())
            .filter(|i| name.is_char_boundary(*i))
            .any(|i| component(&pattern[1..], &name[i..])),
        Some('?') => name
            .chars()
            .next()
            .is_some_and(|c| component(&pattern[1..], &name[c.len_utf8()..])),
        Some(c) => name
            .strip_prefix(c)
            .is_some_and(|n| component(&pattern[c.len_utf8()..], n)),
    }
}

fn spec_matches(pattern: &str, path: &str) -> bool {
    let pat: Vec<_> = pattern.split('/').collect();
    let path: Vec<_> = path.split('/').collect();
    let wildcard = pattern.contains(['*', '?']);
    glob(&pat, &path) || (!wildcard && path.len() > pat.len() && glob(&pat, &path[..pat.len()]))
}

/// Whether git's pathspec list selects `path`: some include matches and no
/// `exclude` does.
pub(crate) fn pathspecs_match(specs: &[&str], path: &str) -> bool {
    let mut included = false;
    for spec in specs {
        if let Some(p) = spec.strip_prefix(":(exclude,top,glob)") {
            if spec_matches(p, path) {
                return false;
            }
        } else if *spec == ":(top)" {
            included = true;
        } else {
            let p = spec.strip_prefix(":(top,glob)").expect("a known pathspec");
            included |= spec_matches(p, path);
        }
    }
    included
}
