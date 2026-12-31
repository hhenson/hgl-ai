//! The `new-copy` rule of `change` (hgl-ai#7238, hgl-ai#5724): a change adds no run of ten
//! lines or more that stands elsewhere in the tree, or twice in the change.
//!
//! Only lines that say something count (`lines.rs`): no blank line, comment, `use`,
//! attribute or lone bracket, and spacing is left out. A run is new where each of its lines
//! is added (`kept.rs`). It is moved where text that the change takes away gives all of it
//! (`pieces.rs`). The rule reads Rust alone; scripts are hgl-ai#7251.

mod kept;
mod lines;
mod pieces;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::Range;

use anyhow::Result;

use crate::{
    change::owner,
    diff::Diff,
    finding::Finding,
    source::Source,
    test_code::{test_code, test_directory},
};
use pieces::{Side, pieces};

const RULE: &str = "new-copy";
/// The lines of the shortest run that is a copy.
const RUN: usize = 10;
/// The most places of one window in one file that are looked at for a report: a table may
/// repeat a line thousands of times.
const MANY: usize = 64;
/// What a run says of its scope, also where it finds nothing.
pub const SCOPE: &str = "new-copy reads Rust only: it says nothing of scripts (hgl-ai#7251)";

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
        for (at, text) in lines::counted(raw) {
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

/// A window's place: the file, by its index in the sorted paths, and its first line.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Place {
    file: usize,
    start: usize,
}

impl Place {
    fn on(self, lines: usize) -> Self {
        Self {
            start: self.start + lines,
            ..self
        }
    }

    fn back(self, lines: usize) -> Self {
        Self {
            start: self.start - lines,
            ..self
        }
    }
}

struct File {
    raw: String,
    lines: Lines,
    /// Of a changed file: its path at the base, and the place there of each line that stays.
    was: String,
    kept: Vec<Option<usize>>,
    /// Whether the change adds the window at each line. Empty for a file that it leaves alone.
    new: Vec<bool>,
    /// Whether each line is moved: it was elsewhere, in a run of `RUN` lines or more that is
    /// there no more. An old line gives one new line.
    moved: Vec<bool>,
    /// The lines that only tests compile or run, where that was needed.
    test: BTreeSet<usize>,
}

impl File {
    fn is_new(&self, start: usize) -> bool {
        self.new.get(start) == Some(&true)
    }

    /// The old lines that the added ones around `line` replace.
    fn replaced(&self, line: usize, old: &Lines) -> Range<usize> {
        let before = self.kept[..line].iter().rev().find_map(|&place| place);
        let after = self.kept[line..].iter().find_map(|&place| place);
        before.map_or(0, |place| place + 1)..after.unwrap_or(old.text.len())
    }
}

/// How many lines two replaced stretches, each a file with its first line and its end, had
/// in common.
type Credits = HashMap<((usize, usize, usize), (usize, usize, usize)), usize>;

struct Tree {
    paths: Vec<String>,
    /// The changed files at the base.
    old: BTreeMap<String, Lines>,
    /// The changed files, and each other that holds a window of theirs.
    files: BTreeMap<usize, File>,
    places: HashMap<Window, Vec<Place>>,
}

/// Why a copy is reported and does not fail the run, after the one that does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Weight {
    Fails,
    Test,
    OtherUnit,
}

/// A run at `place` that is longest as it stands: the line before it, or after it, is not in
/// both.
struct Copy {
    place: Place,
    of: Place,
    lines: usize,
    weight: Weight,
}

/// The first of `start..start + lines` and what follows the last.
fn range(start: usize, lines: usize) -> Range<usize> {
    start..start + lines
}

fn shared(a: &Range<usize>, b: &Range<usize>) -> usize {
    a.end.min(b.end).saturating_sub(a.start.max(b.start))
}

impl Copy {
    fn here(&self) -> Range<usize> {
        range(self.place.start, self.lines)
    }

    fn there(&self) -> Range<usize> {
        range(self.of.start, self.lines)
    }

    /// Whether `other` shows the same text of the same source, but for fewer than `RUN` lines.
    fn repeats(&self, other: &Self) -> bool {
        self.of.file == other.of.file
            && shared(&self.there(), &other.there()) > 0
            && self.lines < shared(&self.here(), &other.here()) + RUN
    }

    fn within(&self, other: &Self) -> bool {
        shared(&self.here(), &other.here()) == self.lines
    }

    /// Whether `other` is this pair told from its other side, as long or longer. Of two that
    /// are equal the later place is the copy.
    fn mirrors(&self, other: &Self) -> bool {
        self.of.file == other.place.file
            && other.of.file == self.place.file
            && self.place.start + other.place.start == self.of.start + other.of.start
            && shared(&self.here(), &other.there()) == self.lines
            && (self.lines, self.place) < (other.lines, other.place)
    }
}

/// Whether one change can share the code of both files: one unit, the kit, or both.
fn shares(a: &str, b: &str) -> bool {
    let (a, b) = (owner(a), owner(b));
    let shared = |owner: &str| owner == "kit" || owner.starts_with("units/");
    shared(&a) && shared(&b) && (a == b || a == "kit" || b == "kit")
}

impl Tree {
    /// `None` where the change adds no run that is long enough.
    fn read(head: &dyn Source, base: &dyn Source, diff: &Diff) -> Result<Option<Self>> {
        let code = |path: &str| path.ends_with(".rs");
        let mut paths = head.paths()?;
        paths.retain(|path| code(path));
        let mut texts = Texts::default();
        let mut tree = Self {
            paths,
            old: BTreeMap::new(),
            files: BTreeMap::new(),
            places: HashMap::new(),
        };
        let touched = diff.touched();
        for path in touched.iter().filter(|path| code(path)) {
            if let Some(raw) = base.read(path)? {
                let lines = Lines::read(&raw, |text| texts.add(text));
                tree.old.insert((*path).to_owned(), lines);
            }
        }
        for path in touched.iter().filter(|path| code(path)) {
            let Ok(file) = tree.paths.binary_search_by(|p| p.as_str().cmp(path)) else {
                continue;
            };
            let Some(raw) = head.read(path)? else {
                continue;
            };
            let lines = Lines::read(&raw, |text| texts.add(text));
            let was = diff.moved.get(*path).map_or(*path, String::as_str);
            let old = tree.old.get(was).map_or(&[][..], |old| &old.text);
            let kept = kept::kept(old, &lines.text);
            let mut new = Vec::new();
            for (start, window) in lines.windows() {
                let added = kept[start..start + RUN].iter().all(Option::is_none);
                if added {
                    tree.places.entry(window).or_default();
                }
                new.push(added);
            }
            let file_ = File {
                raw,
                lines,
                was: was.to_owned(),
                kept,
                new,
                moved: Vec::new(),
                test: BTreeSet::new(),
            };
            tree.files.insert(file, file_);
        }
        if tree.places.is_empty() {
            return Ok(None);
        }
        for file in 0..tree.paths.len() {
            tree.find_places(file, head, &texts)?;
        }
        tree.find_moves();
        tree.find_tests(head)?;
        Ok(Some(tree))
    }

    /// Where a file has the windows that the change adds.
    fn find_places(&mut self, file: usize, head: &dyn Source, texts: &Texts) -> Result<()> {
        let mut find = |lines: &Lines| {
            let mut found = false;
            for (start, window) in lines.windows() {
                if let Some(places) = self.places.get_mut(&window) {
                    found = true;
                    let mut last = places.iter().rev().take(MANY);
                    if !last.all(|place| place.file == file) || places.len() < MANY {
                        places.push(Place { file, start });
                    }
                }
            }
            found
        };
        if let Some(read) = self.files.get(&file) {
            find(&read.lines);
            return Ok(());
        }
        let path = &self.paths[file];
        let Some(raw) = head.read(path)? else {
            return Ok(());
        };
        let lines = Lines::read(&raw, |text| texts.get(&text));
        if find(&lines) {
            let read = File {
                raw,
                lines,
                was: path.clone(),
                kept: Vec::new(),
                new: Vec::new(),
                moved: Vec::new(),
                test: BTreeSet::new(),
            };
            self.files.insert(file, read);
        }
        Ok(())
    }

    /// Which lines of the changed files are moved: added lines, from lines that are removed.
    fn find_moves(&mut self) {
        // One text for each side. No open window spans two files.
        let mut stay: BTreeMap<&str, BTreeSet<usize>> = BTreeMap::new();
        let (mut text, mut open) = (Vec::new(), Vec::new());
        for file in self.files.values() {
            let kept = file.kept.iter().flatten();
            stay.entry(&file.was).or_default().extend(kept);
        }
        for file in self.files.values().filter(|file| !file.new.is_empty()) {
            open.extend((0..file.lines.text.len()).map(|start| file.is_new(start)));
            text.extend(&file.lines.text);
        }
        let (mut old_text, mut old_open) = (Vec::new(), Vec::new());
        for (path, lines) in &self.old {
            let stay = stay.get(path.as_str());
            old_open.extend((0..lines.text.len()).map(|start| {
                start + RUN <= lines.text.len()
                    && stay.is_none_or(|stay| stay.range(start..start + RUN).next().is_none())
            }));
            old_text.extend(&lines.text);
        }
        let head = Side { text: &text, open };
        let old = Side {
            text: &old_text,
            open: old_open,
        };
        let mut moved = vec![false; text.len()];
        for piece in pieces(head, old, false) {
            moved[range(piece.left, piece.lines)].fill(true);
        }
        let mut moved = moved.into_iter();
        for file in self.files.values_mut().filter(|file| !file.new.is_empty()) {
            file.moved = moved.by_ref().take(file.lines.text.len()).collect();
        }
    }

    /// Which lines are test code, in the units and the kit where a copy could fail.
    fn find_tests(&mut self, head: &dyn Source) -> Result<()> {
        let mut targets = BTreeSet::new();
        for (&file, read) in &self.files {
            for (start, window) in read.lines.windows().filter(|(at, _)| read.is_new(*at)) {
                for of in &self.places[&window] {
                    let (a, b) = (&self.paths[file], &self.paths[of.file]);
                    if *of != (Place { file, start }) && shares(a, b) {
                        targets.extend([owner(a), owner(b)]);
                    }
                }
            }
        }
        let mut texts = BTreeMap::new();
        for path in &self.paths {
            if targets.contains(&owner(path))
                && let Some(raw) = head.read(path)?
            {
                texts.insert(path.clone(), raw);
            }
        }
        let tests = test_code(&texts);
        for (&file, read) in &mut self.files {
            let path = &self.paths[file];
            if test_directory(path) {
                read.test = read.lines.at.iter().copied().collect();
            } else if let Some(test) = tests.get(path) {
                let lines = test.lines().enumerate();
                read.test = lines
                    .filter(|(_, line)| !line.trim().is_empty())
                    .map(|(at, _)| at + 1)
                    .collect();
            }
        }
        Ok(())
    }

    /// The weight of the window at `place` as a copy of the one at `of`, or `None` where it is
    /// none.
    fn weight(&self, place: Place, of: Place) -> Option<Weight> {
        let (file, other) = (&self.files[&place.file], &self.files[&of.file]);
        let apart = place.file != of.file || place.start.abs_diff(of.start) >= RUN;
        let text =
            |file: &File, start: usize| file.lines.text.get(start..start + RUN)?.try_into().ok();
        let (here, there): (Option<Window>, _) = (text(file, place.start), text(other, of.start));
        if !apart || !file.is_new(place.start) || here != there {
            return None;
        }
        let test = |file: &File, start: usize| {
            let mut at = file.lines.at[start..start + RUN].iter();
            at.any(|line| file.test.contains(line))
        };
        Some(if !shares(&self.paths[place.file], &self.paths[of.file]) {
            Weight::OtherUnit
        } else if test(file, place.start) || test(other, of.start) {
            Weight::Test
        } else {
            Weight::Fails
        })
    }

    /// Each copy that the change makes in one file.
    fn copies(&self, file: usize, credits: &mut Credits) -> Vec<Copy> {
        let read = &self.files[&file];
        let mut copies = Vec::new();
        // By the pair of places, the last window of the run that was found there.
        let mut found: HashMap<(usize, isize), usize> = HashMap::new();
        for (start, window) in read.lines.windows().filter(|(at, _)| read.is_new(*at)) {
            let place = Place { file, start };
            for &of in &self.places[&window] {
                let Some(weight) = self.weight(place, of) else {
                    continue;
                };
                let pair = (of.file, of.start as isize - start as isize);
                if found.get(&pair).is_some_and(|&last| start <= last) {
                    continue;
                }
                let more = (1..)
                    .take_while(|&n| self.weight(place.on(n), of.on(n)) == Some(weight))
                    .count();
                found.insert(pair, start + more);
                // The list of places may leave out the one that the run begins with.
                let back = (1..=start.min(of.start))
                    .take_while(|&n| self.weight(place.back(n), of.back(n)) == Some(weight))
                    .count();
                let (place, of, more) = (place.back(back), of.back(back), back + more);
                // In one file a run ends where its other place begins.
                let most = if place.file == of.file {
                    place.start.abs_diff(of.start)
                } else {
                    usize::MAX
                };
                let mut done = 0;
                while done + RUN <= RUN + more {
                    let copy = Copy {
                        place: place.on(done),
                        of: of.on(done),
                        lines: (RUN + more - done).min(most),
                        weight,
                    };
                    done += copy.lines;
                    let moved = read.moved[copy.here()].iter().all(|&line| line);
                    if !moved && !self.edits_an_old_copy(&copy, credits) {
                        copies.push(copy);
                    }
                }
            }
        }
        copies
    }

    /// Whether the change writes both places over old copies of each other, and gives them
    /// fewer than `RUN` lines more than they had in common.
    fn edits_an_old_copy(&self, copy: &Copy, credits: &mut Credits) -> bool {
        let (file, other) = (&self.files[&copy.place.file], &self.files[&copy.of.file]);
        if !other.is_new(copy.of.start) {
            return false;
        }
        let (Some(old), Some(old_other)) = (self.old.get(&file.was), self.old.get(&other.was))
        else {
            return false;
        };
        let here = file.replaced(copy.place.start, old);
        let there = other.replaced(copy.of.start, old_other);
        let key = (
            (copy.place.file, here.start, here.end),
            (copy.of.file, there.start, there.end),
        );
        let common = *credits.entry(key).or_insert_with(|| {
            let side = |lines: &'_ Range<usize>, text| {
                let near = lines.start.saturating_sub(RUN - 1)..lines.end;
                let open = (0..lines.end).map(|start| near.contains(&start)).collect();
                Side { text, open }
            };
            let (left, right) = (side(&here, &old.text), side(&there, &old_other.text));
            let pieces = pieces(left, right, file.was == other.was);
            let sum = |of: &dyn Fn(&pieces::Piece) -> usize| pieces.iter().map(of).sum::<usize>();
            let left = sum(&|piece| shared(&range(piece.left, piece.lines), &here));
            left.min(sum(&|piece| {
                shared(&range(piece.right, piece.lines), &there)
            }))
        });
        copy.lines < common + RUN
    }

    fn findings(&self) -> Vec<Finding> {
        let mut credits = Credits::new();
        let changed = self.files.iter().filter(|(_, file)| !file.new.is_empty());
        let mut copies: Vec<Copy> = changed
            .flat_map(|(&file, _)| self.copies(file, &mut credits))
            .collect();
        let mut pairs: HashMap<(usize, usize), Vec<usize>> = HashMap::new();
        for (at, copy) in copies.iter().enumerate() {
            let pair = (copy.place.file, copy.of.file);
            pairs.entry(pair).or_default().push(at);
        }
        let mirrored: Vec<bool> = copies
            .iter()
            .map(|copy| {
                let others = pairs.get(&(copy.of.file, copy.place.file));
                let mut others = others.into_iter().flatten();
                others.any(|&other| copy.mirrors(&copies[other]))
            })
            .collect();
        let mut mirrored = mirrored.into_iter();
        copies.retain(|_| mirrored.next() == Some(false));
        // First those that fail, so that no longer copy of another unit hides one.
        copies.sort_by_key(|copy| {
            let longest = std::cmp::Reverse(copy.lines);
            (copy.place.file, copy.weight, longest, copy.place, copy.of)
        });
        let mut findings = Vec::new();
        for copies in copies.chunk_by(|a, b| a.place.file == b.place.file) {
            let marked = Self::marked(&self.files[&copies[0].place.file]);
            let (mut told, mut waived): (Vec<&Copy>, Vec<&Copy>) = (Vec::new(), Vec::new());
            for copy in copies {
                // A waiver holds for its own source. It hides no copy of another.
                if waived.iter().any(|other| copy.repeats(other))
                    || told
                        .iter()
                        .any(|other| copy.repeats(other) || copy.within(other))
                {
                    continue;
                }
                if marked.contains(&copy.place.start) {
                    waived.push(copy);
                } else {
                    told.push(copy);
                    findings.push(self.finding(copy));
                }
            }
        }
        findings
    }

    /// The lines at which a run that starts there has an exception comment: beside it, above
    /// it, or above the function that it starts in.
    fn marked(read: &File) -> BTreeSet<usize> {
        // The line that counts, beside a comment or next below it.
        let named: BTreeSet<_> = lines::marks(&read.raw)
            .into_iter()
            .map(|mark| read.lines.at.partition_point(|&line| line < mark))
            .collect();
        let mut marked = named.clone();
        if named.is_empty() {
            return marked;
        }
        let functions = lines::functions(&read.raw);
        for (start, line) in read.lines.at.iter().enumerate() {
            let inner = functions
                .iter()
                .rfind(|f| f.first <= *line && *line <= f.last)
                .map(|f| read.lines.at.partition_point(|&at| at < f.first));
            if inner.is_some_and(|first| named.contains(&first)) {
                marked.insert(start);
            }
        }
        marked
    }

    /// A run in its file: its lines, and the functions there.
    fn told(&self, place: Place, lines: usize) -> (usize, String) {
        let read = &self.files[&place.file];
        let at = &read.lines.at;
        let (first, last) = (at[place.start], at[place.start + lines - 1]);
        let functions = lines::functions(&read.raw);
        // The function that it starts in, and those that start in it.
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
        let names = match names.len() {
            0 => String::new(),
            1..=3 => format!(" ({})", names.join(", ")),
            more => format!(" ({} and {} more)", names[..3].join(", "), more - 3),
        };
        (first, format!("{first} to {last}{names}"))
    }

    fn finding(&self, copy: &Copy) -> Finding {
        let (path, of) = (&self.paths[copy.place.file], &self.paths[copy.of.file]);
        let (first, here) = self.told(copy.place, copy.lines);
        let (_, there) = self.told(copy.of, copy.lines);
        let what = match copy.weight {
            Weight::Fails => format!(
                "Use that code, or move it to where both reach it. A copy that has to stay is \
                 marked `// {RULE}: exception: <why>` above its first line or above the \
                 function that it starts in"
            ),
            Weight::Test => "Test code: a shared helper may serve both".into(),
            Weight::OtherUnit => {
                "One change does not touch both: the kit may be the place for it".into()
            }
        };
        let lines = copy.lines;
        let message = format!("{lines} lines of Rust, {here}, also stand at {of}:{there}. {what}");
        let finding = Finding::new(RULE, path, message).at(first);
        if copy.weight == Weight::Fails {
            finding
        } else {
            finding.advisory()
        }
    }
}

/// Report each run that the change copies.
pub fn check(head: &dyn Source, base: &dyn Source, diff: &Diff) -> Result<Vec<Finding>> {
    Ok(Tree::read(head, base, diff)?.map_or_else(Vec::new, |tree| tree.findings()))
}

#[cfg(test)]
mod tests;
