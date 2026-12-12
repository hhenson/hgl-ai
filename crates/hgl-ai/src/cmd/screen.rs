//! Controller commands for the screen's hub records.

use anyhow::{Context, ensure};
use hgl_ai_bus::{Bus, BusError, Credential, ScreenRuleEntry, read_credential};
use hgl_ai_owner::{self as owner, Choice, Thread, ThreadKind, ThreadState};
use hgl_ai_proto::{
    screen::{
        ScreenMode, ScreenRule, check_rule_id, check_thread_id,
        listing::{self, RuleCounts},
    },
    utc_now_stamp,
};

use super::{Ctx, EXIT_OK, note::read_bounded};

#[derive(clap::Args)]
pub struct Args {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(clap::Subcommand)]
enum Cmd {
    /// Manage the controller's screen rules.
    Rule {
        #[command(subcommand)]
        cmd: RuleCmd,
    },
    /// Read the screen's decisions in original note sequence order.
    Log {
        /// Read entries strictly after this HGL_NOTES sequence.
        #[arg(long, default_value_t = 0)]
        since: u64,
        /// Count headless controller launches by waking note kind (including tick).
        #[arg(long)]
        turns: bool,
    },
}

#[derive(clap::Subcommand)]
enum RuleCmd {
    /// Add a shadow rule from one JSON object (use - for standard input).
    Add { file: String },
    /// Retire a rule, keeping its record and history.
    Retire { id: String },
    /// Move a rule to act. Refused unless it has its shadow record and an owner's
    /// answer in thread Q names it.
    Act {
        id: String,
        /// The owner question whose answer names the rule.
        #[arg(long)]
        thread: String,
    },
    /// Move a rule back to shadow.
    Shadow {
        id: String,
        #[arg(long)]
        reason: String,
    },
    /// List the rules by ID, including expired and retired rules.
    List {
        /// Show this controller configuration's deterministic delivery rules.
        #[arg(long)]
        delivery: bool,
        /// Print the document the owner reads: the fixed list, then each rule and its counts.
        #[arg(long, conflicts_with = "delivery")]
        markdown: bool,
    },
    /// Show a rule by ID.
    Show {
        id: String,
        #[arg(long)]
        delivery: bool,
    },
}

pub async fn run(ctx: &Ctx, args: Args) -> anyhow::Result<i32> {
    let cfg = ctx.load_config()?;
    match &args.cmd {
        Cmd::Rule {
            cmd: RuleCmd::List { delivery: true, .. },
        } => {
            print_json(ctx, &cfg.controller)?;
            return Ok(EXIT_OK);
        }
        Cmd::Rule {
            cmd: RuleCmd::Show { id, delivery: true },
        } => {
            let rule = cfg
                .controller
                .defer
                .iter()
                .find(|rule| &rule.id == id)
                .with_context(|| format!("no delivery rule {id}"))?;
            print_json(ctx, rule)?;
            return Ok(EXIT_OK);
        }
        _ => {}
    }
    let cred = read_credential(&cfg.token_file()?)?;
    ensure!(
        matches!(&cred, Some(Credential::Nkey { role, .. }) if role.as_deref().is_none_or(|r| r == "screen-rules")),
        "screen commands need the controller's screen-rules NKey (HGL_AI_HUB_CREDENTIAL)"
    );
    let bus = Bus::connect_with(&cfg.hub.url, cred).await?;
    bus.screen_check_controller().await?;
    match args.cmd {
        Cmd::Rule { cmd } => match cmd {
            RuleCmd::Add { file } => {
                let rule = read_rule(&file)?;
                add(&bus, &rule).await?;
                print_json(ctx, &rule)?;
            }
            RuleCmd::Retire { id } => {
                let rule = retire(&bus, &id).await?;
                print_json(ctx, &rule)?;
            }
            RuleCmd::Act { id, thread } => {
                let rule = act(&bus, &id, &thread).await?;
                print_json(ctx, &rule)?;
            }
            RuleCmd::Shadow { id, reason } => {
                let rule = shadow(&bus, &id, &reason).await?;
                print_json(ctx, &rule)?;
            }
            RuleCmd::List { markdown: true, .. } => {
                let rules = bus.screen_rules().await?;
                let counts = bus.screen_rule_counts().await?;
                print!(
                    "{}",
                    listing::markdown(&rules, Some(&counts), chrono::Utc::now())
                );
            }
            RuleCmd::List { .. } => {
                let rules = bus.screen_rules().await?;
                if ctx.json {
                    print_json(ctx, &rules)?;
                } else {
                    let now = chrono::Utc::now();
                    for rule in rules {
                        let mode = match rule.mode {
                            ScreenMode::Shadow => "shadow",
                            ScreenMode::Act => "act",
                        };
                        let state = if rule.retired_at.is_some() {
                            "retired"
                        } else if rule.is_active(now) {
                            "active"
                        } else {
                            "expired"
                        };
                        println!("{}\t{mode}\t{state}\t{}", rule.id, rule.expires);
                    }
                }
            }
            RuleCmd::Show { id, .. } => {
                let entry = bus
                    .screen_rule_get(&id)
                    .await?
                    .with_context(|| format!("no screen rule {id}"))?;
                print_json(ctx, &entry.rule)?;
            }
        },
        Cmd::Log { since, turns: true } => {
            print_json(ctx, &bus.screen_turn_counts(since).await?)?;
        }
        Cmd::Log {
            since,
            turns: false,
        } => {
            let log = bus.screen_log(since).await?;
            if ctx.json {
                print_json(ctx, &log)?;
            } else {
                for entry in log {
                    println!("{}", serde_json::to_string(&entry)?);
                }
            }
        }
    }
    Ok(EXIT_OK)
}

fn print_json(ctx: &Ctx, value: &impl serde::Serialize) -> anyhow::Result<()> {
    let text = if ctx.json {
        serde_json::to_string(value)?
    } else {
        serde_json::to_string_pretty(value)?
    };
    println!("{text}");
    Ok(())
}

fn read_rule(file: &str) -> anyhow::Result<ScreenRule> {
    let text = if file == "-" {
        read_bounded(
            std::io::stdin().lock(),
            "standard input",
            hgl_ai_bus::MAX_VALUE_BYTES,
        )?
    } else {
        let input = std::fs::File::open(file).with_context(|| format!("opening {file}"))?;
        read_bounded(input, file, hgl_ai_bus::MAX_VALUE_BYTES)?
    };
    let rule: ScreenRule = serde_json::from_str(&text).context("reading screen rule JSON")?;
    // Before validation, so a rule in act is refused as one that must start in shadow.
    ensure!(
        rule.mode == ScreenMode::Shadow
            && rule.retired_at.is_none()
            && rule.act_thread.is_none()
            && rule.shadow_reason.is_none(),
        "a new screen rule must be in shadow mode and live; `screen rule act` moves it \
         after its shadow record and an owner's answer"
    );
    rule.validate()?;
    Ok(rule)
}

/// Whether `rule` may move to act on `thread`. A pure check: the caller reads the
/// log counts and the thread, and holds the rule's revision for the write.
fn check_act(
    rule: &ScreenRule,
    counts: &RuleCounts,
    thread_id: &str,
    thread: Option<&Thread>,
    now: chrono::DateTime<chrono::Utc>,
) -> anyhow::Result<()> {
    let id = &rule.id;
    ensure!(rule.retired_at.is_none(), "screen rule {id} is retired");
    ensure!(rule.is_active(now), "screen rule {id} has expired");
    ensure!(
        counts.shadow_record_met(now),
        "screen rule {id} has no shadow record yet: {} of {} decisions, first one {}; \
         it needs {} decisions or {} days",
        counts.shadow,
        listing::SHADOW_DECISIONS,
        counts
            .first_shadow
            .map_or("not logged".to_owned(), |t| t.to_rfc3339()),
        listing::SHADOW_DECISIONS,
        listing::SHADOW_DAYS,
    );
    let thread = thread.with_context(|| format!("no owner thread {thread_id}"))?;
    ensure!(
        thread.kind == ThreadKind::Question,
        "thread {thread_id} is not a question"
    );
    let answer = match (&thread.state, &thread.answer) {
        (ThreadState::Answered, Some(answer)) if !answer.user.is_empty() => answer,
        _ => anyhow::bail!("thread {thread_id} has no owner answer"),
    };
    ensure!(
        answer.choice != Choice::Reject,
        "the owner rejected the question in thread {thread_id}"
    );
    let label = answer
        .option
        .as_deref()
        .or(match answer.choice {
            Choice::Accept => thread.suggested.as_deref(),
            _ => None,
        })
        .filter(|_| matches!(answer.choice, Choice::Accept | Choice::Option));
    let chosen = label
        .and_then(|label| thread.option(label))
        .map_or("", |option| option.line.as_str());
    ensure!(
        [answer.text.as_str(), answer.note.as_str(), chosen]
            .iter()
            .any(|text| names_rule(text, id)),
        "the owner's answer in thread {thread_id} does not name rule {id}"
    );
    Ok(())
}

/// The rule's ID as a whole word of `text`: `tidy` in "tidy and more" but not in "tidys".
fn names_rule(text: &str, id: &str) -> bool {
    text.to_ascii_lowercase()
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
        .any(|word| word == id)
}

async fn add(bus: &Bus, rule: &ScreenRule) -> anyhow::Result<()> {
    if let Some(entry) = bus.screen_rule_get(&rule.id).await? {
        ensure!(
            entry.rule == *rule,
            "screen rule {} already exists",
            rule.id
        );
        return record_decision(bus, &entry).await;
    }
    ensure!(
        rule.is_active(chrono::Utc::now()),
        "a new screen rule must expire in the future"
    );
    if owner::parse_issue(&rule.cites).is_none() {
        let decisions = owner::decisions_tail(bus, owner::DECISIONS_KEEP).await?;
        ensure!(
            decisions.iter().any(|line| line == &rule.cites),
            "cites must be repo#number or an exact line from decisions.log"
        );
    }
    change(bus, rule.clone(), 0, utc_now_stamp())
        .await
        .map(|_| ())
}

async fn retire(bus: &Bus, id: &str) -> anyhow::Result<ScreenRule> {
    check_rule_id(id)?;
    loop {
        let mut entry = bus
            .screen_rule_get(id)
            .await?
            .with_context(|| format!("no screen rule {id}"))?;
        if entry.decision_at.is_some() {
            record_decision(bus, &entry).await?;
            continue;
        }
        if entry.rule.retired_at.is_some() {
            return Ok(entry.rule);
        }
        let stamp = utc_now_stamp();
        entry.rule.retired_at = Some(stamp.clone());
        return change(bus, entry.rule, entry.revision, stamp).await;
    }
}

async fn act(bus: &Bus, id: &str, thread_id: &str) -> anyhow::Result<ScreenRule> {
    check_rule_id(id)?;
    check_thread_id(thread_id)?;
    loop {
        let mut entry = bus
            .screen_rule_get(id)
            .await?
            .with_context(|| format!("no screen rule {id}"))?;
        if entry.decision_at.is_some() {
            record_decision(bus, &entry).await?;
            continue;
        }
        if entry.rule.mode == ScreenMode::Act {
            ensure!(
                entry.rule.act_thread.as_deref() == Some(thread_id),
                "screen rule {id} already acts on thread {}; move it to shadow first",
                entry.rule.act_thread.as_deref().unwrap_or("?")
            );
            return Ok(entry.rule);
        }
        let counts = bus
            .screen_rule_counts()
            .await?
            .remove(id)
            .unwrap_or_default();
        let thread: Option<Thread> = bus.thread_get_by_key(thread_id).await?;
        check_act(
            &entry.rule,
            &counts,
            thread_id,
            thread.as_ref(),
            chrono::Utc::now(),
        )?;
        entry.rule.mode = ScreenMode::Act;
        entry.rule.act_thread = Some(thread_id.to_owned());
        entry.rule.shadow_reason = None;
        return change(bus, entry.rule, entry.revision, utc_now_stamp()).await;
    }
}

async fn shadow(bus: &Bus, id: &str, reason: &str) -> anyhow::Result<ScreenRule> {
    check_rule_id(id)?;
    loop {
        let mut entry = bus
            .screen_rule_get(id)
            .await?
            .with_context(|| format!("no screen rule {id}"))?;
        if entry.decision_at.is_some() {
            record_decision(bus, &entry).await?;
            continue;
        }
        if entry.rule.mode == ScreenMode::Shadow {
            return Ok(entry.rule);
        }
        entry.rule.mode = ScreenMode::Shadow;
        entry.rule.act_thread = None;
        entry.rule.shadow_reason = Some(reason.trim().to_owned());
        entry.rule.validate()?;
        return change(bus, entry.rule, entry.revision, utc_now_stamp()).await;
    }
}

async fn change(
    bus: &Bus,
    rule: ScreenRule,
    revision: u64,
    stamp: String,
) -> anyhow::Result<ScreenRule> {
    let revision = bus
        .screen_rule_update(&rule, revision, Some(&stamp))
        .await?;
    let entry = ScreenRuleEntry {
        rule,
        revision,
        decision_at: Some(stamp),
    };
    record_decision(bus, &entry).await?;
    Ok(entry.rule)
}

/// The decision-log word for the state a rule was written in, and its trailing detail.
/// The state alone says which change it was, so a resumed write logs the same line.
fn decision_words(rule: &ScreenRule) -> (&'static str, String) {
    match (&rule.retired_at, &rule.act_thread, &rule.shadow_reason) {
        (Some(_), _, _) => ("retire", String::new()),
        (None, Some(thread), _) => ("act", format!(" on owner thread {thread}")),
        (None, None, Some(reason)) => ("shadow", format!(": {reason}")),
        (None, None, None) => ("add", String::new()),
    }
}

async fn record_decision(bus: &Bus, entry: &ScreenRuleEntry) -> anyhow::Result<()> {
    let Some(stamp) = &entry.decision_at else {
        return Ok(());
    };
    let id = &entry.rule.id;
    let (action, detail) = decision_words(&entry.rule);
    let line = format!(
        "{stamp} screen rule {action} {id} (revision {}){detail}",
        entry.revision
    );
    owner::decision_once(bus, &line).await.with_context(|| {
        format!("recording screen rule {action} {id} in decisions.log; retry this command")
    })?;
    match bus
        .screen_rule_update(&entry.rule, entry.revision, None)
        .await
    {
        Ok(_) | Err(BusError::Conflict { .. }) => Ok(()),
        Err(e) => Err(e)
            .with_context(|| format!("finishing screen rule {action} {id}; retry this command")),
    }
}

#[cfg(test)]
mod tests {
    use chrono::{DateTime, Duration, Utc};
    use hgl_ai_owner::{Answer, QOption};
    use hgl_ai_proto::parse_stamp;

    use super::*;

    fn now() -> DateTime<Utc> {
        parse_stamp("20261220T000000Z").unwrap()
    }

    fn rule(id: &str) -> ScreenRule {
        serde_json::from_value(serde_json::json!({
            "id": id, "kinds": ["note"], "roles": ["implementor"],
            "when": "The note reports routine progress.", "action": "close",
            "cites": "hgl-ai#1751", "expires": "20300101T000000Z"
        }))
        .unwrap()
    }

    fn record(shadow: u64, days: i64) -> RuleCounts {
        RuleCounts {
            decisions: shadow,
            shadow,
            first_shadow: Some(now() - Duration::days(days)),
        }
    }

    fn answer(choice: Choice, option: Option<&str>, text: &str) -> Answer {
        Answer {
            choice,
            option: option.map(str::to_owned),
            text: text.into(),
            note: String::new(),
            user: "github:owner".into(),
            handle: Some("HPH".into()),
            at: "20261219T100000Z".into(),
        }
    }

    fn thread(state: ThreadState, answer: Option<Answer>) -> Thread {
        Thread {
            id: "q-1234abcd".into(),
            kind: ThreadKind::Question,
            title: "Which rules may act?".into(),
            issue: Some("hgl-ai#1751".into()),
            priority: None,
            state,
            seat: "controller".into(),
            created_at: "20261219T090000Z".into(),
            updated_at: "20261219T100000Z".into(),
            context: String::new(),
            question: "Which rules may act?".into(),
            options: vec![
                QOption {
                    label: "a".into(),
                    line: "Tidy and others only".into(),
                },
                QOption {
                    label: "b".into(),
                    line: "None yet".into(),
                },
            ],
            suggested: Some("a".into()),
            answer,
            messages: Vec::new(),
            seq: 1,
            older: 0,
            cut: false,
        }
    }

    fn refused(rule: &ScreenRule, counts: &RuleCounts, thread: Option<&Thread>) -> String {
        check_act(rule, counts, "q-1234abcd", thread, now())
            .unwrap_err()
            .to_string()
    }

    #[test]
    fn act_needs_the_shadow_record_and_an_owner_answer_that_names_the_rule() {
        let rule = rule("tidy");
        let good = thread(
            ThreadState::Answered,
            Some(answer(Choice::Option, Some("a"), "")),
        );
        let enough = record(200, 1);
        check_act(&rule, &enough, "q-1234abcd", Some(&good), now()).unwrap();
        // The option the owner took names the rule; so does an accept of the suggested one.
        let accepted = thread(
            ThreadState::Answered,
            Some(answer(Choice::Accept, Some("a"), "")),
        );
        check_act(&rule, &enough, "q-1234abcd", Some(&accepted), now()).unwrap();
        let by_text = thread(
            ThreadState::Answered,
            Some(answer(Choice::Other, None, "Only Tidy, and more later")),
        );
        check_act(&rule, &enough, "q-1234abcd", Some(&by_text), now()).unwrap();

        // No thread, an unanswered thread, a withdrawn thread, a rejection.
        assert!(refused(&rule, &enough, None).contains("no owner thread"));
        let open = thread(ThreadState::Open, None);
        assert!(refused(&rule, &enough, Some(&open)).contains("no owner answer"));
        let withdrawn = thread(ThreadState::Withdrawn, None);
        assert!(refused(&rule, &enough, Some(&withdrawn)).contains("no owner answer"));
        let rejected = thread(
            ThreadState::Answered,
            Some(answer(Choice::Reject, None, "tidy")),
        );
        assert!(refused(&rule, &enough, Some(&rejected)).contains("rejected"));
        let mut conversation = good.clone();
        conversation.kind = ThreadKind::Conversation;
        assert!(refused(&rule, &enough, Some(&conversation)).contains("not a question"));

        // An answer that does not name the rule: another rule, the other option, a
        // longer id, an accept whose suggested option names others.
        for other in ["other", "tidys", "tidyx"] {
            let t = thread(
                ThreadState::Answered,
                Some(answer(Choice::Other, None, other)),
            );
            assert!(
                refused(&rule, &enough, Some(&t)).contains("does not name"),
                "{other}"
            );
        }
        let none = thread(
            ThreadState::Answered,
            Some(answer(Choice::Option, Some("b"), "")),
        );
        assert!(refused(&rule, &enough, Some(&none)).contains("does not name"));
        // Words in the question or the unchosen options are not the owner's answer.
        let mut asked = none.clone();
        asked.question = "May tidy act?".into();
        assert!(refused(&rule, &enough, Some(&asked)).contains("does not name"));
        // An answer without a signed-in user is not the owner's.
        let mut anonymous = good.clone();
        anonymous.answer.as_mut().unwrap().user.clear();
        assert!(refused(&rule, &enough, Some(&anonymous)).contains("no owner answer"));
    }

    #[test]
    fn act_is_refused_for_a_short_shadow_record() {
        let rule = rule("tidy");
        let good = thread(
            ThreadState::Answered,
            Some(answer(Choice::Option, Some("a"), "")),
        );
        for short in [
            RuleCounts::default(),
            record(199, 6),
            // Old but empty: a week without a decision is no record.
            RuleCounts {
                decisions: 0,
                shadow: 0,
                first_shadow: Some(now() - Duration::days(30)),
            },
            // Many decisions, all in act.
            RuleCounts {
                decisions: 900,
                shadow: 0,
                first_shadow: None,
            },
        ] {
            assert!(
                refused(&rule, &short, Some(&good)).contains("no shadow record"),
                "{short:?}"
            );
        }
        // 7 days with at least one decision is enough; so are 200 on the first day.
        check_act(&rule, &record(1, 7), "q-1234abcd", Some(&good), now()).unwrap();
        check_act(&rule, &record(200, 0), "q-1234abcd", Some(&good), now()).unwrap();
    }

    #[test]
    fn act_is_refused_for_a_retired_or_expired_rule() {
        let good = thread(
            ThreadState::Answered,
            Some(answer(Choice::Option, Some("a"), "")),
        );
        let enough = record(200, 1);
        let mut retired = rule("tidy");
        retired.retired_at = Some("20261201T000000Z".into());
        assert!(refused(&retired, &enough, Some(&good)).contains("retired"));
        let mut expired = rule("tidy");
        expired.expires = "20261201T000000Z".into();
        assert!(refused(&expired, &enough, Some(&good)).contains("expired"));
    }

    #[test]
    fn decision_lines_name_the_change_from_the_state_written() {
        let plain = rule("tidy");
        assert_eq!(decision_words(&plain), ("add", String::new()));
        let mut acting = plain.clone();
        acting.mode = ScreenMode::Act;
        acting.act_thread = Some("q-1234abcd".into());
        acting.validate().unwrap();
        assert_eq!(
            decision_words(&acting),
            ("act", " on owner thread q-1234abcd".into())
        );
        let mut back = plain.clone();
        back.shadow_reason = Some("two misroutes".into());
        back.validate().unwrap();
        assert_eq!(decision_words(&back), ("shadow", ": two misroutes".into()));
        acting.retired_at = Some("20261220T000000Z".into());
        assert_eq!(decision_words(&acting).0, "retire");
    }
}
