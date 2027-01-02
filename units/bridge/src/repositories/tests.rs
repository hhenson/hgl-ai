//! A scripted forge and scripted time: no Git runs here.
use super::*;
use kit::ScriptedClock;

const ROLES_AT: &str = "https://user:s3cret@roles.invalid/{repo}.git";
const TREE_AT: &str = "https://user:s3cret@tree.invalid/{repo}.git";

#[derive(Clone, Copy)]
enum Answer {
    Denied,
    Never,
}

/// Lets the login read every repository but those named here, by address.
#[derive(Default)]
struct Script {
    not: Mutex<BTreeMap<String, Answer>>,
    asked: Mutex<Vec<String>>,
    asks: tokio::sync::Notify,
}

#[async_trait::async_trait]
impl Forge for Script {
    async fn reads(&self, url: &str) -> bool {
        self.asked.lock().unwrap().push(url.into());
        self.asks.notify_one();
        let answer = self.not.lock().unwrap().get(url).copied();
        match answer {
            None => true,
            Some(Answer::Denied) => false,
            Some(Answer::Never) => std::future::pending().await,
        }
    }
}

struct T {
    clock: ScriptedClock,
    dir: tempfile::TempDir,
    named: Named,
    tuning: tuning::Shown,
    forge: Arc<Script>,
}

impl T {
    fn new(host_file: &str) -> Self {
        let t = Self {
            clock: ScriptedClock::at_epoch(),
            dir: tempfile::tempdir().unwrap(),
            named: Default::default(),
            tuning: Default::default(),
            forge: Default::default(),
        };
        t.host_file(host_file);
        t
    }

    fn host_file(&self, text: &str) {
        std::fs::write(self.dir.path().join("host.toml"), text).unwrap();
    }

    fn start(&self) -> Repositories {
        let file = Some(self.dir.path().join("host.toml"));
        let clock = Arc::new(self.clock.clone());
        let forge = self.forge.clone();
        Repositories::of(clock, "host-a", file, &self.named, &self.tuning, forge)
    }

    fn not(&self, address: &str, repo: &str, answer: Answer) {
        let url = address.replace("{repo}", repo);
        self.forge.not.lock().unwrap().insert(url, answer);
    }

    fn asked(&self) -> Vec<String> {
        std::mem::take(&mut *self.forge.asked.lock().unwrap())
    }

    fn advance(&self, seconds: i64) {
        self.clock.advance(chrono::Duration::seconds(seconds));
    }
}

/// The health row, once it has `part`. It never has an address.
async fn row(of: &Repositories, level: &str, part: &str) -> String {
    let mut shown = of.shown.0.subscribe();
    let has = |found: &Finding| match found {
        Ok(detail) => detail.contains(part),
        Err((why, _)) => why.contains(part),
    };
    drop(shown.wait_for(has).await.unwrap());
    let line = of.check().line();
    assert!(line.starts_with(level), "{line}");
    for secret in ["s3cret", ".invalid", "https:"] {
        assert!(!line.contains(secret), "{line}");
    }
    line
}

fn at(table: &str, address: &str) -> String {
    format!("[{table}]\nclone_url = '{address}'\n")
}

fn rules() -> Value {
    let at = |repo: &str| json!({"repo":repo,"path":"context/layer.md"});
    json!({"context":{"core":at("wrapper"),"layers":{
        "implementor":at("wrapper"),"reviewer":at("private"),"designer":at("private"),
        "impl":at("unread"),"review-final":at("unread")}}})
}

#[tokio::test(start_paused = true)]
async fn a_host_file_without_an_address_is_reported_before_the_rules_are_read() {
    let t = T::new("[roles]\nrecord_repos = ['wrapper']\n[tree]\nwork_root = '/work'\n");
    let checked = t.start();
    let line = row(&checked, "warn", "no clone_url in [roles] or [tree]").await;
    assert!(line.contains("set [tree] clone_url"), "{line}");
    assert!(t.asked().is_empty());
    t.named.set(&rules());
    // The next beat reads the file again.
    t.host_file(&at("tree", TREE_AT));
    t.advance(30);
    row(&checked, "ok", "reads main of all 2").await;
    assert_eq!(t.asked().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn the_address_is_that_of_roles_and_else_that_of_the_tree() {
    let both = at("tree", TREE_AT) + &at("roles", ROLES_AT);
    // As in roles, a bad address of the tree counts only where it is needed.
    let bad_tree = at("tree", "https://user:s3cret@tree.invalid/fixed") + &at("roles", ROLES_AT);
    for (file, address) in [
        (at("tree", TREE_AT), TREE_AT),
        (at("roles", ROLES_AT), ROLES_AT),
        (both, ROLES_AT),
        (bad_tree, ROLES_AT),
    ] {
        let t = T::new(&file);
        t.named.set(&rules());
        let checked = t.start();
        row(&checked, "ok", "reads main of all 2").await;
        let wanted = ["private", "wrapper"].map(|repo| address.replace("{repo}", repo));
        assert_eq!(t.asked(), wanted, "{file}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_repository_that_the_login_cannot_read_is_named_with_its_seats_alone() {
    let t = T::new(&(at("roles", ROLES_AT) + "record_repos = ['records']\n"));
    // Only a context layer names this one.
    t.not(ROLES_AT, "private", Answer::Denied);
    t.named.set(&rules());
    let checked = t.start();
    let line = row(&checked, "warn", "cannot read main of").await;
    let said = "the seats on host-a cannot read main of private (designer seats, reviewer seats),";
    assert!(line.contains(said), "{line}");
    for other in ["wrapper", "records", "unread"] {
        assert!(!line.contains(other), "{line}");
    }
    assert_eq!(t.asked().len(), 3);

    // One that every seat reads is not said to be of one role too.
    t.not(ROLES_AT, "wrapper", Answer::Denied);
    t.not(ROLES_AT, "records", Answer::Denied);
    t.advance(600);
    let line = row(&checked, "warn", "wrapper (every seat)").await;
    assert!(line.contains("records (every seat)"), "{line}");
    assert_eq!(t.asked().len(), 3);

    // With access to all of them it is well again.
    t.forge.not.lock().unwrap().clear();
    t.advance(600);
    row(&checked, "ok", "reads main of all 3").await;
}

#[tokio::test(start_paused = true)]
async fn a_forge_that_does_not_answer_holds_up_no_other_repository() {
    let t = T::new(&at("tree", TREE_AT));
    t.not(TREE_AT, "private", Answer::Never);
    t.named.set(&rules());
    let checked = t.start();
    // Both are asked in one poll, and one event stands for them.
    t.forge.asks.notified().await;
    assert_eq!(t.asked().len(), 2);
    t.advance(30);
    let line = row(&checked, "warn", "no answer in 30 s").await;
    let said = "private (designer seats, reviewer seats)";
    assert!(line.contains(said) && !line.contains("wrapper"), "{line}");
}

#[tokio::test(start_paused = true)]
async fn new_rules_are_checked_at_once_and_a_bad_setting_shows_no_text_of_the_file() {
    let t = T::new(&at("tree", TREE_AT));
    let checked = t.start();
    row(&checked, "ok", "the rules are not read yet").await;
    assert!(t.asked().is_empty());
    t.named.set(&rules());
    row(&checked, "ok", "reads main of all 2").await;
    t.not(TREE_AT, "moved", Answer::Denied);
    let mut next = rules();
    next["context"]["core"]["repo"] = json!("moved");
    t.named.set(&next);
    row(&checked, "warn", "moved (every seat)").await;

    let fixed = "https://s3cret.invalid/fixed";
    let bad_name = at("roles", ROLES_AT) + "record_repos = ['../s3cret']\n";
    for (file, why) in [
        (at("tree", fixed), "[tree] clone_url"),
        (at("roles", fixed), "[roles] clone_url"),
        (
            "[roles]\nclone_url = ['s3cret']\n".into(),
            "[roles] of the host file cannot be read",
        ),
        (bad_name, "record_repos is not a list"),
        ("s3cret".into(), "[roles] of the host file cannot be read"),
    ] {
        t.host_file(&file);
        t.advance(30);
        row(&checked, "warn", why).await;
    }
}

crate::integration_items!("src_repositories_tests.rs");

/// Where a test plays the commands, the bridge asks that for Git and starts none.
#[tokio::test(start_paused = true)]
async fn a_played_bridge_asks_its_player_for_git() {
    for there in [false, true] {
        let t = T::new(&at("tree", TREE_AT));
        t.named.set(&rules());
        let asked = Arc::new(Mutex::new(Vec::new()));
        let log = asked.clone();
        let played: PlayedCommand = Arc::new(move |program, words| {
            log.lock()
                .unwrap()
                .push((program.to_owned(), words.clone()));
            if there {
                Ok(vec![json!("a head")])
            } else {
                Err(std::io::ErrorKind::NotFound.into())
            }
        });
        let file = Some(t.dir.path().join("host.toml"));
        let clock = Arc::new(t.clock.clone());
        let checked = Repositories::start(clock, "host-a", file, &t.named, &t.tuning, Some(played));
        if there {
            row(&checked, "ok", "reads main of all 2").await;
        } else {
            row(&checked, "warn", "cannot read main of").await;
        }
        let wanted = ["private", "wrapper"].map(|repo| {
            let url = TREE_AT.replace("{repo}", repo);
            (
                "git".to_owned(),
                json!(["ls-remote", "--", url, "refs/heads/main"]),
            )
        });
        assert_eq!(*asked.lock().unwrap(), wanted);
    }
}
