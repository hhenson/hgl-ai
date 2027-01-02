//! The pack of `kit` and of `contracts` (hgl-ai#2689): the kit's test programs, what they
//! read, and the `tests.toml` of the reviewed plan (kit/README.md, "Tests from a pack").
use crate::{Recipe, build::Platform};
use anyhow::{Result, ensure};
use std::collections::BTreeSet;

/// What the programs read, at its path in the repository. They refuse a pack in which a
/// file of it is missing, changed or extra.
pub(super) const DATA: [&str; 3] = [
    "contracts",
    "kit/tests/fixtures",
    "kit/tests/sample_unit/unit.toml",
];

/// Refuse a tree that lacks some of [`DATA`], or that has a link there: a link could lead
/// out of what is packed.
pub(super) fn check_data(list: &str) -> Result<()> {
    let entries: Vec<_> = list.lines().filter_map(|l| l.split_once('\t')).collect();
    for data in DATA {
        let below = |path: &str| {
            path.strip_prefix(data)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        };
        ensure!(
            entries.iter().any(|(_, path)| below(path)),
            "the tree has no {data}, which the tests read"
        );
    }
    for (info, path) in entries {
        ensure!(
            info.starts_with("100"),
            "{path} is a link or a submodule, and the tests read it"
        );
    }
    Ok(())
}

/// Hold the packed programs to the reviewed `tests.toml`: it runs each one, and each one
/// that it runs is there. So no suite is left out unsaid.
pub(super) fn check_suites(
    tests: &str,
    (platform, arch): (Platform, &str),
    packed: &BTreeSet<String>,
) -> Result<()> {
    let recipe = Recipe::test_plan(tests)?;
    let run: BTreeSet<String> = recipe
        .steps
        .iter()
        .filter(|s| s.applies(platform) && s.on_arch(Some(arch)))
        .flat_map(|s| {
            let run = s.run_for(platform).unwrap_or_default();
            run.split(|c: char| !(c.is_ascii_alphanumeric() || "_-./".contains(c)))
                .map(|word| hgl_ai_kit::command_path::resolve(&s.cwd, word))
        })
        .filter(|path| path.starts_with("tests/"))
        .collect();
    let made: BTreeSet<String> = packed
        .iter()
        .filter_map(|name| name.strip_prefix("artifacts/pack/"))
        .filter(|name| name.starts_with("tests/") || name.starts_with("variants/"))
        .map(str::to_owned)
        .collect();
    ensure!(!run.is_empty(), "the reviewed tests.toml runs no program");
    if let Some(missing) = run.difference(&made).next() {
        anyhow::bail!("the reviewed tests.toml runs {missing}, which the build did not make");
    }
    if let Some(more) = made.difference(&run).next() {
        anyhow::bail!(
            "no step of the reviewed tests.toml runs {more}: land its step in \
             units/builder/plans first"
        );
    }
    Ok(())
}

// Same path grammar as the tester's packed_command, including cd operands.
fn relative(path: &str) -> bool {
    use std::path::{Component, Path};
    !path.is_empty()
        && (path.contains('/') || !path.starts_with('-'))
        && Path::new(path)
            .components()
            .all(|part| matches!(part, Component::Normal(_) | Component::CurDir))
}

/// Check entry points against compiler outputs before including tracked
/// fixtures. Ordinary units can compile extra targets and test variants.
pub(super) fn verify_programs(
    tests: &str,
    (platform, arch): (Platform, &str),
    packed: &BTreeSet<String>,
    unit: &str,
    dir: &str,
    archived: &[&str],
) -> Result<()> {
    let recipe = Recipe::test_plan(tests)?;
    let mut unpacked = false;
    let mut any = false;
    for step in recipe
        .steps
        .iter()
        .filter(|s| s.applies(platform) && s.on_arch(Some(arch)))
    {
        let mut suite = false;
        let script = step.run_for(platform).unwrap_or_default();
        let words = shlex::split(script).ok_or_else(|| anyhow::anyhow!("invalid test command"))?;
        let mut cwd = step.cwd.clone();
        for args in words.split(|word| word == "&&") {
            suite = false;
            let Some(first) = args.first() else {
                anyhow::bail!("empty test command")
            };
            let resolve = |path: &str| hgl_ai_kit::command_path::resolve(&cwd, path);
            match args {
                [_, flags, path]
                    if first == "tar"
                        && flags == "-xf"
                        && !archived.is_empty()
                        && path.starts_with("artifacts/")
                        && relative(path)
                        && resolve(path) == format!("artifacts/compile/{unit}-tests.tar") =>
                {
                    unpacked = true;
                }
                [_, dir] if first == "cd" && relative(dir) => cwd = resolve(dir),
                _ => {
                    // Check before resolving. The tester never opens an absolute
                    // path or one containing a parent component.
                    ensure!(
                        first.contains('/') && relative(first),
                        "invalid test program {first}"
                    );
                    let path = resolve(first);
                    let made = if let Some(name) = path.strip_prefix(&format!("{dir}/tests/")) {
                        unpacked && archived.contains(&name)
                    } else {
                        path.starts_with("tests/")
                            && packed.contains(&format!("artifacts/pack/{path}"))
                    };
                    ensure!(made, "missing compiled test program {path}");
                    suite = true;
                }
            }
        }
        ensure!(suite, "no program for {}", step.name);
        any = true;
    }
    ensure!(any, "no applicable test suite");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree(paths: &[(&str, &str)]) -> String {
        let row = |(mode, path): &(&str, &str)| format!("{mode} blob a\t{path}\n");
        paths.iter().map(row).collect()
    }

    #[test]
    fn a_tree_without_all_the_data_or_with_a_link_in_it_is_refused() {
        let whole = [
            ("100644", "contracts/demo/a.json"),
            ("100644", "kit/tests/fixtures/b.json"),
            ("100644", "kit/tests/sample_unit/unit.toml"),
        ];
        check_data(&tree(&whole)).unwrap();
        for (i, data) in DATA.iter().enumerate() {
            let mut less = whole.to_vec();
            less.remove(i);
            // One of a similar name does not stand in for it.
            let similar = format!("{data}-old/a.json");
            less.push(("100644", &similar));
            let why = check_data(&tree(&less)).unwrap_err().to_string();
            assert_eq!(why, format!("the tree has no {data}, which the tests read"));
        }
        for mode in ["120000", "160000"] {
            let mut linked = whole.to_vec();
            linked.push((mode, "contracts/demo/link.json"));
            let why = check_data(&tree(&linked)).unwrap_err().to_string();
            assert!(why.starts_with("contracts/demo/link.json is a link"));
        }
    }

    #[test]
    fn packed_commands_use_the_testers_quoting_and_relative_paths() {
        let files = BTreeSet::from(["artifacts/pack/tests/a".to_owned()]);
        let verify = |run: &str| {
            let tests = format!("repo='demo'\n[[step]]\nname='one'\nrun={run:?}\n");
            verify_programs(
                &tests,
                (Platform::Linux, "x86_64"),
                &files,
                "demo",
                "units/demo",
                &[],
            )
        };
        for valid in ["'tests/a'", "tests/a 'one && two'", "cd tests && ./a"] {
            verify(valid).unwrap();
        }
        for invalid in [
            "/tests/a",
            "../tests/a",
            "tests/../tests/a",
            "tests/a &&",
            "'tests/a",
            "cd .. && tests/a",
        ] {
            assert!(verify(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn a_manifest_or_a_partial_set_of_outputs_cannot_prove_compilation() {
        let tests = "repo='demo'\n[[step]]\nname='suite'\nrun='tests/a && tests/b'\n";
        let on = (Platform::Linux, "x86_64");
        let mut files = BTreeSet::new();
        for name in ["a", "b"] {
            assert!(verify_programs(tests, on, &files, "demo", "units/demo", &[]).is_err());
            files.insert(format!("artifacts/pack/tests/{name}"));
        }
        verify_programs(tests, on, &files, "demo", "units/demo", &[]).unwrap();
    }

    #[test]
    fn archived_library_test_programs_verify_under_libs() {
        let tests = "repo='hgl-ai'\nunit='recipe'\n[[step]]\nname='unit'\n\
            run='tar -xf artifacts/compile/recipe-tests.tar && libs/recipe/tests/unit'\n";
        let on = (Platform::Linux, "x86_64");
        let empty = BTreeSet::new();
        verify_programs(tests, on, &empty, "recipe", "libs/recipe", &["unit"]).unwrap();
        assert!(verify_programs(tests, on, &empty, "recipe", "units/recipe", &["unit"]).is_err());
    }

    #[test]
    fn the_programs_are_those_that_the_reviewed_tests_run() {
        let check = |steps: &[(&str, &str)], made: &[&str]| {
            let steps = steps.iter().enumerate();
            let steps = steps
                .map(|(i, (run, more))| format!("[[step]]\nname='s{i}'\nrun='{run}'\n{more}\n"));
            let text = steps.fold("repo='hgl-ai'\nunit='kit'\n".to_owned(), |t, s| t + &s);
            let made = made.iter().map(|m| format!("artifacts/pack/{m}")).collect();
            check_suites(&text, (Platform::Linux, "x86_64"), &made).map_err(|e| e.to_string())
        };
        let two = [("tests/a", ""), ("X=1 ./tests/b --skip c", "")];
        check(&two, &["tests/a", "tests/b", "bin/tool"]).unwrap();
        for (made, name) in [
            (&["tests/a"][..], "tests/b"),
            (&[], "tests/a"),
            (&["tests/a", "tests/b", "tests/c"], "tests/c"),
            // Two targets of one name, and a second build of one.
            (&["tests/a", "tests/a.lib", "tests/b"], "tests/a.lib"),
            (
                &["tests/a", "tests/b", "variants/1/tests/a.test"],
                "variants/1/tests/a.test",
            ),
        ] {
            let why = check(&two, made).unwrap_err();
            assert!(why.contains(&format!("runs {name}")), "{why}");
        }
        let inside = [("tests/a", ""), ("./b", "cwd='tests'")];
        check(&inside, &["tests/a", "tests/b"]).unwrap();
        check(&[("../tests/a", "cwd='sub'")], &["tests/a"]).unwrap();
        assert!(check(&[("tests/a", "cwd='kit'")], &["tests/a"]).is_err());
        // A step of another platform runs nothing here.
        let other = [("tests/a", ""), ("tests/b", "platforms=['macos']")];
        assert!(check(&other, &["tests/a", "tests/b"]).is_err());
        check(&other, &["tests/a"]).unwrap();
        assert!(check(&[("true", "")], &[]).is_err());
    }
}
