//! Shared libraries (`libs/<name>/lib.toml`, contract `file.lib.v1`):
//! manifest parsing, cycle checks, user-list edit verification, and transitive
//! user closure for library gates and `past.rs` input checks.
use crate::{
    git::{GitWorkspace, SURE_BATCH},
    plan, schema,
    standing::{blocked, fails},
};
use anyhow::Result;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

/// Map from library name to every direct and transitive user of that library.
pub(crate) type LibUsers = BTreeMap<String, BTreeSet<String>>;

/// Parsed `libs/<name>/lib.toml`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LibManifest {
    pub name: String,
    pub platforms: Vec<String>,
    pub users: Vec<String>,
}

/// Parse and validate `libs/<lib>/lib.toml` against `file.lib.v1` and reader checks.
pub(crate) fn parse_lib_manifest(lib: &str, text: Option<&str>) -> Result<LibManifest> {
    let bad = |why: String| Err(fails(1, why));
    let Some(text) = text else {
        return bad(format!(
            "libs/{lib}/lib.toml is missing or does not name the library and its platforms"
        ));
    };
    let Ok(value) = toml::from_str::<Value>(text) else {
        return bad(format!("libs/{lib}/lib.toml is not valid TOML"));
    };
    if !schema::accepts("file.lib.v1", &value) {
        return bad(format!("libs/{lib}/lib.toml does not match file.lib.v1"));
    }
    let name = value["name"].as_str().unwrap_or_default();
    if name != lib || !plan::is_unit(name) {
        return bad(format!(
            "libs/{lib}/lib.toml does not name the library {lib}"
        ));
    }
    let platforms: Vec<String> = serde_json::from_value(value["platforms"].clone())
        .map_err(|_| fails(1, format!("libs/{lib}/lib.toml has invalid platforms")))?;
    if platforms.is_empty() {
        return bad(format!("libs/{lib}/lib.toml names no platforms"));
    }
    let users: Vec<String> = serde_json::from_value(value["users"].clone())
        .map_err(|_| fails(1, format!("libs/{lib}/lib.toml has invalid users")))?;
    let mut seen = BTreeSet::new();
    for user in &users {
        if user == lib {
            return bad(format!("libs/{lib}/lib.toml lists itself in users"));
        }
        if !plan::is_unit(user) {
            return bad(format!(
                "libs/{lib}/lib.toml lists reserved target {user} in users"
            ));
        }
        if !seen.insert(user.as_str()) {
            return bad(format!("libs/{lib}/lib.toml lists {user} twice in users"));
        }
    }
    Ok(LibManifest {
        name: name.to_owned(),
        platforms,
        users,
    })
}

/// Every platform named by `libs/<lib>/lib.toml` on either side (`main` or `merge`).
/// At least one manifest has to be present, and every present one must be valid.
pub(crate) fn either_lib(lib: &str, found: &[Option<String>]) -> Result<Vec<String>> {
    let mut all = BTreeSet::new();
    for text in found.iter().flatten() {
        all.extend(parse_lib_manifest(lib, Some(text))?.platforms);
    }
    if all.is_empty() {
        return parse_lib_manifest(lib, None).map(|m| m.platforms);
    }
    Ok(all.into_iter().collect())
}

/// Verify the V6 exception: a change of unit or library `primary` may only add or remove
/// `primary` itself in `users` of `libs/<lib>/lib.toml`, and change nothing else there.
pub(crate) fn only_own_user_change(
    primary: &str,
    lib: &str,
    before: Option<&str>,
    after: Option<&str>,
) -> Result<()> {
    let refuse = |why: String| Err(blocked(why));
    let (Some(before_text), Some(after_text)) = (before, after) else {
        return refuse(format!(
            "libs/{lib}/lib.toml may only add or remove {primary} in users, not be added or removed"
        ));
    };
    let Ok(mut before_tbl) = toml::from_str::<toml::Table>(before_text) else {
        return refuse(format!("libs/{lib}/lib.toml before the change is invalid"));
    };
    let Ok(mut after_tbl) = toml::from_str::<toml::Table>(after_text) else {
        return refuse(format!("libs/{lib}/lib.toml after the change is invalid"));
    };
    let before_m = parse_lib_manifest(lib, Some(before_text))
        .map_err(|e| blocked(format!("libs/{lib}/lib.toml before the change: {e}")))?;
    let after_m = parse_lib_manifest(lib, Some(after_text))
        .map_err(|e| blocked(format!("libs/{lib}/lib.toml after the change: {e}")))?;
    before_tbl.remove("users");
    after_tbl.remove("users");
    if before_tbl != after_tbl {
        return refuse(format!(
            "libs/{lib}/lib.toml may change only users for {primary}, and nothing else"
        ));
    }
    let before_set: BTreeSet<&str> = before_m.users.iter().map(String::as_str).collect();
    let after_set: BTreeSet<&str> = after_m.users.iter().map(String::as_str).collect();
    let diff: BTreeSet<&str> = before_set
        .symmetric_difference(&after_set)
        .copied()
        .collect();
    if diff.len() != 1 || !diff.contains(primary) {
        return refuse(format!(
            "libs/{lib}/lib.toml may only add or remove {primary} in users"
        ));
    }
    Ok(())
}

/// Validate a direct directory name under `libs/` before forming Git object specs.
/// Matches `file.lib.v1`'s `name` pattern (`^[a-z][a-z0-9-]{0,31}$`) and forbids reserved names
/// so invalid names (including newlines) fail with `fails(1, ...)` rather than a Git error.
fn valid_lib_dir(lib: &str) -> Result<()> {
    let mut bytes = lib.bytes();
    let ok = !lib.is_empty()
        && lib.len() <= 32
        && bytes.next().is_some_and(|b| b.is_ascii_lowercase())
        && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && plan::is_unit(lib);
    if ok {
        Ok(())
    } else {
        Err(fails(
            1,
            format!("libs/{lib:?} is not a valid library directory name"),
        ))
    }
}

/// All libraries under `libs/` in one commit, with their parsed `lib.toml` manifests.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct LibGraph {
    pub libs: BTreeMap<String, LibManifest>,
}

impl LibGraph {
    /// Reject any cycle among libraries in `users`.
    pub(crate) fn check_cycles(&self) -> Result<()> {
        // 0 = unvisited, 1 = visiting, 2 = done
        let mut state: BTreeMap<&str, u8> = BTreeMap::new();
        let mut stack = Vec::new();
        fn dfs<'a>(
            node: &'a str,
            libs: &'a BTreeMap<String, LibManifest>,
            state: &mut BTreeMap<&'a str, u8>,
            stack: &mut Vec<&'a str>,
        ) -> Result<()> {
            state.insert(node, 1);
            stack.push(node);
            if let Some(m) = libs.get(node) {
                for user in &m.users {
                    if let Some((key, _)) = libs.get_key_value(user.as_str()) {
                        let key = key.as_str();
                        match state.get(key).copied().unwrap_or(0) {
                            0 => dfs(key, libs, state, stack)?,
                            1 => {
                                let at = stack.iter().position(|n| *n == key).unwrap_or(0);
                                let mut cycle: Vec<&str> = stack[at..].to_vec();
                                cycle.push(key);
                                return Err(fails(
                                    1,
                                    format!(
                                        "libraries list each other in a circle: {}",
                                        cycle.join(" -> ")
                                    ),
                                ));
                            }
                            _ => {}
                        }
                    }
                }
            }
            stack.pop();
            state.insert(node, 2);
            Ok(())
        }
        for name in self.libs.keys() {
            if state.get(name.as_str()).copied().unwrap_or(0) == 0 {
                dfs(name.as_str(), &self.libs, &mut state, &mut stack)?;
            }
        }
        Ok(())
    }

    /// Reject any name shared between `units/` and `libs/`.
    pub(crate) fn check_no_unit_collision(&self, units: &BTreeSet<String>) -> Result<()> {
        let both: Vec<&str> = self
            .libs
            .keys()
            .filter(|lib| units.contains(*lib))
            .map(String::as_str)
            .collect();
        if !both.is_empty() {
            return Err(fails(
                1,
                format!(
                    "units/ and libs/ share a name, which is forbidden: {}",
                    both.join(", ")
                ),
            ));
        }
        Ok(())
    }

    /// Every direct and transitive user of `start` (both units and libraries).
    pub(crate) fn transitive_users(&self, start: &str) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        let mut queue = Vec::new();
        let mut visited_libs = BTreeSet::new();
        visited_libs.insert(start);
        queue.push(start);
        while let Some(lib) = queue.pop() {
            let Some(manifest) = self.libs.get(lib) else {
                continue;
            };
            for user in &manifest.users {
                out.insert(user.clone());
                if let Some((key, _)) = self.libs.get_key_value(user.as_str())
                    && visited_libs.insert(key.as_str())
                {
                    queue.push(key.as_str());
                }
            }
        }
        out
    }

    /// Transitive user sets for every library in the graph.
    pub(crate) fn all_transitive_users(&self) -> LibUsers {
        self.libs
            .keys()
            .map(|lib| (lib.clone(), self.transitive_users(lib)))
            .collect()
    }

    /// Read and validate all `libs/<name>/lib.toml` at `commit`.
    pub(crate) async fn read(ws: &GitWorkspace, commit: &str, which: &str) -> Result<Self> {
        let dirs = ws.lib_manifests(commit, which, &["lib.toml"]).await?;
        if dirs.is_empty() {
            return Ok(Self::default());
        }
        let mut names = Vec::with_capacity(dirs.len());
        for (lib, files) in dirs {
            valid_lib_dir(&lib)?;
            if !files.contains("lib.toml") {
                return Err(fails(
                    1,
                    format!(
                        "libs/{lib}/lib.toml is missing or does not name the library and its platforms"
                    ),
                ));
            }
            names.push(lib);
        }
        let files: Vec<String> = names
            .iter()
            .map(|lib| format!("{commit}:libs/{lib}/lib.toml"))
            .collect();
        let mut texts = Vec::with_capacity(files.len());
        for group in files.chunks(SURE_BATCH) {
            texts.extend(ws.texts(group).await?);
        }
        let mut libs = BTreeMap::new();
        for (lib, text) in names.into_iter().zip(texts) {
            let manifest = parse_lib_manifest(&lib, text.as_deref())?;
            libs.insert(lib, manifest);
        }
        let graph = Self { libs };
        graph.check_cycles()?;
        Ok(graph)
    }
}

/// Union of transitive users across `commits` for `past.rs` and `stack.rs`.
/// Any unreadable or cyclic commit yields an empty map, so `past.rs` conservatively
/// treats every `libs/` path as an input rather than wrongly sparing it.
pub(crate) async fn read_users_for_past(ws: &GitWorkspace, commits: &[&str]) -> LibUsers {
    let mut combined = LibUsers::new();
    for commit in commits {
        let Ok(graph) = LibGraph::read(ws, commit, "libs/").await else {
            return LibUsers::new();
        };
        for (lib, users) in graph.all_transitive_users() {
            combined.entry(lib).or_default().extend(users);
        }
    }
    combined
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lib_toml(name: &str, platforms: &[&str], users: &[&str]) -> String {
        let plats = platforms
            .iter()
            .map(|p| format!("'{p}'"))
            .collect::<Vec<_>>()
            .join(", ");
        let us = users
            .iter()
            .map(|u| format!("'{u}'"))
            .collect::<Vec<_>>()
            .join(", ");
        format!("name = '{name}'\njob = 'Shared {name}.'\nplatforms = [{plats}]\nusers = [{us}]\n")
    }

    fn graph(rows: &[(&str, &[&str])]) -> LibGraph {
        let mut libs = BTreeMap::new();
        for (name, users) in rows {
            let text = lib_toml(name, &["linux-x86_64"], users);
            libs.insert(
                (*name).to_owned(),
                parse_lib_manifest(name, Some(&text)).unwrap(),
            );
        }
        LibGraph { libs }
    }

    #[test]
    fn valid_and_invalid_lib_manifests() {
        // Contract examples from file.lib.v1.
        for ok in [
            fixture!("common/file.lib.v1.examples/ok/no-user-yet"),
            fixture!("common/file.lib.v1.examples/ok/units-and-a-library"),
        ] {
            let name = ok["name"].as_str().unwrap();
            let text = toml::to_string(&ok).unwrap();
            parse_lib_manifest(name, Some(&text)).unwrap();
        }
        for bad in [
            fixture!("common/file.lib.v1.examples/bad/empty-job"),
            fixture!("common/file.lib.v1.examples/bad/no-platforms"),
            fixture!("common/file.lib.v1.examples/bad/no-users-list"),
            fixture!("common/file.lib.v1.examples/bad/platform-without-processor"),
            fixture!("common/file.lib.v1.examples/bad/user-by-path"),
        ] {
            let name = bad["name"].as_str().unwrap_or("recipe");
            let text = toml::to_string(&bad).unwrap();
            assert!(parse_lib_manifest(name, Some(&text)).is_err(), "{bad}");
        }

        let ok = lib_toml("recipe", &["linux-x86_64"], &["builder", "engine"]);
        let parsed = parse_lib_manifest("recipe", Some(&ok)).unwrap();
        assert_eq!(parsed.name, "recipe");
        assert_eq!(parsed.platforms, ["linux-x86_64"]);
        assert_eq!(parsed.users, ["builder", "engine"]);

        let empty_users = lib_toml("recipe", &["linux-x86_64"], &[]);
        assert!(
            parse_lib_manifest("recipe", Some(&empty_users))
                .unwrap()
                .users
                .is_empty()
        );

        for (dir, text, why) in [
            ("recipe", None, "missing"),
            ("recipe", Some("name ="), "valid TOML"),
            (
                "recipe",
                Some("name='recipe'\njob=''\nplatforms=['linux-x86_64']\nusers=[]\n"),
                "file.lib.v1",
            ),
            (
                "recipe",
                Some("name='other'\njob='x'\nplatforms=['linux-x86_64']\nusers=[]\n"),
                "does not name the library recipe",
            ),
            (
                "kit",
                Some("name='kit'\njob='x'\nplatforms=['linux-x86_64']\nusers=[]\n"),
                "does not name the library kit",
            ),
            (
                "recipe",
                Some("name='recipe'\njob='x'\nplatforms=[]\nusers=[]\n"),
                "names no platforms",
            ),
            (
                "recipe",
                Some("name='recipe'\njob='x'\nplatforms=['linux-x86_64']\nusers=['recipe']\n"),
                "lists itself",
            ),
            (
                "recipe",
                Some("name='recipe'\njob='x'\nplatforms=['linux-x86_64']\nusers=['kit']\n"),
                "reserved target kit",
            ),
            (
                "recipe",
                Some(
                    "name='recipe'\njob='x'\nplatforms=['linux-x86_64']\nusers=['builder','builder']\n",
                ),
                "twice",
            ),
            (
                "recipe",
                Some("name='recipe'\njob='x'\nplatforms=['linux']\nusers=[]\n"),
                "file.lib.v1",
            ),
            (
                "recipe",
                Some(
                    "name='recipe'\njob='x'\nplatforms=['linux-x86_64']\nusers=['units/builder']\n",
                ),
                "file.lib.v1",
            ),
        ] {
            let e = parse_lib_manifest(dir, text).unwrap_err();
            assert!(e.to_string().contains(why), "{dir} {text:?}: {e}");
        }
    }

    #[test]
    fn transitive_users_follow_libraries_to_the_end_and_reject_cycles() {
        let g = graph(&[
            ("recipe", &["checks", "engine"]),
            ("capcall", &["roles", "engine"]),
            ("engine", &["builder", "tester"]),
        ]);
        g.check_cycles().unwrap();
        let set = |names: &[&str]| {
            names
                .iter()
                .map(|s| (*s).to_owned())
                .collect::<BTreeSet<_>>()
        };
        assert_eq!(
            g.transitive_users("recipe"),
            set(&["builder", "checks", "engine", "tester"])
        );
        assert_eq!(
            g.transitive_users("capcall"),
            set(&["builder", "engine", "roles", "tester"])
        );
        assert_eq!(g.transitive_users("engine"), set(&["builder", "tester"]));

        // Diamond DAG is acyclic.
        let diamond = graph(&[
            ("a", &["b", "c"]),
            ("b", &["d"]),
            ("c", &["d"]),
            ("d", &["unit-x"]),
        ]);
        diamond.check_cycles().unwrap();
        assert_eq!(
            diamond.transitive_users("a"),
            set(&["b", "c", "d", "unit-x"])
        );

        // Direct and indirect cycles are refused.
        let two = graph(&[("a", &["b"]), ("b", &["a"])]);
        let e = two.check_cycles().unwrap_err();
        assert!(e.to_string().contains("circle"), "{e}");
        let three = graph(&[("a", &["b"]), ("b", &["c"]), ("c", &["a"])]);
        let e = three.check_cycles().unwrap_err();
        assert!(e.to_string().contains("circle"), "{e}");
    }

    #[test]
    fn unit_and_library_cannot_share_a_name() {
        let g = graph(&[("recipe", &["builder"])]);
        g.check_no_unit_collision(&BTreeSet::from(["builder".into()]))
            .unwrap();
        let e = g
            .check_no_unit_collision(&BTreeSet::from(["builder".into(), "recipe".into()]))
            .unwrap_err();
        assert!(e.to_string().contains("recipe"), "{e}");
    }

    #[test]
    fn user_list_exception_permits_only_adding_or_removing_own_name() {
        let before = lib_toml("recipe", &["linux-x86_64"], &["tester"]);
        let added = lib_toml("recipe", &["linux-x86_64"], &["builder", "tester"]);
        let removed = lib_toml("recipe", &["linux-x86_64"], &[]);
        only_own_user_change("builder", "recipe", Some(&before), Some(&added)).unwrap();
        only_own_user_change("builder", "recipe", Some(&added), Some(&before)).unwrap();
        only_own_user_change("tester", "recipe", Some(&before), Some(&removed)).unwrap();

        // Library user adding or removing its own name works identically.
        let lib_added = lib_toml("recipe", &["linux-x86_64"], &["engine", "tester"]);
        only_own_user_change("engine", "recipe", Some(&before), Some(&lib_added)).unwrap();
        only_own_user_change("engine", "recipe", Some(&lib_added), Some(&before)).unwrap();

        // Refused cases: no change, other user changed, job/platform changed, create/delete.
        let other_added = lib_toml("recipe", &["linux-x86_64"], &["tester", "roles"]);
        let both_changed = lib_toml("recipe", &["linux-x86_64"], &["builder"]);
        let job_changed = added.replace("Shared recipe.", "Changed job.");
        let plat_changed = lib_toml(
            "recipe",
            &["linux-x86_64", "macos-arm64"],
            &["builder", "tester"],
        );
        for (b, a) in [
            (None, Some(added.as_str())),
            (Some(before.as_str()), None),
            (Some(before.as_str()), Some(before.as_str())),
            (Some(before.as_str()), Some(other_added.as_str())),
            (Some(before.as_str()), Some(both_changed.as_str())),
            (Some(before.as_str()), Some(job_changed.as_str())),
            (Some(before.as_str()), Some(plat_changed.as_str())),
        ] {
            let e = only_own_user_change("builder", "recipe", b, a).unwrap_err();
            assert!(
                e.downcast_ref::<crate::standing::Unmet>()
                    .is_some_and(crate::standing::Unmet::is_end),
                "{e}"
            );
        }
    }

    #[test]
    fn invalid_and_newline_lib_dir_names_fail_as_unmet() {
        for good in ["a", "recipe", "cap-call-2", &"a".repeat(32)] {
            valid_lib_dir(good).unwrap();
        }
        for bad in [
            "",
            "a\nb",
            "Bad",
            "1lib",
            "a_b",
            "kit",
            "contracts",
            "repository",
            &"a".repeat(33),
        ] {
            let e = valid_lib_dir(bad).unwrap_err();
            let unmet = e
                .downcast_ref::<crate::standing::Unmet>()
                .expect("fails(1, ...) unmet");
            assert!(!unmet.is_end(), "{bad:?}: {e}");
        }
    }
}
