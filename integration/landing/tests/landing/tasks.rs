//! A task from its issue to its landing. The programs run before the first one
//! starts, and nothing here writes a settings file or starts a program.
use crate::{
    Events, document,
    forge::{Forge, MAIN},
    forge_ref, ok, peers,
    scoped::Marks,
};
use hgl_ai_kit::{About, Answer, Draft, Hub, Message, Reply, State, hub::nats::NatsHub};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::{io::AsyncReadExt, net::unix::pipe, process::Command};

pub const REPO: &str = "repos/owner/demo";
/// How the adaptor's comment with a review's receipt begins.
const RECEIPT: &str = "Review receipt:";

pub struct Farm<'a> {
    pub forge: &'a Forge,
    /// What the lander writes, by its settings.
    pub marks: Marks,
    /// Each commit that the second host's `main` moves to, on a line.
    pub second: pipe::Receiver,
    pub events: Events,
    /// It reads the documents.
    pub state: NatsHub,
    pub bridge: NatsHub,
    pub coordinator: NatsHub,
}

pub struct Task {
    pub unit: &'static str,
    /// The main branch that it starts from.
    pub main: String,
    pub head: String,
    pub tree: String,
    pub about: About,
}

/// The number of the repository's label with this name.
async fn label(forge: &Forge, name: &str) -> Value {
    let labels = forge
        .api("owner", "GET", &format!("{REPO}/labels"), Value::Null)
        .await;
    let mut labels = labels.as_array().unwrap().iter();
    let found = labels.find(|label| label["name"] == name);
    found.unwrap_or_else(|| panic!("no label {name}"))["id"].clone()
}

impl Farm<'_> {
    /// A new issue of this unit, its branch, which adds one file, and its worker's
    /// binding. Then the worker's Ready, and the pull request that it opens.
    pub async fn start(&mut self, unit: &'static str, file: &str) -> Task {
        let mut labels = Vec::new();
        for name in [
            &format!("unit:{unit}"),
            "complexity:complex",
            "risk:ordinary",
        ] {
            labels.push(label(self.forge, name).await);
        }
        let issue = json!({"title": format!("Add {file}"), "body": "The task.", "labels": labels});
        let issues = format!("{REPO}/issues");
        let issue = self.forge.api("owner", "POST", &issues, issue).await;
        let number = issue["number"].as_u64().unwrap();
        let seen = |m: &Message| {
            let about = m.env.about.as_ref();
            m.env.kind == "evt.forge.issue" && about.and_then(|a| a.issue) == Some(number)
        };
        self.events.until("the adaptor has the issue", seen).await;

        let main = forge_ref(self.forge, MAIN).await.unwrap();
        self.forge.fetch("writer", MAIN).await;
        let path = format!("units/{unit}/{file}");
        let head = self
            .forge
            .commit("writer", Some(&main), &[(&path, "new\n")])
            .await;
        let tree = self.forge.tree(&head).await;
        let branch = format!("tasks/demo-{number}");
        self.forge
            .push("writer", &head, &format!("refs/heads/{branch}"))
            .await;
        self.forge.recorded().await;

        let mut about = About {
            repo: Some("demo".into()),
            issue: Some(number),
            head: Some(head.clone()),
            ..Default::default()
        };
        // The coordinator's bind has the bridge write this before the first turn.
        let (key, binding) = peers::binding(&about);
        self.bridge.doc_create(&key, binding).await.unwrap();
        self.bridge
            .publish(peers::ready(&about, &branch))
            .await
            .unwrap();
        let opened = |m: &Message| m.body["kind"] == "pull-request-opened";
        let opened = self.events.until("the pull request is open", opened).await;
        let opened = opened.env.about.unwrap();
        assert_eq!(opened.head.as_ref(), Some(&head));
        about.pr = opened.pr;
        let pr = about.pr.unwrap();
        let pull = format!("{REPO}/pulls/{pr}");
        let pull = self.forge.api("owner", "GET", &pull, Value::Null).await;
        assert_eq!(pull["head"]["ref"], *branch);

        // The tier. The adaptor sets it on the coordinator's decision (hgl-ai#3382); no
        // coordinator runs here, so the test does. The webhook tells the adaptor.
        let tier = json!({"labels": [label(self.forge, "tier-2").await]});
        let path = format!("{REPO}/issues/{pr}/labels");
        self.forge.api("owner", "POST", &path, tier).await;
        let has_tier = |m: &Message| {
            let names = m.body["names"].as_array();
            m.env.kind == "evt.forge.pr"
                && m.env.about.as_ref().and_then(|a| a.pr) == Some(pr)
                && names.is_some_and(|n| n.contains(&json!("tier-2")))
        };
        self.events.until("the tier is known", has_tier).await;
        Task {
            unit,
            main,
            head,
            tree,
            about,
        }
    }

    /// The task's evidence, and the coordinator's ask to land it. The review's
    /// receipt is on the pull request before the ask, so it is there also while
    /// the adaptor is away.
    pub async fn ask(&mut self, task: &Task) {
        // Evidence counts only once the receiver has named the visit.
        let pr = task.about.pr.unwrap().to_string();
        document(&self.state, "doc.lander.visits.demo", |v| {
            v["seen"][&pr].is_object()
        })
        .await;
        for said in [
            peers::turn(&task.about, &task.main),
            peers::review(&task.about, &task.main),
        ] {
            self.bridge.publish(said).await.unwrap();
        }
        let number = task.about.pr;
        let shown = |m: &Message| {
            let text = m.body["body"].as_str();
            m.env.kind == "evt.forge.comment"
                && m.body["number"].as_u64() == number
                && text.is_some_and(|text| text.starts_with(RECEIPT))
        };
        let what = "the receipt is on the pull request";
        self.events.until(what, shown).await;
        let ask = Draft::new("req.lander.land", json!({})).about(task.about.clone());
        let until = self.coordinator.clock().now() + Duration::from_secs(300);
        let Answer::Reply(reply) = self.coordinator.request(ask, until).await.unwrap() else {
            panic!("the lander gave no answer");
        };
        let (_, reply) = Reply::of(&reply.body).unwrap();
        assert_eq!(reply.state, State::Accepted, "{reply:?}");
    }

    /// The task lands by the gate of its own unit, or of the repository: one merge of the judged head
    /// onto the judged main, on both hosts. It returns the merge.
    pub async fn landed(&mut self, task: &Task) -> String {
        let landed = |m: &Message| m.env.kind == "evt.lander.landed";
        let landed = self.events.until("landed", landed).await;
        assert_eq!(landed.env.about.unwrap().pr, task.about.pr);
        assert_eq!(landed.body["units"], self.marks.deployed(task.unit));
        let merge = landed.body["merge"]["merge_commit"].as_str().unwrap();
        let judged = self.marks.judged(&task.head, merge);
        assert_eq!(self.events.gated(judged), [self.marks.target(task.unit)]);

        assert_eq!(landed.body["merge"]["previous_main"], *task.main);
        assert_eq!(forge_ref(self.forge, MAIN).await.as_deref(), Some(merge));
        let git = async |bare, args: &[&str]| {
            let mut git = Command::new("git");
            ok(git.arg("--git-dir").arg(bare).args(args)).await
        };
        let show = ["show", "--no-patch", "--format=%P %T", merge];
        let judged = format!("{} {} {}", task.main, task.head, task.tree);
        assert_eq!(git(self.forge.bare(), &show).await, judged);
        // The second host gets it after the landing is stated (hgl-ai#4511).
        let mut moved = [0; 41];
        self.second.read_exact(&mut moved).await.unwrap();
        assert_eq!(moved, *format!("{merge}\n").as_bytes());
        assert_eq!(git(self.forge.second(), &["rev-parse", MAIN]).await, merge);
        merge.to_owned()
    }

    /// The adaptor closes the pull request and the issue. The pull request has two
    /// comments: the review's receipt, and one with the landed commit. The hub is
    /// told of both closings, and never that the issue is open.
    pub async fn closed(&mut self, task: &Task, merge: &str) {
        let (issue, pr) = (task.about.issue.unwrap(), task.about.pr.unwrap());
        let mut left = vec!["issue-closed", "pull-request-closed"];
        while !left.is_empty() {
            let one_of = |m: &Message| {
                let about = m.env.about.as_ref();
                let own = about.is_some_and(|a| a.issue == Some(issue) || a.pr == Some(pr));
                own && m.body["kind"].as_str().is_some_and(|kind| {
                    assert_ne!(kind, "issue-opened", "the landed task is reported as open");
                    left.contains(&kind)
                })
            };
            let m = self.events.until("closed on the forge", one_of).await;
            left.retain(|kind| m.body["kind"] != *kind);
        }
        for path in [format!("issues/{issue}"), format!("pulls/{pr}")] {
            let path = format!("{REPO}/{path}");
            let row = self.forge.api("owner", "GET", &path, Value::Null).await;
            assert_eq!(row["state"], "closed", "{path}");
        }
        let path = format!("{REPO}/issues/{pr}/comments");
        let rows = self.forge.api("owner", "GET", &path, Value::Null).await;
        let rows = rows.as_array().unwrap();
        assert_eq!(rows.len(), 2, "{rows:?}");
        let [receipt, landed] = [0, 1].map(|n| rows[n]["body"].as_str().unwrap());
        let of_head = format!("{RECEIPT} **clean** for head {}", task.head);
        assert!(receipt.starts_with(&of_head), "{receipt}");
        assert!(
            landed.contains(merge) && landed.contains(&task.head),
            "{landed}"
        );
    }
}
