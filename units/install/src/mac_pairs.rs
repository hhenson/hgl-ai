//! `install mac-pairs < FILE`: print root's one step on a Mac, for a review (hgl-ai#2777). It
//! makes the protected directories of units/deploy, "The helper of a Mac", for the bridge
//! and for deploy itself, from what is staged here, and moves both there from the jobs of
//! the bootstrap. Nothing here changes the host or asks for a right.
//!
//! The definitions and their place in the script come from v2's `write_plist_function` and
//! `pair_config` (`crates/install/src/client/`).
use crate::{
    client::{Host, Policy, Role, SYSTEM_PATH, digest, installed_program, mac, service_path},
    hub::{AGENT, DEPLOY},
    pair::is_release,
};
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use std::{fmt::Write as _, path::Path};

const BRIDGE: &str = "bridge";
const OWN: &str = "org.hgl-ai.v3";

fn bridge_exit_seconds() -> u32 {
    86400
}
fn agent_exit_seconds() -> u32 {
    300
}
fn manager_seconds() -> u32 {
    540
}
fn verify_seconds() -> u32 {
    60
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    /// As in the profile of the bootstrap.
    git_dir: String,
    /// `COMMIT.BUILD` of the programs that are staged now, the start of each journal.
    bridge: String,
    deploy: String,
    /// How long launchd lets the bridge end its work, before it kills it.
    #[serde(default = "bridge_exit_seconds")]
    bridge_exit_seconds: u32,
    /// The same for deploy's agent.
    #[serde(default = "agent_exit_seconds")]
    agent_exit_seconds: u32,
    /// How long one verb of the bridge's helper may wait for launchd.
    #[serde(default = "manager_seconds")]
    manager_seconds: u32,
    /// How long the script waits for the word that a unit is ready to roll.
    #[serde(default = "verify_seconds")]
    verify_seconds: u32,
    /// The reviewed `hgl-ai-deploy-mac`, which the seat login can read.
    helper: Policy,
    /// The same for `hgl-ai-reboot-mac`.
    reboot: Policy,
}

/// What the staged home says.
struct Facts {
    user: String,
    uid: u32,
    home: String,
    units: String,
    /// `lock` of `[deploy.agent]`.
    lock: String,
    /// The digest of the agent's settings, which name that lock.
    settings: String,
    /// The digests of the staged programs.
    bridge: String,
    deploy: String,
}

/// A path that means the same to the shell, launchd, sudo and the helper.
fn plain(path: &str) -> Result<&str> {
    let part = |part: &str| {
        !matches!(part, "" | "." | "..")
            && part
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
    };
    let parts = path.strip_prefix('/');
    ensure!(
        parts.is_some_and(|parts| parts.split('/').all(part)),
        "{path} must be an absolute path of letters, digits and ._-"
    );
    Ok(path)
}

fn text(path: &Path) -> Result<&str> {
    plain(path.to_str().context("invalid path")?)
}

/// The agent that is staged rolls the two units from the places that the script makes, and
/// no other one: it does not start without the helper of each. Its lock.
fn agent_lock(settings: &toml::Table, home: &str, units: &str) -> Result<String> {
    let agent = settings.get(DEPLOY).and_then(|d| d.get("agent"));
    let agent = agent.context("the staged deploy has no agent settings")?;
    let named = agent.get("units").and_then(|u| u.as_table());
    let named = named.context("missing agent units")?;
    ensure!(
        named.keys().eq([BRIDGE, DEPLOY]),
        "agent.units of the staged agent must be {BRIDGE} and {DEPLOY}"
    );
    for (name, unit) in named {
        let dir = format!("{units}/{name}");
        for (key, wanted) in [
            ("helper", format!("{dir}/hgl-ai-deploy")),
            ("stage", format!("{dir}/stage")),
            ("binary", format!("{dir}/bin/{name}")),
        ] {
            ensure!(
                unit.get(key).and_then(|v| v.as_str()) == Some(wanted.as_str()),
                "agent.units.{name}.{key} of the staged agent must be {wanted}"
            );
        }
        let service = name == BRIDGE;
        ensure!(
            unit.get("service").and_then(|v| v.as_bool()) == Some(service),
            "agent.units.{name}.service of the staged agent must be {service}"
        );
    }
    let lock = agent.get("lock").and_then(|v| v.as_str());
    let lock = plain(lock.context("missing agent lock")?)?;
    ensure!(
        lock.strip_prefix(home).is_some_and(|l| l.starts_with('/')),
        "agent.lock of the staged agent belongs under this home"
    );
    Ok(lock.into())
}

/// Where the script puts the helper of a planned restart.
fn reboot_helper(units: &str) -> String {
    format!("{units}/{DEPLOY}/hgl-ai-reboot")
}

/// The staged agent calls that helper and no other one: sudo refuses it any other path.
fn calls_reboot(settings: &toml::Table, units: &str) -> Result<()> {
    let agent = settings.get(DEPLOY).and_then(|d| d.get("agent"));
    let named = agent.and_then(|a| a.get("reboot")).and_then(|v| v.as_str());
    let wanted = reboot_helper(units);
    ensure!(
        named == Some(wanted.as_str()),
        "agent.reboot of the staged agent must be {wanted}"
    );
    Ok(())
}

/// The lock in the settings of the agent in the seat home of `host`.
pub fn lock(host: &Host, settings: &toml::Table) -> Result<String> {
    let units = mac::units(&host.home)?;
    agent_lock(settings, text(&host.home)?, text(&units)?)
}

pub fn script(host: &Host, plan: &Plan) -> Result<String> {
    ensure!(
        host.role == Role::Seat,
        "mac-pairs is for the seat home of a Mac"
    );
    let settings = host.settings()?;
    host.whole(&settings)?;
    let home = text(&host.home)?;
    let units = mac::units(&host.home)?;
    let units = text(&units)?;
    let staged = |name: &str| -> Result<String> {
        ensure!(
            settings.program.contains_key(name),
            "stage {name} here first"
        );
        let program = host.base.join("services/bin").join(name);
        Ok(digest(&installed_program(&program)?))
    };
    let (bridge, deploy) = (staged(BRIDGE)?, staged(DEPLOY)?);
    let file = host.base.join("services").join(format!("{DEPLOY}.toml"));
    let file = host.managed.read(&file)?.context("missing service file")?;
    let table = toml::from_str(&file).map_err(|_| anyhow::anyhow!("invalid service file"))?;
    calls_reboot(&table, units)?;
    ensure!(
        !settings.user.is_empty()
            && settings
                .user
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"_-".contains(&c)),
        "invalid account"
    );
    plan.render(&Facts {
        lock: lock(host, &table)?,
        settings: digest(file.as_bytes()),
        home: home.into(),
        units: units.into(),
        uid: unsafe { libc::geteuid() },
        user: settings.user,
        bridge,
        deploy,
    })
}

/// One definition for launchd. All values are plain words, so none needs an escape.
fn plist(facts: &Facts, label: &str, args: &[&str], more: &[(&str, &str)], exit: u32) -> String {
    let args: String = args
        .iter()
        .map(|a| format!("<string>{a}</string>"))
        .collect();
    let first = [("HOME", facts.home.as_str())];
    let env: String = first
        .iter()
        .chain(more)
        .map(|(key, value)| format!("    <key>{key}</key><string>{value}</string>\n"))
        .collect();
    // As the bootstrap has it for the bridge.
    let session = if label.contains(".bridge-") {
        "  <key>SessionCreate</key><true/>\n"
    } else {
        ""
    };
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <plist version=\"1.0\"><dict>\n\
         \x20 <key>Label</key><string>{label}</string>\n\
         \x20 <key>UserName</key><string>{user}</string>\n\
         \x20 <key>Umask</key><integer>63</integer>\n\
         {session}\
         \x20 <key>WorkingDirectory</key><string>{home}</string>\n\
         \x20 <key>ProgramArguments</key><array>{args}</array>\n\
         \x20 <key>EnvironmentVariables</key><dict>\n{env}  </dict>\n\
         \x20 <key>RunAtLoad</key><true/>\n\
         \x20 <key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>\n\
         \x20 <key>ExitTimeOut</key><integer>{exit}</integer>\n\
         </dict></plist>\n",
        user = facts.user,
        home = facts.home,
    )
}

/// The words of the helpers that the agent uses. Each line is one whole command.
fn rules(facts: &Facts) -> String {
    let all = [
        "--supervised status",
        "--supervised check",
        "--reserved install",
        "rollback",
    ];
    let pair = ["selection", "start-a", "start-b", "drain", "abandon"];
    let none: &[&str] = &[];
    let mut out = String::from("# Written by the script of hgl-ai install mac-pairs.\n");
    for (name, more) in [(BRIDGE, &pair[..]), (DEPLOY, none)] {
        for words in all.iter().chain(more) {
            writeln!(
                out,
                "#{} ALL=(root) NOPASSWD: NOSETENV: {}/{name}/hgl-ai-deploy {words}",
                facts.uid, facts.units
            )
            .unwrap();
        }
    }
    writeln!(
        out,
        "#{} ALL=(root) NOPASSWD: NOSETENV: {} reboot",
        facts.uid,
        reboot_helper(&facts.units)
    )
    .unwrap();
    out
}

impl Plan {
    fn render(&self, facts: &Facts) -> Result<String> {
        for (name, release) in [(BRIDGE, &self.bridge), (DEPLOY, &self.deploy)] {
            ensure!(
                is_release(release),
                "{name} must be COMMIT.BUILD, 40 hex digits and the builder's ID"
            );
        }
        for (name, seconds) in [
            ("bridge_exit_seconds", self.bridge_exit_seconds),
            ("agent_exit_seconds", self.agent_exit_seconds),
            ("verify_seconds", self.verify_seconds),
        ] {
            ensure!(seconds > 0, "{name} must be at least 1");
        }
        // What the helper takes.
        ensure!(
            (1..=99999).contains(&self.manager_seconds),
            "manager_seconds must be 1 to 99999"
        );
        for (name, file) in [("helper", &self.helper), ("reboot", &self.reboot)] {
            let sha = &file.sha256;
            ensure!(
                sha.len() == 64 && sha.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
                "{name}.sha256 must be 64 lowercase hex digits"
            );
        }
        let helper = text(&self.helper.path)?;
        let reboot = text(&self.reboot.path)?;
        let git = plain(&self.git_dir)?;
        let Facts {
            user, home, units, ..
        } = facts;

        let profile = |name: &str, more: &str| {
            let dir = format!("{units}/{name}");
            format!("deploy_user {user}\nbinary {dir}/bin/{name}\nstage {dir}/stage\n{more}")
        };
        let digests = |name: &str, profile: &str, program: &str| {
            format!(
                "{}  {units}/{name}/profile\n{program}  {units}/{name}/bin/{name}\n",
                digest(profile.as_bytes())
            )
        };
        let bridge = profile(BRIDGE, "manager launchd-pair\nhands_over yes\n");
        let deploy = profile(DEPLOY, "");
        let labels = ["a", "b"].map(|slot| format!("{OWN}.{BRIDGE}-{slot}"));
        // What the launchers of the staged programs set.
        let host_file = format!("{home}/host.toml");
        let path = format!(
            "{home}/.local/bin/v3/bin:{git}:{SYSTEM_PATH}:{home}/.local/bin:{home}/.cargo/bin"
        );
        let slots = labels.each_ref().map(|label| {
            let program = format!("{units}/{BRIDGE}/bin/{BRIDGE}");
            let env = [("HGL_AI_HOST_FILE", &*host_file), ("PATH", &*path)];
            plist(facts, label, &[&program], &env, self.bridge_exit_seconds)
        });
        let agent = {
            let helper = format!("{units}/{DEPLOY}/hgl-ai-deploy");
            let marker = format!("{}.rolling", facts.lock);
            let file = format!("{home}/services/{DEPLOY}.toml");
            let path = service_path(Path::new(home));
            let env = [("HGL_AI_HOST_FILE", &*file), ("PATH", &*path)];
            let args = [&*helper, "guard", &*marker];
            let label = format!("{OWN}.{AGENT}");
            plist(facts, &label, &args, &env, self.agent_exit_seconds)
        };
        let mut texts = String::new();
        for (name, text) in [
            ("bridge/profile", &bridge),
            ("bridge/digests", &digests(BRIDGE, &bridge, &facts.bridge)),
            ("bridge/labels", &format!("{}\n", labels.join(" "))),
            ("bridge/service-user", &format!("{user} {}\n", facts.uid)),
            (
                "bridge/manager_seconds",
                &format!("{}\n", self.manager_seconds),
            ),
            ("bridge/a.plist", &slots[0]),
            ("bridge/b.plist", &slots[1]),
            ("deploy/profile", &deploy),
            ("deploy/digests", &digests(DEPLOY, &deploy, &facts.deploy)),
            ("guard", &agent),
            ("rules", &rules(facts)),
        ] {
            // No here-document: the shell of a Mac writes each to a shared temporary directory.
            ensure!(!text.contains('\''), "{name} has a quote");
            writeln!(texts, "    {name}) printf %s '{text}'\n        ;;")?;
        }
        Ok(include_str!("mac-pairs.sh")
            .replace("@USER@", user)
            .replace("@UID@", &facts.uid.to_string())
            .replace("@HOME@", home)
            .replace("@UNITS@", units)
            .replace("@HELPER@", helper)
            .replace("@HELPER_SHA@", &self.helper.sha256)
            .replace("@REBOOT@", reboot)
            .replace("@REBOOT_SHA@", &self.reboot.sha256)
            .replace("@SETTINGS_SHA@", &facts.settings)
            .replace("@BRIDGE_SHA@", &facts.bridge)
            .replace("@BRIDGE_RELEASE@", &self.bridge)
            .replace("@DEPLOY_SHA@", &facts.deploy)
            .replace("@DEPLOY_RELEASE@", &self.deploy)
            .replace("@VERIFY_SECONDS@", &self.verify_seconds.to_string())
            .replace("@TEXTS@\n", &texts))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ONE: &str = "0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a.20261218-161000-2b3c4d";

    pub(super) fn plan(helper: &str, sha256: &str) -> Plan {
        let reboot = digest(b"reboot 1");
        toml::from_str(&format!(
            "git_dir='/opt/git/bin'\nbridge='{ONE}'\ndeploy='{ONE}'\n[helper]\npath='{helper}'\nsha256='{sha256}'\n\
             [reboot]\npath='/srv/reviewed/reboot'\nsha256='{reboot}'\n"
        ))
        .unwrap()
    }

    pub(super) fn facts(parent: &str, bridge: &str, deploy: &str) -> Facts {
        Facts {
            user: "_seat".into(),
            uid: 471,
            home: format!("{parent}/seat"),
            units: format!("{parent}/units"),
            lock: format!("{parent}/seat/work/agent.lock"),
            settings: digest(b"lock"),
            bridge: digest(bridge.as_bytes()),
            deploy: digest(deploy.as_bytes()),
        }
    }

    fn between<'a>(text: &'a str, from: &str, to: &str) -> &'a str {
        let (_, rest) = text.split_once(from).unwrap();
        rest.split_once(to).unwrap().0
    }

    #[test]
    fn root_gets_what_the_helper_of_a_mac_reads_and_no_wider_grant() {
        let facts = facts("/srv/v3", "bridge 1", "deploy 1");
        let sha = digest(b"helper");
        let script = plan("/srv/reviewed/helper", &sha).render(&facts).unwrap();
        assert!(!script.contains("=@") && !script.contains(" @"), "{script}");
        assert!(!script.contains("<<"), "{script}");
        let text = |name: &str| {
            let from = format!("    {name}) printf %s '");
            between(&script, &from, "'\n        ;;\n").to_owned()
        };
        let profile = "deploy_user _seat\nbinary /srv/v3/units/bridge/bin/bridge\n\
                       stage /srv/v3/units/bridge/stage\nmanager launchd-pair\nhands_over yes\n";
        assert_eq!(text("bridge/profile"), profile);
        // Deploy itself is no pair.
        assert!(!text("deploy/profile").contains("manager"));
        let digests = format!(
            "{}  /srv/v3/units/bridge/profile\n{}  /srv/v3/units/bridge/bin/bridge\n",
            digest(profile.as_bytes()),
            facts.bridge
        );
        assert_eq!(text("bridge/digests"), digests);
        assert_eq!(text("bridge/service-user"), "_seat 471\n");
        let labels = "org.hgl-ai.v3.bridge-a org.hgl-ai.v3.bridge-b\n";
        assert_eq!(text("bridge/labels"), labels);
        for (name, label, program, exit) in [
            (
                "bridge/a.plist",
                "bridge-a",
                "<string>/srv/v3/units/bridge/bin/bridge</string>",
                86400,
            ),
            (
                "bridge/b.plist",
                "bridge-b",
                "<string>/srv/v3/units/bridge/bin/bridge</string>",
                86400,
            ),
            (
                "guard",
                "deploy-agent",
                "<string>/srv/v3/units/deploy/hgl-ai-deploy</string><string>guard</string>\
                 <string>/srv/v3/seat/work/agent.lock.rolling</string>",
                300,
            ),
        ] {
            let plist = text(name);
            for part in [
                format!("<key>Label</key><string>org.hgl-ai.v3.{label}</string>"),
                "<key>UserName</key><string>_seat</string>".into(),
                format!("<key>ProgramArguments</key><array>{program}</array>"),
                "<key>RunAtLoad</key><true/>".into(),
                "<key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>".into(),
                format!("<key>ExitTimeOut</key><integer>{exit}</integer>"),
            ] {
                assert!(plist.contains(&part), "{name}: {part}\n{plist}");
            }
        }
        let file = "<key>HGL_AI_HOST_FILE</key><string>/srv/v3/seat/";
        assert!(text("bridge/a.plist").contains(&format!("{file}host.toml<")));
        assert!(text("guard").contains(&format!("{file}services/deploy.toml<")));

        let rules = text("rules");
        let (restart, grants): (Vec<_>, Vec<_>) = rules
            .lines()
            .filter(|l| !l.starts_with("# "))
            .partition(|l| l.contains("reboot"));
        // The agent calls `/usr/bin/sudo -n -- PATH reboot`.
        let line = "#471 ALL=(root) NOPASSWD: NOSETENV: /srv/v3/units/deploy/hgl-ai-reboot reboot";
        assert_eq!(restart, [line]);
        assert_eq!(grants.len(), 9 + 4);
        for line in grants {
            let command = line
                .strip_prefix("#471 ALL=(root) NOPASSWD: NOSETENV: /srv/v3/units/")
                .unwrap();
            let (_, words) = command.split_once("/hgl-ai-deploy ").unwrap();
            assert!(!words.contains(['*', '/', ',']) && !words.is_empty());
        }
    }

    #[test]
    fn a_plan_with_a_wrong_figure_path_or_release_prints_nothing() {
        let facts = facts("/srv/v3", "", "");
        let sha = digest(b"helper");
        type Change = fn(&mut Plan);
        let cases: [(Change, &str); 9] = [
            (|p| p.bridge = "1.2".into(), "COMMIT.BUILD"),
            (|p| p.git_dir = "/opt/$(id)".into(), "absolute path"),
            (|p| p.helper.path = "/srv/../x".into(), "absolute path"),
            (|p| p.helper.sha256 = "0".into(), "helper.sha256"),
            (|p| p.reboot.path = "reboot".into(), "absolute path"),
            (|p| p.reboot.sha256 = "0".into(), "reboot.sha256"),
            (|p| p.bridge_exit_seconds = 0, "bridge_exit_seconds"),
            (|p| p.verify_seconds = 0, "verify_seconds"),
            (|p| p.manager_seconds = 100_000, "manager_seconds"),
        ];
        for (change, why) in cases {
            let mut plan = plan("/srv/reviewed/helper", &sha);
            change(&mut plan);
            let e = plan.render(&facts).unwrap_err().to_string();
            assert!(e.contains(why), "{why}: {e}");
        }
    }

    #[test]
    fn the_staged_agent_has_to_know_the_places_that_root_makes() {
        let unit = |name: &str, service: bool| {
            let dir = format!("/srv/v3/units/{name}");
            format!(
                "[deploy.agent.units.{name}]\nhelper='{dir}/hgl-ai-deploy'\nstage='{dir}/stage'\n\
                 binary='{dir}/bin/{name}'\nartifact='x'\nservice={service}\n"
            )
        };
        let head = "[deploy.agent]\nlock='/srv/v3/seat/work/agent.lock'\n";
        let good = format!("{head}{}{}", unit("bridge", true), unit("deploy", false));
        let lock = |text: &str| {
            let settings = toml::from_str(text).unwrap();
            agent_lock(&settings, "/srv/v3/seat", "/srv/v3/units").map_err(|e| e.to_string())
        };
        assert_eq!(lock(&good).unwrap(), "/srv/v3/seat/work/agent.lock");
        for (text, why) in [
            (
                format!("{head}{}", unit("bridge", true)),
                "must be bridge and deploy",
            ),
            (
                format!("{good}{}", unit("tree", false)),
                "must be bridge and deploy",
            ),
            (
                good.replace("bin/bridge", "bin/other"),
                "units.bridge.binary",
            ),
            (
                good.replace("service=false", "service=true"),
                "units.deploy.service",
            ),
            (
                good.replace("seat/work", "seats/work"),
                "belongs under this home",
            ),
        ] {
            let e = lock(&text).unwrap_err();
            assert!(e.contains(why), "{why}: {e}");
        }
        let reboot = |line: &str| {
            let settings = toml::from_str(&format!("[deploy.agent]\n{line}")).unwrap();
            calls_reboot(&settings, "/srv/v3/units").map_err(|e| e.to_string())
        };
        let wanted = "/srv/v3/units/deploy/hgl-ai-reboot";
        reboot(&format!("reboot='{wanted}'")).unwrap();
        for line in ["", "reboot='/srv/v3/units/deploy/other'"] {
            let e = reboot(line).unwrap_err();
            assert!(e.contains(&format!("must be {wanted}")), "{e}");
        }
    }
}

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
    -u) echo 0 ;;
    '-u _seat') echo 471 ;;
    '-Gn _seat') cat "$state/groups" ;;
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
    [ "$1 $2 $3 $4" = '-n -H -u #471' ]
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
    kill) : > "$state/told" ;;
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
        printf 'system/%s = {\n\tpath = %s\n\tprogram = %s\n\tusername = _seat\n\tpid = 7\n}\n' \
            "$label" "$3" "$program" > "$state/loaded.$label" ;;
    esac
    echo "$1 $label" >> "$state/calls" ;;
*)
    # A script that waits for nothing ends here.
    echo nap >> "$state/naps"
    [ "$(wc -l < "$state/naps")" -lt 50 ]
    if [ -e "$state/told" ]; then
        rm "$state/told"
        job=$state/loaded.org.hgl-ai.v3.bridge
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
    Library Library/LaunchDaemons sudoers.d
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
echo staff > state/groups
: > state/acl
echo 471 > state/owner
old() {
    printf 'system/%s = {\n\tpath = %s\n\tprogram = %s\n\tusername = _seat\n%s}\n' "$1" \
        "$PWD/Library/LaunchDaemons/org.hgl-ai.v3.$1.plist" "$PWD/launch-$1" "$2" \
        > "state/loaded.org.hgl-ai.v3.$1"
}
old bridge '	pid = 5
'
old deploy ''
: > seat/queue-bridge/ready
"#;

    struct Mac {
        root: PathBuf,
        script: PathBuf,
        _dir: OwnedDir,
    }

    impl Mac {
        fn new() -> Self {
            let dir = OwnedDir::new("mac-pairs").unwrap();
            let root = dir.path().canonicalize().unwrap();
            let at = root.to_str().unwrap();
            let made = Command::new("/bin/sh")
                .args(["-euc", SETUP, "setup", at, DOUBLE, HELPER])
                .status()
                .unwrap();
            assert!(made.success());
            let mut plan = plan("/srv/reviewed/helper", &digest(HELPER.as_bytes()));
            plan.verify_seconds = 1;
            let printed = plan.render(&facts(at, "bridge 1", "deploy 1")).unwrap();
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
            let out = Command::new("/bin/sh").arg(&self.script).output()?;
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
        assert!(mac.there("units/deploy") && !mac.there("units/deploy/hgl-ai-reboot"));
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
        // From here on the units are there.
        foreign("deploy-agent", "_seat", "_seat");
        refused("of another definition");
        assert!(mac.there("units/deploy"));
        fs::remove_file(at("state/loaded.org.hgl-ai.v3.deploy-agent")).unwrap();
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
