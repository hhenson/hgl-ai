//! The `new-copy` rule of `change` (hgl-ai#7238, hgl-ai#5724): a change adds no run of ten
//! lines or more that stands elsewhere in the tree, or twice in the change.
//!
//! Only lines that say something count (`lines.rs`): no blank line, comment, `use`,
//! attribute or lone bracket, and spacing is left out. A run is new where each of its lines
//! is added (`kept.rs`) and the tree holds each ten lines of it more often than at the base,
//! so moved code and old copies are none.

mod kept;
mod lines;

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
use lines::Language;

const RULE: &str = "new-copy";
/// The lines of the shortest run that is a copy.
const RUN: usize = 10;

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
    fn read(path: &str, raw: &str, mut number: impl FnMut(String) -> u32) -> Self {
        let mut lines = Self::default();
        let counted = Language::of(path).map_or_else(Vec::new, |language| language.counted(raw));
        for (at, text) in counted {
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

    fn back(self) -> Option<Self> {
        let start = self.start.checked_sub(1)?;
        Some(Self { start, ..self })
    }
}

struct File {
    raw: String,
    lines: Lines,
    /// Of a changed file: its path at the base, and the place there of each line that stays.
    was: String,
    kept: Vec<Option<usize>>,
    /// Whether the change adds the window at each line and the tree holds it more often than
    /// before. Empty for a file that the change leaves alone.
    new: Vec<bool>,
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

struct Tree {
    paths: Vec<String>,
    /// The changed files at the base.
    old: BTreeMap<String, Lines>,
    /// The changed files, and each other that holds a window of theirs.
    files: BTreeMap<usize, File>,
    places: HashMap<Window, Vec<Place>>,
}

/// Why a copy is reported and does not fail the run, after the one that does.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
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

impl Copy {
    /// Whether `other` leaves nothing to say of this one: it covers its lines, or all but a
    /// few of the same pair.
    fn within(&self, other: &Self) -> bool {
        let range = |copy: &Self| copy.place.start..copy.place.start + copy.lines;
        let (own, others) = (range(self), range(other));
        let shared = own
            .end
            .min(others.end)
            .saturating_sub(own.start.max(others.start));
        let same_pair = self.of.file == other.of.file
            && self.of.start + other.place.start == other.of.start + self.place.start;
        shared == self.lines || same_pair && shared > 0 && self.lines - shared < RUN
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
        let code = |path: &str| Language::of(path).is_some();
        let mut paths = head.paths()?;
        paths.retain(|path| code(path));
        let mut texts = Texts::default();
        let mut tree = Self {
            paths,
            old: BTreeMap::new(),
            files: BTreeMap::new(),
            places: HashMap::new(),
        };
        // How much more often the changed files hold a window than at the base.
        let mut more: HashMap<Window, isize> = HashMap::new();
        let touched = diff.touched();
        for path in touched.iter().filter(|path| code(path)) {
            if let Some(raw) = base.read(path)? {
                let lines = Lines::read(path, &raw, |text| texts.add(text));
                for (_, window) in lines.windows() {
                    *more.entry(window).or_default() -= 1;
                }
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
            let lines = Lines::read(path, &raw, |text| texts.add(text));
            let was = diff.moved.get(*path).map_or(*path, String::as_str);
            let old = tree.old.get(was).map_or(&[][..], |old| &old.text);
            let kept = kept::kept(old, &lines.text);
            let mut new = Vec::new();
            for (start, window) in lines.windows() {
                *more.entry(window).or_default() += 1;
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
        for file in tree.files.values_mut() {
            for (new, (_, window)) in file.new.iter_mut().zip(file.lines.windows()) {
                *new = *new && more[&window] > 0 && tree.places[&window].len() > 1;
            }
        }
        tree.find_tests(head)?;
        Ok(Some(tree))
    }

    /// Where a file has the windows that the change adds.
    fn find_places(&mut self, file: usize, head: &dyn Source, texts: &Texts) -> Result<()> {
        let mut find = |lines: &Lines| {
            let mut found = false;
            for (start, window) in lines.windows() {
                if let Some(places) = self.places.get_mut(&window) {
                    places.push(Place { file, start });
                    found = true;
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
        let lines = Lines::read(path, &raw, |text| texts.get(&text));
        if find(&lines) {
            let read = File {
                raw,
                lines,
                was: path.clone(),
                kept: Vec::new(),
                new: Vec::new(),
                test: BTreeSet::new(),
            };
            self.files.insert(file, read);
        }
        Ok(())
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
            if Language::of(path) == Some(Language::Rust)
                && targets.contains(&owner(path))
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
        // Of two new places the later one is the copy.
        let later = of < place || !other.is_new(of.start);
        let text =
            |file: &File, start: usize| file.lines.text.get(start..start + RUN)?.try_into().ok();
        let (here, there): (Option<Window>, _) = (text(file, place.start), text(other, of.start));
        if !apart || !later || !file.is_new(place.start) || here != there {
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

    /// Each copy of one file, those that fail first, then the longest.
    fn copies(&self, file: usize) -> Vec<Copy> {
        let read = &self.files[&file];
        let mut copies = Vec::new();
        for (start, window) in read.lines.windows().filter(|(at, _)| read.is_new(*at)) {
            let place = Place { file, start };
            for &of in &self.places[&window] {
                let Some(weight) = self.weight(place, of) else {
                    continue;
                };
                let before = place.back().zip(of.back());
                if before.and_then(|(place, of)| self.weight(place, of)) == Some(weight) {
                    continue;
                }
                let more = (1..)
                    .take_while(|&n| self.weight(place.on(n), of.on(n)) == Some(weight))
                    .count();
                let copy = Copy {
                    place,
                    of,
                    lines: RUN + more,
                    weight,
                };
                if !self.edits_an_old_copy(&copy) {
                    copies.push(copy);
                }
            }
        }
        copies.sort_by_key(|copy| {
            (
                copy.weight,
                std::cmp::Reverse(copy.lines),
                copy.place,
                copy.of,
            )
        });
        copies
    }

    /// Whether the change writes both places over old copies of each other, and gives them
    /// fewer than `RUN` lines more than they had in common.
    fn edits_an_old_copy(&self, copy: &Copy) -> bool {
        let (file, other) = (&self.files[&copy.place.file], &self.files[&copy.of.file]);
        if !other.is_new(copy.of.start) {
            return false;
        }
        let (Some(old), Some(old_other)) = (self.old.get(&file.was), self.old.get(&other.was))
        else {
            return false;
        };
        let around = |lines: &Range<usize>| lines.start.saturating_sub(RUN - 1)..lines.end;
        let replaced = file.replaced(copy.place.start, old);
        let replaced_other = around(&other.replaced(copy.of.start, old_other));
        let mut there: HashMap<Window, Vec<usize>> = HashMap::new();
        for (start, window) in old_other.windows() {
            if replaced_other.contains(&start) {
                there.entry(window).or_default().push(start);
            }
        }
        let near = around(&replaced);
        let mut common = BTreeSet::new();
        for (start, window) in old.windows().filter(|(start, _)| near.contains(start)) {
            let copied = there.get(&window).is_some_and(|places| {
                let mut places = places.iter();
                places.any(|&at| file.was != other.was || at.abs_diff(start) >= RUN)
            });
            if copied {
                common.extend((start..start + RUN).filter(|line| replaced.contains(line)));
            }
        }
        copy.lines < common.len() + RUN
    }

    fn findings(&self) -> Vec<Finding> {
        let mut findings = Vec::new();
        for (&file, read) in &self.files {
            let mut told: Vec<Copy> = Vec::new();
            for copy in self.copies(file) {
                if !told.iter().any(|other| copy.within(other)) {
                    told.push(copy);
                }
            }
            if told.is_empty() {
                continue;
            }
            let marked = self.marked(file, read);
            let copies = told
                .iter()
                .filter(|copy| !marked.contains(&copy.place.start));
            findings.extend(copies.map(|copy| self.finding(copy)));
        }
        findings
    }

    /// The lines at which a run that starts there has an exception comment: beside it, above
    /// it, or above the function that it starts in.
    fn marked(&self, file: usize, read: &File) -> BTreeSet<usize> {
        let Some(language) = Language::of(&self.paths[file]) else {
            return BTreeSet::new();
        };
        // The line that counts, beside a comment or next below it.
        let named: BTreeSet<_> = language
            .marks(&read.raw)
            .into_iter()
            .map(|mark| read.lines.at.partition_point(|&line| line < mark))
            .collect();
        let mut marked = named.clone();
        if named.is_empty() {
            return marked;
        }
        let functions = language.functions(&read.raw);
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
        let language = Language::of(&self.paths[place.file]);
        let functions = language.map_or_else(Vec::new, |l| l.functions(&read.raw));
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
            Weight::Fails => {
                let mark = match Language::of(path) {
                    Some(Language::Shell) => "#",
                    _ => "//",
                };
                format!(
                    "Use that code, or move it to where both reach it. A copy that has to stay \
                     is marked `{mark} {RULE}: exception: <why>` above its first line or above \
                     the function that it starts in"
                )
            }
            Weight::Test => "Test code: a shared helper may serve both".into(),
            Weight::OtherUnit => {
                "One change does not touch both: the kit may be the place for it".into()
            }
        };
        let lines = copy.lines;
        let message = format!("{lines} lines, {here}, also stand at {of}:{there}. {what}");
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
