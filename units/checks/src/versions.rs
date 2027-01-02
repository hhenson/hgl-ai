//! "When a version goes" (`contracts/README.md`), against the base: what each `unit.toml`
//! named before the change and what it names after it. Debt of the base passes.
//!
//! - `version-limit`: the change adds a version of an id while all `unit.toml` together
//!   name more than two. What an id may have beyond that is a row of `version-exceptions.tsv`.
//! - `reader-behind`: a unit adds a newer version of an id (whether or not it keeps older
//!   versions in `provides`) while a reader of an older version lacks the new version, or
//!   drops a version in favor of a newer one while a reader names none that it still
//!   provides. Requests, commands and overrides are accepted by their provider, so adding
//!   a newer version alongside an old one passes there until an old version is dropped.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;

use crate::{
    finding::{Finding, Report},
    source::{Input, Source},
};

/// The ids that may stand in more than two versions, and in which ones.
const EXCEPTIONS: &str = "units/checks/version-exceptions.tsv";
/// The versions of one id that all `unit.toml` together may name.
const LIMIT: usize = 2;

/// `evt.tree.changed.v2`: the id without its version, and the version.
pub(crate) fn split(id: &str) -> Option<(&str, u32)> {
    let (family, version) = id.rsplit_once(".v")?;
    if family.is_empty() || !version.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((family, version.parse().ok()?))
}

/// The ids that one `unit.toml` names.
#[derive(Default)]
struct Manifest {
    provides: BTreeSet<String>,
    consumes: BTreeSet<String>,
}

/// What every `unit.toml` of one tree names, by unit.
pub(crate) struct Manifests {
    units: BTreeMap<String, Manifest>,
    /// Each tracked `unit.toml` that cannot be read or has malformed contract lists:
    /// `unit-toml` reports it.
    unreadable: Vec<String>,
}

fn id_list(doc: &toml::Table, key: &str) -> Option<BTreeSet<String>> {
    let Some(value) = doc.get(key) else {
        return Some(BTreeSet::new());
    };
    let items = value.as_array()?;
    items
        .iter()
        .map(|item| item.as_str().map(str::to_owned))
        .collect()
}

impl Manifests {
    pub(crate) fn read(tree: &dyn Source) -> Result<Self> {
        let mut units = BTreeMap::new();
        let mut unreadable = Vec::new();
        for path in tree.paths()? {
            let unit = path
                .strip_prefix("units/")
                .and_then(|p| p.strip_suffix("/unit.toml"))
                .filter(|unit| !unit.contains('/'));
            let Some(unit) = unit else {
                continue;
            };
            let Some(text) = tree.read(&path)? else {
                unreadable.push(path);
                continue;
            };
            let Ok(doc) = text.parse::<toml::Table>() else {
                unreadable.push(path);
                continue;
            };
            let (Some(provides), Some(consumes)) =
                (id_list(&doc, "provides"), id_list(&doc, "consumes"))
            else {
                unreadable.push(path);
                continue;
            };
            let manifest = Manifest { provides, consumes };
            units.insert(unit.to_owned(), manifest);
        }
        Ok(Self { units, unreadable })
    }

    /// Every id that a unit provides or consumes.
    pub(crate) fn ids(&self) -> BTreeSet<&str> {
        let lists = self.units.values().flat_map(|m| [&m.provides, &m.consumes]);
        lists.flatten().map(String::as_str).collect()
    }

    /// The versions of each id that any unit names.
    fn named(&self) -> BTreeMap<&str, BTreeSet<u32>> {
        versions(self.ids())
    }
}

fn versions<'a>(ids: impl IntoIterator<Item = &'a str>) -> BTreeMap<&'a str, BTreeSet<u32>> {
    let mut found: BTreeMap<&str, BTreeSet<u32>> = BTreeMap::new();
    for (family, version) in ids.into_iter().filter_map(split) {
        found.entry(family).or_default().insert(version);
    }
    found
}

fn words(versions: &BTreeSet<u32>) -> String {
    let words: Vec<String> = versions.iter().map(|v| format!("v{v}")).collect();
    words.join(", ")
}

/// The rows of `version-exceptions.tsv`. A row that cannot be read permits nothing.
fn exceptions(text: &str, out: &mut Report) -> BTreeMap<String, BTreeSet<u32>> {
    let mut rows = BTreeMap::new();
    for (i, row) in text.lines().enumerate() {
        if row.trim().is_empty() || row.starts_with('#') {
            continue;
        }
        let mut refuse = |message: String| {
            out.push(Finding::new("version-limit", EXCEPTIONS, message).at(i + 1));
        };
        let fields: Vec<&str> = row.split('\t').collect();
        let [family, listed, reason] = fields[..] else {
            refuse("expected `<id>\\t<v1,v2,v3>\\t<reason>`".into());
            continue;
        };
        let parsed: Option<Vec<u32>> = listed
            .split(',')
            .map(|v| {
                v.strip_prefix('v')
                    .filter(|n| n.bytes().all(|b| b.is_ascii_digit()))?
                    .parse()
                    .ok()
            })
            .collect();
        let Some(parsed) = parsed else {
            refuse(format!(
                "{listed:?} is no list of versions such as `v1,v2,v3`"
            ));
            continue;
        };
        if family.is_empty() || split(family).is_some() || reason.trim().is_empty() {
            refuse("needs an id without its version, and a reason".into());
            continue;
        }
        let count = parsed.len();
        let listed: BTreeSet<u32> = parsed.into_iter().collect();
        if listed.len() != count || count <= LIMIT {
            refuse(format!(
                "{family}: list each version once, and more than {LIMIT}"
            ));
            continue;
        }
        if rows.contains_key(family) {
            refuse(format!("{family} is listed twice"));
            continue;
        }
        rows.insert(family.to_owned(), listed);
    }
    rows
}

/// Judge the change of the manifests. Without a base nothing is compared.
pub(crate) fn check(input: &Input, out: &mut Report) -> Result<()> {
    let head = input.head.as_ref();
    let allowed = match head.read(EXCEPTIONS)? {
        Some(text) => exceptions(&text, out),
        None => BTreeMap::new(),
    };
    let Some(base) = &input.base else {
        out.note("units: no base, so the versions that each unit.toml names were not compared");
        return Ok(());
    };
    let (was, now) = (Manifests::read(base.as_ref())?, Manifests::read(head)?);
    // A list that is missing on one side would look like a change of its versions.
    if let Some(path) = was.unreadable.iter().chain(&now.unreadable).next() {
        out.note(format!(
            "units: {path} cannot be read, so the versions that each unit.toml names were not compared"
        ));
        return Ok(());
    }
    limit(&was, &now, &allowed, out);
    readers(&was, &now, out);
    Ok(())
}

fn limit(
    was: &Manifests,
    now: &Manifests,
    allowed: &BTreeMap<String, BTreeSet<u32>>,
    out: &mut Report,
) {
    let before = was.named();
    let none = BTreeSet::new();
    for (family, after) in now.named() {
        let before = before.get(family).unwrap_or(&none);
        let added: BTreeSet<u32> = after.difference(before).copied().collect();
        if after.len() <= LIMIT
            || added.is_empty()
            || allowed.get(family).is_some_and(|row| after.is_subset(row))
        {
            continue;
        }
        for (unit, manifest) in &now.units {
            let ids = manifest.provides.iter().chain(&manifest.consumes);
            let own = versions(ids.map(String::as_str)).remove(family);
            let own: BTreeSet<u32> = own
                .unwrap_or_default()
                .intersection(&added)
                .copied()
                .collect();
            if own.is_empty() {
                continue;
            }
            out.push(Finding::new(
                "version-limit",
                format!("units/{unit}/unit.toml"),
                format!(
                    "names {family} {}, and all unit.toml then name {}: at most {LIMIT} versions of an id, or those of its row in {EXCEPTIONS}",
                    words(&own),
                    words(&after)
                ),
            ));
        }
    }
}

/// Requests, commands and overrides are accepted by their provider (`contracts/README.md`,
/// "When a version goes", rule 1): the provider takes the new version alongside the old
/// one before callers switch, so adding a newer version alongside a kept one leaves no
/// caller behind. Dropping an old version a caller still needs is still refused.
fn is_accepted(family: &str) -> bool {
    family.starts_with("req.") || family.starts_with("cmd.") || family.starts_with("override.")
}

fn readers(was: &Manifests, now: &Manifests, out: &mut Report) {
    let none = BTreeSet::new();
    for (writer, manifest) in &now.units {
        let old_provides = was
            .units
            .get(writer)
            .map(|old| versions(old.provides.iter().map(String::as_str)))
            .unwrap_or_default();
        for (family, after) in versions(manifest.provides.iter().map(String::as_str)) {
            let before = old_provides.get(family).unwrap_or(&none);
            let added: BTreeSet<u32> = if is_accepted(family) {
                BTreeSet::new()
            } else {
                after.difference(before).copied().collect()
            };
            let gone: BTreeSet<u32> = before
                .difference(&after)
                .filter(|old| after.iter().any(|new| new > old))
                .copied()
                .collect();
            if added.is_empty() && gone.is_empty() {
                continue;
            }
            for (reader, manifest) in &now.units {
                let takes = versions(manifest.consumes.iter().map(String::as_str))
                    .remove(family)
                    .unwrap_or_default();
                let missing: BTreeSet<u32> = added
                    .iter()
                    .copied()
                    .filter(|new| !takes.contains(new) && takes.iter().any(|old| old < new))
                    .collect();
                let dropped = !takes.is_disjoint(&gone) && takes.is_disjoint(&after);
                if missing.is_empty() && !dropped {
                    continue;
                }
                let message = if dropped {
                    format!(
                        "provides {family} {} and no longer {}, and {reader} consumes only {}: each reader takes the new version first",
                        words(&after),
                        words(&gone),
                        words(&takes)
                    )
                } else {
                    format!(
                        "provides {family} {}, and {reader} consumes only {}: each reader takes the new version first",
                        words(&missing),
                        words(&takes)
                    )
                };
                out.push(Finding::new(
                    "reader-behind",
                    format!("units/{writer}/unit.toml"),
                    message,
                ));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::Mem;

    /// A tree of units, each with what it provides and what it consumes.
    fn tree(units: &[(&str, &[&str], &[&str])]) -> Mem {
        Mem::new(units.iter().map(|(unit, provides, consumes)| {
            (
                format!("units/{unit}/unit.toml"),
                format!("name = \"{unit}\"\nprovides = {provides:?}\nconsumes = {consumes:?}\n"),
            )
        }))
    }

    fn found(base: Mem, head: Mem) -> Vec<(&'static str, String)> {
        let input = Input {
            head: Box::new(head),
            base: Some(Box::new(base)),
            git: None,
        };
        let mut out = Report::new("units");
        check(&input, &mut out).unwrap();
        let findings = out.findings().iter();
        findings.map(|f| (f.rule, f.file.clone())).collect()
    }

    fn at(rule: &'static str, unit: &str) -> (&'static str, String) {
        (rule, format!("units/{unit}/unit.toml"))
    }

    const STALL: [&str; 6] = [
        "evt.w.stall.v2",
        "evt.w.stall.v4",
        "evt.w.stall.v6",
        "evt.w.stall.v9",
        "evt.w.stall.v10",
        "evt.w.stall.v8",
    ];

    fn with_row(mut tree: Mem, row: &str) -> Mem {
        tree.0.insert(EXCEPTIONS.into(), format!("# id\n{row}\n"));
        tree
    }

    #[test]
    fn a_third_version_across_the_manifests_is_refused_where_it_is_named() {
        let base = tree(&[
            ("a", &["evt.a.x.v1", "evt.a.x.v2"], &[]),
            ("b", &[], &["evt.a.x.v2"]),
        ]);
        let third = tree(&[
            ("a", &["evt.a.x.v1", "evt.a.x.v2"], &[]),
            ("b", &[], &["evt.a.x.v2", "evt.a.x.v3"]),
        ]);
        assert_eq!(found(base.clone(), third), [at("version-limit", "b")]);
        // A second version, and versions of other ids, count for themselves.
        let other = tree(&[
            ("a", &["evt.a.x.v1", "evt.a.x.v2"], &[]),
            (
                "b",
                &[],
                &["evt.a.x.v2", "evt.a.y.v3", "evt.a.xx.v4", "evt.b.x.v3"],
            ),
        ]);
        assert_eq!(found(base.clone(), other), []);
        assert_eq!(found(tree(&[]), base), []);
    }

    #[test]
    fn versions_beyond_the_limit_in_the_base_pass_until_a_new_version_is_named() {
        let ids = ["evt.a.x.v1", "evt.a.x.v2", "evt.a.x.v3", "evt.a.x.v4"];
        let named = |slice: &[&str]| tree(&[("a", slice, &[]), ("b", &[], &ids[..1])]);
        assert_eq!(found(named(&ids[..3]), named(&ids[..3])), []);
        assert_eq!(found(named(&ids), named(&ids[..3])), []);
        assert_eq!(
            found(named(&ids[..3]), named(&ids)),
            [at("version-limit", "a"), at("reader-behind", "a")]
        );
        // Swapping an old version for a new one while staying above two is refused too.
        let swapped = tree(&[("a", &["evt.a.x.v2", "evt.a.x.v3", "evt.a.x.v4"], &[])]);
        assert_eq!(found(named(&ids[..3]), swapped), [at("version-limit", "a")]);
        let shrunk_swap = tree(&[("a", &["evt.a.x.v2", "evt.a.x.v3", "evt.a.x.v5"], &[])]);
        assert_eq!(found(named(&ids), shrunk_swap), [at("version-limit", "a")]);
        // Dropping down to two versions passes even with a new version.
        let in_line = tree(&[("a", &["evt.a.x.v2", "evt.a.x.v4"], &[])]);
        assert_eq!(found(named(&ids[..3]), in_line), []);
    }

    #[test]
    fn an_exception_permits_its_own_versions_of_its_own_id_alone() {
        let row = "evt.w.stall\tv2,v4,v6,v9\thgl-ai#8414";
        let named = |n: usize| tree(&[("w", &STALL[..n], &[])]);
        assert_eq!(found(named(3), with_row(named(4), row)), []);
        assert_eq!(found(named(3), named(4)), [at("version-limit", "w")]);
        // A fifth version, or a fourth that is not in the row.
        let five = with_row(named(5), row);
        assert_eq!(found(named(4), five), [at("version-limit", "w")]);
        let eighth = [STALL[0], STALL[1], STALL[2], STALL[5]];
        let eighth_tree = tree(&[("w", &eighth, &[])]);
        assert_eq!(
            found(named(3), with_row(eighth_tree.clone(), row)),
            [at("version-limit", "w")]
        );
        // Swapping v8 for v9 on an already-four-version base checks the exception row:
        // v9 is in the row and passes; v10 is not and is refused even at the same count.
        assert_eq!(found(eighth_tree.clone(), with_row(named(4), row)), []);
        let tenth = [STALL[0], STALL[1], STALL[2], STALL[4]];
        let tenth_tree = with_row(tree(&[("w", &tenth, &[])]), row);
        assert_eq!(found(eighth_tree, tenth_tree), [at("version-limit", "w")]);
        let other = with_row(named(4), "evt.w.other\tv2,v4,v6,v9\thgl-ai#8414");
        assert_eq!(found(named(3), other), [at("version-limit", "w")]);
    }

    #[test]
    fn a_row_that_cannot_be_read_is_refused_and_permits_nothing() {
        let good = "evt.w.stall\tv2,v4,v6,v9\twhy";
        for bad in [
            "evt.w.stall\tv2,v4,v6,v9",
            "evt.w.stall\tv2,v4,v6,v9\t ",
            "evt.w.stall\t2,4,6,9\twhy",
            "evt.w.stall\tv+2,v4,v6,v9\twhy",
            "evt.w.stall\t\twhy",
            "evt.w.stall\tv2,v4\twhy",
            "evt.w.stall\tv2,v4,v4\twhy",
            "evt.w.stall.v2\tv2,v4,v6,v9\twhy",
            "\tv2,v4,v6,v9\twhy",
        ] {
            let mut out = Report::new("units");
            assert!(exceptions(bad, &mut out).is_empty(), "{bad:?}");
            assert_eq!(out.findings().len(), 1, "{bad:?}");
            assert_eq!(out.findings()[0].line, Some(1), "{bad:?}");
        }
        let mut out = Report::new("units");
        assert_eq!(exceptions(&format!("{good}\n{good}"), &mut out).len(), 1);
        assert_eq!(out.findings().len(), 1);
    }

    #[test]
    fn the_list_of_this_repository_has_the_one_ruled_exception() {
        let mut out = Report::new("units");
        let rows = exceptions(include_str!("../version-exceptions.tsv"), &mut out);
        assert_eq!(out.findings(), []);
        let stall = (
            "evt.watcher.stall".to_owned(),
            BTreeSet::from([2, 4, 6, 9, 10]),
        );
        assert_eq!(rows, BTreeMap::from([stall]));
    }

    #[test]
    fn a_writer_does_not_switch_while_a_reader_takes_only_the_old_version() {
        let (v1, v2) = ("evt.a.x.v1", "evt.a.x.v2");
        let units = |writes: &[&str], reads: &[&str]| {
            tree(&[("a", writes, &[]), ("b", &[], reads), ("c", &[], &[v1, v2])])
        };
        let behind = [at("reader-behind", "a")];
        assert_eq!(found(units(&[v1], &[v1]), units(&[v2], &[v1])), behind);
        assert_eq!(found(units(&[v1], &[v1, v2]), units(&[v2], &[v1, v2])), []);
        // Keeping v1 in `provides` while adding v2 still leaves a v1-only reader behind.
        assert_eq!(found(units(&[v1], &[v1]), units(&[v1, v2], &[v1])), behind);
        assert_eq!(
            found(units(&[v1], &[v1, v2]), units(&[v1, v2], &[v1, v2])),
            []
        );
        assert_eq!(found(units(&[v1, v2], &[v1]), units(&[v2], &[v1])), behind);
        // One that reads v2 alone, or another id, is not behind.
        assert_eq!(found(units(&[v1], &[v2]), units(&[v2], &[v2])), []);
        assert_eq!(found(units(&[v2], &[v2]), units(&[v1, v2], &[v2])), []);
        let other = ["evt.a.y.v1", "evt.a.xx.v1"];
        assert_eq!(found(units(&[v1], &other), units(&[v2], &other)), []);
    }

    #[test]
    fn watcher_rollout_keeping_old_versions_requires_every_reader_to_take_the_new_version() {
        let row = "evt.w.stall\tv2,v4,v6,v9\thgl-ai#8414";
        let old = &STALL[..3];
        let with_v9 = &STALL[..4];
        let state_behind_base = with_row(
            tree(&[
                ("watcher", old, &[]),
                ("state", &[], old),
                ("notifier", &[], with_v9),
            ]),
            row,
        );
        let state_behind_head = with_row(
            tree(&[
                ("watcher", with_v9, &[]),
                ("state", &[], old),
                ("notifier", &[], with_v9),
            ]),
            row,
        );
        assert_eq!(
            found(state_behind_base, state_behind_head),
            [at("reader-behind", "watcher")]
        );
        let all_ready_base = with_row(
            tree(&[
                ("watcher", old, &[]),
                ("state", &[], with_v9),
                ("notifier", &[], with_v9),
            ]),
            row,
        );
        let all_ready_head = with_row(
            tree(&[
                ("watcher", with_v9, &[]),
                ("state", &[], with_v9),
                ("notifier", &[], with_v9),
            ]),
            row,
        );
        assert_eq!(found(all_ready_base, all_ready_head), []);
    }

    #[test]
    fn accepted_contracts_may_add_a_new_version_alongside_the_old_one_before_callers_switch() {
        for (v1, v2) in [
            ("req.a.run.v1", "req.a.run.v2"),
            ("cmd.a.run.v1", "cmd.a.run.v2"),
            ("override.a.v1", "override.a.v2"),
        ] {
            let units = |provides: &[&str], consumes: &[&str]| {
                tree(&[("a", provides, &[]), ("b", &[], consumes)])
            };
            // Provider accepts both v1 and v2 first while caller still calls v1.
            assert_eq!(
                found(units(&[v1], &[v1]), units(&[v1, v2], &[v1])),
                [],
                "{v1} -> {v2}"
            );
            // Dropping v1 while caller still calls only v1 is still refused.
            let behind = [at("reader-behind", "a")];
            assert_eq!(
                found(units(&[v1], &[v1]), units(&[v2], &[v1])),
                behind,
                "{v1} -> {v2}"
            );
            assert_eq!(
                found(units(&[v1, v2], &[v1]), units(&[v2], &[v1])),
                behind,
                "{v1} -> {v2}"
            );
        }
    }

    #[test]
    fn a_switch_of_the_base_and_an_id_that_goes_are_no_change_over() {
        let (v1, v2) = ("evt.a.x.v1", "evt.a.x.v2");
        let units = |writes: &[&str]| tree(&[("a", writes, &[]), ("b", &[], &[v1])]);
        assert_eq!(found(units(&[v2]), units(&[v2])), []);
        assert_eq!(found(units(&[v1]), units(&[])), []);
    }

    #[test]
    fn versions_are_not_compared_with_an_unreadable_or_malformed_manifest() {
        let base = tree(&[("a", &["evt.a.x.v1"], &[]), ("b", &[], &["evt.a.x.v1"])]);
        let head = tree(&[("a", &["evt.a.x.v2"], &[]), ("b", &[], &["evt.a.x.v1"])]);
        for bad in [
            "name = [",
            "name = \"c\"\nconsumes = \"evt.a.x.v1\"\n",
            "name = \"c\"\nprovides = [\"evt.a.x.v1\", 2]\n",
        ] {
            for broken_base in [true, false] {
                let (mut base, mut head) = (base.clone(), head.clone());
                let side = if broken_base { &mut base } else { &mut head };
                side.0.insert("units/c/unit.toml".into(), bad.into());
                assert_eq!(found(base, head), [], "{bad:?}, broken_base={broken_base}");
            }
        }
        // A tracked manifest whose read returns None (e.g. deleted on disk) skips comparison.
        struct UnstagedDelete {
            inner: Mem,
            missing: &'static str,
        }
        impl Source for UnstagedDelete {
            fn path_bytes(&self) -> Result<Vec<Vec<u8>>> {
                self.inner.path_bytes()
            }
            fn read_bytes(&self, path: &str) -> Result<Option<Vec<u8>>> {
                if path == self.missing {
                    return Ok(None);
                }
                self.inner.read_bytes(path)
            }
            fn exists(&self, path: &str) -> Result<bool> {
                if path == self.missing {
                    return Ok(false);
                }
                self.inner.exists(path)
            }
        }
        let missing = UnstagedDelete {
            inner: head,
            missing: "units/b/unit.toml",
        };
        let input = Input {
            head: Box::new(missing),
            base: Some(Box::new(base)),
            git: None,
        };
        let mut out = Report::new("units");
        check(&input, &mut out).unwrap();
        assert_eq!(out.findings(), []);
    }

    #[test]
    fn an_id_splits_at_its_version() {
        assert_eq!(split("evt.a.x.v12"), Some(("evt.a.x", 12)));
        assert_eq!(split("step.v2"), Some(("step", 2)));
        for none in ["evt.a.x", "evt.a.v", "evt.a.v+1", "evt.a.v1x", ".v1"] {
            assert_eq!(split(none), None, "{none}");
        }
    }
}
