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
pub(crate) const OWN: &str = "org.hgl-ai.v3";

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
pub(crate) fn plain(path: &str) -> Result<&str> {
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
    layout(settings, home, units, &[BRIDGE, DEPLOY])
}

pub(crate) fn layout(
    settings: &toml::Table,
    home: &str,
    units: &str,
    expected: &[&str],
) -> Result<String> {
    let agent = settings.get(DEPLOY).and_then(|d| d.get("agent"));
    let agent = agent.context("the staged deploy has no agent settings")?;
    let named = agent.get("units").and_then(|u| u.as_table());
    let named = named.context("missing agent units")?;
    ensure!(
        named.len() == expected.len() && expected.iter().all(|name| named.contains_key(*name)),
        "agent.units of the staged agent must be {}",
        expected.join(" and ")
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
        let service = name != DEPLOY;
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
pub(crate) fn calls_reboot(settings: &toml::Table, units: &str) -> Result<()> {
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
    let workers = mac::handed_over(host, "builder")?;
    ensure!(
        workers == mac::handed_over(host, "tester")?,
        "incomplete Mac service set"
    );
    if !workers {
        return agent_lock(settings, text(&host.home)?, text(&units)?);
    }
    let mut expected = vec!["builder", "tester", DEPLOY];
    if mac::handed_over(host, BRIDGE)? {
        expected.push(BRIDGE);
    }
    layout(settings, text(&host.home)?, text(&units)?, &expected)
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
        lock: agent_lock(&table, home, units)?,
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
pub(crate) fn plist(
    user: &str,
    home: &str,
    label: &str,
    args: &[&str],
    more: &[(&str, &str)],
    exit: u32,
) -> String {
    let args: String = args
        .iter()
        .map(|a| format!("<string>{a}</string>"))
        .collect();
    let first = [("HOME", home)];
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
    )
}

/// The words of the helpers that the agent uses. Each line is one whole command.
pub(crate) fn rules(uid: u32, units: &str, names: &[&str]) -> String {
    let all = [
        "--supervised status",
        "--supervised check",
        "--reserved install",
        "rollback",
    ];
    let pair = ["selection", "start-a", "start-b", "drain", "abandon"];
    let none: &[&str] = &[];
    let mut out = String::from("# Written by the script of hgl-ai install mac-pairs.\n");
    for &name in names {
        let more = if name == DEPLOY { none } else { &pair[..] };
        for words in all.iter().chain(more) {
            writeln!(
                out,
                "#{} ALL=(root) NOPASSWD: NOSETENV: {}/{name}/hgl-ai-deploy {words}",
                uid, units
            )
            .unwrap();
        }
    }
    writeln!(
        out,
        "#{} ALL=(root) NOPASSWD: NOSETENV: {} reboot",
        uid,
        reboot_helper(units)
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
            plist(
                user,
                home,
                label,
                &[&program],
                &env,
                self.bridge_exit_seconds,
            )
        });
        let agent = {
            let helper = format!("{units}/{DEPLOY}/hgl-ai-deploy");
            let marker = format!("{}.rolling", facts.lock);
            let file = format!("{home}/services/{DEPLOY}.toml");
            let path = service_path(Path::new(home));
            let env = [("HGL_AI_HOST_FILE", &*file), ("PATH", &*path)];
            let args = [&*helper, "guard", &*marker];
            let label = format!("{OWN}.{AGENT}");
            plist(user, home, &label, &args, &env, self.agent_exit_seconds)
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
            ("rules", &rules(facts.uid, units, &[BRIDGE, DEPLOY])),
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

crate::integration_items!("src_mac_pairs.rs");
