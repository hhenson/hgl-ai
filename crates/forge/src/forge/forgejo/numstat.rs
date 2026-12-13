//! Git's default `diff --numstat` line counts for one text file from its two blobs, or
//! nothing where that cannot be shown exact (r5 5891, 5948).
//!
//! Forgejo's per-file counts (its files endpoint and raw patch) come from Git's histogram
//! algorithm; only its pull request totals are Git's default diff. Git's default diff
//! (xdiff) first discards lines (`xdl_cleanup_records`): a line with no match in the
//! other file, and a "multimatch" line (count in the other file at or above `bogosqrt` of
//! its own file's line count) that `xdl_clean_mmatch` finds inside runs of unmatched lines.
//! This module reproduces those decisions. Its search over the kept lines is minimal until
//! while its search rounds stay under 256 (`XDL_HEUR_MIN_COST`, `XDL_MAX_COST_MIN`). Each
//! round of `xdl_split` extends both ends by one edit and the middle is found by round
//! ceil(D/2), before the heuristic checks, so an edit of D ≤ 510 lines never reaches them;
//! hunk shifting does not change counts. So a count is given when the kept lines' minimal
//! edit is at most 510 lines;
//! otherwise there is no count.
//!
//! Text or binary follows Git's `diff` attribute, which Forgejo's Git does not apply (it
//! counts lines of a `-diff` file): `binary` or `-diff` makes a path binary (no lines),
//! `diff` makes it text, unset leaves Git's own test (a NUL in the first 8000 bytes). A
//! diff driver, a macro definition, a quoted, negated or bracketed pattern, or a
//! `.gitattributes` that is not a regular file cannot be reproduced and gives
//! [`DiffAttr::Unknown`].

use std::collections::HashMap;

use super::super::LineCountBound;

/// Most Myers diagonal and snake steps one count may take.
pub(super) const MAX_DIFF_STEPS: usize = 16_000_000;
/// The edit cost at which xdiff's heuristics may make its diff non-minimal.
/// The largest kept-line edit whose search finishes before xdiff's heuristics can apply.
const MAX_EXACT_COST: u64 = 510;

/// Whether Git treats content as binary by itself: a NUL byte in its first 8000 bytes.
pub(super) fn is_binary(bytes: &[u8]) -> bool {
    bytes[..bytes.len().min(8000)].contains(&0)
}

/// Lines added and deleted by Git's default diff of `old` to `new` (a line keeps its
/// newline, so a changed last-line ending counts as Git counts it), or a proven lower bound
/// on `additions + deletions` when exact counts cannot be established within
/// [`MAX_EXACT_COST`] and `max_steps`.
///
/// Uses Myers' `O((N + M) * D)` forward search bounded by `D <= MAX_EXACT_COST`, so large
/// files with edits within the exact cost (e.g. >4,000 kept lines, `hgl-ai#1990`) still get
/// exact counts instead of failing a quadratic `N * M` cell cap.
pub(super) fn git_line_counts_bound(old: &[u8], new: &[u8], max_steps: usize) -> LineCountBound {
    let a: Vec<&[u8]> = old.split_inclusive(|c| *c == b'\n').collect();
    let b: Vec<&[u8]> = new.split_inclusive(|c| *c == b'\n').collect();
    let pre = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let suf = a[pre..]
        .iter()
        .rev()
        .zip(b[pre..].iter().rev())
        .take_while(|(x, y)| x == y)
        .count();
    let (am, bm) = (&a[pre..a.len() - suf], &b[pre..b.len() - suf]);
    if am.is_empty() || bm.is_empty() {
        return LineCountBound::Exact {
            additions: bm.len() as u64,
            deletions: am.len() as u64,
        };
    }
    let (in_a, in_b) = (occurrences(&a), occurrences(&b));
    // `xdl_cleanup_records`: the lines Git discards before its search are always changed.
    let ka = kept(am, &in_b, multimatch_limit(a.len()));
    let kb = kept(bm, &in_a, multimatch_limit(b.len()));
    let discarded = ((am.len() - ka.len()) as u64).saturating_add((bm.len() - kb.len()) as u64);
    let len_diff = ka.len().abs_diff(kb.len()) as u64;
    if len_diff > MAX_EXACT_COST {
        return LineCountBound::AtLeast(discarded.saturating_add(len_diff));
    }
    // Intern kept lines to `u32` IDs so the Myers snake compares integers.
    fn intern<'a>(ids: &mut HashMap<&'a [u8], u32>, lines: &[&'a [u8]]) -> Vec<u32> {
        lines
            .iter()
            .map(|l| {
                let next = ids.len() as u32;
                *ids.entry(*l).or_insert(next)
            })
            .collect()
    }
    let mut ids: HashMap<&[u8], u32> = HashMap::with_capacity(ka.len().min(kb.len()));
    let ia = intern(&mut ids, &ka);
    let ib = intern(&mut ids, &kb);
    let n = ia.len();
    let m = ib.len();
    let max_d = MAX_EXACT_COST as usize;
    let off = max_d + 1;
    // `v[k + off]` holds the furthest `x` reached on diagonal `k = x - y`, or `-1` when
    // unreachable. Keeping bounds checked (`0 <= x <= n`, `0 <= y <= m`) prevents an
    // out-of-bounds diagonal from overwriting a reachable grid point.
    let mut v = vec![-1isize; 2 * max_d + 3];
    let mut steps = 0usize;
    let mut x = 0usize;
    while x < n && x < m && ia[x] == ib[x] {
        steps += 1;
        if steps > max_steps {
            return LineCountBound::AtLeast(discarded);
        }
        x += 1;
    }
    v[off] = x as isize;
    if x == n && x == m {
        return LineCountBound::Exact {
            additions: (bm.len() - n) as u64,
            deletions: (am.len() - n) as u64,
        };
    }
    for d in 1..=max_d {
        let d_i = d as isize;
        let mut k = -d_i;
        while k <= d_i {
            steps += 1;
            if steps > max_steps {
                return LineCountBound::AtLeast(discarded.saturating_add(d as u64));
            }
            let idx = (k + off as isize) as usize;
            let down = if k < d_i && v[idx + 1] >= 0 {
                let xd = v[idx + 1];
                (xd - k <= m as isize).then_some(xd)
            } else {
                None
            };
            let right = if k > -d_i && v[idx - 1] >= 0 {
                let xr = v[idx - 1] + 1;
                (xr <= n as isize).then_some(xr)
            } else {
                None
            };
            let Some(start_x) = down.max(right) else {
                v[idx] = -1;
                k += 2;
                continue;
            };
            let mut x = start_x as usize;
            let mut y = (start_x - k) as usize;
            while x < n && y < m && ia[x] == ib[y] {
                steps += 1;
                if steps > max_steps {
                    return LineCountBound::AtLeast(discarded.saturating_add(d as u64));
                }
                x += 1;
                y += 1;
            }
            v[idx] = x as isize;
            if x == n && y == m {
                let common = (n + m - d) / 2;
                return LineCountBound::Exact {
                    additions: (bm.len() - common) as u64,
                    deletions: (am.len() - common) as u64,
                };
            }
            k += 2;
        }
    }
    // Every minimal edit of `ka` to `kb` has cost strictly greater than `MAX_EXACT_COST`.
    LineCountBound::AtLeast(discarded.saturating_add(MAX_EXACT_COST + 1))
}

/// Exact Git default line counts, or `None` when [`git_line_counts_bound`] could only
/// establish a lower bound.
#[cfg(test)]
fn git_line_counts(old: &[u8], new: &[u8], max_steps: usize) -> Option<(u64, u64)> {
    match git_line_counts_bound(old, new, max_steps) {
        LineCountBound::Exact {
            additions,
            deletions,
        } => Some((additions, deletions)),
        LineCountBound::AtLeast(_) => None,
    }
}

/// `XDL_SIMSCAN_WINDOW` and `XDL_KPDIS_RUN` of xdiff.
const SIMSCAN_WINDOW: usize = 100;
const KPDIS_RUN: usize = 4;

/// The lines of `mid` (one file's middle) that `xdl_cleanup_records` keeps for the search:
/// those with a match in the other file, less multimatch lines (count in the other file at
/// or above `limit`) that `xdl_clean_mmatch` discards.
fn kept<'a>(mid: &[&'a [u8]], other: &HashMap<&[u8], usize>, limit: usize) -> Vec<&'a [u8]> {
    let dis: Vec<u8> = mid
        .iter()
        .map(|l| match other.get(l).copied().unwrap_or(0) {
            0 => 0,
            n if n >= limit => 2,
            _ => 1,
        })
        .collect();
    let last = mid.len().saturating_sub(1);
    mid.iter()
        .enumerate()
        .filter(|(i, _)| dis[*i] == 1 || (dis[*i] == 2 && !clean_mmatch(&dis, *i, 0, last)))
        .map(|(_, l)| *l)
        .collect()
}

/// `xdl_clean_mmatch`: whether the multimatch line `i` is discarded, being inside a run of
/// unmatched lines on both sides (within the scan window) that outweighs the multimatch
/// lines in it.
fn clean_mmatch(dis: &[u8], i: usize, s: usize, e: usize) -> bool {
    let s = s.max(i.saturating_sub(SIMSCAN_WINDOW));
    let e = e.min(i + SIMSCAN_WINDOW);
    let (mut rdis0, mut rpdis0) = (0usize, 1usize);
    let mut r = 1;
    while r <= i && i - r >= s {
        match dis[i - r] {
            0 => rdis0 += 1,
            2 => rpdis0 += 1,
            _ => break,
        }
        r += 1;
    }
    if rdis0 == 0 {
        return false;
    }
    let (mut rdis1, mut rpdis1) = (0usize, 1usize);
    r = 1;
    while i + r <= e {
        match dis[i + r] {
            0 => rdis1 += 1,
            2 => rpdis1 += 1,
            _ => break,
        }
        r += 1;
    }
    if rdis1 == 0 {
        return false;
    }
    let (rdis, rpdis) = (rdis0 + rdis1, rpdis0 + rpdis1);
    rpdis * KPDIS_RUN < rpdis + rdis
}

/// xdiff's multimatch limit for a file of `records` lines: `xdl_bogosqrt`, capped at
/// `XDL_MAX_EQLIMIT`.
fn multimatch_limit(records: usize) -> usize {
    let (mut n, mut i) = (records, 1usize);
    while n > 0 {
        i <<= 1;
        n >>= 2;
    }
    i.min(1024)
}

/// How often each line occurs.
fn occurrences<'a>(lines: &[&'a [u8]]) -> HashMap<&'a [u8], usize> {
    let mut n = HashMap::new();
    for l in lines {
        *n.entry(*l).or_default() += 1;
    }
    n
}

/// Longest attribute pattern matched here, in bytes and in `/`-separated components; a
/// longer one is treated as unknown (r16 6011).
const MAX_PATTERN_BYTES: usize = 256;
const MAX_PATTERN_PARTS: usize = 32;

/// Lines of a text blob as Git counts them (a last line without a newline counts).
pub(super) fn line_count(bytes: &[u8]) -> u64 {
    bytes.split_inclusive(|c| *c == b'\n').count() as u64
}

/// What the `diff` attribute makes of a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DiffAttr {
    /// Not set: Git's own binary test decides.
    Unspecified,
    /// `diff`: text whatever its bytes.
    Text,
    /// `binary` or `-diff`: binary, no line counts.
    Binary,
    /// Cannot be reproduced here.
    Unknown,
}

/// An attribute assignment that bears on `diff`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Token {
    /// `diff` (Text), `-diff` (Binary), `!diff` (Unspecified, but set), `diff=driver`
    /// (Unknown).
    Diff(DiffAttr),
    /// The built-in `binary` macro: `true` only when set (`binary`), which is when Git
    /// expands it to `-diff`; any other value sets `binary` without expanding.
    Binary(bool),
}

enum Line {
    /// A pattern and its assignments that bear on `diff`, in line order.
    Rule(String, Vec<Token>),
    /// A line whose effect on `diff` cannot be reproduced.
    Unknown,
}

/// Git's separators in an attributes line (attr.c `blank`): nothing else, so a
/// non-breaking space or a vertical tab is part of a pattern or name.
const BLANK: [char; 4] = [' ', '\t', '\r', '\n'];

/// Git's longest attributes line (attr.c `ATTR_MAX_LINE_LENGTH`); a longer one is ignored
/// by recent Git and was read by older Git, so it cannot be reproduced.
const MAX_LINE_BYTES: usize = 2048;

/// The `.gitattributes` files of one tree that bear on `diff`: each directory (`""` for
/// the root, else `dir/`) with its relevant lines in order.
#[derive(Default)]
pub(super) struct Attributes {
    files: Vec<(String, Vec<Line>)>,
}

impl Attributes {
    /// Add the `.gitattributes` of `dir`; `None` content when it is not a regular file.
    /// Content that is not UTF-8, or holds a NUL, is unknown: Git reads a line only up to a
    /// NUL (attr.c `read_attr_from_buf`, `parse_attr_line`), which this parser does not
    /// reproduce (r6 6214).
    pub(super) fn add(&mut self, dir: &str, content: Option<&[u8]>) {
        let lines = match content.map(std::str::from_utf8) {
            Some(Ok(text)) if !text.contains('\0') => parse(text),
            _ => vec![Line::Unknown],
        };
        self.files.push((dir.to_owned(), lines));
        self.files
            .sort_by_key(|(d, _)| d.bytes().filter(|b| *b == b'/').count());
    }

    /// The effective `diff` attribute of `path`, as Git fills it (attr.c `fill`,
    /// `fill_one`, `macroexpand_one`): from the deepest file's last line back, and within a
    /// line from its last assignment back, the first value an attribute gets is kept; when
    /// `binary` is first set there it expands to `-diff`, if `diff` has no value yet. Any
    /// line that cannot be reproduced, in a file that applies, makes it unknown.
    pub(super) fn diff(&self, path: &str) -> DiffAttr {
        let mut diff = None;
        let mut binary = None;
        let mut unknown = false;
        for (dir, lines) in self.files.iter().rev() {
            let Some(rel) = path.strip_prefix(dir.as_str()) else {
                continue;
            };
            for line in lines.iter().rev() {
                let tokens = match line {
                    Line::Unknown => {
                        unknown = true;
                        continue;
                    }
                    Line::Rule(pattern, tokens) if matches(pattern, rel) => tokens,
                    Line::Rule(..) => continue,
                };
                for token in tokens.iter().rev() {
                    match *token {
                        Token::Diff(value) => {
                            diff.get_or_insert(value);
                        }
                        Token::Binary(set) => {
                            if binary.is_none() {
                                binary = Some(set);
                                if set {
                                    diff.get_or_insert(DiffAttr::Binary);
                                }
                            }
                        }
                    }
                }
            }
        }
        if unknown {
            return DiffAttr::Unknown;
        }
        diff.unwrap_or(DiffAttr::Unspecified)
    }
}

/// The directories whose `.gitattributes` can apply to `path`: `""`, `a/`, `a/b/`, ...
pub(super) fn attribute_dirs(path: &str) -> Vec<String> {
    let mut out = vec![String::new()];
    for (i, c) in path.char_indices() {
        if c == '/' {
            out.push(path[..=i].to_owned());
        }
    }
    out
}

/// The lines of one `.gitattributes` as Git reads them (attr.c `read_attr_from_buf`,
/// `parse_attr_line`, `parse_attr`): a leading byte order mark skipped, lines split at LF,
/// fields at [`BLANK`] only, a comment only where `#` is the first field's first byte. A
/// line with any invalid attribute name is discarded whole, as Git discards it.
fn parse(text: &str) -> Vec<Line> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut out = Vec::new();
    for raw in text.split('\n') {
        if raw.len() >= MAX_LINE_BYTES {
            out.push(Line::Unknown);
            continue;
        }
        let mut fields = raw.split(BLANK).filter(|f| !f.is_empty());
        let Some(pattern) = fields.next() else {
            continue;
        };
        if pattern.starts_with('#') {
            continue;
        }
        if pattern.starts_with("[attr]") || pattern.starts_with('"') {
            out.push(Line::Unknown);
            continue;
        }
        let Some(tokens) = fields.map(token).collect::<Option<Vec<_>>>() else {
            // An invalid attribute name: Git ignores the whole line.
            continue;
        };
        let tokens: Vec<Token> = tokens.into_iter().flatten().collect();
        if tokens.is_empty() {
            continue;
        }
        if pattern.starts_with('!')
            || pattern.contains(['[', '\\'])
            || pattern.len() > MAX_PATTERN_BYTES
            || pattern.split('/').count() > MAX_PATTERN_PARTS
        {
            out.push(Line::Unknown);
        } else if !pattern.ends_with('/') {
            // A directory-only pattern never matches a file.
            out.push(Line::Rule(pattern.to_owned(), tokens));
        }
    }
    out
}

/// One attribute field: `None` when its name is invalid (the line is then discarded),
/// `Some(None)` when it does not bear on `diff`. `NAME`, `-NAME`, `!NAME` and `NAME=VALUE`
/// as attr.c `parse_attr` reads them; a `-` or `!` prefix wins over a value.
fn token(field: &str) -> Option<Option<Token>> {
    let (name, value) = match field.split_once('=') {
        Some((name, value)) => (name, Some(value)),
        None => (field, None),
    };
    let (prefix, name) = match name.as_bytes().first() {
        Some(b'-') => (Some('-'), &name[1..]),
        Some(b'!') => (Some('!'), &name[1..]),
        _ => (None, name),
    };
    let valid = !name.is_empty()
        && !name.starts_with('-')
        && !name.starts_with("builtin_")
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'.' | b'_'));
    if !valid {
        return None;
    }
    Some(match (name, prefix, value) {
        ("diff", Some('-'), _) => Some(Token::Diff(DiffAttr::Binary)),
        ("diff", Some(_), _) => Some(Token::Diff(DiffAttr::Unspecified)),
        ("diff", None, None) => Some(Token::Diff(DiffAttr::Text)),
        ("diff", None, Some(_)) => Some(Token::Diff(DiffAttr::Unknown)),
        ("binary", None, None) => Some(Token::Binary(true)),
        ("binary", ..) => Some(Token::Binary(false)),
        _ => None,
    })
}

/// Git's attribute pattern match of `pattern` against `rel` (relative to the file's dir):
/// with a slash it is anchored and matched by component (`**` spans directories); without
/// one it matches the base name. Both matchers are iterative and quadratic at most, with
/// patterns bounded at parse time ([`MAX_PATTERN_BYTES`], [`MAX_PATTERN_PARTS`]).
fn matches(pattern: &str, rel: &str) -> bool {
    // Any slash (a leading one included) anchors the pattern to the file's directory.
    let anchored = pattern.contains('/');
    let pattern = pattern.strip_prefix('/').unwrap_or(pattern);
    if !anchored {
        return component(
            pattern.as_bytes(),
            rel.rsplit('/').next().unwrap_or(rel).as_bytes(),
        );
    }
    let p: Vec<&str> = pattern.split('/').collect();
    let s: Vec<&str> = rel.split('/').collect();
    components(&p, &s)
}

/// Pattern components against path components: `**` matches zero or more components,
/// a trailing `**` everything inside (at least one). `ok[j]` is whether `p[i..]` matches
/// `s[j..]`, computed from the last pattern component back.
fn components(p: &[&str], s: &[&str]) -> bool {
    let mut ok = vec![false; s.len() + 1];
    ok[s.len()] = true;
    for (i, part) in p.iter().enumerate().rev() {
        let mut next = vec![false; s.len() + 1];
        for j in (0..=s.len()).rev() {
            next[j] = match *part {
                "**" if i + 1 == p.len() => j < s.len(),
                "**" => ok[j] || (j < s.len() && next[j + 1]),
                part => j < s.len() && ok[j + 1] && component(part.as_bytes(), s[j].as_bytes()),
            };
        }
        ok = next;
    }
    ok[0]
}

/// `*` and `?` within one path component; `reach[j]` is whether the pattern so far
/// matches the first `j` bytes of `s`.
fn component(p: &[u8], s: &[u8]) -> bool {
    let mut reach = vec![false; s.len() + 1];
    reach[0] = true;
    for &c in p {
        let mut next = vec![false; s.len() + 1];
        match c {
            b'*' => {
                let mut any = false;
                for j in 0..=s.len() {
                    any |= reach[j];
                    next[j] = any;
                }
            }
            b'?' => next[1..].copy_from_slice(&reach[..s.len()]),
            c => {
                for j in 1..=s.len() {
                    next[j] = reach[j - 1] && s[j - 1] == c;
                }
            }
        }
        reach = next;
    }
    reach[s.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(n: usize, tag: &str) -> String {
        (0..n).map(|i| format!("{tag}{i}\n")).collect()
    }

    fn n(a: &str, b: &str) -> Option<(u64, u64)> {
        git_line_counts(a.as_bytes(), b.as_bytes(), MAX_DIFF_STEPS)
    }

    #[test]
    fn counts_are_given_only_where_they_equal_git_default_diff() {
        assert_eq!(n("a\nb\nc\n", "a\nB\nc\n"), Some((1, 1)));
        assert_eq!(n("one\ntwo\nthree", "one\n2\nthree\nfour\n"), Some((3, 2)));
        assert_eq!(n("a\nb\nc\nd\n", "b\nc\nd\na\n"), Some((1, 1)));
        assert_eq!(n("", "x\ny\n"), Some((2, 0)));
        assert_eq!(n("x\ny\n", ""), Some((0, 2)));
        // Pure insertion and deletion are exact even with repeated lines.
        assert_eq!(n("a\na\n", "a\nb\nb\na\n"), Some((2, 0)));
        // r5 5891: Git discards the multimatch `common` inside runs of unmatched lines
        // and gives 33/9 where a minimal diff gives 32/8 (`git diff --numstat`).
        let old = "old\n".repeat(4) + "common\n" + &"old\n".repeat(4);
        let new = "new\n".to_owned()
            + &"common\n".repeat(4)
            + "new\n"
            + &(0..27).map(|i| format!("extra{i}\n")).collect::<String>();
        assert_eq!(n(&old, &new), Some((33, 9)));
        // r5 5948: Git's default gives 3/3 where histogram (Forgejo's per-file counts) gives 4/4.
        let letters = |w: &str| w.chars().map(|c| format!("{c}\n")).collect::<String>();
        assert_eq!(
            n(&letters("ccadaddac"), &letters("cacadcdab")),
            Some((3, 3))
        );
        // Repeats below the limit (`bogosqrt(12)` = 8) are counted.
        let old = "{\n".to_owned() + &"}\n".repeat(3) + &lines(8, "a");
        let new = "{\n".to_owned() + &"}\n".repeat(3) + &lines(8, "b");
        assert_eq!(n(&old, &new), Some((8, 8)));
        assert_eq!(
            (
                multimatch_limit(9),
                multimatch_limit(100),
                multimatch_limit(1 << 30)
            ),
            (4, 16, 1024)
        );
        // Unmatched lines never reach the search: a full rewrite is exact.
        let many = |c: char| (0..200).map(|i| format!("{c}{i}\n")).collect::<String>();
        assert_eq!(n(&many('a'), &many('b')), Some((200, 200)));
        // A kept-line edit over 510 may be cut short by xdiff's heuristics.
        let up = lines(300, "l");
        let down: String = (0..300).rev().map(|i| format!("l{i}\n")).collect();
        assert_eq!(n(&up, &down), None);
        assert_eq!(
            git_line_counts_bound(up.as_bytes(), down.as_bytes(), MAX_DIFF_STEPS),
            LineCountBound::AtLeast(MAX_EXACT_COST + 1)
        );
        // An edit of 398 (200 reversed lines) is within the bound: Git gives 199/199.
        let up2 = lines(200, "l");
        let down2: String = (0..200).rev().map(|i| format!("l{i}\n")).collect();
        assert_eq!(n(&up2, &down2), Some((199, 199)));
        // Step cap bounds search work and still returns a valid lower bound.
        assert_eq!(git_line_counts(up2.as_bytes(), down2.as_bytes(), 100), None);
        assert!(matches!(
            git_line_counts_bound(up2.as_bytes(), down2.as_bytes(), 100),
            LineCountBound::AtLeast(bound) if bound <= 398
        ));
        // hgl-ai#1990: large files (>4,000 kept lines, >16M N*M cells) with edits inside
        // MAX_EXACT_COST get exact counts under Myers' O((N+M)*D) search.
        let mut big_old: Vec<String> = (0..5000).map(|i| format!("row_{i}\n")).collect();
        let mut big_new = big_old.clone();
        big_new[5] = "changed_top\n".into();
        big_new.insert(2500, "inserted_mid_1\n".into());
        big_new.insert(2501, "inserted_mid_2\n".into());
        big_new[4990] = "changed_bot\n".into();
        let big_old_s = big_old.concat();
        let big_new_s = big_new.concat();
        assert_eq!(n(&big_old_s, &big_new_s), Some((4, 2)));
        // Asymmetric kept lengths (`n != m`) never pollute reachable diagonals.
        big_old.truncate(1);
        let asym_new = "z\n".repeat(5) + &big_old[0];
        assert_eq!(n(&big_old[0], &asym_new), Some((5, 0)));
    }

    fn attrs(files: &[(&str, &str)]) -> Attributes {
        let mut a = Attributes::default();
        for (dir, text) in files {
            a.add(dir, Some(text.as_bytes()));
        }
        a
    }

    #[test]
    fn the_diff_attribute_follows_git_precedence_and_patterns() {
        let a = attrs(&[
            (
                "",
                "*.dat diff\ncrates/console/web/dist/** -diff\n*.lock binary\n# c\n*.md text\n",
            ),
            ("docs/", "*.dat !diff\n"),
        ]);
        assert_eq!(a.diff("source.dat"), DiffAttr::Text);
        assert_eq!(a.diff("x/y/source.dat"), DiffAttr::Text);
        assert_eq!(a.diff("docs/a.dat"), DiffAttr::Unspecified);
        assert_eq!(
            a.diff("crates/console/web/dist/assets/i.js"),
            DiffAttr::Binary
        );
        assert_eq!(a.diff("crates/console/web/dist"), DiffAttr::Unspecified);
        assert_eq!(a.diff("Cargo.lock"), DiffAttr::Binary);
        assert_eq!(a.diff("README.md"), DiffAttr::Unspecified);
        // Later lines override earlier ones.
        assert_eq!(
            attrs(&[("", "* -diff\n*.rs diff\n")]).diff("a.rs"),
            DiffAttr::Text
        );
        // `**/` spans zero or more directories; anchored patterns are relative.
        let b = attrs(&[("", "**/gen/*.rs -diff\n/top.txt -diff\n")]);
        assert_eq!(b.diff("gen/a.rs"), DiffAttr::Binary);
        assert_eq!(b.diff("x/y/gen/a.rs"), DiffAttr::Binary);
        assert_eq!(b.diff("x/top.txt"), DiffAttr::Unspecified);
        assert_eq!(b.diff("top.txt"), DiffAttr::Binary);
        // What cannot be reproduced is unknown, for paths under that file only.
        for text in [
            "*.rs diff=rust\n",
            "[attr]mine -diff\n",
            "[ab].rs -diff\n",
            "\"a b\" -diff\n",
        ] {
            assert_eq!(
                attrs(&[("", text)]).diff("a.rs"),
                DiffAttr::Unknown,
                "{text}"
            );
        }
        assert_eq!(
            attrs(&[("sub/", "*.rs diff=rust\n")]).diff("a.rs"),
            DiffAttr::Unspecified
        );
        let mut odd = Attributes::default();
        odd.add("", None);
        assert_eq!(odd.diff("a.rs"), DiffAttr::Unknown);
        assert_eq!(attribute_dirs("a/b/c.rs"), ["", "a/", "a/b/"]);
    }

    /// r6 6176: lines are read as Git's attr.c reads them, checked against
    /// `git check-attr diff` (Git 2.56) for each case: fields split at space, tab, CR and LF
    /// only; a line with an invalid attribute name discarded whole; `binary` expanding to
    /// `-diff` where it is first set, from the last line back, only if `diff` has no value.
    #[test]
    fn attribute_lines_are_read_as_git_reads_them() {
        use DiffAttr::*;
        let nbsp = "a.rs\u{a0}copy -diff\n";
        let long = format!("{} -diff\n", "a".repeat(2048));
        let cases: &[(&str, &str, DiffAttr)] = &[
            // A comment token is an invalid name: the whole line is ignored.
            ("*.rs -diff # generated\n", "a.rs", Unspecified),
            ("*.rs -diff\n", "a.rs", Binary),
            // Separators are ASCII only: the pattern holds the NBSP or vertical tab.
            (nbsp, "a.rs", Unspecified),
            (nbsp, "a.rs\u{a0}copy", Binary),
            ("*.x\u{b}-diff\n", "a.x", Unspecified),
            ("*.x\t-diff\r\n", "a.x", Binary),
            ("\u{feff}*.x -diff\n", "a.x", Binary),
            ("  #*.x -diff\n", "a.x", Unspecified),
            // Invalid names discard the line; an empty value does not.
            ("*.x -diff builtin_x\n", "a.x", Unspecified),
            ("*.x -diff -\n", "a.x", Unspecified),
            ("*.x -diff =b\n", "a.x", Unspecified),
            ("*.x -diff a=\n", "a.x", Binary),
            ("*.x -diff=foo\n", "a.x", Binary),
            ("*.x diff=foo\n", "a.x", Unknown),
            ("*.x diff=foo\n*.x -diff\n", "a.x", Binary),
            // The `binary` macro.
            ("*.x diff\n*.x binary\n", "a.x", Binary),
            ("*.x binary\n*.x diff\n", "a.x", Text),
            ("*.x binary\n*.x -binary\n", "a.x", Unspecified),
            ("*.x -binary\n*.x binary\n", "a.x", Binary),
            ("*.x binary diff\n", "a.x", Text),
            ("*.x diff binary\n", "a.x", Binary),
            ("*.x !diff\n*.x binary\n", "a.x", Binary),
            ("*.x binary\n*.x !diff\n", "a.x", Unspecified),
            ("*.x binary=1\n", "a.x", Unspecified),
            // Recent Git ignores a line of 2048 bytes or more; older Git read it.
            (&long, "a.x", Unknown),
        ];
        for (text, path, want) in cases {
            assert_eq!(attrs(&[("", text)]).diff(path), *want, "{text:?} {path:?}");
        }
        // r6 6214: Git stops a line at a NUL (`*.rs a=x<NUL> -diff` leaves `diff`
        // unspecified); a blob holding one is unknown rather than read past it.
        assert_eq!(attrs(&[("", "*.rs a=x\0 -diff\n")]).diff("a.rs"), Unknown);
        assert_eq!(attrs(&[("", "*.rs -diff\0x\n")]).diff("a.rs"), Unknown);
        assert_eq!(
            attrs(&[("d/", "*.rs a=x\0 -diff\n")]).diff("a.rs"),
            Unspecified
        );
        // A deeper file's `!diff` keeps a shallower `binary` from expanding.
        let a = attrs(&[("", "*.x binary\n"), ("d/", "*.x !diff\n")]);
        assert_eq!((a.diff("d/a.x"), a.diff("a.x")), (Unspecified, Binary));
    }

    /// Integration tier (real `git`): the cases above agree with `git check-attr diff`.
    #[cfg(feature = "integration-tests")]
    #[test]
    fn attribute_lines_agree_with_git_check_attr() {
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}");
            String::from_utf8(out.stdout).unwrap()
        };
        git(&["init", "-q", "."]);
        for (text, path) in [
            ("*.rs -diff # generated\n", "a.rs"),
            ("a.rs\u{a0}copy -diff\n", "a.rs"),
            ("a.rs\u{a0}copy -diff\n", "a.rs\u{a0}copy"),
            ("*.x\u{b}-diff\n", "a.x"),
            ("*.x -diff=foo\n", "a.x"),
            ("*.x diff\n*.x binary\n", "a.x"),
            ("*.x binary\n*.x -binary\n", "a.x"),
            ("*.x -binary\n*.x binary\n", "a.x"),
            ("*.x !diff\n*.x binary\n", "a.x"),
            ("*.x binary\n*.x !diff\n", "a.x"),
            ("*.x -diff a=\n", "a.x"),
            ("*.x -diff =b\n", "a.x"),
        ] {
            std::fs::write(dir.path().join(".gitattributes"), text).unwrap();
            let out = git(&["check-attr", "diff", "--", path]);
            let value = out.trim_end().rsplit(": ").next().unwrap();
            let want = match value {
                "set" => DiffAttr::Text,
                "unset" => DiffAttr::Binary,
                "unspecified" => DiffAttr::Unspecified,
                _ => DiffAttr::Unknown,
            };
            assert_eq!(attrs(&[("", text)]).diff(path), want, "{text:?} {path:?}");
        }
    }

    /// r16 6011: matching is iterative and bounded. Patterns that made the recursive
    /// matcher exponential in time or deep in stack finish at once, and longer ones are
    /// unknown rather than matched.
    #[test]
    fn attribute_matching_is_bounded() {
        let name = "a".repeat(200);
        let stars = "*a".repeat(40) + "*b";
        assert!(!component(stars.as_bytes(), name.as_bytes()));
        assert!(component(b"*a*a*a*", name.as_bytes()));
        let deep = vec!["**"; 31].join("/") + "/z";
        let path = vec!["d"; 300].join("/") + "/z";
        assert!(matches(&deep, &path));
        assert!(!matches(&deep, &(vec!["d"; 300].join("/") + "/y")));
        let with = |pattern: &str| attrs(&[("", &format!("{pattern} -diff\n"))]).diff("a/b.rs");
        assert_eq!(with(&("*".repeat(256))), DiffAttr::Binary);
        assert_eq!(with(&("*".repeat(257))), DiffAttr::Unknown);
        assert_eq!(
            with(&(vec!["**"; 32].join("/") + "/b.rs")),
            DiffAttr::Unknown
        );
        assert_eq!(
            with(&(vec!["**"; 30].join("/") + "/b.rs")),
            DiffAttr::Binary
        );
        assert_eq!(
            (line_count(b""), line_count(b"a\nb"), line_count(b"a\n")),
            (0, 2, 1)
        );
    }

    /// Integration tier (real `git`): wherever a count is given it equals
    /// `git diff --no-index --numstat` on seeded random pairs, repeats and unterminated last
    /// lines included.
    #[cfg(feature = "integration-tests")]
    #[test]
    fn given_counts_equal_real_git_numstat() {
        let dir = tempfile::tempdir().unwrap();
        struct Rng(u64);
        impl Rng {
            fn next(&mut self, m: u64) -> u64 {
                self.0 = self
                    .0
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                (self.0 >> 33) % m
            }
            fn file(&mut self, len: u64, vocab: u64) -> String {
                let mut s: String = (0..len)
                    .map(|_| format!("l{}\n", self.next(vocab)))
                    .collect();
                if self.next(4) == 0 {
                    s.pop();
                }
                s
            }
        }
        let mut rng = Rng(0x5891);
        let (mut given, mut refused) = (0, 0);
        for round in 0..400 {
            let vocab = 3 + rng.next(40);
            let len = rng.next(60);
            let old = rng.file(len, vocab);
            let new = if rng.next(2) == 0 {
                let len = rng.next(60);
                rng.file(len, vocab)
            } else {
                // Edit a copy so long common runs occur.
                let mut lines: Vec<String> = old.lines().map(|l| format!("{l}\n")).collect();
                for _ in 0..1 + rng.next(6) {
                    let at = rng.next(lines.len() as u64 + 1) as usize;
                    if rng.next(3) == 0 && at < lines.len() {
                        lines.remove(at);
                    } else {
                        let line = format!("n{}\n", rng.next(vocab));
                        lines.insert(at, line);
                    }
                }
                lines.concat()
            };
            let (a, b) = (dir.path().join("a"), dir.path().join("b"));
            std::fs::write(&a, &old).unwrap();
            std::fs::write(&b, &new).unwrap();
            let out = std::process::Command::new("git")
                .args(["diff", "--no-index", "--numstat"])
                .arg(&a)
                .arg(&b)
                .output()
                .unwrap();
            let text = String::from_utf8(out.stdout).unwrap();
            let git: (u64, u64) = text
                .split_whitespace()
                .take(2)
                .map(|n| n.parse().unwrap())
                .collect::<Vec<_>>()
                .try_into()
                .map(|v: [u64; 2]| (v[0], v[1]))
                .unwrap_or((0, 0));
            match git_line_counts(old.as_bytes(), new.as_bytes(), MAX_DIFF_STEPS) {
                Some(mine) => {
                    assert_eq!(mine, git, "round {round}: {old:?} -> {new:?}");
                    given += 1;
                }
                None => refused += 1,
            }
        }
        // Refusal (a kept-line edit over 510) is exercised by the unit test above.
        assert!(given >= 300, "given {given}, refused {refused}");
    }
}
