//! hgl-ai#3797: a sign-in renewed anywhere under a login reaches all of it. The stand-in
//! renews as the real CLI does, by a file renamed over the old one, and its vendor takes
//! each refresh token once. Every value is made up.

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::{Value, json};

use super::{Host, OPUS, binding, support};

/// Long past, and in 2100: no test depends on when it runs.
const ENDED: i64 = 1000;
const FAR: i64 = 4_102_444_800_000;

fn sign_in(access: &str, refresh: &str, ends: i64) -> Value {
    json!({"claudeAiOauth": {"accessToken": access, "refreshToken": refresh, "expiresAt": ends}})
}

fn cleared() -> Value {
    sign_in("", "", 0)
}

/// What the stand-in's vendor gives at its `n`th renewal.
fn renewed(n: i64) -> Value {
    sign_in(&format!("access-{n}"), &format!("refresh-{n}"), FAR + n)
}

fn write(dir: &Path, value: &Value) {
    let file = dir.join(".credentials.json");
    std::fs::write(&file, value.to_string()).unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
}

/// The copy in `dir`: a file of its own, for this user alone.
fn copy(dir: &Path) -> Value {
    let file = dir.join(".credentials.json");
    let meta = std::fs::symlink_metadata(&file).unwrap();
    assert!(meta.is_file(), "{}", file.display());
    assert_eq!(meta.permissions().mode() & 0o777, 0o600);
    serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap()
}

/// A login that ends at `ends`, and the vendor that takes `taken` next.
fn login(h: &Host, ends: i64, taken: &str) -> PathBuf {
    let dir = h.signed_in("claude-a");
    write(&dir, &sign_in("access-0", "refresh-0", ends));
    std::fs::create_dir(h.root.join("vendor")).unwrap();
    std::fs::write(h.root.join("vendor/refresh"), format!("{taken}\n")).unwrap();
    dir
}

/// What the vendor did, in order.
fn vendor(h: &Host) -> Vec<String> {
    std::fs::read_to_string(h.root.join("vendor/log"))
        .unwrap_or_default()
        .lines()
        .map(String::from)
        .collect()
}

/// As in a run's sandbox, where the login's lock cannot be opened.
fn sandbox(login: &Path, on: bool) {
    let mode = if on { 0o000 } else { 0o600 };
    let lock = login.join(".renewal.lock");
    std::fs::set_permissions(lock, std::fs::Permissions::from_mode(mode)).unwrap();
}

fn forget(h: &Host, number: u64) -> super::Out {
    let request = json!({"account": "claude-a", "binding": binding(number)});
    h.request("forget", request)
}

/// A login with two bindings, the first of which renewed the sign-in in its sandbox.
fn renewed_in_a_run(h: &Host) -> (PathBuf, PathBuf, PathBuf) {
    let login = login(h, FAR, "refresh-0");
    let (one, two) = (h.where_("claude-a", 1), h.where_("claude-a", 2));
    assert_eq!(copy(&one), copy(&login));
    assert_eq!(copy(&two), copy(&login));
    sandbox(&login, true);
    assert_eq!(h.run("claude-a", 1, OPUS, None, "renew").code, 0);
    sandbox(&login, false);
    assert_eq!(copy(&one), renewed(1));
    assert_eq!(copy(&login), sign_in("access-0", "refresh-0", FAR));
    (login, one, two)
}

#[test]
fn a_renewal_in_a_run_reaches_the_login_and_its_other_binding() {
    let h = Host::new();
    let (login, one, two) = renewed_in_a_run(&h);
    // The next worker's start.
    let three = h.where_("claude-a", 3);
    for dir in [&login, &one, &two, &three] {
        assert_eq!(copy(dir), renewed(1), "{}", dir.display());
    }
    // Two's next renewal is not refused, and with no sandbox the run itself passes it on.
    assert_eq!(h.run("claude-a", 2, OPUS, None, "renew").code, 0);
    for dir in [&login, &one, &two, &three] {
        assert_eq!(copy(dir), renewed(2), "{}", dir.display());
    }
    assert_eq!(vendor(&h), ["renewed", "renewed"]);
}

#[test]
fn forgetting_a_binding_keeps_the_sign_in_it_renewed() {
    let h = Host::new();
    let (login, one, two) = renewed_in_a_run(&h);
    // While the login's file cannot be written, the only good copy stays.
    let blocked = login.join(".credentials.json.hgl");
    std::fs::create_dir_all(blocked.join("full")).unwrap();
    let mode = |m| std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(m)).unwrap();
    mode(0o000);
    let out = forget(&h, 1);
    assert_eq!(out.code, 1, "{}", out.stdout);
    assert!(!out.stdout.contains("refresh-") && !out.stderr.contains("refresh-"));
    assert_eq!(copy(&one), renewed(1));
    mode(0o700);
    assert_eq!(forget(&h, 1).code, 0);
    assert!(!one.exists());
    assert_eq!(copy(&login), renewed(1));
    assert_eq!(copy(&two), renewed(1));
}

/// 14:03:49 of the issue: a CLI in the login's own directory was refused and cleared it.
#[test]
fn a_cleared_login_is_signed_in_again_from_a_binding() {
    let h = Host::new();
    let (login, _, two) = renewed_in_a_run(&h);
    write(&login, &cleared());
    write(&two, &cleared());
    let usage = h.call(&["usage", "--account", "claude-a", "--json"], b"");
    assert_eq!(usage.code, 0, "{}{}", usage.stdout, usage.stderr);
    assert_eq!(copy(&login), renewed(1));
    assert_eq!(copy(&two), renewed(1));
}

/// A login that ends soon is renewed once, though four workers start at a time.
#[test]
fn a_login_that_ends_soon_is_renewed_once() {
    let h = Host::new();
    let login = login(&h, ENDED, "refresh-0");
    let starts: Vec<_> = (1..=4)
        .map(|n| {
            let file = h.root.join(format!("where-{n}.json"));
            let request = json!({"account": "claude-a", "binding": binding(n)});
            std::fs::write(&file, request.to_string()).unwrap();
            Command::new(support::binary())
                .args(["where", "--json", "--request"])
                .arg(&file)
                .arg("--host-file")
                .arg(&h.host_file)
                .env("HOME", &h.root)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    for start in starts {
        let out = start.wait_with_output().unwrap();
        assert!(out.status.success(), "{out:?}");
        let said: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(copy(Path::new(said["dir"].as_str().unwrap())), renewed(1));
        let all = [out.stdout, out.stderr].concat();
        assert!(!String::from_utf8_lossy(&all).contains("refresh-"));
    }
    assert_eq!(copy(&login), renewed(1));
    assert_eq!(vendor(&h), ["renewed"]);
    assert!(!login.join("renewal").exists());
}

#[test]
fn a_refused_renewal_is_not_asked_for_again() {
    let h = Host::new();
    let login = login(&h, ENDED, "another");
    let one = h.where_("claude-a", 1);
    h.where_("claude-a", 1);
    assert_eq!(vendor(&h), ["refused"]);
    assert_eq!(copy(&login), sign_in("access-0", "refresh-0", ENDED));
    // Nor does the refused sign-in come back once the CLI has cleared the login.
    write(&login, &cleared());
    h.where_("claude-a", 1);
    assert_eq!(copy(&login), cleared());
    // A new sign-in goes to the binding.
    write(&login, &sign_in("access-9", "refresh-9", FAR));
    h.where_("claude-a", 1);
    assert_eq!(copy(&one), copy(&login));
}

#[test]
fn a_vendor_that_does_not_answer_costs_no_sign_in() {
    let h = Host::new();
    let login = login(&h, ENDED, "refresh-0");
    let down = h.root.join("vendor/down");
    std::fs::write(&down, "").unwrap();
    let one = h.where_("claude-a", 1);
    assert_eq!(copy(&login), sign_in("access-0", "refresh-0", ENDED));
    std::fs::remove_file(&down).unwrap();
    h.where_("claude-a", 1);
    assert_eq!(copy(&login), renewed(1));
    assert_eq!(copy(&one), renewed(1));
}

/// What an earlier version left (a link), and what a stopped command or a worker can leave.
#[test]
fn a_binding_gets_its_copy_whatever_is_in_its_place() {
    let h = Host::new();
    let login = login(&h, FAR, "refresh-0");
    let (one, two) = (h.where_("claude-a", 1), h.where_("claude-a", 2));
    let file = one.join(".credentials.json");
    std::fs::remove_file(&file).unwrap();
    std::os::unix::fs::symlink(login.join(".credentials.json"), &file).unwrap();
    // Stopped after the exchange: the renewed sign-in has the other name.
    std::fs::write(two.join(".credentials.json.hgl"), renewed(1).to_string()).unwrap();
    // A link to a file that a worker cannot read itself.
    let secret = h.root.join("secret");
    std::fs::write(&secret, renewed(7).to_string()).unwrap();
    let three = h.where_("claude-a", 3);
    std::fs::remove_file(three.join(".credentials.json")).unwrap();
    std::os::unix::fs::symlink(&secret, three.join(".credentials.json")).unwrap();
    std::fs::create_dir(three.join(".credentials.json.hgl")).unwrap();
    h.where_("claude-a", 1);
    for dir in [&login, &one, &two, &three] {
        assert_eq!(copy(dir), renewed(1), "{}", dir.display());
        assert!(!dir.join(".credentials.json.hgl").exists());
    }
}

/// Signed out by hand: no binding signs the login in again.
#[test]
fn a_login_without_its_file_stays_signed_out() {
    let h = Host::new();
    let (login, ..) = renewed_in_a_run(&h);
    std::fs::remove_file(login.join(".credentials.json")).unwrap();
    h.where_("claude-a", 1);
    assert!(!login.join(".credentials.json").exists());
    let out = h.run("claude-a", 1, OPUS, None, "go on");
    let why = out.result()["ended"]["why"].as_str().unwrap();
    assert!(why.contains("not signed in"), "{why}");
}
