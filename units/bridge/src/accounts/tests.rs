//! A scripted adaptor, the memory hub and scripted time: no program starts.
use super::*;
use kit::testing::player::{PLAYED_HOST, Player};

/// One command that a reader asked, and where its answer goes.
struct Asked {
    login: String,
    words: Vec<String>,
    answer: oneshot::Sender<Result<Said, Fault>>,
}

struct Play(String, mpsc::UnboundedSender<Asked>);

#[async_trait::async_trait]
impl Adaptor for Play {
    async fn ask(&self, words: &[&str]) -> Result<Said, Fault> {
        let (answer, said) = oneshot::channel();
        let asked = Asked {
            login: self.0.clone(),
            words: words.iter().map(|w| (*w).to_owned()).collect(),
            answer,
        };
        self.1.send(asked).unwrap();
        // Dropped with the reader's wait, as a program that is killed.
        said.await.unwrap_or(Err("was killed".into()))
    }
}

struct T {
    p: Player,
    bus: Bus,
    accounts: Accounts,
    asked: mpsc::UnboundedReceiver<Asked>,
    asks: mpsc::UnboundedSender<Asked>,
}

fn login(user: &str) -> Login {
    Login {
        runtime: "claude".into(),
        user: user.into(),
        login_dir: true,
    }
}

fn logins(rows: &[(&str, &str)]) -> BTreeMap<String, Login> {
    rows.iter()
        .map(|(name, user)| ((*name).to_owned(), login(user)))
        .collect()
}

fn figures(account: &str, observed: &str) -> Value {
    json!({"runtime":"claude","account":account,"host":PLAYED_HOST,"observed_at":observed,
        "collected_at":"20261218T162004Z","source_age_s":4,
        "buckets":[{"scope":"all","window":"5h","used_pct":42.5}]})
}

const FIRST: &str = "5e1f0c2a9b77";
const OLD: &str = "20261218T162000Z";

impl T {
    fn new() -> Self {
        let paths = [PathBuf::from("../../contracts")];
        let p = Player::new(&paths).unwrap();
        let bus = Bus {
            hub: p.connect(&p.identity("bridge")),
            contracts: Arc::new(Mutex::new(Contracts::open(&paths).unwrap())),
            publications: Default::default(),
            bound: Default::default(),
            senders: Default::default(),
            link: None,
        };
        let (asks, asked) = mpsc::unbounded_channel();
        Self {
            p,
            bus,
            accounts: Accounts::default(),
            asked,
            asks,
        }
    }

    fn follow(&mut self, logins: &BTreeMap<String, Login>, rules: &Value) {
        let asks = self.asks.clone();
        let tuning = Tuning::default();
        // The user names the reader in a test: a row does not know its name.
        self.accounts
            .follow(&self.bus, logins, &tuning, rules, |login| {
                Arc::new(Play(login.user.clone(), asks.clone()))
            });
    }

    async fn next(&mut self, command: &str) -> Asked {
        let asked = self.asked.recv().await.unwrap();
        assert_eq!(asked.words[0], command);
        asked
    }

    async fn describe(&mut self, login_dir: bool) {
        let asked = self.next("describe").await;
        let result = json!({"runtime":"claude","login_dir":{"available":login_dir},"proven":[]});
        let _ = asked.answer.send(Ok(Said { exit: 0, result }));
    }

    /// Answer one whole reading, and wait for its events in all.
    async fn reading(&mut self, exit: i32, result: Value, events: usize) {
        self.describe(true).await;
        let asked = self.next("usage").await;
        let _ = asked.answer.send(Ok(Said { exit, result }));
        self.reported(events).await;
        // The reader waits for its next time before a test moves the clock.
        self.quiet().await;
    }

    async fn reported(&self, n: usize) -> Vec<Message> {
        let of = |hub: &kit::hub::memory::MemoryHub| {
            hub.stored()
                .into_iter()
                .filter(|s| s.subject == "evt.bridge.account")
                .map(|s| s.decode().unwrap())
                .collect::<Vec<_>>()
        };
        self.p.hub.until(|hub| of(hub).len() >= n).await;
        let events = of(&self.p.hub);
        assert_eq!(events.len(), n);
        events
    }

    /// Health says so of a login once the readers have gone as far as they can.
    async fn shows(&self, login: &str, level: &str, what: &str) {
        let of = format!("login {login}:");
        let mut lines = Vec::new();
        for _ in 0..1000 {
            let checks = self.accounts.shown.checks();
            lines = checks.iter().map(Check::line).collect();
            let says = |l: &String| l.starts_with(level) && l.contains(&of) && l.contains(what);
            if lines.iter().any(says) {
                return;
            }
            tokio::task::yield_now().await;
        }
        panic!("no {level} {what:?} of {login}: {lines:#?}");
    }

    fn advance(&self, seconds: i64) {
        self.p.clock.advance(chrono::Duration::seconds(seconds));
    }

    /// Nothing is asked until the clock moves.
    async fn quiet(&mut self) {
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
        assert!(self.asked.try_recv().is_err());
    }
}

#[tokio::test(start_paused = true)]
async fn a_login_is_reported_with_its_own_times_before_any_rules() {
    let mut t = T::new();
    t.follow(&logins(&[("main", "hgl")]), &Value::Null);
    t.shows("main", "ok", "not read yet").await;
    t.describe(false).await;
    let asked = t.next("usage").await;
    assert_eq!(asked.words, ["usage", "--account", "main", "--json"]);
    let mut result = figures(FIRST, OLD);
    result["email"] = json!("someone@example.org");
    let _ = asked.answer.send(Ok(Said { exit: 0, result }));
    let event = t.reported(1).await.remove(0);
    let mut expected = figures(FIRST, OLD);
    expected["login"] = json!("main");
    expected["user"] = json!("hgl");
    expected["signed_in"] = json!(true);
    // What the adaptor declares now, not what install once stored.
    expected["adaptor"] = json!({"runtime":"claude","login_dir":{"available":false},"proven":[]});
    assert_eq!(event.body, expected);
    t.shows("main", "ok", "figures of 20261218T162000Z").await;

    // Signed out: no figures, also none of before.
    t.advance(900);
    let out = json!({"error":"the login main is not signed in","code":"not-signed-in"});
    t.reading(1, out, 2).await;
    let event = t.reported(2).await.remove(1);
    assert_eq!(event.body["signed_in"], false);
    assert!(event.body.get("account").is_none() && event.body.get("buckets").is_none());
    t.shows("main", "warn", "not signed in").await;

    // Another account under the same name is reported as what it is.
    t.advance(900);
    t.reading(0, figures("0123456789ab", OLD), 3).await;
    let event = t.reported(3).await.remove(2);
    assert_eq!(event.body["account"], "0123456789ab");
    t.shows("main", "ok", "signed in as 0123456789ab").await;
}

#[tokio::test(start_paused = true)]
async fn a_failed_reading_reports_nothing_and_says_no_private_output() {
    let mut t = T::new();
    t.follow(&logins(&[("main", "hgl")]), &Value::Null);
    t.reading(0, figures(FIRST, OLD), 1).await;
    let mut foreign_host = figures(FIRST, OLD);
    foreign_host["host"] = json!("elsewhere");
    let mut foreign_login = figures(FIRST, OLD);
    foreign_login["login"] = json!("other");
    let mut raw = figures(FIRST, OLD);
    raw["account"] = json!("someone@example.org");
    let cases = [
        (
            1,
            json!({"error":"token abc123","code":"rate-limited"}),
            "usage failed: rate-limited",
        ),
        (
            1,
            json!({"error":"token abc123","code":"token abc123"}),
            "usage failed with exit 1",
        ),
        (0, foreign_host, "another host, runtime or login"),
        (0, foreign_login, "another host, runtime or login"),
        (0, raw, "usage gave an invalid answer"),
    ];
    for (exit, result, why) in cases {
        t.advance(900);
        t.reading(exit, result, 1).await;
        t.shows("main", "warn", why).await;
        // The figures that stand keep their time.
        t.shows(
            "main",
            "warn",
            "last reported: signed in as 5e1f0c2a9b77, figures of 20261218T162000Z",
        )
        .await;
        for check in t.accounts.shown.checks() {
            assert!(!check.line().contains("abc123"), "{}", check.line());
        }
    }
    t.advance(900);
    let asked = t.next("describe").await;
    let result = json!({"error":"claude: not installed","code":"not-installed"});
    let _ = asked.answer.send(Ok(Said { exit: 1, result }));
    t.shows("main", "warn", "describe failed: not-installed")
        .await;
    t.reported(1).await;
}

#[tokio::test(start_paused = true)]
async fn a_slow_login_holds_up_no_other_and_is_left_at_its_limit() {
    let mut t = T::new();
    t.follow(&logins(&[("fast", "fast"), ("slow", "slow")]), &Value::Null);
    let mut kept = Vec::new();
    for _ in 0..2 {
        let asked = t.next("describe").await;
        if asked.login == "slow" {
            kept.push(asked);
        } else {
            let result = json!({"runtime":"claude","login_dir":{"available":true},"proven":[]});
            let _ = asked.answer.send(Ok(Said { exit: 0, result }));
        }
    }
    let asked = t.next("usage").await;
    assert_eq!(asked.login, "fast");
    let result = figures(FIRST, OLD);
    let _ = asked.answer.send(Ok(Said { exit: 0, result }));
    t.reported(1).await;
    t.advance(300);
    t.shows("slow", "warn", "describe took more than 300 s")
        .await;
    t.shows("fast", "ok", "signed in").await;
    assert!(kept.remove(0).answer.is_closed(), "the command is ended");
}

#[tokio::test(start_paused = true)]
async fn two_names_of_one_native_login_are_both_refused_until_one_goes() {
    let mut t = T::new();
    t.follow(&logins(&[("a", "hgl"), ("b", "hgl")]), &Value::Null);
    t.describe(false).await;
    t.describe(false).await;
    t.shows("a", "FAIL", "the same native login as b").await;
    t.shows("b", "FAIL", "the same native login as a").await;
    // Neither was read, so no name stands for the other's account.
    t.quiet().await;
    t.reported(0).await;

    t.follow(&logins(&[("a", "hgl")]), &Value::Null);
    t.quiet().await;
    t.advance(60);
    t.describe(false).await;
    let asked = t.next("usage").await;
    let result = figures(FIRST, OLD);
    let _ = asked.answer.send(Ok(Said { exit: 0, result }));
    let event = t.reported(1).await.remove(0);
    assert_eq!(event.body["login"], "a");
    t.shows("a", "ok", "signed in").await;
    assert_eq!(t.accounts.shown.checks().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn two_logins_with_directories_of_their_own_are_both_reported() {
    let mut t = T::new();
    t.follow(&logins(&[("a", "hgl"), ("b", "hgl")]), &Value::Null);
    let mut asked = Vec::new();
    t.describe(true).await;
    t.describe(true).await;
    for _ in 0..2 {
        asked.push(t.next("usage").await);
    }
    for (i, asked) in asked.into_iter().enumerate() {
        let result = figures(&format!("{i:012x}"), OLD);
        let _ = asked.answer.send(Ok(Said { exit: 0, result }));
    }
    let events = t.reported(2).await;
    assert_ne!(events[0].body["login"], events[1].body["login"]);
    assert_ne!(events[0].body["account"], events[1].body["account"]);
}

#[tokio::test(start_paused = true)]
async fn a_report_that_the_hub_did_not_confirm_goes_again_as_it_was() {
    let mut t = T::new();
    t.p.hub.cut("evt.bridge.account", 0);
    t.follow(&logins(&[("main", "hgl")]), &Value::Null);
    t.describe(true).await;
    let asked = t.next("usage").await;
    let result = figures(FIRST, OLD);
    let _ = asked.answer.send(Ok(Said { exit: 0, result }));
    t.shows("main", "warn", "not confirmed").await;
    t.reported(0).await;
    t.advance(60);
    // It is the same reading: no command runs for it.
    let event = t.reported(1).await.remove(0);
    assert_eq!(event.body["collected_at"], "20261218T162004Z");
    t.quiet().await;
    t.shows("main", "ok", "signed in").await;
}

/// v2's `a_burst_of_turns_coalesces_and_collection_moves_the_periodic_deadline`.
#[tokio::test(start_paused = true)]
async fn a_burst_of_turns_asks_once_and_a_reading_moves_the_next() {
    let mut t = T::new();
    let account = json!("main");
    t.follow(&logins(&[("main", "hgl")]), &Value::Null);
    t.reading(0, figures(FIRST, OLD), 1).await;
    t.quiet().await;

    t.advance(600);
    for _ in 0..16 {
        t.accounts.turn_ended(&account);
    }
    t.accounts.turn_ended(&json!("another"));
    t.describe(true).await;
    let asked = t.next("usage").await;
    // Turns that end while it is read ask for one more, a minute after it.
    for _ in 0..16 {
        t.accounts.turn_ended(&account);
    }
    t.advance(30);
    let result = figures(FIRST, OLD);
    let _ = asked.answer.send(Ok(Said { exit: 0, result }));
    t.reported(2).await;
    t.quiet().await;
    t.advance(59);
    t.accounts.turn_ended(&account);
    t.quiet().await;
    t.advance(1);
    t.reading(0, figures(FIRST, OLD), 3).await;

    // From there on the interval counts, and no turn is left over.
    t.quiet().await;
    t.advance(899);
    t.quiet().await;
    t.advance(1);
    t.reading(0, figures(FIRST, OLD), 4).await;
}

#[tokio::test(start_paused = true)]
async fn a_guard_that_takes_only_young_figures_shortens_the_interval() {
    let rows = logins(&[("main", "hgl")]);
    let every = |guard: Value, tuning: Tuning| {
        let rules = json!({"usage_dispatch":{"guards":{"desk":guard}}});
        Pace::of("main", &rows, &tuning, &rules).every.num_seconds()
    };
    let guard = |profile: &str, runtime: &str, age: u64| json!({"profile":profile,"runtime":runtime,"max_age_s":age});
    let of = |guard| every(guard, Tuning::default());
    assert_eq!(of(guard("main", "claude", 600)), 300);
    assert_eq!(of(guard("main", "claude", 7200)), 900);
    assert_eq!(of(guard("main", "claude", 60)), 60);
    assert_eq!(of(guard("other", "claude", 600)), 900);
    assert_eq!(of(guard("main", "codex", 600)), 900);
    let slower = Tuning {
        usage_every_s: 1800,
        usage_min_s: 400,
        ..Default::default()
    };
    assert_eq!(every(guard("main", "claude", 600), slower), 400);
    assert_eq!(every(guard("other", "claude", 600), slower), 1800);

    // It is taken while a reader waits.
    let mut t = T::new();
    t.follow(&rows, &Value::Null);
    t.reading(0, figures(FIRST, OLD), 1).await;
    let rules = json!({"usage_dispatch":{"guards":{"desk":guard("main", "claude", 600)}}});
    t.follow(&rows, &rules);
    t.quiet().await;
    t.advance(300);
    t.reading(0, figures(FIRST, OLD), 2).await;
}

#[test]
fn another_users_adaptor_runs_through_installs_helper() {
    let mut opts = Options {
        host: PLAYED_HOST.into(),
        roles: "roles".into(),
        data_dir: "data".into(),
        contracts: "contracts".into(),
        models: Default::default(),
        adaptors: Default::default(),
        tuning: Default::default(),
        hub: None,
        logins: Default::default(),
        file: None,
    };
    let of = |opts: &Options, own| Program::of(opts, &login("hgl"), own);
    assert_eq!(
        of(&opts, Some("hgl")),
        Program("seat-claude".into(), vec![])
    );
    let helper = [
        "-n",
        "-H",
        "-u",
        "hgl",
        "--",
        "/usr/local/libexec/hgl-v3-seat",
        "claude",
    ];
    let helped = Program("/usr/bin/sudo".into(), helper.map(str::to_owned).into());
    assert_eq!(of(&opts, Some("bridge")), helped);
    opts.adaptors.insert("claude".into(), "/opt/seat".into());
    assert_eq!(of(&opts, Some("hgl")), Program("/opt/seat".into(), vec![]));
    // A row that names an own program says nothing of another user's.
    assert_eq!(of(&opts, None), helped);
}

/// A name that sudo or an adaptor could take for an option runs nothing.
#[tokio::test(start_paused = true)]
async fn a_row_with_an_option_for_a_name_runs_nothing() {
    let mut t = T::new();
    t.follow(&logins(&[("main", "-s")]), &Value::Null);
    t.shows("main", "warn", "is not valid").await;
    t.quiet().await;
}
