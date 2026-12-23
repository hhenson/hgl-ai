//! A unit's way from its single service to its pair and back (hgl-ai#4069), with the real
//! helper of deploy. It needs rootless Podman, which cannot start in the profile that the
//! tester gives a step (hgl-ai#3921), so `tests.toml` leaves it out.
use super::*;

fn rehearse(f: &Fixture, case: &str) {
    let here = std::env::current_dir().unwrap();
    let status = Command::new("podman")
        .args(["unshare", "sh"])
        .arg(here.join("tests/integration/pairs.sh"))
        .arg(case)
        .arg(&f.home)
        .arg(binary().canonicalize().unwrap())
        .arg(here.join("../deploy/helper").canonicalize().unwrap())
        .status()
        .expect("a pair needs rootless Podman");
    assert!(status.success(), "{case} failed: {status}");
}

/// Root's step, the move, a roll by the helper, the way back with that version, the move
/// with a newer one, and one that does not get ready.
#[test]
fn a_service_goes_to_its_pair_and_back_with_the_program_that_it_has() {
    let f = Fixture::new();
    let stage = f.stage("bridge", "played");
    write(&f.home.join("bridge.toml"), &stage);
    rehearse(&f, "bridge");
}

/// An agent that does not start with its new program gets the one before.
#[test]
fn deploys_agent_is_put_back_when_its_new_program_does_not_start() {
    let f = Fixture::new();
    let version = "a".repeat(40);
    let tree = Archive(&f).entry("tree/unit.toml", &Archive::unit("tree"));
    let agent = readers::profile(&f, "deploy-agent");
    let agent = agent.replace("/fixture/lock", "/t/home/agent.lock");
    let archive = format!("[manifests.{version}]\n{tree}");
    write(&f.home.join("deploy-agent.toml"), &(agent + &archive));
    rehearse(&f, "agent");
}
