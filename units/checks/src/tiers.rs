//! Keep the normal pack, plan and default Rust harnesses separate from integration.
use crate::{
    finding::{Finding, Report},
    recipe::{Recipe, StepTrigger, integration_target},
    rust_source::re,
    source::Source,
    test_code::features_from,
    test_time::integration_sites,
    units::platform,
};
use anyhow::Result;
use std::collections::{BTreeMap, BTreeSet};

const EXCEPTIONS: &str = "ci/v3-tier-exceptions.tsv";

fn mentions_program(run: &str) -> bool {
    run.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
        .any(integration_target)
}

/// The words of one shell line without their quotes. Operators only separate words, and
/// expansions stay as they are written.
fn shell_words(line: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut quote: Option<char> = None;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(open), c) if open == c => quote = None,
            (None, '"' | '\'') => {
                quote = Some(c);
                word.get_or_insert_default();
            }
            (None | Some('"'), '\\') => {
                let escaped =
                    chars.next_if(|n| quote.is_none() || matches!(n, '"' | '\\' | '$' | '`'));
                word.get_or_insert_default().push(escaped.unwrap_or(c));
            }
            (None, c)
                if c.is_whitespace() || matches!(c, ';' | '|' | '&' | '(' | ')' | '<' | '>') =>
            {
                words.extend(word.take());
            }
            _ => word.get_or_insert_default().push(c),
        }
    }
    words.extend(word);
    words
}

fn selects_integration(line: &str, aliases: &BTreeSet<String>) -> bool {
    let refused = |value: &str| {
        value.contains(['$', '`', '\\'])
            || value
                .split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-')))
                .any(|f| f == "integration" || aliases.contains(f))
    };
    let words = shell_words(line);
    words.iter().enumerate().any(|(at, word)| {
        if word.contains("--all-features") {
            return true;
        }
        let option = word
            .split_once("--features")
            .or_else(|| word.split_once("-F"))
            .filter(|(before, value)| {
                !before.contains(char::is_whitespace) && !value.starts_with(char::is_whitespace)
            });
        match option {
            Some((_, "")) => words.get(at + 1).is_some_and(|value| refused(value)),
            Some((_, value)) => refused(value),
            // A quoted command, as in `sh -c "cargo test --features full"`. It has lost its
            // quotes here, so it is shorter than the line and the recursion ends.
            None => word.contains(char::is_whitespace) && selects_integration(word, aliases),
        }
    })
}

fn opts_in(pack: &str, aliases: &BTreeSet<String>) -> bool {
    let script = pack.replace("\\\n", " ");
    script
        .lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .any(|l| mentions_program(l) || selects_integration(l, aliases))
}

type Env = BTreeMap<String, String>;

// Match the runner's recipe-then-step expansion. Leave unknown references
// visible so a dynamic feature argument fails closed.
fn expand(text: &str, env: &Env) -> String {
    re!(r"\$([a-zA-Z0-9_]+)|\$\{([a-zA-Z0-9_]+)\}")
        .replace_all(text, |m: &regex::Captures<'_>| {
            let (_, [name]) = m.extract();
            env.get(name).cloned().unwrap_or_else(|| m[0].to_owned())
        })
        .into_owned()
}

fn environment(plan: &toml::Table, step: &toml::Value) -> Env {
    let mut env = Env::new();
    for scope in [plan.get("env"), step.get("env")].into_iter().flatten() {
        if let Some(bindings) = scope.as_table() {
            for (name, value) in bindings {
                if let Some(value) = value.as_str() {
                    env.insert(name.clone(), expand(value, &env));
                }
            }
        }
    }
    env
}

// A shell assignment can replace an inherited value. If its value is
// needed for feature selection we can no longer prove the selector safe.
fn inherited(script: &str, mut env: Env) -> Env {
    for binding in re!(r"(?:^|[\s;&|])([A-Za-z_]\w*)\+?=").captures_iter(script) {
        env.remove(&binding[1]);
    }
    env
}

// Only accept a direct Cargo invocation. Install first prepares the pack
// exercised by its tests. A printed command or shell fallback proves nothing.
fn selects(run: &str, names: &BTreeSet<String>, pack: bool) -> bool {
    let run = if pack {
        run.strip_prefix("sh pack.sh && ").unwrap_or(run)
    } else {
        run
    };
    if run.contains(['\r', '\n']) {
        return false;
    }
    let mut words = run.split([' ', '\t']).filter(|word| !word.is_empty());
    if words.next() != Some("cargo") || words.next() != Some("test") {
        return false;
    }
    let mut selected = BTreeSet::new();
    let mut feature = false;
    let mut no_run = false;
    while let Some(word) = words.next() {
        match word {
            "--features" if words.next() == Some("integration") => feature = true,
            "--no-run" => no_run = true,
            "--test" => {
                let Some(name) = words.next() else {
                    return false;
                };
                if !integration_target(name) {
                    return false;
                }
                selected.insert(name.to_owned());
            }
            "--locked" | "--message-format=json" | "--no-fail-fast" => {}
            _ => return false,
        }
    }
    &selected == names && feature && no_run == pack
}

pub(crate) fn check(head: &dyn Source, paths: &[String], out: &mut Report) -> Result<()> {
    let mut exceptions = BTreeSet::new();
    for (n, line) in head
        .read(EXCEPTIONS)?
        .unwrap_or_default()
        .lines()
        .enumerate()
    {
        if line.starts_with('#') || line.is_empty() {
            continue;
        }
        let fields: Vec<_> = line.split('\t').map(str::trim).collect();
        if fields.len() != 3
            || fields.iter().any(|s| s.is_empty())
            || !exceptions.insert((fields[0].to_owned(), fields[1].to_owned()))
        {
            out.push(
                Finding::new("tests", EXCEPTIONS, "expected unique path, line and reason")
                    .at(n + 1),
            );
        }
    }
    let mut used = BTreeSet::new();
    let mut files = BTreeMap::new();
    let mut manifests = BTreeMap::new();
    let mut aliases = BTreeMap::new();
    for path in paths {
        let Some(root) = path.strip_suffix("/Cargo.toml") else {
            continue;
        };
        let is_pkg = root
            .strip_prefix("units/")
            .or_else(|| root.strip_prefix("libs/"))
            .is_some_and(|name| !name.contains('/'));
        if !is_pkg {
            continue;
        }
        let Some(raw) = head.read(path)? else {
            continue;
        };
        if let Ok(table) = raw.parse::<toml::Table>() {
            let names: BTreeSet<_> = table
                .get("features")
                .and_then(|t| t.as_table())
                .into_iter()
                .flat_map(|t| t.keys())
                .filter(|key| features_from(&table, key).contains("integration"))
                .cloned()
                .collect();
            aliases.insert(root, names);
        }
        manifests.insert(root.to_owned(), raw);
    }
    let empty = BTreeSet::new();
    let mut packs = Vec::new();
    let mut callers: BTreeMap<String, Vec<Env>> = BTreeMap::new();
    for path in paths {
        let (pkg_root, rel) = match path.as_str() {
            "tests.toml" | "recipe.toml" | "pack.sh" => ("repository".to_owned(), path.as_str()),
            _ => {
                let Some((kind, rest)) = path.split_once('/') else {
                    continue;
                };
                if !matches!(kind, "units" | "libs") {
                    continue;
                }
                let Some((name, rel)) = rest.split_once('/') else {
                    continue;
                };
                (format!("{kind}/{name}"), rel)
            }
        };
        // Reviewed first-unit plans also supply the pack before the unit exists.
        let (pkg_root, rel) = if pkg_root.starts_with("units/")
            && let Some((target, rel)) = rel
                .strip_prefix("plans/hgl-ai/")
                .and_then(|s| s.split_once('/'))
        {
            (format!("units/{target}"), rel)
        } else {
            (pkg_root, rel)
        };
        let indirect = aliases.get(pkg_root.as_str()).unwrap_or(&empty);
        if rel.ends_with(".rs") {
            if let Some(raw) = head.read(path)? {
                files.insert(path.clone(), raw);
            }
            continue;
        }
        if !matches!(rel, "pack.sh" | "recipe.toml" | "tests.toml" | "Cargo.toml") {
            continue;
        }
        let Some(raw) = head.read(path)? else {
            continue;
        };
        if rel == "Cargo.toml" {
            let Ok(manifest) = raw.parse::<toml::Table>() else {
                continue;
            };
            if indirect.contains("default") {
                out.push(Finding::new("tests", path, "integration must be opt-in"));
            }
            let mut names = BTreeSet::new();
            for t in manifest
                .get("test")
                .and_then(|v| v.as_array())
                .into_iter()
                .flatten()
            {
                let name = t.get("name").and_then(|v| v.as_str()).unwrap_or_default();
                let src = t.get("path").and_then(|v| v.as_str()).unwrap_or_default();
                let gated = t
                    .get("required-features")
                    .and_then(|v| v.as_array())
                    .is_some_and(|v| v.iter().any(|f| f.as_str() == Some("integration")));
                if !integration_target(name) && !src.starts_with("integration/") && !gated {
                    continue;
                }
                if !integration_target(name)
                    || !src.starts_with("integration/")
                    || src.contains("..")
                    || !gated
                {
                    out.push(Finding::new(
                        "tests", path,
                        format!("{name} needs an integration name, integration/ path and required feature"),
                    ));
                }
                names.insert(name.to_owned());
            }
            if !names.is_empty() {
                let recipe = format!("{pkg_root}/integration.toml");
                let plan = head
                    .read(&recipe)?
                    .and_then(|s| Recipe::parse_integration(&s).ok());
                let descriptor_file = if pkg_root.starts_with("libs/") {
                    "lib.toml"
                } else {
                    "unit.toml"
                };
                let descriptor = head
                    .read(&format!("{pkg_root}/{descriptor_file}"))?
                    .unwrap_or_default()
                    .parse::<toml::Table>()
                    .unwrap_or_default();
                let hosts: Vec<_> = descriptor
                    .get("platforms")
                    .and_then(|v| v.as_array())
                    .into_iter()
                    .flatten()
                    .filter_map(|v| platform(v.as_str()?))
                    .collect();
                for step in ["pack", "integration"] {
                    let applicable = plan
                        .as_ref()
                        .and_then(|plan| plan.steps.iter().find(|s| s.name == step))
                        .filter(|s| {
                            s.on.as_ref()
                                .is_none_or(|ts| ts.contains(&StepTrigger::PullRequest))
                        })
                        .is_some_and(|s| {
                            !hosts.is_empty()
                                && hosts.iter().all(|&(os, arch)| {
                                    s.run_on(os, arch)
                                        .is_some_and(|run| selects(run, &names, step == "pack"))
                                })
                        });
                    if !applicable {
                        out.push(Finding::new(
                            "tests",
                            &recipe,
                            format!(
                                "{step} must select exactly {names:?} on every supported platform"
                            ),
                        ));
                    }
                }
            }
        } else if rel == "pack.sh" {
            packs.push((path, raw, indirect));
        } else if let Ok(plan) = raw.parse::<toml::Table>() {
            for step in plan
                .get("step")
                .and_then(|v| v.as_array())
                .into_iter()
                .flatten()
            {
                let env = environment(&plan, step);
                let mut invalid_env = false;
                for (key, _) in env.iter().filter(|(_, v)| opts_in(v, indirect)) {
                    invalid_env = true;
                    out.push(Finding::new(
                        "tests",
                        path,
                        format!("integration in normal step environment variable {key}"),
                    ));
                }
                let Some(run) = step.get("run") else { continue };
                let commands: Vec<_> = match run.as_table() {
                    Some(by_os) => by_os.values().filter_map(|v| v.as_str()).collect(),
                    None => run.as_str().into_iter().collect(),
                };
                for command in commands {
                    let env = inherited(command, env.clone());
                    let run = expand(command, &env);
                    if run.contains("pack.sh") {
                        let pack = path.strip_suffix(rel).unwrap().to_owned() + "pack.sh";
                        callers.entry(pack).or_default().push(env);
                    }
                    let kit_program = pkg_root == "units/kit"
                        && matches!(
                            run.as_str(),
                            "tests/command_main" | "tests/nats" | "tests/proc"
                        );
                    let restricted = kit_program || opts_in(&run, indirect);
                    let entry = (path.clone(), command.to_owned());
                    if restricted && exceptions.contains(&entry) {
                        used.insert(entry.clone());
                    }
                    if restricted && !invalid_env && !used.contains(&entry) {
                        out.push(Finding::new(
                            "tests",
                            path,
                            "normal step names an integration program or feature",
                        ));
                    }
                }
            }
        }
    }
    for (path, script, indirect) in packs {
        let restricted = match callers.get(path) {
            Some(envs) => envs
                .iter()
                .any(|env| opts_in(&expand(&script, &inherited(&script, env.clone())), indirect)),
            None => opts_in(&script, indirect),
        };
        if restricted {
            out.push(Finding::new(
                "tests",
                path,
                "integration or unresolved features in normal pack",
            ));
        }
    }
    for (path, lines) in integration_sites(&files, &manifests) {
        for n in lines {
            let line = files[&path].lines().nth(n - 1).unwrap().trim().to_owned();
            let entry = (path.clone(), line);
            if exceptions.contains(&entry) {
                used.insert(entry);
            } else {
                out.push(
                    Finding::new(
                        "tests",
                        &path,
                        "process, server or connection in unit tests",
                    )
                    .at(n),
                );
            }
        }
    }
    for (path, line) in exceptions.difference(&used) {
        // The source and exception list land in separate areas. Allow
        // a new row to precede the source and an obsolete row to follow it.
        out.push(
            Finding::new(
                "tests",
                EXCEPTIONS,
                format!("unused exception {path} {line}"),
            )
            .advisory(),
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::Mem;

    #[test]
    fn normal_commands_cannot_opt_in() {
        for run in [
            "tests/integration_serve",
            "cd unit && tests/integration",
            "cargo build --release --features=integration",
            "cargo test -F 'integration'",
            "cargo test -Fintegration",
            "cargo test --all-features",
        ] {
            assert!(opts_in(run, &BTreeSet::new()), "{run}");
        }
        assert!(!opts_in(
            "cargo test --no-run\n# integration is separate",
            &BTreeSet::new()
        ));
    }

    #[test]
    fn feature_selectors_use_the_effective_environment_in_commands_and_packs() {
        for command in [
            r#"cargo test --features "$TIER""#,
            "cargo build -F${TIER}",
            "cargo build --features=$TIER",
        ] {
            for (base, step, refused) in [
                ("full", None, true),
                ("full", Some("safe"), false),
                ("safe", Some("full"), true),
                ("safe", Some("$UNRESOLVED"), true),
            ] {
                let env = step
                    .map(|v| format!("env = {{ TIER = '{v}' }}"))
                    .unwrap_or_default();
                assert_eq!(
                    refusals(command, base, &env),
                    [refused; 2],
                    "{command} {env}"
                );
            }
        }
    }

    #[test]
    fn quoted_and_joined_feature_selectors_are_read_as_the_shell_reads_them() {
        for (command, tier, refused) in [
            (r#"cargo test "--all-features""#, "safe", true),
            (r#"cargo test --features "safe","$TIER""#, "full", true),
            (r#"cargo test --features "safe","$TIER""#, "safe", false),
            (r#"cargo test --features "safe""#, "full", false),
            (r#"cargo test --features="safe $TIER""#, "full", true),
            (r#"cargo test --features="safe $TIER""#, "safe", false),
            (r#"cargo test "--features" "$TIER""#, "full", true),
            (r#"cargo test "--features" "$TIER""#, "safe", false),
            (r#"cargo test "-F$TIER""#, "full", true),
            (r#"cargo test "-F$TIER""#, "safe", false),
            (r#"cargo test --features "safe","$OTHER""#, "safe", true),
        ] {
            assert_eq!(
                refusals(command, tier, ""),
                [refused; 2],
                "{command} {tier}"
            );
        }
    }

    #[test]
    fn a_nested_command_keeps_its_own_words() {
        let aliases = BTreeSet::from(["full".to_owned()]);
        for run in [
            r#"sh -c "cargo test --features full""#,
            r#"sh -c "cargo test --features \"safe\",\"full\"""#,
            r#"sh -c 'cargo test "--all-features"'"#,
            "FLAGS='--features safe,full'",
            "cargo test '--all-features'",
        ] {
            assert!(opts_in(run, &aliases), "{run}");
        }
        for run in [
            r#"sh -c "cargo test --features safe" && cp "$OUT" full"#,
            r#"sh -c "cargo test --features \"safe\"""#,
            r#"cargo test --features "safe" && echo "full""#,
        ] {
            assert!(!opts_in(run, &aliases), "{run}");
        }
    }

    /// Whether `command` is refused in a normal recipe, and in the pack that one calls.
    fn refusals(command: &str, tier: &str, step_env: &str) -> [bool; 2] {
        [(command, "true"), ("sh pack.sh", command)].map(|(run, pack)| {
            let recipe =
                format!("env = {{ TIER = '{tier}' }}\n[[step]]\nrun = '{run}'\n{step_env}");
            let tree = Mem::new([
                (
                    "units/a/Cargo.toml",
                    "[features]\nfull=['integration']\nintegration=[]\nsafe=[]",
                ),
                ("units/a/recipe.toml", &recipe),
                ("units/a/pack.sh", pack),
            ]);
            let mut out = Report::new("units");
            check(&tree, &tree.paths().unwrap(), &mut out).unwrap();
            !out.findings().is_empty()
        })
    }

    #[test]
    fn http_calls_include_imports_and_client_sends_but_not_maps() {
        let tree = Mem::new([(
            "units/a/tests/http.rs",
            r#"
            use reqwest::{get, Client as Http};
            use reqwest::get as fetch;
            async fn example() {
                get(url).await;
                fetch(url).await;
                reqwest::Client::new().get(url).send().await;
                let http = Http::new();
                let request = http.post(url);
                request.send().await;
                map.get(url);
                tx.send(value);
            }
        "#,
        )]);
        let mut out = Report::new("units");
        check(&tree, &tree.paths().unwrap(), &mut out).unwrap();
        let lines: Vec<_> = out.findings().iter().filter_map(|f| f.line).collect();
        assert_eq!(lines, [5, 6, 7, 10]);
    }

    #[test]
    fn the_command_must_run_the_selected_tests_and_propagate_failure() {
        let names = BTreeSet::from(["integration_live".to_owned()]);
        let run = "cargo test --features integration --test integration_live";
        for pack in [true, false] {
            let cmd = if pack {
                format!("{run} --no-run")
            } else {
                run.to_owned()
            };
            assert!(selects(&cmd, &names, pack));
            assert!(!selects(&format!("echo {cmd}"), &names, pack));
            assert!(!selects(&format!("{cmd} || true"), &names, pack));
            assert!(!selects(&format!("{cmd} -- --list"), &names, pack));
        }
    }

    #[test]
    fn staged_exceptions_are_advisory_and_unlisted_commands_still_fail() {
        let tree = Mem::new([
            (
                EXCEPTIONS,
                "units/sample/tests/a.rs\tlet old = Command::new(x);\tinspects arguments",
            ),
            (
                "units/sample/tests/a.rs",
                "fn test(){std::process::Command::new(x);}",
            ),
        ]);
        let mut out = Report::new("units");
        check(&tree, &tree.paths().unwrap(), &mut out).unwrap();
        assert_eq!(out.findings().len(), 2);
        for f in out.findings() {
            assert_eq!(f.advisory, f.file == EXCEPTIONS);
        }
    }

    #[test]
    fn integration_requires_a_named_target_and_both_recipe_steps() {
        let tree = Mem::new([
            (
                "units/sample/Cargo.toml",
                r#"
                [features]
                default = ["integration"]
                integration = []
                [[test]]
                name = "serve"
                path = "tests/serve.rs"
                required-features = ["integration"]
            "#,
            ),
            ("tests.toml", "[[step]]\nrun='tests/integration_landing'"),
        ]);
        let mut out = Report::new("units");
        check(&tree, &tree.paths().unwrap(), &mut out).unwrap();
        assert_eq!(out.findings().len(), 5, "{:?}", out.findings());
    }

    #[test]
    fn features_custom_roots_and_conditional_programs_cannot_bypass_the_guard() {
        let tree = Mem::new([
            (
                "units/sample/Cargo.toml",
                r#"
                [features]
                default = ["full"]
                full = ["extra"]
                extra = ["integration"]
                integration = []
                [[test]]
                name = "integration_live"
                path = "integration/live.rs"
                required-features = ["integration"]
                [[test]]
                name = "smoke"
                path = "smoke.rs"
            "#,
            ),
            (
                "units/sample/unit.toml",
                r#"platforms = ["linux-x86_64","macos-arm64"]"#,
            ),
            ("units/sample/pack.sh", "cargo build --features full"),
            (
                "units/sample/recipe.toml",
                r#"
                env = { PACK_FLAGS = "--features full" }
                [[step]]
                run = "cargo test $PACK_FLAGS"
                env = { EXTRA = "--all-features" }
            "#,
            ),
            (
                "units/sample/smoke.rs",
                "fn start(){std::process::Command::new(program);}",
            ),
            (
                "units/sample/tests/remote.rs",
                "fn remote(){reqwest::get(url);}",
            ),
            (
                "units/sample/integration.toml",
                r#"
                repo = "hgl-ai"
                unit = "sample"
                [[step]]
                name = "pack"
                on = ["nightly","release"]
                run = "cargo test --features integration --test integration_live --no-run"
                [[step]]
                name = "integration"
                platforms = ["linux"]
                run = "cargo test --features integration --test integration_live"
            "#,
            ),
        ]);
        let mut out = Report::new("units");
        check(&tree, &tree.paths().unwrap(), &mut out).unwrap();
        assert_eq!(out.findings().len(), 8, "{:?}", out.findings());
    }

    #[test]
    fn only_the_separate_program_starts_a_server_or_child() {
        let tree = Mem::new([
            ("units/sample/Cargo.toml", "[lib]\npath='src/root.rs'"),
            ("units/sample/src/root.rs", "include!(\"lib.rs\");"),
            ("units/sample/src/lib.rs", "#[cfg(test)] mod tests;"),
            (
                "units/sample/src/tests.rs",
                "use std::process::Command as Child;\nfn start(){Child::new(\"hgl\");}\nfn serve(){TcpListener::bind(addr);}\nfn remote(){TcpStream::connect(addr);}",
            ),
            (
                "units/sample/integration/live.rs",
                "fn serve(){TcpListener::bind(addr);}",
            ),
            (
                "units/sample/tests.toml",
                "[[step]]\nrun='tests/integration_live'",
            ),
            ("units/sample/pack.sh", "cargo build --features integration"),
        ]);
        let mut out = Report::new("units");
        check(&tree, &tree.paths().unwrap(), &mut out).unwrap();
        assert_eq!(out.findings().len(), 5, "{:?}", out.findings());
    }

    #[test]
    fn libraries_enforce_the_same_tier_separation_as_units() {
        let tree = Mem::new([
            (
                "libs/recipe/lib.toml",
                "name='recipe'\njob='x'\nplatforms=['linux-x86_64']\nusers=[]\n",
            ),
            (
                "libs/recipe/Cargo.toml",
                "[features]\ndefault=['integration']\nintegration=[]\n\
                 [[test]]\nname='integration_live'\npath='integration/live.rs'\nrequired-features=['integration']\n",
            ),
            (
                "libs/recipe/src/lib.rs",
                "#[cfg(test)]\nmod tests {\n    #[test]\n    fn spawn() { std::process::Command::new(\"ls\"); }\n}\n",
            ),
            (
                "libs/recipe/recipe.toml",
                "[[step]]\nrun='cargo test --all-features'\n",
            ),
            ("libs/recipe/pack.sh", "cargo build --features integration"),
        ]);
        let mut out = Report::new("units");
        check(&tree, &tree.paths().unwrap(), &mut out).unwrap();
        let files: Vec<_> = out
            .findings()
            .iter()
            .map(|f| (f.rule, f.file.as_str()))
            .collect();
        assert!(
            files.contains(&("tests", "libs/recipe/Cargo.toml")),
            "{files:?}"
        );
        assert!(
            files.contains(&("tests", "libs/recipe/integration.toml")),
            "{files:?}"
        );
        assert!(
            files.contains(&("tests", "libs/recipe/src/lib.rs")),
            "{files:?}"
        );
        assert!(
            files.contains(&("tests", "libs/recipe/recipe.toml")),
            "{files:?}"
        );
        assert!(
            files.contains(&("tests", "libs/recipe/pack.sh")),
            "{files:?}"
        );
    }
}
