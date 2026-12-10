//! Check a finished image as its role user against the lock.
//!
//! One offline container runs a shell probe that prints each command's exit status
//! and output; the comparison with the lock runs here.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Debug,
};

use anyhow::{Context, Result, bail};

use super::{Runtime, artifacts::Lock, quote, strings};

const CLIS: [&str; 3] = ["claude", "codex", "agy"];
const FIELD: char = '\x1f';
const RECORD: char = '\x1e';

/// The probe names and commands, in check order.
pub(crate) fn probes(lock: &Lock, role: &str) -> Vec<(String, Vec<String>)> {
    let mut probes = vec![
        ("uid".to_owned(), strings(["id", "-u"])),
        ("working directory".to_owned(), strings(["pwd"])),
        ("role home".to_owned(), strings(["printenv", "HOME"])),
        ("nats-server".to_owned(), strings(["nats-server", "-v"])),
        ("hgl-ai".to_owned(), strings(["hgl-ai", "--version"])),
    ];
    let mut dpkg = strings([
        "dpkg-query",
        "-W",
        "-f",
        r"${Package}\t${Status}\t${Version}\n",
    ]);
    dpkg.extend(lock.apt.iter().cloned());
    probes.push(("Ubuntu packages".to_owned(), dpkg));
    for (name, floor) in &lock.apt_minimum {
        if lock.apt.contains(name) {
            probes.push((
                format!("minimum {name}"),
                strings([
                    "sh",
                    "-c",
                    r#"case "$(dpkg-query -W -f '${Status}' "$1")" in *' ok installed') ;; *) exit 1 ;; esac; dpkg --compare-versions "$(dpkg-query -W -f '${Version}' "$1")" ge "$2""#,
                    "sh",
                    name,
                    floor,
                ]),
            ));
        }
    }
    probes.push(("default rustc".to_owned(), strings(["rustc", "--version"])));
    for pin in &lock.rust {
        let plus = format!("+{pin}");
        probes.push((
            format!("rustc {pin}"),
            vec!["rustc".into(), plus.clone(), "--version".into()],
        ));
        for tool in ["fmt", "clippy"] {
            probes.push((
                format!("cargo {tool} {pin}"),
                vec![
                    "cargo".into(),
                    plus.clone(),
                    tool.into(),
                    "--version".into(),
                ],
            ));
        }
    }
    if role == "seats" {
        for cli in CLIS {
            probes.push((cli.to_owned(), vec![cli.to_owned(), "--version".into()]));
        }
        for name in ["DISABLE_AUTOUPDATER", "AGY_CLI_DISABLE_AUTO_UPDATE"] {
            probes.push((name.to_owned(), strings(["printenv", name])));
        }
        probes.push((
            "Claude settings".to_owned(),
            strings(["cat", "/etc/claude-code/managed-settings.json"]),
        ));
        probes.push((
            "Codex settings".to_owned(),
            strings(["cat", "/etc/codex/config.toml"]),
        ));
        for cli in CLIS {
            probes.push((
                format!("skill {cli}"),
                strings([
                    "sh",
                    "-c",
                    r#"sha256sum < "$(hgl-ai client skill-path "$1")""#,
                    "sh",
                    cli,
                ]),
            ));
        }
    } else {
        for cli in CLIS {
            probes.push((
                format!("which {cli}"),
                strings(["sh", "-c", r#"command -v "$1""#, "sh", cli]),
            ));
        }
    }
    probes
}

/// The shell program printing `name US status US output RS` per probe.
pub(crate) fn script(probes: &[(String, Vec<String>)]) -> String {
    let mut script = String::from(
        "probe() { name=$1; shift; out=$(\"$@\"); status=$?; \
         printf '%s\\037%s\\037%s\\036' \"$name\" \"$status\" \"$out\"; }\n",
    );
    for (name, argv) in probes {
        script.push_str("probe ");
        script.push_str(&quote(name));
        for arg in argv {
            script.push(' ');
            script.push_str(&quote(arg));
        }
        script.push('\n');
    }
    script
}

pub(crate) struct Probe {
    status: i32,
    output: String,
}

pub(crate) fn parse(stdout: &str) -> Result<BTreeMap<String, Probe>> {
    let mut records = BTreeMap::new();
    for record in stdout.split_terminator(RECORD) {
        let mut fields = record.splitn(3, FIELD);
        let (Some(name), Some(status), Some(output)) =
            (fields.next(), fields.next(), fields.next())
        else {
            bail!("malformed probe record {record:?}");
        };
        let status = status
            .parse()
            .with_context(|| format!("probe {name}: status {status:?}"))?;
        records.insert(
            name.to_owned(),
            Probe {
                status,
                output: output.trim().to_owned(),
            },
        );
    }
    Ok(records)
}

fn expect<T: PartialEq + Debug>(name: &str, actual: T, expected: T) -> Result<()> {
    if actual != expected {
        bail!("{name}: expected {expected:?}, got {actual:?}");
    }
    Ok(())
}

/// Compare the probe results with the lock, in probe order.
pub(crate) fn check(
    records: &BTreeMap<String, Probe>,
    lock: &Lock,
    role: &str,
    skill_sha256: &str,
) -> Result<()> {
    let out = |name: &str| -> Result<&str> {
        let probe = records
            .get(name)
            .with_context(|| format!("{name}: no probe result"))?;
        if probe.status != 0 {
            bail!("{name}: command failed (exit {})", probe.status);
        }
        Ok(&probe.output)
    };
    if out("uid")? == "0" {
        bail!("expected the image to run as a non-root user");
    }
    expect("working directory", out("working directory")?, "/work")?;
    expect("role home", out("role home")?, "/var/lib/hgl-ai")?;
    expect(
        "nats-server",
        out("nats-server")?,
        &format!("nats-server: v{}", lock.nats),
    )?;
    expect("hgl-ai", out("hgl-ai")?, &format!("hgl-ai {}", lock.hgl_ai))?;
    // No exact versions (hgl-ai#1554): each requested package is installed, at or
    // above its floor, and the versions found go to the build output.
    // dpkg-query also lists a removed package that kept its configuration files
    // ("deinstall ok config-files"): only an installed one counts.
    let installed: BTreeMap<String, String> = out("Ubuntu packages")?
        .lines()
        .filter_map(|line| {
            let mut fields = line.splitn(3, '\t');
            Some((fields.next()?, fields.next()?, fields.next()?))
        })
        .filter(|(_, status, version)| status.ends_with(" ok installed") && !version.is_empty())
        .map(|(name, _, version)| (name.to_owned(), version.to_owned()))
        .collect();
    expect(
        "Ubuntu packages",
        installed.keys().collect::<BTreeSet<_>>(),
        lock.apt.iter().collect::<BTreeSet<_>>(),
    )?;
    for name in lock.apt_minimum.keys().filter(|n| lock.apt.contains(n)) {
        let probe = records
            .get(&format!("minimum {name}"))
            .with_context(|| format!("minimum {name}: no probe result"))?;
        if probe.status != 0 {
            bail!(
                "Ubuntu package {name} {} is below the lock's minimum {}",
                installed[name],
                lock.apt_minimum[name]
            );
        }
    }
    let found: Vec<_> = installed.iter().map(|(n, v)| format!("{n}={v}")).collect();
    println!("{role} Ubuntu packages: {}", found.join(" "));
    let version = |text: &str| text.split_whitespace().nth(1).unwrap_or("").to_owned();
    expect(
        "default rustc",
        version(out("default rustc")?),
        lock.rust.first().cloned().unwrap_or_default(),
    )?;
    for pin in &lock.rust {
        expect("rustc", version(out(&format!("rustc {pin}"))?), pin.clone())?;
        for tool in ["fmt", "clippy"] {
            out(&format!("cargo {tool} {pin}"))?;
        }
    }
    if role == "seats" {
        expect(
            "claude",
            out("claude")?,
            &format!("{} (Claude Code)", lock.claude),
        )?;
        expect("codex", out("codex")?, &format!("codex-cli {}", lock.codex))?;
        expect("agy", out("agy")?, &lock.agy)?;
        expect("Claude auto-update", out("DISABLE_AUTOUPDATER")?, "1")?;
        expect(
            "agy auto-update",
            out("AGY_CLI_DISABLE_AUTO_UPDATE")?,
            "true",
        )?;
        let claude: serde_json::Value =
            serde_json::from_str(out("Claude settings")?).context("Claude settings")?;
        expect(
            "Claude sandbox",
            claude.pointer("/sandbox/enabled"),
            Some(&serde_json::Value::Bool(false)),
        )?;
        let codex: toml::Table =
            toml::from_str(out("Codex settings")?).context("Codex settings")?;
        let mut defaults = toml::Table::new();
        defaults.insert(
            "check_for_update_on_startup".into(),
            toml::Value::Boolean(false),
        );
        expect("Codex defaults", codex, defaults)?;
        for cli in CLIS {
            let sum = out(&format!("skill {cli}"))?;
            expect(
                "skill",
                sum.split_whitespace().next().unwrap_or(""),
                skill_sha256,
            )?;
        }
    } else {
        for cli in CLIS {
            let probe = records
                .get(&format!("which {cli}"))
                .with_context(|| format!("which {cli}: no probe result"))?;
            let found = (probe.status == 0).then_some(probe.output.as_str());
            expect(cli, found, None)?;
        }
    }
    Ok(())
}

/// Probe `image` offline on a read-only root as its user and compare with `lock`.
pub(crate) fn verify(
    podman: &mut dyn Runtime,
    image: &str,
    role: &str,
    lock: &Lock,
    skill_sha256: &str,
) -> Result<()> {
    let probes = probes(lock, role);
    let mut args = strings(["run", "--rm", "--read-only", "--network=none", image]);
    args.extend(strings(["sh", "-c", &script(&probes)]));
    let stdout = podman.output(&args, None)?;
    check(&parse(&stdout)?, lock, role, skill_sha256)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::image::build::tests::real_lock;

    /// The probe output of an image that matches `lock`.
    pub(crate) fn matching(lock: &Lock, role: &str, skill: &str) -> String {
        let mut out = String::new();
        for (name, argv) in probes(lock, role) {
            let (status, output) = match name.as_str() {
                "uid" => (0, "1000".to_owned()),
                "working directory" => (0, "/work".to_owned()),
                "role home" => (0, "/var/lib/hgl-ai".to_owned()),
                "nats-server" => (0, format!("nats-server: v{}", lock.nats)),
                "hgl-ai" => (0, format!("hgl-ai {}", lock.hgl_ai)),
                "Ubuntu packages" => (
                    0,
                    lock.apt
                        .iter()
                        .map(|name| format!("{name}\tinstall ok installed\t1.0-1ubuntu1\n"))
                        .collect(),
                ),
                n if n.starts_with("minimum ") => (0, String::new()),
                "default rustc" => (0, format!("rustc {} (hash date)", lock.rust[0])),
                "claude" => (0, format!("{} (Claude Code)", lock.claude)),
                "codex" => (0, format!("codex-cli {}", lock.codex)),
                "agy" => (0, lock.agy.clone()),
                "DISABLE_AUTOUPDATER" => (0, "1".to_owned()),
                "AGY_CLI_DISABLE_AUTO_UPDATE" => (0, "true".to_owned()),
                "Claude settings" => (0, r#"{"sandbox":{"enabled":false}}"#.to_owned()),
                "Codex settings" => (0, "check_for_update_on_startup = false\n".to_owned()),
                n if n.starts_with("rustc ") => (0, format!("rustc {} (hash date)", &argv[1][1..])),
                n if n.starts_with("cargo ") => (0, "tool 1.0".to_owned()),
                n if n.starts_with("skill ") => (0, format!("{skill}  -")),
                n if n.starts_with("which ") => (1, String::new()),
                n => panic!("unexpected probe {n}"),
            };
            out.push_str(&format!("{name}{FIELD}{status}{FIELD}{output}{RECORD}"));
        }
        out
    }

    fn checked(lock: &Lock, role: &str, out: &str) -> Result<()> {
        check(&parse(out).unwrap(), lock, role, "ab")
    }

    #[test]
    fn a_matching_image_passes_for_every_role() {
        let lock = real_lock();
        for role in ["toolchain", "builder", "seats"] {
            checked(&lock, role, &matching(&lock, role, "ab")).unwrap();
        }
    }

    #[test]
    fn a_stale_pin_names_the_mismatch() {
        let lock = real_lock();
        let out = matching(&lock, "toolchain", "ab");
        let mut stale = lock.clone();
        stale.nats = "0.0.0".into();
        let error = checked(&stale, "toolchain", &out).unwrap_err().to_string();
        assert!(
            error
                .starts_with(r#"nats-server: expected "nats-server: v0.0.0", got "nats-server: v"#),
            "{error}"
        );
    }

    #[test]
    fn mismatches_and_failures_are_rejected() {
        let lock = real_lock();
        let replace = |role, name: &str, record: &str| {
            let out = matching(&lock, role, "ab");
            let start = out.find(&format!("{name}{FIELD}")).unwrap();
            let end = start + out[start..].find(RECORD).unwrap() + 1;
            format!("{}{record}{RECORD}{}", &out[..start], &out[end..])
        };
        let cases = [
            (
                "toolchain",
                "uid",
                format!("uid{FIELD}0{FIELD}0"),
                "non-root",
            ),
            (
                "toolchain",
                "working directory",
                format!("working directory{FIELD}0{FIELD}/"),
                "working directory: expected",
            ),
            (
                "builder",
                "which agy",
                format!("which agy{FIELD}0{FIELD}/usr/local/bin/agy"),
                "agy: expected None",
            ),
            (
                "seats",
                "skill codex",
                format!("skill codex{FIELD}0{FIELD}cd  -"),
                "skill: expected \"ab\"",
            ),
            (
                "seats",
                "Claude settings",
                format!("Claude settings{FIELD}0{FIELD}{{}}"),
                "Claude sandbox",
            ),
            (
                "seats",
                "DISABLE_AUTOUPDATER",
                format!("DISABLE_AUTOUPDATER{FIELD}1{FIELD}"),
                "DISABLE_AUTOUPDATER: command failed (exit 1)",
            ),
        ];
        for (role, name, record, message) in cases {
            let error = checked(&lock, role, &replace(role, name, &record))
                .unwrap_err()
                .to_string();
            assert!(error.contains(message), "{name}: {error}");
        }
        // hgl-ai#1554: any current version passes; a missing package or one below
        // its floor fails.
        let package = &lock.apt[0];
        let newer = matching(&lock, "toolchain", "ab").replacen(
            &format!("{package}\tinstall ok installed\t1.0-1ubuntu1"),
            &format!("{package}\tinstall ok installed\t9:99.1-0ubuntu0.1"),
            1,
        );
        assert!(newer.contains("9:99.1-0ubuntu0.1"));
        checked(&lock, "toolchain", &newer).unwrap();
        let line = format!("{package}\tinstall ok installed\t1.0-1ubuntu1\n");
        let held = matching(&lock, "toolchain", "ab").replacen(
            &line,
            &format!("{package}\thold ok installed\t1.0-1ubuntu1\n"),
            1,
        );
        assert!(held.contains("hold ok installed"));
        checked(&lock, "toolchain", &held).unwrap();
        // Absent, or removed with its configuration files kept: dpkg-query still
        // prints a version for the second.
        for gone in [
            String::new(),
            format!("{package}\tdeinstall ok config-files\t1.0-1ubuntu1\n"),
        ] {
            let out = matching(&lock, "toolchain", "ab").replacen(&line, &gone, 1);
            let error = checked(&lock, "toolchain", &out).unwrap_err().to_string();
            assert!(error.starts_with("Ubuntu packages: expected"), "{error}");
        }
        let (name, floor) = lock.apt_minimum.iter().next().unwrap();
        let low = replace(
            "toolchain",
            &format!("minimum {name}"),
            &format!("minimum {name}{FIELD}1{FIELD}"),
        );
        let error = checked(&lock, "toolchain", &low).unwrap_err().to_string();
        assert_eq!(
            error,
            format!("Ubuntu package {name} 1.0-1ubuntu1 is below the lock's minimum {floor}")
        );
    }

    #[test]
    fn the_script_quotes_each_word() {
        let probes = vec![("it's".to_owned(), strings(["printf", "%s", "a'b"]))];
        let script = script(&probes);
        assert!(
            script.ends_with("probe 'it'\\''s' 'printf' '%s' 'a'\\''b'\n"),
            "{script}"
        );
    }
}
