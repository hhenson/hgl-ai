//! `install pairs FILE`: root's one step for service pairs (hgl-ai#4069). It makes the
//! protected directory of each unit that FILE names, with deploy's helper, the unit's
//! program and the first line of its journal, and lets the service login use fixed words
//! of the helper. It touches no service. `install pair UNIT` does the rest as the login.
use super::{console::User, *};
use crate::pair::{HANDS_OVER, ROOT, SLOTS, is_release, known, slot, slotted};
use std::os::unix::fs::{chown, symlink};

/// Of `units/deploy/helper`, in the order of the digest.
const HELPER: [(&str, u32); 4] = [
    ("common.sh", 0o644),
    ("hgl-ai-deploy", 0o755),
    ("pair.sh", 0o644),
    ("systemd-user-pair", 0o755),
];
const RULES: &str = "/etc/sudoers.d/hgl-v3-units";
const MARK: &str = "# Written by hgl-ai install pairs.\n";
const NEW: &str = ".new-";
/// What the helper runs, by these paths.
const TOOLS: [&str; 9] = [
    "bash",
    "busctl",
    "flock",
    "jq",
    "setpriv",
    "setsid",
    "sha256sum",
    "timeout",
    "unshare",
];

fn manager_seconds() -> u32 {
    540
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Plan {
    /// The v3 service login.
    account: String,
    /// How long one verb of a helper may wait for the login's services.
    #[serde(default = "manager_seconds")]
    manager_seconds: u32,
    #[serde(default = "step_wait")]
    step_wait: String,
    helper: Helper,
    #[serde(default)]
    unit: BTreeMap<String, New>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Helper {
    /// A directory with the four files.
    path: PathBuf,
    /// Of what `sha256sum` says of them.
    sha256: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct New {
    path: PathBuf,
    sha256: String,
    /// `COMMIT.BUILD`, the start of the journal.
    release: String,
    /// Whether its old process works on beside the new one.
    hands_over: Option<bool>,
}

type Files = Vec<(&'static str, u32, Vec<u8>)>;

impl Plan {
    fn read(path: &Path, uid: u32) -> Result<Self> {
        let plan: Self = owners_file(path, uid)?;
        ensure!(
            account_ok(&plan.account),
            "account must be a user of this host, and not root"
        );
        wait(&plan.step_wait)?;
        ensure!(
            (1..=99999).contains(&plan.manager_seconds),
            "manager_seconds must be from 1 to 99999"
        );
        for (name, unit) in &plan.unit {
            known(name)?;
            ensure!(
                is_release(&unit.release),
                "unit.{name}.release must be COMMIT.BUILD, 40 hex digits and the builder's ID"
            );
            ensure!(
                slotted(name) || unit.hands_over.is_none(),
                "{name} is no pair, so it has no hands_over"
            );
        }
        Ok(plan)
    }

    /// The helper's own files, the same for each unit.
    fn helper(&self) -> Result<Files> {
        let mut files = vec![];
        let mut sums = String::new();
        for (name, mode) in HELPER {
            let path = self.helper.path.join(name);
            let bytes =
                fs::read(&path).with_context(|| format!("cannot read {}", path.display()))?;
            sums += &format!("{}  {name}\n", digest(&bytes));
            files.push((name, mode, bytes));
        }
        ensure!(
            digest(sums.as_bytes()) == self.helper.sha256,
            "the helper is not the reviewed one: {}",
            self.helper.path.display()
        );
        Ok(files)
    }
}

fn profile(account: &str, name: &str, hands_over: bool) -> String {
    let dir = format!("{ROOT}/{name}");
    let mut text = format!("deploy_user {account}\nbinary {dir}/bin/{name}\nstage {dir}/stage\n");
    if slotted(name) {
        text += &format!("manager {dir}/systemd-user-pair\n");
        if hands_over {
            text += "hands_over yes\n";
        }
    }
    text
}

/// What the service login may do as root. Every word is fixed. The login is its number: by
/// default sudo takes a name in any case, so another login's `HGL-v3` too.
fn rules(uid: u32, units: &BTreeSet<String>) -> String {
    let mut text = MARK.to_owned();
    for name in units {
        let own: &[&str] = if !slotted(name) {
            &["status"]
        } else {
            &[
                "--reserved install-idle",
                "selection",
                "start-a",
                "start-b",
                "drain",
                "abandon",
            ]
        };
        let all = [
            "--supervised status",
            "--supervised check",
            "--reserved install",
            "rollback",
            "verify",
        ];
        for verb in all.iter().chain(own) {
            text += &format!(
                "#{uid} ALL=(root) NOPASSWD: NOSETENV: {ROOT}/{name}/hgl-ai-deploy {verb}\n"
            );
        }
    }
    text
}

/// By which the helper of a pair knows the login.
fn service_user(account: &str, uid: u32) -> String {
    format!("{account} {uid}\n")
}

fn write(path: &Path, bytes: &[u8], mode: u32) -> Result<()> {
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(bytes)?;
    file.set_permissions(fs::Permissions::from_mode(mode))?;
    Ok(file.sync_all()?)
}

fn directory(path: &Path, mode: u32) -> Result<()> {
    fs::create_dir(path)?;
    Ok(fs::set_permissions(path, fs::Permissions::from_mode(mode))?)
}

impl Owner<'_> {
    /// The units that have a directory. Each must be the same login's, by name and number.
    fn units(&self, account: &str, user: &User) -> Result<BTreeSet<String>> {
        let root = Path::new(ROOT);
        self.protected(&root.join("x"))?;
        let mut found = BTreeSet::new();
        if !self.at(root).exists() {
            return Ok(found);
        }
        for entry in fs::read_dir(self.at(root))? {
            let name = entry?.file_name().to_string_lossy().into_owned();
            if name.starts_with(NEW) {
                continue;
            }
            known(&name).with_context(|| format!("{ROOT}/{name} is not this command's"))?;
            let profile = self.there(&root.join(&name).join("profile"))?;
            let profile = profile.with_context(|| format!("{ROOT}/{name} has no profile"))?;
            ensure!(
                [false, true]
                    .map(|over| self::profile(account, &name, over).into_bytes())
                    .contains(&profile),
                "{ROOT}/{name}/profile is not what this command writes for {account}"
            );
            let stage = root.join(&name).join("stage");
            let of = self.at(&stage).symlink_metadata()?.uid();
            let same = !slotted(&name)
                || self.there(&root.join(&name).join("service-user"))?
                    == Some(service_user(account, user.uid).into_bytes());
            ensure!(
                of == user.uid && same,
                "{ROOT}/{name} was made for another UID than {}, which {account} has now. Remove the \
                 directory as root, and make it again",
                user.uid
            );
            found.insert(name);
        }
        Ok(found)
    }

    /// The whole directory of a unit, made beside its place and moved there at once.
    fn new_unit(
        &self,
        name: &str,
        new: &New,
        program: &[u8],
        helper: &Files,
        plan: &Plan,
        user: &User,
    ) -> Result<()> {
        let root = Path::new(ROOT);
        let tmp = self.at(&root.join(format!("{NEW}{name}")));
        if crate::refusal::seen(&tmp)?.is_some() {
            fs::remove_dir_all(&tmp)?;
        }
        let over = new.hands_over.unwrap_or(HANDS_OVER.contains(&name));
        let profile = profile(&plan.account, name, over);
        for (dir, mode) in [
            ("", 0o755),
            ("bin", 0o755),
            ("stage", 0o700),
            ("private", 0o700),
            ("private/a", 0o700),
            ("private/a/new", 0o700),
        ] {
            directory(&tmp.join(dir), mode)?;
        }
        for (file, mode, bytes) in helper {
            if slotted(name) || ["common.sh", "hgl-ai-deploy"].contains(file) {
                write(&tmp.join(file), bytes, *mode)?;
            }
        }
        write(&tmp.join("profile"), profile.as_bytes(), 0o644)?;
        if slotted(name) {
            let labels = SLOTS.map(|s| slot(name, s)).join(" ") + "\n";
            write(&tmp.join("labels"), labels.as_bytes(), 0o644)?;
            let user = service_user(&plan.account, user.uid);
            write(&tmp.join("service-user"), user.as_bytes(), 0o644)?;
            let seconds = format!("{}\n", plan.manager_seconds);
            write(&tmp.join("manager_seconds"), seconds.as_bytes(), 0o644)?;
        }
        write(&tmp.join("bin").join(name), program, 0o755)?;
        chown(tmp.join("stage"), Some(user.uid), Some(user.gid))?;

        // What the helper's journal has after an install: the same bytes, and their digests
        // beside the profile's.
        let state = tmp.join("private");
        let digests = format!(
            "{}  {ROOT}/{name}/profile\n{}  {ROOT}/{name}/bin/{name}\n",
            digest(profile.as_bytes()),
            new.sha256
        );
        write(&state.join("a/new").join(name), program, 0o755)?;
        write(&state.join("a/new/digests"), digests.as_bytes(), 0o600)?;
        let journal = format!("bootstrap {} over none\n", new.release);
        write(&state.join("a/journal"), journal.as_bytes(), 0o600)?;
        write(&state.join("a/phase"), b"complete\n", 0o600)?;
        write(&state.join("slot"), b"a\n", 0o600)?;
        symlink("a", state.join("live"))?;
        for dir in ["private/a/new", "private/a", "private", "bin", ""] {
            fs::File::open(tmp.join(dir))?.sync_all()?;
        }
        let place = self.at(&root.join(name));
        renameat_with(CWD, &tmp, CWD, &place, RenameFlags::NOREPLACE)?;
        fs::File::open(self.at(root))?.sync_all()?;
        report!("{ROOT}/{name}: made, with {}", new.release);
        Ok(())
    }

    /// Bring the helper of a unit that is there up to date. Its program and its journal
    /// are the helper's alone.
    fn update_unit(&self, name: &str, helper: &Files, plan: &Plan) -> Result<()> {
        let dir = Path::new(ROOT).join(name);
        let seconds = format!("{}\n", plan.manager_seconds).into_bytes();
        let mut files: Vec<_> = helper.iter().map(|(f, m, b)| (*f, *m, b)).collect();
        if !slotted(name) {
            files.truncate(2);
        } else {
            files.push(("manager_seconds", 0o644, &seconds));
        }
        let mut old = vec![];
        for (file, mode, bytes) in files {
            if self.there(&dir.join(file))?.as_ref() != Some(bytes) {
                old.push((file, mode, bytes));
            }
        }
        if old.is_empty() {
            report!("{}: as it was", dir.display());
            return Ok(());
        }
        // The helper's own lock, and nothing of a roll under way: its next step could want
        // the words that it started with.
        let state = self.at(&dir.join("private"));
        let _lock = locked(
            &state,
            &format!("the helper of {name} is at work. Run this again"),
        )?;
        let phase = fs::read_to_string(state.join("live/phase"))?;
        let slot = fs::read_to_string(state.join("slot"))?;
        ensure!(
            phase.trim() == "complete" && SLOTS.contains(&slot.trim()),
            "a roll of {name} is under way. Run this again when it has ended"
        );
        for (file, mode, bytes) in old {
            self.place(&dir.join(file), bytes, mode, RenameFlags::empty())?;
        }
        Ok(())
    }

    pub fn pairs(&self, file: &Path) -> Result<()> {
        self.as_root()?;
        let plan = Plan::read(file, self.uid)?;
        let limit = wait(&plan.step_wait)?;
        let account = plan.account.as_str();
        report!("Checking first. A refusal here has changed nothing.");
        let helper = plan.helper()?;
        let mut programs = BTreeMap::new();
        for (name, unit) in &plan.unit {
            let program = self.reviewed(&unit.path, &unit.sha256, name)?;
            programs.insert(name.as_str(), program);
        }
        let user = self.user(account)?;
        ensure!(user.uid != 0, "{account} is root");
        for tool in TOOLS {
            let path = Path::new("/usr/bin").join(tool);
            ensure!(
                self.at(&path).exists(),
                "{} is missing, which the helper runs",
                path.display()
            );
        }
        // Fails also for a login that systemd does not know, so has no manager.
        let ask = ["show-user", "--property=Linger", "--value", account];
        let linger = self.sys.run(&Cmd::new("loginctl").args(ask))?;
        ensure!(
            linger.ok() && linger.stdout.trim() == "yes",
            "{account} has no user manager of its own: loginctl enable-linger {account}"
        );
        let there = self.units(account, &user)?;
        for (name, new) in plan.unit.iter().filter(|(name, _)| there.contains(*name)) {
            let over = new
                .hands_over
                .unwrap_or(HANDS_OVER.contains(&name.as_str()));
            let has = self.there(&Path::new(ROOT).join(name).join("profile"))?;
            ensure!(
                has == Some(profile(account, name, over).into_bytes()),
                "{name} is there with another hands_over. This command does not change it. To keep \
                 it, say hands_over = {} in [unit.{name}]. To change it, go back first: install \
                 pair {name} --back",
                !over
            );
        }
        let before = self.there(Path::new(RULES))?;
        ensure!(
            before
                .as_ref()
                .is_none_or(|b| b.starts_with(MARK.as_bytes())),
            "{RULES} is not this command's file"
        );
        let mut all = there.clone();
        all.extend(plan.unit.keys().cloned());
        ensure!(!all.is_empty(), "the file names no unit, and none is there");

        let mut made = Made::default();
        let (_lock, work, _) = self.begin(&mut made)?;
        let wanted = rules(user.uid, &all);
        let draft = work.0.join("rules");
        write(&draft, wanted.as_bytes(), 0o440)?;
        self.run(
            Cmd::new("visudo").args(["-cf", text(&draft)?]),
            "the check of the sudo rules",
        )?;

        report!("Every check passed. Now the changes.");
        made.keep();
        let change = || -> Result<()> {
            self.dirs(Path::new(ROOT), 0o755)?;
            for name in &there {
                self.go_on()?;
                self.update_unit(name, &helper, &plan)?;
            }
            for (name, new) in plan.unit.iter().filter(|(name, _)| !there.contains(*name)) {
                self.go_on()?;
                self.new_unit(name, new, &programs[name.as_str()], &helper, &plan, &user)?;
            }
            if before.as_deref() != Some(wanted.as_bytes()) {
                self.place(
                    Path::new(RULES),
                    wanted.as_bytes(),
                    0o440,
                    RenameFlags::empty(),
                )?;
            }
            for name in &all {
                let helper = format!("{ROOT}/{name}/hgl-ai-deploy");
                let status = Cmd::new(&helper).arg("status").time_limit(Some(limit));
                let said = self.run(status, &format!("the helper of {name}"))?;
                let state = said.lines().next().unwrap_or_default().to_owned();
                // The login has its rights, by a word that changes nothing.
                let word = if slotted(name) { "selection" } else { "status" };
                let ask = self
                    .as_user(account, None, text(&user.home)?)
                    .args(["/usr/bin/sudo", "-n", "--", &helper, word])
                    .time_limit(Some(limit));
                self.run(
                    ask,
                    &format!("the helper of {name}, by {account} with sudo"),
                )?;
                report!("{name}: {state}");
            }
            Ok(())
        };
        change().map_err(|e| {
            anyhow::anyhow!(
                "{e:#}\nNo service was touched. Correct the cause and run the same command \
                 again: it goes on from here"
            )
        })?;
        report!(
            "No service was touched. manager_seconds {}, step_wait {}. Next, as {account}, one \
             at a time: install pair UNIT",
            plan.manager_seconds,
            plan.step_wait
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::Output;
    use hgl_ai_kit::testing::hub_process::OwnedDir;
    use std::cell::Cell;

    struct Host {
        dir: OwnedDir,
        ran: RefCell<Vec<String>>,
        refuse: Cell<Option<&'static str>>,
        /// Of `svc`.
        login: Cell<u32>,
    }

    impl System for Host {
        fn run(&self, cmd: &Cmd) -> std::io::Result<Output> {
            let line = cmd.line();
            let (uid, gid) = (self.login.get(), unsafe { libc::getegid() });
            let out = if self.refuse.get().is_some_and(|r| line.contains(r)) {
                Output::failure(1, "")
            } else if line == "getent passwd svc" {
                Output::success(format!("svc:x:{uid}:{gid}::/home/svc:/bin/sh\n"))
            } else if line == "loginctl show-user --property=Linger --value svc" {
                Output::success("yes\n")
            } else if line.ends_with("hgl-ai-deploy status") {
                Output::success("installed x\nprevious none\n")
            } else {
                assert!(
                    line.starts_with("visudo -cf ") || line.ends_with("hgl-ai-deploy selection"),
                    "{line}"
                );
                Output::success("")
            };
            self.ran.borrow_mut().push(line);
            Ok(out)
        }
    }

    const RELEASE: &str = "0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a.20261218-161000-2b3c4d";

    impl Host {
        fn new() -> Self {
            let host = Self {
                dir: OwnedDir::new("pairs").unwrap(),
                ran: Default::default(),
                refuse: Default::default(),
                login: Cell::new(unsafe { libc::geteuid() }),
            };
            for dir in ["base/usr/bin", "base/etc/sudoers.d", "helper"] {
                fs::create_dir_all(host.file(dir)).unwrap();
            }
            for tool in TOOLS {
                fs::write(host.at("/usr/bin").join(tool), "").unwrap();
            }
            for dir in ["base", "base/usr", "base/usr/bin", "base/etc"] {
                let mode = fs::Permissions::from_mode(0o755);
                fs::set_permissions(host.file(dir), mode).unwrap();
            }
            fs::set_permissions(host.at("/etc/sudoers.d"), fs::Permissions::from_mode(0o755))
                .unwrap();
            host.helper("1");
            for name in ["bridge", "lander", "deploy"] {
                fs::write(host.file(name), format!("{name} 1")).unwrap();
            }
            host
        }
        fn file(&self, name: &str) -> PathBuf {
            self.dir.path().join(name)
        }
        fn at(&self, path: &str) -> PathBuf {
            self.file("base").join(&path[1..])
        }
        fn unit(&self, path: &str) -> PathBuf {
            self.at(ROOT).join(path)
        }
        fn read(&self, path: &str) -> String {
            fs::read_to_string(self.unit(path)).unwrap()
        }
        fn helper(&self, version: &str) {
            for (name, _) in HELPER {
                fs::write(self.file("helper").join(name), format!("{name} {version}")).unwrap();
            }
        }
        fn run(&self, units: &[&str], more: &str) -> std::result::Result<(), String> {
            let sums: String = HELPER
                .iter()
                .map(|(name, _)| {
                    let bytes = fs::read(self.file("helper").join(name)).unwrap();
                    format!("{}  {name}\n", digest(&bytes))
                })
                .collect();
            let mut text = format!(
                "account = 'svc'\n{more}\n[helper]\npath = {:?}\nsha256 = '{}'\n",
                self.file("helper"),
                digest(sums.as_bytes())
            );
            for name in units {
                let sha = digest(format!("{name} 1").as_bytes());
                text += &format!(
                    "[unit.{name}]\npath = {:?}\nsha256 = '{sha}'\nrelease = '{RELEASE}'\n",
                    self.file(name)
                );
            }
            self.give(&text)
        }
        fn give(&self, text: &str) -> std::result::Result<(), String> {
            let file = self.file("pairs.toml");
            fs::write(&file, text).unwrap();
            fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
            self.ran.borrow_mut().clear();
            let owner = Owner {
                sys: self,
                uid: unsafe { libc::geteuid() },
                base: self.file("base"),
                installer: self.file("bridge"),
            };
            owner.pairs(&file).map_err(|e| e.to_string())
        }
        fn untouched(&self) -> bool {
            !self.at("/opt").exists() && !self.at(RULES).exists() && !self.at(LIBEXEC).exists()
        }
    }

    #[test]
    fn a_unit_gets_its_whole_directory_and_the_login_fixed_words() {
        let host = Host::new();
        host.run(&["bridge", "deploy"], "").unwrap();
        assert_eq!(
            host.read("bridge/profile"),
            "deploy_user svc\nbinary /opt/hgl-v3/units/bridge/bin/bridge\n\
             stage /opt/hgl-v3/units/bridge/stage\n\
             manager /opt/hgl-v3/units/bridge/systemd-user-pair\nhands_over yes\n"
        );
        assert_eq!(
            host.read("bridge/labels"),
            "hgl-v3-bridge-a.service hgl-v3-bridge-b.service\n"
        );
        let me = unsafe { libc::geteuid() };
        assert_eq!(host.read("bridge/service-user"), format!("svc {me}\n"));
        assert_eq!(host.read("bridge/manager_seconds"), "540\n");
        assert_eq!(
            host.read("bridge/private/live/journal"),
            format!("bootstrap {RELEASE} over none\n")
        );
        let profile = digest(host.read("bridge/profile").as_bytes());
        assert_eq!(
            host.read("bridge/private/a/new/digests"),
            format!(
                "{profile}  {ROOT}/bridge/profile\n{}  {ROOT}/bridge/bin/bridge\n",
                digest(b"bridge 1")
            )
        );
        for (path, mode) in [
            ("bridge", 0o755),
            ("bridge/stage", 0o700),
            ("bridge/private", 0o700),
            ("bridge/bin/bridge", 0o755),
            ("bridge/private/a/new/bridge", 0o755),
            ("bridge/hgl-ai-deploy", 0o755),
            ("bridge/profile", 0o644),
        ] {
            let has = host.unit(path).metadata().unwrap().mode() & 0o7777;
            assert_eq!(has, mode, "{path}");
        }
        // Deploy has no pair, so its helper knows no service.
        for file in ["labels", "service-user", "systemd-user-pair", "pair.sh"] {
            assert!(!host.unit("deploy").join(file).exists(), "{file}");
        }
        assert!(!host.read("deploy/profile").contains("manager"));

        let rules = fs::read_to_string(host.at(RULES)).unwrap();
        assert_eq!(host.at(RULES).metadata().unwrap().mode() & 0o7777, 0o440);
        let words = |unit: &str| -> Vec<String> {
            let start =
                format!("#{me} ALL=(root) NOPASSWD: NOSETENV: {ROOT}/{unit}/hgl-ai-deploy ");
            let lines = rules.lines().filter_map(|l| l.strip_prefix(&start));
            lines.map(str::to_owned).collect()
        };
        let both = [
            "--supervised status",
            "--supervised check",
            "--reserved install",
            "rollback",
            "verify",
        ];
        let pair = [
            "--reserved install-idle",
            "selection",
            "start-a",
            "start-b",
            "drain",
            "abandon",
        ];
        assert_eq!(words("bridge"), [&both[..], &pair].concat());
        assert_eq!(words("deploy"), [&both[..], &["status"]].concat());
        assert_eq!(rules.lines().count(), 1 + 11 + 6);
        // Root and the login each asked the helper, and nobody asked for a service.
        let ran = host.ran.borrow();
        assert!(ran.iter().any(|l| l.starts_with("runuser -u svc -- ")
            && l.ends_with("sudo -n -- /opt/hgl-v3/units/bridge/hgl-ai-deploy selection")));
        assert!(!ran.iter().any(|l| l.contains("systemctl")));
    }

    /// hgl-ai#8528
    #[test]
    fn state_hands_over_by_default() {
        let host = Host::new();
        fs::write(host.file("state"), "state 1").unwrap();
        host.run(&["state"], "").unwrap();
        let profile = host.read("state/profile");
        assert!(profile.ends_with("\nhands_over yes\n"), "{profile}");
    }

    /// hgl-ai#7287
    #[test]
    fn a_unit_without_a_service_has_no_manager_and_no_word_of_a_pair() {
        let host = Host::new();
        fs::write(host.file("tree"), "tree 1").unwrap();
        host.run(&["tree", "deploy"], "").unwrap();
        assert_eq!(
            host.read("tree/profile"),
            "deploy_user svc\nbinary /opt/hgl-v3/units/tree/bin/tree\n\
             stage /opt/hgl-v3/units/tree/stage\n"
        );
        for file in ["labels", "service-user", "systemd-user-pair", "pair.sh"] {
            assert!(!host.unit("tree").join(file).exists(), "{file}");
        }
        assert_eq!(host.read("tree/bin/tree"), "tree 1");
        let rules = fs::read_to_string(host.at(RULES)).unwrap();
        let words = |unit: &str| -> Vec<String> {
            let helper = format!("{ROOT}/{unit}/hgl-ai-deploy ");
            let lines = rules.lines().filter_map(|l| l.split_once(&helper));
            lines.map(|(_, word)| word.to_owned()).collect()
        };
        assert_eq!(words("tree").len(), 6);
        assert_eq!(words("tree"), words("deploy"));

        // A later run renews its helper too, and it takes no other way to end its work.
        host.helper("2");
        host.run(&[], "").unwrap();
        assert_eq!(host.read("tree/hgl-ai-deploy"), "hgl-ai-deploy 2");
        assert!(!host.unit("tree/pair.sh").exists());
        let text = format!(
            "account='svc'\n[helper]\npath='/x'\nsha256='x'\n[unit.tree]\npath='/x'\n\
             sha256='x'\nrelease='{RELEASE}'\nhands_over=false\n"
        );
        let why = host.give(&text).unwrap_err();
        assert!(why.contains("tree is no pair"), "{why}");
    }

    #[test]
    fn a_later_run_adds_units_and_renews_the_helper_and_no_program() {
        let host = Host::new();
        host.run(&["bridge"], "").unwrap();
        // Deploy has rolled it since.
        fs::write(host.unit("bridge/bin/bridge"), "bridge 2").unwrap();
        fs::write(host.unit("bridge/private/live/journal"), "install").unwrap();
        host.helper("2");
        // What an interrupted run left.
        fs::create_dir_all(host.unit(".new-lander/bin")).unwrap();
        host.run(&["lander"], "manager_seconds = 60").unwrap();
        for unit in ["bridge", "lander"] {
            for (file, _) in HELPER {
                assert_eq!(host.read(&format!("{unit}/{file}")), format!("{file} 2"));
            }
            assert_eq!(host.read(&format!("{unit}/manager_seconds")), "60\n");
        }
        assert_eq!(host.read("bridge/bin/bridge"), "bridge 2");
        assert_eq!(host.read("bridge/private/live/journal"), "install");
        assert!(!host.read("lander/profile").contains("hands_over"));
        assert!(!host.unit(".new-lander").exists());
        let rules = fs::read_to_string(host.at(RULES)).unwrap();
        assert!(rules.contains("units/bridge/") && rules.contains("units/lander/"));

        // A roll under way goes on with the helper that it began with.
        host.helper("3");
        fs::write(host.unit("bridge/private/slot"), "start b\n").unwrap();
        let why = host.run(&[], "manager_seconds = 60").unwrap_err();
        assert!(why.contains("a roll of bridge is under way"), "{why}");
        assert_eq!(host.read("bridge/pair.sh"), "pair.sh 2");
        fs::write(host.unit("bridge/private/slot"), "b\n").unwrap();
        let lock = fs::File::open(host.unit("bridge/private")).unwrap();
        lock.lock().unwrap();
        let why = host.run(&[], "manager_seconds = 60").unwrap_err();
        assert!(why.contains("is at work"), "{why}");
        lock.unlock().unwrap();
        host.run(&[], "manager_seconds = 60").unwrap();
        assert_eq!(host.read("bridge/pair.sh"), "pair.sh 3");
    }

    #[test]
    fn a_refused_check_changes_nothing() {
        let refused = |change: &dyn Fn(&Host), units: &[&str], more: &str, why: &str| {
            let host = Host::new();
            change(&host);
            let said = host.run(units, more).unwrap_err();
            assert!(said.contains(why), "{said}");
            assert!(host.untouched(), "{why}");
        };
        let none = |_: &Host| ();
        refused(&none, &["console"], "", "a login of its own");
        refused(&none, &["deploy-agent"], "", "no unit that deploy can roll");
        refused(&none, &[], "", "names no unit");
        refused(&none, &["bridge"], "manager_seconds = 0", "from 1 to 99999");
        refused(&none, &["bridge"], "step_wait = 'soon'", "is not a wait");
        refused(
            &|h| fs::write(h.file("bridge"), "bridge 2").unwrap(),
            &["bridge"],
            "",
            "bridge is not the reviewed file",
        );
        refused(
            &|h| fs::remove_file(h.at("/usr/bin/jq")).unwrap(),
            &["bridge"],
            "",
            "/usr/bin/jq is missing",
        );
        refused(
            &|h| h.refuse.set(Some("loginctl")),
            &["bridge"],
            "",
            "enable-linger svc",
        );
        refused(
            &|h| h.refuse.set(Some("visudo")),
            &["bridge"],
            "",
            "sudo rules",
        );
        // A helper with one changed file.
        let host = Host::new();
        let why = host
            .give("account='svc'\n[helper]\npath='/nowhere'\nsha256='x'")
            .unwrap_err();
        assert!(why.contains("cannot read /nowhere/common.sh"), "{why}");
        let text = format!(
            "account='svc'\n[helper]\npath={:?}\nsha256='{}'\n",
            host.file("helper"),
            digest(b"")
        );
        let why = host.give(&text).unwrap_err();
        assert!(why.contains("the helper is not the reviewed one"), "{why}");
        assert!(host.untouched());

        // Somebody else's rules.
        let host = Host::new();
        fs::write(host.at(RULES), "svc ALL=(ALL) ALL\n").unwrap();
        fs::set_permissions(host.at(RULES), fs::Permissions::from_mode(0o440)).unwrap();
        let why = host.run(&["bridge"], "").unwrap_err();
        assert!(why.contains("not this command's file"), "{why}");
        assert!(!host.at("/opt").exists());
    }

    /// hgl-ai#4183: by default sudo takes a name in any case, and a name can go to another UID.
    #[test]
    fn the_rights_and_the_units_are_a_uids() {
        for unit in ["bridge", "deploy"] {
            let host = Host::new();
            host.run(&[unit], "").unwrap();
            let rules = fs::read_to_string(host.at(RULES)).unwrap();
            let me = unsafe { libc::geteuid() };
            let rights: Vec<_> = rules.lines().skip(1).collect();
            assert!(!rights.is_empty());
            for line in rights {
                assert!(line.starts_with(&format!("#{me} ALL=(root) ")), "{line}");
            }
            // The rules by name of an earlier version go.
            let named = rules.replace(&format!("#{me} "), "svc ");
            fs::set_permissions(host.at(RULES), fs::Permissions::from_mode(0o600)).unwrap();
            fs::write(host.at(RULES), &named).unwrap();
            fs::set_permissions(host.at(RULES), fs::Permissions::from_mode(0o440)).unwrap();
            host.run(&[], "").unwrap();
            assert_eq!(fs::read_to_string(host.at(RULES)).unwrap(), rules);

            host.login.set(me + 1);
            for units in [&[][..], &["lander"]] {
                let why = host.run(units, "").unwrap_err();
                assert!(why.contains("was made for another UID"), "{why}");
            }
            assert_eq!(fs::read_to_string(host.at(RULES)).unwrap(), rules);
            assert!(!host.unit("lander").exists());
        }
        // The helper of a pair goes by a file of its own.
        let host = Host::new();
        host.run(&["bridge"], "").unwrap();
        fs::write(host.unit("bridge/service-user"), "svc 1\n").unwrap();
        let why = host.run(&[], "").unwrap_err();
        assert!(why.contains("was made for another UID"), "{why}");
    }

    #[test]
    fn a_run_that_was_cut_off_goes_on_from_there() {
        let host = Host::new();
        host.refuse.set(Some("hgl-ai-deploy selection"));
        let why = host.run(&["bridge"], "").unwrap_err();
        assert!(why.contains("run the same command again"), "{why}");
        host.refuse.set(None);
        host.run(&["bridge"], "").unwrap();
        // Another login, and another way of ending its work.
        let profile = host.unit("bridge/profile");
        let was = host.read("bridge/profile");
        fs::write(&profile, was.replace("hands_over yes\n", "")).unwrap();
        let why = host.run(&["bridge"], "").unwrap_err();
        assert!(why.contains("another hands_over"), "{why}");
        assert!(why.contains("say hands_over = false"), "{why}");
        fs::write(&profile, was.replace("svc", "other")).unwrap();
        let why = host.run(&[], "").unwrap_err();
        assert!(
            why.contains("not what this command writes for svc"),
            "{why}"
        );
    }
}
