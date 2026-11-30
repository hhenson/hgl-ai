//! Inspect the running rootless container and exercise its actual step identity.
use super::*;
use crate::client::podman::{NAME, SERVICE, UNIT, digest};
use serde_json::Value;

pub fn podman_unit(sys: &dyn System) -> std::path::PathBuf {
    sys.env()
        .xdg_config_home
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
    let template = include_str!("podman-probe.py");
    let probe = |step| {
        let mut cmd = Cmd::new("podman").args(["exec", NAME]);
        if step {
            cmd = cmd.arg("/usr/local/bin/hgl-builder-step");
        }
        cmd = cmd.args(["/usr/bin/python3", "-I", "-c", template]);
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
    use serde_json::json;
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
