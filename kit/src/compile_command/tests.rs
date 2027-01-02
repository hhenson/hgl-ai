use super::*;

const MARKS: [Kind; 3] = [Kind::Check, Kind::Build, Kind::Suites];

fn step(run: &str) -> Step<'_> {
    Step {
        unit: "demo",
        name: "step",
        run,
        cwd: ".",
        mark: None,
        cargo_parser: false,
        needs: &[],
    }
}

fn marked(run: &str, mark: Kind) -> Step<'_> {
    Step {
        mark: Some(mark),
        ..step(run)
    }
}

fn parsed(run: &str) -> Step<'_> {
    Step {
        cargo_parser: true,
        ..step(run)
    }
}

fn kind(step: Step<'_>) -> Result<Option<Kind>, Refused> {
    Ok(step.classify()?.map(|command| command.kind))
}

fn kind_as(step: Step<'_>, shell: Shell) -> Result<Option<Kind>, Refused> {
    Ok(step.classify_as(shell)?.map(|command| command.kind))
}

#[test]
fn a_backslash_continues_only_sh_lines() {
    for run in ["cargo build \\\n  --locked", "cargo build \\\r\n  --locked"] {
        assert_eq!(
            kind(marked(run, Kind::Build)),
            Ok(Some(Kind::Build)),
            "{run}"
        );
        assert_eq!(
            kind_as(marked(run, Kind::Build), Shell::for_platform("windows")),
            Err(Refused::Unreadable("step".into())),
            "{run}"
        );
    }

    for run in ["echo C:\\out\\\ncargo test", "echo C:\\out\\\r\ncargo test"] {
        assert_eq!(kind(marked(run, Kind::Build)), Ok(Some(Kind::Build)));
        let shell = Shell::for_platform("windows-x86_64");
        assert_eq!(
            kind_as(marked(run, Kind::Build), shell),
            Err(Refused::Unreadable("step".into())),
            "{run}"
        );
        assert_eq!(
            marked(run, Kind::Build).prerequisite_as(shell),
            Err(Refused::Unreadable("step".into())),
            "{run}"
        );
    }

    let continued = [marked("cargo build \\\n  --locked", Kind::Build)];
    assert_eq!(select(&continued).unwrap().len(), 1);
    assert_eq!(
        select_as(&continued, Shell::PowerShell),
        Err(Refused::Unreadable("step".into()))
    );

    let nested = "pwsh -Command 'echo C:\\out\\\ncargo test'";
    assert_eq!(
        kind(marked(nested, Kind::Build)),
        Err(Refused::Unreadable("step".into()))
    );

    for run in [
        "iex 'echo C:\\out\\\ncargo test'",
        "Invoke-Expression 'echo C:\\out\\\ncargo test'",
        "iex -Command 'echo C:\\out\\\ncargo test'",
        "pwsh -Command 'iex '\\''echo C:\\out\\\ncargo test'\\'''",
    ] {
        assert_eq!(
            kind(marked(run, Kind::Build)),
            Err(Refused::Unreadable("step".into())),
            "{run}"
        );
        assert_eq!(
            kind_as(marked(run, Kind::Build), Shell::PowerShell),
            Err(Refused::Unreadable("step".into())),
            "{run}"
        );
    }
    for run in [
        "eval 'cargo build \\\n  --locked'",
        "iex 'cargo build --locked'",
    ] {
        assert_eq!(kind(marked(run, Kind::Build)), Ok(Some(Kind::Build)));
    }
}

#[test]
fn each_row_can_be_read() {
    for row in LIST.lines() {
        let words: Vec<_> = row.split(' ').collect();
        let good = match words[0] {
            "rules" => words.len() == 2 && words[1].parse::<u32>().is_ok(),
            "command" => {
                let (want, text) = row["command ".len()..].split_once(' ').unwrap();
                let want = Kind::parse(want);
                want.is_some() && kind(step(text)) == Ok(want)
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
            "tests" => words.len() >= 3 && words[1].starts_with('-'),
            "target" => words.len() >= 3,
            "cmake-flags" | "cmake-values" | "cmake-jobs" | "cmake-targets" | "cmake-native" => {
                words.len() >= 2 && words[1..].iter().all(|flag| flag.starts_with('-'))
            }
            "assigns-not" => words.len() >= 3 && in_set("assigns-among", words[1]),
            "shell" => words.len() == 3,
            "wrapper" => words.len() >= 3 && (words[2] == "--" || words[2].parse::<u8>().is_ok()),
            "values" | "optional" | "ends" | "flags" | "stop" | "exec" | "pairs" => {
                words.len() >= 3 && words[2..].iter().all(|flag| flag.starts_with(['-', '+']))
            }
            "holds" => {
                words.len() >= 3 && rows("data").any(|row| row.split(' ').next() == Some(words[1]))
            }
            "keywords" | "startup" | "data" | "versions" | "packages" | "launch" | "assigns"
            | "assigns-among" | "unclear" => words.len() >= 2,
            _ => false,
        };
        assert!(good, "{row}");
    }
}

#[test]
fn the_digest_is_of_the_list_bytes() {
    assert_eq!(digest(), sha256_hex(LIST.as_bytes()));
    assert_eq!(check_digest(&digest()), Ok(()));
    for other in [String::new(), digest().to_uppercase(), sha256_hex(b"abc")] {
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
        ("cargo build --release --locked\n", Kind::Build),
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
        "cargo build >log",
        "cargo fmt --check --all",
        "cd sub && /opt/bin/cargo build",
        "cargo.exe build --quiet",
        "env -u X RUSTFLAGS=-g cargo build",
        "sh -ec 'cargo build'",
        "pwsh -NoProfile -Command cargo build",
        "\"$CARGO\" build",
        "if true; then cargo build; fi",
        "hgl-ai cap --memory 4G -- cargo build",
        "container run image cargo build",
    ] {
        assert_eq!(kind(step(run)), Err(refused()), "{run}");
    }
    for run in ["sh report.sh", "echo cargo", "command -v cargo", "true"] {
        assert_eq!(kind(step(run)), Ok(None), "{run}");
        assert_eq!(step(run).prerequisite(), Err(refused()), "{run}");
        assert_eq!(kind(parsed(run)), Err(refused()), "{run}");
        for name in ["compile", "build", "pack"] {
            let named = Step { name, ..step(run) };
            assert_eq!(kind(named), Err(Refused::Unclassified(name.into())));
        }
    }
}

const TEST_RUNS: &[&str] = &[
    "cargo test",
    "cargo test>log",
    "cargo test >log 2>&1",
    "cargo test # --no-run",
    "cargo test -- --no-run",
    "cargo test > --no-run",
    "cargo te\\st",
    "cargo t --locked",
    "cargo bench",
    "cargo nextest run",
    "cargo +nightly miri test",
    "cargo --locked --config net.offline=true test",
    "cargo \"$toolchain\" test",
    "${CARGO:-cargo} test",
    "# cargo test --no-run\ncargo test",
    "cargo \\\n  test",
    "sh -c 'cargo test'",
    "bash -o pipefail -ec \"cargo test | tee log\"",
    "pwsh -ExecutionPolicy Bypass -Command cargo test",
    "eval cargo test",
    "x=$(cargo test)",
    "echo \"$(cargo test)\"",
    "{ cargo test; }",
    "(cargo test)",
    "run() { cargo test; }; run",
    "if cargo test; then true; fi",
    "FOO=1 timeout 60 /opt/bin/cargo test",
    "env -S 'cargo test'",
    "rustup run stable cargo test",
    "hgl-ai cap -- cargo test",
    "other-wrapper cargo test",
    "other-wrapper sh -c 'cargo test'",
    "other-wrapper lock bash -o pipefail -ec 'cargo test'",
    "other-wrapper pwsh -NoProfile -c 'cargo test'",
    "trap 'cargo test' EXIT",
    "trap -- 'cargo test' EXIT",
    "trap -- '-cleanup || cargo test' EXIT",
    "trap -- '-p; cargo test' EXIT",
    "find . -exec sh -c 'true' \\; -exec cargo test \\;",
    "find . -exec sh -c 'true' _ {} + -exec sh -c 'cargo test' \\;",
    "other-wrapper --entrypoint bash -e A=b image cargo test",
    "other-wrapper --entrypoint bash -e A=b image sh -c 'cargo test'",
    "other-wrapper --entrypoint bash -c 512 image cargo test",
    "other-wrapper lock sh -c 'echo \"$@\"' _ cargo test",
    "find . -name sh -ctime 0 -exec cargo test \\;",
    "find . -name sh -ctime 0 -execdir sh -c 'cargo test' \\;",
    "find . -exec echo {} + -exec cargo test \\;",
    "find . -perm -u+x -mtime -1 -exec cargo test \\;",
    "find . -name '-exec' -exec cargo test \\;",
    "find . -name -print -exec cargo test \\;",
    "find . -fprintf log -exec -exec cargo test \\;",
    "find . -name '-exec' -o -exec cargo test \\;",
    "find . -newermt 2024-01-01 -exec cargo test \\;",
    "other-wrapper find . -name sh -ctime 0 -exec cargo test \\;",
    "x=-exec; find . $x cargo test \\;",
    "x=';'; find . -exec echo $x -exec cargo test \\;",
    "Cargo.EXE test",
    "CARGO test",
    "C:\\bin\\Cargo.Exe test",
    "cargo.exe. test",
    "SH -c 'cargo test'",
    "Env cargo test",
    "PyTest",
    "npm.cmd test",
    "cmd /C \"cargo test\"",
    "cmd.exe /C \"cargo test\"",
    "CMD.EXE /d /s /c cargo test",
    "cmd //c \"cargo test\"",
    "cmd /Ccargo test",
    "cmd /C \"echo a & cargo test\"",
    "cmd /C call pytest",
    "cmd /C \"C:\\bin\\cargo.exe test\"",
    "other-wrapper cmd /C \"cargo test\"",
    "other-wrapper cmd /C pytest",
    "pwsh -Command iex pytest",
    "Invoke-Expression pytest",
    "npm t",
    "npm tst",
    "npm run test",
    "npm run-script test",
    "npm rum test",
    "npm urn test",
    "npm install-test",
    "npm it",
    "npm cit",
    "npm run --silent test",
    "npm run -w part test",
    "npm -w part test",
    "npm --prefix sub run-script test",
    "yarn test",
    "pnpm run test",
    "dotnet test",
    "cargo nextest --no-pager run",
    "other-wrapper 'cargo test'",
    "other-wrapper --run='cargo +nightly test -q'",
    "other-wrapper 'pytest -q'",
    "awk 'BEGIN { system(\"cargo test\") }'",
    "python3 -c 'system(\"cargo test\")'",
    "sed '1e cargo test' file",
    "sed 's/x/cargo test/e' file",
    "make CHECK='cargo test' all",
    "npm --loglevel info run-script test",
    "npm --loglevel=info test",
    "npm run --loglevel info test",
    "npm --silent false test",
    "npm -w build test",
    "cargo -C build test",
    "cargo -Cbuild -qv test",
    "go -C build test ./...",
    "python3 -W error -m pytest",
    "pnpm other cargo test",
    "make all cargo test",
    "awk 'BEGIN { system(\"pytest 2>&1\") }'",
    "other-wrapper 'cargo \\\n test'",
    "watch 'cargo te\\\nst'",
    "other-wrapper 'cargo te\\\nst'",
    "watch 'car\\\ngo test'",
    "other-wrapper 'car\\\ngo test'",
    "watch 'cargo te\\st'",
    "other-wrapper 'cargo te\\st'",
    "watch \"cargo te''st\"",
    "other-wrapper \"cargo te''st\"",
    "watch 'car\"\"go \"test\"'",
    "other-wrapper 'car\"\"go \"test\"'",
    "python3 -c 'run(\"cargo\",\"test\")'",
    "other-wrapper 'run(\"cargo\",\"test\")'",
    "yarn jest",
    "yarn run vitest",
    "pnpm mocha",
    "cargo nextest r\\un",
    "watch 'py\\\ntest'",
    "other-wrapper 'py\\\ntest'",
    "watch 'pytest&&true'",
    "other-wrapper 'pytest&&true'",
    "watch 'true;pytest'",
    "other-wrapper 'true;pytest'",
    "watch 'pytest|cat'",
    "other-wrapper 'pytest|cat'",
    "watch '(pytest)'",
    "other-wrapper '(pytest)'",
    "watch 'pytest>log'",
    "other-wrapper 'pytest>log'",
    "watch 'pytest>=7,<8'",
    "other-wrapper 'pytest>=7,<8'",
    "watch 'py\"\"test'",
    "other-wrapper 'py\"\"test'",
    "other-wrapper '[\"pytest\"]'",
    "pip install 'pytest&&true'",
    "pip download 'pytest>=7'",
    "flock lock cargo test",
    "find . -name '-exec' -o -exec pytest \\;",
    "flock -n -w 5 lock sh -c 'cargo test'",
    "flock lock -c 'cargo test'",
    "C:\\bin\\cargo.exe test",
    "$out = cargo test",
    "python3 -m unittest",
    "python -m pytest",
    "python3 -munittest",
    "python3 -Bm pytest -q",
    "timeout 5 pytest",
    "env -u test cargo test",
    "env -utest -- A=b a.b=c cargo test",
    "env -vS '-u test cargo' test",
    "env --split-string='cargo test'",
    "timeout -s KILL --kill-after=5 60 cargo test",
    "nice -n 5 stdbuf -oL cargo test",
    "sudo -u echo cargo test",
    "/usr/bin/time -o log cargo test",
    "time -p cargo test",
    "time A=b cargo test",
    "time A=b/c cargo test",
    "time ! cargo test",
    "timeout 5 a=b/cargo test",
    "/usr/bin/time a=b/cargo test",
    "find . -exec a=b/cargo test \\;",
    "sudo -n A=b cargo test",
    "cmake -E env A=b cargo test",
    "cmake -E env A=b -- cargo test",
    "cmake -E env A=b --unset=C pytest",
    "cmake -E env -- a=b/cargo test",
    "sudo A=b -u root pytest",
    "sudo A=b -u root /opt/build=1/cargo test",
    "sudo /opt/build=1/cargo test",
    "sudo -n /opt/build=1/pytest",
    "sudo ./a=b -u root pytest",
    "cmake -E env /opt/a=b pytest",
    "env /opt/a=b pytest",
    "sudo A=b -- a=b/cargo test",
    "env -- a=b/c pytest",
    "env ./a=b cargo test",
    "cmake -E env --unset=A sh -c 'cargo test'",
    "sh -oc pipefail 'cargo test'",
    "powershell -File x.ps1; pwsh -c 'cargo test'",
    "make -- test",
    "make -C dir -- test",
    "cargo --locked -- test",
    "make -j 8 all test",
    "go test ./...",
    "ctest --output-on-failure",
    "pytest --junitxml -",
    "pytest -",
    "python3 -m pytest --junitxml -",
    "npm test -",
    "ctest -O -",
    "go test -run -c ./...",
    "go test --run -c ./...",
    "go test -test.run -c",
    "go test -cpuprofile -c",
    "go test -args -test.outputdir -c",
    "go test ./... --args -c",
    "go test -v ./a -v b -c",
    "go test -- -c",
    "python3.14 -m unittest.__main__",
    "python3 -m pytest.__main__ -q",
    "python3 -Bmunittest.__main__",
    "coverage run -m unittest.__main__",
    "other-wrapper python3 -m unittest.__main__",
    "py.test",
    "/usr/bin/python3.14 -m unittest",
    "python3.11 -m pytest",
    "python3.13t -Bm unittest",
    "python2.7 -munittest",
    "Python3.14.exe -m unittest",
    "python3-dbg -m unittest",
    "timeout 5 python3.14 -W error -m unittest",
    "other-wrapper python3.14 -m unittest",
    "watch 'python3.14 -m unittest'",
    "other-wrapper 'python3.14 -m unittest'",
    "py -3.14 -m unittest",
    "pypy3.10 -m pytest",
    "python3 -m coverage run -m unittest",
    "watch cargo test",
    "watch -x cargo test",
    "watch pytest",
    "watch -x pytest",
    "watch -n 5 -- /usr/bin/pytest",
    "watch PyTest.exe",
    "watch py\\test",
    "watch ctest --output-on-failure",
    "watch -tn5 --differences=permanent pytest",
    "watch -dx echo '&&' cargo test",
    "watch -tdx echo '&&' cargo test",
    "watch -xd cargo test",
    "watch -xdt sh -c 'echo && cargo test'",
    "py\\test",
    "./py\\test",
    "c\\test",
    "timeout 5 py\\test -q",
    "watch -n 1 -x sh -c 'cargo test'",
    "watch sh -c pytest",
    "watch echo a '&&' cargo test",
    "cmake --build out --target test",
    "cmake --build out --target test/",
    "cmake --build out --target test/.",
    "cmake --build out --target test/sub/..",
    "cmake --build out --target CMakeFiles/test.util",
    "cmake --build out --target sub/CMakeFiles/test.util",
    "cmake --build out --target sub\\test",
    "cmake --build out --target \"sub\\test\"",
    "cmake --build out --target te\\st",
    "cmake --build out --target .\\test",
    "cmake --build out --target test\\.",
    "cmake --build out --target test\\sub\\..",
    "cmake --build out --target CMakeFiles\\test.util",
    "cmake --build out --target=sub\\test",
    "cmake --build out -- CMakeFiles/test.util",
    "cmake --build out -- sub\\test",
    "cmake --build out --config Release -j 8 --target all test",
    "cmake --build out --target all --target test",
    "cmake --build out --target=test",
    "cmake --build out -t test",
    "cmake --build \"$dir\" --target test",
    "cmake --build out --target sub/test",
    "cmake --build out --target test/fast",
    "cmake --build out --target 'all;test'",
    "cmake --build out --target check",
    "cmake.exe --build out --target run_tests",
    "cmake --build out --target ExperimentalTest",
    "cmake --build out -- -j8 test",
    "cmake -E env A=b cmake --build out --target test",
    "other-wrapper cmake --build out --target test",
    "other-wrapper 'cmake --build out --target test'",
    "ninja -C out check",
    "ninja -C out test/",
    "ninja -C out .\\test",
    "ninja -C out sub\\test",
    "ninja -C out CMakeFiles/test.util",
    "make test/fast",
];

/// These also build, so an unmarked step is no test step to leave out.
const MIXED_RUNS: &[&str] = &[
    "cargo build --release && cargo test",
    "cargo test --no-run && cargo test",
    "cargo test\r\ncargo build --no-run",
    "cargo build && make test",
    "env -u test cargo build && cargo test",
    "sh -c 'cargo build; cargo test'",
    "sh pack.sh && cargo test",
];

#[test]
fn a_mark_permits_no_test_run() {
    let refused = || Refused::RunsTests("step".into());
    for run in TEST_RUNS.iter().chain(MIXED_RUNS) {
        for mark in MARKS {
            assert_eq!(kind(marked(run, mark)), Err(refused()), "{run}");
            assert_eq!(marked(run, mark).prerequisite(), Err(refused()), "{run}");
        }
        assert_eq!(kind(parsed(run)), Err(refused()), "{run}");
        assert_eq!(step(run).prerequisite(), Err(refused()), "{run}");
    }
}

#[test]
fn only_a_step_with_nothing_but_tests_is_left_out() {
    for run in TEST_RUNS {
        assert_eq!(kind(step(run)), Ok(None), "{run}");
    }
    for run in MIXED_RUNS {
        let refused = Refused::RunsTests("step".into());
        assert_eq!(kind(step(run)), Err(refused), "{run}");
    }
}

#[test]
fn a_mark_classifies_what_the_list_does_not() {
    for run in [
        "sh build-test-programs.sh",
        "set -e\ncargo test --locked --no-run --message-format=json",
        "cargo test \\\n  --locked \\\n  --no-run",
        "cargo test 2>&1 --no-run",
        "cargo test --no-run>log",
        "# then cargo test\ncargo build --profile test -p demo",
        "cargo --locked build --profile test",
        "cargo build --test contracts --quiet",
        "cargo build -p pytest",
        "cargo build # not cargo test",
        "echo cargo test; cargo build",
        "echo 'then cargo test' && cargo build",
        "pip install pytest",
        "pip install bash zsh",
        "pip -q install pytest",
        "pip3.12 install 'pytest>=7'",
        "python3.14 -m pip install 'pytest>=7' jest",
        "sudo pip install pytest",
        "apt-get -y install mocha",
        "which pytest",
        "python3.14 gen.py",
        "python3.14 -m venv test",
        "watch -n 5 cargo build",
        "go test -run x -c ./...",
        "go test -v ./a ./b -c -args -v",
        "go test -c -run \"$name\"",
        "go test -run 'Test[AB]' -c",
        "go test -run \"$name\" -c",
        "go test -run='Test[AB]' -c",
        "go test -C \"$dir\" -c",
        "go -C \"$dir\" test -c",
        "go test -run 'a b $c' -c",
        "cargo test --config 'build.rustflags=[\"-g\"]' --no-run",
        "cargo test --config='build.rustflags=[\"-g\"]' --no-run",
        "cargo test --config \"$config\" --no-run",
        "cargo --config 'build.rustflags=[\"-g\"]' build",
        "sh -c 'go test -run \"$x\" -c'",
        "sh -c \"go test -run 'Test[AB]' -c\"",
        "watch -x go test -run '$x' -c",
        "watch --exec go test -run 'Test[AB]' -c",
        "watch -n 5 \"go test -run 'Test[AB]' -c\"",
        "watch 'go test -run \"$x\" -c'",
        "watch echo cargo test",
        "watch -x echo 'a; cargo test'",
        "watch -xd echo '&&' cargo test",
        "watch -d -x echo '&&' cargo test",
        "watch -dx cargo build",
        "C:\\Tools\\git.exe status",
        "'C:\\Program Files\\Git\\cmd\\git.exe' rev-parse HEAD",
        "tools\\git.exe status",
        "cargo test --no-run --config \"$config\"",
        "npm run test.__main__",
        "sh -c 'echo \"$1\"' _ BASH_ENV=pack.sh",
        "sh -c 'echo \"$1\"' _ 'BASH_ENV=$(cargo test)'",
        "python3 -m pip.__main__ install pytest",
        "BASH_ENV=./env.sh bash -c 'cargo build'",
        "echo BASH_ENV=pack.sh",
        "other-wrapper lock sh -c 'cargo build'",
        "flock lock sh -c 'echo \"$@\"' _ bash -x",
        "flock lock sh -c 'echo \"$@\"' _ cargo test",
        "flock lock sh -c 'echo \"$@\"' _ sh pack.sh",
        "trap 'rm -rf out' EXIT; cargo build",
        "trap - EXIT; cargo build",
        "trap -- - EXIT; cargo build",
        "trap -p EXIT; cargo build",
        "trap; alias; cargo build",
        "flock lock sh -c 'echo \"$@\"' _ + bash -x",
        "flock lock sh -c 'echo \"$@\"' _ ';' bash -x",
        "git -C \"$dir\" rev-parse HEAD && cargo build",
        "git --no-pager log -1",
        "git --version",
        "git clone --depth 1 https://host/a dir",
        "git fetch origin main",
        "git submodule update --init --recursive",
        "git log --grep 'cargo test'",
        "tar -czf out.tar.gz pack.sh",
        "tar xf a.tar -C \"$dir\"",
        "cmd /C \"cargo build\"",
        "cmd /C echo cargo test",
        "cmd /C build.bat",
        "Cargo.EXE build",
        "npm install pytest",
        "npm run build",
        "npm run -w part build",
        "npm ci",
        "pip install 'pytest>=7'",
        "sed -i 's/a b/c d/' file",
        "awk '{ print \"a b\" }' file",
        "dotnet build",
        "npm -w test run build",
        "npm --workspace test ci",
        "npm --loglevel info run build",
        "npm run build -- test",
        "pnpm --filter test run build",
        "git -C status status",
        "git --git-dir=a -C test log",
        "pnpm install jest",
        "cargo --unknown build",
        "cargo -C test build",
        "python3 -m venv test",
        "go -C test build",
        ". ./env.sh\ncargo build",
        "pip install 'pytest>=7,<8'",
        "python3 -m pip install 'pytest[a,b]>=7,<8' 'jest~=1.0'",
        "pip install 'pytest==7.*'",
        "sudo pip3 install 'pytest!=7'",
        "uv pip install 'pytest>7'",
        "uv add 'pytest<8'",
        "pip install sh 'requests==2.32.3' --no-deps",
        "pip install cargo 'requests>=2' test",
        "pip install cargo 'requests[a]>=2' test",
        "uv add bash 'requests>=2' -c",
        "npm install jest@29",
        "yarn add jest",
        "pnpm add -D jest",
        "uv sync",
        "npm ci --ignore-scripts",
        "watch 'cargo bui\\\nld'",
        "other-wrapper 'cargo bui\\\nld'",
        "flock lock -c 'cargo build'",
        "find . -exec sh -c 'echo \"$@\"' _ bash -x {} +",
        "find . -name sh -ctime 0 -exec echo cargo test \\;",
        "find . -exec echo a + -exec cargo test \\;",
        "find \"$dir\" -name '*.o' -exec rm -f {} +",
        "find . -name cargo -name test",
        "find . -name pack.sh -print",
        "find \"$dir\" -name pack.sh -print",
        "find -L \"$dir\" -name pack.sh -print",
        "find -H -O3 \"$dir\" -name pack.sh -print",
        "find -- \"$dir\" -name bash -print",
        "find \"$a\" \"$b\" -name pack.sh -print",
        "find . -name \"$name\" -o -name pack.sh -print",
        "find . -type d -exec env A={} cargo build \\;",
        "find . -type d -exec env A=b/{} {}=b cargo build \\;",
        "find . -type d -exec sudo -n A={} cargo build \\;",
        "time A=b cargo build",
        "cmake -E env A=b -- cargo build",
        "cmake -E env A=b --unset=C D=e cargo build",
        "sudo A=b -u root C=d cargo build",
        "sudo A=/b -u root /opt/build=1/cargo build",
        "sudo A=$b cargo build",
        "find . -exec cmake -E env A={} -- cargo build \\;",
        "time A=b/c cargo build",
        "time -p env A=b cargo build",
        "find . -name pack.sh -exec sh -c 'true' {} \\;",
        "find . -name pack.sh -exec chmod +x {} +",
        "find . -type f -exec sh -c 'echo \"$1\"' _ {} \\;",
        "find . -name '-exec' -print",
        "find . -type f -exec strip {} +",
        "$p = @(cargo test --lib --no-run |\n  ForEach-Object { $_ | ConvertFrom-Json })",
        "go test -c ./...",
        "make all",
        "make -C test all",
        "env echo 'cargo test'",
        "env MSG='cargo test' cargo build",
        "timeout 5 printf '%s' 'sh pack.sh'",
        "sh -c 'echo \"$1\"' _ 'cargo test'",
        "sh build.sh cargo test",
        "find . -name '*.o' | xargs rm -f",
        "find . -name '*.o' | xargs",
        "echo cargo | xargs -n 1 echo test",
        "awk '{ print $1 }' versions && cargo build",
        "env -S 'A=b cargo build' --locked",
        "cargo build $FLAGS",
        "cargo build --config \"$config\"",
        "cargo test --no-run $FLAGS",
        "python3 gen.py $args",
        "python3 -m venv $dir",
        "case $(uname) in Darwin) cargo build;; *) cargo build --bins;; esac",
        "run(){ cargo build; }; run",
        "if [ -f x ]; then cargo build; else { cargo build; }; fi",
        "[[ -f x ]] && cargo build",
        "echo cargo test | xargs cmake -E echo",
        "sh \"$dir/build.sh\"",
        "chmod +x pack.sh",
        "cmake -S test -B out -DX=test",
        "cmake -S . -B \"$dir\"",
        "cmake --build out",
        "cmake --build test --config Release --parallel 8 --clean-first",
        "cmake --build \"$dir\" -j -v --target all demo-tests",
        "cmake --build out --parallel=8 --config=Debug -t all -- -j8 -k 0 -v",
        "other-wrapper cmake --build test --target all",
        "pip install cmake ninja",
        // The mark goes before the list.
        "cargo build",
    ] {
        for mark in MARKS {
            let command = marked(run, mark).prerequisite();
            let command = command.unwrap_or_else(|refused| panic!("{run}: {refused}"));
            assert_eq!((command.kind, command.script), (mark, None), "{run}");
        }
    }
    assert!(!Kind::Check.is_producer());
    assert!(Kind::Build.is_producer() && Kind::Suites.is_producer());
}

#[test]
fn a_text_that_cannot_be_read_is_refused() {
    let refused = || Refused::Unreadable("step".into());
    for run in [
        "sh <<EOF\ncargo test\nEOF",
        "echo cargo test | sh",
        "cargo build 'x",
        "sh < pack.sh",
        "sh -s arg < pack.sh",
        "echo 'cargo test' | sh -s arg",
        "echo 'cargo test' | sh -es -- arg",
        "echo 'cargo test' | bash /dev/stdin",
        "bash <(echo cargo test)",
        "echo cargo test | pwsh -Command -",
        "echo test | xargs cargo",
        "echo pack.sh | xargs sh",
        "printf 'cargo test' | xargs sh -c '\"$@\"' _",
        "echo cargo test | xargs env",
        "echo cargo test | xargs timeout 5",
        "echo cargo test | xargs -I{} sh -c '{}'",
        "echo cargo test | xargs other-wrapper",
        "python3 -c 'run([\"cargo\", \"test\"])'",
        "git submodule foreach 'cargo test'",
        "git submodule --quiet foreach --recursive cargo test",
        "git submodule foreach 'sh pack.sh'",
        "git bisect run cargo test",
        "git -c alias.t='!cargo test' t",
        "git -c alias.t='!cargo test' status",
        "git rebase -x 'cargo test' main",
        "git clone --upload-pack='cargo test' a b",
        "git clone -qu 'cargo test' a b",
        "git fetch --upload-pack 'sh pack.sh' a",
        "git $x status # cargo",
        "echo foreach | xargs git submodule update # cargo",
        "tar -xf a.tar --to-command='cargo test'",
        "tar --to-command 'sh pack.sh' -xf a.tar",
        "tar -cI 'cargo test' -f a b",
        "tar cIf 'cargo test' a b",
        "tar -cf a b --checkpoint-action=exec='cargo test'",
        "echo cargo test | cmd",
        "cmd /C \"%CARGO% test\"",
        "cmd /C \"if exist a cargo test\"",
        "cmd /S/C \"cargo test\"",
        "cmd /C start cargo test",
        "git -C status submodule foreach 'cargo test'",
        "git -C status submodule foreach 'sh pack.sh'",
        "git --git-dir log bisect run cargo test",
        "git --unknown status submodule foreach 'cargo test'",
        "f=./pack.sh\n. \"$f\"",
        "f=./pack.sh\nsource \"$f\"",
        "awk 'BEGIN { system(\"cargo test # --no-run\") }'",
        "awk 'BEGIN { system(\"cargo test --no-run\") }'",
        "awk 'BEGIN { system(\"cargo $x\") }'",
        "cargo --unknown value test",
        "other-wrapper cargo $x",
        "pnpm exec cargo test",
        "pnpm -r exec cargo test",
        "npm exec -- cargo test",
        "npm x cargo test",
        "npx cargo test",
        "yarn exec cargo test",
        "uv run cargo test",
        "other-wrapper pnpm exec cargo test",
        "bundle exec sh -c 'cargo test'",
        "npm exec -c 'cargo test'",
        "npx --package a cargo test",
        "pnpm exec sh pack.sh",
        "npx -- ./pack.sh",
        "npm --call='cargo test' exec",
        "npm --call='sh pack.sh' exec",
        "npm --call 'cargo test' exec",
        "npm exec --call='cargo test'",
        "pnpm ex\\ec cargo test",
        "other-wrapper 'cargo te{st,}'",
        "other-wrapper 'cargo te?t'",
        "find . -name pack.sh -exec {} \\;",
        "find . -type d -exec {}/pack.sh \\;",
        "find . -type d -exec sh {}/pack.sh \\;",
        "find . -name pack.sh -exec sh {} \\;",
        "sudo A=b -u root $dir/build=1/cargo test",
        "sudo ~/build=1/cargo test",
        "find . -name pack.sh -exec sh -c '{}' \\;",
        "echo cargo test | other-wrapper sh -s",
        "other-wrapper sh -c '\"$@\"' _ cargo test",
        "trap '-cleanup; cargo test' EXIT",
        // An alias can stand for any part of a command.
        "alias t='cargo test'\nt",
        "alias c=cargo\nc test",
        // Replacement can change the program or its action.
        "echo env | xargs -I echo cmake -E echo cargo test",
        "echo env | xargs -Iecho cmake -E echo sh pack.sh",
        "echo env | xargs -0I echo cmake -E echo cargo test",
        "echo env | xargs --replace=echo cmake -E echo cargo test",
        "echo env | xargs -J echo cmake -E echo cargo test",
        // Arguments of a shell or function.
        "sh -c '\"$@\"' _ cargo test",
        "sh -c 'exec cargo $1' _ test",
        "sh -c 'cargo $1' _ 'test --locked'",
        "sh -c 'cargo \"${1}\"' _ test",
        "sh -c 'cargo te$1' _ st",
        "sh -c 'x=$1; $x' _ 'cargo test'",
        "sh -c 'for x in \"$@\"; do $x; done' _ 'cargo test'",
        "sh -c 'sh \"./$1\"' _ pack.sh",
        "bash --rcfile ./pack.sh -i -c true",
        "BASH_ENV='$(cargo test >/dev/null)' bash -c true",
        "BASH_ENV='$(sh ./pack.sh >/dev/null)' bash -c true",
        "BASH_ENV='`cargo test`/a' bash -c true",
        "BASH_ENV='${ cargo test; }/a' bash -c true",
        "env BASH_ENV='$(cargo test)/a' bash -c true",
        "export BASH_ENV='$(cargo test)/a'; bash -c true",
        "sudo BASH_ENV='$(cargo test)/a' bash -c true",
        "x='a -- '; cargo test --config $x --no-run",
        "x='a -- ' watch cargo test --config '$x' --no-run",
        "other-wrapper cargo test --config '$x' --no-run",
        "cargo test --config=$x --no-run",
        "cargo test \"$x\" --no-run",
        "sh -c \"cargo test --config '$x' --no-run\"",
        "bash --init-file pack.sh -i -c true",
        "other-wrapper bash --rcfile ./pack.sh -i -c true",
        "sh -c '. \"$0\"' ./pack.sh",
        "run() { cargo \"$1\"; }; run test",
        "set -- test; cargo $1",
        // Another expansion, where a subcommand or a script is.
        "for x in test; do cargo $x; done",
        "cargo $(echo test)",
        "suffix=st\ncargo te${suffix}",
        "suffix=st\ncargo te\"$suffix\" --locked",
        "cargo te{st,}",
        "cargo te?t",
        "$a = 'test'; cargo @a",
        "suffix=go; car$suffix test # cargo",
        "car[g]o test # cargo",
        "/usr/bin/car?o test # cargo",
        "{cargo,test}",
        "./pack.s[h] # pack.sh",
        "env ./pac*.sh # pack.sh",
        // One expansion can be several words.
        "x='a test'; cargo --config $x build",
        "x='stable test'; cargo +$x build",
        "x=--; cargo test $x --no-run",
        "for x in pack.sh; do sh $x; done",
        "sh pack.s? # pack.sh",
        // `env -S` has its own escapes, quotes, variables and comments.
        "env -S 'cargo\\_test'",
        "env -S'cargo\\_test'",
        "env --split-string='cargo\\_test'",
        "env -S 'sh\\_pack.sh'",
        "env -S 'cargo \"test\"'",
        "env -S 'cargo ${x}'",
        "env --unknown test cargo test",
        "pwsh -EncodedCommand cargo",
        "hgl-ai cap 4G cargo test",
        // A continued line of PowerShell, and a substitution of `sh`.
        "x=`cargo test`",
        "cargo build\necho `\ncargo test\n`\necho done",
        "cargo build\r\necho `\r\ncargo test\r\n`\r\necho done",
        "cargo build `\n  --locked",
        "cargo build\necho \"`\n\"\ncargo test\necho \"`\n\"",
        "cargo build\necho \"`echo \"\ncargo test\necho \"`a\"",
        "cargo build\necho `a`\"\ncargo test\n# \"",
        "cargo build\necho \\`\"\ncargo test\n# \"",
        "cmd /C sh -c \"cargo build &\"",
        "cmd /C sh -c \"echo a & cargo build &\"",
        "cmd /C sh -c \"cargo test\"",
        "cmd /Csh -c \"cargo build &\"",
        "cmd /C '\"echo\" \"a & cargo test\"'",
        // `bash` redirects, and `sh` goes on in the background.
        "echo &>log cargo test",
        "cargo build &>log",
        "sudo -b cargo build",
        "setsid cargo build",
        "setsid -f cargo build",
        "coproc cargo build",
        "Start-Process cargo build",
    ] {
        assert_eq!(kind(step(run)), Err(refused()), "{run}");
        for mark in MARKS {
            assert_eq!(kind(marked(run, mark)), Err(refused()), "{run}");
            assert_eq!(marked(run, mark).prerequisite(), Err(refused()), "{run}");
        }
    }
    // These name neither Cargo nor a listed script, so without a mark they are left out.
    for run in [
        "echo test | xargs make",
        "make $target",
        "other-wrapper lock sh -c 'echo \"$@\"' _ bash -x",
        "find . -name '*.sh' -exec sh {} \\;",
        "find . -perm -u+x -exec {} \\;",
        "find . -exec make {} +",
        "find . -exec make all",
        "find . -type f -perm -u+x -exec sh -c '{}' \\;",
        "find . -type f -exec sh -c 'gzip {}' \\;",
        "git submodule foreach pytest",
        "C:\\Tools\\git.exe submodule foreach pytest",
        "git unknown",
        "cmd /C start pytest",
        "cmd /C \"car^go test\"",
        "npm --unknown value run-script test",
        // The name can be a command of the program.
        "other-wrapper PyTest.exe",
        "watch -x python3.14 $args",
        "other-wrapper pytest",
        // Nothing shows that `pip` is the program here.
        "docker run --name pip install pytest",
        "docker run --name npm install jest",
        "other-wrapper pip install pytest",
        "bash --rcfile ./env.sh -i -c true",
        "bash --init-file ./env.sh -i -c true",
        "BASH_ENV=$file bash -c true",
        // One expansion can be several words, also as the value of an option.
        "x='Test -args -test.outputdir'\ngo test -test.run $x -c",
        "go test -C $dir -c",
        "go test -run Test[AB] -c",
        "go test -run \"a\"$x -c",
        "go test -run \"${x[@]}\" -c",
        "go test -run {a,-args} -c",
        "go test -run \"$x\" $x -c",
        "go test \"$x\" -c",
        "other-wrapper go test -run $x -c",
        // The program can give its arguments to a shell, without these quotes.
        "x='Test -args -test.outputdir' watch go test -run '$x' -c",
        "watch go test -run \"$x\" -c",
        "watch -n 5 go test -run 'Test[AB]' -c",
        "watch -x go test -run $x -c",
        "other-wrapper go test -run '$x' -c",
        "other-wrapper go test -run 'Test[AB]' -c",
        "watch --unknown go test",
        "watch",
        // The value can hold the quote that ends the text around it.
        "sh -c \"go test -run '$x' -c\"",
        "eval \"go test -run '$x' -c\"",
        "eval go test -run 'Test[AB]' -c",
        "sh -c \"sh -c 'go test -run \\\"$x\\\" -c'\"",
        "go -C $dir test -c",
        "other-wrapper --entrypoint=pytest image",
        "make pytest",
        "python3 /usr/bin/pytest",
        "x=-exec; find . $x pytest \\;",
        "python3.14 $args",
        "npm run --unknown value test",
        "pnpm $x pytest",
        "pnpm exec pytest",
        "npx jest",
        "poetry run pytest",
        "other-wrapper npm exec pytest",
        "npx eslint test",
        "pnpm exec tsc --build",
        "uv run gen.py",
        "npm --unknown value exec pytest",
        "npx -p a pytest",
        "pnpm ex\\ec pytest",
        "other-wrapper pnpm ex\\ec pytest",
        "npx jest@29",
        "npx eslint .",
        "pnpm exec jest@29",
        "uv tool run pytest",
        "find . -type f -exec env {} \\;",
        "find . -type d -exec '{}/tests/unit' \\;",
        "find . -type d -exec env A=b {}/tests/unit \\;",
        "find . -type d -exec timeout 5 {}/a=b/unit \\;",
        "find . -maxdepth 0 -exec timeout 5 ./build=1/{}/tests/unit \\;",
        "find . -maxdepth 0 -exec timeout 5 build=1/{}/tests/unit \\;",
        "find . -maxdepth 0 -exec build=1/{}/tests/unit \\;",
        "find . -maxdepth 0 -exec {}/build=1/tests/unit \\;",
        "find . -maxdepth 0 -exec nice build={} \\;",
        "find . -maxdepth 0 -exec cmake -E env -- {}/build=1/tests/unit \\;",
        "find . -maxdepth 0 -exec cmake -E env -- build=1/{}/tests/unit \\;",
        "find . -maxdepth 0 -exec cmake -E env A=b -- {}/build=1/tests/unit \\;",
        "find . -maxdepth 0 -exec cmake -E env A=b --unset=C D=e -- build=1/{}/tests/unit \\;",
        "find . -maxdepth 0 -exec sudo -- build=1/{}/tests/unit \\;",
        "find /opt -exec sudo {}/build=1/tests/unit \\;",
        "find /opt -exec sudo A=b -u root {}/build=1/tests/unit \\;",
        "find . -maxdepth 0 -exec sudo A=b -u root -- {}/build=1/tests/unit \\;",
        "find . -maxdepth 0 -exec time build=1/{}/tests/unit \\;",
        "find . -maxdepth 0 -exec /usr/bin/time build={} \\;",
        "find . -maxdepth 0 -exec env A=b timeout 5 build=1/{}/tests/unit \\;",
        "find . -type d -exec {}/echo \\;",
        "find . -type d -exec sh {}/tests/unit \\;",
        "find . -type d -exec sh -c {}/tests/unit \\;",
        "find . -type d -exec other-wrapper sh {}/tests/unit \\;",
        "find . -type f -exec timeout 5 ./{} \\;",
        "find . -type f -exec other-wrapper sh {} \\;",
        "find . -type f -exec other-wrapper sh -c '{}' \\;",
        "find . -type f -exec eval {} \\;",
        "find . -unknown -exec pytest \\;",
        "find . -unknown -name -exec pytest \\;",
        "flock lock -x make all",
        "args='m unittest'\npython3 -$args",
        "args='-m unittest'\npython3 $args",
        "args='-m unittest'\npython3 -B $args",
        "python3 -m $module",
        "python3 -m unit{test,}",
        "npm $args",
        "/usr/bin/pytho[n]3 -m unittest",
        "timeout 5 /usr/bin/pytho[n]3 -m unittest",
        "./pack.s[h]",
        "suffix=st\nmake te${suffix}",
        "x='all test'; make -j$x",
        "x='dir test'; make -C $x all",
        "sh -c 'make $1' _ test",
        "sh -c 'sh \"$1.sh\"' _ pack",
        "cmake --build out --target $target",
        "cmake --build out --target \"$target\"",
        "cmake --build out $args",
        "cmake $args",
        "cmake \"$mode\" out --target all",
        "cmake --build out --unknown",
        "cmake --build out extra",
        "cmake --build out --target",
        "cmake --build out -ttest",
        "cmake --build out -- /t:RUN_TESTS",
        "cmake --build --preset demo",
        "cmake --build out --preset demo",
        "cmake --workflow --preset demo",
        "cmake --workflow=demo",
        "cmake -E time cmake --build out --target test",
    ] {
        assert_eq!(kind(step(run)), Ok(None), "{run}");
        for mark in MARKS {
            assert_eq!(marked(run, mark).prerequisite(), Err(refused()), "{run}");
        }
    }
    let report = "cat <<EOF\nit's done\nEOF";
    assert_eq!(kind(step(report)), Ok(None));
    assert_eq!(step(report).prerequisite(), Err(refused()));
}

/// The shell returns before the command ends, so its success shows nothing.
#[test]
fn a_command_in_the_background_is_refused() {
    let refused = || Refused::Background("step".into());
    for run in [
        "sh pack.sh &",
        "sh pack.sh&",
        "sh pack.sh & wait",
        "(sh pack.sh) &",
        "sh -c 'sh pack.sh &'",
        "cargo build &",
        "cargo build >log 2>&1 &",
        "cargo build & cargo build --tests",
        "{ cargo build; } &",
        "if true; then cargo build & fi",
        "if true; then cargo build; fi &",
        "x=$(cargo build &)",
        "serve demo & cargo build",
        "trap 'cargo build &' EXIT",
        "cmd /C \"sh -c \\\"cargo build &\\\"\"",
    ] {
        assert_eq!(kind(step(run)), Err(refused()), "{run}");
        for mark in MARKS {
            assert_eq!(kind(marked(run, mark)), Err(refused()), "{run}");
            assert_eq!(marked(run, mark).prerequisite(), Err(refused()), "{run}");
        }
    }
    let other = "serve demo &";
    assert_eq!(kind(step(other)), Ok(None));
    assert_eq!(step(other).prerequisite(), Err(refused()));
    assert_eq!(kind(marked(other, Kind::Build)), Err(refused()));
    for run in [
        "true && cargo build",
        "cargo build >log 2>&1",
        "echo 'a & b'; cargo build",
        // PowerShell calls a program so, and `cmd` parts two commands.
        "& cargo build",
        "if ($x) { & cargo build }",
        "cmd /C \"echo a & cargo build\"",
    ] {
        let built = kind(marked(run, Kind::Build));
        assert_eq!(built, Ok(Some(Kind::Build)), "{run}");
    }
}

#[test]
fn a_command_has_limits() {
    let refused = Err(Refused::Unreadable("step".into()));
    let wrapped = |depth: usize| "env ".repeat(depth) + "cargo build";
    assert_eq!(
        kind(marked(&wrapped(16), Kind::Build)),
        Ok(Some(Kind::Build))
    );
    assert_eq!(kind(marked(&wrapped(17), Kind::Build)), refused);
    let words = |count: usize| "a ".repeat(count);
    let long = |bytes: usize| "a".repeat(bytes);
    for (most, over) in [(words(4096), words(4097)), (long(65536), long(65537))] {
        assert_eq!(kind(marked(&most, Kind::Build)), Ok(Some(Kind::Build)));
        assert_eq!(kind(marked(&over, Kind::Build)), refused);
    }
    // A quoted text counts once, also where it is read in two ways.
    for sign in ["", "\\", "{}"] {
        let quoted = |count: usize| format!("python3 gen.py '{sign}{}'", words(count));
        let (most, over) = (quoted(4093), quoted(4097));
        assert_eq!(kind(marked(&most, Kind::Build)), Ok(Some(Kind::Build)));
        assert_eq!(kind(marked(&over, Kind::Build)), refused);
    }
    // A program after `time` counts once at each level.
    let timed = format!("/usr/bin/time /usr/bin/cargo build{}", " a".repeat(1400));
    assert_eq!(kind(marked(&timed, Kind::Build)), Ok(Some(Kind::Build)));
    // A long argument that the shell would copy many times.
    let copied = format!("sh -c 'true {}' _ {}", "$1 ".repeat(4000), long(40000));
    assert_eq!(kind(marked(&copied, Kind::Build)), refused);
}

#[test]
fn a_listed_script_needs_its_reviewed_content() {
    for run in [
        "sh pack.sh",
        "sh ./pack.sh",
        "sh pack.sh\n",
        " sh  './pack.sh' # pack",
    ] {
        for mark in [None, Some(Kind::Check), Some(Kind::Build)] {
            let packer = Step { mark, ..step(run) };
            let command = packer.classify().unwrap().unwrap();
            assert_eq!(command.kind, mark.unwrap_or(Kind::Suites), "{run}");
            let script = command.script.expect(run);
            assert_eq!(script.path(), "pack.sh");
            assert_eq!(
                script.check(b"cargo test\n").unwrap_err().to_string(),
                "unreviewed compile script pack.sh of demo"
            );
            for cwd in ["sub", "..", "/"] {
                let refused = Refused::ScriptDirectory("step".into());
                assert_eq!(Step { cwd, ..packer }.classify(), Err(refused));
            }
        }
    }
}

#[test]
fn a_listed_script_in_another_form_is_refused() {
    for run in [
        "sh pack.sh --fast",
        "sh pack.sh >log",
        "sh -e pack.sh",
        "BASH_ENV=pack.sh bash -c true",
        "env BASH_ENV=./pack.sh bash -c true",
        "env -S 'BASH_ENV=pack.sh bash -c true'",
        "export BASH_ENV=pack.sh; bash -c true",
        "sudo BASH_ENV=pack.sh bash -c true",
        "cmake -E env BASH_ENV=pack.sh bash -c true",
        "time BASH_ENV=pack.sh bash -c true",
        "other-wrapper env BASH_ENV=pack.sh bash -c true",
        "ENV=./pack.sh sh -i -c true",
        "sh -c 'sh pack.sh'",
        "watch -dx echo '&&' sh pack.sh",
        "watch -xd sh pack.sh",
        "watch sh pack.sh",
        "watch -x sh pack.sh",
        "sh -c ./pack.sh",
        "bash pack.sh",
        "./pack.sh",
        ". ./pack.sh",
        "sh ../pack.sh",
        "sh /pack.sh",
        "sh \"$dir/pack.sh\"",
        "sh tools/pack.sh",
        "cd sub && sh pack.sh",
        "FOO=1 sh pack.sh",
        "env FOO=1 ./pack.sh",
        "env -u test sh pack.sh",
        "cmake -E env sh pack.sh",
        "other-wrapper sh pack.sh",
        "other-wrapper lock sh -c 'echo \"$@\"' _ sh pack.sh",
        "find . -name sh -ctime 0 -exec sh pack.sh \\;",
        "find . -name '-exec' -o -exec sh pack.sh \\;",
        "find . -name pack.sh -exec other-wrapper {} \\;",
        "x=-exec; find . $x ./pack.sh \\;",
        "find -L \"$dir\" -name a -exec ./pack.sh \\;",
        "sh PACK.SH",
        "sh ./Pack.sh",
        "sh pack.sh.",
        "SH pack.sh",
        "./PACK.SH",
        "cmd /C \"sh pack.sh\"",
        "cmd.exe /c sh PACK.SH",
        "other-wrapper 'sh pack.sh'",
        "sed '1e sh pack.sh' file",
        "pnpm other sh pack.sh",
        "f=a\n. ./pack.sh",
        "watch 'sh pa\\\nck.sh'",
        "other-wrapper 'sh pa\\\nck.sh'",
        "watch 'sh pac\\k.sh'",
        "other-wrapper 'sh pac\\k.sh'",
        "other-wrapper 'run(\"sh\",\"pack.sh\")'",
        "flock lock sh pack.sh",
        "timeout 5 a=b/pack.sh",
        "cmake -E env -- a=b/pack.sh",
        "cmake -E env A=b -- a=b/pack.sh",
        "sudo A=b -- a=b/pack.sh",
        "sudo /opt/build=1/pack.sh",
        "sudo A=b -u root /opt/build=1/pack.sh",
        "sudo A=b -u root sh /opt/build=1/pack.sh",
        "find . -exec a=b/pack.sh \\;",
        "find . -exec time a=b/pack.sh \\;",
        "/usr/bin/time a=b/pack.sh",
        "flock lock -c 'sh pack.sh'",
        "other-wrapper sh -c 'sh pack.sh'",
        "trap 'sh pack.sh' EXIT",
        "trap -- '-cleanup || sh pack.sh' EXIT",
        "other-wrapper sh < pack.sh",
        "pwsh -File pack.sh",
        "x=$(sh pack.sh)",
        "sh pack.sh; sh pack.sh",
    ] {
        let refused = || Refused::ScriptForm("step".into());
        assert_eq!(kind(step(run)), Err(refused()), "{run}");
        for mark in MARKS {
            assert_eq!(kind(marked(run, mark)), Err(refused()), "{run}");
            assert_eq!(marked(run, mark).prerequisite(), Err(refused()), "{run}");
        }
    }
    assert_eq!(kind(step("cp pack.sh out")), Ok(None));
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

/// A plan of `(name, command, mark, needs)`.
fn plan(steps: &[(&str, &str, Option<Kind>, &[&str])]) -> Result<Vec<(usize, Kind)>, Refused> {
    let needs: Vec<Vec<String>> = steps
        .iter()
        .map(|(.., needs)| needs.iter().map(|&need| need.to_owned()).collect())
        .collect();
    let steps: Vec<_> = steps
        .iter()
        .zip(&needs)
        .map(|(&(name, run, mark, _), needs)| Step {
            name,
            mark,
            needs,
            ..step(run)
        })
        .collect();
    let selected = select(&steps)?;
    Ok(selected
        .iter()
        .map(|one| (one.index, one.command.kind))
        .collect())
}

#[test]
fn a_plan_has_producers_and_their_needs_once_in_recipe_order() {
    let steps = [
        ("lint", "cargo clippy", None, &[][..]),
        ("fetch", "sh fetch.sh", Some(Kind::Check), &["tool:curl"]),
        ("fmt", "cargo fmt --check", None, &["fetch"]),
        ("lib", "cargo build --locked", None, &["step:fmt"]),
        ("suite", "cargo test", None, &["step:lib"]),
        ("report", "sh report.sh", None, &["step:suite"]),
        (
            "programs",
            "cargo build --bins",
            None,
            &["sdk:x", "step:fmt", "lib"],
        ),
    ];
    let expected = [
        (1, Kind::Check),
        (2, Kind::Check),
        (3, Kind::Build),
        (6, Kind::Build),
    ];
    assert_eq!(plan(&steps), Ok(expected.to_vec()));
}

#[test]
fn a_plan_without_what_it_needs_is_refused() {
    let build = ("build", "cargo build", None, &["step:first"][..]);
    let refused = |first| plan(&[first, build]).unwrap_err();
    let missing = |step: &str, need: &str| Refused::Missing {
        step: step.into(),
        need: need.into(),
    };
    assert_eq!(plan(&[build]), Err(missing("build", "step:first")));
    // A later step, and the step itself.
    let first = ("first", "cargo check", None, &[][..]);
    assert_eq!(plan(&[build, first]), Err(missing("build", "step:first")));
    assert_eq!(
        plan(&[("build", "cargo build", None, &["build"])]),
        Err(missing("build", "build"))
    );
    assert_eq!(
        refused(("first", "cargo check", None, &["gone"])),
        missing("first", "gone")
    );
    assert_eq!(
        refused(("first", "sh prepare.sh", None, &[])),
        Refused::Unclassified("first".into())
    );
    assert_eq!(
        refused(("first", "cargo test", None, &[])),
        Refused::RunsTests("first".into())
    );
    assert_eq!(
        refused(("first", "cargo check", None, &["resource:db/plain"])),
        Refused::Resource {
            step: "first".into(),
            need: "resource:db/plain".into()
        }
    );
    assert_eq!(
        plan(&[first, first]),
        Err(Refused::Repeated("first".into()))
    );
}

#[test]
fn a_plan_needs_a_producer_and_drops_no_candidate() {
    assert_eq!(plan(&[]), Err(Refused::Empty));
    let checks = [
        ("fmt", "cargo fmt --check", None, &[][..]),
        ("suite", "cargo test", None, &["step:fmt"]),
    ];
    assert_eq!(plan(&checks), Err(Refused::Empty));
    let mixed = [
        ("build", "cargo build", None, &[][..]),
        ("assemble", "cargo build --release && cargo test", None, &[]),
    ];
    assert_eq!(plan(&mixed), Err(Refused::RunsTests("assemble".into())));
}
