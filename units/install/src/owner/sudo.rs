//! What this host's sudo lets the logins with agents do, for `install console` (hgl-ai#3931).
//! It reads the list of rules, in the words of sudo and of sudo-rs, and takes no answer that
//! it does not understand for "no rule".
use super::*;
use crate::sys::Output;

/// No list of rules is as long as this. Of a longer answer the end would be missing.
const ANSWER: u64 = 1 << 20;

/// One rule: as whom, and the commands as sudo states them.
#[derive(Debug, PartialEq)]
struct Rule {
    users: Vec<String>,
    commands: String,
}

impl Rule {
    /// `NOPASSWD: ALL` and the like. The options and tags stand before a command.
    fn all(&self) -> bool {
        self.commands.split(", ").any(|command| {
            let option = |word: &&str| word.ends_with(':') || word.contains('=');
            command.split_whitespace().skip_while(option).eq(["ALL"])
        })
    }
}

/// The rules of `user` in what `sudo -l -U <user>` said.
fn rules(user: &str, out: &Output) -> Result<Vec<Rule>> {
    let unclear = |what: &str| {
        let said = [&out.stdout, &out.stderr].map(|s| s.trim().to_owned());
        let said = said.join(" ");
        anyhow::anyhow!(
            "sudo does not say clearly what {user} may do, so an agent might get in. {what}: {:?}",
            said.chars().take(300).collect::<String>()
        )
    };
    let whole = !out.timed_out && !out.stdout_invalid && (out.stdout.len() as u64) < ANSWER;
    ensure!(whole, unclear("Its answer is not whole"));
    let none = format!("User {user} is not allowed to run sudo on ");
    let some = format!("User {user} may run the following commands on ");
    let mut lines = out.stdout.lines();
    // Before it sudo, not sudo-rs, states the defaults.
    let mut other_user = false;
    let head = lines.find(|l| {
        let head = l.starts_with(&none) || l.starts_with(&some);
        other_user |= !head && l.contains("runas_default");
        head
    });
    let Some(head) = head else {
        return Err(unclear("It states neither rules nor that there is none"));
    };
    let rest: Vec<_> = lines.filter(|l| !l.trim().is_empty()).collect();
    if head.starts_with(&none) {
        ensure!(rest.is_empty(), unclear("It states more than that"));
        return Ok(vec![]);
    }
    ensure!(out.ok() && !rest.is_empty(), unclear("It failed"));
    ensure!(
        !other_user,
        unclear("Its defaults set runas_default, so a rule that names no user is for another one")
    );
    let mut found: Vec<Rule> = vec![];
    for line in rest {
        let rule = line.strip_prefix("    (").and_then(|l| l.split_once(") "));
        if let Some((who, commands)) = rule {
            let who = who.split_once(" : ").map_or(who, |(users, _)| users);
            found.push(Rule {
                users: who.split(", ").map(|u| u.trim().to_owned()).collect(),
                commands: commands.trim().to_owned(),
            });
        } else if let Some(last) = found.last_mut()
            && line.starts_with("        ")
        {
            // sudo wraps a long rule.
            last.commands += " ";
            last.commands += line.trim();
        } else {
            return Err(unclear("A line of it is no rule"));
        }
    }
    Ok(found)
}

impl Owner<'_> {
    /// Refuse if sudo lets one of `agents` run anything as `login`, itself or by way of
    /// another user. The bridge too gets to its further users by such a rule alone.
    pub(super) fn no_rule_for(&self, login: &str, agents: Vec<String>) -> Result<()> {
        let (mut users, mut as_root) = (agents, vec![]);
        let mut at = 0;
        while let Some(user) = users.get(at).cloned() {
            at += 1;
            let ask = Cmd::new("sudo")
                .args(["-n", "-l", "-U", &user])
                .env("LC_ALL", "C")
                .bounded_output(ANSWER);
            let out = match self.sys.run(&ask) {
                Ok(out) => out,
                // Not installed, so it lets nobody do anything.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    report!("this host has no sudo, which could let an agent be {login}");
                    return Ok(());
                }
                Err(e) => return Err(e).context("cannot ask sudo for its rules"),
            };
            for rule in rules(&user, &out)? {
                for of in &rule.users {
                    ensure!(
                        of != "ALL" && (of != "root" || !rule.all()),
                        "sudo lets {user} run commands as anyone, so an agent could be {login}"
                    );
                    ensure!(
                        of != login,
                        "sudo lets {user} run commands as {login}, so an agent could too"
                    );
                    if of == "root" {
                        as_root.push(format!("{user}: {}", rule.commands));
                    } else {
                        // An alias, a group, a number or an exception.
                        ensure!(
                            account_ok(of),
                            "sudo lets {user} run commands as {of:?}. Whether that is {login} \
                             cannot be told: name the users in the rule"
                        );
                        if !users.contains(of) {
                            users.push(of.clone());
                        }
                    }
                }
            }
        }
        report!(
            "sudo lets none of these run commands as {login}: {}",
            users.join(", ")
        );
        for rule in as_root {
            report!("JUDGE THIS YOURSELF, a command as root that agents can run: {rule}");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::Input;

    /// What sudo says of each user, and "no rule" of the others.
    struct Sudo(BTreeMap<&'static str, Output>);
    impl System for Sudo {
        fn run(&self, cmd: &Cmd) -> std::io::Result<Output> {
            assert!(matches!(cmd.input, Input::Null));
            let line = cmd.line();
            let user = line.strip_prefix("sudo -n -l -U ").expect(&line);
            Ok(self.0.get(user).cloned().unwrap_or_else(|| {
                Output::success(format!("User {user} is not allowed to run sudo on h.\n"))
            }))
        }
    }

    fn list(user: &str, rules: &[&str]) -> Output {
        let head = format!("User {user} may run the following commands on h:\n");
        let rules: String = rules.iter().map(|r| format!("    {r}\n")).collect();
        Output::success(head + &rules)
    }

    fn asked(says: Vec<(&'static str, Output)>) -> std::result::Result<(), String> {
        let owner = Owner {
            sys: &Sudo(says.into_iter().collect()),
            uid: 0,
            base: "/".into(),
            installer: "/x".into(),
        };
        let agents = vec!["svc".into(), "old".into()];
        owner.no_rule_for("page", agents).map_err(|e| e.to_string())
    }

    #[test]
    fn a_rule_of_any_kind_that_reaches_the_console_is_refused() {
        asked(vec![]).unwrap();
        let seat = "(further) NOPASSWD: NOSETENV: /usr/local/libexec/hgl-v3-seat";
        let unit = "(root) NOPASSWD: /usr/bin/systemctl restart ALL, /usr/bin/true \"\"";
        asked(vec![("svc", list("svc", &[seat, unit]))]).unwrap();
        for (rule, why) in [
            ("(page) NOPASSWD: /usr/bin/true", "as page"),
            ("(further, page : adm) /usr/bin/true", "as page"),
            ("(ALL) /usr/bin/true", "as anyone"),
            ("(ALL : ALL) NOPASSWD: ALL", "as anyone"),
            ("(ALL, !page) ALL", "as anyone"),
            ("(root) ALL", "as anyone"),
            ("(root) CWD=* NOPASSWD: /bin/a, SETENV: ALL", "as anyone"),
            ("(PAGES) /bin/a", "cannot be told"),
            ("(%page) /bin/a", "cannot be told"),
            ("(#990) /bin/a", "cannot be told"),
            ("(!root) /bin/a", "cannot be told"),
        ] {
            for user in ["svc", "old"] {
                let said = asked(vec![(user, list(user, &[seat, rule]))]).unwrap_err();
                assert!(said.contains(why) && said.contains(user), "{rule}: {said}");
            }
            // By way of the further user.
            let far = list("further", &[rule]);
            let said = asked(vec![("svc", list("svc", &[seat])), ("further", far)]);
            assert!(said.unwrap_err().contains("further"), "{rule}");
        }
    }

    #[test]
    fn an_answer_that_is_not_clear_is_no_permission() {
        let sudo = |text: &str| Output::success(text);
        let said = "User svc may run the following commands on h:\n";
        for out in [
            // It lacks the option, or its file is faulty.
            Output::failure(1, "sudo: invalid option"),
            Output::success(""),
            sudo("User other is not allowed to run sudo on h.\n"),
            sudo(said),
            sudo(&format!("{said}    /usr/bin/true\n")),
            sudo(&format!("{said}Sudoers entry:\n")),
            sudo("User svc is not allowed to run sudo on h.\n    (page) ALL\n"),
            Output {
                code: Some(1),
                ..list("svc", &["(further) /bin/a"])
            },
            Output {
                timed_out: true,
                ..Output::success("User svc is not allowed to run sudo on h.\n")
            },
        ] {
            let said = asked(vec![("svc", out.clone())]).unwrap_err();
            assert!(said.contains("does not say clearly"), "{out:?}: {said}");
        }
        // sudo's own words, with its defaults first and a long rule in two lines.
        let text = "Matching Defaults entries for svc on h:\n    env_reset, use_pty\n\n\
                    User svc may run the following commands on h:\n\
                    \x20   (further) NOPASSWD: /bin/a,\n        /bin/b\n    (page) /bin/c\n";
        assert!(
            asked(vec![("svc", sudo(text))])
                .unwrap_err()
                .contains("as page")
        );
        let text = text.replace("(page)", "(far)");
        asked(vec![("svc", sudo(&text))]).unwrap();
        // Another user than root for the rules that name none.
        let text = text.replace("use_pty", "use_pty,\n    runas_default=page");
        let said = asked(vec![("svc", sudo(&text))]).unwrap_err();
        assert!(said.contains("set runas_default"), "{said}");
    }
}
