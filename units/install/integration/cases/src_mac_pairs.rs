/// The printed script on real files, with a played launchd.
#[cfg(all(test, feature = "integration"))]
mod fixtures {
    use super::{tests::*, *};
    use hgl_ai_kit::testing::hub_process::OwnedDir;
    use std::{fs, path::PathBuf, process::Command};

    /// What the script runs of the system, by the name it is called with. A job that was
    /// told to stop ends while the script waits.
    const DOUBLE: &str = r#"#!/bin/sh
set -eu
state=${0%/bin/*}/state
real() { /usr/bin/stat -c "$1" "$3" 2>/dev/null || /usr/bin/stat -f "$2" "$3"; }
case "${0##*/}" in
id)
    case "$*" in
    -u) cat "$state/me" ;;
    '-u _seat') echo 471 ;;
    '-u _build') echo 472 ;;
    '-g _seat') cat "$state/seat-gid" 2>/dev/null || echo 20 ;;
    '-g _build') cat "$state/build-gid" 2>/dev/null || echo 20 ;;
    '-Gn _seat') cat "$state/groups" ;;
    '-Gn _build') echo staff ;;
    *) exit 1 ;;
    esac ;;
stat)
    case "$2" in
    %u) echo 0 ;;
    %Lp) real %a %Lp "$3" ;;
    '%u %Lp') echo "$(cat "$state/owner") $(real %a %Lp "$3")" ;;
    '%u %g %Lp') echo "$(cat "$state/shares-owner" 2>/dev/null || echo 0) $(cat "$state/shares-gid" 2>/dev/null || echo 20) $(real %a %Lp "$3")" ;;
    *) echo "0 $(real '%a %h' '%Lp %l' "$3")" ;;
    esac ;;
ls)
    if [ "$1" = -A ]; then exec /bin/ls "$@"; fi
    echo listed
    if [ "$2" = "$(cat "$state/acl")" ]; then echo ' 0: user:other allow write'; fi ;;
sudo)
    echo "$4" >> "$state/logins"
    if [ -e "$state/refuse.sudo" ]; then exit 1; fi
    case "$1 $2 $3 $4" in '-n -H -u #471' | '-n -H -u #472') ;; *) exit 1 ;; esac
    shift 4
    exec "$@" ;;
shasum)
    if [ -x /usr/bin/sha256sum ]; then exec /usr/bin/sha256sum; fi
    exec /usr/bin/shasum -a 256 ;;
lockf)
    [ ! -e "$state/locked.$3" ] || exit 75
    if [ -x /usr/bin/flock ]; then exec /usr/bin/flock -n "$3"; fi
    exec /usr/bin/lockf -t 0 "$3" ;;
sysctl) echo this-boot ;;
visudo | sync) ;;
chown)
    case "$1" in
        0:*) echo "${1#0:}" > "$state/shares-gid" ;;
    esac ;;
launchctl)
    for label; do :; done
    label=${label##*/}
    # What happens at that moment, by a test.
    if [ -e "$state/on.$1.$label" ]; then . "$state/on.$1.$label"; fi
    case "$1" in
    print)
        [ -e "$state/loaded.$label" ] || exit 113
        cat "$state/loaded.$label"
        exit 0 ;;
    kill) echo "$label" > "$state/told" ;;
    kickstart)
        if [ ! -e "$state/refuse.$label" ]; then
            { sed '$d' "$state/loaded.$label"; printf '\tpid = 8\n}\n'; } > "$state/new"
            mv "$state/new" "$state/loaded.$label"
        fi ;;
    bootout)
        how=$(cat "$state/bootout.$label" 2>/dev/null || echo done)
        case "$how" in
        refused) exit 5 ;;
        ending) echo "$label" > "$state/ending"; exit 36 ;;
        esac
        rm "$state/loaded.$label"
        [ "$how" = done ] || exit 5 ;;
    bootstrap)
        label=$(sed -n 's|.*<key>Label</key><string>\(.*\)</string>.*|\1|p' "$3")
        [ ! -e "$state/refuse.$label" ] || exit 5
        program=$(sed -n 's|.*<array><string>\([^<]*\)</string>.*|\1|p' "$3")
        login=$(sed -n 's|.*<key>UserName</key><string>\(.*\)</string>.*|\1|p' "$3")
        printf 'system/%s = {\n\tpath = %s\n\tprogram = %s\n\tusername = %s\n\tpid = 7\n}\n' \
            "$label" "$3" "$program" "$login" > "$state/loaded.$label" ;;
    esac
    echo "$1 $label" >> "$state/calls" ;;
*)
    # A script that waits for nothing ends here.
    echo nap >> "$state/naps"
    [ "$(wc -l < "$state/naps")" -lt 50 ]
    if [ -e "$state/ending" ]; then
        rm "$state/loaded.$(cat "$state/ending")" "$state/ending"
    fi
    if [ -e "$state/told" ]; then
        job=$state/loaded.$(cat "$state/told")
        rm "$state/told"
        grep -v pid "$job" > "$state/new"
        mv "$state/new" "$job"
        if [ -e "$state/late" ]; then mv "$state/late" "$job-b"; fi
    fi ;;
esac
"#;
    const HELPER: &str = "#!/bin/sh\ncase \"$*\" in\nstatus) cat \"${0%/*}/private/said\" 2>/dev/null || echo 'installed x' ;;\n\
                          verify) echo 'ready to roll' ;;\n*) exit 1 ;;\nesac\n";
    /// A shell writes what is run, so that no other test's child holds it open.
    const SETUP: &str = r#"cd "$1"
umask 022
mkdir bin state seat seat/services seat/services/bin seat/queue-bridge seat/queue-deploy \
    build build/services build/services/bin build/queue-builder build/queue-tester Library Library/LaunchDaemons sudoers.d
printf %s "$2" > bin/double
chmod 755 bin/double
for name in id stat ls sysctl sudo shasum visudo chown lockf sync launchctl sleep; do
    ln -s double "bin/$name"
done
printf %s "$3" > helper
printf 'reboot 1' > reboot
printf 'bridge 1' > seat/services/bin/bridge
printf 'deploy 1' > seat/services/bin/deploy
printf lock > seat/services/deploy.toml
mkdir seat/bin seat/units
for file in services/bin/roles units/roles; do printf 'roles 1' > "seat/$file"; done
for file in bin/tree units/tree; do printf 'tree 1' > "seat/$file"; done
for unit in builder tester; do printf '%s 1' "$unit" > "build/services/bin/$unit"; done
echo staff > state/groups
echo 0 > state/me
: > state/acl
echo 471 > state/owner
old() {
    plist=$PWD/Library/LaunchDaemons/org.hgl-ai.v3.$1.plist
    printf 'system/%s = {\n\tpath = %s\n\tprogram = %s\n\tusername = %s\n%s}\n' "$1" \
        "$plist" "$PWD/launch-$1" "$2" "$3" > "state/loaded.org.hgl-ai.v3.$1"
    printf '<key>%s</key><string>%s</string>\n' Label "org.hgl-ai.v3.$1" UserName "$2" > "$plist"
    echo "<array><string>$PWD/launch-$1</string><string>run</string></array>" >> "$plist"
    chmod 600 "$plist"
}
runs='	pid = 5
'
old bridge _seat "$runs"
old deploy _seat ''
if [ "$4" = workers ]; then
    old builder _build "$runs"
    old tester _build "$runs"
    : > build/queue-builder/ready
    : > build/queue-tester/ready
fi
: > seat/queue-bridge/ready
"#;

    struct Mac {
        root: PathBuf,
        workers: bool,
        script: PathBuf,
        _dir: OwnedDir,
    }

    impl Mac {
        fn new() -> Self {
            Self::of(false)
        }
        fn of(workers: bool) -> Self {
            // Of the parents of the two homes any may have `seat` in its name.
            let dir = OwnedDir::new("seat-mac-pairs").unwrap();
            let root = dir.path().canonicalize().unwrap();
            let at = root.to_str().unwrap();
            let made = Command::new("/bin/sh")
                .args(["-euc", SETUP, "setup", at, DOUBLE, HELPER])
                .arg(if workers { "workers" } else { "" })
                .status()
                .unwrap();
            assert!(made.success());
            let mac = Self {
                script: root.join("script"),
                root,
                workers,
                _dir: dir,
            };
            mac.print(|_, _| ());
            mac
        }
        /// Print the script anew, with a change of its input.
        fn print(&self, change: impl FnOnce(&mut Plan, &mut Facts)) {
            let at = self.root.to_str().unwrap();
            let mut plan = plan("/srv/reviewed/helper", &digest(HELPER.as_bytes()));
            plan.verify_seconds = 1;
            // Validate plain login homes, then relocate them like the system tools below.
            // Keep the real units path in the profiles whose digests render computes.
            const HOMES: &str = "/played/seat-mac-pairs";
            let mut facts = facts(HOMES, "bridge 1", "deploy 1");
            facts.units = format!("{at}/units");
            if self.workers {
                with_workers(&mut plan, &mut facts);
            }
            change(&mut plan, &mut facts);
            let printed = plan.render(&facts).unwrap();
            let mut script = printed.replace(HOMES, at);
            for (from, to) in [
                ("PATH=/usr/bin", format!("PATH={at}/bin:/usr/bin")),
                ("library=/Library", format!("library={at}/Library")),
                (
                    "rules=/private/etc/sudoers.d",
                    format!("rules={at}/sudoers.d"),
                ),
                ("helper=/srv/reviewed/helper", format!("helper={at}/helper")),
                ("reboot=/srv/reviewed/reboot", format!("reboot={at}/reboot")),
                (
                    "while [ -n \"$above\" ]",
                    format!("while [ \"$above\" != \"{at}\" ]"),
                ),
            ] {
                assert_eq!(script.matches(from).count(), 1, "{from}");
                script = script.replace(from, &to);
            }
            fs::write(&self.script, script).unwrap();
        }
        fn run(&self) -> Result<String> {
            self.call(&[])
        }
        fn call(&self, args: &[&str]) -> Result<String> {
            let out = Command::new("/bin/sh")
                .arg(&self.script)
                .args(args)
                .output()?;
            let said = [out.stdout, out.stderr].concat();
            let said = String::from_utf8(said)?;
            ensure!(out.status.success(), "{said}");
            Ok(said)
        }
        fn calls(&self) -> Vec<String> {
            let calls = fs::read_to_string(self.root.join("state/calls")).unwrap_or_default();
            let _ = fs::remove_file(self.root.join("state/calls"));
            let short = |line: &str| line.replace("org.hgl-ai.v3.", "");
            calls.lines().map(short).collect()
        }
        /// What launchd says of slot b, loaded from its own definition.
        fn other_slot(&self) -> String {
            let units = self.root.join("units/bridge");
            let units = units.display();
            format!(
                "system/x = {{\n\tpath = {units}/b.plist\n\tprogram = {units}/bin/bridge\n\
                 \tusername = _seat\n\tpid = 9\n}}\n"
            )
        }
        fn there(&self, path: &str) -> bool {
            self.root.join(path).symlink_metadata().is_ok()
        }
        fn read(&self, path: &str) -> String {
            fs::read_to_string(self.root.join(path)).unwrap()
        }
    }

    #[test]
    fn the_jobs_of_the_bootstrap_end_before_their_successors_start() {
        let mac = Mac::new();
        let said = mac.run().unwrap();
        assert!(said.contains("waiting for the end of bridge"), "{said}");
        assert_eq!(
            mac.calls(),
            [
                "disable deploy",
                "bootout deploy",
                "disable bridge",
                "kill bridge",
                "bootout bridge",
                "enable bridge-a",
                "bootstrap bridge-a",
                "enable deploy-agent",
                "bootstrap deploy-agent",
            ]
        );
        assert!(!mac.there("seat/queue-bridge/ready"));
        for (path, text) in [
            ("units/bridge/bin/bridge", "bridge 1".to_owned()),
            ("units/bridge/private/a/new/bridge", "bridge 1".into()),
            ("units/bridge/private/live/phase", "complete\n".into()),
            ("units/bridge/private/slot", "a\n".into()),
            ("units/deploy/bin/deploy", "deploy 1".into()),
            ("units/deploy/hgl-ai-reboot", "reboot 1".into()),
        ] {
            assert_eq!(mac.read(path), text, "{path}");
        }
        let rules = mac.read("sudoers.d/hgl-v3-mac-units");
        let reboot = mac.root.join("units/deploy/hgl-ai-reboot");
        let line = format!(
            "#471 ALL=(root) NOPASSWD: NOSETENV: {} reboot",
            reboot.display()
        );
        assert!(rules.lines().any(|l| l == line), "{rules}");
        assert!(!mac.there("units/deploy/private/slot"));
        let boot = "Library/LaunchDaemons/org.hgl-ai.v3.bridge-a.pair.plist";
        assert_eq!(mac.read(boot), mac.read("units/bridge/a.plist"));

        // Again, also after a roll to the other slot: nothing starts beside what runs.
        let root = &mac.root;
        fs::rename(
            root.join("state/loaded.org.hgl-ai.v3.bridge-a"),
            root.join("state/loaded.org.hgl-ai.v3.bridge-b"),
        )
        .unwrap();
        fs::write(root.join("units/bridge/private/slot"), "b\n").unwrap();
        fs::write(root.join("units/bridge/bin/bridge"), "bridge 2").unwrap();
        let slot = mac.read("units/bridge/b.plist");
        fs::write(root.join(boot), &slot).unwrap();
        mac.run().unwrap();
        let again = [
            "disable deploy",
            "disable bridge",
            "enable bridge-b",
            "enable deploy-agent",
        ];
        assert_eq!(mac.calls(), again);
        assert_eq!(mac.read("units/bridge/bin/bridge"), "bridge 2");
        assert_eq!(mac.read(boot), slot);
    }

    #[test]
    fn a_refusal_stops_no_job_and_a_cut_off_run_goes_on() {
        let mac = Mac::new();
        let bridge = mac.root.join("seat/services/bin/bridge");
        fs::write(&bridge, "other").unwrap();
        let e = mac.run().unwrap_err().to_string();
        assert!(e.contains("is not the reviewed file"), "{e}");
        fs::write(&bridge, "bridge 1").unwrap();
        let groups = mac.root.join("state/groups");
        fs::write(&groups, "staff admin\n").unwrap();
        let e = mac.run().unwrap_err().to_string();
        assert!(e.contains("is an admin"), "{e}");
        fs::write(&groups, "staff\n").unwrap();
        assert_eq!(mac.calls(), Vec::<String>::new());
        assert!(mac.there("seat/queue-bridge/ready") && !mac.there("units/bridge"));

        // Another reboot helper than the reviewed one: no copy and no grant. The next run goes on.
        let reboot = mac.root.join("reboot");
        fs::write(&reboot, "other").unwrap();
        let e = mac.run().unwrap_err().to_string();
        assert!(e.contains("is not the reviewed file"), "{e}");
        assert!(!mac.there("units"));
        assert!(!mac.there("sudoers.d/hgl-v3-mac-units"));
        assert_eq!(mac.calls(), Vec::<String>::new());
        fs::write(&reboot, "reboot 1").unwrap();

        // launchd does not take the pair. The old job is gone, and the next run ends it.
        let refuse = mac.root.join("state/refuse.org.hgl-ai.v3.bridge-a");
        fs::write(&refuse, "").unwrap();
        let e = mac.run().unwrap_err().to_string();
        assert!(e.contains("did not load org.hgl-ai.v3.bridge-a"), "{e}");
        assert!(!mac.there("state/loaded.org.hgl-ai.v3.deploy-agent"));
        mac.calls();
        fs::remove_file(refuse).unwrap();
        mac.run().unwrap();
        let calls = mac.calls();
        assert_eq!(
            calls.iter().filter(|c| c.starts_with("bootstrap")).count(),
            2
        );
        assert!(!calls.iter().any(|c| c.starts_with("kill")));
    }

    #[test]
    fn the_workers_move_one_after_the_other_as_their_own_login() {
        let case = "the_workers_move_one_after_the_other_as_their_own_login";
        if !crate::scratch_child(module_path!(), case).unwrap() {
            return;
        }
        let mac = Mac::of(true);
        // Before root's step each login can look, and changes nothing.
        for (me, not) in [
            ("472", "only _seat and root"),
            ("471", "only _build and root"),
        ] {
            fs::write(mac.root.join("state/me"), me).unwrap();
            let said = mac.call(&["check"]).unwrap();
            assert!(said.contains(not) && said.contains("DONE"), "{said}");
            assert!(mac.run().unwrap_err().to_string().contains("root runs"));
        }
        fs::write(mac.root.join("state/me"), "0").unwrap();
        let said = mac.call(&["check"]).unwrap();
        assert!(!said.contains("not checked"), "{said}");
        assert!(!mac.there("units") && mac.calls().is_empty());
        fs::remove_file(mac.root.join("state/logins")).unwrap();

        mac.run().unwrap();
        let mut wanted = vec!["disable deploy".to_owned(), "bootout deploy".into()];
        for unit in SERVICES {
            for call in ["disable", "kill", "bootout"] {
                wanted.push(format!("{call} {unit}"));
            }
            wanted.push(format!("enable {unit}-a"));
            wanted.push(format!("bootstrap {unit}-a"));
        }
        wanted.extend([
            "enable deploy-agent".into(),
            "bootstrap deploy-agent".into(),
        ]);
        assert_eq!(mac.calls(), wanted);
        for unit in WORKERS {
            assert!(!mac.there(&format!("build/queue-{unit}/ready")));
            assert_eq!(
                mac.read(&format!("units/{unit}/bin/{unit}")),
                format!("{unit} 1")
            );
            let job = mac.read(&format!("state/loaded.org.hgl-ai.v3.{unit}-a"));
            assert!(job.contains("username = _build"), "{job}");
        }
        // Each home is read as its own login.
        let logins = mac.read("state/logins");
        assert!(logins.contains("#471") && logins.contains("#472"));
        // Again: nothing starts beside what runs.
        mac.run().unwrap();
        let calls = mac.calls();
        let changed = |c: &&String| !c.starts_with("enable") && !c.starts_with("disable");
        assert_eq!(calls.iter().find(changed), None, "{calls:?}");
    }

    #[test]
    fn the_way_back_starts_the_jobs_of_the_bootstrap_and_can_be_repeated() {
        let mac = Mac::of(true);
        assert!(mac.call(&["back"]).unwrap().contains("nothing is there"));
        mac.run().unwrap();
        mac.calls();
        // One job does not come back. The next run goes on from there.
        let refuse = mac.root.join("state/refuse.org.hgl-ai.v3.builder");
        fs::write(&refuse, "").unwrap();
        let e = mac.call(&["back"]).unwrap_err().to_string();
        assert!(e.contains("did not load org.hgl-ai.v3.builder"), "{e}");
        assert!(mac.there("units") && !mac.there("sudoers.d/hgl-v3-mac-units"));
        assert!(!mac.there("state/loaded.org.hgl-ai.v3.deploy-agent"));
        fs::remove_file(refuse).unwrap();
        mac.calls();
        let said = mac.call(&["back"]).unwrap();
        assert!(said.contains("DONE"), "{said}");
        let calls = mac.calls();
        assert!(!calls.contains(&"bootstrap bridge".to_owned()), "{calls:?}");
        for unit in SERVICES {
            let home = if unit == BRIDGE { "seat" } else { "build" };
            assert!(mac.there(&format!("{home}/queue-{unit}/ready")));
            assert!(mac.there(&format!("state/loaded.org.hgl-ai.v3.{unit}")));
            assert!(!mac.there(&format!("state/loaded.org.hgl-ai.v3.{unit}-a")));
            let boot = format!("Library/LaunchDaemons/org.hgl-ai.v3.{unit}-a.pair.plist");
            assert!(!mac.there(&boot));
        }
        assert!(!mac.there("units") && mac.there("units.back-1/builder/private/slot"));
        // And there again.
        mac.run().unwrap();
        assert!(mac.there("state/loaded.org.hgl-ai.v3.tester-a"));
        assert!(!mac.there("state/loaded.org.hgl-ai.v3.tester"));
    }

    /// What the login starts as `tree`, as `install pair` writes it.
    fn launch_tree(mac: &Mac) {
        let program = mac.root.join("units/tree/bin/tree");
        let text = format!("#!/bin/sh\nexec {} \"$@\"\n", program.display());
        mac.put("seat/units/tree", &text);
    }

    /// hgl-ai#7292
    #[test]
    fn a_command_gets_its_place_and_no_job_of_launchd() {
        let mac = Mac::new();
        mac.print(with_commands);
        // The staged program is checked before anything is made.
        mac.put("seat/bin/tree", "other");
        for args in [&["check"][..], &[]] {
            mac.refused(args, "is not the reviewed file");
            assert!(!mac.there("units") && mac.calls().is_empty());
        }
        mac.put("seat/bin/tree", "tree 1");
        mac.call(&["check"]).unwrap();
        assert!(!mac.there("units") && mac.calls().is_empty());

        let said = mac.run().unwrap();
        for part in [
            "next, as _seat, if not done yet: install pair tree",
            "deploy rolls bridge roles tree and itself",
            "tree is ready to roll",
        ] {
            assert!(said.contains(part), "{part}: {said}");
        }
        let calls = mac.calls();
        let of_command = |call: &&String| call.contains("roles") || call.contains("tree");
        assert_eq!(calls.iter().find(of_command), None, "{calls:?}");
        for name in ["roles", "tree"] {
            let program = mac.read(&format!("units/{name}/bin/{name}"));
            assert_eq!(program, format!("{name} 1"));
            assert!(mac.there(&format!("units/{name}/private/live/journal")));
            for file in ["private/slot", "labels", "a.plist"] {
                assert!(!mac.there(&format!("units/{name}/{file}")), "{name} {file}");
            }
        }
        // The login can start what it cannot write.
        use std::os::unix::fs::PermissionsExt;
        for (path, wanted) in [
            ("units", 0o755),
            ("units/tree", 0o755),
            ("units/tree/bin", 0o755),
            ("units/tree/bin/tree", 0o755),
            ("units/tree/private", 0o700),
        ] {
            let mode = mac.root.join(path).metadata().unwrap().permissions();
            assert_eq!(mode.mode() & 0o777, wanted, "{path}");
        }

        // Again, also after a roll and with a launcher of the login.
        mac.put("units/tree/bin/tree", "tree 2");
        mac.put(
            "units/tree/private/live/journal",
            &format!("install {TWO} over {ONE}\n"),
        );
        launch_tree(&mac);
        mac.run().unwrap();
        assert_eq!(mac.read("units/tree/bin/tree"), "tree 2");
        mac.calls();
        mac.put("units/tree/private/said", "install x\n");
        for args in [&["check"][..], &[]] {
            mac.refused(args, "a roll of tree is under way");
            assert!(mac.calls().is_empty());
        }
    }

    /// Else each call of the login would start a program that is gone.
    #[test]
    fn the_way_back_waits_until_the_login_starts_its_commands_itself() {
        let mac = Mac::moved();
        // The plan of `moved` has none, and the way back is of the plan that was installed.
        mac.goes_back();
        mac.print(with_commands);
        mac.run().unwrap();
        mac.calls();
        launch_tree(&mac);
        mac.stays("First, as _seat: install pair tree --back");
        // A file that cannot be looked at is no answer.
        mac.remove("seat/units/tree");
        mac.stays("cannot read");
        // Nor is a sudo that starts nothing, whose status is that of a grep without a match.
        launch_tree(&mac);
        mac.put("state/refuse.sudo", "");
        mac.stays("cannot read");
        mac.remove("state/refuse.sudo");
        mac.put("seat/units/tree", "tree 1");
        mac.put("units/roles/private/said", "install x\n");
        mac.stays("a roll of roles is under way");
        mac.remove("units/roles/private/said");
        mac.goes_back();
        assert_eq!(mac.read("units.back-2/tree/bin/tree"), "tree 1");
    }

    impl Mac {
        /// After root's step, with no call counted.
        fn moved() -> Self {
            let mac = Self::of(true);
            mac.run().unwrap();
            mac.calls();
            mac
        }
        fn put(&self, path: &str, text: &str) {
            fs::write(self.root.join(path), text).unwrap();
        }
        fn remove(&self, path: &str) {
            fs::remove_file(self.root.join(path)).unwrap();
        }
        fn refused(&self, args: &[&str], why: &str) {
            let e = self.call(args).unwrap_err().to_string();
            assert!(e.contains(why), "{why}: {e}");
        }
        /// `back` says why not, and has changed nothing.
        fn stays(&self, why: &str) {
            self.refused(&["back"], why);
            assert_eq!(self.calls(), Vec::<String>::new(), "{why}");
            assert!(self.there(GUARD) && self.there(RULES), "{why}");
            assert!(!self.there("build/queue-builder/ready"), "{why}");
        }
        fn goes_back(&self) {
            let said = self.call(&["back"]).unwrap();
            assert!(said.contains("DONE: deploy rolls nothing here"), "{said}");
            assert!(!self.there("units") && !self.there(GUARD) && !self.there(RULES));
            self.calls();
        }
    }
    const GUARD: &str = "Library/LaunchDaemons/org.hgl-ai.v3.deploy-agent.plist";
    const RULES: &str = "sudoers.d/hgl-v3-mac-units";
    const JOB: &str = "state/loaded.org.hgl-ai.v3";
    const TWO: &str = "0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b.20261219-161000-2b3c4d";

    #[test]
    fn the_way_back_waits_for_a_roll_that_is_under_way() {
        let mac = Mac::moved();
        let slot = "units/builder/private/slot";
        for step in ["start b\n", "switch b\n"] {
            mac.put(slot, step);
            mac.stays("a roll of builder is under way");
        }
        mac.put(slot, "a\n");
        for (file, text, why) in [
            (
                "units/deploy/private/said",
                "install x\n",
                "a roll of deploy is",
            ),
            (
                "units/tester/private/said",
                "install x\n",
                "a roll of tester is",
            ),
            (
                "units/bridge/private/ending",
                "this-boot b\n",
                "an abandon is",
            ),
            (
                "seat/work/agent.lock.rolling",
                "x\n",
                "agent.lock.rolling is there",
            ),
        ] {
            fs::create_dir_all(mac.root.join("seat/work")).unwrap();
            mac.put(file, text);
            mac.stays(why);
            mac.remove(file);
        }
        // An earlier try ended the agent, which alone can end the roll.
        mac.put(slot, "start b\n");
        let agent = format!("{JOB}.deploy-agent");
        let runs = mac.read(&agent);
        mac.remove(&agent);
        mac.stays("Only the agent can end that roll. Start it: launchctl enable");
        mac.put(&agent, &runs);

        // One begins between the look and the end of the agent. The agent gets it back.
        mac.put(slot, "a\n");
        for (file, during, after) in [
            (slot, "start b", "a"),
            ("units/deploy/private/said", "install x", "installed x"),
        ] {
            let hook = "state/on.bootout.org.hgl-ai.v3.deploy-agent";
            let path = mac.root.join(file);
            mac.put(hook, &format!("echo '{during}' > '{}'", path.display()));
            mac.refused(&["back"], "a roll began meanwhile");
            mac.remove(hook);
            assert_eq!(
                mac.calls(),
                [
                    "disable deploy-agent",
                    "bootout deploy-agent",
                    "enable deploy-agent",
                    "bootstrap deploy-agent"
                ]
            );
            assert!(mac.there(GUARD) && mac.there(RULES) && mac.there(&agent));
            mac.put(file, &format!("{after}\n"));
        }
        // A note from before a restart of the host is no abandon under way.
        mac.put("units/bridge/private/ending", "last-boot b\n");
        mac.goes_back();
    }

    #[test]
    fn the_way_back_is_of_the_plan_that_was_installed() {
        let mac = Mac::moved();
        mac.print(|p, _| (p.bridge, p.tester) = (None, None));
        mac.stays("which this script does not know");
        mac.print(|p, _| p.agent_exit_seconds = 7);
        mac.stays("another ");
        mac.print(|p, _| p.tester_exit_seconds = 7);
        mac.stays("another ");
        mac.print(|_, _| ());
        let rules = mac.read(RULES);
        let bits = |bits| {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::Permissions::from_mode(bits);
            fs::set_permissions(mac.root.join(RULES), mode).unwrap();
        };
        bits(0o640);
        mac.put(RULES, "other\n");
        bits(0o440);
        mac.stays("another ");
        bits(0o640);
        mac.put(RULES, &rules);
        bits(0o440);
        let boot = "Library/LaunchDaemons/org.hgl-ai.v3.builder-a.pair.plist";
        let kept = mac.read(boot);
        mac.put(boot, &mac.read("units/builder/b.plist"));
        mac.stays("another ");
        mac.put(boot, &kept);

        // What a run that was cut off had not made yet is no obstacle.
        for path in [
            GUARD,
            RULES,
            "Library/LaunchDaemons/org.hgl-ai.v3.tester-a.pair.plist",
        ] {
            mac.remove(path);
        }
        for job in ["deploy-agent", "tester-a"] {
            mac.remove(&format!("{JOB}.{job}"));
        }
        fs::remove_dir_all(mac.root.join("units/tester")).unwrap();
        fs::create_dir(mac.root.join("units/.new-tester")).unwrap();
        mac.goes_back();
        assert!(mac.there(&format!("{JOB}.tester")));
    }

    #[test]
    fn what_is_left_of_a_unit_without_its_directory_is_refused_before_a_change() {
        let mac = Mac::moved();
        let at = |path: &str| mac.root.join(path);
        let gone = |what: &str, why: &str| {
            mac.stays(why);
            for args in [&["check"][..], &[]] {
                mac.refused(args, why);
                assert!(mac.calls().is_empty() && !mac.there(what), "{why}");
            }
        };
        let boot = "Library/LaunchDaemons/org.hgl-ai.v3.tester-a.pair.plist";
        let (a, b) = (format!("{JOB}.tester-a"), format!("{JOB}.tester-b"));
        let (tester, of_b) = ("units/tester", at("units/tester/b.plist"));
        let runs = mac.read(&a);
        fs::rename(at(tester), at("tester")).unwrap();
        // The pair as it runs, its job alone, the other slot alone, and its file alone.
        gone(tester, "tester is gone, but ");
        fs::rename(at(boot), at("boot")).unwrap();
        gone(
            tester,
            "tester is gone, but launchd has org.hgl-ai.v3.tester-a",
        );
        mac.remove(&a);
        mac.put(
            &b,
            &runs.replace(at(boot).to_str().unwrap(), of_b.to_str().unwrap()),
        );
        gone(
            tester,
            "tester is gone, but launchd has org.hgl-ai.v3.tester-b",
        );
        mac.remove(&b);
        fs::rename(at("boot"), at(boot)).unwrap();
        gone(tester, "tester-a.pair.plist is there");
        fs::rename(at("tester"), at(tester)).unwrap();
        mac.put(&a, &runs);

        // The same for the agent, and where all of it is gone.
        fs::rename(at("units/deploy"), at("deploy")).unwrap();
        gone("units/deploy", "deploy is gone, but ");
        fs::rename(at("deploy"), at("units/deploy")).unwrap();
        fs::rename(at("units"), at("all")).unwrap();
        gone("units", "is gone, but ");
        fs::rename(at("all"), at("units")).unwrap();
        mac.goes_back();
    }

    #[test]
    fn no_stage_runs_from_the_look_of_the_way_back_to_its_end() {
        let mac = Mac::moved();
        for (lock, why) in [
            ("state/locked.8", "a stage of this login is"),
            ("state/locked.7", "a stage of _build is"),
        ] {
            mac.put(lock, "");
            mac.stays(why);
            mac.remove(lock);
        }
        // At its last request to launchd each home is still held.
        let tries = "for home in seat build; do (exec 5<\"${state%/state}/$home\"\n\
                     \"${state%/state}/bin/lockf\" -t 0 5) && echo $home >> \"$state/free\" || :; done\n";
        mac.put("state/on.bootstrap.org.hgl-ai.v3.deploy.plist", tries);
        mac.goes_back();
        assert!(!mac.there("state/free"), "{}", mac.read("state/free"));
        // Nothing holds them afterwards.
        let hook = format!("state={}/state\n{tries}", mac.root.display());
        let free = Command::new("/bin/sh").args(["-c", &hook]).status();
        assert!(free.unwrap().success());
        assert_eq!(mac.read("state/free"), "seat\nbuild\n");
    }

    #[test]
    fn the_way_back_ends_only_with_what_launchd_has_done() {
        let mac = Mac::moved();
        // The request to unload a slot: refused, on its way, or done with a lost reply.
        mac.put("state/bootout.org.hgl-ai.v3.bridge-a", "refused\n");
        let hook = "state/on.bootout.org.hgl-ai.v3.bridge-a";
        mac.put(hook, "cp \"$state/naps\" \"$state/naps.before\"\n");
        mac.refused(
            &["back"],
            "did not take the request to unload org.hgl-ai.v3.bridge-a",
        );
        assert_eq!(
            mac.read("state/naps"),
            mac.read("state/naps.before"),
            "it waits for nothing"
        );
        mac.remove(hook);
        let boot = "Library/LaunchDaemons/org.hgl-ai.v3.bridge-a.pair.plist";
        assert!(mac.there("units") && mac.there(boot));
        assert!(mac.there(&format!("{JOB}.bridge-a")) && !mac.there(&format!("{JOB}.bridge")));
        mac.put("state/bootout.org.hgl-ai.v3.bridge-a", "ending\n");
        mac.put("state/bootout.org.hgl-ai.v3.builder-a", "lost\n");
        // The bootstrap's job of deploy does not come back.
        mac.put("state/refuse.org.hgl-ai.v3.deploy", "");
        mac.refused(&["back"], "did not load org.hgl-ai.v3.deploy");
        assert!(mac.there("units") && !mac.there("units.back-1"));
        for unit in SERVICES {
            assert!(mac.there(&format!("{JOB}.{unit}")) && !mac.there(&format!("{JOB}.{unit}-a")));
        }
        mac.remove("state/refuse.org.hgl-ai.v3.deploy");
        mac.goes_back();
        assert!(mac.there(&format!("{JOB}.deploy")));
    }

    #[test]
    fn a_look_refuses_what_the_run_would_refuse_and_makes_nothing() {
        let mode = |mac: &Mac, path: &str, bits| {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::Permissions::from_mode(bits);
            fs::set_permissions(mac.root.join(path), mode).unwrap();
        };
        let mac = Mac::of(true);
        let boot = "Library/LaunchDaemons/org.hgl-ai.v3.tester-a.pair.plist";
        for (path, bits, why) in [
            (GUARD, 0o644, "another "),
            (RULES, 0o440, "another "),
            (boot, 0o644, "tester is gone, but "),
        ] {
            mac.put(path, "other\n");
            mode(&mac, path, bits);
            for args in [&["check"][..], &[]] {
                mac.refused(args, why);
                assert!(!mac.there("units") && mac.calls().is_empty(), "{path}");
            }
            fs::remove_file(mac.root.join(path)).unwrap();
        }

        let mac = Mac::moved();
        let slot = "units/builder/private/slot";
        let reboot = "units/deploy/hgl-ai-reboot";
        for (path, text, why) in [
            (slot, "start b\n", "a roll of builder is under way"),
            (slot, "b\n", "another "),
            ("units/tester/profile", "other\n", "another "),
            ("units/bridge/hgl-ai-deploy", "other\n", "another helper"),
            (reboot, "other\n", "another helper"),
        ] {
            let kept = mac.read(path);
            mac.put(path, text);
            for args in [&["check"][..], &[]] {
                mac.refused(args, why);
                assert!(mac.calls().is_empty(), "{path}");
            }
            mac.put(path, &kept);
        }
        let ending = "units/bridge/private/ending";
        mac.put(ending, "this-boot b\n");
        mac.refused(&["check"], "an abandon is not finished");
        // One from before a restart is the helper's to remove, and not the look's.
        mac.put(ending, "last-boot b\n");
        mac.call(&["check"]).unwrap();
        assert!(mac.there(ending));
        // The agent rolls itself. The build login cannot see that.
        let marker = "seat/work/agent.lock.rolling";
        fs::create_dir_all(mac.root.join("seat/work")).unwrap();
        mac.put(marker, "x\n");
        for args in [&["check"][..], &[]] {
            mac.refused(args, "agent.lock.rolling is there");
            assert!(mac.calls().is_empty());
        }
        mac.put("state/me", "471");
        mac.refused(&["check"], "agent.lock.rolling is there");
        mac.put("state/me", "472");
        let said = mac.call(&["check"]).unwrap();
        let line = |l: &str| l.starts_with("not checked, as only _seat") && l.ends_with(marker);
        assert!(said.lines().any(line), "{said}");
        mac.remove(marker);
        // Without root it says what it cannot see.
        for me in ["471", "472"] {
            mac.put("state/me", me);
            let said = mac.call(&["check"]).unwrap();
            for part in ["the journal and the slot of builder", RULES] {
                let line = |l: &&str| l.starts_with("not checked") && l.ends_with(part);
                assert!(said.lines().any(|l| line(&l)), "{part}: {said}");
            }
            mac.put(
                "units/tester/profile.kept",
                &mac.read("units/tester/profile"),
            );
            mac.put("units/tester/profile", "other\n");
            mac.refused(&["check"], "another ");
            mac.put(
                "units/tester/profile",
                &mac.read("units/tester/profile.kept"),
            );
        }
        assert!(mac.calls().is_empty());
    }

    #[test]
    fn a_unit_that_was_rolled_comes_back_as_the_release_of_the_agents_report() {
        let mac = Mac::moved();
        // A whole roll of the builder, to slot b.
        let journal = "units/builder/private/live/journal";
        mac.put(
            journal,
            &format!("{}install {TWO} over {ONE}\n", mac.read(journal)),
        );
        mac.put("units/builder/private/slot", "b\n");
        mac.put("units/builder/bin/builder", "builder 2");
        let boot = "Library/LaunchDaemons/org.hgl-ai.v3.builder-a.pair.plist";
        mac.put(boot, &mac.read("units/builder/b.plist"));
        let runs = mac.read(&format!("{JOB}.builder-a"));
        mac.put(
            &format!("{JOB}.builder-b"),
            &runs.replace("pid = 7", "pid = 9"),
        );
        mac.remove(&format!("{JOB}.builder-a"));
        mac.goes_back();
        assert!(!mac.there(&format!("{JOB}.builder-b")));

        // The first release again would stop the agent at its next roll.
        for args in [&["check"][..], &[]] {
            mac.refused(args, &format!("builder was at {TWO} before the way back"));
            assert!(mac.calls().is_empty() && !mac.there("units"));
        }
        mac.put("state/me", "472");
        let said = mac.call(&["check"]).unwrap();
        assert!(said.contains("only root can") && said.contains("units.back-1/builder"));
        mac.put("state/me", "0");
        // Its name alone, with the bytes of the first one still staged.
        mac.print(|p, _| p.builder = Some(TWO.into()));
        for args in [&["check"][..], &[]] {
            mac.refused(args, "the staged builder is not the program of ");
            assert!(mac.calls().is_empty() && !mac.there("units"));
        }
        mac.put("build/services/bin/builder", "builder 2");
        mac.print(|p, f| {
            p.builder = Some(TWO.into());
            f.programs.insert("builder".into(), digest(b"builder 2"));
        });
        mac.run().unwrap();
        assert_eq!(mac.read(journal), format!("bootstrap {TWO} over none\n"));
        assert_eq!(mac.read("units/builder/private/slot"), "a\n");
        mac.calls();
        // The newest of two archives counts.
        mac.goes_back();
        mac.run().unwrap();
    }

    /// A change of the Mac, and what the script says of it.
    type Case<'a> = (&'a dyn Fn(), &'a str);

    #[test]
    fn what_is_not_roots_own_or_of_another_job_is_refused_before_a_job_is_touched() {
        let mac = Mac::new();
        let at = |path: &str| mac.root.join(path);
        let refused = |why: &str| {
            let e = mac.run().unwrap_err().to_string();
            assert!(e.contains(why), "{why}: {e}");
            assert_eq!(mac.calls(), Vec::<String>::new(), "{why}");
            assert!(mac.there("seat/queue-bridge/ready"), "{why}");
        };
        let mode = |path: &str, bits| {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(at(path), fs::Permissions::from_mode(bits)).unwrap();
        };
        // The settings that the script was made for.
        fs::write(at("seat/services/deploy.toml"), "other lock").unwrap();
        refused("is not the reviewed file");
        fs::write(at("seat/services/deploy.toml"), "lock").unwrap();

        // Another guard.
        let guard = "Library/LaunchDaemons/org.hgl-ai.v3.deploy-agent.plist";
        fs::write(at(guard), "other").unwrap();
        mode(guard, 0o644);
        refused("another ");
        fs::remove_file(at(guard)).unwrap();

        let boot = "Library/LaunchDaemons/org.hgl-ai.v3.bridge-a.pair.plist";
        let helper = "units/deploy/hgl-ai-deploy";
        let reboot = "units/deploy/hgl-ai-reboot";
        let (slot, files) = ("units/bridge/private/slot", "units/bridge/profile");
        let foreign = |job: &str, from: &str, to: &str| {
            let name = format!("state/loaded.org.hgl-ai.v3.{job}");
            let text = mac.read("state/loaded.org.hgl-ai.v3.bridge");
            assert!(text.contains(from));
            fs::write(at(&name), text.replace(from, to)).unwrap();
        };
        foreign("deploy-agent", "_seat", "_seat");
        refused("of another definition");
        assert!(!mac.there("units/deploy"));
        fs::remove_file(at("state/loaded.org.hgl-ai.v3.deploy-agent")).unwrap();
        // From here on the units are there.
        let stage = at("units/deploy/stage");
        fs::write(at("state/acl"), stage.to_str().unwrap()).unwrap();
        refused("has an ACL");
        assert!(mac.there("units/deploy"));
        fs::write(at("state/acl"), "").unwrap();
        let settings = "seat/services/deploy.toml";
        let (stage, ending) = ("units/bridge/stage", "units/bridge/private/ending");
        let cases: [Case; 21] = [
            (
                &|| fs::write(at(settings), "other lock").unwrap(),
                "is not the reviewed file",
            ),
            (
                &|| fs::write(at("state/locked.8"), "").unwrap(),
                "a stage of this login",
            ),
            (&|| mode(stage, 0o755), "is not the private directory"),
            (
                &|| fs::write(at("state/owner"), "472").unwrap(),
                "is not the private directory",
            ),
            (
                &|| {
                    let stage = at("units/deploy/stage");
                    fs::write(at("state/acl"), stage.to_str().unwrap()).unwrap();
                },
                "has an ACL",
            ),
            (
                &|| fs::write(at(ending), "this-boot b\n").unwrap(),
                "an abandon is not finished",
            ),
            // The right definition of the other slot, beside a right boot file.
            (
                &|| {
                    fs::write(at(boot), mac.read("units/bridge/a.plist")).unwrap();
                    mode(boot, 0o644);
                    fs::write(at("state/loaded.org.hgl-ai.v3.bridge-b"), mac.other_slot()).unwrap();
                },
                "bridge-b is still loaded",
            ),
            (&|| mode(helper, 0o775), "is no file of root alone"),
            (&|| mode(reboot, 0o775), "is no file of root alone"),
            (
                &|| fs::write(at(reboot), "other").unwrap(),
                "is another helper",
            ),
            (
                &|| {
                    fs::rename(at(helper), at("elsewhere")).unwrap();
                    std::os::unix::fs::symlink(at("elsewhere"), at(helper)).unwrap();
                },
                "is no file of root alone",
            ),
            (
                &|| fs::hard_link(at(helper), at("second")).unwrap(),
                "is no file of root alone",
            ),
            (
                &|| fs::write(at("state/acl"), at(helper).to_str().unwrap()).unwrap(),
                "has an ACL",
            ),
            (
                &|| fs::write(at("state/acl"), at(files).to_str().unwrap()).unwrap(),
                "has an ACL",
            ),
            (&|| mode(files, 0o664), "is no file of root alone"),
            (
                &|| {
                    fs::write(at(boot), mac.read("units/bridge/b.plist")).unwrap();
                    mode(boot, 0o644);
                },
                "another ",
            ),
            (
                &|| fs::write(at(slot), "start b\n").unwrap(),
                "is under way",
            ),
            (&|| fs::write(at(slot), "b\n").unwrap(), "is gone"),
            (
                &|| foreign("bridge", "username = _seat", "username = _other"),
                "of another definition",
            ),
            (
                &|| foreign("bridge", "launch-bridge", "other"),
                "of another definition",
            ),
            // The job of the bootstrap's bridge under the name of the guard.
            (
                &|| foreign("deploy-agent", "_seat", "_seat"),
                "of another definition",
            ),
        ];
        let job = "state/loaded.org.hgl-ai.v3.bridge";
        let kept = [helper, reboot, files, slot, job, settings, "state/owner"];
        for (change, why) in cases {
            let made = Command::new("/bin/sh")
                .args([
                    "-euc",
                    "cd \"$1\"; shift; mkdir kept; cp -p \"$@\" kept",
                    "keep",
                ])
                .arg(&mac.root)
                .args(kept)
                .status();
            assert!(made.unwrap().success());
            change();
            refused(why);
            for path in kept {
                fs::remove_file(at(path)).unwrap();
                let name = Path::new(path).file_name().unwrap();
                fs::rename(at("kept").join(name), at(path)).unwrap();
            }
            fs::write(at("state/acl"), "").unwrap();
            fs::remove_dir(at("kept")).unwrap();
            mode(stage, 0o700);
            let others =
                ["deploy-agent", "bridge-b"].map(|job| format!("state/loaded.org.hgl-ai.v3.{job}"));
            let [guard, slot_b] = &others;
            for path in [
                boot,
                guard,
                slot_b,
                "elsewhere",
                "second",
                "state/locked.8",
                ending,
            ] {
                if mac.there(path) {
                    fs::remove_file(at(path)).unwrap();
                }
            }
        }
        mac.run().unwrap();
    }

    #[test]
    fn no_slot_starts_beside_one_that_came_while_the_old_bridge_ended() {
        let mac = Mac::new();
        fs::write(mac.root.join("state/late"), mac.other_slot()).unwrap();
        let e = mac.run().unwrap_err().to_string();
        assert!(e.contains("bridge-b is still loaded"), "{e}");
        assert!(!mac.calls().iter().any(|c| c.starts_with("bootstrap")));
        // Once that one has ended, the next run goes on.
        fs::remove_file(mac.root.join("state/loaded.org.hgl-ai.v3.bridge-b")).unwrap();
        mac.run().unwrap();
    }

    #[test]
    fn a_job_that_is_there_and_idle_is_started_once_and_has_to_stay() {
        let mac = Mac::new();
        mac.run().unwrap();
        mac.calls();
        let job = mac.root.join("state/loaded.org.hgl-ai.v3.deploy-agent");
        let idle = fs::read_to_string(&job).unwrap().replace("\tpid = 7\n", "");
        fs::write(&job, &idle).unwrap();
        mac.run().unwrap();
        let count = |calls: &[String], what: &str| calls.iter().filter(|c| *c == what).count();
        let calls = mac.calls();
        assert_eq!(count(&calls, "kickstart deploy-agent"), 1, "{calls:?}");
        assert!(
            !calls.iter().any(|c| c.starts_with("bootstrap")),
            "{calls:?}"
        );

        fs::write(&job, idle).unwrap();
        fs::write(mac.root.join("state/refuse.org.hgl-ai.v3.deploy-agent"), "").unwrap();
        let e = mac.run().unwrap_err().to_string();
        assert!(e.contains("deploy-agent does not keep running"), "{e}");
        assert_eq!(count(&mac.calls(), "kickstart deploy-agent"), 1);
    }

    #[test]
    fn cap_shares_is_made_checked_and_kept_across_back() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let mac = Mac::of(true);
        let shares = mac.root.join("cap-shares");
        assert!(!shares.exists());
        let said = mac.run().unwrap();
        assert!(
            said.contains("made ") && said.contains("cap-shares"),
            "{said}"
        );
        assert!(shares.is_dir());
        assert_eq!(shares.metadata().unwrap().mode() & 0o7777, 0o1770);
        mac.call(&["check"]).unwrap();

        // Wrong mode, wrong group, ACL or symlink is refused before changes.
        fs::set_permissions(&shares, fs::Permissions::from_mode(0o770)).unwrap();
        let e = mac.call(&["check"]).unwrap_err().to_string();
        assert!(e.contains("cap shares directory"), "{e}");
        fs::set_permissions(&shares, fs::Permissions::from_mode(0o1770)).unwrap();

        fs::write(mac.root.join("state/shares-gid"), "99").unwrap();
        let e = mac.call(&["check"]).unwrap_err().to_string();
        assert!(e.contains("cap shares directory"), "{e}");
        fs::write(mac.root.join("state/shares-gid"), "20").unwrap();

        fs::write(mac.root.join("state/acl"), shares.to_str().unwrap()).unwrap();
        let e = mac.call(&["check"]).unwrap_err().to_string();
        assert!(e.contains("has an ACL"), "{e}");
        fs::write(mac.root.join("state/acl"), "").unwrap();

        // Way back keeps cap-shares in place for running bootstrap services.
        mac.call(&["back"]).unwrap();
        assert!(shares.is_dir());
        assert_eq!(shares.metadata().unwrap().mode() & 0o7777, 0o1770);

        // Distinct primary GIDs between seat and build get 0:0 mode 1777.
        let split = Mac::of(true);
        fs::write(split.root.join("state/seat-gid"), "77").unwrap();
        fs::write(split.root.join("state/build-gid"), "88").unwrap();
        split.run().unwrap();
        let split_shares = split.root.join("cap-shares");
        assert!(split_shares.is_dir());
        assert_eq!(split_shares.metadata().unwrap().mode() & 0o7777, 0o1777);
        assert_eq!(
            fs::read_to_string(split.root.join("state/shares-gid"))
                .unwrap()
                .trim(),
            "0"
        );
        split.call(&["check"]).unwrap();

        // A seat-only plan (no build role) accepts an existing 0:0 1777 directory created by
        // bootstrap.sh for distinct role GIDs, while still refusing wrong group/mode combinations.
        let seat_only = Mac::new();
        let seat_shares = seat_only.root.join("cap-shares");
        fs::create_dir(&seat_shares).unwrap();
        fs::set_permissions(&seat_shares, fs::Permissions::from_mode(0o1777)).unwrap();
        fs::write(seat_only.root.join("state/shares-gid"), "0").unwrap();
        seat_only.call(&["check"]).unwrap();
        seat_only.run().unwrap();
        seat_only.call(&["back"]).unwrap();
        assert!(seat_shares.is_dir());
        assert_eq!(seat_shares.metadata().unwrap().mode() & 0o7777, 0o1777);

        // Wrong group for 1777 or wrong group for 1770 is still refused on a seat-only plan.
        fs::write(seat_only.root.join("state/shares-gid"), "20").unwrap();
        let e = seat_only.call(&["check"]).unwrap_err().to_string();
        assert!(e.contains("cap shares directory"), "{e}");
        fs::set_permissions(&seat_shares, fs::Permissions::from_mode(0o1770)).unwrap();
        fs::write(seat_only.root.join("state/shares-gid"), "99").unwrap();
        let e = seat_only.call(&["check"]).unwrap_err().to_string();
        assert!(e.contains("cap shares directory"), "{e}");
    }
}
