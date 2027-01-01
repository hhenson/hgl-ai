//! The compile command list that builder, lander and receiver share, and its
//! classifier (contracts/README.md, "Compile group gates"). [`digest`] is the
//! `classifier` of `req.builder.compile.v1`.

use sha2::{Digest as _, Sha256};

/// The reviewed list. Its exact bytes are what [`digest`] hashes, so each rule that
/// decides a command is a row. Raise `rules` when the code that reads the rows changes
/// its answer for any command. It is a literal, since Rust reads a literal with the same
/// line ends on each platform.
///
/// | Row | |
/// | --- | --- |
/// | `command KIND TEXT` | The whole text of a command. |
/// | `cargo ACTION KIND` | `cargo ACTION` with flags of `cargo-flags` alone. |
/// | `script KIND PATH` | `sh PATH` in the unit's directory, its content pinned. |
/// | `pin PATH UNIT SHA256` | Reviewed content of a script, for one unit or for `*`. |
/// | `tests FLAG PROGRAM WORDS` | Runs tests, unless it has FLAG. `-` is no flag. |
///
/// A `pin` is the SHA-256 of the file's exact bytes. Add the new one before the script
/// changes, and remove the old one once no published base has it.
pub const LIST: &str = "\
rules 1
command check cargo fmt --check
command check cargo fmt --all -- --check
command check cargo fmt --check && rustfmt --edition 2024 --check src/lib.rs
command check cargo fmt --check && rustfmt --edition 2024 --check src/main.rs
command check cargo clippy
command check cargo clippy --all-targets --locked -- -D warnings
command check cargo clippy --all-targets --all-features --locked -- -D warnings
command check cargo run --locked --manifest-path units/checks/Cargo.toml -- units --rule tests --rule script
command check cargo run --locked --manifest-path units/checks/Cargo.toml -- layers --root . AGENTS.md
command check cargo run --locked --manifest-path units/checks/Cargo.toml -- literals
command suites cargo test --locked --manifest-path units/checks/Cargo.toml --lib --no-run --message-format=json
command suites cargo build --release --locked --test contracts --message-format=json
command suites cargo build --release --locked --tests --features integration --message-format=json
cargo check check
cargo build build
cargo test build
cargo-flags --locked --release --bins --tests --all-targets --all-features --workspace --message-format=json --message-format=json-render-diagnostics
script suites pack.sh
pin pack.sh * 9a552e4beced7bc1cd769450194678882dd9e5adad516348ab6df7cce3763065
pin pack.sh bridge 03adbc06ccd11ecffd3fc925d11b4ecf6dfc1d861811e61330cfaae39fb2431b
pin pack.sh checks bb36afc15397f335667234dae3400405af81cb363022c8c73557ad1824a525c0
pin pack.sh console f51e749017fed1474da440f4edf5a5d00990425ce824fb3e1d957b0023457d76
pin pack.sh coordinator 0641bf9b3c4d94d55b3e8f87898c58879f2dc8f9aa6ec68ecccdc1b846c753f1
pin pack.sh deploy 7cdb4181e943eaea6170d4542f015539dbdbbf33f795e3b9faf5fb056a0d71fe
pin pack.sh install df9ba82c4924fd0fc81385beb99db09fbe762137deda66e80740f931674325b8
tests --no-run cargo test
tests --no-run cargo t
tests --no-run cargo bench
tests --no-run cargo nextest run
tests --no-run cargo miri test
tests --no-run cross test
tests -c go test
tests - python -m unittest
tests - python3 -m unittest
tests - npm test
tests - npm run test
tests - make test
tests - make check
tests - ctest
tests - pytest
";

/// What a command does in a compile-only build: `compile` of a recipe's step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Runs only as a prerequisite.
    Check,
    /// A producer.
    Build,
    /// A producer that reports test executables.
    Suites,
}

impl Kind {
    /// `check`, `build` or `suites`.
    pub fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "check" => Self::Check,
            "build" => Self::Build,
            "suites" => Self::Suites,
            _ => return None,
        })
    }

    pub fn is_producer(self) -> bool {
        self != Self::Check
    }
}

/// Why a plan is refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Refused {
    #[error("compile command list differs")]
    ListDiffers,
    #[error("compile step {0} runs tests")]
    RunsTests(String),
    #[error("unknown compile step {0}: recipe step lacks compile")]
    Unclassified(String),
    #[error("compile step {0} runs its script outside the unit's directory")]
    ScriptDirectory(String),
    #[error("unreviewed compile script {path} of {unit}")]
    UnreviewedScript { unit: String, path: String },
}

/// The SHA-256 of [`LIST`], in lowercase hex.
pub fn digest() -> String {
    hex(LIST.as_bytes())
}

/// Compare another participant's `classifier` before using its plan.
pub fn check_digest(classifier: &str) -> Result<(), Refused> {
    if classifier == digest() {
        Ok(())
    } else {
        Err(Refused::ListDiffers)
    }
}

/// A step of an activated build recipe, for one platform.
#[derive(Debug, Clone, Copy)]
pub struct Step<'a> {
    pub unit: &'a str,
    pub name: &'a str,
    /// The command for the platform.
    pub run: &'a str,
    pub cwd: &'a str,
    /// The recipe's `compile`.
    pub mark: Option<Kind>,
    /// Whether the step has `parser = "cargo"`.
    pub cargo_parser: bool,
}

/// A command that a compile-only build may run.
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use]
pub struct Command {
    pub kind: Kind,
    /// Check its content in the checkout before the command runs.
    pub script: Option<Script>,
}

/// A script whose content the list pins.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Script {
    unit: String,
    path: &'static str,
}

impl Script {
    /// The file, relative to the unit's directory.
    pub fn path(&self) -> &'static str {
        self.path
    }

    /// Compare the exact bytes of the file with the list.
    pub fn check(&self, content: &[u8]) -> Result<(), Refused> {
        let digest = hex(content);
        if pins(self.path, &self.unit).any(|pin| pin == digest) {
            Ok(())
        } else {
            Err(Refused::UnreviewedScript {
                unit: self.unit.clone(),
                path: self.path.to_owned(),
            })
        }
    }
}

impl Step<'_> {
    /// Classify the step while selecting producers. `None` is a step that is no
    /// candidate, and that the build leaves out.
    ///
    /// A mark decides the kind of a command and vouches for what its text does not show,
    /// such as a script of its own. It permits no command that visibly runs tests, and
    /// replaces no pin of a listed script.
    pub fn classify(&self) -> Result<Option<Command>, Refused> {
        let candidate = self.cargo_parser || matches!(self.name, "compile" | "build" | "pack");
        if runs_tests(self.run) {
            return if candidate || self.mark.is_some() {
                Err(Refused::RunsTests(self.name.to_owned()))
            } else {
                Ok(None)
            };
        }
        if let Some((kind, path)) = script(self.run) {
            if !matches!(self.cwd, "" | ".") {
                return Err(Refused::ScriptDirectory(self.name.to_owned()));
            }
            return Ok(Some(Command {
                kind: self.mark.unwrap_or(kind),
                script: Some(Script {
                    unit: self.unit.to_owned(),
                    path,
                }),
            }));
        }
        match self.mark.or_else(|| listed(self.run)) {
            Some(kind) => Ok(Some(Command { kind, script: None })),
            None if candidate || calls_cargo(self.run) => {
                Err(Refused::Unclassified(self.name.to_owned()))
            }
            None => Ok(None),
        }
    }

    /// Classify a step that a selected one needs. It has to run, so one that is no
    /// candidate is refused too.
    pub fn prerequisite(&self) -> Result<Command, Refused> {
        self.classify()?.ok_or_else(|| {
            let name = self.name.to_owned();
            if runs_tests(self.run) {
                Refused::RunsTests(name)
            } else {
                Refused::Unclassified(name)
            }
        })
    }
}

fn hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The rows of one sort, without its name.
fn rows(sort: &'static str) -> impl Iterator<Item = &'static str> {
    LIST.lines().filter_map(move |row| {
        let (name, rest) = row.split_once(' ')?;
        (name == sort).then_some(rest)
    })
}

fn pins(path: &str, unit: &str) -> impl Iterator<Item = &'static str> {
    rows("pin").filter_map(move |row| {
        let (file, rest) = row.split_once(' ')?;
        let (of, digest) = rest.split_once(' ')?;
        (file == path && (of == "*" || of == unit)).then_some(digest)
    })
}

fn script(run: &str) -> Option<(Kind, &'static str)> {
    let called = run.strip_prefix("sh ")?;
    rows("script").find_map(|row| {
        let (kind, path) = row.split_once(' ')?;
        (path == called).then_some((Kind::parse(kind)?, path))
    })
}

/// The kind of an unmarked command, where the list has it.
fn listed(run: &str) -> Option<Kind> {
    let whole = rows("command").find_map(|row| {
        let (kind, text) = row.split_once(' ')?;
        (text == run).then_some(Kind::parse(kind)?)
    });
    if whole.is_some() {
        return whole;
    }
    if run.contains(['\n', '\r']) {
        return None;
    }
    let mut words = run.split_ascii_whitespace();
    if words.next()? != "cargo" {
        return None;
    }
    let action = words.next()?;
    let kind = rows("cargo").find_map(|row| {
        let (name, kind) = row.split_once(' ')?;
        (name == action).then_some(Kind::parse(kind)?)
    })?;
    let (mut no_run, mut suites, mut messages) = (false, action == "test", false);
    for word in words {
        if action == "test" && word == "--no-run" {
            no_run = true;
            continue;
        }
        if !rows("cargo-flags").any(|row| row.split(' ').any(|flag| flag == word)) {
            return None;
        }
        suites |= matches!(word, "--tests" | "--all-targets");
        messages |= word.starts_with("--message-format=");
    }
    if action == "test" && !no_run {
        return None;
    }
    Some(if kind == Kind::Build && suites && messages {
        Kind::Suites
    } else {
        kind
    })
}

/// The text without comment lines, with each continued line as one, and with no
/// redirection that looks like the end of a command.
fn plain(run: &str) -> String {
    run.lines()
        .filter(|line| !line.trim_start().starts_with('#'))
        .collect::<Vec<_>>()
        .join("\n")
        .replace("\\\n", " ")
        .replace(">&", ">")
        .replace("&>", ">")
}

/// The words of each simple command in a plain text. It reads no quotes, so a command
/// inside a quoted text counts as one that runs.
fn commands(plain: &str) -> Vec<Vec<&str>> {
    plain
        .split([';', '|', '&', '\n', '(', ')', '`'])
        .map(|command| {
            command
                .split_ascii_whitespace()
                .map(|word| word.trim_matches(['"', '\'', '{', '}']))
                .filter(|word| !word.is_empty())
                .collect()
        })
        .collect()
}

fn is_program(word: &str, program: &str) -> bool {
    let name = word.rsplit(['/', '\\']).next().unwrap_or(word);
    name.strip_suffix(".exe").unwrap_or(name) == program
}

fn calls_cargo(run: &str) -> bool {
    commands(&plain(run))
        .iter()
        .flatten()
        .any(|word| is_program(word, "cargo"))
}

/// Whether the text shows that the command runs tests.
fn runs_tests(run: &str) -> bool {
    let run = plain(run);
    let commands = commands(&run);
    rows("tests").any(|row| {
        let mut row = row.split(' ');
        let (Some(flag), Some(program)) = (row.next(), row.next()) else {
            return false;
        };
        let action: Vec<_> = row.collect();
        commands.iter().any(|words| {
            words.iter().enumerate().any(|(at, word)| {
                let arguments = words[at + 1..].split(|word| *word == "--").next();
                let arguments = arguments.unwrap_or_default();
                is_program(word, program)
                    && has_action(arguments, &action)
                    && !arguments.contains(&flag)
            })
        })
    })
}

/// Whether `action` is the program's subcommand. Options can precede it, each with a
/// value of its own.
fn has_action(arguments: &[&str], action: &[&str]) -> bool {
    let mut value = false;
    for (at, word) in arguments.iter().enumerate() {
        if arguments[at..].starts_with(action) {
            return true;
        }
        let option = word.starts_with('-');
        if !(option || value || word.starts_with(['+', '$'])) {
            return false;
        }
        value = option;
    }
    action.is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step(run: &str) -> Step<'_> {
        Step {
            unit: "demo",
            name: "step",
            run,
            cwd: ".",
            mark: None,
            cargo_parser: false,
        }
    }

    fn kind(step: Step<'_>) -> Result<Option<Kind>, Refused> {
        Ok(step.classify()?.map(|command| command.kind))
    }

    #[test]
    fn each_row_can_be_read() {
        for row in LIST.lines() {
            let words: Vec<_> = row.split(' ').collect();
            let good = match words[0] {
                "rules" => words.len() == 2 && words[1].parse::<u32>().is_ok(),
                "command" => {
                    let (kind, text) = row["command ".len()..].split_once(' ').unwrap();
                    let kind = Kind::parse(kind);
                    kind.is_some() && listed(text) == kind && !runs_tests(text)
                }
                "cargo" => words.len() == 3 && Kind::parse(words[2]).is_some(),
                "cargo-flags" => words[1..].iter().all(|flag| flag.starts_with("--")),
                "script" => {
                    words.len() == 3
                        && Kind::parse(words[1]).is_some()
                        && rows("pin").any(|pin| pin.split(' ').next() == Some(words[2]))
                }
                "pin" => {
                    let hex = |b: u8| b.is_ascii_digit() || (b'a'..=b'f').contains(&b);
                    words.len() == 4 && words[3].len() == 64 && words[3].bytes().all(hex)
                }
                "tests" => words.len() >= 3,
                _ => false,
            };
            assert!(good, "{row}");
        }
    }

    #[test]
    fn the_digest_is_of_the_list_bytes() {
        assert_eq!(
            hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(digest(), hex(LIST.as_bytes()));
        assert_eq!(check_digest(&digest()), Ok(()));
        for other in [String::new(), digest().to_uppercase(), hex(b"abc")] {
            let refused = check_digest(&other).unwrap_err();
            assert_eq!(refused.to_string(), "compile command list differs");
        }
    }

    #[test]
    fn unmarked_commands_take_their_kind_from_the_list() {
        for (run, expected) in [
            ("cargo fmt --check", Kind::Check),
            ("cargo check --workspace --locked", Kind::Check),
            ("cargo build", Kind::Build),
            ("cargo build --release --locked", Kind::Build),
            ("cargo build --tests", Kind::Build),
            ("cargo test --no-run", Kind::Build),
            (
                "cargo build --all-targets --message-format=json",
                Kind::Suites,
            ),
            (
                "cargo test --locked --no-run --message-format=json-render-diagnostics",
                Kind::Suites,
            ),
            ("sh pack.sh", Kind::Suites),
        ] {
            assert_eq!(kind(step(run)), Ok(Some(expected)), "{run}");
        }
    }

    #[test]
    fn unclassified_candidates_are_refused() {
        let refused = || Refused::Unclassified("step".into());
        for run in [
            "cargo xtask",
            "cargo build --no-run",
            "cargo build --locked && ./run",
            "cargo build\n./run",
            "cargo fmt --check --all",
            "cd sub && /opt/bin/cargo build",
            "cargo.exe build --quiet",
        ] {
            assert_eq!(kind(step(run)), Err(refused()), "{run}");
        }
        for run in ["sh report.sh", "sh ./pack.sh", "sh pack.sh --fast"] {
            assert_eq!(kind(step(run)), Ok(None), "{run}");
            assert_eq!(step(run).prerequisite(), Err(refused()), "{run}");
            let parsed = Step {
                cargo_parser: true,
                ..step(run)
            };
            assert_eq!(kind(parsed), Err(refused()), "{run}");
            for name in ["compile", "build", "pack"] {
                let named = Step { name, ..step(run) };
                assert_eq!(kind(named), Err(Refused::Unclassified(name.into())));
            }
        }
    }

    #[test]
    fn a_mark_permits_no_test_run() {
        let refused = || Refused::RunsTests("step".into());
        for run in [
            "cargo test",
            "cargo test -- --no-run",
            "cargo t --locked",
            "cargo bench",
            "cargo nextest run",
            "cargo +nightly miri test",
            "cargo --locked --config net.offline=true test",
            "cargo \"$toolchain\" test",
            "cargo test --no-run && cargo test",
            "cargo test --no-run --message-format=json | tee log; cargo test 2>&1",
            "# cargo test --no-run\ncargo test",
            "cargo build \\\n  --locked\ncargo \\\n  test",
            "cargo test\r\ncargo build --no-run",
            "sh -c 'cargo test'",
            "x=$(cargo test)",
            "x=`cargo test`",
            "{ cargo test; }",
            "FOO=1 timeout 60 /opt/bin/cargo test",
            "C:\\bin\\cargo.exe test",
            "python3 -m unittest",
            "python -m pytest",
            "make -j 8 test",
            "go test ./...",
            "ctest --output-on-failure",
        ] {
            for mark in [Kind::Check, Kind::Build, Kind::Suites] {
                let marked = Step {
                    mark: Some(mark),
                    ..step(run)
                };
                assert_eq!(kind(marked), Err(refused()), "{run}");
            }
            let parsed = Step {
                cargo_parser: true,
                ..step(run)
            };
            assert_eq!(kind(parsed), Err(refused()), "{run}");
            // An ordinary test step is left out, and can be no prerequisite.
            assert_eq!(kind(step(run)), Ok(None), "{run}");
            assert_eq!(step(run).prerequisite(), Err(refused()), "{run}");
        }
    }

    #[test]
    fn a_mark_classifies_what_the_list_does_not() {
        for run in [
            "sh build-test-programs.sh",
            "set -e\ncargo test --locked --no-run --message-format=json",
            "cargo test \\\n  --locked \\\n  --no-run",
            "cargo test 2>&1 --no-run",
            "# then cargo test\ncargo build --profile test -p demo",
            "cargo build --test contracts --quiet",
            "$p = @(cargo test --lib --no-run |\n  ConvertFrom-Json)",
            "go test -c ./...",
            "make all",
            // The mark goes before the list.
            "cargo build",
        ] {
            for mark in [Kind::Check, Kind::Build, Kind::Suites] {
                let marked = Step {
                    mark: Some(mark),
                    ..step(run)
                };
                let command = marked.prerequisite().unwrap();
                assert_eq!((command.kind, command.script), (mark, None), "{run}");
            }
        }
        assert!(!Kind::Check.is_producer());
        assert!(Kind::Build.is_producer() && Kind::Suites.is_producer());
    }

    #[test]
    fn a_listed_script_needs_its_reviewed_content() {
        for mark in [None, Some(Kind::Build)] {
            let packer = Step {
                mark,
                ..step("sh pack.sh")
            };
            let command = packer.classify().unwrap().unwrap();
            assert_eq!(command.kind, mark.unwrap_or(Kind::Suites));
            let script = command.script.unwrap();
            assert_eq!(script.path(), "pack.sh");
            assert_eq!(
                script.check(b"cargo test\n").unwrap_err().to_string(),
                "unreviewed compile script pack.sh of demo"
            );
            let elsewhere = Step {
                cwd: "sub",
                ..packer
            };
            let refused = Refused::ScriptDirectory("step".into());
            assert_eq!(elsewhere.classify(), Err(refused));
        }
    }

    #[test]
    fn a_pin_of_one_unit_holds_for_no_other() {
        for row in rows("pin") {
            let words: Vec<_> = row.split(' ').collect();
            let [path, unit, digest] = words[..] else {
                panic!("{row}");
            };
            let held = |unit| pins(path, unit).any(|pin| pin == digest);
            assert!(held(unit), "{row}");
            assert_eq!(held("demo"), unit == "*", "{row}");
            assert!(pins("other.sh", unit).next().is_none());
        }
    }
}
