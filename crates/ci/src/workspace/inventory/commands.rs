//! Recognize executable recipe commands without evaluating shell text. The
//! only supported branches are fixed setup and the legacy checkout guards.
use super::*;

const OOM: &str = r#"if [ "$(uname -s)" = Linux ]; then export HGL_AI_OOM_TESTS=1; fi"#;
const THREADS: &str = r#"threads="${RUST_TEST_THREADS:-4}"
if [ "$threads" -gt 4 ]; then threads=4; fi"#;
const BASE: &str = r#"if [ -n "${HGL_AI_STRUCTURE_BASE:-}" ]; then
  base=$(git merge-base HEAD "$HGL_AI_STRUCTURE_BASE" 2>/dev/null)
else
  base=$(git merge-base HEAD origin/main 2>/dev/null || git merge-base HEAD main 2>/dev/null)
fi"#;
const CGROUP: &str = r#"if [ -r /proc/self/cgroup ]; then
  cg=$(sed -n 's/^0:://p' /proc/self/cgroup)
  parent=${cg%/*}
  printf 'step parent=%s memory.max=%s cargo_jobs=%s\n' "$parent" "$(cat "/sys/fs/cgroup$parent/memory.max")" "$CARGO_BUILD_JOBS"
fi"#;
const JOBS: &str = r#"system_config=$(mktemp "${TMPDIR:?}/hgl-ai-git-system.XXXXXX")
trap 'rm -f "$system_config"' EXIT
printf '[safe]
	directory = *
' >"$system_config"
selection_env='--test selection_env'
if [ ! -f crates/build/tests/selection_env.rs ] && [ -f recipes/hgl-ai.toml ] && ! grep -Fq 'selection_env' recipes/hgl-ai.toml; then
  echo 'skipped: no selection_env fixture in this checkout'
  selection_env=
fi"#;

fn commands(script: &str, workspace: bool) -> Result<Vec<&str>> {
    let mut body = script.trim();
    while body.starts_with('#') {
        body = body
            .split_once('\n')
            .map_or("", |(_, rest)| rest.trim_start());
    }
    for setup in [OOM, THREADS, BASE, CGROUP, JOBS] {
        if let Some(rest) = body.strip_prefix(setup).and_then(|s| s.strip_prefix('\n')) {
            body = rest.trim();
            break;
        }
    }
    if body.starts_with("if ") {
        let (legacy, current) = body
            .split_once("\nelse\n")
            .context("unsupported test guard")?;
        let (guard, fallback) = legacy
            .split_once("; then\n")
            .context("unsupported test guard")?;
        ensure!(
            matches!(
                guard,
                "if [ ! -f crates/ci/Cargo.toml ] && [ -f recipes/hgl-ai.toml ] && ! grep -Fq 'hgl-ai-ci' recipes/hgl-ai.toml"
                    | "if [ ! -f crates/ci/Cargo.toml ] && [ -f recipes/hgl-ai.toml ] && ! grep -Fq 'hgl-ai-ci' recipes/hgl-ai.toml &&\n  [ -n \"$base\" ] && ! git cat-file -e \"$base:crates/ci/Cargo.toml\" 2>/dev/null"
                    | "if [ ! -f crates/ci/src/image/mod.rs ] && [ -f recipes/hgl-ai.toml ] && ! grep -Fq 'hgl-ai-ci -- image' recipes/hgl-ai.toml"
                    | "if [ ! -f crates/build/tests/two_uid_namespace.rs ] && [ -f recipes/hgl-ai.toml ] && ! grep -Fq 'two_uid_namespace' recipes/hgl-ai.toml"
                    | "if [ ! -f crates/hgl-ai/tests/install_lock.rs ] && [ -f recipes/hgl-ai.toml ] && ! grep -Fq 'install_lock' recipes/hgl-ai.toml"
                    | "if [ -f recipes/hgl-ai.toml ] && ! grep -Fq 'release-profile-override-integration' recipes/hgl-ai.toml"
            ),
            "unsupported test guard"
        );
        ensure!(
            fallback.trim() == "cargo test --workspace --locked --message-format=json"
                || re!(r"^echo 'skipped: [^'\n]+'$").is_match(fallback.trim()),
            "unsupported legacy branch"
        );
        body = current
            .strip_suffix("\nfi")
            .context("unterminated test guard")?
            .trim();
    }
    if workspace {
        ensure!(
            body == "cargo run --locked -p hgl-ai-ci -- test-workspace --message-format=json --verify-test-list",
            "missing or ambiguous test-workspace invocation"
        );
        return Ok(vec![]);
    }

    let mut tests = vec![];
    for command in body.split("&&").map(str::trim) {
        if re!(r"^cargo run --locked -p hgl-ai-ci -- [a-z -]+$").is_match(command) {
            continue;
        }
        let (prefix, args) = rust_args(command)?;
        ensure!(
            matches!(
                prefix,
                "" | "CARGO_TERM_COLOR=always "
                    | "CARGO_TARGET_DIR=target CARGO_BUILD_BUILD_DIR=target "
                    | "GIT_CONFIG_SYSTEM=\"$system_config\" "
            ) && re!(r"^[a-zA-Z0-9_:=., \t-]+$").is_match(&args),
            "ambiguous cargo test invocation"
        );
        ensure!(
            !command.contains("$selection_env") || script.contains(JOBS),
            "unknown selection_env"
        );
        tests.push(command);
    }
    ensure!(!tests.is_empty(), "missing cargo test invocation");
    Ok(tests)
}

impl Step {
    pub(super) fn invocations(&self) -> Result<Vec<&str>> {
        commands(&self.run, self.name == "test").with_context(|| self.name.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tabs_do_not_hide_test_filters() {
        let line = "cargo\ttest\t-p demo --lib -- --exact stale_name";
        assert!(cargo_test(line).is_some());
        let invocation = commands(line, false).unwrap()[0];
        let (_, args) = rust_args(invocation).unwrap();
        let args: Vec<_> = args.split_whitespace().collect();
        assert!(check_filters("fixture", "linux", &args, &Cases::new()).is_err());
    }

    #[test]
    fn shell_control_flow_and_comments_cannot_credit_a_case() {
        let test = "cargo test -p demo --lib -- works";
        let runner = "cargo run --locked -p hgl-ai-ci -- test-workspace --message-format=json --verify-test-list";
        assert!(commands(runner, true).is_ok());
        assert_eq!(
            commands(&format!("{test} &&\n{test}"), false).unwrap(),
            [test, test]
        );
        for prefix in [
            "true || ",
            "false && ",
            "# ",
            "exit 0\n",
            "echo ",
            "true # ",
        ] {
            assert!(
                commands(&format!("{prefix}{test}"), false).is_err(),
                "{prefix}"
            );
            assert!(
                commands(&format!("{prefix}{runner}"), true).is_err(),
                "{prefix}"
            );
        }
        assert!(commands(&format!("if false; then\n{test}\nfi"), false).is_err());
    }
}
