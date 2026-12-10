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

// apt-install.sh (hgl-ai#1554: current versions from the live archive, no snapshot)

/// Records each call and its source; `$STATE` holds the installed `name=version` lines.
const APT_GET: &str = r#"#!/bin/sh
for arg in "$@"; do
    case "$arg" in Dir::Etc::sourcelist=*) sourcefile=${arg#*=};; esac
done
uri=$(sed -n 's/^URIs: //p' "$sourcefile")
printf '%s %s\n' "$uri" "$*" >> "$CALLS"
cat "$sourcefile" >> "$SEEN"
case "$SCENARIO:$uri:$*" in
  down:*) printf '%s\n' "Err:1 $uri resolute InRelease" '  Could not connect to mirror:80, connection timed out' "E: Failed to fetch $uri/dists/resolute/InRelease  Could not connect" 'E: Some index files failed to download. They have been ignored, or old ones used instead.'; exit 100;;
  skip:http://azure.archive.ubuntu.com/*:*update*) echo 'E: Failed to fetch http://azure.archive.ubuntu.com/ubuntu/dists/resolute/InRelease  503  Service Unavailable'; exit 100;;
  slow:http://azure.archive.ubuntu.com/*:*update*) echo 'Get:1 http://azure.archive.ubuntu.com/ubuntu resolute InRelease'; exit 124;;
  missing:*:*install*) echo 'E: Unable to locate package example'; exit 100;;
  candidate:*:*install*) echo "E: Package 'example' has no installation candidate"; exit 100;;
  hard-500:*:*install*) printf '%s\n' 'Get:1 http://mirror/pool/e/example_2.0.deb [500 kB]' 'E: Sub-process /usr/bin/dpkg returned an error code (1)'; exit 100;;
  hard-429:*:*install*) printf '%s\n' 'Fetched 429 kB in 1s (503 kB/s)' 'E: Failed to fetch http://mirror/pool/e/example_2.0.deb  503  Service Unavailable' 'E: dpkg was interrupted, you must manually run dpkg --configure -a'; exit 100;;
  local-lists:*:*update*) printf '%s\n' "Hit:1 $uri resolute InRelease" "Err:2 $uri resolute-updates InRelease" '  Could not open file /var/lib/apt/lists/partial/mirror_dists_resolute-updates_InRelease - open (13: Permission denied) [IP: 127.0.0.1 80]' "E: Failed to fetch $uri/dists/resolute-updates/InRelease  Could not open file /var/lib/apt/lists/partial/mirror_dists_resolute-updates_InRelease - open (13: Permission denied) [IP: 127.0.0.1 80]" 'E: Some index files failed to download. They have been ignored, or old ones used instead.'; exit 100;;
  local-disk:*:*install*) printf '%s\n' 'Get:1 http://mirror/pool/e/example_2.0.deb [500 kB]' 'E: Failed to fetch http://mirror/pool/e/example_2.0.deb  Write error - write (28: No space left on device)' 'E: Unable to fetch some archives, maybe run apt-get update or try with --fix-missing?'; exit 100;;
  local-timeout:*:*update*) printf '%s\n' "Err:1 $uri resolute InRelease" '  Could not open file /var/lib/apt/lists/partial/x_InRelease - open (13: Permission denied)'; exit 124;;
esac
case "$*" in
  *' install '*)
    case "$SCENARIO" in
      low) printf '%s\n' 'example=2.0' 'other=0.5' >> "$STATE";;
      removed) printf '%s\n' 'example=2.0' 'rc:other=3' >> "$STATE";;
      *) printf '%s\n' 'example=2.0' 'other=3' 'transitive=1.5' >> "$STATE";;
    esac
    echo 'Setting up example';;
esac
"#;

/// `dpkg-query -W -f FORMAT [NAME]` over `$STATE`.
/// An `rc:` line is a removed package that kept its configuration files. With no
/// name: `STATUS TAB name=version` lines; with one: `STATUS TAB version`.
const DPKG_QUERY: &str = r#"#!/bin/sh
name=${4:-}
while IFS= read -r line; do
    case "$line" in
        rc:*) status='deinstall ok config-files'; line=${line#rc:};;
        *) status='install ok installed';;
    esac
    if [ -z "$name" ]; then
        printf '%s\t%s\n' "$status" "$line"
    elif [ "${line%%=*}" = "$name" ]; then
        found="$status$(printf '\t')${line#*=}"
    fi
done < "$STATE"
[ -z "$name" ] && exit 0
[ -n "${found:-}" ] || { echo "dpkg-query: no packages found matching $name" >&2; exit 1; }
printf '%s' "$found"
"#;

/// `dpkg --compare-versions A ge B`: recorded, and false only for the `low` scenario.
const DPKG: &str = r#"#!/bin/sh
printf '%s\n' "$*" >> "$COMPARED"
[ "$SCENARIO" != low ]
"#;

struct Install {
    status: Option<i32>,
    stdout: String,
    stderr: String,
    calls: String,
    seen: String,
    limits: String,
    compared: String,
    manifest: String,
    sources: String,
    original: String,
}

fn ubuntu_mirrors() -> BTreeMap<&'static str, &'static str> {
    BTreeMap::from([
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
    packages: &[&str],
    mirrors: &BTreeMap<&str, &str>,
) -> Install {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let sources = root.join("ubuntu.sources");
    let original = format!(
        "URIs: {uri}\nSuites: resolute resolute-updates\nSigned-By: /usr/share/keyrings/ubuntu-archive-keyring.gpg\n"
    );
    fs::write(&sources, &original).unwrap();
    fs::write(root.join("state"), "base=1\nrc:old=0.1\n").unwrap();
    executable(&root.join("apt-get"), APT_GET);
    executable(&root.join("dpkg-query"), DPKG_QUERY);
    executable(&root.join("dpkg"), DPKG);
    executable(
        &root.join("timeout"),
        "#!/bin/sh\nprintf '%s\\n' \"$1\" >> \"$LIMITS\"\nshift\nexec \"$@\"\n",
    );
    let path = format!("{}:{}", root.display(), std::env::var("PATH").unwrap());
    let manifest = root.join("image/usr/share/hgl-ai/ubuntu-packages.txt");
    let output = Command::new("sh")
        .arg(repo().join("containers/apt-install.sh"))
        .args(packages)
        .env("PATH", path)
        .env("APT_SOURCES", &sources)
        .env("APT_MANIFEST", &manifest)
        .env("CALLS", root.join("calls"))
        .env("SEEN", root.join("seen"))
        .env("LIMITS", root.join("limits"))
        .env("STATE", root.join("state"))
        .env("COMPARED", root.join("compared"))
        .env("SCENARIO", scenario)
        .envs(mirrors)
        .output()
        .unwrap();
    let read = |name: &Path| fs::read_to_string(name).unwrap_or_default();
    let (stdout, stderr) = text(&output);
    Install {
        status: output.status.code(),
        stdout,
        stderr,
        calls: read(&root.join("calls")),
        seen: read(&root.join("seen")),
        limits: read(&root.join("limits")),
        compared: read(&root.join("compared")),
        manifest: read(&manifest),
        sources: fs::read_to_string(&sources).unwrap(),
        original,
    }
}

fn install(scenario: &str, uri: &str) -> Install {
    install_with(scenario, uri, &["example", "other>=1"], &ubuntu_mirrors())
}

const ARCHIVE: &str = "http://archive.ubuntu.com/ubuntu";

fn first_words(calls: &str) -> Vec<&str> {
    calls
        .lines()
        .map(|line| line.split_whitespace().next().unwrap_or(""))
        .collect()
}

#[test]
fn apt_installs_current_versions_and_records_what_it_resolved() {
    let run = install("ok", ARCHIVE);
    assert_eq!(run.status, Some(0), "{}", run.stderr);
    // No version on the command line: the archive's current version installs.
    let installs: Vec<_> = run
        .calls
        .lines()
        .filter(|l| l.contains(" install "))
        .collect();
    assert_eq!(installs.len(), 1, "{}", run.calls);
    assert!(
        installs[0].ends_with(" install -y --no-install-recommends example other"),
        "{}",
        installs[0]
    );
    assert!(!run.seen.contains("snapshot"), "{}", run.seen);
    assert_eq!(
        first_words(&run.calls),
        ["http://azure.archive.ubuntu.com/ubuntu"; 2]
    );
    // Each package added, with its version, in the build output; the base's are not.
    for line in [
        "Ubuntu package installed: example=2.0\n",
        "Ubuntu package installed: other=3\n",
        "Ubuntu package installed: transitive=1.5\n",
        "Ubuntu package other 3 meets the minimum 1.\n",
    ] {
        assert!(run.stdout.contains(line), "{line}: {}", run.stdout);
    }
    assert!(!run.stdout.contains("installed: base=1"), "{}", run.stdout);
    assert!(run.stdout.contains("(4 packages)"), "{}", run.stdout);
    // rc:old is removed (config files only), so neither list names it.
    assert_eq!(
        run.manifest,
        "base=1\nexample=2.0\nother=3\ntransitive=1.5\n"
    );
    assert!(!run.stdout.contains("old="), "{}", run.stdout);
    assert_eq!(run.compared, "--compare-versions 3 ge 1\n");
    assert_eq!(run.sources, run.original);
}

#[test]
fn apt_refuses_exact_and_upper_versions_and_bad_names() {
    for word in [
        "example=1.0",
        "example<<2",
        "example<=2",
        "example>>1",
        "Example",
        "-oDebug::pkgProblemResolver=1",
        "ex/ample",
    ] {
        let run = install_with("ok", ARCHIVE, &["git", word], &ubuntu_mirrors());
        assert_ne!(run.status, Some(0), "{word}");
        assert_eq!(run.calls, "", "{word}");
        assert_eq!(run.manifest, "", "{word}");
    }
    let run = install_with("ok", ARCHIVE, &[], &ubuntu_mirrors());
    assert_ne!(run.status, Some(0));
    assert!(run.stderr.contains("No Ubuntu packages to install."));
}

#[test]
fn apt_a_version_below_the_floor_fails_after_recording_it() {
    let run = install("low", ARCHIVE);
    assert_ne!(run.status, Some(0));
    assert!(
        run.stderr
            .contains("Ubuntu package other 0.5 is below the lock's minimum 1."),
        "{}",
        run.stderr
    );
    assert!(run.stdout.contains("Ubuntu package installed: other=0.5"));
    assert!(run.manifest.contains("other=0.5"));
}

#[test]
fn apt_custom_origins_and_no_mixed_families() {
    let profile = BTreeMap::from([
        ("APT_ARCHIVE_ORIGINS", "base.example/archive"),
        ("APT_PORTS_ORIGINS", "base.example/ports"),
        ("APT_ARCHIVE_MIRRORS", "https://mirror.example/archives"),
        ("APT_PORTS_MIRRORS", "https://mirror.example/ports"),
    ]);
    let run = install_with(
        "down",
        "https://base.example/archive",
        &["example"],
        &profile,
    );
    assert_ne!(run.status, Some(0));
    assert_eq!(first_words(&run.calls), ["https://mirror.example/archives"]);
    for extra in [
        " https://base.example/ports",
        "\n https://unknown.example/archive",
    ] {
        let uri = format!("https://base.example/archive{extra}");
        let run = install_with("ok", &uri, &["example"], &profile);
        assert_ne!(run.status, Some(0));
        assert_eq!(run.calls, "");
    }
}

#[test]
fn apt_mirrors_follow_the_image_sources_with_bounded_apt() {
    let archive = (
        vec![
            "http://azure.archive.ubuntu.com/ubuntu",
            "http://archive.ubuntu.com/ubuntu",
        ],
        "120\n120\n",
    );
    let ports = (vec!["http://ports.ubuntu.com/ubuntu-ports"], "120\n");
    for (uri, (expected, limits)) in [
        ("http://archive.ubuntu.com/ubuntu", &archive),
        ("http://archive.ubuntu.com/ubuntu/", &archive),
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
        assert!(
            run.seen
                .contains("Signed-By: /usr/share/keyrings/ubuntu-archive-keyring.gpg"),
            "{uri}"
        );
        assert_eq!(run.limits, *limits, "{uri}");
        for line in run.calls.lines() {
            for option in [
                "Acquire::http::Timeout=10",
                "Acquire::https::Timeout=10",
                "Acquire::Retries=3",
            ] {
                assert!(line.contains(option), "{uri}: {line}");
            }
        }
        assert!(
            run.stderr
                .contains("All Ubuntu sources unreachable (infrastructure)")
        );
        assert_eq!(run.manifest, "");
        assert_eq!(run.sources, run.original);
    }
}

#[test]
fn apt_an_unavailable_mirror_falls_back_to_the_next() {
    // A 503 error line, and a timeout with no error line at all.
    for scenario in ["skip", "slow"] {
        let run = install(scenario, ARCHIVE);
        assert_eq!(run.status, Some(0), "{scenario}: {}", run.stderr);
        assert_eq!(
            first_words(&run.calls),
            [
                "http://azure.archive.ubuntu.com/ubuntu",
                "http://archive.ubuntu.com/ubuntu",
                "http://archive.ubuntu.com/ubuntu",
            ],
            "{scenario}"
        );
        assert!(
            run.stderr
                .contains("Source http://azure.archive.ubuntu.com/ubuntu unavailable"),
            "{scenario}"
        );
        assert_eq!(run.limits, "120\n120\n1200\n", "{scenario}");
    }
}

/// A requested package that ends up removed with its configuration files kept is
/// not installed, although dpkg-query still prints its version (r5 review).
#[test]
fn apt_a_config_files_package_is_not_installed() {
    let run = install("removed", ARCHIVE);
    assert_ne!(run.status, Some(0));
    assert!(
        run.stderr
            .contains("Ubuntu package other is not installed (deinstall ok config-files)."),
        "{}",
        run.stderr
    );
    assert_eq!(run.manifest, "base=1\nexample=2.0\n");
    assert!(!run.stdout.contains("other=3"), "{}", run.stdout);
}

/// Only apt's error lines decide: a "[500 kB]" or "429 kB" in download output does
/// not turn a dpkg failure into an outage (r5, r21 review); nor does apt reporting a
/// local write fault (permission, full disk) as "Failed to fetch", even on a timeout.
#[test]
fn apt_a_missing_package_or_hard_failure_stops_without_other_mirrors() {
    let hard = "Ubuntu apt failed using http://azure.archive.ubuntu.com/ubuntu";
    for (scenario, message) in [
        ("missing", "is not in the archive; nothing installed"),
        ("candidate", "is not in the archive; nothing installed"),
        ("hard-500", hard),
        ("hard-429", hard),
        ("local-lists", hard),
        ("local-disk", hard),
        ("local-timeout", hard),
    ] {
        let run = install(scenario, ARCHIVE);
        assert_ne!(run.status, Some(0), "{scenario}");
        assert!(run.stderr.contains(message), "{scenario}: {}", run.stderr);
        assert!(!run.stderr.contains("(infrastructure)"), "{scenario}");
        assert!(
            !run.calls.contains("http://archive.ubuntu.com"),
            "{scenario}"
        );
        assert_eq!(run.manifest, "", "{scenario}");
    }
}

#[test]
fn apt_unknown_source_is_rejected() {
    let run = install("ok", "http://unrecognized.invalid/ubuntu");
    assert_ne!(run.status, Some(0));
    assert_eq!(run.calls.clone() + &run.limits, "");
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
