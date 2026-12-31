//! hgl-ai#2992: a turn-level end applies while a step outside the model's run waits.
use super::*;

/// The shell line of a stand-in: at the word in `hold-on`, once, say so and wait. The
/// waiting child and its parent keep `started` open, so its end is the whole group's. The
/// child opens `hold` for both, which waits for nobody, and ends at a line.
pub const HOLD: &str = r#"
if [ -f "$root/hold-on" ]; then
    word=$(cat "$root/hold-on")
    case " $* " in *" $word "*)
        rm "$root/hold-on"
        exec 3>"$root/started"
        head -n 1 <>"$root/hold" >/dev/null &
        echo held >&3
        wait ;;
    esac
fi"#;

impl Fixture {
    /// The Git command with the words in `hold-on` waits, as [`HOLD`] says.
    pub fn holds_git(&self) {
        for name in ["hold", "started"] {
            if !self.root.join(name).exists() {
                self.fifo(name);
            }
        }
        script(
            &self.root.join("bin/git"),
            &format!(
                "root='{}'{HOLD}\nPATH=${{PATH#*:}} exec git \"$@\"",
                self.root.display()
            ),
        );
    }

    /// Run `req` and end it where its command with the word `on` waits.
    pub fn ended_at(&self, req: &Value, on: &str) -> Value {
        self.holds_git();
        fs::write(self.root.join("hold-on"), on).unwrap();
        self.end_when_started(req)
    }

    /// Run `req`, end it once its stand-in has started, and check that nothing of the
    /// stand-in is left.
    pub fn end_when_started(&self, req: &Value) -> Value {
        self.end_command(req, self.command(req))
    }

    /// The same with the command `turn` of `req`.
    pub fn end_command(&self, req: &Value, mut turn: Command) -> Value {
        let mut child = turn
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        // Opening the pipe waits for the stand-in, and reading for its line.
        let mut started = BufReader::new(fs::File::open(self.root.join("started")).unwrap());
        let mut line = String::new();
        started.read_line(&mut line).unwrap();
        assert_eq!(line, "held\n");
        let end = json!({"v":1,"turn":req["turn_id"],"decision":{"action":"end"},"reason":"stuck"});
        let mut stdin = child.stdin.take().unwrap();
        writeln!(stdin, "{end}").unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{out:?}");
        assert_eq!(started.read_line(&mut line).unwrap(), 0);
        let mut lines: Vec<Value> = String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let r = lines.pop().unwrap();
        let record = json!({"args":["--request","request","--json"],"request":req,"result":r,
            "exit":0,"control":{"out":lines,"in":[end]}});
        let errors = check("cmd.roles.turn.v3", &record);
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(r["outcome"], "failed", "{r}");
        assert_eq!(
            r["failure"]["ending"],
            json!({"kind":"controller-ended","reason":"stuck"}),
            "{r}"
        );
        assert_eq!(r["failure"]["why"], "controller ended: stuck");
        drop(stdin);
        r
    }
}

/// How a turn reads main, and how a push reads its branch.
const MAIN: &str = "ls-remote origin refs/heads/main";
const BRANCH: &str = "ls-remote origin refs/heads/q12-fix";

fn owed(mut req: Value) -> Value {
    req["owed"] = json!({"turn":"evt-first"});
    req["turn_id"] = "20261219T110000Z-host-a-impl-demo-12-1-2".into();
    req
}

#[test]
fn an_end_while_the_round_end_waits_on_the_forge_leaves_it_owed_once() {
    // A turn with another note reads main only for its Ready build.
    for (req, on, owed_on) in [
        (assign(), BRANCH, BRANCH),
        (assign(), "push", "push"),
        (main_moved::said(), MAIN, BRANCH),
    ] {
        let f = Fixture::new();
        let r = f.ended_at(&req, on);
        let head = f.head();
        assert_eq!(r["round_end"]["head"], head, "{r}");
        assert_eq!(r["round_end"]["pushed"], false);
        assert_eq!(r["handoff"]["role"]["owed"], true);
        assert_eq!(r["record"]["owed_host"], req["binding"]["host"]);
        assert_eq!(r["run"]["result_ok"], true);
        assert!(find(&r, "req.builder.run").is_none());
        assert!(find(&r, "evt.roles.blocked").is_some());
        assert_eq!(f.free.runs().len(), 1);

        // An end in the owed round end starts no model.
        let again = f.ended_at(&owed(req.clone()), owed_on);
        assert_eq!(again["owed_end"]["head"], head, "{again}");
        assert_eq!(again["owed_end"]["pushed"], false);
        assert_eq!(f.run.runs().len(), 1);

        let mut alone = owed(req);
        alone.as_object_mut().unwrap().remove("notes");
        let paid = f.turn(&alone);
        assert_eq!(paid["outcome"], "clean", "{paid}");
        assert_eq!(paid["owed_end"]["commits"], json!([head]));
        assert_eq!(paid["owed_end"]["pushed"], true);
        assert_eq!((f.head(), f.run.runs().len()), (head.clone(), 1));
        let forge = f.git.run(&f.forge, ["rev-parse", "q12-fix"]).unwrap();
        assert_eq!(forge.trim(), head);
    }
}

#[test]
fn an_end_while_the_start_reads_main_launches_nothing() {
    let f = Fixture::new();
    let head = f.head();
    let r = f.ended_at(&assign(), MAIN);
    f.pushed(&r);
    assert_eq!(f.head(), head);
    assert!(f.cap.runs().is_empty() && f.run.runs().is_empty());
    assert_eq!(f.turn(&assign())["outcome"], "clean");
}

#[test]
fn an_end_while_tree_makes_the_place_starts_nothing_and_frees_it() {
    let f = Fixture::new();
    let head = f.head();
    let r = f.ended_at(&assign(), "make");
    assert_eq!(r["messages"], json!([]));
    assert_eq!(f.free.runs().len(), 1);
    assert!(f.cap.runs().is_empty() && f.run.runs().is_empty());
    assert_eq!(f.head(), head);
    assert_eq!(f.turn(&assign())["outcome"], "clean");
}

/// hgl-ai#4880.
#[test]
fn an_end_while_the_adaptor_names_its_directory_starts_no_run() {
    for reviews in [false, true] {
        let (f, req) = if reviews {
            let f = Fixture::reviewer();
            let req = f.review("review", "clean");
            (f, req)
        } else {
            (Fixture::new(), assign())
        };
        let seat = f.root.join("bin/seat-claude");
        let text = fs::read_to_string(&seat).unwrap();
        script(&seat, &format!("root='{}'{HOLD}\n{text}", f.root.display()));
        let head = f.head();
        let r = f.ended_at(&req, "where");
        assert!(f.cap.runs().is_empty() && f.run.runs().is_empty());
        assert_eq!(f.free.runs().len(), 1);
        assert_eq!(f.head(), head);
        if reviews {
            // The reviewer's own look at the checkout, right before its run.
            f.ended_at(&req, "--git-common-dir");
            assert!(f.cap.runs().is_empty() && f.run.runs().is_empty());
        } else {
            f.pushed(&r);
            assert_eq!(f.turn(&req)["outcome"], "clean");
        }
    }
}

#[test]
fn an_end_while_tree_frees_the_place_keeps_the_push_facts() {
    let f = Fixture::new();
    let r = f.ended_at(&assign(), "free");
    f.pushed(&r);
    assert_eq!(r["record"]["ending"]["kind"], "controller-ended");
    assert!(find(&r, "req.builder.run").is_none());
    assert_eq!(r["handoff"]["role"]["asked"], json!([]));
}

#[test]
fn an_end_while_ready_or_a_review_reads_the_forge_publishes_nothing() {
    let f = Fixture::new();
    let first = f.turn(&assign());
    let build = &find(&first, "req.builder.run").unwrap()["body"]["id"];
    let j = f.ready_pass(&first["handoff"], build);
    let r = f.ended_at(&j, "ls-remote");
    assert!(find(&r, "evt.roles.ready").is_none());
    assert_eq!(r["handoff"]["role"], j["handoff"]["record"]["role"]);

    let f = Fixture::reviewer();
    let r = f.ended_at(&f.review("review", "clean"), "ls-remote");
    assert_eq!(r["messages"], json!([]));
    assert!(f.run.runs().is_empty());
    assert_eq!(f.free.runs().len(), 1);
}

#[test]
fn a_broken_make_reports_the_cause_and_releases_only_the_requested_user() {
    for follow in [false, true] {
        let f = Fixture::new();
        let program = f.root.join("bin/hgl-ai");
        let original = fs::read_to_string(&program).unwrap();
        script(
            &program,
            &format!(
                r#"
if [ "$1 $2" = "tree make" ]; then
    cp "$4" requested
    echo '{{'
    echo 'broken https://user:secret@example.org' >&2
    exit 17
fi
{original}"#
            ),
        );
        let why = if follow {
            let row = json!({ "host":"host-a", "key":"host-a=demo=12", "kind":"task",
                "task":{"repo":"demo","issue":12}, "path":f.src, "branch":"q12-fix",
                "life":0, "created_at":"created" });
            fs::write(f.root.join("list-answer"), json!([row]).to_string()).unwrap();
            let req = json!({"repo":"demo","issue":12,"pr":40,"offer_revision":1,
                "head":f.head(),"main":"b".repeat(40)});
            let out = f.role_command("follow", &req).output().unwrap();
            assert!(!out.status.success());
            serde_json::from_slice::<Value>(&out.stdout).unwrap()["error"].clone()
        } else {
            f.turn(&assign())["why"].clone()
        };
        let why = why.as_str().unwrap();
        for part in ["tree make", "17", "broken"] {
            assert!(why.contains(part), "{why}");
        }
        assert!(!why.contains("secret"), "{why}");
        let made = read(f.root.join("requested"));
        let free = f.free.runs();
        assert_eq!(free.len(), 1);
        assert_eq!(
            free[0]["request"],
            json!({"key":"host-a=demo=12","user":made["user"]})
        );
        assert!(f.cap.runs().is_empty());
    }
}
