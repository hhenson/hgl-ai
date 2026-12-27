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
    '-Gn _seat') cat "$state/groups" ;;
    '-Gn _build') echo staff ;;
    *) exit 1 ;;
    esac ;;
stat)
    case "$2" in
    %u) echo 0 ;;
    %Lp) real %a %Lp "$3" ;;
    '%u %Lp') echo "$(cat "$state/owner") $(real %a %Lp "$3")" ;;
    *) echo "0 $(real '%a %h' '%Lp %l' "$3")" ;;
    esac ;;
ls)
    echo listed
    if [ "$2" = "$(cat "$state/acl")" ]; then echo ' 0: user:other allow write'; fi ;;
sudo)
    echo "$4" >> "$state/logins"
    case "$1 $2 $3 $4" in '-n -H -u #471' | '-n -H -u #472') ;; *) exit 1 ;; esac
    shift 4
    exec "$@" ;;
shasum)
    if [ -x /usr/bin/sha256sum ]; then exec /usr/bin/sha256sum; fi
    exec /usr/bin/shasum -a 256 ;;
lockf) [ "$3" != 8 ] || [ ! -e "$state/locked" ] ;;
visudo | chown | sync) ;;
launchctl)
    for label; do :; done
    label=${label##*/}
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
    bootout) rm "$state/loaded.$label" ;;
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
    if [ -e "$state/told" ]; then
        job=$state/loaded.$(cat "$state/told")
        rm "$state/told"
        grep -v pid "$job" > "$state/new"
        mv "$state/new" "$job"
        if [ -e "$state/late" ]; then mv "$state/late" "$job-b"; fi
    fi ;;
esac
"#;
    const HELPER: &str = "#!/bin/sh\ncase \"$*\" in\nstatus) echo 'installed x' ;;\n\
                          verify) echo 'ready to roll' ;;\n*) exit 1 ;;\nesac\n";
    /// A shell writes what is run, so that no other test's child holds it open.
    const SETUP: &str = r#"cd "$1"
umask 022
mkdir bin state seat seat/services seat/services/bin seat/queue-bridge seat/queue-deploy \
    build build/services build/services/bin build/queue-builder build/queue-tester Library Library/LaunchDaemons sudoers.d
printf %s "$2" > bin/double
chmod 755 bin/double
for name in id stat ls sudo shasum visudo chown lockf sync launchctl sleep; do
    ln -s double "bin/$name"
done
printf %s "$3" > helper
printf 'reboot 1' > reboot
printf 'bridge 1' > seat/services/bin/bridge
printf 'deploy 1' > seat/services/bin/deploy
printf lock > seat/services/deploy.toml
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
        script: PathBuf,
        _dir: OwnedDir,
    }

    impl Mac {
        fn new() -> Self {
            Self::of(false)
        }
        fn of(workers: bool) -> Self {
            let dir = OwnedDir::new("mac-pairs").unwrap();
            let root = dir.path().canonicalize().unwrap();
            let at = root.to_str().unwrap();
            let made = Command::new("/bin/sh")
                .args(["-euc", SETUP, "setup", at, DOUBLE, HELPER])
                .arg(if workers { "workers" } else { "" })
                .status()
                .unwrap();
            assert!(made.success());
            let mut plan = plan("/srv/reviewed/helper", &digest(HELPER.as_bytes()));
            plan.verify_seconds = 1;
            let mut facts = facts(at, "bridge 1", "deploy 1");
            if workers {
                with_workers(&mut plan, &mut facts);
            }
            let printed = plan.render(&facts).unwrap();
            let mut script = printed;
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
            let path = root.join("script");
            fs::write(&path, script).unwrap();
            Self {
                script: path,
                root,
                _dir: dir,
            }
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
        wanted.extend(["enable deploy-agent".into(), "bootstrap deploy-agent".into()]);
        assert_eq!(mac.calls(), wanted);
        for unit in WORKERS {
            assert!(!mac.there(&format!("build/queue-{unit}/ready")));
            assert_eq!(mac.read(&format!("units/{unit}/bin/{unit}")), format!("{unit} 1"));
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
                &|| fs::write(at("state/locked"), "").unwrap(),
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
                &|| fs::write(at(ending), "boot b\n").unwrap(),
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
                "state/locked",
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
}
