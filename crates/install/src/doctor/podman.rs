//! Inspect the running rootless container and exercise its actual step identity.
use super::*;
use crate::client::podman::{NAME, SERVICE, UNIT, digest};
use serde_json::Value;

/// The builder image's hgl-ai (`containers/Containerfile.toolchain`).
const CONTAINER_HGL_AI: &str = "/usr/local/bin/hgl-ai";
/// The builder image's recipe-step identity change (`packaging/hgl-builder-step`).
const STEP: &str = "/usr/local/bin/hgl-builder-step";

pub fn podman_unit(sys: &dyn System) -> std::path::PathBuf {
    sys.env()
        .xdg_config_home()
        .join("containers/systemd")
        .join(UNIT)
}

fn mounts_ok(container: &Value) -> bool {
    let Some(mounts) = container["Mounts"].as_array() else {
        return false;
    };
    let expected = [
        ("hgl-builder-credential", "/etc/hgl-builder", false),
        ("hgl-builder-work", "/work", true),
        ("hgl-builder-logs", "/var/lib/hgl-builder", true),
    ];
    mounts.len() == expected.len()
        && expected.iter().all(|(name, path, rw)| {
            mounts.iter().any(|m| {
                m["Type"] == "volume"
                    && m["Name"] == *name
                    && m["Destination"] == *path
                    && m["RW"] == *rw
            })
        })
}

pub fn podman_checks(sys: &dyn System) -> Vec<Check> {
    let check = |name, ok| {
        if ok {
            Check::ok(name, "verified")
        } else {
            Check::fail(
                name,
                "check failed",
                "run the Podman builder owner script and check the hgl_build user service",
            )
        }
    };
    let query = |c: Cmd| {
        sys.query(&c.timeout(PROBE))
            .ok()
            .filter(|o| o.ok())
            .map(|o| o.stdout)
    };
    let role = user_name(sys).as_deref() == Some("hgl_build");
    let unit = sys.read_to_string(&podman_unit(sys)).unwrap_or_default();
    let pin = unit
        .lines()
        .find_map(|l| l.strip_prefix("Image="))
        .and_then(digest);
    let systemctl = |args: &[&str]| query(service::user_systemctl(sys, args));
    let rootless =
        query(Cmd::new("podman").args(["info", "--format", "{{.Host.Security.Rootless}}"]));
    // Never include inspect output or command stderr in a check or error.
    let inspect = query(Cmd::new("podman").args(["container", "inspect", NAME]))
        .and_then(|s| serde_json::from_str::<Vec<Value>>(&s).ok())
        .and_then(|mut rows| rows.pop())
        .unwrap_or_default();
    let host = &inspect["HostConfig"];
    let active = systemctl(&["is-active", SERVICE]).is_some_and(|v| v.trim() == "active");
    let restart = systemctl(&["show", "--property=Restart", "--value", SERVICE]);
    let guarded = host["SecurityOpt"].as_array().is_some_and(|opts| {
        opts.iter().any(|v| {
            matches!(
                v.as_str(),
                Some("no-new-privileges" | "no-new-privileges:true")
            )
        })
    });
    let plain_volumes = [
        "hgl-builder-credential",
        "hgl-builder-work",
        "hgl-builder-logs",
    ]
    .into_iter()
    .all(|name| {
        query(Cmd::new("podman").args([
            "volume",
            "inspect",
            "--format",
            "{{.Driver}} {{len .Options}}",
            name,
        ]))
        .is_some_and(|out| out.trim() == "local 0")
    });
    // The image's own hgl-ai runs the probe (`podman_probe`): the container needs no
    // interpreter for it.
    let probe = |step| {
        let mut cmd = Cmd::new("podman").args(["exec", NAME]);
        if step {
            cmd = cmd.arg(STEP);
        }
        cmd = cmd.args([CONTAINER_HGL_AI, super::PODMAN_PROBE_ARG]);
        if step {
            cmd = cmd.arg("step");
        }
        query(cmd).is_some()
    };
    vec![
        check(
            "Podman service account and rootless engine",
            role && rootless.is_some_and(|v| v.trim() == "true"),
        ),
        check(
            "Podman builder service active",
            active && inspect["State"]["Running"] == true,
        ),
        check(
            "Podman builder restart on failure",
            restart.is_some_and(|v| v.trim() == "on-failure"),
        ),
        check(
            "Podman builder manifest digest",
            pin.is_some() && pin == inspect["ImageDigest"].as_str(),
        ),
        check(
            "Podman builder named volumes",
            mounts_ok(&inspect) && plain_volumes,
        ),
        check(
            "Podman builder read-only and unprivileged",
            host["Privileged"] == false && host["ReadonlyRootfs"] == true && guarded,
        ),
        check(
            "Podman builder credential and token isolation",
            probe(false),
        ),
        check("Podman step denied builder credential", probe(true)),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::Output;
    use crate::sys::fake::Fake;
    use serde_json::json;

    const PIN: &str = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    /// A Podman builder host whose every check holds until `respond` says otherwise.
    fn host(d: &std::path::Path, respond: impl Fn(&str) -> Option<Output> + 'static) -> Fake {
        let f = Fake::new(d, crate::Os::Linux);
        let unit = podman_unit(&f);
        std::fs::create_dir_all(unit.parent().unwrap()).unwrap();
        std::fs::write(
            &unit,
            format!("[Container]\nImage=ghcr.io/hgl/builder@{PIN}\n"),
        )
        .unwrap();
        let inspect = json!([{
            "State": {"Running": true},
            "ImageDigest": PIN,
            "HostConfig": {"Privileged": false, "ReadonlyRootfs": true, "SecurityOpt": ["no-new-privileges"]},
            "Mounts": [
                {"Type":"volume","Name":"hgl-builder-credential","Destination":"/etc/hgl-builder","RW":false},
                {"Type":"volume","Name":"hgl-builder-work","Destination":"/work","RW":true},
                {"Type":"volume","Name":"hgl-builder-logs","Destination":"/var/lib/hgl-builder","RW":true}
            ]
        }])
        .to_string();
        f.on(move |c| {
            let line = c.line();
            if let Some(o) = respond(&line) {
                return o;
            }
            let out = if line == "id -un" {
                "hgl_build"
            } else if line.starts_with("podman info") {
                "true"
            } else if line.starts_with("podman container inspect") {
                &inspect
            } else if line.contains("is-active") {
                "active"
            } else if line.contains("--property=Restart") {
                "on-failure"
            } else if line.starts_with("podman volume inspect") {
                "local 0"
            } else {
                ""
            };
            Output::success(out)
        });
        f
    }

    fn failed(checks: &[Check]) -> Vec<&str> {
        checks
            .iter()
            .filter(|c| c.level == Level::Fail)
            .map(|c| c.name.as_str())
            .collect()
    }

    /// hgl-ai#1445: the probes run the image's hgl-ai, as root and as the step user; no
    /// interpreter.
    #[test]
    fn doctor_probes_the_container_with_its_own_hgl_ai() {
        let d = tempfile::tempdir().unwrap();
        let f = host(d.path(), |_| None);
        let checks = podman_checks(&f);
        assert_eq!(failed(&checks), Vec::<&str>::new());
        let probes: Vec<String> = f
            .queries()
            .into_iter()
            .filter(|q| q.starts_with("podman exec"))
            .collect();
        assert_eq!(
            probes,
            [
                format!("podman exec {NAME} /usr/local/bin/hgl-ai __podman-probe"),
                format!(
                    "podman exec {NAME} /usr/local/bin/hgl-builder-step /usr/local/bin/hgl-ai __podman-probe step"
                ),
            ]
        );
        assert!(f.queries().iter().all(|q| !q.contains("python")));
    }

    #[test]
    fn a_failing_probe_fails_only_its_check_without_its_output() {
        let d = tempfile::tempdir().unwrap();
        let f = host(d.path(), |l| {
            l.ends_with("__podman-probe step")
                .then(|| Output::failure(1, "GH_TOKEN=secret"))
        });
        let checks = podman_checks(&f);
        assert_eq!(failed(&checks), ["Podman step denied builder credential"]);
        let text = serde_json::to_string(&checks).unwrap();
        assert!(!text.contains("secret"));

        let f = host(d.path(), |l| {
            l.ends_with("__podman-probe")
                .then(|| Output::failure(1, ""))
        });
        assert_eq!(
            failed(&podman_checks(&f)),
            ["Podman builder credential and token isolation"]
        );
    }

    #[test]
    fn a_rootful_engine_fails_the_rootless_check() {
        let d = tempfile::tempdir().unwrap();
        let f = host(d.path(), |l| {
            l.starts_with("podman info")
                .then(|| Output::success("false"))
        });
        assert_eq!(
            failed(&podman_checks(&f)),
            ["Podman service account and rootless engine"]
        );
    }

    #[test]
    fn without_podman_every_container_check_fails() {
        let d = tempfile::tempdir().unwrap();
        let f = host(d.path(), |l| {
            l.starts_with("podman ")
                .then(|| Output::failure(127, "podman: command not found"))
        });
        let checks = podman_checks(&f);
        // Only the unit's restart policy is systemd's alone.
        let passed: Vec<&str> = checks
            .iter()
            .filter(|c| c.level != Level::Fail)
            .map(|c| c.name.as_str())
            .collect();
        assert_eq!(passed, ["Podman builder restart on failure"], "{checks:?}");
        assert_eq!(failed(&checks).len(), 7);
        assert!(checks.iter().all(|c| !c.detail.contains("not found")));
    }

    #[test]
    fn accepts_only_the_three_role_volumes() {
        let mut c = json!({"Mounts": [
            {"Type":"volume","Name":"hgl-builder-credential","Destination":"/etc/hgl-builder","RW":false},
            {"Type":"volume","Name":"hgl-builder-work","Destination":"/work","RW":true},
            {"Type":"volume","Name":"hgl-builder-logs","Destination":"/var/lib/hgl-builder","RW":true}
        ]});
        assert!(mounts_ok(&c));
        c["Mounts"][0]["RW"] = json!(true);
        assert!(!mounts_ok(&c));
        c["Mounts"][0]["RW"] = json!(false);
        c["Mounts"]
            .as_array_mut()
            .unwrap()
            .push(json!({"Type":"bind","Destination":"/run/docker.sock"}));
        assert!(!mounts_ok(&c));
    }
}
