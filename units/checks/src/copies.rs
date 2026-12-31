//! The `new-copy` rule of `change` (hgl-ai#7238, hgl-ai#5724): a change adds no run of ten
//! lines or more that stands elsewhere in the tree, or twice in the change.
//!
//! Only lines that say something count: no blank line, comment, `use`, attribute or lone
//! bracket, and spacing is left out. A run is new where each of its lines is added and the
//! tree holds it more often than at the base, so moved code and old copies are none. The
//! rule reads Rust files.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use anyhow::Result;

use crate::{
    diff::Diff,
    finding::Finding,
    rust_source::{
        line_comments, mask, matching_delimiter, re, rust_construct_end, strip_comments,
    },
    source::Source,
    test_code::{rust_target, test_code},
};

const RULE: &str = "new-copy";
/// The lines of the shortest run that is a copy.
const RUN: usize = 10;
/// The largest table of the plain line comparison. What is larger counts as added.
const TABLE: usize = 4_000_000;

type Window = [u32; RUN];

/// The number of each line's text, from 1. A line of an untouched file that the change does
/// not have is 0.
#[derive(Default)]
struct Texts(HashMap<String, u32>);

impl Texts {
    fn add(&mut self, text: String) -> u32 {
        let next = u32::try_from(self.0.len() + 1).expect("fewer lines than u32 holds");
        *self.0.entry(text).or_insert(next)
    }

    fn get(&self, text: &str) -> u32 {
        self.0.get(text).copied().unwrap_or(0)
    }
}

/// The lines of a file that count: the line number of each, and the number of its text.
#[derive(Default)]
struct Lines {
    at: Vec<usize>,
    text: Vec<u32>,
}

impl Lines {
    fn read(raw: &str, mut number: impl FnMut(String) -> u32) -> Self {
        let mut lines = Self::default();
        for (at, text) in counted(raw) {
            lines.at.push(at);
            lines.text.push(number(text));
        }
        lines
    }

    fn windows(&self) -> impl Iterator<Item = (usize, Window)> + '_ {
        self.text
            .windows(RUN)
            .enumerate()
            .map(|(start, window)| (start, window.try_into().expect("a window of RUN lines")))
    }
}

/// Each line that counts, by its number, without its spacing.
fn counted(raw: &str) -> Vec<(usize, String)> {
    let (text, code) = strip_comments(raw);
    let mut left_out: Vec<_> = re!(r"(?m)^[ \t]*(?:pub(?:\s*\([^)]*\))?\s+)?use\s[^;]*;")
        .find_iter(&code)
        .map(|found| (found.start(), found.end()))
        .collect();
    left_out.extend(re!(r"#\s*!?\s*\[").find_iter(&code).filter_map(|found| {
        let end = matching_delimiter(&code, found.end() - 1, b'[', b']')?;
        Some((found.start(), end + 1))
    }));
    mask(&text, &left_out)
        .lines()
        .enumerate()
        .map(|(at, line)| (at + 1, line.split_whitespace().collect::<String>()))
        .filter(|(_, line)| !line.chars().all(|c| "(){}[];,?".contains(c)))
        .collect()
}

/// Whether each line of `new` is added to `old`.
fn added(old: &[u32], new: &[u32]) -> Vec<bool> {
    let mut added = vec![true; new.len()];
    keep(old, new, &mut added);
    added
}

/// Clear the mark of each line that `old` has too: equal ends first, then between the lines
/// that are in both once, then by the longest common part.
fn keep(mut old: &[u32], mut new: &[u32], mut added: &mut [bool]) {
    let head = old.iter().zip(new).take_while(|(a, b)| a == b).count();
    added[..head].fill(false);
    (old, new, added) = (&old[head..], &new[head..], &mut added[head..]);
    let tail = old.iter().rev().zip(new.iter().rev());
    let tail = tail.take_while(|(a, b)| a == b).count();
    let (old_end, new_end) = (old.len() - tail, new.len() - tail);
    added[new_end..].fill(false);
    (old, new, added) = (&old[..old_end], &new[..new_end], &mut added[..new_end]);
    if old.is_empty() || new.is_empty() {
        return;
    }
    let anchors = anchors(old, new);
    if anchors.is_empty() {
        if old.len().saturating_mul(new.len()) <= TABLE {
            keep_longest(old, new, added);
        }
        return;
    }
    let (mut from_old, mut from_new) = (0, 0);
    for (at_old, at_new) in anchors.into_iter().chain([(old.len(), new.len())]) {
        keep(
            &old[from_old..at_old],
            &new[from_new..at_new],
            &mut added[from_new..at_new],
        );
        if at_new < new.len() {
            added[at_new] = false;
        }
        (from_old, from_new) = (at_old + 1, at_new + 1);
    }
}

/// The lines that each side has once, as many as stand in the same order in both.
fn anchors(old: &[u32], new: &[u32]) -> Vec<(usize, usize)> {
    fn once(lines: &[u32]) -> HashMap<u32, Option<usize>> {
        let mut found = HashMap::new();
        for (at, &line) in lines.iter().enumerate() {
            found
                .entry(line)
                .and_modify(|place| *place = None)
                .or_insert(Some(at));
        }
        found
    }
    let (in_old, in_new) = (once(old), once(new));
    let pairs: Vec<(usize, usize)> = new
        .iter()
        .enumerate()
        .filter(|(_, line)| in_new[*line].is_some())
        .filter_map(|(at, line)| Some(((*in_old.get(line)?)?, at)))
        .collect();
    // The longest rising row: the last pair of the best row of each length, and what each
    // pair follows.
    let mut last: Vec<usize> = Vec::new();
    let mut follows = vec![None; pairs.len()];
    for (index, pair) in pairs.iter().enumerate() {
        let length = last.partition_point(|&end| pairs[end].0 < pair.0);
        follows[index] = length.checked_sub(1).map(|before| last[before]);
        if length == last.len() {
            last.push(index);
        } else {
            last[length] = index;
        }
    }
    let mut row: Vec<_> = std::iter::successors(last.last().copied(), |&at| follows[at])
        .map(|at| pairs[at])
        .collect();
    row.reverse();
    row
}

fn keep_longest(old: &[u32], new: &[u32], added: &mut [bool]) {
    let width = new.len() + 1;
    let mut longest = vec![0_u32; (old.len() + 1) * width];
    for i in (0..old.len()).rev() {
        for j in (0..new.len()).rev() {
            longest[i * width + j] = if old[i] == new[j] {
                longest[(i + 1) * width + j + 1] + 1
            } else {
                longest[(i + 1) * width + j].max(longest[i * width + j + 1])
            };
        }
    }
    let (mut i, mut j) = (0, 0);
    while i < old.len() && j < new.len() {
        if old[i] == new[j] {
            added[j] = false;
            (i, j) = (i + 1, j + 1);
        } else if longest[(i + 1) * width + j] >= longest[i * width + j + 1] {
            i += 1;
        } else {
            j += 1;
        }
    }
}

/// A window's place: the file, by its index in the sorted paths, and its first line.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Place {
    file: usize,
    start: usize,
}

struct File {
    raw: String,
    lines: Lines,
    /// The windows that the change adds and that the tree holds more often than before.
    new: HashSet<usize>,
    /// The lines that only tests compile, where that was needed.
    test: BTreeSet<usize>,
}

struct Tree {
    paths: Vec<String>,
    /// The changed files, and each other that holds a window of theirs.
    files: BTreeMap<usize, File>,
    places: HashMap<Window, Vec<Place>>,
}

/// Why a copy is reported and does not fail the run.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Weight {
    Fails,
    Test,
    OtherUnit,
}

struct Copy {
    of: Place,
    lines: usize,
    weight: Weight,
}

/// Whether one change can share the code of both files: one unit, the kit, or both.
fn shares(a: &str, b: &str) -> bool {
    match (rust_target(a), rust_target(b)) {
        (Some(a), Some(b)) => a == b || a == "kit" || b == "kit",
        _ => false,
    }
}

impl Tree {
    /// `None` where the change adds no run that is long enough.
    fn read(head: &dyn Source, base: &dyn Source, diff: &Diff) -> Result<Option<Self>> {
        let rust = |path: &str| path.ends_with(".rs");
        let mut paths = head.paths()?;
        paths.retain(|path| rust(path));
        let mut texts = Texts::default();
        let mut files = BTreeMap::new();
        let mut before: HashMap<Window, usize> = HashMap::new();
        let mut added_windows = Vec::new();
        let mut old_lines = BTreeMap::new();
        let touched = diff.touched();
        for path in touched.iter().filter(|path| rust(path)) {
            if let Some(raw) = base.read(path)? {
                let lines = Lines::read(&raw, |text| texts.add(text));
                for (_, window) in lines.windows() {
                    *before.entry(window).or_default() += 1;
                }
                old_lines.insert(*path, lines);
            }
        }
        for path in touched.iter().filter(|path| rust(path)) {
            let Ok(file) = paths.binary_search_by(|p| p.as_str().cmp(path)) else {
                continue;
            };
            let Some(raw) = head.read(path)? else {
                continue;
            };
            let lines = Lines::read(&raw, |text| texts.add(text));
            let was = diff.moved.get(*path).map_or(*path, String::as_str);
            let old = old_lines.get(was).map_or(&[][..], |old| &old.text);
            let added = added(old, &lines.text);
            for (start, window) in lines.windows() {
                if added[start..start + RUN].iter().all(|&line| line) {
                    added_windows.push((Place { file, start }, window));
                }
            }
            files.insert(
                file,
                File {
                    raw,
                    lines,
                    new: HashSet::new(),
                    test: BTreeSet::new(),
                },
            );
        }
        if added_windows.is_empty() {
            return Ok(None);
        }
        let mut places: HashMap<Window, Vec<Place>> = added_windows
            .iter()
            .map(|&(_, window)| (window, Vec::new()))
            .collect();
        let mut now: HashMap<Window, usize> = HashMap::new();
        for (&file, read) in &files {
            for (start, window) in read.lines.windows() {
                if let Some(places) = places.get_mut(&window) {
                    places.push(Place { file, start });
                    *now.entry(window).or_default() += 1;
                }
            }
        }
        for (file, path) in paths.iter().enumerate() {
            if files.contains_key(&file) {
                continue;
            }
            let Some(raw) = head.read(path)? else {
                continue;
            };
            let lines = Lines::read(&raw, |text| texts.get(&text));
            let mut holds = false;
            for (start, window) in lines.windows() {
                if let Some(places) = places.get_mut(&window) {
                    places.push(Place { file, start });
                    holds = true;
                }
            }
            if holds {
                let (new, test) = (HashSet::new(), BTreeSet::new());
                files.insert(
                    file,
                    File {
                        raw,
                        lines,
                        new,
                        test,
                    },
                );
            }
        }
        for (place, window) in added_windows {
            // An untouched file holds a window as often as before.
            if now[&window] > before.get(&window).copied().unwrap_or(0) && places[&window].len() > 1
            {
                files
                    .get_mut(&place.file)
                    .expect("read")
                    .new
                    .insert(place.start);
            }
        }
        for places in places.values_mut() {
            places.sort_unstable();
        }
        let mut tree = Self {
            paths,
            files,
            places,
        };
        tree.find_tests(head)?;
        Ok(Some(tree))
    }

    /// Which lines only tests compile, in the units and the kit where a copy could fail.
    fn find_tests(&mut self, head: &dyn Source) -> Result<()> {
        let mut targets = BTreeSet::new();
        for (&file, read) in &self.files {
            for &start in &read.new {
                for of in &self.places[&self.window(Place { file, start })] {
                    let (a, b) = (&self.paths[file], &self.paths[of.file]);
                    if *of != (Place { file, start }) && shares(a, b) {
                        targets.extend([rust_target(a), rust_target(b)]);
                    }
                }
            }
        }
        let mut texts = BTreeMap::new();
        for path in &self.paths {
            if targets.contains(&rust_target(path))
                && let Some(raw) = head.read(path)?
            {
                texts.insert(path.clone(), raw);
            }
        }
        let tests = test_code(&texts);
        for (&file, read) in &mut self.files {
            if let Some(test) = tests.get(&self.paths[file]) {
                let lines = test.lines().enumerate();
                read.test = lines
                    .filter(|(_, line)| !line.trim().is_empty())
                    .map(|(at, _)| at + 1)
                    .collect();
            }
        }
        Ok(())
    }

    fn window(&self, place: Place) -> Window {
        let text = &self.files[&place.file].lines.text;
        text[place.start..place.start + RUN]
            .try_into()
            .expect("a window of RUN lines")
    }

    fn weight(&self, a: Place, b: Place) -> Weight {
        let test = |place: Place| {
            let file = &self.files[&place.file];
            file.lines.at[place.start..place.start + RUN]
                .iter()
                .any(|line| file.test.contains(line))
        };
        if !shares(&self.paths[a.file], &self.paths[b.file]) {
            Weight::OtherUnit
        } else if test(a) || test(b) {
            Weight::Test
        } else {
            Weight::Fails
        }
    }

    /// The lines from `place` on that `of` has too, all of them new and of one weight.
    fn length(&self, place: Place, of: Place, taken: &[bool], weight: Weight) -> usize {
        let file = &self.files[&place.file];
        let mut lines = 0;
        loop {
            let step = |from: Place| Place {
                start: from.start + if lines == 0 { 0 } else { lines + 1 - RUN },
                ..from
            };
            let (here, there) = (step(place), step(of));
            let apart = place.file != of.file
                || here.start.abs_diff(place.start) + RUN <= place.start.abs_diff(of.start);
            if !apart
                || !file.new.contains(&here.start)
                || taken[here.start..here.start + RUN].contains(&true)
                || there.start + RUN > self.files[&of.file].lines.text.len()
                || self.window(here) != self.window(there)
                || self.weight(here, there) != weight
            {
                return lines;
            }
            lines = lines.max(RUN - 1) + 1;
        }
    }

    /// The longest copy that starts at `place`, of those that fail or of the others.
    fn copy(&self, place: Place, taken: &[bool], fails: bool) -> Option<Copy> {
        let mut best: Option<Copy> = None;
        for &of in &self.places[&self.window(place)] {
            // Of two new places the later one is the copy.
            if of == place || (of > place && self.files[&of.file].new.contains(&of.start)) {
                continue;
            }
            let weight = self.weight(place, of);
            if (weight == Weight::Fails) != fails {
                continue;
            }
            let lines = self.length(place, of, taken, weight);
            if lines > best.as_ref().map_or(0, |best| best.lines) {
                best = Some(Copy { of, lines, weight });
            }
        }
        best
    }

    fn findings(&self) -> Vec<Finding> {
        let mut findings = Vec::new();
        for (&file, read) in &self.files {
            if read.new.is_empty() {
                continue;
            }
            let mut taken = vec![false; read.lines.text.len()];
            let marked = marked(read);
            // First what fails, so that no longer copy of another unit hides it.
            for fails in [true, false] {
                let mut start = 0;
                while start + RUN <= taken.len() {
                    let place = Place { file, start };
                    let copy = (read.new.contains(&start))
                        .then(|| self.copy(place, &taken, fails))
                        .flatten();
                    let Some(copy) = copy else {
                        start += 1;
                        continue;
                    };
                    taken[start..start + copy.lines].fill(true);
                    start += copy.lines;
                    let (first, last) = self.span(place, copy.lines);
                    // A mark above the function holds for a run that starts inside it.
                    let from = functions(&read.raw)
                        .iter()
                        .filter(|f| f.first <= first && first <= f.last)
                        .map(|f| f.first)
                        .max()
                        .unwrap_or(first);
                    if marked.range(from..=last).next().is_none() {
                        findings.push(self.finding(place, &copy));
                    }
                }
            }
        }
        findings
    }

    /// The first and the last line, in the file, of a run.
    fn span(&self, place: Place, lines: usize) -> (usize, usize) {
        let at = &self.files[&place.file].lines.at;
        (at[place.start], at[place.start + lines - 1])
    }

    fn finding(&self, place: Place, copy: &Copy) -> Finding {
        let (first, last) = self.span(place, copy.lines);
        let (of_first, of_last) = self.span(copy.of, copy.lines);
        let named = names(&self.files[&copy.of.file].raw, of_first, of_last);
        let what = match copy.weight {
            Weight::Fails => format!(
                "Use that code, or move it to where both reach it. A copy that has to stay is \
                 marked `// {RULE}: exception: <why>` on its first line or above it"
            ),
            Weight::Test => "Test code: a shared helper may serve both".into(),
            Weight::OtherUnit => {
                "One change does not touch both: the kit may be the place for it".into()
            }
        };
        let finding = Finding::new(
            RULE,
            &self.paths[place.file],
            format!(
                "{} lines, {first} to {last}, also stand at {}:{of_first} to {of_last}{named}. {what}",
                copy.lines, self.paths[copy.of.file]
            ),
        )
        .at(first);
        if copy.weight == Weight::Fails {
            finding
        } else {
            finding.advisory()
        }
    }
}

/// The lines that an exception comment names: its own where code that counts stands beside
/// it, else the next that counts.
fn marked(file: &File) -> BTreeSet<usize> {
    let starts = line_starts(&file.raw);
    line_comments(&file.raw)
        .into_iter()
        .filter(|(_, comment)| re!(r"^//[ \t]*new-copy:[ \t]*exception:[ \t]*\S").is_match(comment))
        .filter_map(|(at, _)| {
            let line = line_at(&starts, at);
            let at = &file.lines.at;
            at.get(at.partition_point(|&counted| counted < line))
                .copied()
        })
        .collect()
}

fn line_starts(text: &str) -> Vec<usize> {
    let breaks = text.match_indices('\n').map(|(at, _)| at + 1);
    std::iter::once(0).chain(breaks).collect()
}

fn line_at(starts: &[usize], offset: usize) -> usize {
    starts.partition_point(|&start| start <= offset)
}

/// A function, by its first and its last line.
struct Function {
    name: String,
    first: usize,
    last: usize,
}

fn functions(raw: &str) -> Vec<Function> {
    let (_, code) = strip_comments(raw);
    let starts = line_starts(raw);
    re!(r"\bfn\s+([A-Za-z_]\w*)")
        .captures_iter(&code)
        .filter_map(|found| {
            let at = found.get(0)?.start();
            let end = rust_construct_end(&code, at)?;
            Some(Function {
                name: found[1].to_owned(),
                first: line_at(&starts, at),
                last: line_at(&starts, end - 1),
            })
        })
        .collect()
}

/// The functions of a run, for the message: the one that it starts in, and those that start
/// in it.
fn names(raw: &str, first: usize, last: usize) -> String {
    let functions = functions(raw);
    let outer = functions
        .iter()
        .rfind(|f| f.first < first && first <= f.last);
    let inner = functions
        .iter()
        .filter(|f| first <= f.first && f.first <= last);
    let names: Vec<_> = outer
        .into_iter()
        .chain(inner)
        .map(|f| format!("`{}`", f.name))
        .collect();
    match names.len() {
        0 => String::new(),
        1..=3 => format!(" ({})", names.join(", ")),
        more => format!(" ({} and {} more)", names[..3].join(", "), more - 3),
    }
}

/// Report each run that the change copies.
pub fn check(head: &dyn Source, base: &dyn Source, diff: &Diff) -> Result<Vec<Finding>> {
    Ok(Tree::read(head, base, diff)?.map_or_else(Vec::new, |tree| tree.findings()))
}

#[cfg(test)]
mod tests;
