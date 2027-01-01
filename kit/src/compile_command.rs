//! The compile command list that builder, lander and receiver share, its classifier and
//! the selection of a plan (contracts/README.md, "Compile group gates"). [`digest`] is
//! the `classifier` of `req.builder.compile.v1`.

mod shell;

use crate::adaptor::stamp::sha256_hex;
use shell::{Call, Unreadable};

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
/// | `target PROGRAM WORD` | Runs tests where any argument is WORD. |
/// | `values OPTIONS` | Options before a subcommand that take the next word. |
/// | `keywords WORDS` | Shell words before a command. |
/// | `shell PROGRAM` | Runs a script, or the text after `-c`. |
/// | `wrapper PROGRAM WORDS` | Runs the command in its arguments. |
/// | `data PROGRAM WORDS` | Its arguments are never a command. |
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
tests - python -m pytest
tests - python3 -m unittest
tests - python3 -m pytest
tests - npm test
tests - npm run test
tests - ctest
tests - pytest
target make test
target make check
target ninja test
values --config -C -Z --color --prefix -W -X
keywords if then else elif do while until ! time
shell sh
shell bash
shell dash
shell zsh
shell pwsh
shell powershell
shell eval
shell source
shell .
wrapper env
wrapper timeout
wrapper nice
wrapper nohup
wrapper exec
wrapper command
wrapper builtin
wrapper sudo
wrapper setsid
wrapper stdbuf
wrapper xargs
wrapper caffeinate
wrapper rustup run
wrapper hgl-ai cap
data command -v
data echo
data printf
data test
data [
data for
data case
data cd
data cp
data mv
data rm
data mkdir
data cat
data grep
data git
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

/// Why a plan is refused. A step is given by its name.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Refused {
    #[error("compile command list differs")]
    ListDiffers,
    #[error("compile step {0} runs tests")]
    RunsTests(String),
    #[error("unknown compile step {0}: recipe step lacks compile")]
    Unclassified(String),
    #[error("the command of compile step {0} cannot be read: move it to a script")]
    Unreadable(String),
    #[error("compile step {0} runs its script outside the unit's directory")]
    ScriptDirectory(String),
    #[error("compile step {0} runs a pinned script in another form than `sh PATH`")]
    ScriptForm(String),
    #[error("unreviewed compile script {path} of {unit}")]
    UnreviewedScript { unit: String, path: String },
    #[error("no compile producer")]
    Empty,
    #[error("more than one step {0}")]
    Repeated(String),
    #[error("compile step {step} needs {need}, which is no earlier step of this gate")]
    Missing { step: String, need: String },
    #[error("compile step {step} needs the unreviewed {need}")]
    Resource { step: String, need: String },
}

/// The SHA-256 of [`LIST`], in lowercase hex.
pub fn digest() -> String {
    sha256_hex(LIST.as_bytes())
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
    /// The recipe's `needs`, as written.
    pub needs: &'a [String],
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
        let digest = sha256_hex(content);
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

/// A step of a compile plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Selected {
    /// Its place in the steps given to [`select`].
    pub index: usize,
    pub command: Command,
}

/// Select the producers and, once each, the steps that they need, in recipe order.
///
/// Give the steps that this gate would run, in recipe order: the caller applies the
/// filters of platform, architecture, commands, triggers and paths, and keeps the needs
/// for tools, sources, SDKs and git. A need for a resource is refused.
pub fn select(steps: &[Step<'_>]) -> Result<Vec<Selected>, Refused> {
    let mut chosen = Vec::with_capacity(steps.len());
    for (at, step) in steps.iter().enumerate() {
        if steps[..at].iter().any(|earlier| earlier.name == step.name) {
            return Err(Refused::Repeated(step.name.to_owned()));
        }
        chosen.push(
            step.classify()?
                .filter(|command| command.kind.is_producer()),
        );
    }
    if chosen.iter().all(Option::is_none) {
        return Err(Refused::Empty);
    }
    // A step needs earlier steps only, so one pass from the end finds them all.
    for at in (0..steps.len()).rev() {
        if chosen[at].is_none() {
            continue;
        }
        let step = &steps[at];
        for need in step.needs {
            let name = match need.split_once(':') {
                None => need,
                Some(("step", name)) => name,
                Some(("resource", _)) => {
                    return Err(Refused::Resource {
                        step: step.name.to_owned(),
                        need: need.clone(),
                    });
                }
                Some(_) => continue,
            };
            let found = steps[..at].iter().position(|earlier| earlier.name == name);
            let Some(found) = found else {
                return Err(Refused::Missing {
                    step: step.name.to_owned(),
                    need: need.clone(),
                });
            };
            if chosen[found].is_none() {
                chosen[found] = Some(steps[found].prerequisite()?);
            }
        }
    }
    let selected = chosen.into_iter().enumerate();
    Ok(selected
        .filter_map(|(index, command)| command.map(|command| Selected { index, command }))
        .collect())
}

impl Step<'_> {
    /// Classify the step while selecting producers. `None` is a step that is no
    /// candidate, and that the build leaves out.
    ///
    /// A mark decides the kind of a command and vouches for what its text does not show,
    /// such as a script of its own. It permits no command that visibly runs tests, none
    /// whose text cannot be read, and replaces no pin of a listed script.
    pub fn classify(&self) -> Result<Option<Command>, Refused> {
        let name = || self.name.to_owned();
        let named = self.cargo_parser || matches!(self.name, "compile" | "build" | "pack");
        let candidate = named || self.mark.is_some();
        let Ok((calls, seen)) = look(self.run) else {
            let hint = self.run.contains("cargo") || scripts().any(|(_, s)| self.run.contains(s));
            return if candidate || hint {
                Err(Refused::Unreadable(name()))
            } else {
                Ok(None)
            };
        };
        if seen.tests {
            // A step that only runs tests is left out. One that also builds is not.
            return if candidate || seen.cargo || seen.script {
                Err(Refused::RunsTests(name()))
            } else {
                Ok(None)
            };
        }
        if seen.script {
            if !is_here(self.cwd) {
                return Err(Refused::ScriptDirectory(name()));
            }
            let (kind, path) = pinned(&calls).ok_or_else(|| Refused::ScriptForm(name()))?;
            return Ok(Some(Command {
                kind: self.mark.unwrap_or(kind),
                script: Some(Script {
                    unit: self.unit.to_owned(),
                    path,
                }),
            }));
        }
        match self.mark.or_else(|| listed(self.run.trim())) {
            Some(kind) => Ok(Some(Command { kind, script: None })),
            None if candidate || seen.cargo => Err(Refused::Unclassified(name())),
            None => Ok(None),
        }
    }

    /// Classify a step that a selected one needs. It has to run, so one that is no
    /// candidate is refused too.
    pub fn prerequisite(&self) -> Result<Command, Refused> {
        self.classify()?.ok_or_else(|| {
            let name = self.name.to_owned();
            match look(self.run) {
                Err(Unreadable) => Refused::Unreadable(name),
                Ok((_, seen)) if seen.tests => Refused::RunsTests(name),
                Ok(_) => Refused::Unclassified(name),
            }
        })
    }
}

/// The rows of one sort, without its name.
fn rows(sort: &str) -> impl Iterator<Item = &'static str> {
    LIST.lines().filter_map(move |row| {
        let (name, rest) = row.split_once(' ')?;
        (name == sort).then_some(rest)
    })
}

/// Whether a row of this sort is a set of words with this one.
fn in_set(sort: &str, word: &str) -> bool {
    rows(sort).any(|row| row.split(' ').any(|one| one == word))
}

fn pins(path: &str, unit: &str) -> impl Iterator<Item = &'static str> {
    rows("pin").filter_map(move |row| {
        let (file, rest) = row.split_once(' ')?;
        let (of, digest) = rest.split_once(' ')?;
        (file == path && (of == "*" || of == unit)).then_some(digest)
    })
}

fn scripts() -> impl Iterator<Item = (Kind, &'static str)> {
    rows("script").filter_map(|row| {
        let (kind, path) = row.split_once(' ')?;
        Some((Kind::parse(kind)?, path))
    })
}

fn is_here(cwd: &str) -> bool {
    !cwd.starts_with('/') && cwd.split('/').all(|part| matches!(part, "" | "."))
}

/// The listed script, where the text is `sh PATH` and no more.
fn pinned(calls: &[Call]) -> Option<(Kind, &'static str)> {
    let [call] = calls else { return None };
    let [program, file] = &call.words[..] else {
        return None;
    };
    if call.redirected || program != "sh" || file.starts_with('/') {
        return None;
    }
    let file: Vec<_> = file
        .split('/')
        .filter(|part| !matches!(*part, "" | "."))
        .collect();
    scripts().find(|(_, path)| path.split('/').eq(file.iter().copied()))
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
        if !in_set("cargo-flags", word) {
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

/// What the text of a command shows that it runs.
#[derive(Debug, Default, Clone, Copy)]
struct Seen {
    tests: bool,
    /// Cargo, for something else than a test run.
    cargo: bool,
    /// A listed script.
    script: bool,
}

/// How deep a text can hold another one, as in `sh -c 'sh -c …'`.
const DEPTH: usize = 8;

fn look(run: &str) -> Result<(Vec<Call>, Seen), Unreadable> {
    let calls = shell::read(run)?;
    let mut seen = Seen::default();
    for call in &calls {
        look_at(&call.words, &mut seen, DEPTH)?;
    }
    Ok((calls, seen))
}

fn look_in(text: &str, seen: &mut Seen, depth: usize) -> Result<(), Unreadable> {
    let depth = depth.checked_sub(1).ok_or(Unreadable)?;
    for call in shell::read(text)? {
        look_at(&call.words, seen, depth)?;
    }
    Ok(())
}

fn look_at(mut words: &[String], seen: &mut Seen, depth: usize) -> Result<(), Unreadable> {
    loop {
        words = match words {
            [word, rest @ ..] if is_assignment(word) || in_set("keywords", word) => rest,
            // PowerShell.
            [name, is, rest @ ..] if name.starts_with('$') && is == "=" => rest,
            _ => break,
        };
    }
    let [program, arguments @ ..] = words else {
        return Ok(());
    };
    seen.script |= is_script(program);
    if has_row("data", program, arguments) {
        return Ok(());
    }
    if has_row("shell", program, arguments) {
        return look_at_shell(program, arguments, seen, depth);
    }
    if has_row("wrapper", program, arguments) {
        // `env -S` takes a whole command as one word.
        for text in arguments.iter().filter(|word| word.contains(' ')) {
            look_in(text, seen, depth)?;
        }
        if let Some(at) = arguments.iter().position(|word| is_known(word)) {
            look_at(&arguments[at..], seen, depth)?;
        }
        return Ok(());
    }
    if runs_tests(program, arguments) {
        seen.tests = true;
    } else if is_program(program, "cargo") {
        seen.cargo = true;
    } else if !is_known(program) {
        // The program can be a wrapper that the list does not have. Only a whole Cargo
        // or test command in its arguments counts, and no single word.
        for (at, word) in arguments.iter().enumerate() {
            let rest = &arguments[at + 1..];
            seen.tests |= !rest.is_empty() && runs_tests(word, rest) && !is_lone(word);
            seen.cargo |= is_program(word, "cargo")
                && !runs_tests(word, rest)
                && rest.first().is_some_and(|action| {
                    rows("cargo").any(|row| row.split(' ').next() == Some(action))
                });
        }
    }
    Ok(())
}

fn look_at_shell(
    program: &str,
    arguments: &[String],
    seen: &mut Seen,
    depth: usize,
) -> Result<(), Unreadable> {
    if program == "eval" {
        return look_in(&arguments.join(" "), seen, depth);
    }
    if arguments.iter().all(|word| word.starts_with('-')) {
        // It reads its commands from standard input.
        return Err(Unreadable);
    }
    seen.script |= arguments.iter().any(|word| is_script(word));
    for (at, pair) in arguments.windows(2).enumerate() {
        if pair[0].starts_with('-') && pair[0].contains(['c', 'C']) {
            let last = at + 2 == arguments.len();
            if last || pair[1].contains(char::is_whitespace) {
                look_in(&pair[1], seen, depth)?;
            }
            // PowerShell takes all words that follow. They have lost their quotes here,
            // so a text that cannot be read shows nothing.
            let _ = look_in(&arguments[at + 1..].join(" "), seen, depth);
        }
    }
    Ok(())
}

fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        let name = name.strip_suffix('+').unwrap_or(name);
        name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    })
}

fn is_script(word: &str) -> bool {
    let base = |path: &str| path.rsplit(['/', '\\']).next().map(str::to_owned);
    scripts().any(|(_, path)| base(word) == base(path) || base(&unescaped(word)) == base(path))
}

/// The word as `sh` reads it. The reader keeps a backslash before a letter.
fn unescaped(word: &str) -> String {
    word.replace('\\', "")
}

fn is_program(word: &str, program: &str) -> bool {
    let is = |word: &str| {
        let name = word.rsplit(['/', '\\']).next().unwrap_or(word);
        name.strip_suffix(".exe").unwrap_or(name) == program
    };
    // `$CARGO` and `${CARGO:-cargo}` are Cargo.
    is(word)
        || is(&unescaped(word))
        || program == "cargo"
            && word.starts_with('$')
            && word.to_ascii_lowercase().contains(program)
}

/// Whether the list says what the program does with its arguments.
fn is_known(word: &str) -> bool {
    let program = |sort: &str, at: usize| {
        rows(sort).any(|row| {
            let mut row = row.split(' ').skip(at);
            row.next().is_some_and(|program| is_program(word, program))
        })
    };
    is_program(word, "cargo")
        || is_script(word)
        || program("tests", 1)
        || ["target", "shell", "data"].iter().any(|s| program(s, 0))
}

/// Whether the program alone runs tests, so that its name can be plain data elsewhere.
fn is_lone(word: &str) -> bool {
    rows("tests").any(|row| {
        let mut row = row.split(' ').skip(1);
        row.next().is_some_and(|program| is_program(word, program)) && row.next().is_none()
    })
}

/// Whether a row `PROGRAM WORDS` of this sort has the command.
fn has_row(sort: &str, program: &str, arguments: &[String]) -> bool {
    let arguments: Vec<_> = arguments.iter().map(|word| unescaped(word)).collect();
    rows(sort).any(|row| {
        let mut row = row.split(' ');
        let named = row.next().is_some_and(|name| is_program(program, name));
        named && has_action(&arguments, &row.collect::<Vec<_>>())
    })
}

fn runs_tests(program: &str, arguments: &[String]) -> bool {
    let arguments: Vec<_> = arguments
        .iter()
        .take_while(|word| *word != "--")
        .map(|word| unescaped(word))
        .collect();
    let target = rows("target").any(|row| {
        row.split_once(' ').is_some_and(|(name, target)| {
            is_program(program, name) && arguments.iter().any(|word| word == target)
        })
    });
    target
        || rows("tests").any(|row| {
            let mut row = row.split(' ');
            let (Some(flag), Some(name)) = (row.next(), row.next()) else {
                return false;
            };
            is_program(program, name)
                && has_action(&arguments, &row.collect::<Vec<_>>())
                && !arguments.iter().any(|word| word == flag)
        })
}

/// Whether `action` is the program's subcommand. Options can precede it, and a word that
/// the shell expands.
fn has_action(arguments: &[String], action: &[&str]) -> bool {
    let mut value = false;
    for (at, word) in arguments.iter().enumerate() {
        let rest = &arguments[at..];
        if rest.len() >= action.len() && rest.iter().zip(action).all(|(word, want)| word == want) {
            return true;
        }
        if !(value || word.starts_with(['-', '+', '$'])) {
            return false;
        }
        value = !value && in_set("values", word);
    }
    action.is_empty()
}

#[cfg(test)]
mod tests;
