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
        self.accounts.follow(
            &self.bus,
            logins,
            &tuning,
            rules,
            own_user().as_deref(),
            |login| Arc::new(Play(login.user.clone(), asks.clone())),
        );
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

    /// A reading starts without a move of the clock.
    async fn asks_now(&self) {
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
        assert!(!self.asked.is_empty(), "no reading is asked for");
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

#[test]
fn health_names_unregistered_logins_of_this_host() {
    let mut t = T::new();
    let opts: Options = serde_json::from_value(json!({
        "host": PLAYED_HOST,
        "roles": "roles",
        "data_dir": "data",
    }))
    .unwrap();
    let rules = json!({"accounts": {
        "missing": {"host": PLAYED_HOST, "runtime": "codex", "user": "hgl"},
        "remote": {"host": "second", "runtime": "agy", "user": "hgl"},
    }});
    t.accounts.set(&t.bus, &opts, &opts.tuning, &rules);
    let checks = t.accounts.shown.checks();
    assert_eq!(checks.len(), 1);
    assert!(checks[0].line().contains("login missing:"));
    assert!(checks[0].line().contains("not registered on this host"));

    t.accounts.set(&t.bus, &opts, &opts.tuning, &Value::Null);
    assert!(t.accounts.shown.checks().is_empty());
}

#[tokio::test(start_paused = true)]
async fn health_shows_a_missing_login_directory_before_the_hub_confirms_it() {
    let mut t = T::new();
    t.follow(&logins(&[("main", "hgl")]), &Value::Null);
    t.reading(0, figures(FIRST, OLD), 1).await;
    t.shows("main", "ok", "signed in").await;

    t.p.hub.cut("evt.bridge.account", 0);
    t.advance(900);
    t.describe(true).await;
    let asked = t.next("usage").await;
    let result = json!({"error":"private words","code":"no-login"});
    let _ = asked.answer.send(Ok(Said { exit: 1, result }));
    t.shows("main", "warn", "not confirmed").await;
    t.shows("main", "warn", "login directory missing").await;
    t.reported(1).await;

    t.advance(60);
    assert_eq!(t.reported(2).await[1].body["signed_in"], false);
    t.shows("main", "warn", "login directory missing").await;

    t.quiet().await;
    t.advance(60);
    t.reading(0, figures(FIRST, OLD), 3).await;
    t.shows("main", "ok", "signed in").await;
}

/// #3803: a login that is signed in again is not held for the rest of `usage_every_s`.
#[tokio::test(start_paused = true)]
async fn a_signed_out_login_is_read_again_after_the_least_time() {
    let mut t = T::new();
    t.follow(&logins(&[("main", "hgl")]), &Value::Null);
    t.reading(0, figures(FIRST, OLD), 1).await;
    t.advance(900);
    let out = || json!({"error":"the login main is not signed in","code":"not-signed-in"});
    t.reading(1, out(), 2).await;
    // A turn that ends meanwhile does not move it.
    t.accounts.turn_ended(&json!("main"), None);
    t.advance(59);
    t.quiet().await;
    t.advance(1);
    t.asks_now().await;
    t.reading(1, out(), 3).await;
    t.advance(60);
    t.asks_now().await;
    t.reading(0, figures(FIRST, OLD), 4).await;
    t.shows("main", "ok", "signed in").await;
    // Signed in, it has the usual interval again.
    t.advance(899);
    t.quiet().await;
    t.advance(1);
    t.reading(0, figures(FIRST, OLD), 5).await;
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
        t.accounts.turn_ended(&account, None);
    }
    t.accounts.turn_ended(&json!("another"), None);
    t.describe(true).await;
    let asked = t.next("usage").await;
    // Turns that end while it is read ask for one more, a minute after it.
    for _ in 0..16 {
        t.accounts.turn_ended(&account, None);
    }
    t.advance(30);
    let result = figures(FIRST, OLD);
    let _ = asked.answer.send(Ok(Said { exit: 0, result }));
    t.reported(2).await;
    t.quiet().await;
    t.advance(59);
    t.accounts.turn_ended(&account, None);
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
        Pace::of("main", &rows, &tuning, &rules, None)
            .every
            .num_seconds()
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

/// The adaptor takes its window of 30 minutes from the host file. A live interval of 30
/// minutes would leave no time in it for the probe and the CLI's own renewal.
#[tokio::test(start_paused = true)]
async fn a_live_interval_leaves_a_claude_login_the_time_to_renew() {
    let (mut bridge, _p) = service::tests::maintenance().await;
    let mut rows = logins(&[("main", "hgl"), ("other", "hgl")]);
    rows.get_mut("other").unwrap().runtime = "codex".into();
    bridge.accounts.set_base_logins(rows);
    bridge.opts.played = Some(Arc::new(|_, _, _| (1, Value::Null)));
    let host = bridge.opts.host.clone();
    for (key, live, claude, codex, level) in [
        ("usage_every_s", 1800, 900, 1800, "warn"),
        ("usage_min_s", 2400, 900, 2400, "warn"),
        ("usage_every_s", 600, 600, 600, "ok"),
    ] {
        bridge.state.rules = json!({"bridge": {key: {&host: live}}});
        bridge.refresh_logins();
        for (name, every) in [("main", claude), ("other", codex)] {
            // What the login's reader goes by.
            let pace = bridge.accounts.logins[name].pace.borrow();
            assert_eq!(pace.every.num_seconds(), every, "{name} {key} {live}");
        }
        let line = bridge.shown.check().line();
        assert!(line.starts_with(level), "{line}");
    }
}

#[test]
fn tree_verification_and_roles_use_the_selected_hosts_origin() {
    use kit::settings::{HOST_FILE_ENV, host_file_from, load_from};

    let dir = tempfile::tempdir().unwrap();
    let config = |origin: &str| {
        let path = dir.path().join(format!("{origin}.toml"));
        std::fs::write(
            &path,
            format!(
                "[bridge]\nhost='{PLAYED_HOST}'\ndata_dir='data'\nroles='roles'\n\
             [tree]\nclone_url='https://{origin}.invalid/{{repo}}'\n"
            ),
        )
        .unwrap();
        path
    };
    let inherited = config("inherited");
    let opts = Options::load_host(&config("selected")).unwrap();
    let verify =
        Program::tree(&opts).command(&["verify-head", "--request", "request.json", "--json"]);
    for command in [verify, Program::roles(&opts).command(&[])] {
        let path = host_file_from(|key| {
            command
                .as_std()
                .get_envs()
                .find(|(name, _)| *name == key)
                .map(|(_, value)| value.map(|v| v.to_owned()))
                .unwrap_or_else(|| {
                    (key == HOST_FILE_ENV).then(|| inherited.clone().into_os_string())
                })
        })
        .unwrap();
        let tree: Value = load_from(&path, "tree").unwrap();
        assert_eq!(tree["clone_url"], "https://selected.invalid/{repo}");
    }
}

#[test]
fn another_users_adaptor_runs_through_installs_helper() {
    let mut opts = Options {
        host: PLAYED_HOST.into(),
        roles: "roles".into(),
        data_dir: "data".into(),
        staged: None,
        tree: None,
        models: Default::default(),
        adaptors: Default::default(),
        tuning: Default::default(),
        hub: None,
        logins: Default::default(),
        file: None,
        played: None,
        played_tree: None,
        played_command: None,
        played_user: None,
    };
    let of = |opts: &Options, own| Program::of(opts, &login("hgl"), own);
    assert_eq!(
        of(&opts, Some("hgl")),
        Program::new("seat-claude".into(), vec![])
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
    let helped = Program::new("/usr/bin/sudo".into(), helper.map(str::to_owned).into());
    assert_eq!(of(&opts, Some("bridge")), helped);
    opts.adaptors.insert("claude".into(), "/opt/seat".into());
    assert_eq!(
        of(&opts, Some("hgl")),
        Program::new("/opt/seat".into(), vec![])
    );
    // A row that names an own program says nothing of another user's.
    assert_eq!(of(&opts, None), helped);

    let file = PathBuf::from("selected-host.toml");
    opts.file = Some(file.clone());
    for words in [
        &["describe", "--json"][..],
        &["usage", "--account", "main", "--json"][..],
    ] {
        let direct = of(&opts, Some("hgl")).command(words);
        assert!(direct.as_std().get_envs().any(|(key, value)| {
            key == kit::settings::HOST_FILE_ENV && value == Some(file.as_os_str())
        }));
        let other = of(&opts, Some("bridge")).command(words);
        assert!(
            !other
                .as_std()
                .get_envs()
                .any(|(key, _)| key == kit::settings::HOST_FILE_ENV)
        );
    }
}

/// A name that sudo or an adaptor could take for an option runs nothing.
#[tokio::test(start_paused = true)]
async fn a_row_with_an_option_for_a_name_runs_nothing() {
    let mut t = T::new();
    t.follow(&logins(&[("main", "-s")]), &Value::Null);
    t.shows("main", "warn", "is not valid").await;
    t.quiet().await;
}

/// A login of the bridge's own user, as one reading has it, and what the rules
/// say of its account.
struct Gate {
    state: RunState,
    cfg: SeatConfig,
    task: Value,
}

const NOW: &str = "20261218T170000Z";

impl Gate {
    fn new() -> Self {
        let user = own_user().unwrap();
        let mut seen = Seen::new(&login(&user), true);
        let mut found = figures(FIRST, OLD);
        found["signed_in"] = json!(true);
        seen.found = Some(found);
        let state = RunState {
            rules: json!({"accounts":{"main":{"host":PLAYED_HOST,"user":user,"runtime":"claude"}}}),
            ..Default::default()
        };
        state.logins.0.lock().unwrap().insert("main".into(), seen);
        let binding = json!({"number":1,"host":PLAYED_HOST,"account":"main","runtime":"claude",
            "family":"claude","model":"opus"});
        Self {
            state,
            cfg: SeatConfig {
                name: "worker.impl.demo.12".into(),
                role: "implementor".into(),
                binding,
                text: String::new(),
            },
            task: json!({"repo":"demo","issue":12}),
        }
    }

    fn seen(self, change: impl FnOnce(&mut Seen)) -> Self {
        change(self.state.logins.0.lock().unwrap().get_mut("main").unwrap());
        self
    }

    fn found(self, change: impl FnOnce(&mut Value)) -> Self {
        self.seen(|seen| change(seen.found.as_mut().unwrap()))
    }

    fn guard(mut self, change: impl FnOnce(&mut Value)) -> Self {
        let mut guard = json!({"runtime":"claude","profile":"main","model":"opus","account":FIRST,
            "max_age_s":3600,"limits":[{"scope":"all","window":"5h","stop_at_pct":90}]});
        change(&mut guard);
        self.state.rules["usage_dispatch"] = json!({"guards":{"impl":guard}});
        self
    }

    /// A second guard of the login, for another model.
    fn beside(mut self, change: impl FnOnce(&mut Value)) -> Self {
        let guards = &mut self.state.rules["usage_dispatch"]["guards"];
        let mut guard = guards["impl"].clone();
        guard["model"] = json!("haiku");
        change(&mut guard);
        // It comes before the first one in the order of the names.
        guards["desk"] = guard;
        self
    }

    fn bar_at(&self, now: &str) -> Option<Bar> {
        let now = parse_stamp(now).unwrap();
        self.state.barred(&self.cfg, &self.task, now)
    }

    fn allows(&self) {
        assert_eq!(self.bar_at(NOW), None);
    }

    fn not(&self, why: &str) {
        match self.bar_at(NOW) {
            Some(Bar::Not(said)) if said.starts_with("login ") && said.contains(why) => {}
            other => panic!("{why}: {other:?}"),
        }
    }

    fn spent(&self, why: &str) {
        match self.bar_at(NOW) {
            Some(Bar::Spent(said)) if said.contains(why) => {}
            other => panic!("{why}: {other:?}"),
        }
    }
}

#[test]
fn a_model_starts_only_under_the_login_that_the_rules_and_the_host_name() {
    let new = Gate::new;
    new().allows();
    let mut c = new();
    c.cfg.binding["account"] = json!("elsewhere");
    c.not("login elsewhere: not registered on this host");
    let mut c = new();
    c.cfg.binding["runtime"] = json!("codex");
    c.not("not as the rules have it");
    let mut c = new();
    c.state.rules["accounts"]["main"]["user"] = json!("someone");
    c.not("not as the rules have it");
    new()
        .seen(|s| s.own = false)
        .not("confined under the bridge's own user only");
    new()
        .seen(|s| s.shared = vec!["twin".into()])
        .not("the same native login as twin");
    new()
        .found(|f| *f = json!({"signed_in":false}))
        .not("not signed in");
    new()
        .found(|f| f["replaced_by"] = json!("0123456789ab"))
        .not("replaced by 0123456789ab");
    assert_eq!(
        new().seen(|s| s.found = None).bar_at(NOW),
        Some(Bar::Unread)
    );
    new()
        .seen(|s| {
            s.found = None;
            s.fault = Some("usage gave no JSON".into());
        })
        .not("usage gave no JSON");

    new().guard(|_| {}).allows();
    // Also a guard for another model names the account.
    for model in ["opus", "haiku"] {
        let c = new().guard(|g| {
            g["account"] = json!("0123456789ab");
            g["model"] = json!(model);
        });
        c.not("signed in as 5e1f0c2a9b77, and the rules have 0123456789ab");
    }

    // The pin updater runs no model and has no login.
    let mut c = new();
    c.cfg.binding = json!({"number":1,"host":PLAYED_HOST});
    c.allows();
}

#[test]
fn figures_that_are_too_old_or_of_later_than_now_allow_nothing() {
    let new = Gate::new;
    // Collected at 16:20:04, and usage_age_s is an hour.
    assert_eq!(new().bar_at("20261218T172004Z"), None);
    let stale = |c: &Gate, now: &str| match c.bar_at(now) {
        Some(Bar::Not(why)) => assert!(why.contains("figures of 20261218T162000Z are stale")),
        other => panic!("{other:?}"),
    };
    stale(&new(), "20261218T172005Z");
    stale(&new(), "20261218T162003Z");
    let mut c = new();
    c.state.tuning.usage_age_s = 60;
    stale(&c, NOW);
    // A guard counts from when the figures were true.
    let c = new().guard(|g| g["max_age_s"] = json!(600));
    assert_eq!(c.bar_at("20261218T163000Z"), None);
    stale(&c, "20261218T163001Z");
    // Another model's guard says so only for a model that has none of its own,
    // and only with a limit of all models.
    let c = new().guard(|g| {
        g["model"] = json!("haiku");
        g["max_age_s"] = json!(600);
    });
    assert_eq!(c.bar_at("20261218T163000Z"), None);
    stale(&c, "20261218T163001Z");
    let c = new().guard(|g| {
        g["model"] = json!("haiku");
        g["max_age_s"] = json!(600);
        g["limits"][0]["scope"] = json!("haiku");
    });
    assert_eq!(c.bar_at("20261218T163001Z"), None);
    let c = new().guard(|_| {}).beside(|g| g["max_age_s"] = json!(600));
    assert_eq!(c.bar_at("20261218T163001Z"), None);
}

#[test]
fn a_spent_window_blocks_its_own_models_until_it_is_over() {
    let new = Gate::new;
    let bucket = |scope: &str, used: f64, resets: Option<&str>| {
        let mut b = json!({"scope":scope,"window":"5h","used_pct":used});
        if let Some(at) = resets {
            b["resets_at"] = json!(at);
        }
        json!([b])
    };
    let with = |b: Value| new().found(|f| f["buckets"] = b);
    with(bucket("all", 99.9, None)).allows();
    with(bucket("all", 100.0, None)).spent("all 5h is 100% used");
    with(bucket("opus", 100.0, Some("20261218T170001Z"))).spent("opus 5h");
    with(bucket("opus", 100.0, Some(NOW))).allows();
    with(bucket("haiku", 100.0, None)).allows();
    with(json!([])).not("no figures");

    let until = |scope: &str, at: &str| {
        new().found(|f| {
            f["exhaustion"] =
                json!([{"scope":scope,"window":"week","observed_at":OLD,"resets_at":at}]);
        })
    };
    until("all", "20261219T000000Z").spent("all is spent until 20261219T000000Z");
    until("haiku", "20261219T000000Z").allows();
    until("all", NOW).allows();

    // The vendor's word for a limit ends with the full window.
    let named = |b: Value| with(b).found(|f| f["limit_reached"] = json!("primary"));
    named(bucket("all", 97.0, None)).spent("the limit primary is reached");
    named(bucket("all", 100.0, Some(NOW))).allows();

    let ran_out = |at: &str| new().seen(|s| s.ran_out = parse_stamp(at));
    ran_out("20261218T162004Z").spent("ran out in a turn");
    ran_out("20261218T162003Z").allows();
}

#[test]
fn a_guards_stop_holds_and_an_owners_waiver_sets_aside_the_stop_alone() {
    let new = Gate::new;
    let used = |pct: f64| new().found(|f| f["buckets"][0]["used_pct"] = json!(pct));
    used(89.0).guard(|_| {}).allows();
    used(90.0)
        .guard(|_| {})
        .spent("all 5h is 90% used, and 90% is the most");
    // A stop of all models holds for each one of the login, a narrower one for
    // the guard's own alone.
    let haiku = |g: &mut Value| g["model"] = json!("haiku");
    let bound = |mut c: Gate, model: &str| {
        c.cfg.binding["model"] = json!(model);
        c
    };
    for model in ["opus", "haiku"] {
        bound(used(89.0).guard(haiku), model).allows();
        bound(used(90.0).guard(haiku), model).spent("all 5h is 90% used, and 90% is the most");
    }
    used(90.0)
        .guard(|g| {
            haiku(g);
            g["limits"][0]["scope"] = json!("haiku");
        })
        .allows();
    let mut other = used(90.0).guard(|_| {});
    other.state.rules["usage_dispatch"]["guards"]["impl"]["profile"] = json!("other");
    other.allows();
    new()
        .guard(|g| g["limits"][0]["window"] = json!("week"))
        .not("no figure of all week");

    // The window at the stop says when it is over, as one that is spent does.
    let resets = |pct: f64, stop: f64| {
        let c = used(pct)
            .found(|f| f["buckets"][0]["resets_at"] = json!("20261218T180000Z"))
            .guard(|g| g["limits"][0]["stop_at_pct"] = json!(stop));
        let now = parse_stamp(NOW).unwrap();
        let state = &c.state;
        state
            .logins
            .resets("main", &c.cfg.binding, &state.rules, now)
    };
    assert_eq!(resets(90.0, 85.0), parse_stamp("20261218T180000Z"));
    assert_eq!(resets(100.0, 100.0), parse_stamp("20261218T180000Z"));
    assert_eq!(resets(84.0, 85.0), None);
    // One reading and the guard of haiku, for the binding of each model.
    let resets_of = |model: &str, scope: &str| {
        let c = used(90.0)
            .found(|f| {
                f["buckets"][0]["scope"] = json!(scope);
                f["buckets"][0]["resets_at"] = json!("20261218T180000Z");
            })
            .guard(|g| {
                haiku(g);
                g["limits"][0]["scope"] = json!(scope);
            });
        let c = bound(c, model);
        let now = parse_stamp(NOW).unwrap();
        let state = &c.state;
        state
            .logins
            .resets("main", &c.cfg.binding, &state.rules, now)
    };
    for model in ["opus", "haiku"] {
        assert_eq!(resets_of(model, "all"), parse_stamp("20261218T180000Z"));
    }
    assert_eq!(resets_of("haiku", "haiku"), parse_stamp("20261218T180000Z"));
    assert_eq!(resets_of("opus", "haiku"), None);

    let waiver = |issue: u64, account: &str| json!([{"task":{"repo":"Demo","issue":issue},"account":account,"owner_comment":1}]);
    let waived = |pct, w: Value| used(pct).guard(|g| g["waivers"] = w);
    waived(95.0, waiver(12, FIRST)).allows();
    waived(95.0, waiver(13, FIRST)).spent("95% used");
    waived(95.0, waiver(12, "0123456789ab")).spent("95% used");
    waived(100.0, waiver(12, FIRST)).spent("100% used");

    // The waiver of the model's own guard holds against another one's stop too,
    // and that of another model's guard does nothing for this model.
    // The reading is below the own stop, so the other one alone holds the model.
    let two = |pct: f64, waivers: Value| {
        used(pct)
            .guard(|g| {
                g["limits"][0]["stop_at_pct"] = json!(97);
                g["waivers"] = waivers;
            })
            .beside(|g| {
                g["limits"][0]["stop_at_pct"] = json!(90);
                g["waivers"] = json!([]);
            })
    };
    two(89.0, json!([])).allows();
    two(95.0, json!([])).spent("95% used, and 90% is the most");
    two(95.0, waiver(13, FIRST)).spent("95% used, and 90% is the most");
    two(95.0, waiver(12, FIRST)).allows();
    // It sets aside neither a spent window, nor exhaustion, nor the age.
    two(100.0, waiver(12, FIRST)).spent("100% used");
    two(95.0, waiver(12, FIRST))
        .found(|f| {
            f["exhaustion"] = json!([{"scope":"all","window":"week","observed_at":OLD,
                "resets_at":"20261219T000000Z"}]);
        })
        .spent("all is spent until 20261219T000000Z");
    match two(95.0, waiver(12, FIRST)).bar_at("20261218T172001Z") {
        Some(Bar::Not(why)) => assert!(why.contains("are stale")),
        other => panic!("{other:?}"),
    }
    used(95.0)
        .guard(|g| {
            haiku(g);
            g["waivers"] = waiver(12, FIRST);
        })
        .spent("95% used");
}

/// A command that failed leaves the figures as they are, which only get older.
/// An answer that is not this login's takes them away, and is asked again soon.
#[tokio::test(start_paused = true)]
async fn a_failed_reading_leaves_the_last_one_and_a_wrong_one_does_not() {
    let mut t = T::new();
    t.follow(&logins(&[("main", "hgl")]), &Value::Null);
    t.reading(0, figures(FIRST, OLD), 1).await;
    let stands = |t: &T| {
        let seen = t.accounts.shown.0.lock().unwrap();
        seen["main"].found.is_some()
    };
    t.advance(900);
    t.reading(1, json!({"error":"later","code":"rate-limited"}), 1)
        .await;
    assert!(stands(&t));
    t.advance(900);
    let mut foreign = figures(FIRST, OLD);
    foreign["login"] = json!("other");
    t.reading(0, foreign, 1).await;
    assert!(!stands(&t));
    t.advance(59);
    t.quiet().await;
    t.advance(1);
    t.reading(0, figures(FIRST, OLD), 2).await;
    assert!(stands(&t));
}

/// Two last turns under one login end in one second, and the second one spent the
/// allowance. The next bridge hears of each on its own.
#[tokio::test(start_paused = true)]
async fn a_spent_allowance_is_heard_after_an_end_in_the_same_second() {
    let mut t = T::new();
    t.follow(&logins(&[("main", "hgl")]), &Value::Null);
    let at = t.p.clock.now();
    let name = last_turns(t.bus.host().unwrap());
    let ran_out = |t: &T| t.accounts.shown.0.lock().unwrap()["main"].ran_out;
    for spent in [false, true] {
        tell(&t.bus, &json!("main"), at, spent).await.unwrap();
        let told = t.bus.hub.doc_get(&name).await.unwrap().unwrap().value;
        t.accounts.heard(told);
        assert_eq!(ran_out(&t).is_some(), spent);
    }
    // One that comes to be followed later has it too.
    t.follow(&logins(&[]), &Value::Null);
    t.follow(&logins(&[("main", "hgl")]), &Value::Null);
    assert!(ran_out(&t).is_none());
    t.accounts.take_told();
    assert!(ran_out(&t).is_some());
}

/// What is there and is of another shape is written over, and says nothing to a reader.
#[tokio::test(start_paused = true)]
async fn last_turns_of_another_shape_stop_neither_bridge() {
    for wrong in [
        json!([1]),
        json!("x"),
        json!({"main":7}),
        json!({"main":["x"]}),
        json!({"main":{"ended_at":[],"ran_out_at":3}}),
    ] {
        let mut t = T::new();
        t.follow(&logins(&[("main", "hgl")]), &Value::Null);
        let name = last_turns(t.bus.host().unwrap());
        t.bus.hub.doc_create(&name, wrong.clone()).await.unwrap();
        t.accounts.heard(wrong);
        assert!(t.accounts.told.is_empty());
        let at = t.p.clock.now();
        tell(&t.bus, &json!("main"), at, true).await.unwrap();
        let told = t.bus.hub.doc_get(&name).await.unwrap().unwrap().value;
        let at = utc_stamp(at);
        assert_eq!(told, json!({"main":{"ended_at":at,"ran_out_at":at}}));
    }
}

/// Replacing a login's file (a renewal) wakes a fresh reading at once, even
/// while the reader is waiting out `usage_every_s` or `usage_min_s`.
#[tokio::test(start_paused = true)]
async fn renewing_a_login_file_triggers_an_immediate_reading() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("logins");
    std::fs::create_dir_all(&dir).unwrap();
    let put = |text: &str| {
        let stage = dir.join(".tmp-main");
        std::fs::write(&stage, text).unwrap();
        std::fs::rename(&stage, dir.join("main.toml")).unwrap();
    };
    let text = "[login]\nruntime = 'claude'\nuser = 'hgl'\nlogin_dir = true\n";
    put(text);

    let mut t = T::new();
    let first = logins::load(tmp.path());
    let empty = BTreeMap::new();
    let (merged, stamps) = first.apply(&empty, &empty, &BTreeMap::new(), &empty);
    t.accounts.set_stamps(stamps.clone());
    t.follow(&merged, &Value::Null);
    t.reading(0, figures(FIRST, OLD), 1).await;

    // A reload with the same stamp wakes nothing.
    t.accounts.set_stamps(stamps.clone());
    t.follow(&merged, &Value::Null);
    t.quiet().await;

    // Atomic replace (renewal) with identical fields produces a new stamp and wakes at once.
    put(text);
    let renewed = logins::load(tmp.path());
    let (merged2, stamps2) = renewed.apply(&BTreeMap::new(), &merged, &stamps, &merged);
    assert_ne!(stamps2, stamps);
    t.accounts.set_stamps(stamps2);
    t.follow(&merged2, &Value::Null);
    t.asks_now().await;
    t.reading(0, figures("8b4d0f2c3e55", OLD), 2).await;
    let events = t.reported(2).await;
    assert_eq!(events[1].body["account"], "8b4d0f2c3e55");
}

/// Renewing a login's file immediately clears standing figures for new
/// admissions and fences out any in-flight reading started before the renewal
/// so a stale fingerprint can neither admit a new turn nor overwrite the
/// renewed state (hgl-ai#5684).
#[tokio::test(start_paused = true)]
async fn an_in_flight_reading_from_before_a_renewal_is_discarded_and_blocks_admissions() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("logins");
    std::fs::create_dir_all(&dir).unwrap();
    let user = own_user().unwrap();
    let text = format!("[login]\nruntime = 'claude'\nuser = '{user}'\nlogin_dir = true\n");
    let put = || {
        let stage = dir.join(".tmp-main");
        std::fs::write(&stage, &text).unwrap();
        std::fs::rename(&stage, dir.join("main.toml")).unwrap();
    };
    put();

    let mut t = T::new();
    let empty = BTreeMap::new();
    let no_stamps = BTreeMap::new();
    let (merged, stamps) = logins::load(tmp.path()).apply(&empty, &empty, &no_stamps, &empty);
    t.accounts.set_stamps(stamps.clone());
    t.follow(&merged, &Value::Null);
    t.reading(0, figures(FIRST, OLD), 1).await;

    let state = RunState {
        rules: json!({"accounts":{"main":{"host":PLAYED_HOST,"user":user,"runtime":"claude"}}}),
        ..Default::default()
    };
    let binding = json!({"number":1,"host":PLAYED_HOST,"account":"main","runtime":"claude",
        "family":"claude","model":"opus"});
    let cfg = SeatConfig {
        name: "worker.impl.demo.12".into(),
        role: "implementor".into(),
        binding,
        text: String::new(),
    };
    let task = json!({"repo":"demo","issue":12});
    let now = parse_stamp(NOW).unwrap();
    assert_eq!(
        t.accounts.shown.admit(&cfg, &task, &state, now),
        Ok(Some(FIRST.into()))
    );

    // Start a scheduled reading and hold its `usage` answer in flight.
    t.advance(900);
    t.describe(true).await;
    let in_flight = t.next("usage").await;

    // Renew while that older reading is still in flight.
    put();
    let (merged2, stamps2) = logins::load(tmp.path()).apply(&empty, &merged, &stamps, &merged);
    assert_ne!(stamps2, stamps);
    t.accounts.set_stamps(stamps2);
    t.follow(&merged2, &Value::Null);

    // Standing figures are cleared immediately: no new admission on the old fingerprint.
    assert_eq!(
        t.accounts.shown.admit(&cfg, &task, &state, now),
        Err(Bar::Unread)
    );
    assert_eq!(t.accounts.shown.account(&cfg), None);

    // While the pre-renewal reading is still withheld, the reader cancels it
    // and starts a fresh reading at the new generation immediately.
    t.asks_now().await;
    assert!(in_flight.answer.is_closed());
    assert_eq!(
        t.accounts.shown.admit(&cfg, &task, &state, now),
        Err(Bar::Unread)
    );
    assert_eq!(t.reported(1).await.len(), 1);

    // Only the post-renewal reading publishes and re-opens admissions.
    t.reading(0, figures("8b4d0f2c3e55", OLD), 2).await;
    assert!(
        in_flight
            .answer
            .send(Ok(Said {
                exit: 0,
                result: figures(FIRST, OLD),
            }))
            .is_err()
    );
    assert_eq!(
        t.accounts.shown.admit(&cfg, &task, &state, now),
        Ok(Some("8b4d0f2c3e55".into()))
    );
}

/// Renewing a login's file while a failed publication is sleeping for its retry
/// wakes a fresh reading at once instead of waiting out `usage_min_s` (hgl-ai#5684).
#[tokio::test(start_paused = true)]
async fn renewing_during_a_publish_retry_sleep_wakes_a_fresh_reading_at_once() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("logins");
    std::fs::create_dir_all(&dir).unwrap();
    let text = "[login]\nruntime = 'claude'\nuser = 'hgl'\nlogin_dir = true\n";
    let put = || {
        let stage = dir.join(".tmp-main");
        std::fs::write(&stage, text).unwrap();
        std::fs::rename(&stage, dir.join("main.toml")).unwrap();
    };
    put();

    let mut t = T::new();
    t.p.hub.cut("evt.bridge.account", 0);
    let empty = BTreeMap::new();
    let no_stamps = BTreeMap::new();
    let (merged, stamps) = logins::load(tmp.path()).apply(&empty, &empty, &no_stamps, &empty);
    t.accounts.set_stamps(stamps.clone());
    t.follow(&merged, &Value::Null);
    t.describe(true).await;
    let asked = t.next("usage").await;
    let result = figures(FIRST, OLD);
    let _ = asked.answer.send(Ok(Said { exit: 0, result }));
    t.shows("main", "warn", "not confirmed").await;
    t.reported(0).await;

    // Renew without advancing the clock: retry sleep is cancelled and a fresh reading starts now.
    put();
    let (merged2, stamps2) = logins::load(tmp.path()).apply(&empty, &merged, &stamps, &merged);
    assert_ne!(stamps2, stamps);
    t.accounts.set_stamps(stamps2);
    t.follow(&merged2, &Value::Null);
    t.asks_now().await;
    t.reading(0, figures("8b4d0f2c3e55", OLD), 1).await;
    let events = t.reported(1).await;
    assert_eq!(events[0].body["account"], "8b4d0f2c3e55");
}
