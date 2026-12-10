#![cfg(all(unix, feature = "integration-tests"))]
//! Offline fixtures for apt source selection, the role image recipe steps, the
//! artifact lock commands and the Linux uv recipe.

use std::{
    collections::BTreeMap,
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Output},
};

use sha2::{Digest, Sha256};

mod support;

use support::{Fixture, assert_output};

const SNAPSHOT: &str = "20261129T000000Z";

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn executable(path: &Path, text: &str) {
    fs::write(path, text).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn text(output: &Output) -> (String, String) {
    (
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

// apt-install.sh

const APT_HELPER: &str = r#"#!/bin/sh
printf '%s\n' "$*" >> "$PROBES"
case "$SCENARIO" in
  skip|outage|outage-pin) exit 1;;
  recover) [ "$(wc -l < "$PROBES")" -ge 2 ] || exit 1;;
esac
"#;

const APT_GET: &str = r#"#!/bin/sh
for arg in "$@"; do
    case "$arg" in Dir::Etc::sourcelist=*) sourcefile=${arg#*=};; esac
done
uri=$(sed -n 's/^URIs: //p' "$sourcefile")
printf '%s %s\n' "$uri" "$*" >> "$CALLS"
cat "$sourcefile" >> "$SEEN"
case "$SCENARIO:$uri:$*" in
  outage:*) echo '503 Service Unavailable'; exit 100;;
  outage-pin:*:*install*) echo "E: Version '0' for 'example' was not found"; exit 100;;
  down:*) echo 'Unable to connect'; exit 100;;
  skip:http://azure.archive.ubuntu.com/*:*update*) echo 'Unable to connect'; exit 100;;
  pin:*) case "$*" in *install*) echo "E: Version '0' for 'example' was not found"; exit 100;; esac;;
  stale:https://snapshot.ubuntu.com/*:*install*) echo "E: Version '0' for 'example' was not found"; exit 100;;
  flaky:https://snapshot.ubuntu.com/*:*update*)
    [ "$(grep -c ' update$' "$CALLS")" -ge 3 ] || { echo 'E: Failed to fetch https://snapshot.ubuntu.com/  503  Service Unavailable'; exit 100; };;
  superseded:https://snapshot.ubuntu.com/*) echo 'E: Failed to fetch https://snapshot.ubuntu.com/  503  Service Unavailable'; exit 100;;
  superseded:*:*install*) echo "E: Version '0' for 'example' was not found"; exit 100;;
esac
case "$*" in
  *--simulate*)
    case "$SCENARIO" in
      transitive-version) printf '%s\n' 'Inst example (0 archive [amd64])' 'Inst transitive (2 archive [amd64])';;
      transitive-package) printf '%s\n' 'Inst example (0 archive [amd64])' 'Inst replacement (1 archive [amd64])';;
      *) printf '%s\n' 'Inst example (0 archive [amd64])' 'Inst transitive [0] (1 archive [amd64])' 'Conf example (0 archive [amd64])';;
    esac
    exit 0;;
esac
"#;

struct Install {
    status: Option<i32>,
    stderr: String,
    calls: String,
    seen: String,
    /// The probe log, then `\nLIMITS:` and the timeout log.
    probes: String,
    sources: String,
    original: String,
}

fn ubuntu_mirrors() -> BTreeMap<&'static str, &'static str> {
    BTreeMap::from([
        ("APT_SNAPSHOT_BASE", "https://snapshot.ubuntu.com/ubuntu"),
        (
            "APT_ARCHIVE_ORIGINS",
            "archive.ubuntu.com/ubuntu security.ubuntu.com/ubuntu",
        ),
        ("APT_PORTS_ORIGINS", "ports.ubuntu.com/ubuntu-ports"),
        (
            "APT_ARCHIVE_MIRRORS",
            "http://azure.archive.ubuntu.com/ubuntu http://archive.ubuntu.com/ubuntu",
        ),
        ("APT_PORTS_MIRRORS", "http://ports.ubuntu.com/ubuntu-ports"),
    ])
}

fn install_with(
    scenario: &str,
    uri: &str,
    timestamp: &str,
    mirrors: &BTreeMap<&str, &str>,
) -> Install {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let sources = root.join("ubuntu.sources");
    let original = format!(
        "URIs: {uri}\nSuites: resolute resolute-updates\nSigned-By: /usr/share/keyrings/ubuntu-archive-keyring.gpg\n"
    );
    fs::write(&sources, &original).unwrap();
    executable(&root.join("apt-helper"), APT_HELPER);
    executable(&root.join("apt-get"), APT_GET);
    executable(
        &root.join("timeout"),
        "#!/bin/sh\nprintf '%s\\n' \"$1\" >> \"$LIMITS\"\nshift\nexec \"$@\"\n",
    );
    executable(
        &root.join("sleep"),
        "#!/bin/sh\nprintf 'sleep %s\\n' \"$*\" >> \"$PROBES\"\n",
    );
    let path = format!("{}:{}", root.display(), std::env::var("PATH").unwrap());
    let output = Command::new("sh")
        .arg(repo().join("containers/apt-install.sh"))
        .args([timestamp, "example=0"])
        .env("PATH", path)
        .env("APT_SOURCES", &sources)
        .env("APT_HELPER", root.join("apt-helper"))
        .env("CALLS", root.join("calls"))
        .env("SEEN", root.join("seen"))
        .env("PROBES", root.join("probes"))
        .env("LIMITS", root.join("limits"))
        .env("SCENARIO", scenario)
        .env("APT_PLAN", "example=0 transitive=1")
        .envs(mirrors)
        .output()
        .unwrap();
    let read = |name: &str| fs::read_to_string(root.join(name)).unwrap_or_default();
    Install {
        status: output.status.code(),
        stderr: text(&output).1,
        calls: read("calls"),
        seen: read("seen"),
        probes: format!("{}\nLIMITS:{}", read("probes"), read("limits")),
        sources: fs::read_to_string(&sources).unwrap(),
        original,
    }
}

fn install(scenario: &str, uri: &str) -> Install {
    install_with(scenario, uri, SNAPSHOT, &ubuntu_mirrors())
}

const ARCHIVE: &str = "http://archive.ubuntu.com/ubuntu";

/// apt-install.sh tries the snapshot this many times before the mirrors (hgl-ai#1554).
const SNAPSHOT_ATTEMPTS: usize = 4;
/// ...after probing its InRelease this many times.
const PROBE_ATTEMPTS: usize = 5;

fn first_words(calls: &str) -> Vec<&str> {
    calls
        .lines()
        .map(|line| line.split_whitespace().next().unwrap_or(""))
        .collect()
}

#[test]
fn apt_custom_origins_and_no_mixed_families() {
    let profile = BTreeMap::from([
        ("APT_SNAPSHOT_BASE", "https://snapshot.example/ubuntu"),
        ("APT_ARCHIVE_ORIGINS", "base.example/archive"),
        ("APT_PORTS_ORIGINS", "base.example/ports"),
        ("APT_ARCHIVE_MIRRORS", "https://mirror.example/archives"),
        ("APT_PORTS_MIRRORS", "https://mirror.example/ports"),
    ]);
    let run = install_with("down", "https://base.example/archive", SNAPSHOT, &profile);
    assert_ne!(run.status, Some(0));
    assert_eq!(
        first_words(&run.calls),
        [
            [format!("https://snapshot.example/ubuntu/{SNAPSHOT}").as_str(); SNAPSHOT_ATTEMPTS]
                .as_slice(),
            &["https://mirror.example/archives"],
        ]
        .concat()
    );
    for extra in [
        " https://base.example/ports",
        "\n https://unknown.example/archive",
    ] {
        let uri = format!("https://base.example/archive{extra}");
        let run = install_with("ok", &uri, SNAPSHOT, &profile);
        assert_ne!(run.status, Some(0));
        assert_eq!(run.calls, "");
    }
}

#[test]
fn apt_snapshot_keeps_pin_and_sources_on_both_architectures() {
    let snapshot = format!("https://snapshot.ubuntu.com/ubuntu/{SNAPSHOT}");
    for uri in [
        "http://archive.ubuntu.com/ubuntu",
        "http://archive.ubuntu.com/ubuntu/",
        "https://archive.ubuntu.com/ubuntu",
        "http://security.ubuntu.com/ubuntu",
        "http://security.ubuntu.com/ubuntu/",
        "https://security.ubuntu.com/ubuntu",
        "http://ports.ubuntu.com/ubuntu-ports",
        "https://ports.ubuntu.com/ubuntu-ports",
    ] {
        let run = install("ok", uri);
        assert_eq!(run.status, Some(0), "{uri}: {}", run.stderr);
        assert!(
            run.calls
                .contains("install -y --no-install-recommends example=0"),
            "{uri}"
        );
        assert!(run.seen.contains(&format!("URIs: {snapshot}\n")), "{uri}");
        assert!(!run.seen.contains(uri), "{uri}");
        assert!(
            run.seen
                .contains("Signed-By: /usr/share/keyrings/ubuntu-archive-keyring.gpg"),
            "{uri}"
        );
        assert!(run.probes.contains("Acquire::https::Timeout=10"), "{uri}");
        assert!(run.probes.contains("LIMITS:15\n180\n1800\n1800\n"), "{uri}");
        assert_eq!(run.sources, run.original);
    }
}

#[test]
fn apt_mirrors_follow_the_image_sources_with_bounded_apt() {
    let snapshot = format!("https://snapshot.ubuntu.com/ubuntu/{SNAPSHOT}");
    let archive = (
        vec![
            snapshot.as_str(),
            snapshot.as_str(),
            snapshot.as_str(),
            snapshot.as_str(),
            "http://azure.archive.ubuntu.com/ubuntu",
            "http://archive.ubuntu.com/ubuntu",
        ],
        "15\n180\n180\n180\n180\n45\n45\n",
    );
    let ports = (
        vec![
            snapshot.as_str(),
            snapshot.as_str(),
            snapshot.as_str(),
            snapshot.as_str(),
            "http://ports.ubuntu.com/ubuntu-ports",
        ],
        "15\n180\n180\n180\n180\n45\n",
    );
    for (uri, (expected, limits)) in [
        ("http://archive.ubuntu.com/ubuntu", &archive),
        ("https://archive.ubuntu.com/ubuntu", &archive),
        ("http://security.ubuntu.com/ubuntu", &archive),
        ("https://security.ubuntu.com/ubuntu", &archive),
        ("http://ports.ubuntu.com/ubuntu-ports", &ports),
        ("https://ports.ubuntu.com/ubuntu-ports", &ports),
    ] {
        let run = install("down", uri);
        assert_ne!(run.status, Some(0));
        assert_eq!(&first_words(&run.calls), expected, "{uri}");
        for selected in expected {
            assert!(run.seen.contains(&format!("URIs: {selected}\n")), "{uri}");
        }
        if !expected.contains(&uri) {
            assert!(!run.seen.contains(uri), "{uri}");
        }
        assert!(
            run.probes.ends_with(&format!("LIMITS:{limits}")),
            "{uri}: {}",
            run.probes
        );
        for line in run.calls.lines() {
            // The snapshot lets apt retry each file; a mirror fails over quickly.
            let retries = if line.starts_with(snapshot.as_str()) {
                "Acquire::Retries=10"
            } else {
                "Acquire::Retries=1 "
            };
            for option in [
                "Acquire::http::Timeout=10",
                "Acquire::https::Timeout=10",
                retries,
            ] {
                assert!(line.contains(option), "{uri}: {line}");
            }
        }
        assert_eq!(run.sources, run.original);
    }
}

#[test]
fn apt_transient_probe_failure_recovers_with_the_exact_pin() {
    let run = install("recover", ARCHIVE);
    assert_eq!(run.status, Some(0), "{}", run.stderr);
    assert_eq!(
        run.probes.matches("download-file").count(),
        2,
        "{}",
        run.probes
    );
    assert!(run.probes.contains("sleep 5"));
    assert!(!run.calls.contains("azure.archive.ubuntu.com"));
    assert!(
        run.calls
            .contains("install -y --no-install-recommends example=0")
    );
    assert!(
        run.seen
            .contains(&format!("https://snapshot.ubuntu.com/ubuntu/{SNAPSHOT}"))
    );
    assert_eq!(run.sources, run.original);
}

#[test]
fn apt_snapshot_5xx_retries_with_backoff_before_the_mirrors() {
    let run = install("flaky", ARCHIVE);
    assert_eq!(run.status, Some(0), "{}", run.stderr);
    let snapshot = format!("https://snapshot.ubuntu.com/ubuntu/{SNAPSHOT}");
    assert!(
        first_words(&run.calls).iter().all(|uri| *uri == snapshot),
        "{}",
        run.calls
    );
    assert_eq!(run.calls.matches(" update\n").count(), 3, "{}", run.calls);
    assert!(
        run.probes.contains("sleep 20\nsleep 40\n"),
        "{}",
        run.probes
    );
    assert!(!run.probes.contains("sleep 80"), "{}", run.probes);
    assert!(
        run.stderr
            .contains("Source snapshot unavailable (attempt 2/4); retrying in 40s.")
    );
    assert!(
        run.calls
            .contains("install -y --no-install-recommends example=0")
    );
}

#[test]
fn apt_snapshot_outage_with_superseded_pins_is_infrastructure() {
    // hgl-ai#1554: the snapshot answers 503 and the mirrors no longer carry the pins.
    let run = install("superseded", ARCHIVE);
    assert_ne!(run.status, Some(0));
    let snapshot = format!("https://snapshot.ubuntu.com/ubuntu/{SNAPSHOT}");
    let words = first_words(&run.calls);
    assert_eq!(
        words.iter().filter(|uri| **uri == snapshot).count(),
        SNAPSHOT_ATTEMPTS,
        "{}",
        run.calls
    );
    assert!(run.probes.contains("sleep 20\nsleep 40\nsleep 80\n"));
    assert!(words.contains(&"http://azure.archive.ubuntu.com/ubuntu"));
    assert!(!run.calls.contains("install -y"));
    assert!(run.stderr.contains(&format!(
        "Pinned Ubuntu package unavailable from the reachable sources, and snapshot {SNAPSHOT} was unreachable (infrastructure)"
    )));
    assert!(!run.stderr.contains("check containers/versions.toml"));
}

#[test]
fn apt_failed_probe_skips_snapshot_after_bounded_retries() {
    let run = install("skip", ARCHIVE);
    assert_eq!(run.status, Some(0), "{}", run.stderr);
    assert_eq!(
        run.probes.matches("download-file").count(),
        PROBE_ATTEMPTS,
        "{}",
        run.probes
    );
    for delay in ["sleep 5\n", "sleep 10\n", "sleep 15\n", "sleep 20\n"] {
        assert!(run.probes.contains(delay), "{}", run.probes);
    }
    assert!(!run.probes.contains("sleep 25"));
    assert!(!run.calls.contains("snapshot.ubuntu.com/ubuntu/"));
    assert!(run.calls.contains("http://azure.archive.ubuntu.com/ubuntu"));
    assert!(run.calls.contains("http://archive.ubuntu.com/ubuntu"));
}

#[test]
fn apt_sustained_probe_outage_does_not_relax_missing_pins() {
    let run = install("outage-pin", ARCHIVE);
    assert_ne!(run.status, Some(0));
    assert_eq!(
        run.probes.matches("download-file").count(),
        PROBE_ATTEMPTS,
        "{}",
        run.probes
    );
    assert_eq!(
        run.calls
            .matches("--simulate install --no-install-recommends example=0")
            .count(),
        2,
        "{}",
        run.calls
    );
    assert!(!run.calls.contains("install -y"));
    assert!(!run.calls.contains("snapshot.ubuntu.com/ubuntu/"));
    assert!(run.stderr.contains("Pinned Ubuntu package unavailable"));
}

#[test]
fn apt_stale_pin_falls_back() {
    let run = install("stale", ARCHIVE);
    assert_eq!(run.status, Some(0), "{}", run.stderr);
    assert!(run.stderr.contains("Pinned package missing from snapshot"));
    assert!(run.calls.contains("http://azure.archive.ubuntu.com/ubuntu"));
    assert_eq!(
        run.calls
            .matches("--simulate install --no-install-recommends example=0")
            .count(),
        2
    );
    assert_eq!(
        run.calls
            .matches("install -y --no-install-recommends example=0")
            .count(),
        1
    );
}

#[test]
fn apt_transitive_drift_fails_before_install_and_exact_plan_passes() {
    for scenario in ["transitive-version", "transitive-package"] {
        let run = install(scenario, ARCHIVE);
        assert_ne!(run.status, Some(0), "{scenario}");
        assert!(
            run.stderr.contains("apt plan from snapshot differs"),
            "{scenario}"
        );
        assert!(run.stderr.contains("nothing installed"), "{scenario}");
        assert!(!run.calls.contains("install -y"), "{scenario}");
        assert!(
            !run.calls.contains("azure.archive.ubuntu.com"),
            "{scenario}"
        );
    }
    let run = install("ok", ARCHIVE);
    assert_eq!(run.status, Some(0), "{}", run.stderr);
    assert!(
        run.calls
            .contains("install -y --no-install-recommends example=0")
    );
}

#[test]
fn apt_outage_and_missing_pin_are_distinct() {
    let run = install("outage", ARCHIVE);
    assert_ne!(run.status, Some(0));
    assert_eq!(run.calls.lines().count(), 2);
    assert!(
        run.stderr
            .contains("All Ubuntu sources unreachable (infrastructure)")
    );
    let run = install("pin", ARCHIVE);
    assert_ne!(run.status, Some(0));
    assert!(run.stderr.contains("Pinned Ubuntu package unavailable"));
    assert!(!run.stderr.contains("(infrastructure)"));
    assert_eq!(run.calls.matches("example=0").count(), 3);
}

#[test]
fn apt_invalid_timestamp_and_unknown_source_are_rejected() {
    for timestamp in ["abcdefghTabcdefZ", "20261129T000000Zx", "20261129T00000/Z"] {
        let run = install_with("ok", ARCHIVE, timestamp, &ubuntu_mirrors());
        assert_ne!(run.status, Some(0), "{timestamp}");
        assert_eq!(run.calls.clone() + &run.probes, "\nLIMITS:", "{timestamp}");
    }
    let run = install("ok", "http://unrecognized.invalid/ubuntu");
    assert_ne!(run.status, Some(0));
    assert_eq!(run.calls.clone() + &run.probes, "\nLIMITS:");
    assert_eq!(run.sources, run.original);
}

// The role image recipe steps

fn recipe_step(recipe: &str, name: &str) -> toml::Table {
    let text = fs::read_to_string(repo().join("recipes").join(recipe)).unwrap();
    let recipe: toml::Table = toml::from_str(&text).unwrap();
    recipe["step"]
        .as_array()
        .unwrap()
        .iter()
        .find(|step| step["name"].as_str() == Some(name))
        .unwrap_or_else(|| panic!("no {name} step"))
        .as_table()
        .unwrap()
        .clone()
}

/// The imported steps skip a checkout whose own recipe predates the Rust tooling and
/// otherwise run it through Cargo, without Python.
#[test]
fn role_image_steps_run_the_rust_tooling_or_skip_an_older_checkout() {
    for (name, command) in [
        (
            "role-image-context",
            "test --locked -p hgl-ai-ci --features integration-tests --test image\n\
             run --locked -p hgl-ai-ci -- image context\n",
        ),
        (
            "role-image-sources",
            "run --locked -p hgl-ai-ci -- image build check-base-sources\n",
        ),
    ] {
        let step = recipe_step("hgl-ai.toml", name);
        let needs: Vec<_> = step["needs"].as_array().unwrap().iter().collect();
        assert!(
            !needs.iter().any(|n| n.as_str() == Some("tool:python3")),
            "{name}"
        );
        for (module, declared, expected) in [
            (
                false,
                false,
                "skipped: no Rust role image tooling in this checkout\n",
            ),
            (true, false, command),
            (false, true, command),
            (true, true, command),
        ] {
            let repo = Fixture::new();
            let recipe = if declared {
                "run = \"cargo run --locked -p hgl-ai-ci -- image context\"\n"
            } else {
                "run = \"python3 -B containers/check_context.py\"\n"
            };
            repo.write("recipes/hgl-ai.toml", recipe);
            if module {
                repo.write("crates/ci/src/image/mod.rs", "");
            }
            let bin = repo.root().join("bin");
            fs::create_dir(&bin).unwrap();
            executable(&bin.join("cargo"), "#!/bin/sh\necho \"$*\"\n");
            let output = Command::new("sh")
                .args(["-c", step["run"].as_str().unwrap()])
                .current_dir(repo.root())
                .env(
                    "PATH",
                    format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()),
                )
                .output()
                .unwrap();
            let (stdout, stderr) = text(&output);
            assert_eq!(output.status.code(), Some(0), "{name}: {stderr}");
            assert_eq!(
                stdout, expected,
                "{name} module={module} declared={declared}"
            );
        }
    }
}

/// The snapshot step fails on a missing pin, passes an unreachable snapshot
/// (infrastructure) and skips a checkout without the check (hgl-ai#1554).
#[test]
fn role_image_snapshot_step_fails_only_on_a_missing_pin() {
    let step = recipe_step("hgl-ai.toml", "role-image-snapshot");
    let paths: Vec<_> = step["paths"].as_array().unwrap().iter().collect();
    assert!(
        paths
            .iter()
            .any(|p| p.as_str() == Some("containers/versions.toml"))
    );
    for (present, code, expected_code, expected) in [
        (false, 1, 0, "skipped: no snapshot check in this checkout\n"),
        (
            true,
            0,
            0,
            "run --locked -q -p hgl-ai-ci -- image check-snapshot\n",
        ),
        (
            true,
            1,
            1,
            "run --locked -q -p hgl-ai-ci -- image check-snapshot\n",
        ),
        (
            true,
            2,
            0,
            "run --locked -q -p hgl-ai-ci -- image check-snapshot\n",
        ),
    ] {
        let repo = Fixture::new();
        if present {
            repo.write("crates/ci/src/image/snapshot.rs", "");
        }
        let bin = repo.root().join("bin");
        fs::create_dir(&bin).unwrap();
        executable(
            &bin.join("cargo"),
            &format!("#!/bin/sh\necho \"$*\"\nexit {code}\n"),
        );
        let output = Command::new("sh")
            .args(["-c", step["run"].as_str().unwrap()])
            .current_dir(repo.root())
            .env(
                "PATH",
                format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()),
            )
            .output()
            .unwrap();
        let (stdout, stderr) = text(&output);
        assert_eq!(
            output.status.code(),
            Some(expected_code),
            "present={present} code={code}: {stderr}"
        );
        assert_eq!(stdout, expected, "present={present} code={code}");
    }
}

// The artifact lock commands

#[test]
fn ci_reads_the_nats_asset_and_platforms_from_the_selected_lock() {
    let repo_lock = repo().join("containers/versions.toml");
    let lock: toml::Table = toml::from_str(&fs::read_to_string(&repo_lock).unwrap()).unwrap();
    let nats = lock["nats"].as_str().unwrap();
    let fixture = Fixture::new();
    let mirrored = fixture.write(
        "lock.toml",
        &fs::read_to_string(&repo_lock)
            .unwrap()
            .replace("../examples/artifact-sources.toml", "sources.toml"),
    );
    fixture.write(
        "sources.toml",
        &fs::read_to_string(repo().join("examples/artifact-sources.toml"))
            .unwrap()
            .replace(
                "https://github.com/nats-io/nats-server/releases/download/v{version}/{asset}",
                "https://releases.example/another-owner/{version}/{asset}",
            ),
    );
    for (platform, sum) in lock["nats_sha256"].as_table().unwrap() {
        let output = fixture
            .command()
            .args(["image", "nats", platform, "--artifact-lock"])
            .arg(&mirrored)
            .output()
            .unwrap();
        let name = format!("nats-server-v{nats}-{platform}");
        let (stdout, _) = assert_output(output, 0, &[]);
        assert_eq!(
            stdout,
            format!(
                "name={name}\nurl=https://releases.example/another-owner/{nats}/{name}.tar.gz\nsha256={}\n",
                sum.as_str().unwrap()
            )
        );
    }
    let output = fixture
        .command()
        .args(["image", "nats", "windows-amd64"])
        .output()
        .unwrap();
    assert_output(output, 2, &["invalid value 'windows-amd64'"]);

    let output = fixture
        .command()
        .args(["image", "platforms", "--artifact-lock"])
        .arg(&mirrored)
        .output()
        .unwrap();
    let (stdout, _) = assert_output(output, 0, &[]);
    let platforms = serde_json::to_string(lock["platforms"].as_array().unwrap()).unwrap();
    assert_eq!(stdout, format!("platforms={platforms}\n"));

    let bad = fixture.write(
        "bad.toml",
        &fs::read_to_string(&mirrored).unwrap().replacen(
            &format!("nats = \"{nats}\""),
            "nats = \"1 2\"",
            1,
        ),
    );
    let output = fixture
        .command()
        .args(["image", "nats", "linux-amd64", "--artifact-lock"])
        .arg(&bad)
        .output()
        .unwrap();
    assert_output(output, 1, &["image: invalid NATS version"]);
}

// The Linux uv recipe (recipes/hgraph.toml)

#[test]
fn uv_recipe_checks_selected_archive_before_running_it() {
    let deps = recipe_step("hgraph.toml", "deps");
    let fixture = Fixture::new();
    let root = fixture.root();
    let tool = root.join("payload/tool");
    fs::create_dir_all(&tool).unwrap();
    executable(&tool.join("uv"), "#!/bin/sh\nexit 73\n");
    let archive = root.join("archive.tar.gz");
    let status = Command::new("tar")
        .arg("-czf")
        .arg(&archive)
        .arg("-C")
        .arg(root.join("payload"))
        .arg("tool")
        .status()
        .unwrap();
    assert!(status.success());
    let bin = root.join("bin");
    fs::create_dir(&bin).unwrap();
    for (name, script) in [
        ("flock", "exit 0"),
        ("uname", r#"echo "$ARCH""#),
        (
            "curl",
            r#"while [ "$1" != -o ]; do shift; done; shift; dest=$1; shift; [ "$1" = -- ] && [ "$2" = "$EXPECTED_URL" ] || exit 42; cp "$ARCHIVE" "$dest""#,
        ),
    ] {
        executable(&bin.join(name), &format!("#!/bin/sh\n{script}\n"));
    }
    let digest = hex::encode(Sha256::digest(fs::read(&archive).unwrap()));
    for arch in ["aarch64", "x86_64"] {
        let url = format!("https://tools.example/other-team/{arch}.tgz");
        let upper = arch.to_ascii_uppercase();
        for matches in [false, true] {
            let mut command = Command::new("sh");
            command.args(["-c", deps["run"].as_str().unwrap()]);
            for (key, value) in deps["env"].as_table().unwrap() {
                command.env(key, value.as_str().unwrap());
            }
            let output = command
                .env("XDG_CACHE_HOME", root.join("cache"))
                .env(
                    "PATH",
                    format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()),
                )
                .env("ARCHIVE", &archive)
                .env("ARCH", arch)
                .env("EXPECTED_URL", &url)
                .env(format!("UV_{upper}_URL"), &url)
                .env(
                    format!("UV_{upper}_SHA256"),
                    if matches {
                        digest.clone()
                    } else {
                        "0".repeat(64)
                    },
                )
                .output()
                .unwrap();
            let (stdout, stderr) = text(&output);
            if matches {
                assert_eq!(output.status.code(), Some(73), "{arch}: {stderr}");
            } else {
                assert_ne!(output.status.code(), Some(0), "{arch}");
                assert!(
                    format!("{stdout}{stderr}").contains("FAILED"),
                    "{arch}: {stdout}{stderr}"
                );
            }
        }
    }
}
