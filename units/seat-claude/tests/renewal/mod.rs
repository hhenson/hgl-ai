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

fn write_private(path: &Path, text: impl AsRef<[u8]>) {
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
}

fn write(dir: &Path, value: &Value) {
    write_private(&dir.join(".credentials.json"), value.to_string());
}

/// The copy in `dir`: a file of its own, for this user alone.
fn copy(dir: &Path) -> Value {
    let file = dir.join(".credentials.json");
    let meta = std::fs::symlink_metadata(&file).unwrap();
    assert!(meta.is_file(), "{}", file.display());
    assert_eq!(meta.permissions().mode() & 0o777, 0o600);
    serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap()
}

/// As the CLI notes the account that the vendor named.
fn name(dir: &Path, account: &str) {
    let ids = json!({"accountUuid": account, "organizationUuid": "org"});
    let notes = json!({"oauthAccount": ids}).to_string();
    write_private(&dir.join(".claude.json"), notes);
}

/// The account that the vendor names from now on.
fn vendor_names(h: &Host, account: &str) {
    std::fs::write(h.root.join("vendor/account"), account).unwrap();
}

/// The refresh token that the vendor takes next.
fn vendor_takes(h: &Host, refresh: &str) {
    std::fs::write(h.root.join("vendor/refresh"), format!("{refresh}\n")).unwrap();
}

/// What the login is bound to.
fn account(login: &Path) -> String {
    std::fs::read_to_string(login.join(".renewal.account")).unwrap()
}

/// A login of the account `ours` that ends at `ends`, and the vendor that takes `taken`
/// next.
fn login(h: &Host, ends: i64, taken: &str) -> PathBuf {
    let dir = h.signed_in("claude-a");
    write(&dir, &sign_in("access-0", "refresh-0", ends));
    name(&dir, "ours");
    std::fs::create_dir(h.root.join("vendor")).unwrap();
    vendor_takes(h, taken);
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
    // The vendor renews what the worker wrote: only that is the login's.
    for dir in [&login, &one, &two, &three] {
        assert_eq!(copy(dir), renewed(2), "{}", dir.display());
    }
    // Two's next renewal is not refused, and with no sandbox the run itself passes it on.
    assert_eq!(h.run("claude-a", 2, OPUS, None, "renew").code, 0);
    for dir in [&login, &one, &two, &three] {
        assert_eq!(copy(dir), renewed(4), "{}", dir.display());
    }
    assert_eq!(vendor(&h), ["renewed"; 4]);
}

#[test]
fn forgetting_a_binding_keeps_the_sign_in_it_renewed() {
    let h = Host::new();
    let (login, one, two) = renewed_in_a_run(&h);
    // While the vendor is away, the only good copy stays, and the binding can go on.
    let down = h.root.join("vendor/down");
    std::fs::write(&down, "").unwrap();
    let out = forget(&h, 1);
    assert_eq!(out.code, 1, "{}", out.stdout);
    assert!(!out.stdout.contains("refresh-") && !out.stderr.contains("refresh-"));
    assert_eq!(h.where_("claude-a", 1), one);
    assert_eq!(copy(&one), renewed(1));
    assert_eq!(forget(&h, 2).code, 0, "another binding is no reason");
    std::fs::remove_file(&down).unwrap();
    // Nor does it go while the login's file cannot be written.
    let blocked = login.join(".credentials.json.hgl");
    std::fs::create_dir_all(blocked.join("full")).unwrap();
    let mode = |m| std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(m)).unwrap();
    mode(0o000);
    assert_eq!(forget(&h, 1).code, 1);
    assert_eq!(copy(&one), renewed(1));
    mode(0o700);
    assert_eq!(forget(&h, 1).code, 0);
    assert!(!one.exists() && !two.exists());
    assert_eq!(copy(&login), renewed(2));
}

/// hgl-ai#3826: what a worker writes on purpose is refused, and the real sign-in stays.
#[test]
fn a_sign_in_that_a_worker_made_up_never_becomes_the_logins() {
    let h = Host::new();
    let login = login(&h, FAR, "refresh-0");
    let real = copy(&login);
    let (one, two) = (h.where_("claude-a", 1), h.where_("claude-a", 2));
    for (n, made_up) in [
        sign_in("x", "y", i64::MAX),
        // Within the life of a sign-in, as a real one would be.
        sign_in("v", "w", FAR + 1),
        // The real one with another end: no news, and the vendor is not asked.
        sign_in("access-0", "refresh-0", i64::MAX),
        // Nor with another access token: a renewal has a refresh token of its own.
        sign_in("u", "refresh-0", i64::MAX),
    ]
    .iter()
    .enumerate()
    {
        write(&one, made_up);
        write_private(&two.join(".credentials.json.hgl"), made_up.to_string());
        h.where_("claude-a", 3);
        for dir in [&login, &one, &two] {
            assert_eq!(copy(dir), real, "{made_up}: {}", dir.display());
        }
        assert_eq!(vendor(&h).len(), (n + 1).min(2), "{made_up}");
    }
    assert_eq!(vendor(&h), ["refused", "refused"]);
    // Beside a real renewal, which still counts.
    vendor_takes(&h, "refresh-w");
    write(&one, &sign_in("x", "z", i64::MAX));
    write(&two, &sign_in("access-w", "refresh-w", FAR + 1));
    assert_eq!(forget(&h, 1).code, 0);
    assert_eq!(copy(&login), renewed(1));
    assert_eq!(copy(&two), renewed(1));
}

fn where_out(h: &Host, number: u64) -> super::Out {
    let request = json!({"account": "claude-a", "binding": binding(number)});
    let out = h.request("where", request);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    out
}

/// hgl-ai#3835: a worker's good sign-in of another account is not the login's.
#[test]
fn a_renewal_that_names_another_account_is_refused() {
    let h = Host::new();
    let login = login(&h, FAR, "theirs-0");
    let real = copy(&login);
    let (one, two) = (h.where_("claude-a", 1), h.where_("claude-a", 2));
    vendor_names(&h, "theirs");
    write(&one, &sign_in("access-t", "theirs-0", FAR + 5));
    let out = where_out(&h, 2);
    assert_eq!(vendor(&h), ["renewed"], "the vendor took it");
    for dir in [&login, &one, &two] {
        assert_eq!(copy(dir), real, "{}", dir.display());
    }
    assert!(!login.join("renewal.offer").exists());
    assert!(out.stderr.contains("another account"), "{}", out.stderr);
    // The record and the warning hold no name.
    let bound = account(&login);
    assert_eq!(bound.len(), 12);
    assert!(bound.chars().all(|c| c.is_ascii_hexdigit()), "{bound}");
    for name in ["theirs", "ours", bound.as_str()] {
        assert!(!out.stderr.contains(name), "{name}: {}", out.stderr);
    }
    // A real renewal still counts after it.
    vendor_names(&h, "ours");
    vendor_takes(&h, "refresh-w");
    write(&two, &sign_in("access-w", "refresh-w", FAR + 1));
    where_out(&h, 1);
    for dir in [&login, &one, &two] {
        assert_eq!(copy(dir), renewed(2), "{}", dir.display());
    }
    assert_eq!(account(&login), bound);
}

/// hgl-ai#3835: the offer is used up by then, so what came of it is neither lost nor taken.
#[test]
fn a_renewal_that_names_no_account_waits_for_its_name() {
    for (named, taken) in [("ours", true), ("theirs", false)] {
        let h = Host::new();
        let (login, one, two) = renewed_in_a_run(&h);
        let real = copy(&login);
        vendor_names(&h, "none");
        for _ in 0..2 {
            let out = where_out(&h, 2);
            assert!(out.stderr.contains("no account"), "{}", out.stderr);
            assert_eq!(copy(&login), real);
            assert_eq!(copy(&two), real);
            assert_eq!(copy(&one), renewed(1), "the worker goes on");
            assert_eq!(copy(&login.join("renewal.offer")), renewed(2));
        }
        assert_eq!(forget(&h, 1).code, 1);
        // The first is the worker's own; the vendor renewed the offer once.
        assert_eq!(vendor(&h), ["renewed"; 2]);
        vendor_names(&h, named);
        assert_eq!(forget(&h, 1).code, 0);
        assert!(!login.join("renewal.offer").exists());
        let want = if taken { renewed(2) } else { real };
        assert_eq!(copy(&login), want, "{named}");
        assert_eq!(copy(&two), want, "{named}");
    }
}

/// A login with a renewed sign-in of a worker that waits is still renewed itself, and that
/// one is then old.
#[test]
fn a_waiting_renewal_does_not_hold_up_the_logins_own() {
    let h = Host::new();
    let login = login(&h, ENDED, "refresh-0");
    std::fs::create_dir(login.join("renewal.offer")).unwrap();
    let theirs = sign_in("access-t", "theirs-1", FAR);
    write(&login.join("renewal.offer"), &theirs);
    vendor_names(&h, "none");
    let one = h.where_("claude-a", 1);
    assert_eq!(copy(&login), renewed(1));
    assert_eq!(copy(&one), renewed(1));
    where_out(&h, 1);
    assert!(!login.join("renewal.offer").exists());
    assert_eq!(vendor(&h), ["renewed"]);
}

/// A login that was signed in before there was a record: bound to the account it has. While
/// that has no name, an offer is not renewed, so nothing is used up.
#[test]
fn a_login_without_a_record_is_bound_to_the_account_it_has() {
    let h = Host::new();
    let login = login(&h, FAR, "refresh-w");
    std::fs::remove_file(login.join(".claude.json")).unwrap();
    let one = h.where_("claude-a", 1);
    let offer = sign_in("access-w", "refresh-w", FAR + 1);
    write(&one, &offer);
    where_out(&h, 2);
    assert_eq!(copy(&one), offer);
    assert_eq!(vendor(&h), Vec::<String>::new());
    assert!(!login.join(".renewal.account").exists());
    // The bridge's reading asks the vendor under the login's own sign-in.
    let usage = h.call(&["usage", "--account", "claude-a", "--json"], b"");
    assert_eq!(usage.code, 0, "{}{}", usage.stdout, usage.stderr);
    let out = where_out(&h, 2);
    assert!(out.stderr.contains("is bound to the one"), "{}", out.stderr);
    assert_eq!(account(&login).len(), 12);
    assert_eq!(copy(&login), renewed(1));
    assert_eq!(copy(&one), renewed(1));
}

#[test]
fn an_offer_without_an_answer_holds_up_no_other() {
    let h = Host::new();
    let login = login(&h, FAR, "refresh-w");
    let (one, two) = (h.where_("claude-a", 1), h.where_("claude-a", 2));
    let odd = sign_in("x", "unanswered", i64::MAX);
    write(&one, &odd);
    write(&two, &sign_in("access-w", "refresh-w", FAR + 1));
    assert_eq!(forget(&h, 2).code, 0);
    assert_eq!(copy(&login), renewed(1));
    assert_eq!(copy(&one), odd);
}

/// hgl-ai#3730: the login's own renewal shows that the offer was none of it.
#[test]
fn an_offer_without_an_answer_goes_once_the_login_is_renewed() {
    let h = Host::new();
    let login = login(&h, FAR, "refresh-0");
    let one = h.where_("claude-a", 1);
    write(&one, &sign_in("x", "unanswered", i64::MAX));
    assert_eq!(forget(&h, 1).code, 1);
    write(&login, &sign_in("access-0", "refresh-0", ENDED));
    h.where_("claude-a", 2);
    assert_eq!(copy(&login), renewed(1));
    assert_eq!(copy(&one), renewed(1));
    assert_eq!(forget(&h, 1).code, 0);
    assert!(!one.exists());
    assert_eq!(vendor(&h), ["renewed"]);
}

/// hgl-ai#3826: a person's sign-in repairs the login whatever the bindings hold.
#[test]
fn a_new_sign_in_goes_to_every_binding() {
    let h = Host::new();
    let login = login(&h, FAR, "another");
    let (one, two) = (h.where_("claude-a", 1), h.where_("claude-a", 2));
    write(&login, &cleared());
    write(&one, &sign_in("x", "y", i64::MAX));
    let stale = sign_in("x", "z", i64::MAX).to_string();
    write_private(&two.join(".credentials.json.hgl"), stale);
    // The person signs in as another account, on purpose (hgl-ai#3835).
    let before = account(&login);
    vendor_names(&h, "another");
    std::fs::create_dir(login.join("renewal.offer")).unwrap();
    write(&login.join("renewal.offer"), &renewed(5));
    let file = h.root.join("login.json");
    let request = json!({"account": "claude-a", "by": "pasted"});
    std::fs::write(&file, request.to_string()).unwrap();
    let args = ["login", "--request", file.to_str().unwrap(), "--json"];
    let out = h.call(&args, b"good-code\n");
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    for dir in [&login, &one, &two] {
        assert_eq!(copy(dir)["claudeAiOauth"]["accessToken"], "stand-in-access");
        assert!(!dir.join(".credentials.json.hgl").exists());
    }
    assert_eq!(vendor(&h), Vec::<String>::new());
    assert!(account(&login).len() == 12 && account(&login) != before);
    assert!(!login.join("renewal.offer").exists());
}

/// A started program. A test that fails ends it and waits for it.
#[cfg(target_os = "linux")]
struct Running(Option<std::process::Child>);

#[cfg(target_os = "linux")]
impl Running {
    fn start(h: &Host, args: &[&str], input: &[u8]) -> Self {
        use std::io::Write as _;
        let child = Command::new(support::binary())
            .args(args)
            .arg("--host-file")
            .arg(&h.host_file)
            .env("HOME", &h.root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut running = Running(Some(child));
        let mut stdin = running.0.as_mut().unwrap().stdin.take().unwrap();
        stdin.write_all(input).unwrap();
        running
    }

    fn request(h: &Host, verb: &str, request: Value, input: &[u8]) -> Self {
        let file = h.root.join(format!("{verb}.json"));
        std::fs::write(&file, request.to_string()).unwrap();
        let args = [verb, "--json", "--request", file.to_str().unwrap()];
        Self::start(h, &args, input)
    }

    /// Its output, once it has ended well.
    fn ended(mut self) -> std::process::Output {
        let out = self.0.take().unwrap().wait_with_output().unwrap();
        assert!(out.status.success(), "{out:?}");
        out
    }
}

#[cfg(target_os = "linux")]
impl Drop for Running {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// The stand-in's FIFOs in `vendor/`. The test holds each open both ways, so no program waits
/// to open one. Dropped, also by a test that fails, it closes them: a renewal that waits for
/// `go` ends, and so do the threads that read the events.
#[cfg(target_os = "linux")]
struct Paused {
    renewing: std::sync::mpsc::Receiver<String>,
    signed_in: std::sync::mpsc::Receiver<String>,
    go: Option<std::fs::File>,
    held: Vec<std::fs::File>,
    readers: Vec<std::thread::JoinHandle<()>>,
    files: [PathBuf; 3],
}

#[cfg(target_os = "linux")]
impl Paused {
    fn new(h: &Host) -> Self {
        use std::io::BufRead as _;
        let files = ["renewing", "signed-in", "go"].map(|f| h.root.join("vendor").join(f));
        let (mut held, mut readers) = (Vec::new(), Vec::new());
        let mut lines = |path: &Path| {
            held.push(super::held_fifo(path));
            // For reading alone, so that it ends once the one held is closed.
            let file = std::fs::File::open(path).unwrap();
            let (tx, rx) = std::sync::mpsc::channel();
            readers.push(std::thread::spawn(move || {
                for line in std::io::BufReader::new(file).lines() {
                    if tx.send(line.unwrap()).is_err() {
                        break;
                    }
                }
            }));
            rx
        };
        let (renewing, signed_in) = (lines(&files[0]), lines(&files[1]));
        Paused {
            renewing,
            signed_in,
            go: Some(super::held_fifo(&files[2])),
            held,
            readers,
            files,
        }
    }

    fn event(from: &std::sync::mpsc::Receiver<String>) -> String {
        let hang = std::time::Duration::from_secs(120);
        // test-sleeps: exception: a hang guard, for a program that ends before its event
        from.recv_timeout(hang).expect("the stand-in's event")
    }

    /// A renewal has started, and waits.
    fn renewal(&self) {
        assert_eq!(Self::event(&self.renewing), "started");
    }

    /// The CLI of a sign-in has written its files.
    fn sign_in(&self) {
        assert_eq!(Self::event(&self.signed_in), "done");
    }

    fn go(&mut self) {
        use std::io::Write as _;
        self.go.as_mut().unwrap().write_all(b"\n").unwrap();
    }
}

#[cfg(target_os = "linux")]
impl Drop for Paused {
    fn drop(&mut self) {
        // First, so that no program that is left opens one that nobody reads.
        for file in &self.files {
            let _ = std::fs::remove_file(file);
        }
        self.go = None;
        self.held.clear();
        for reader in self.readers.drain(..) {
            let _ = reader.join();
        }
    }
}

/// While a program renews in the login, it holds the lock that a sign-in needs.
#[cfg(target_os = "linux")]
fn assert_held(login: &Path) {
    let lock = std::fs::File::open(login.join(".renewal.lock")).unwrap();
    let tried = lock.try_lock();
    let held = matches!(tried, Err(std::fs::TryLockError::WouldBlock));
    assert!(held, "{tried:?}");
}

/// A person signs in as `another` account. This returns once the CLI has done its part.
#[cfg(target_os = "linux")]
fn person_signs_in(h: &Host, paused: &Paused) -> Running {
    vendor_names(h, "another");
    let request = json!({"account": "claude-a", "by": "pasted"});
    let person = Running::request(h, "login", request, b"good-code\n");
    paused.sign_in();
    person
}

/// The login and `bindings` have the tokens of that sign-in, and the login its account.
#[cfg(target_os = "linux")]
fn assert_the_persons(login: &Path, bindings: &[&Path], before: &str) {
    for dir in [login].iter().chain(bindings) {
        let tokens = &copy(dir)["claudeAiOauth"];
        assert_eq!(tokens["accessToken"], "stand-in-access");
        assert_eq!(tokens["refreshToken"], "stand-in-refresh");
    }
    assert_ne!(account(login), before);
    let notes = std::fs::read_to_string(login.join(".claude.json")).unwrap();
    let notes: Value = serde_json::from_str(&notes).unwrap();
    assert_eq!(notes["oauthAccount"]["accountUuid"], "another");
    assert!(!super::sign_in_left(login));
}

/// hgl-ai#4670: a person signs in as another account while the login's own sign-in is being
/// renewed. The renewal ends first, and then the new sign-in is the login's, whole.
#[cfg(target_os = "linux")]
#[test]
fn a_sign_in_during_a_renewal_keeps_its_tokens_and_its_account() {
    let h = Host::new();
    let login = login(&h, ENDED, "refresh-0");
    let mut paused = Paused::new(&h);
    let request = json!({"account": "claude-a", "binding": binding(1)});
    let renewal = Running::request(&h, "where", request, b"");
    paused.renewal();
    let ours = account(&login);
    let person = person_signs_in(&h, &paused);
    assert_held(&login);
    assert_eq!(copy(&login), sign_in("access-0", "refresh-0", ENDED));
    assert_eq!(account(&login), ours);
    paused.go();
    let said: Value = serde_json::from_slice(&renewal.ended().stdout).unwrap();
    person.ended();
    assert_eq!(vendor(&h), ["renewed"]);
    let one = PathBuf::from(said["dir"].as_str().unwrap());
    assert_the_persons(&login, &[&one], &ours);
}

/// hgl-ai#4670: the vendor did not answer the login's renewal, so the CLI that `usage` runs in
/// the login's own directory renews there. A sign-in waits for that one too.
#[cfg(target_os = "linux")]
#[test]
fn a_sign_in_while_usage_renews_in_the_login_keeps_its_tokens_and_its_account() {
    let h = Host::new();
    let login = login(&h, ENDED, "refresh-0");
    let mut paused = Paused::new(&h);
    let down = h.root.join("vendor/down");
    std::fs::write(&down, "").unwrap();
    let usage = Running::start(&h, &["usage", "--account", "claude-a", "--json"], b"");
    // The login's renewal, apart: no answer.
    paused.renewal();
    let ours = account(&login);
    paused.go();
    // The CLI of `usage` itself, which gets one.
    paused.renewal();
    std::fs::remove_file(&down).unwrap();
    let person = person_signs_in(&h, &paused);
    assert_held(&login);
    assert_eq!(copy(&login), sign_in("access-0", "refresh-0", ENDED));
    assert_eq!(account(&login), ours);
    paused.go();
    usage.ended();
    person.ended();
    assert_eq!(vendor(&h), ["renewed"]);
    assert_the_persons(&login, &[], &ours);
}

/// hgl-ai#3826: a host that stopped left the login's file empty or cut off.
#[test]
fn a_login_file_that_cannot_be_read_comes_back_from_a_binding() {
    for (text, forgets) in [("", true), ("{\"claudeAi", false)] {
        let h = Host::new();
        let login = login(&h, FAR, "refresh-0");
        let (one, two) = (h.where_("claude-a", 1), h.where_("claude-a", 2));
        write_private(&login.join(".credentials.json"), text);
        if forgets {
            assert_eq!(forget(&h, 1).code, 0);
        } else {
            h.where_("claude-a", 1);
            assert_eq!(copy(&one), renewed(1));
        }
        assert_eq!(copy(&login), renewed(1));
        assert_eq!(copy(&two), renewed(1));
    }
}

/// hgl-ai#3730: the login kept its refresh token alone, or lost only its end. The binding's
/// whole copy of the same sign-in brings it back.
#[test]
fn a_partly_cleared_login_comes_back_from_a_binding() {
    let no_end = json!({"claudeAiOauth": {"accessToken": "access-0", "refreshToken": "refresh-0"}});
    for left in [sign_in("", "refresh-0", 0), no_end] {
        let h = Host::new();
        let login = login(&h, FAR, "refresh-0");
        let one = h.where_("claude-a", 1);
        write(&login, &left);
        h.where_("claude-a", 2);
        assert_eq!(copy(&login), renewed(1), "{left}");
        assert_eq!(copy(&one), renewed(1), "{left}");
        assert_eq!(vendor(&h), ["renewed"], "{left}");
    }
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
    assert_eq!(copy(&login), renewed(2));
    assert_eq!(copy(&two), renewed(2));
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
    std::fs::write(h.root.join("vendor/log"), "renewed\n").unwrap();
    vendor_takes(&h, "refresh-1");
    write_private(&two.join(".credentials.json.hgl"), renewed(1).to_string());
    // A link to a file that a worker cannot read itself.
    let secret = h.root.join("secret");
    std::fs::write(&secret, renewed(7).to_string()).unwrap();
    let three = h.where_("claude-a", 3);
    std::fs::remove_file(three.join(".credentials.json")).unwrap();
    std::os::unix::fs::symlink(&secret, three.join(".credentials.json")).unwrap();
    std::fs::create_dir(three.join(".credentials.json.hgl")).unwrap();
    h.where_("claude-a", 1);
    for dir in [&login, &one, &two, &three] {
        assert_eq!(copy(dir), renewed(2), "{}", dir.display());
        assert!(!dir.join(".credentials.json.hgl").exists());
    }
    // Stopped after the vendor answered: the login's own directory is no worker's.
    std::fs::create_dir(login.join("renewal")).unwrap();
    write(&login.join("renewal"), &renewed(9));
    h.where_("claude-a", 1);
    assert_eq!(copy(&login), renewed(9));
    assert_eq!(copy(&one), renewed(9));
    assert!(!login.join("renewal").exists());
    assert_eq!(vendor(&h), ["renewed"; 2]);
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

/// As on macOS, where the CLI's own renewal wants the keychain (hgl-ai#5426): settle `login`
/// by the refresh token, on every platform of the tests.
async fn settle_by_exchange(h: &Host, login: &Path) {
    use hgl_ai_seat_claude::claude::{Config, renewal};
    let mut ctx = hgl_ai_kit::command::Ctx::default();
    ctx.env.insert("HOME".into(), h.root.clone().into());
    ctx.env.insert("PATH".into(), "/usr/bin:/bin".into());
    let mut cfg = Config::load(&h.host_file, &ctx).unwrap();
    cfg.keychain = true;
    drop(renewal::settle(&cfg, login, renewal::now()).await.unwrap());
}

#[tokio::test]
async fn a_renewal_by_the_refresh_token_reaches_the_login_and_its_bindings() {
    let h = Host::new();
    let login = login(&h, FAR, "refresh-0");
    let (one, two) = (h.where_("claude-a", 1), h.where_("claude-a", 2));
    write(&login, &sign_in("access-0", "refresh-0", ENDED));
    settle_by_exchange(&h, &login).await;
    for dir in [&login, &one, &two] {
        assert_eq!(copy(dir), renewed(1), "{}", dir.display());
    }
    assert!(!login.join("renewal").exists());
    // What a worker's CLI renewed is renewed by the vendor first, here too.
    vendor_takes(&h, "refresh-w");
    write(&one, &sign_in("access-w", "refresh-w", FAR + 9));
    settle_by_exchange(&h, &login).await;
    assert_eq!(vendor(&h), ["renewed"; 2]);
    assert!(!login.join("renewal.offer").exists());
}

/// A refused token is not tried again, and one without an answer is.
#[tokio::test]
async fn a_renewal_by_the_refresh_token_tells_a_refusal_from_no_answer() {
    let h = Host::new();
    let login = login(&h, ENDED, "refresh-0");
    let old = copy(&login);
    let down = h.root.join("vendor/down");
    std::fs::write(&down, "").unwrap();
    settle_by_exchange(&h, &login).await;
    assert_eq!(copy(&login), old);
    assert_eq!(vendor(&h), Vec::<String>::new());
    std::fs::remove_file(&down).unwrap();
    settle_by_exchange(&h, &login).await;
    assert_eq!(copy(&login), renewed(1));

    let gone = sign_in("access-x", "refresh-x", ENDED);
    write(&login, &gone);
    for _ in 0..2 {
        settle_by_exchange(&h, &login).await;
        assert_eq!(copy(&login), gone);
    }
    assert_eq!(vendor(&h), ["renewed", "refused"]);
}

/// A worker can write anything as its sign-in: a token that no environment can hold is
/// refused and holds up no `forget`, and scopes that are none are not asked for.
#[tokio::test]
async fn an_odd_offer_is_refused_or_put_right_before_the_exchange() {
    let h = Host::new();
    let login = login(&h, FAR, "refresh-w");
    let real = copy(&login);
    let one = h.where_("claude-a", 1);
    for odd in ["x\0y".to_owned(), "x y".to_owned(), "x".repeat(200_000)] {
        write(&one, &sign_in("access-x", &odd, FAR + 5));
        settle_by_exchange(&h, &login).await;
        assert_eq!(copy(&one), real);
    }
    assert_eq!(vendor(&h), Vec::<String>::new());
    let mut offer = sign_in("access-w", "refresh-w", FAR + 1);
    offer["claudeAiOauth"]["scopes"] = json!(["   ", "a\0b", ""]);
    write(&one, &offer);
    settle_by_exchange(&h, &login).await;
    assert_eq!(copy(&login), renewed(1));
    assert_eq!(copy(&one), renewed(1));
    assert_eq!(vendor(&h), ["renewed"]);
}
