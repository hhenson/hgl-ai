//! Compare libtest names across a migration, including repeated names across harnesses.
use std::{collections::BTreeMap, fs, path::Path};

use anyhow::{Context, Result, ensure};

use crate::common::key_union;

fn names(text: &str) -> Result<BTreeMap<&str, usize>> {
    let mut counts = BTreeMap::new();
    for name in text.lines().filter_map(|line| line.strip_suffix(": test")) {
        *counts.entry(name).or_default() += 1;
    }
    ensure!(
        !counts.is_empty() || text.lines().any(|l| l.starts_with("0 tests,")),
        "no libtest list found"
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
    let after = "b: test\nc: test\nm::a: test\nx: benchmark\n";
    assert_eq!(
        compare(before, after).unwrap(),
        [vec!["b"], vec!["c"], vec!["b", "m::a"]]
    );
    assert!(compare("", after).is_err());
    assert!(compare(before, "0 tests, 0 benchmarks").unwrap()[2].is_empty());
}
