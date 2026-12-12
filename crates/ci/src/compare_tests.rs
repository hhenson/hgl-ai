//! Compare libtest names across a migration, including repeated names across harnesses.
use std::{collections::BTreeMap, fs, path::Path};

use anyhow::{Context, Result, ensure};

use crate::common::key_union;

fn names(text: &str) -> Result<BTreeMap<&str, usize>> {
    let mut counts = BTreeMap::new();
    let mut summaries = 0;
    let (mut tests, mut benchmarks) = (0, 0);
    for (i, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        if let Some(name) = line.strip_suffix(": test") {
            ensure!(!name.is_empty(), "empty test name at line {}", i + 1);
            *counts.entry(name).or_default() += 1;
            tests += 1;
        } else if line.ends_with(": benchmark") {
            benchmarks += 1;
        } else {
            let summary = re!(r"^([0-9]+) tests?, ([0-9]+) benchmarks?$")
                .captures(line)
                .with_context(|| format!("unexpected libtest output at line {}", i + 1))?;
            ensure!(
                (tests, benchmarks) == (summary[1].parse::<usize>()?, summary[2].parse::<usize>()?),
                "line {} reports {line} but the name counts are tests={tests}, benchmarks={benchmarks}",
                i + 1
            );
            summaries += 1;
            (tests, benchmarks) = (0, 0);
        }
    }
    ensure!(summaries > 0, "no libtest summary found");
    ensure!(
        (tests, benchmarks) == (0, 0),
        "missing final libtest summary"
    );
    Ok(counts)
}

fn compare<'a>(before: &'a str, after: &'a str) -> Result<[Vec<&'a str>; 3]> {
    let before = names(before).context("before")?;
    let after = names(after).context("after")?;
    let mut groups = [vec![], vec![], vec![]];
    for &name in key_union(&before, &after) {
        let old = before.get(name).copied().unwrap_or(0);
        let new = after.get(name).copied().unwrap_or(0);
        let kept = old.min(new);
        for (group, n) in groups.iter_mut().zip([old - kept, new - kept, kept]) {
            group.extend(std::iter::repeat_n(name, n));
        }
    }
    Ok(groups)
}

pub(crate) fn run(before: &Path, after: &Path, summary: bool) -> Result<u8> {
    let read = |path: &Path| fs::read_to_string(path).with_context(|| path.display().to_string());
    let (before, after) = (read(before)?, read(after)?);
    let groups = compare(&before, &after)?;
    for (kind, names) in ["lost", "added", "kept"].into_iter().zip(&groups) {
        if summary && kind == "kept" {
            continue;
        }
        for name in names {
            println!("{kind} {name}");
        }
    }
    let [lost, added, kept] = groups.map(|names| names.len());
    println!("lost {lost}, added {added}, kept {kept}");
    Ok(u8::from(lost != 0))
}

#[test]
fn names_survive_reordering_and_duplicate_losses_are_visible() {
    let before = "m::a: test\nb: test\nb: test\n3 tests, 0 benchmarks\n";
    let after =
        "b: test\n1 test, 0 benchmarks\nc: test\nm::a: test\nx: benchmark\n2 tests, 1 benchmark\n";
    assert_eq!(
        compare(before, after).unwrap(),
        [vec!["b"], vec!["c"], vec!["b", "m::a"]]
    );
    assert!(compare("", after).is_err());
    assert!(compare(before, "0 tests, 0 benchmarks").unwrap()[2].is_empty());
}

#[test]
fn incomplete_harnesses_cannot_certify_a_migration() {
    let complete = "a: test\n1 test, 0 benchmarks\n";
    for incomplete in [
        "a: test\n2 tests, 0 benchmarks\n",
        "a: test\n1 test, 0 benchmarks\nb: test\n",
        "a: test\n1 test, 1 benchmark\n",
        // Equal totals across the file cannot compensate for two bad harnesses.
        "a: test\n0 tests, 0 benchmarks\n1 test, 0 benchmarks\n",
    ] {
        assert!(compare(incomplete, complete).is_err());
        assert!(compare(complete, incomplete).is_err());
    }
}
