//! A kept compile can supply bytes before it has an admission. Only the
//! immutable handoff on the cited build can link those bytes to a gate.
use super::*;

pub(super) fn compile(row: &Value) -> bool {
    row.get("compile_only").is_some()
}

pub(super) fn request(build: &Value) -> Result<()> {
    let compile = &build["asked"]["request"];
    let job = &compile["body"];
    ensure!(
        build["proof"] == "compiled"
            && job["full"] == true
            && same(job, build, &["id", "compile_only"])
            && compile["env"]
                .get("host")
                .is_none_or(|host| *host == build["host"]),
        "wrong kept compile request"
    );
    let Some(gate) = build.get("gate") else {
        return Ok(());
    };
    let env = &gate["request"]["env"];
    let stamp: hgl_ai_kit::hub::Envelope = serde_json::from_value(env.clone())
        .ok()
        .context("invalid gate admission envelope")?;
    let scope = &gate["request"]["body"];
    ensure!(
        stamp.check().is_ok()
            && absent(env, &["seat", "seat_parts"])
            && env["host"] == build["host"]
            && env["about"] == compile["env"]["about"]
            && scope["build"] == build["id"]
            && scope["stack"] == build["compile_only"]["keep"]["stack"]
            && same(
                scope,
                build,
                &["tree", "base_sha", "unit", "platform", "arch", "recipe_rev"]
            ),
        "wrong gate admission scope"
    );
    Ok(())
}

pub(super) fn admission(build: &Value, run: &Value) -> Result<()> {
    hgl_ai_kit::kept_gate::check_run_binding(build, run)
}
