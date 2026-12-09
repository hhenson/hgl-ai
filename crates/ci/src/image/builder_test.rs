//! Exercise both builder lanes on the same commits inside an isolated image test.
//!
//! The container has only loopback, three fresh role volumes and a disposable
//! JetStream. This host drives it with `podman exec`; the native executor is the
//! reference for each verdict.

use std::{
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;

use super::{Captured, Runtime, strings};

const ROOT: &str = "/var/lib/hgl-builder/fixture";
const CREDENTIAL: &str = "/etc/hgl-builder/hub.cred";
const LABELS: [&str; 2] = ["native", "container"];

const RECIPE: &str = r#"repo = "demo"
[[step]]
name = "check"
run = "sh check.sh"
time = "30s"
memcap_gb = 1
[[step]]
name = "boundary"
run = """test "$(id -u)" = 1000 && test "$(id -G)" = 1000 &&
    test -z "${HGL_AI_CONFIG-}${GH_TOKEN-}" &&
    ! head -c 1 /etc/hgl-builder/hub.cred >/dev/null 2>&1"""
time = "30s"
memcap_gb = 1
"#;

fn config(label: &str, hub: &str, digest: &str) -> String {
    let mut text = format!(
        r#"host = "{label}"
[hub]
url = "{hub}"
token_file = "{CREDENTIAL}"
[paths]
work_root = "/var/lib/hgl-builder/{label}/work"
data_dir = "/var/lib/hgl-builder/{label}/data"
[github]
owner = "example"
repos = ["demo"]
wrapper = "demo"
branch_prefix = "test/"
clone_url = "git://127.0.0.1/{{repo}}"
[builder]
credential = "{CREDENTIAL}"
toolchains = ["git"]
"#
    );
    if label == "container" {
        text.push_str(&format!("image_digest = \"{digest}\"\n"));
    }
    text
}

struct Container<'a> {
    podman: &'a mut dyn Runtime,
    id: String,
}

impl Container<'_> {
    /// Run `argv` as root under umask 077 with a time limit; capture whatever it returns.
    fn try_exec(&mut self, limit: u32, argv: &[&str], stdin: Option<&str>) -> Result<Captured> {
        let mut args = strings(["exec"]);
        if stdin.is_some() {
            args.push("-i".into());
        }
        args.extend(strings([
            &self.id,
            "sh",
            "-c",
            r#"umask 077; exec timeout "$@""#,
            "sh",
            &limit.to_string(),
        ]));
        args.extend(argv.iter().map(|&a| a.to_owned()));
        self.podman.capture(&args, stdin)
    }

    fn exec(&mut self, argv: &[&str]) -> Result<String> {
        let done = self.try_exec(90, argv, None)?;
        if done.code != Some(0) {
            bail!(
                "{} failed ({:?}): {}",
                argv.join(" "),
                done.code,
                done.stderr.trim_end()
            );
        }
        Ok(done.stdout.trim().to_owned())
    }

    fn write(&mut self, path: &str, text: &str) -> Result<()> {
        let done = self.try_exec(90, &["sh", "-c", r#"cat > "$1""#, "sh", path], Some(text))?;
        ensure!(
            done.code == Some(0),
            "write {path}: {}",
            done.stderr.trim_end()
        );
        Ok(())
    }

    /// Start `argv` in the background, its pid in `ROOT/<name>.pid` and its stderr in
    /// `ROOT/<name>.log`.
    fn serve(&mut self, name: &str, argv: &[&str]) -> Result<()> {
        let mut args = strings([
            "exec",
            "-d",
            &self.id,
            "sh",
            "-c",
            r#"umask 077; echo $$ > "$1.pid"; log=$1.log; shift; exec "$@" </dev/null >/dev/null 2>"$log""#,
            "sh",
            &format!("{ROOT}/{name}"),
        ]);
        args.extend(argv.iter().map(|&a| a.to_owned()));
        self.podman.output(&args, None).map(drop)
    }

    fn alive(&mut self, name: &str) -> Result<bool> {
        let pidfile = format!("{ROOT}/{name}.pid");
        let done = self.try_exec(
            10,
            &["sh", "-c", r#"kill -0 "$(cat "$1")""#, "sh", &pidfile],
            None,
        )?;
        Ok(done.code == Some(0))
    }

    fn wait_for(
        &mut self,
        what: &str,
        mut ready: impl FnMut(&mut Self) -> Result<bool>,
    ) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline {
            if ready(self)? {
                return Ok(());
            }
            thread::sleep(Duration::from_millis(100));
        }
        bail!("{what} did not become ready")
    }

    fn logs(&mut self) -> String {
        self.try_exec(10, &["sh", "-c", &format!("tail -n 40 {ROOT}/*.log")], None)
            .map(|done| done.stdout)
            .unwrap_or_default()
    }
}

/// Run the two-lane fixture in a fresh container of `image`, whose manifest is `digest`.
pub(crate) fn run(podman: &mut dyn Runtime, image: &str, digest: &str) -> Result<()> {
    let id = podman.output(
        &strings([
            "run",
            "-d",
            "--rm",
            "--read-only",
            "--network=none",
            "--user=0:0",
            "--security-opt=no-new-privileges",
            "--cap-drop=all",
            "--cap-add=setuid,setgid,kill",
            "-v",
            "/etc/hgl-builder",
            "-v",
            "/work",
            "-v",
            "/var/lib/hgl-builder",
            image,
            "sleep",
            "infinity",
        ]),
        None,
    )?;
    let mut container = Container { podman, id };
    let result = fixture(&mut container, digest);
    if result.is_err() {
        eprint!("{}", container.logs());
    }
    let id = container.id.clone();
    let stopped = container
        .podman
        .output(&strings(["rm", "--force", "--time", "10", &id]), None);
    result.and(stopped.map(drop))
}

fn fixture(c: &mut Container, digest: &str) -> Result<()> {
    c.exec(&["mkdir", "-p", ROOT])?;
    c.exec(&[
        "sh",
        "-c",
        r#"od -An -N32 -tx1 /dev/urandom | tr -d ' \n' > "$1""#,
        "sh",
        CREDENTIAL,
    ])?;
    let token = c.exec(&["cat", CREDENTIAL])?;
    let nats_config = format!("{ROOT}/nats.conf");
    c.write(
        &nats_config,
        &format!("authorization {{ token: \"{token}\" }}\n"),
    )?;
    let store = format!("{ROOT}/store");
    c.serve(
        "nats",
        &[
            "nats-server",
            "-js",
            "-a",
            "127.0.0.1",
            "-p",
            "-1",
            "-c",
            &nats_config,
            "-sd",
            &store,
            "--ports_file_dir",
            ROOT,
        ],
    )?;
    let pid = c.exec(&["cat", &format!("{ROOT}/nats.pid")])?;
    let ports = format!("{ROOT}/nats-server_{pid}.ports");
    c.wait_for("nats-server", |c| {
        Ok(c.try_exec(10, &["test", "-s", &ports], None)?.code == Some(0))
    })?;
    let ports: Value = serde_json::from_str(&c.exec(&["cat", &ports])?).context("ports file")?;
    let hub = ports["nats"][0]
        .as_str()
        .context("ports file has no client URL")?
        .to_owned();

    let origin = format!("{ROOT}/demo");
    c.exec(&["git", "init", "-q", "-b", "main", &origin])?;
    c.serve(
        "git",
        &[
            "git",
            "daemon",
            "--listen=127.0.0.1",
            "--export-all",
            &format!("--base-path={ROOT}"),
            ROOT,
        ],
    )?;
    for label in LABELS {
        c.write(
            &format!("{ROOT}/{label}.toml"),
            &config(label, &hub, digest),
        )?;
    }
    let native = format!("{ROOT}/native.toml");
    let cli = ["hgl-ai", "--config", native.as_str()];
    c.exec(&[&cli[..], &["init"]].concat())?;
    let recipe = format!("{ROOT}/demo.toml");
    c.write(&recipe, RECIPE)?;
    c.exec(&[&cli[..], &["build", "recipe", "import", &recipe]].concat())?;
    for label in LABELS {
        let config = format!("{ROOT}/{label}.toml");
        c.serve(label, &["hgl-ai", "--config", &config, "builder", "run"])?;
    }
    c.wait_for("builders", |c| {
        for label in LABELS {
            ensure!(c.alive(label)?, "builder {label} exited");
        }
        let list = c.exec(&[&cli[..], &["--json", "builder", "list"]].concat())?;
        let records = list
            .lines()
            .map(serde_json::from_str)
            .collect::<Result<Vec<Value>, _>>()
            .context("builder list")?;
        let has = |label: &str, executor: &str, digest: Option<&str>| {
            records.iter().any(|r| {
                r["label"] == label
                    && r["executor"] == executor
                    && digest.is_none_or(|d| r["image_digest"] == d)
            })
        };
        Ok(has("native", "local", None) && has("container", "container", Some(digest)))
    })?;

    for (code, expected) in [(0, "pass"), (1, "fail")] {
        c.write(&format!("{origin}/check.sh"), &format!("exit {code}\n"))?;
        c.exec(&["git", "-C", &origin, "add", "check.sh"])?;
        c.exec(&[
            "git",
            "-C",
            &origin,
            "-c",
            "user.name=fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "-qm",
            expected,
        ])?;
        let head = c.exec(&["git", "-C", &origin, "rev-parse", "HEAD"])?;
        let mut build = |label: &str, step: &str, status: &str| -> Result<Value> {
            let argv = [
                &cli[..],
                &[
                    "--json",
                    "build",
                    "run",
                    "demo",
                    "--platform",
                    "linux",
                    "--builder",
                    label,
                    "--steps",
                    step,
                    "--dir",
                    &origin,
                    "--head",
                    &head,
                    "--timeout",
                    "60s",
                ],
            ]
            .concat();
            let done = c.try_exec(75, &argv, None)?;
            let summary: Value = serde_json::from_str(&done.stdout)
                .with_context(|| format!("{label} {step} summary: {}", done.stderr.trim_end()))?;
            let code = if status == "pass" { 0 } else { 1 };
            ensure!(
                done.code == Some(code),
                "{label} {step}: exit {:?}, status {}",
                done.code,
                summary["status"]
            );
            ensure!(
                summary["host"] == label
                    && summary["head"] == head.as_str()
                    && summary["status"] == status,
                "{label} {step}: summary {summary}"
            );
            let steps: Vec<_> = summary["steps"]
                .as_array()
                .map(|steps| {
                    steps
                        .iter()
                        .map(|s| (s["name"].clone(), s["status"].clone()))
                        .collect()
                })
                .unwrap_or_default();
            ensure!(
                steps == [(Value::from(step), Value::from(status))],
                "{label} {step}: steps {}",
                summary["steps"]
            );
            Ok(summary["recipe_rev"].clone())
        };
        let native = build("native", "check", expected)?;
        let container = build("container", "check", expected)?;
        ensure!(
            native == container,
            "recipe revisions differ: native {native}, container {container}"
        );
        build("container", "boundary", "pass")?;
        println!("native/container: {head} {expected}; step credential denied");
    }
    Ok(())
}
