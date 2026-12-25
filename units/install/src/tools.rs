//! The tools that the test steps need and the services' `PATH` does not have
//! (#3648). The tester would end such a step as not run, in the middle of a task.
use crate::{
    client::{Host, Settings},
    sys::{Cmd, System},
};
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::Check;
use serde::Deserialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    env::consts::{ARCH, OS},
    io::ErrorKind,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

const NAME: &str = "test tools";
/// Where a host's owner often puts a tool. No launcher looks there.
const OWNERS: &str = "/usr/local/bin";

/// The part of `file.tester.tests.v1` that counts here.
#[derive(Deserialize)]
struct Tests {
    #[serde(default)]
    step: Vec<Step>,
}
#[derive(Deserialize)]
struct Step {
    name: String,
    platforms: Option<Vec<String>>,
    arch: Option<Vec<String>>,
    #[serde(default)]
    needs: Vec<String>,
}

impl Step {
    fn runs_here(&self) -> bool {
        let here = |names: &Option<Vec<String>>, this: &str| {
            names.as_ref().is_none_or(|n| n.iter().any(|n| n == this))
        };
        here(&self.platforms, OS) && here(&self.arch, ARCH)
    }
}

/// Each tool, with the steps that need it.
type Needs = BTreeMap<String, BTreeSet<String>>;

/// Add what the test steps on `main` of the bare clone `clone` need, as the tree's shared
/// clone last fetched it.
fn read(sys: &dyn System, clone: &Path, main: &str, repo: &str, needs: &mut Needs) -> Result<()> {
    let main = &format!("refs/remotes/origin/{main}");
    let git = |args: &[&str]| -> Result<String> {
        let clone = clone.to_str().context("bad path")?;
        let cmd = Cmd::new("git").args(["--git-dir", clone]);
        let out = sys.run(&cmd.args(args.iter().copied()).bounded_output(16 << 20))?;
        ensure!(out.ok(), "cannot read {main}");
        Ok(out.stdout)
    };
    let files = git(&["ls-tree", "-r", "--name-only", main, "tests.toml", "units/"])?;
    for file in files.lines() {
        let unit = match file.strip_suffix("tests.toml") {
            Some("") => "repository",
            Some(dir) => match dir.strip_prefix("units/").and_then(|d| d.strip_suffix('/')) {
                Some(unit) if !unit.contains('/') => unit,
                _ => continue,
            },
            None => continue,
        };
        let text = git(&["show", &format!("{main}:{file}")])?;
        let tests: Tests =
            toml::from_str(&text).map_err(|_| anyhow::anyhow!("{file} is not valid"))?;
        for step in tests.step.iter().filter(|s| s.runs_here()) {
            for tool in step.needs.iter().filter_map(|n| n.strip_prefix("tool:")) {
                let by = format!("{repo} {unit} {}", step.name);
                needs.entry(tool.to_owned()).or_default().insert(by);
            }
        }
    }
    Ok(())
}

/// As the tester looks for a tool.
pub(crate) fn has(dir: &Path, tool: &str) -> bool {
    let found = dir.join(tool).metadata();
    found.is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

fn rows(needs: &Needs, path: &str, owners: &Path, link: &Path) -> Vec<Check> {
    let dirs: Vec<_> = std::env::split_paths(path).collect();
    let mut out = vec![];
    for (tool, steps) in needs {
        if dirs.iter().any(|dir| has(dir, tool)) {
            continue;
        }
        let (at, link) = (owners.display(), link.display());
        let (place, fix) = if has(owners, tool) {
            ("only in", format!("link {at}/{tool} in {link}"))
        } else {
            ("nor in", format!("install it, or link it in {link}"))
        };
        let steps: Vec<_> = steps.iter().map(String::as_str).collect();
        out.push(Check::fail(
            NAME,
            format!(
                "{tool} is not on the services' PATH, {place} {at}. Needed by {}",
                steps.join(", ")
            ),
            fix,
        ));
    }
    if out.is_empty() && !needs.is_empty() {
        let all: Vec<_> = needs.keys().map(String::as_str).collect();
        let all = all.join(", ");
        out.push(Check::ok(NAME, format!("on the services' PATH: {all}")));
    }
    out
}

fn clones(work: &Path) -> std::io::Result<Vec<PathBuf>> {
    let dir = match work.join("clones").read_dir() {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(vec![]),
        dir => dir?,
    };
    let mut all = dir
        .map(|entry| Ok(entry?.path()))
        .collect::<std::io::Result<Vec<_>>>()?;
    all.retain(|path| path.join("HEAD").is_file());
    all.sort();
    Ok(all)
}

pub fn checks(sys: &dyn System, host: &Host, s: &Settings) -> Vec<Check> {
    if !s.program.contains_key("tester") {
        return vec![];
    }
    let work = host.tables.get("tree").and_then(|t| t.get("work_root"));
    let work = Path::new(work.and_then(|v| v.as_str()).unwrap_or_default());
    let link = host.home.join(".local/bin");
    let path = host.service_path();
    // Only the adaptor's settings name it. Without them here it has its default.
    let adaptor = crate::doctor::adaptor(host).unwrap_or_default();
    let main = crate::doctor::main_branch(&adaptor);
    found(sys, work, main, &path, Path::new(OWNERS), &link)
}

fn found(
    sys: &dyn System,
    work: &Path,
    main: &str,
    path: &str,
    owners: &Path,
    link: &Path,
) -> Vec<Check> {
    let unknown = |why: String| Check::warn(NAME, why, "run doctor again after the first task");
    let clones = match clones(work) {
        Ok(clones) if clones.is_empty() => {
            return vec![unknown("not known, no repository is cloned yet".into())];
        }
        Ok(clones) => clones,
        Err(e) => return vec![unknown(format!("not known, cannot read the clones: {e}"))],
    };
    let (mut needs, mut out) = (Needs::new(), vec![]);
    for clone in clones {
        let repo = clone.file_name().unwrap_or_default().to_string_lossy();
        if let Err(e) = read(sys, &clone, main, &repo, &mut needs) {
            out.push(unknown(format!("not known for {repo}: {e:#}")));
        }
    }
    out.extend(rows(&needs, path, owners, link));
    if out.is_empty() {
        out.push(Check::ok(NAME, "no test step needs one"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::Output;
    use hgl_ai_kit::{Level, testing::hub_process::OwnedDir};
    use std::fs;

    /// `git` on clones of these names, with these files on main.
    struct Git(BTreeMap<&'static str, BTreeMap<&'static str, String>>);
    impl System for Git {
        fn run(&self, cmd: &Cmd) -> std::io::Result<Output> {
            assert_eq!(
                (cmd.program.as_str(), cmd.args[0].as_str()),
                ("git", "--git-dir")
            );
            let clone = Path::new(&cmd.args[1]).file_name().unwrap();
            let Some(files) = self.0.get(clone.to_str().unwrap()) else {
                return Ok(Output::failure(128, ""));
            };
            Ok(Output::success(match cmd.args[2].as_str() {
                "ls-tree" if cmd.args[5] != "refs/remotes/origin/trunk" => panic!("{:?}", cmd.args),
                "ls-tree" => files.keys().map(|f| format!("{f}\n")).collect(),
                "show" => files[cmd.args[3]
                    .strip_prefix("refs/remotes/origin/trunk:")
                    .unwrap()]
                .clone(),
                other => panic!("{other}"),
            }))
        }
    }

    fn step(name: &str, more: &str, needs: &str) -> String {
        format!("[[step]]\nname='{name}'\nrun='x'\n{more}\nneeds=[{needs}]\n")
    }

    #[test]
    fn a_tool_that_a_test_step_needs_and_the_services_cannot_find_is_named() {
        let tmp = OwnedDir::new("tools").unwrap();
        let dir = |name: &str| {
            let path = tmp.path().join(name);
            fs::create_dir_all(&path).unwrap();
            path
        };
        let (bin, own, owners) = (dir("bin"), dir("own"), dir("owners"));
        let put = |at: PathBuf, mode: u32| {
            fs::write(&at, "").unwrap();
            fs::set_permissions(at, PermissionsExt::from_mode(mode)).unwrap();
        };
        put(bin.join("tar"), 0o755);
        put(owners.join("nats-server"), 0o755);
        put(owners.join("jq"), 0o755);
        let path = format!("{}:{}", bin.display(), own.display());
        let go = |git: &Git| found(git, tmp.path(), "trunk", &path, &owners, &own);

        // Before the first task the tree has cloned nothing.
        let rows = go(&Git([].into()));
        assert_eq!((rows.len(), rows[0].level), (1, Level::Warn));

        let other = if OS == "linux" { "macos" } else { "linux" };
        let steps = step("unit", "", "'tool:tar'")
            + &step(
                "integration",
                "",
                "'step:unit','tool:nats-server','tool:absent'",
            )
            + &step(
                "other",
                &format!("platforms=['{other}']"),
                "'tool:elsewhere'",
            )
            + &step("chip", "arch=['none']", "'tool:elsewhere'");
        let mut git = Git([
            (
                "one",
                [
                    ("tests.toml", step("landing", "", "'tool:nats-server'")),
                    ("units/a/tests.toml", steps),
                    ("units/a/tests/tests.toml", "no table".into()),
                    ("units/a/recipe.toml", "no table".into()),
                ]
                .into(),
            ),
            ("old", [].into()),
        ]
        .into());
        for name in ["one", "old"] {
            put(dir(&format!("clones/{name}")).join("HEAD"), 0o600);
        }
        dir("clones/half");
        let lines = |git: &Git| go(git).iter().map(Check::line).collect::<Vec<_>>();
        let (at, link) = (owners.display(), own.display());
        let absent = format!(
            "FAIL test tools: absent is not on the services' PATH, nor in {at}. Needed by one a \
             integration; fix: install it, or link it in {link}"
        );
        let hidden = format!(
            "FAIL test tools: nats-server is not on the services' PATH, only in {at}. Needed by \
             one a integration, one repository landing; fix: link {at}/nats-server in {link}"
        );
        assert_eq!(lines(&git), [absent.clone(), hidden]);

        // The link is enough. A file that cannot run is no tool.
        std::os::unix::fs::symlink(owners.join("nats-server"), own.join("nats-server")).unwrap();
        put(own.join("absent"), 0o644);
        assert_eq!(lines(&git), [absent]);
        put(own.join("absent"), 0o755);
        let all = "ok   test tools: on the services' PATH: absent, nats-server, tar";
        assert_eq!(lines(&git), [all]);

        // What cannot be read is no pass, and hides no other repository.
        git.0
            .get_mut("old")
            .unwrap()
            .insert("tests.toml", "step = 1".into());
        let rows = go(&git);
        assert_eq!(
            (rows.len(), rows[0].level, rows[1].level),
            (2, Level::Warn, Level::Ok)
        );
        assert!(
            rows[0].detail.contains("old: tests.toml is not valid"),
            "{rows:?}"
        );
        git.0.remove("old");
        assert!(
            go(&git)[0]
                .detail
                .contains("not known for old: cannot read")
        );
    }
}
