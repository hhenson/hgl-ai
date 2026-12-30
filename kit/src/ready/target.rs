use crate::hub::{self, Envelope};
use anyhow::{Result, ensure};
use serde_json::Value;

fn valid_worker(stamp: &Envelope) -> bool {
    let Some(hub::Seat::Worker { role, .. }) = stamp.from_seat() else {
        return true;
    };
    let expected = match role.as_str() {
        "impl" => "implementor",
        "debug" => "debugger",
        "test" => "test-writer",
        "pin" => "pin-updater",
        "review" => "reviewer",
        stage if stage.starts_with("review-") => "reviewer",
        _ => return false,
    };
    // Envelope::check enforces paired fields and their absence on pin.
    stamp.role.as_deref() == Some(expected) && (role == "pin" || stamp.account.is_some())
}

/// Check the original bridge stamp and notification address of a Ready build.
/// The caller checks the document schema, purpose and build scope against
/// the request, including any platform or host constraints.
pub fn check_target(build: &Value) -> Result<()> {
    let request = &build["asked"]["request"];
    let env = &request["env"];
    let job = &request["body"];
    let stamp: Envelope = serde_json::from_value(env.clone())?;
    let about = &env["about"];
    ensure!(
        stamp.check().is_ok()
            && valid_worker(&stamp)
            && stamp
                .sender
                .strip_prefix("bridge.")
                .is_some_and(hub::is_host)
            && stamp.role.is_some()
            && stamp.kind == "req.builder.run"
            && stamp.v == 2
            && about["repo"] == job["repo"]
            && about["issue"] == job["issue"]
            && about.get("head").is_none_or(|h| h == &job["head"])
            && job.get("notify_parts").is_none(),
        "invalid role build request"
    );
    if let Some(name) = stamp.seat {
        ensure!(
            build["notify"] == name
                && build.get("notify_parts").is_none()
                && job.get("notify").is_none_or(|n| n == &name),
            "wrong control target"
        );
    } else {
        let parts = &env["seat_parts"];
        ensure!(
            stamp.seat_parts.is_some()
                && parts["repo"] == job["repo"]
                && parts["issue"] == job["issue"]
                && build["notify_parts"] == *parts
                && build.get("notify").is_none()
                && job.get("notify").is_none(),
            "wrong worker or topic target"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn worker() -> Value {
        let path = crate::testing::data::contracts()
            .join("builder/doc.builder.build.v2.examples/ok/ready-worker.json");
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    }

    #[test]
    fn worker_roles_require_their_own_binding() {
        for (worker_role, role) in [
            ("impl", "implementor"),
            ("test", "test-writer"),
            ("debug", "debugger"),
            ("review", "reviewer"),
            ("review-final", "reviewer"),
            ("pin", "pin-updater"),
        ] {
            let mut build = worker();
            build["notify_parts"]["role"] = json!(worker_role);
            let env = &mut build["asked"]["request"]["env"];
            env["seat_parts"]["role"] = json!(worker_role);
            env["role"] = json!(role);
            assert_eq!(check_target(&build).is_ok(), worker_role != "pin");
            let mut unbound = build.clone();
            let env = unbound["asked"]["request"]["env"].as_object_mut().unwrap();
            env.remove("account");
            env.remove("model");
            assert_eq!(check_target(&unbound).is_ok(), worker_role == "pin");
            let mut valid = if worker_role == "pin" { unbound } else { build };
            valid["asked"]["request"]["env"]["role"] = json!("designer");
            assert!(check_target(&valid).is_err());
        }
    }

    #[test]
    fn stamp_task_and_single_recipient_must_agree() {
        for (field, value) in [
            ("sender", json!("lander")),
            ("sender", json!("bridge.bad.host")),
            ("kind", json!("req.tester.run")),
            ("v", json!(1)),
            ("model", json!("bad model")),
            ("seat", json!("designer")),
        ] {
            let mut build = worker();
            build["asked"]["request"]["env"][field] = value;
            assert!(check_target(&build).is_err(), "{field}");
        }
        for change in [
            |d: &mut Value| d["asked"]["request"]["env"]["about"]["issue"] = json!(8),
            |d: &mut Value| d["asked"]["request"]["env"]["about"]["repo"] = json!("other"),
            |d: &mut Value| d["asked"]["request"]["env"]["about"]["head"] = json!("a".repeat(40)),
            |d: &mut Value| d["notify_parts"]["issue"] = json!(8),
            |d: &mut Value| d["notify"] = json!("designer"),
            |d: &mut Value| d["asked"]["request"]["body"]["notify"] = json!("designer"),
            |d: &mut Value| {
                d["asked"]["request"]["body"]["notify_parts"] = d["notify_parts"].clone()
            },
            |d: &mut Value| {
                d["asked"]["request"]["env"]["seat_parts"]["issue"] = json!(8);
                d["notify_parts"]["issue"] = json!(8);
            },
        ] {
            let mut build = worker();
            change(&mut build);
            assert!(check_target(&build).is_err());
        }
    }

    #[test]
    fn topic_and_control_keep_their_own_addresses() {
        let mut build = worker();
        let topic = json!({"kind":"topic","name":"designer","repo":"demo","issue":7});
        build["notify_parts"] = topic.clone();
        let env = &mut build["asked"]["request"]["env"];
        env["seat_parts"] = topic;
        env["role"] = json!("designer");
        env["about"].as_object_mut().unwrap().remove("head");
        check_target(&build).unwrap();

        let env = &mut build["asked"]["request"]["env"];
        env.as_object_mut().unwrap().remove("seat_parts");
        env["seat"] = json!("impl-demo-7");
        build["notify"] = json!("impl-demo-7");
        assert!(check_target(&build).is_err());
        build.as_object_mut().unwrap().remove("notify_parts");
        check_target(&build).unwrap();
        build["asked"]["request"]["body"]["notify"] = json!("impl-demo-7");
        check_target(&build).unwrap();
        build["asked"]["request"]["body"]["notify"] = json!("other");
        assert!(check_target(&build).is_err());
    }
}
