//! What a build home of a Mac must have before its first gate, besides what the
//! bootstrap makes (hgl-ai#4556): the tools of the units' recipes and tests, the Rust
//! that the tree names, and a login that reads the forge. Without one of them a build
//! ends as not run, and it says so one gate at a time.
use super::*;
use crate::{sys::Output, tools::has};
use hgl_ai_kit::Check;
use std::os::unix::fs::DirBuilderExt;

/// The Rust that this program's tree names (`rust-toolchain.toml`, by build.rs).
const SERIES: &str = env!("HGL_AI_RUST_SERIES");
/// The repository that this program was built from (`recipe.toml`, by build.rs).
const REPOSITORY: &str = env!("HGL_AI_REPOSITORY");
/// Tools of the staged Rust. One of another Rust on the `PATH` does not count.
const RUST: [&str; 6] = [
    "cargo",
    "rustc",
    "cargo-clippy",
    "clippy-driver",
    "cargo-fmt",
    "rustfmt",
];
/// What else the units with a Mac gate need, by their recipes and tests, and Cargo's linker.
const OTHERS: [&str; 7] = ["cc", "git", "jq", "tar", "bash", "sqlite3", "nats-server"];
/// Those that macOS has in `/usr/bin` without its command line tools too. There they only
/// ask for the tools.
const STAND_INS: [&str; 2] = ["cc", "git"];
const READ_SECONDS: u32 = 30;
/// No prompt, no settings and no key of the account.
const SSH: &str = "ssh -F none -oBatchMode=yes -oIdentitiesOnly=yes -oIdentityFile=none \
                   -oIdentityAgent=none";

/// `[build_home]` of a stage, and what is in force. A key that no stage named has its
/// default, also that of a later release.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct BuildHome {
    /// The programs that doctor and stage look for.
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<Vec<String>>,
    /// The repository that doctor asks the forge for, in the place of `{repo}`.
    #[serde(skip_serializing_if = "Option::is_none")]
    repository: Option<String>,
    /// How long that question may take.
    #[serde(skip_serializing_if = "Option::is_none")]
    read_seconds: Option<u32>,
}

impl BuildHome {
    pub(super) fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// These settings, and those of `now` for the keys that they do not name.
    pub(super) fn over(self, now: Self) -> Result<Self> {
        if let Some(tools) = &self.tools {
            let name = |tool: &String| {
                (1..=64).contains(&tool.len())
                    && !tool.starts_with(['.', '-'])
                    && tool
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b))
            };
            ensure!(
                !tools.is_empty() && tools.iter().all(name),
                "build_home.tools must be names of programs, at least one"
            );
        }
        ensure!(
            self.repository
                .as_deref()
                .is_none_or(hgl_ai_kit::hub::is_repo),
            "build_home.repository must be the name of a repository"
        );
        ensure!(
            self.read_seconds != Some(0),
            "build_home.read_seconds must be at least 1"
        );
        Ok(Self {
            tools: self.tools.or(now.tools),
            repository: self.repository.or(now.repository),
            read_seconds: self.read_seconds.or(now.read_seconds),
        })
    }

    fn tools(&self) -> Vec<&str> {
        match &self.tools {
            Some(tools) => tools.iter().map(String::as_str).collect(),
            None => RUST.into_iter().chain(OTHERS).collect(),
        }
    }
}

/// The bootstrap's audited Git directory, as the workers' launchers take it from the
/// `PATH` of its own launcher (`mac::environment`).
fn git_dir(host: &Host) -> Option<String> {
    let text = fs::read_to_string(host.home.parent()?.join("launch-builder")).ok()?;
    let path = text.lines().find_map(|l| l.strip_prefix("service_path="))?;
    let toolchain = host.home.join("toolchain/bin");
    let dir = path
        .strip_prefix(toolchain.to_str()?)?
        .strip_prefix(':')?
        .strip_suffix(SYSTEM_PATH)?
        .strip_suffix(':')?;
    let plain = |b: u8| b.is_ascii_alphanumeric() || b"_./@+-".contains(&b);
    (dir.starts_with('/')
        && dir != "/usr/bin"
        && dir.bytes().all(plain)
        && has(Path::new(dir), "git"))
    .then(|| dir.to_owned())
}

/// The `PATH` that the workers' launchers make.
fn path(host: &Host) -> String {
    let path = host.service_path();
    match git_dir(host) {
        Some(dir) => path.replacen(SYSTEM_PATH, &format!("{dir}:{SYSTEM_PATH}"), 1),
        None => path,
    }
}

/// `program` in the environment of those launchers, with `home` for the home.
fn launched(host: &Host, program: &str, home: &Path) -> Cmd {
    Cmd::new(program)
        .cwd(home)
        .env("HOME", home.display().to_string())
        .env("PATH", path(host))
        .env("CARGO_HOME", host.home.join("cargo").display().to_string())
}

/// Those of `tools` that the workers find in `system`, where that has only stand-ins.
/// They are not run: one would open a window that asks for the tools.
fn stand_ins<'a>(
    sys: &dyn System,
    tools: &[&'a str],
    dirs: &[PathBuf],
    system: &Path,
) -> Vec<&'a str> {
    let mut found = tools.to_vec();
    found.retain(|tool| {
        let used = dirs.iter().find(|dir| has(dir, tool));
        STAND_INS.contains(tool) && used.is_some_and(|dir| dir == system)
    });
    let ask = Cmd::new("/usr/bin/xcode-select")
        .arg("-p")
        .bounded_output(1 << 12);
    if !found.is_empty() && sys.run(&ask).is_ok_and(|out| out.ok()) {
        found.clear();
    }
    found
}

/// Whether each tool is where the workers look for it, and on macOS more than a stand-in.
pub(super) fn tools(sys: &dyn System, host: &Host, given: &BuildHome) -> Check {
    let system = cfg!(target_os = "macos").then(|| Path::new("/usr/bin"));
    tools_with(sys, host, given, system)
}

/// `system` is the directory that can have stand-ins.
fn tools_with(sys: &dyn System, host: &Host, given: &BuildHome, system: Option<&Path>) -> Check {
    let name = "build tools";
    let bin = host.home.join("toolchain/bin");
    let path = path(host);
    let dirs: Vec<_> = std::env::split_paths(&path).collect();
    let all = given.tools();
    let (rust, others): (Vec<&str>, Vec<&str>) =
        all.iter().copied().partition(|tool| RUST.contains(tool));
    let absent = |mut tools: Vec<&str>, dirs: &[PathBuf]| -> String {
        tools.retain(|tool| !dirs.iter().any(|dir| has(dir, tool)));
        tools.join(", ")
    };
    let rust = absent(rust, std::slice::from_ref(&bin));
    let others = absent(others, &dirs);
    let (mut why, mut fix) = (vec![], vec![]);
    if !rust.is_empty() {
        why.push(format!("no {rust} in toolchain/bin"));
        fix.push(format!("stage the whole Rust {SERIES} distribution"));
    }
    if !others.is_empty() {
        why.push(format!("no {others} on the workers' PATH"));
        let own = host.home.join(".local/bin");
        fix.push(format!("put {others} in {}", own.display()));
    }
    let idle = system.map_or(vec![], |system| stand_ins(sys, &all, &dirs, system));
    if !idle.is_empty() {
        let idle = idle.join(", ");
        why.push(format!(
            "{idle} of macOS without its command line tools (xcode-select -p)"
        ));
        fix.push("run xcode-select --install as an administrator".into());
    }
    if why.is_empty() {
        let all = all.join(", ");
        return Check::ok(name, format!("{all} (build_home.tools)"));
    }
    Check::fail(
        name,
        format!("{} (build_home.tools)", why.join(", ")),
        fix.join(", "),
    )
}

/// Whether `release` is a Rust of `series`: `1.100` takes each `1.100.N`, and no beta.
fn in_series(series: &str, release: &str) -> bool {
    release.strip_prefix(series).is_some_and(|rest| {
        rest.is_empty()
            || rest.strip_prefix('.').is_some_and(|patch| {
                !patch.is_empty() && patch.bytes().all(|b| b.is_ascii_digit() || b == b'.')
            })
    })
}

/// The release of the staged Rust, if it is one that the tree names.
fn rust(sys: &dyn System, host: &Host) -> Result<String> {
    mac::toolchain(host)?;
    let rustc = host.home.join("toolchain/bin/rustc");
    let cmd = launched(
        host,
        rustc.to_str().context("bad toolchain path")?,
        &host.home,
    );
    let out = sys.run(&cmd.arg("-vV").bounded_output(1 << 16))?;
    ensure!(out.ok(), "rustc in toolchain/bin does not run");
    let release = out.stdout.lines().find_map(|l| l.strip_prefix("release: "));
    let plain = |b: u8| b.is_ascii_alphanumeric() || b".-+".contains(&b);
    let release = release
        .filter(|r| (1..=64).contains(&r.len()) && r.bytes().all(plain))
        .context("rustc in toolchain/bin names no release")?;
    ensure!(
        in_series(SERIES, release),
        "toolchain/bin has Rust {release}, and this release was built with {SERIES}"
    );
    Ok(release.to_owned())
}

/// A configuration file with the entries of `git config --show-scope --null --list`, as
/// the builder writes it for its own Git (units/builder, `git_config`).
fn git_config(list: &str) -> Option<String> {
    let quote = |text: &str| {
        let text = text.replace('\\', r"\\").replace('"', "\\\"");
        format!("\"{}\"", text.replace('\n', r"\n"))
    };
    let mut out = String::new();
    let mut fields = list.split_terminator('\0');
    while let Some(scope) = fields.next() {
        let entry = fields.next()?;
        if !matches!(scope, "system" | "global") {
            continue;
        }
        let (key, value) = match entry.split_once('\n') {
            Some((key, value)) => (key, Some(value)),
            None => (entry, None),
        };
        let (section, rest) = key.split_once('.')?;
        // An include's entries are in the list already.
        if matches!(section, "include" | "includeif") {
            continue;
        }
        let (name, line) = match rest.rsplit_once('.') {
            Some((part, name)) => (name, format!("[{section} {}]", quote(part))),
            None => (rest, format!("[{section}]")),
        };
        let value = value.map(|v| format!(" = {}", quote(v)));
        out += &format!("{line}\n\t{name}{}\n", value.unwrap_or_default());
    }
    Some(out)
}

/// The question to the forge as the builder's Git asks it: that has the account's
/// configuration and an empty home, so no `.netrc` and no key of the real one helps. ssh
/// takes its home from the account and not from `HOME`, and gets no key by its options.
/// The configuration can hold the login. It is in the private `dir` alone, never on a
/// command line.
fn ask(sys: &dyn System, host: &Host, dir: &Path, url: &str, limit: Duration) -> Result<Output> {
    let list = launched(host, "git", &host.home)
        .args(["config", "--includes", "--show-scope", "--null", "--list"])
        .bounded_output(1 << 20);
    let list = sys.run(&list)?;
    ensure!(list.ok(), "Git does not show its configuration");
    let config = git_config(&list.stdout).context("unexpected Git configuration")?;
    let (home, file) = (dir.join("home"), dir.join("gitconfig"));
    for dir in [dir, &home] {
        fs::DirBuilder::new().mode(0o700).create(dir)?;
    }
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&file)?
        .write_all(config.as_bytes())?;
    let cmd = launched(host, "git", &home)
        .env("GIT_CONFIG_GLOBAL", file.display().to_string())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CEILING_DIRECTORIES", dir.display().to_string())
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_SSH_COMMAND", SSH)
        .args(["-c", "credential.helper=", "-c", "core.askPass="])
        .args(["ls-remote", "--", url, "HEAD"])
        .bounded_output(1 << 20)
        .time_limit(Some(limit));
    Ok(sys.run(&cmd)?)
}

/// The end of what an ask made, also of one that was cut off.
fn clear(dir: &Path) -> std::io::Result<()> {
    match fs::remove_dir_all(dir) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Whether Git reads a repository of the forge as the workers do. The builder's Git asks
/// nobody and uses no credential helper, so neither may help here. What Git says is not
/// repeated: it can hold an address or a header.
fn reads(sys: &dyn System, host: &Host, given: &BuildHome) -> Check {
    let name = "forge read";
    let url = host.tables.get("tree").and_then(|t| t.get("clone_url"));
    let Some(url) = url.and_then(|v| v.as_str()) else {
        return Check::warn(name, "not known, no [tree] is staged", "stage the workers");
    };
    let repo = given.repository.as_deref().unwrap_or(REPOSITORY);
    let seconds = given.read_seconds.unwrap_or(READ_SECONDS);
    // The host's lock is held, so nobody else uses it.
    let dir = host.base.join("cache/.forge-read");
    let url = url.replace("{repo}", repo);
    let time = Duration::from_secs(seconds.into());
    let answer = clear(&dir)
        .map_err(Into::into)
        .and_then(|()| ask(sys, host, &dir, &url, time));
    if clear(&dir).is_err() {
        let dir = dir.display();
        return Check::fail(
            name,
            format!("{dir} cannot be removed, and it can hold the forge's login"),
            "remove it, then run doctor again",
        );
    }
    let what = format!("{repo} (build_home.repository)");
    let limit = format!("{seconds} s (build_home.read_seconds)");
    let why = match answer {
        Ok(out) if out.ok() => {
            return Check::ok(name, format!("can read {what}, limit {limit}"));
        }
        Ok(out) if out.timed_out => format!("cannot read {what} within {limit}"),
        _ => format!("cannot read {what}"),
    };
    Check::fail(
        name,
        why,
        "give the build user's Git configuration http.<url>.extraHeader for the forge, see \
         \"The build home of a Mac\" in units/install/README.md",
    )
}

/// Doctor's rows of what the operator puts into a build home.
pub(crate) fn rows(sys: &dyn System, host: &Host, s: &Settings) -> Vec<Check> {
    let rust = match rust(sys, host) {
        Ok(release) => Check::ok(
            "toolchain",
            format!("Rust {release} of the build home, this release was built with {SERIES}"),
        ),
        Err(e) => Check::fail(
            "toolchain",
            format!("{e:#}"),
            format!(
                "put the whole Rust {SERIES} distribution in place of toolchain, see \
                 packaging/v3-macos. Then stage the builder with its fingerprint"
            ),
        ),
    };
    let given = &s.build_home;
    vec![rust, tools(sys, host, given), reads(sys, host, given)]
}

#[cfg(test)]
mod tests {
    use super::mac::home::*;
    use super::*;
    use hgl_ai_kit::Level;

    fn given(text: &str) -> Result<BuildHome> {
        toml::from_str::<BuildHome>(text)?.over(BuildHome::default())
    }

    #[test]
    fn a_stage_changes_the_keys_that_it_names_and_a_bad_one_changes_none() -> Result<()> {
        let first = BuildHome::default();
        let all = "cargo rustc cargo-clippy clippy-driver cargo-fmt rustfmt cc git jq tar bash \
                   sqlite3 nats-server";
        assert_eq!(first.tools().join(" "), all);
        let own = given("tools=['jq']")?;
        let own = toml::from_str::<BuildHome>("read_seconds=5")?.over(own)?;
        assert_eq!((own.tools(), own.read_seconds), (vec!["jq"], Some(5)));
        // Only what a stage named is kept, so the rest follows the release.
        assert_eq!(
            toml::to_string(&own)?,
            "tools = [\"jq\"]\nread_seconds = 5\n"
        );
        let mut s = Settings::default();
        assert!(!toml::to_string(&s)?.contains("build_home"));
        s.build_home = own.clone();
        let kept: Settings = toml::from_str(&toml::to_string(&s)?)?;
        assert_eq!(kept.build_home, own);
        for bad in [
            "tools=[]",
            "tools=['']",
            "tools=['/bin/jq']",
            "tools=['..']",
            "tools=['-x']",
            "tools=['a b']",
            "tools='jq'",
            "repository='a/b'",
            "repository=''",
            "read_seconds=0",
            "read_seconds=-1",
            "other=1",
        ] {
            assert!(given(bad).is_err(), "{bad}");
        }
        Ok(())
    }

    #[test]
    fn only_a_release_of_the_series_is_taken() {
        for (series, release, taken) in [
            ("1.100", "1.100.0", true),
            ("1.100", "1.100.3", true),
            ("1.100.1", "1.100.1", true),
            ("1.100.1", "1.100.0", false),
            ("1.100", "1.99.0", false),
            ("1.10", "1.100.0", false),
            ("1.100", "1.1000.0", false),
            ("1.100", "1.100.0-beta.2", false),
            ("1.100", "1.100.0-nightly", false),
        ] {
            assert_eq!(in_series(series, release), taken, "{series} {release}");
        }
    }

    #[test]
    fn each_missing_tool_is_named_with_what_to_do() -> Result<()> {
        let home = Home::new(BUILD_DIRS)?;
        let host = home.open()?;
        let own = given("tools=['cargo','cargo-clippy','hgl-one','hgl-two']")?;
        let line = || tools(&crate::sys::DryRun, &host, &own).line();
        let local = home.path.join(".local/bin");
        fs::create_dir_all(&local)?;
        // A clippy of another Rust, and a file that cannot run.
        put(&local.join("cargo-clippy"), "", 0o755)?;
        put(&local.join("hgl-two"), "", 0o644)?;
        let at = local.display();
        assert_eq!(
            line(),
            format!(
                "FAIL build tools: no cargo-clippy in toolchain/bin, no hgl-one, hgl-two on the \
                 workers' PATH (build_home.tools); fix: stage the whole Rust {SERIES} \
                 distribution, put hgl-one, hgl-two in {at}"
            )
        );
        put(&home.path.join("toolchain/bin/cargo-clippy"), "", 0o755)?;
        put(&local.join("hgl-two"), "", 0o755)?;
        assert_eq!(
            line(),
            format!(
                "FAIL build tools: no hgl-one on the workers' PATH (build_home.tools); fix: put \
                 hgl-one in {at}"
            )
        );
        // The Git directory of the bootstrap is on that path too.
        let parent = home.path.parent().context("parent")?;
        let git = parent.join("git-tools");
        fs::create_dir_all(&git)?;
        put(&git.join("hgl-one"), "", 0o755)?;
        let bin = home.path.join("toolchain/bin");
        let launcher = format!(
            "#!/bin/sh -p\nservice_path={}:{}:{SYSTEM_PATH}\n",
            bin.display(),
            git.display()
        );
        put(&parent.join("launch-builder"), &launcher, 0o755)?;
        assert_eq!(path(&host), host.service_path(), "it has no git");
        put(&git.join("git"), "", 0o755)?;
        let (h, git) = (home.path.display(), git.display());
        assert_eq!(
            path(&host),
            format!(
                "{h}/.local/bin/v3/bin:{h}/toolchain/bin:{git}:{SYSTEM_PATH}:{h}/.local/bin:{h}/cargo/bin"
            )
        );
        let all = "ok   build tools: cargo, cargo-clippy, hgl-one, hgl-two (build_home.tools)";
        assert_eq!(line(), all);
        Ok(())
    }

    #[test]
    fn a_compiler_of_macos_counts_only_with_the_command_line_tools() -> Result<()> {
        /// `xcode-select`, with its answer.
        struct Select(Option<Output>);
        impl System for Select {
            fn run(&self, cmd: &Cmd) -> std::io::Result<Output> {
                assert_eq!(cmd.line(), "/usr/bin/xcode-select -p");
                assert_eq!(cmd.limits(), (None, 1 << 12), "the host's limit");
                Ok(self.0.clone().expect("nobody asks"))
            }
        }
        let home = Home::new(BUILD_DIRS)?;
        let host = home.open()?;
        // It plays `/usr/bin`: of that one a test cannot say what it has.
        let system = home.path.join("toolchain/bin");
        put(&system.join("cc"), "", 0o755)?;
        let line = |answer: Option<Output>, own: &str| -> Result<String> {
            let own = given(own)?;
            Ok(tools_with(&Select(answer), &host, &own, Some(&system)).line())
        };
        let own = "tools=['cargo','cc']";
        let ok = "ok   build tools: cargo, cc (build_home.tools)";
        assert_eq!(line(Some(Output::success("/tools\n")), own)?, ok);
        for none in [Output::failure(2, ""), Output::expired()] {
            assert_eq!(
                line(Some(none), own)?,
                "FAIL build tools: cc of macOS without its command line tools (xcode-select -p) \
                 (build_home.tools); fix: run xcode-select --install as an administrator"
            );
        }
        // Without one of the two nobody asks, nor for one that is found before macOS's.
        line(None, "tools=['cargo']")?;
        let first = home.path.join(".local/bin/v3/bin");
        fs::create_dir_all(&first)?;
        put(&first.join("cc"), "", 0o755)?;
        assert_eq!(line(None, own)?, ok);
        Ok(())
    }

    /// What Git says of an account's configuration that has the login in an included file.
    const LIST: &str = "system\0core.bare\0global\0include.path\n~/login\0global\0\
        http.https://forge.invalid/.extraheader\nX: \"SECRET\\\0local\0user.name\nme\0\
        command\0a.b\nc\0";

    #[test]
    fn a_copy_of_the_configuration_has_the_accounts_entries_and_no_include() {
        assert_eq!(
            git_config(LIST).unwrap(),
            "[core]\n\tbare\n[http \"https://forge.invalid/\"]\n\textraheader = \
             \"X: \\\"SECRET\\\\\"\n"
        );
        assert_eq!(git_config("").as_deref(), Some(""));
        assert_eq!(
            git_config("global\0a.b\nx\ny\0").unwrap(),
            "[a]\n\tb = \"x\\ny\"\n"
        );
        assert_eq!(git_config("global\0"), None);
    }

    /// The staged `rustc` and the workers' Git, with one answer each.
    struct Played(Output, Output);
    impl System for Played {
        fn run(&self, cmd: &Cmd) -> std::io::Result<Output> {
            let env = |key: &str| cmd.env.iter().find(|(k, _)| k == key).unwrap().1.as_str();
            assert_eq!(cmd.cwd.as_deref(), Some(Path::new(env("HOME"))));
            let home = env("CARGO_HOME").strip_suffix("/cargo").unwrap();
            assert!(env("PATH").contains(&format!("{home}/toolchain/bin:")));
            if cmd.args[0] == "config" {
                assert_eq!(env("HOME"), home);
                assert_eq!(
                    cmd.line(),
                    "git config --includes --show-scope --null --list"
                );
                return Ok(Output::success(LIST));
            }
            if cmd.program != "git" {
                assert_eq!(env("HOME"), home);
                assert_eq!(cmd.line(), format!("{home}/toolchain/bin/rustc -vV"));
                return Ok(self.0.clone());
            }
            // An empty home, and the configuration in a file that only this login reads.
            assert_ne!(env("HOME"), home);
            assert_eq!(fs::read_dir(env("HOME"))?.count(), 0);
            let config = Path::new(env("GIT_CONFIG_GLOBAL"));
            assert_eq!(fs::read_to_string(config)?, git_config(LIST).unwrap());
            assert_eq!(config.metadata()?.mode() & 0o777, 0o600);
            assert_eq!(config.parent().unwrap().metadata()?.mode() & 0o777, 0o700);
            assert_eq!(env("GIT_CONFIG_NOSYSTEM"), "1");
            assert_eq!(env("GIT_TERMINAL_PROMPT"), "0");
            assert_eq!(cmd.limits(), (Some(Duration::from_secs(7)), 1 << 20));
            assert_eq!(
                cmd.args.join(" "),
                "-c credential.helper= -c core.askPass= ls-remote -- \
                 https://forge.invalid/o/demo.git HEAD"
            );
            Ok(self.1.clone())
        }
    }

    #[test]
    fn doctor_compares_the_rust_and_says_only_whether_the_forge_is_read() -> Result<()> {
        let home = Home::new(BUILD_DIRS)?;
        let mut host = home.open()?;
        let mut s = Settings::bootstrap("one", "_v3b", "nats://127.0.0.1:0");
        s.build_home = given("tools=['cargo']\nrepository='demo'\nread_seconds=7")?;
        let rustc = |release: &str| {
            Output::success(format!(
                "rustc {release} (abc)\nrelease: {release}\nhost: x\n"
            ))
        };
        let good = rustc(&format!("{SERIES}.1"));
        let look =
            |host: &Host, rustc: &Output, git: Output| rows(&Played(rustc.clone(), git), host, &s);
        let read = Output::success("0000\tHEAD\n");

        // Without the workers' [tree] there is no address, and Git is not run.
        let out = look(&host, &good, Output::failure(1, ""));
        assert_eq!(out[2].level, Level::Warn, "{out:?}");
        let tree = "clone_url='https://forge.invalid/o/{repo}.git'";
        host.tables
            .insert("tree".into(), toml::from_str::<toml::Table>(tree)?.into());
        let out = look(&host, &good, read.clone());
        assert!(out.iter().all(|c| c.level == Level::Ok), "{out:?}");
        assert!(
            out[0].detail.contains(&format!("Rust {SERIES}.1 ")),
            "{out:?}"
        );
        assert_eq!(
            out[2].detail,
            "can read demo (build_home.repository), limit 7 s (build_home.read_seconds)"
        );

        let secret = Output {
            stdout: "SECRET".into(),
            ..Output::failure(128, "https://me:SECRET@forge.invalid extraHeader")
        };
        for (answer, why) in [
            (secret, "cannot read demo (build_home.repository)"),
            (
                Output::expired(),
                "cannot read demo (build_home.repository) within 7 s (build_home.read_seconds)",
            ),
        ] {
            // What a run that was cut off left is no hindrance.
            let left = home.path.join("cache/.forge-read");
            fs::create_dir_all(left.join("home"))?;
            put(&left.join("gitconfig"), "old", 0o600)?;
            let out = look(&host, &good, answer);
            assert!(!left.exists());
            assert_eq!((out[2].level, out[2].detail.as_str()), (Level::Fail, why));
            assert!(!out[2].line().contains("SECRET") && !out[2].line().contains("invalid"));
        }

        for (answer, why) in [
            (rustc("1.0.0"), "toolchain/bin has Rust 1.0.0, and"),
            (rustc("1 $(x)"), "names no release"),
            (Output::success(""), "names no release"),
            (Output::failure(1, ""), "does not run"),
        ] {
            let out = look(&host, &answer, read.clone());
            assert_eq!(out[0].level, Level::Fail);
            assert!(out[0].detail.contains(why), "{out:?}");
        }
        fs::remove_file(home.path.join("toolchain/bin/rustc"))?;
        let out = look(&host, &good, read);
        assert_eq!(out[0].level, Level::Fail);
        assert!(out[0].detail.contains("no rustc"), "{out:?}");
        Ok(())
    }
}

#[cfg(all(test, feature = "integration"))]
mod fixtures {
    use super::mac::home::*;
    use super::*;
    use crate::sys::RealSystem;
    use hgl_ai_kit::Level;

    /// A forge that answers `ls-remote` for this header alone.
    fn forge(login: String) -> Result<String> {
        use std::io::{BufRead, BufReader};
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let site = format!("http://{}", listener.local_addr()?);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let lines = BufReader::new(stream.try_clone().unwrap()).lines();
                let head: Vec<_> = lines
                    .map_while(|line| line.ok().filter(|line| !line.is_empty()))
                    .collect();
                let there = head
                    .first()
                    .is_some_and(|l| l.starts_with("GET /demo.git/"));
                let body = if there && head.contains(&login) {
                    let one = format!("{} HEAD\0agent=x\n", "1".repeat(40));
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: \
                         application/x-git-upload-pack-advertisement\r\nConnection: close\r\n\r\n\
                         001e# service=git-upload-pack\n0000{:04x}{one}0000",
                        one.len() + 4
                    )
                } else {
                    "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"x\"\r\n\
                     Content-Length: 0\r\nConnection: close\r\n\r\n"
                        .into()
                };
                // Git may have gone already.
                let _ = stream.write_all(body.as_bytes());
            }
        });
        Ok(site)
    }

    /// hgl-ai#4586: the builder's Git has an empty home, so only the configuration counts.
    #[test]
    fn only_a_login_that_the_builders_git_has_reads_the_forge() -> Result<()> {
        use base64::Engine;
        let home = Home::new(BUILD_DIRS)?;
        let mut host = home.open()?;
        let login = base64::engine::general_purpose::STANDARD.encode("me:secret");
        let login = format!("Authorization: Basic {login}");
        let site = forge(login.clone())?;
        let url = format!("{site}/{{repo}}.git");
        let tree = toml::Table::from_iter([("clone_url".to_owned(), url.into())]);
        host.tables.insert("tree".into(), tree.into());
        let level = |repository: &str| {
            let given = BuildHome {
                repository: Some(repository.into()),
                ..BuildHome::default()
            };
            let row = reads(&RealSystem, &host, &given);
            assert!(!home.path.join("cache/.forge-read").exists());
            assert!(!row.line().contains("secret"), "{row:?}");
            row.level
        };
        assert_eq!(level("demo"), Level::Fail);

        let netrc = "machine 127.0.0.1 login me password secret\n";
        put(&home.path.join(".netrc"), netrc, 0o600)?;
        // Git with the real home takes it, the builder's does not.
        let url = format!("{site}/demo.git");
        let own = launched(&host, "git", &host.home)
            .env("GIT_TERMINAL_PROMPT", "0")
            .args(["ls-remote", &url, "HEAD"]);
        assert!(RealSystem.run(&own)?.ok());
        assert_eq!(level("demo"), Level::Fail);
        fs::remove_file(home.path.join(".netrc"))?;

        // The login of an included file counts, also by a path from the home.
        let config = "[include]\n\tpath = ~/login.git\n";
        put(&home.path.join(".gitconfig"), config, 0o600)?;
        let header = format!("[http \"{site}/\"]\n\textraHeader = \"{login}\"\n");
        put(&home.path.join("login.git"), &header, 0o600)?;
        assert_eq!(level("demo"), Level::Ok);
        assert_eq!(level("other"), Level::Fail);
        Ok(())
    }
}
