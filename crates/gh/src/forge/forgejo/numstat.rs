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

/// Most diff cells (old × new lines after the common ends) one count may take.
pub(super) const MAX_DIFF_CELLS: usize = 16_000_000;
/// The edit cost at which xdiff's heuristics may make its diff non-minimal.
/// The largest kept-line edit whose search finishes before xdiff's heuristics can apply.
const MAX_EXACT_COST: u64 = 510;

/// Whether Git treats content as binary by itself: a NUL byte in its first 8000 bytes.
pub(super) fn is_binary(bytes: &[u8]) -> bool {
    bytes[..bytes.len().min(8000)].contains(&0)
}

/// Lines added and deleted by Git's default diff of `old` to `new` (a line keeps its
/// newline, so a changed last-line ending counts as Git counts it), or `None` when that
/// cannot be shown equal to a minimal diff, or past `max_cells`.
pub(super) fn git_line_counts(old: &[u8], new: &[u8], max_cells: usize) -> Option<(u64, u64)> {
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
        return Some((bm.len() as u64, am.len() as u64));
    }
    let (in_a, in_b) = (occurrences(&a), occurrences(&b));
    // `xdl_cleanup_records`: the lines Git discards before its search are changed.
    let ka = kept(am, &in_b, multimatch_limit(a.len()));
    let kb = kept(bm, &in_a, multimatch_limit(b.len()));
    if ka.len().checked_mul(kb.len())? > max_cells {
        return None;
    }
    // Longest common subsequence of the kept lines, one row at a time.
    let mut prev = vec![0u32; kb.len() + 1];
    let mut cur = vec![0u32; kb.len() + 1];
    for x in &ka {
        for (j, y) in kb.iter().enumerate() {
            cur[j + 1] = if x == y {
                prev[j] + 1
            } else {
                cur[j].max(prev[j + 1])
            };
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    let common = prev[kb.len()] as usize;
    // Below this cost xdiff's search is exact (minimal) on the kept lines.
    if (ka.len() + kb.len() - 2 * common) as u64 > MAX_EXACT_COST {
        return None;
    }
    Some(((bm.len() - common) as u64, (am.len() - common) as u64))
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

enum Line {
    /// A pattern and the value it gives the `diff` attribute.
    Rule(String, DiffAttr),
    /// A line whose effect on `diff` cannot be reproduced.
    Unknown,
}

/// The `.gitattributes` files of one tree that bear on `diff`: each directory (`""` for
/// the root, else `dir/`) with its relevant lines in order.
#[derive(Default)]
pub(super) struct Attributes {
    files: Vec<(String, Vec<Line>)>,
}

impl Attributes {
    /// Add the `.gitattributes` of `dir`; `None` content when it is not a regular file.
    pub(super) fn add(&mut self, dir: &str, content: Option<&[u8]>) {
        let lines = match content.map(std::str::from_utf8) {
            Some(Ok(text)) => parse(text),
            _ => vec![Line::Unknown],
        };
        self.files.push((dir.to_owned(), lines));
        self.files
            .sort_by_key(|(d, _)| d.bytes().filter(|b| *b == b'/').count());
    }

    /// The effective `diff` attribute of `path`: deeper files override shallower ones and
    /// later lines earlier ones; any line that cannot be reproduced makes it unknown.
    pub(super) fn diff(&self, path: &str) -> DiffAttr {
        let mut state = DiffAttr::Unspecified;
        for (dir, lines) in &self.files {
            let Some(rel) = path.strip_prefix(dir.as_str()) else {
                continue;
            };
            for line in lines {
                match line {
                    Line::Unknown => return DiffAttr::Unknown,
                    Line::Rule(pattern, value) if matches(pattern, rel) => state = *value,
                    Line::Rule(..) => {}
                }
            }
        }
        state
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

fn parse(text: &str) -> Vec<Line> {
    let mut out = Vec::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with("[attr]") || line.starts_with('"') {
            out.push(Line::Unknown);
            continue;
        }
        let mut tokens = line.split_whitespace();
        let Some(pattern) = tokens.next() else {
            continue;
        };
        let mut value = None;
        for t in tokens {
            value = match t {
                "binary" | "-diff" => Some(DiffAttr::Binary),
                "diff" => Some(DiffAttr::Text),
                "!diff" => Some(DiffAttr::Unspecified),
                t if t.starts_with("diff=") => Some(DiffAttr::Unknown),
                _ => value,
            };
        }
        let Some(value) = value else {
            continue;
        };
        if value == DiffAttr::Unknown
            || pattern.starts_with('!')
            || pattern.contains(['[', '\\'])
            || pattern.len() > MAX_PATTERN_BYTES
            || pattern.split('/').count() > MAX_PATTERN_PARTS
        {
            out.push(Line::Unknown);
        } else if !pattern.ends_with('/') {
            // A directory-only pattern never matches a file.
            out.push(Line::Rule(pattern.to_owned(), value));
        }
    }
    out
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
        git_line_counts(a.as_bytes(), b.as_bytes(), MAX_DIFF_CELLS)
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
        // An edit of 398 (200 reversed lines) is within the bound: Git gives 199/199.
        let up2 = lines(200, "l");
        let down2: String = (0..200).rev().map(|i| format!("l{i}\n")).collect();
        assert_eq!(n(&up2, &down2), Some((199, 199)));
        assert_eq!(git_line_counts(up.as_bytes(), down.as_bytes(), 100), None);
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
            match git_line_counts(old.as_bytes(), new.as_bytes(), MAX_DIFF_CELLS) {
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
