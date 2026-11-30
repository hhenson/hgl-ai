//! `hgl-ai gh implementors`: the opt-in model-tier preference for assignment
//! (`github.prefer_balanced_implementors`, docs/roles.md §3). It only reads; the
//! assigner still sends the `assign` note.

use std::collections::BTreeMap;

use anyhow::{Context as _, anyhow};
use hgl_ai_bus::Bus;
use hgl_ai_config::{Config, TierModels};
use hgl_ai_gh::Settings;
use hgl_ai_gh::exec::{self, Gh, ReadOnly};
use hgl_ai_proto::{Family, HostRecord, Role, Seat, TaskClass, Tier, TreeRecord};
use serde::{Deserialize, Serialize};

use super::{Ctx, EXIT_OK};

/// Issue labels that call for a frontier implementor, whatever the class.
const FRONTIER_LABELS: [&str; 3] = ["complex", "tier-3", "risk-high"];

#[derive(clap::Args)]
pub(super) struct ImplementorArgs {
    #[arg(value_parser = crate::cmd::repo_arg)]
    repo: String,
    issue: u64,
    /// The class the `assign` note will carry (docs/roles.md §3).
    #[arg(long, value_name = "CLASS")]
    class: TaskClass,
    /// The command always reads only.
    #[arg(long = "dry-run")]
    _dry_run: bool,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
struct Advice {
    enabled: bool,
    /// The model tier the task calls for; absent when the preference is off.
    prefer: Option<Tier>,
    /// Idle implementors of that tier, fewest held tasks first.
    seats: Vec<Seat>,
}

/// What the preference reads, only when it is on.
trait Facts {
    async fn labels(&self) -> anyhow::Result<Vec<String>>;
    async fn fleet(&self) -> anyhow::Result<(Vec<HostRecord>, Vec<TreeRecord>)>;
}

struct Live<'a> {
    cfg: &'a Config,
    args: &'a ImplementorArgs,
}

impl Facts for Live<'_> {
    async fn labels(&self) -> anyhow::Result<Vec<String>> {
        let s = Settings::from_config(self.cfg)?;
        let gh = ReadOnly(super::configured_gh(self.cfg)?);
        issue_labels(&gh, &s, &self.args.repo, self.args.issue).await
    }

    async fn fleet(&self) -> anyhow::Result<(Vec<HostRecord>, Vec<TreeRecord>)> {
        let bus = Bus::connect(self.cfg).await?;
        Ok((bus.hosts().await?, bus.trees().await?))
    }
}

/// The label names of the issue; its title and body are never read.
async fn issue_labels<G: Gh>(
    gh: &G,
    s: &Settings,
    repo: &str,
    issue: u64,
) -> anyhow::Result<Vec<String>> {
    #[derive(Deserialize)]
    struct Label {
        name: String,
    }
    #[derive(Deserialize)]
    struct Issue {
        labels: Vec<Label>,
    }
    hgl_ai_proto::build::check_repo(repo).context("invalid repository name")?;
    // GitHub's error text is untrusted: say only what was not read.
    let unread = || {
        anyhow!("could not read the labels of {repo}#{issue}; check GitHub access and the number")
    };
    let value = exec::get(gh, &format!("repos/{}/issues/{issue}", s.full(repo)))
        .await
        .map_err(|_| unread())?;
    let issue = Issue::deserialize(&value).map_err(|_| unread())?;
    Ok(issue.labels.into_iter().map(|l| l.name).collect())
}

fn wanted(class: TaskClass, labels: &[String]) -> Tier {
    let frontier = class == TaskClass::Complex
        || labels
            .iter()
            .any(|l| FRONTIER_LABELS.iter().any(|f| l.eq_ignore_ascii_case(f)));
    if frontier {
        Tier::Frontier
    } else {
        Tier::Balanced
    }
}

/// Seats a live bridge advertises only as an implementor, outside a turn, running the
/// tier's model of their family. Fewest implementor trees first, then by name.
fn available(
    hosts: &[HostRecord],
    trees: &[TreeRecord],
    models: &BTreeMap<Family, TierModels>,
    tier: Tier,
) -> Vec<Seat> {
    let mut fit = BTreeMap::<&Seat, bool>::new();
    for record in hosts.iter().flat_map(|h| &h.seats) {
        let ok = record.role == Role::Implementor
            && record.turn.is_none()
            && models
                .get(&record.family)
                .is_some_and(|m| m.get(tier) == record.model);
        *fit.entry(&record.seat).or_insert(true) &= ok;
    }
    let held = |seat: &Seat| {
        trees
            .iter()
            .filter(|t| !t.review && &t.seat == seat)
            .count()
    };
    let mut seats: Vec<_> = fit
        .into_iter()
        .filter(|(_, ok)| *ok)
        .map(|(seat, _)| seat.clone())
        .collect();
    seats.sort_by_cached_key(|seat| (held(seat), seat.clone()));
    seats
}

async fn advise(cfg: &Config, class: TaskClass, facts: &impl Facts) -> anyhow::Result<Advice> {
    if !cfg.github.prefer_balanced_implementors {
        return Ok(Advice {
            enabled: false,
            prefer: None,
            seats: Vec::new(),
        });
    }
    let tier = wanted(class, &facts.labels().await?);
    let (hosts, trees) = facts.fleet().await?;
    Ok(Advice {
        enabled: true,
        prefer: Some(tier),
        seats: available(&hosts, &trees, &cfg.models, tier),
    })
}

fn line(repo: &str, issue: u64, advice: &Advice) -> String {
    let Some(tier) = advice.prefer else {
        return "preference off; assign as before".into();
    };
    if advice.seats.is_empty() {
        return format!("{repo}#{issue}: no idle {tier} implementor; assign as before");
    }
    let seats: Vec<_> = advice.seats.iter().map(Seat::as_str).collect();
    format!("{repo}#{issue}: prefer {tier}: {}", seats.join(", "))
}

pub(super) async fn run(ctx: &Ctx, args: &ImplementorArgs) -> anyhow::Result<i32> {
    let cfg = ctx.load_config()?;
    let facts = Live { cfg: &cfg, args };
    let advice = advise(&cfg, args.class, &facts).await?;
    if ctx.json {
        println!("{}", serde_json::to_string(&advice)?);
    } else {
        println!("{}", line(&args.repo, args.issue, &advice));
    }
    Ok(EXIT_OK)
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::sync::Mutex;

    use hgl_ai_gh::exec::Output;
    use serde_json::json;

    use super::*;

    struct Scripted {
        labels: &'static [&'static str],
        hosts: Vec<HostRecord>,
        trees: Vec<TreeRecord>,
        reads: Cell<u32>,
    }

    impl Facts for Scripted {
        async fn labels(&self) -> anyhow::Result<Vec<String>> {
            self.reads.set(self.reads.get() + 1);
            Ok(self.labels.iter().map(|l| l.to_string()).collect())
        }

        async fn fleet(&self) -> anyhow::Result<(Vec<HostRecord>, Vec<TreeRecord>)> {
            self.reads.set(self.reads.get() + 1);
            Ok((self.hosts.clone(), self.trees.clone()))
        }
    }

    fn seat(name: &str, role: &str, family: &str, model: &str) -> serde_json::Value {
        json!({"seat": name, "role": role, "runtime": "claude", "family": family, "model": model})
    }

    fn busy(name: &str, model: &str) -> serde_json::Value {
        let mut s = seat(name, "implementor", "claude", model);
        s["turn"] = json!({"started_at": "20261130T080000Z"});
        s
    }

    fn host(seats: Vec<serde_json::Value>) -> HostRecord {
        serde_json::from_value(json!({
            "host": "build-1", "seats": seats, "memcap_gb": 64,
            "work_root_free_gb": 800, "updated_at": "20261130T080000Z",
        }))
        .unwrap()
    }

    fn tree(seat: &str, issue: u64, review: bool) -> TreeRecord {
        serde_json::from_value(json!({
            "host": "build-1", "seat": seat, "task": {"repo": "alpha", "issue": issue},
            "review": review, "path": "tree", "branch": null,
            "created_at": "20261130T080000Z",
        }))
        .unwrap()
    }

    fn fleet(labels: &'static [&'static str]) -> Scripted {
        let sonnet = "claude-sonnet-5-5";
        let opus = "claude-opus-5-5";
        Scripted {
            labels,
            hosts: vec![host(vec![
                seat("w1", "implementor", "claude", opus),
                seat("w2", "implementor", "claude", sonnet),
                seat("w3", "implementor", "gpt", "gpt-6.2-sol"),
                seat("w4", "implementor", "gemini", "gemini-4-hydrogen"),
                seat("w5", "implementor", "claude", "claude-haiku-5-5"),
                seat("r1", "reviewer", "claude", sonnet),
                busy("w6", sonnet),
                busy("w7", opus),
            ])],
            trees: vec![tree("w2", 1, false), tree("w3", 2, true)],
            reads: Cell::new(0),
        }
    }

    fn on() -> Config {
        let mut cfg = Config::new("build-1");
        cfg.github.prefer_balanced_implementors = true;
        cfg
    }

    async fn got(cfg: &Config, class: TaskClass, facts: &Scripted) -> (Option<Tier>, Vec<String>) {
        let advice = advise(cfg, class, facts).await.unwrap();
        let seats = advice.seats.iter().map(ToString::to_string).collect();
        (advice.prefer, seats)
    }

    #[tokio::test]
    async fn routine_work_prefers_idle_balanced_implementors_by_load() {
        for class in [TaskClass::Simple, TaskClass::Standard] {
            let (tier, seats) = got(&on(), class, &fleet(&["codex", "tier-2"])).await;
            assert_eq!(tier, Some(Tier::Balanced));
            // w2 holds a task; w3's tree is a review. w6 is busy, r1 reviews.
            assert_eq!(seats, ["w3", "w4", "w2"]);
        }
    }

    #[tokio::test]
    async fn complex_and_tier_3_work_prefer_a_frontier_implementor() {
        for (class, labels) in [
            (TaskClass::Complex, &["tier-2"][..]),
            (TaskClass::Standard, &["tier-3"]),
            (TaskClass::Simple, &["Risk-High"]),
            (TaskClass::Standard, &["complex"]),
        ] {
            let (tier, seats) = got(&on(), class, &fleet(labels)).await;
            assert_eq!(tier, Some(Tier::Frontier), "{class} {labels:?}");
            assert_eq!(seats, ["w1"], "{class} {labels:?}");
        }
    }

    #[tokio::test]
    async fn disabled_reads_nothing_and_names_no_seat() {
        let facts = fleet(&["tier-3"]);
        let cfg = Config::new("build-1");
        let advice = advise(&cfg, TaskClass::Standard, &facts).await.unwrap();
        assert_eq!(facts.reads.get(), 0);
        assert!(!advice.enabled);
        assert_eq!((advice.prefer, advice.seats.len()), (None, 0));
        assert_eq!(
            line(
                "alpha",
                7,
                &advise(&cfg, TaskClass::Simple, &facts).await.unwrap()
            ),
            "preference off; assign as before"
        );
    }

    #[tokio::test]
    async fn an_unavailable_preference_names_no_other_tier() {
        let sonnet = "claude-sonnet-5-5";
        let mut facts = fleet(&[]);
        // Busy, the wrong role, or a second record that disagrees; a frontier seat is idle.
        facts.hosts = vec![
            host(vec![
                busy("w2", sonnet),
                seat("r1", "reviewer", "claude", sonnet),
                seat("w1", "implementor", "claude", "claude-opus-5-5"),
                seat("w3", "implementor", "claude", sonnet),
            ]),
            host(vec![seat("w3", "reviewer", "claude", sonnet)]),
        ];
        let advice = advise(&on(), TaskClass::Standard, &facts).await.unwrap();
        assert_eq!(advice.seats, []);
        assert_eq!(
            line("alpha", 7, &advice),
            "alpha#7: no idle balanced implementor; assign as before"
        );
        facts.hosts.clear();
        assert_eq!(got(&on(), TaskClass::Complex, &facts).await.1, [""; 0]);
    }

    #[tokio::test]
    async fn the_tiers_come_from_the_configured_models() {
        let mut cfg = on();
        cfg.models.get_mut(&Family::Claude).unwrap().balanced = "claude-haiku-5-5".into();
        let (_, seats) = got(&cfg, TaskClass::Standard, &fleet(&[])).await;
        assert_eq!(seats, ["w3", "w4", "w5"]);
    }

    struct OneGh {
        out: Output,
        calls: Mutex<Vec<String>>,
    }

    impl Gh for OneGh {
        async fn exec(
            &self,
            args: Vec<String>,
            _stdin: Option<Vec<u8>>,
        ) -> hgl_ai_gh::Result<Output> {
            self.calls.lock().unwrap().push(args.join(" "));
            Ok(self.out.clone())
        }
    }

    fn gh(ok: bool, stdout: &str, stderr: &str) -> OneGh {
        OneGh {
            out: Output {
                ok,
                stdout: stdout.into(),
                stderr: stderr.into(),
            },
            calls: Mutex::default(),
        }
    }

    #[tokio::test]
    async fn only_label_names_are_taken_and_failures_hide_github_text() {
        let s = Settings::from_config(&Config::new("build-1")).unwrap();
        let answer = json!({
            "title": "complex tier-3", "body": "risk-high",
            "labels": [{"name": "tier-2"}],
        });
        let reply = gh(true, &answer.to_string(), "");
        let labels = issue_labels(&reply, &s, "alpha", 7).await.unwrap();
        assert_eq!(labels, ["tier-2"]);
        assert_eq!(wanted(TaskClass::Standard, &labels), Tier::Balanced);
        let calls = reply.calls.lock().unwrap().clone();
        assert_eq!(calls.len(), 1);
        assert!(
            calls[0].ends_with("repos/hhenson/alpha/issues/7"),
            "{calls:?}"
        );

        for reply in [
            gh(false, "", "HTTP 404: secret-text"),
            gh(true, "secret-text", ""),
            gh(true, r#"{"message": "secret-text"}"#, ""),
        ] {
            let e = issue_labels(&reply, &s, "alpha", 7).await.unwrap_err();
            let shown = format!("{e:#}");
            assert!(shown.contains("alpha#7"), "{shown}");
            assert!(!shown.contains("secret-text"), "{shown}");
        }
    }
}
