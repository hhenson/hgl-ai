//! The compile command list that builder, lander and receiver share, its classifier and
//! the selection of a plan (contracts/README.md, "Compile group gates"). [`digest`] is
//! the `classifier` of `req.builder.compile.v1`.

mod look;
mod shell;

use crate::adaptor::stamp::sha256_hex;
use look::look;
use shell::{Call, Unreadable};
use std::{collections::HashMap, sync::LazyLock};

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
/// | `tests FLAG PROGRAM WORDS` | Runs tests, unless it has FLAG. With `-` it always does. A program without WORDS makes another command unreadable that has its name as an argument. |
/// | `versions PROGRAMS` | Their names can go on with a version, as in `python3.14`. |
/// | `target PROGRAM WORDS` | Runs tests where any argument is one of WORDS. For `cmake` a target of `--build` alone counts. |
/// | `cmake-flags OPTIONS` | Options of `cmake --build DIRECTORY` that take no word. An option that none of these rows has makes it unreadable. |
/// | `cmake-values OPTIONS` | Those that take the next word. |
/// | `cmake-jobs OPTIONS` | Those with a count, which can be left out. |
/// | `cmake-targets OPTIONS` | Those that take targets, up to the next option. |
/// | `cmake-native OPTIONS` | Options after `--`, each perhaps with a count. |
/// | `keywords WORDS` | Shell words before a command. |
/// | `shell SORT PROGRAM` | Runs a file, or a text in its arguments. `watch` joins them to a text for `sh -c`, and with `-x` runs them as they are. An `alias` is refused. |
/// | `wrapper PROGRAM OPERANDS WORDS` | Runs the command after its options and this many operands, or after `--`. |
/// | `assigns PROGRAMS` | Wrappers that take `NAME=VALUE` after their options and `--`. Without this row or the next, such a word is the command. |
/// | `assigns-among PROGRAMS` | Wrappers that take `NAME=VALUE` among their options, up to `--`. |
/// | `assigns-not PROGRAM STARTS` | Among these, a word with such a start is the command, also with a `=`. |
/// | `values PROGRAM OPTIONS` | Options that take the next word. Shells go by their sort. `xargs -I` is left out, since it rewrites the command. |
/// | `ends PROGRAM OPTIONS` | After one of these, or after an operand that follows an option after the first operands, the arguments go to the test program. |
/// | `startup NAMES` | Variables with a file that a shell runs when it starts. |
/// | `pairs PROGRAM OPTIONS` | Options that take the next two words. |
/// | `flags PROGRAM OPTIONS` | Options that take none. |
/// | `optional PROGRAM OPTIONS` | Short options whose value is the rest of the word, if any: `-dx` is `-d` with `x`. |
/// | `stop PROGRAM OPTIONS` | Options after which the rest is a text or a file. |
/// | `exec PROGRAM WORDS` | Runs the command from each of these words to `;`, or to `+` after `{}`. |
/// | `launch PROGRAM WORDS` | Unreadable: it runs a program that the text does not show, such as that of a package. |
/// | `packages PROGRAM WORDS` | Its arguments are packages, also with a version, as in `pytest>=7,<8`. |
/// | `data PROGRAM WORDS` | Its arguments are never a command. |
/// | `holds PROGRAM STARTS` | An argument with such a start can hold a command, so it makes the `data` row unreadable. A letter is a short option, also among others. |
/// | `unclear PROGRAMS` | Unreadable, unless a `data` row has the command. |
///
/// A `pin` is the SHA-256 of the file's exact bytes. Add the new one before the script
/// changes, and remove the old one once no published base has it.
pub const LIST: &str = "\
rules 25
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
tests - pythonw -m unittest
tests - pythonw -m pytest
tests - py -m unittest
tests - py -m pytest
tests - pypy -m unittest
tests - pypy -m pytest
tests - coverage run -m unittest
tests - coverage run -m pytest
versions python pip pypy coverage
tests - npm test
tests - npm t
tests - npm tst
tests - npm tes
tests - npm run test
tests - npm run-script test
tests - npm rum test
tests - npm urn test
tests - npm install-test
tests - npm it
tests - npm install-ci-test
tests - npm cit
tests - npm clean-install-test
tests - npm sit
tests - yarn test
tests - yarn run test
tests - pnpm test
tests - pnpm t
tests - pnpm run test
tests - bun test
tests - deno test
tests - dotnet test
tests - swift test
tests - ctest
tests - pytest
tests - py.test
tests - jest
tests - vitest
tests - mocha
tests - yarn jest
tests - yarn vitest
tests - yarn mocha
tests - yarn run jest
tests - yarn run vitest
tests - yarn run mocha
tests - pnpm jest
tests - pnpm vitest
tests - pnpm mocha
target make test check
target ninja test check
target cmake test check RUN_TESTS Experimental ExperimentalTest ExperimentalMemCheck Nightly NightlyTest NightlyMemCheck NightlyMemoryCheck Continuous ContinuousTest ContinuousMemCheck
cmake-flags --clean-first -v --verbose
cmake-values --config
cmake-jobs -j --parallel
cmake-targets -t --target
cmake-native -j -k -l -v
keywords if then else elif do while until !
shell sh sh
shell sh bash
shell sh dash
shell sh zsh
shell pwsh pwsh
shell pwsh powershell
shell cmd cmd
shell eval eval
shell pwsh-eval iex
shell pwsh-eval invoke-expression
shell source source
shell source .
shell trap trap
shell alias alias
shell watch watch
wrapper env 0
wrapper timeout 1
wrapper time 0
wrapper nice 0
wrapper nohup 0
wrapper exec 0
wrapper command 0
wrapper builtin 0
wrapper sudo 0
wrapper stdbuf 0
wrapper xargs 0
wrapper caffeinate 0
wrapper rustup 1 run
wrapper flock 1
wrapper call 0
wrapper cmake 0 -E env
wrapper hgl-ai -- cap
assigns env
assigns-among sudo cmake
assigns-not sudo / =
values sh -o +o -O +O
startup BASH_ENV ENV
flags sh - --login --norc --noprofile --posix --noediting --verbose --restricted
optional watch -d
values watch -n --interval -q --equexit -s --shotsdir --differences
flags watch -b --beep -c --color -C --no-color --differences -e --errexit -g --chgexit -p --precise -r --no-rerun -t --no-title -w --no-wrap -x --exec
values pwsh -executionpolicy -ep -ex -workingdirectory -wd -outputformat -inputformat -windowstyle -version
flags pwsh -noprofile -nop -noninteractive -nologo -noexit -login -sta -mta
stop pwsh -command -c -file -f
values env -u --unset -C --chdir
flags env - -i --ignore-environment -0 --null -v --debug
stop env -S --split-string
values timeout -k --kill-after -s --signal
flags timeout -f --foreground -p --preserve-status -v --verbose
values time -o -f --output --format
flags time -p -v -l -a --portability --verbose --append
values nice -n --adjustment
values exec -a
flags exec -c -l
flags command -p
values sudo -u --user -g --group -h --host -p --prompt -C -D --chdir -R --chroot -T -U -r -t
flags sudo -n --non-interactive -E --preserve-env -H --set-home -k -S --stdin
values stdbuf -i --input -o --output -e --error
values xargs -n --max-args -P --max-procs -L --max-lines -s --max-chars -d --delimiter -E -a --arg-file
flags xargs -0 --null -r --no-run-if-empty -t --verbose -x --exit -p
values caffeinate -t -w
flags caffeinate -d -i -m -s -u
flags rustup --install
values flock -w --timeout --wait -E --conflict-exit-code
flags flock -s --shared -x -e --exclusive -u --unlock -n --nb --nonblock -o --close -F --no-fork --verbose
values cmake --unset --modify
values cargo --config -C -Z --color --explain
flags cargo --locked --offline --frozen -v -vv --verbose -q --quiet -V --version -h --help --list
values cross --config -C -Z --color --explain
flags cross --locked --offline --frozen -v -vv --verbose -q --quiet -V --version -h --help --list
values go -C -run -bench -benchtime -blockprofile -blockprofilerate -count -covermode -coverpkg -coverprofile -cpu -cpuprofile -exec -fuzz -fuzzminimizetime -fuzztime -list -memprofile -memprofilerate -mutexprofile -mutexprofilefraction -o -outputdir -p -parallel -shuffle -skip -timeout -trace -vet -asmflags -buildmode -compiler -gccgoflags -gcflags -installsuffix -ldflags -mod -modfile -overlay -pgo -pkgdir -tags -toolexec
ends go -args
values python -W -X
flags python -m -c -b -d -i -q -s -u -v -x -B -E -I -O -P -S
values python3 -W -X
flags python3 -m -c -b -d -i -q -s -u -v -x -B -E -I -O -P -S
flags pip -q --quiet -v --verbose --disable-pip-version-check --isolated
flags apt-get -y --yes -q -qq
values npm -C --prefix -w --workspace --loglevel --registry --cache --userconfig --globalconfig --scope --omit --include --tag --otp --node-options
flags npm -s --silent -q --quiet -d -g --global -y --yes -f --force --json -l --long --verbose --if-present --ignore-scripts --workspaces -ws --include-workspace-root --offline --prefer-offline --foreground-scripts
values pnpm -C --dir -F --filter --loglevel --reporter
flags pnpm -r --recursive -w --workspace-root -s --silent --if-present --parallel --stream
values yarn --cwd
flags yarn -s --silent
values git -C --git-dir --work-tree --namespace
flags git -p -P --paginate --bare --version --literal-pathspecs -q --quiet --cached --recursive
values make -C --directory -f --file --makefile -I --include-dir -o --old-file -W
values ninja -C -f -j -k -l -d -t -w
exec find -exec -execdir -ok -okdir
values find -amin -anewer -atime -cmin -cnewer -context -ctime -D -f -files0-from -flags -fls -fprint -fprint0 -fstype -gid -group -ilname -iname -inum -ipath -iregex -iwholename -links -lname -maxdepth -mindepth -mmin -mnewer -mtime -name -newer -path -perm -regex -regextype -samefile -size -type -uid -used -user -wholename -xattrname -xtype
pairs find -fprintf
flags find -H -L -P -E -X -d -s -x -a -and -o -or -not -daystart -delete -depth -empty -executable -false -follow -ls -mount -nogroup -noleaf -nouser -print -print0 -prune -quit -readable -true -writable -xdev
launch npm exec
launch npm x
launch npx
launch pnpm exec
launch pnpm dlx
launch pnpx
launch yarn exec
launch yarn dlx
launch bun x
launch bunx
launch uv run
launch uv tool run
launch uvx
launch poetry run
launch pipenv run
launch pipx run
launch bundle exec
packages pip install
packages pip3 install
packages python -m pip install
packages python3 -m pip install
packages uv add
packages uv pip install
packages npm install
packages npm i
packages npm add
packages pnpm install
packages pnpm add
packages yarn add
packages brew install
packages apt-get install
data command -v
data command -V
data which
data type
data cmake -E echo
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
data git --version
data git add
data git apply
data git cat-file
data git checkout
data git clone
data git describe
data git diff
data git fetch
data git hash-object
data git init
data git log
data git ls-files
data git restore
data git rev-parse
data git show
data git status
data git switch
data git submodule init
data git submodule status
data git submodule sync
data git submodule update
data chmod
data ls
data touch
data ln
data tar
data head
data tail
data wc
data diff
data cmp
data sha256sum
data shasum
data shellcheck
holds git c u --conf --up ext::
holds tar I F --to-c --ch --us --info --new-v --rsh --rmt
unclear git start setsid coproc start-process saps start-job sajb
";

/// The shell that runs a step's command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shell {
    Sh,
    PowerShell,
}

impl Shell {
    /// Derive the shell from the platform whose `run` was selected.
    pub fn for_platform(platform: &str) -> Self {
        match platform.split('-').next() {
            Some("windows") => Self::PowerShell,
            _ => Self::Sh,
        }
    }
}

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
    #[error("compile step {0} goes on in the background")]
    Background(String),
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

/// Select the producers and, once each, the steps that they need, in recipe order,
/// with `sh` as their shell.
///
/// Give the steps that this gate would run, in recipe order: the caller applies the
/// filters of platform, architecture, commands, triggers and paths, and keeps the needs
/// for tools, sources, SDKs and git. A need for a resource is refused.
pub fn select(steps: &[Step<'_>]) -> Result<Vec<Selected>, Refused> {
    select_as(steps, Shell::Sh)
}

/// Select with the shell of the platform whose `run` was taken.
pub fn select_as(steps: &[Step<'_>], shell: Shell) -> Result<Vec<Selected>, Refused> {
    let mut chosen = Vec::with_capacity(steps.len());
    for (at, step) in steps.iter().enumerate() {
        if steps[..at].iter().any(|earlier| earlier.name == step.name) {
            return Err(Refused::Repeated(step.name.to_owned()));
        }
        chosen.push(
            step.classify_as(shell)?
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
                chosen[found] = Some(steps[found].prerequisite_as(shell)?);
            }
        }
    }
    let selected = chosen.into_iter().enumerate();
    Ok(selected
        .filter_map(|(index, command)| command.map(|command| Selected { index, command }))
        .collect())
}

impl Step<'_> {
    /// Classify the step as `sh` while selecting producers.
    pub fn classify(&self) -> Result<Option<Command>, Refused> {
        self.classify_as(Shell::Sh)
    }

    /// Classify with the shell of the platform whose `run` was taken. `None` is a step
    /// that is no candidate, and that the build leaves out.
    ///
    /// A mark decides the kind of a command and vouches for what its text does not show,
    /// such as a script of its own or a variable that names a program. It permits no
    /// command that visibly runs tests, none whose text cannot be read, none that goes on in
    /// the background, and replaces no pin of a listed script. Shell arguments (`$1`), what `xargs` adds or replaces, the
    /// escapes of `env -S` and the value of an expansion are not followed: where they can
    /// change a subcommand, a target or a script, the text cannot be read.
    pub fn classify_as(&self, shell: Shell) -> Result<Option<Command>, Refused> {
        let name = || self.name.to_owned();
        let named = self.cargo_parser || matches!(self.name, "compile" | "build" | "pack");
        let candidate = named || self.mark.is_some();
        let Ok((calls, seen)) = look(self.run, shell) else {
            let run = look::folded(self.run);
            let hint = run.contains("cargo") || scripts().any(|(_, s)| run.contains(s));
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
        if seen.background && (candidate || seen.cargo || seen.script) {
            return Err(Refused::Background(name()));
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

    /// Classify as `sh` a step that a selected one needs.
    pub fn prerequisite(&self) -> Result<Command, Refused> {
        self.prerequisite_as(Shell::Sh)
    }

    /// Classify with the platform's shell a step that a selected one needs. It has to run,
    /// so one that is no candidate is refused too.
    pub fn prerequisite_as(&self, shell: Shell) -> Result<Command, Refused> {
        self.classify_as(shell)?.ok_or_else(|| {
            let name = self.name.to_owned();
            match look(self.run, shell) {
                Err(Unreadable) => Refused::Unreadable(name),
                Ok((_, seen)) if seen.tests => Refused::RunsTests(name),
                Ok((_, seen)) if seen.background => Refused::Background(name),
                Ok(_) => Refused::Unclassified(name),
            }
        })
    }
}

/// The rows of one sort, without its name.
fn rows(sort: &str) -> impl Iterator<Item = &'static str> + use<> {
    static ROWS: LazyLock<HashMap<&str, Vec<&str>>> = LazyLock::new(|| {
        let mut sorts: HashMap<_, Vec<_>> = HashMap::new();
        for (sort, row) in LIST.lines().filter_map(|row| row.split_once(' ')) {
            sorts.entry(sort).or_default().push(row);
        }
        sorts
    });
    ROWS.get(sort).into_iter().flatten().copied()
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

#[cfg(test)]
mod tests;
