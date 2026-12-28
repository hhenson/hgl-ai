//! hgl-ai#5150: a run opens a record of another repository through the turn's endpoint. The
//! forge is a real one of files.
use super::*;
use std::{net::TcpListener, thread};

const PAGE: &str = "# Work\n\n- **WRK-1 — Small.** One task.\n- **WRK-11 — Whole.** Say what\n  \
                    was checked.\n- **WRK-12 — Last.** Then stop.\n";

impl Fixture {
    /// The run does this before all else. What `name` printed is in the file `name`, and its
    /// exit in `name-exit`.
    fn opens(&self, commands: &[(&str, &str)]) {
        let line = |(name, args): &(&str, &str)| {
            format!("hgl-ai record {args} >{name} 2>&1\necho $? >{name}-exit\n")
        };
        let lines: String = commands.iter().map(line).collect();
        fs::write(self.root.join("before"), lines).unwrap();
    }

    fn opened(&self, name: &str) -> (String, String) {
        let exit = self.opened_text(&format!("{name}-exit"));
        (exit.trim().to_owned(), self.opened_text(name))
    }

    fn opened_text(&self, name: &str) -> String {
        fs::read_to_string(self.root.join(name)).unwrap()
    }

    /// The host file, with the forge of [`Fixture::layer`] and `more`.
    fn records(&self, more: &str) {
        let url = format!("{}/layers/{{repo}}", self.root.display());
        self.host_file(&format!("[tree]\nclone_url = '{url}'\n[roles]\n{more}\n"));
    }

    fn names_the_command(&self, repos: &str) {
        let prompt = fs::read_to_string(self.root.join("prompt")).unwrap();
        assert!(prompt.contains("hgl-ai record REPO PATH"), "{prompt}");
        let repos = format!("REPO is one of these: {repos}.\n");
        assert!(prompt.contains(&repos), "{prompt}");
    }
}

#[test]
fn a_worker_opens_a_rule_of_another_repository_and_nothing_beyond_the_list() {
    let f = Fixture::new();
    f.adaptor("sh before\nexec run/program \"$@\"");
    let long = "A line of the page.\n".repeat(200);
    let rules = f.layer("rules", "docs/work.md", ["Old.\n", PAGE]);
    let own = f.layer("demo", "docs/long.md", ["Old.\n", &long]);
    // Over 1 MiB, where a layer is refused.
    let large = format!("{PAGE}{}", "\nA line of the page.\n".repeat(60_000));
    f.layer("large", "large.md", ["Old.\n", &large]);
    f.layer("secret", "docs/work.md", ["Old.\n", PAGE]);
    f.records("record_repos = [\"rules\", \"large\"]\nrecord_bytes = 1024");
    f.opens(&[
        ("rule", "rules docs/work.md --find WRK-11"),
        ("json", "rules docs/work.md --find WRK-11 --json"),
        ("long", "demo docs/long.md"),
        ("lines", "demo docs/long.md --lines 150-152"),
        ("lines-eof", "demo docs/long.md --lines 250-260"),
        ("lines-both", "rules docs/work.md --find WRK-11 --lines 1-2"),
        ("lines-bad", "demo docs/long.md --lines 5-3 --json"),
        ("large-rule", "large large.md --find WRK-11"),
        ("large-start", "large large.md"),
        ("outside", "rules ../demo/docs/long.md"),
        ("unlisted", "secret docs/work.md"),
        ("missing", "rules docs/none.md"),
        ("nothing", "rules docs/work.md --find WRK-3"),
    ]);
    let r = f.turn(&assign());
    assert_eq!(r["outcome"], "clean", "{r}");
    f.names_the_command("demo, rules, large");

    let text = "    - **WRK-11 — Whole.** Say what\n      was checked.\n";
    let (exit, rule) = f.opened("rule");
    let (first, rest) = rule.split_once('\n').unwrap();
    assert_eq!((exit.as_str(), rest), ("0", text), "{rule}");
    assert!(first.contains("docs/work.md in rules") && first.contains(&rules[1]));
    assert!(first.contains("text from others"), "{first}");
    assert_eq!(
        read(f.root.join("json")),
        json!({"repo":"rules","path":"docs/work.md","commit":rules[1],"text":text,"missing":0,
            "searchable":true})
    );

    let (exit, long) = f.opened("long");
    let lines: Vec<_> = long.lines().collect();
    // 42 lines of 24 bytes fit in 1024.
    assert_eq!((exit.as_str(), lines.len()), ("0", 44), "{long}");
    assert!(lines[0].contains(&own[1]));
    assert!(lines[43].starts_with("3792 more bytes") && lines[43].contains("--find"));

    let (exit, ranged) = f.opened("lines");
    let (first, rest) = ranged.split_once('\n').unwrap();
    assert_eq!(exit, "0", "{ranged}");
    assert!(first.contains("docs/long.md (lines 150-152)") && first.contains(&own[1]));
    assert_eq!(
        rest,
        "    150: A line of the page.\n    151: A line of the page.\n    152: A line of the \
         page.\n"
    );

    let (exit, eof) = f.opened("lines-eof");
    assert_eq!(exit, "0", "{eof}");
    assert!(
        eof.ends_with("Line 250 is past the end of the file (200 lines).\n"),
        "{eof}"
    );

    let (exit, both) = f.opened("lines-both");
    assert!(
        exit == "2" && both.contains("--find") && both.contains("--lines"),
        "{exit} {both}"
    );

    let (exit, bad) = f.opened("lines-bad");
    assert!(
        exit == "2" && bad.contains("usage:") && !bad.contains('{'),
        "{exit} {bad}"
    );

    let (exit, rule) = f.opened("large-rule");
    assert!(exit == "0" && rule.ends_with(text), "{exit} {rule}");
    let (exit, start) = f.opened("large-start");
    assert!(
        exit == "0" && start.contains("    # Work\n"),
        "{exit} {start}"
    );
    assert!(start.len() < 1500 && start.lines().last().unwrap().contains("--find"));

    for (name, why) in [
        ("outside", "no path of a file"),
        ("unlisted", "may not read the repository secret"),
        ("missing", "the record was not read"),
        ("nothing", "holds WRK-3"),
    ] {
        let (exit, text) = f.opened(name);
        assert!(exit == "1" && text.contains(why), "{name}: {exit} {text}");
        assert!(!text.contains("Say what"), "{name}: {text}");
    }
}

#[test]
fn a_reviewer_s_read_only_turn_opens_a_record() {
    let f = Fixture::reviewer();
    let req = f.review("review", "clean");
    let rules = f.layer("rules", "docs/work.md", ["Old.\n", PAGE]);
    f.records("record_repos = [\"rules\"]");
    f.opens(&[("rule", "rules docs/work.md --find WRK-12")]);
    let r = f.turn(&req);
    assert_eq!(r["outcome"], "clean", "{r}");
    assert!(find(&r, "evt.roles.receipt").is_some());
    f.names_the_command("demo, rules");
    let (exit, rule) = f.opened("rule");
    assert!(exit == "0" && rule.contains(&rules[1]), "{exit} {rule}");
    assert!(
        rule.ends_with("\n    - **WRK-12 — Last.** Then stop.\n"),
        "{rule}"
    );
}

#[test]
fn forge_health_checks_record_and_context_repositories() {
    let f = Fixture::new();
    f.layer("rules", "docs/work.md", ["Old.\n", PAGE]);
    let request = f.root.join("rules.json");
    fs::write(
        &request,
        json!({"context": {
            "core": {"repo": "rules", "path": "docs/work.md"},
            "layers": {"reviewer": {"repo": "missing-layer", "path": "review.md"}}
        }})
        .to_string(),
    )
    .unwrap();
    let check = || {
        let out = Command::new(program())
            .args(["check-forge", "--json", "--request"])
            .arg(&request)
            .env("HGL_AI_HOST_FILE", f.root.join("config/hgl-ai/host.toml"))
            .env("XDG_STATE_HOME", f.root.join("state"))
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    f.host_file("[tree]\n");
    assert_eq!(
        check()["checks"][0]["detail"],
        "clone_url is not set in [roles] or [tree]"
    );

    f.records("record_repos = [\"rules\", \"missing-record\"]");
    let report = check();
    let rows = report["checks"].as_array().unwrap();
    let checks: Vec<_> = rows
        .iter()
        .map(|row| (&row["name"], &row["level"]))
        .collect();
    assert_eq!(
        checks,
        [
            (&json!("roles forge missing-layer"), &json!("warn")),
            (&json!("roles forge missing-record"), &json!("warn")),
            (&json!("roles forge rules"), &json!("ok")),
        ]
    );
}

#[test]
fn a_forge_that_gives_no_answer_fails_the_command_and_not_the_turn() {
    let f = Fixture::new();
    f.adaptor("sh before\nexec run/program \"$@\"");
    // It takes each connection and closes it.
    let forge = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("git://{}/{{repo}}", forge.local_addr().unwrap());
    thread::spawn(move || forge.incoming().for_each(drop));
    f.host_file(&format!("[roles]\nclone_url = '{url}'\n"));
    f.opens(&[("rule", "demo docs/work.md")]);
    let r = f.turn(&assign());
    assert_eq!(r["outcome"], "clean", "{r}");
    f.pushed(&r);
    let (exit, text) = f.opened("rule");
    assert!(
        exit == "1" && text.contains("the record was not read"),
        "{exit} {text}"
    );
}

/// The fetch is over and Git gives the file, but does not finish. The end of the time stops
/// it in the same way; that needs a wait in real time, so a unit test on paused time has it.
#[test]
fn a_command_that_is_gone_while_git_prints_the_file_ends_that_git() {
    let f = Fixture::new();
    f.adaptor("sh before\nexec run/program \"$@\"");
    f.layer("demo", "docs/work.md", ["Old.\n", PAGE]);
    f.records("");
    f.holds_git();
    // `started` is at its end only once nothing of the held Git is left.
    let gone = r#"printf 'cat-file blob' >hold-on
hgl-ai record demo docs/work.md >rule 2>&1 &
exec 4<started
read -r word <&4
kill $!
cat <&4 >rest
echo "$word" >ended
"#;
    fs::write(f.root.join("before"), gone).unwrap();
    let r = f.turn(&assign());
    assert_eq!(r["outcome"], "clean", "{r}");
    assert_eq!(f.opened_text("ended"), "held\n");
    assert_eq!(f.opened_text("rest"), "");
    f.pushed(&r);
}
