//! A hook before the receiver that holds a push of the lander until the test lets it
//! go, and what a run does with it: something is stored in the hub meanwhile, and the
//! receiver refuses the landing.
use crate::{
    document,
    forge::{Forge, MAIN, MARK},
    forge_ref, ok, put, quoted, stated,
    tasks::{Farm, Task},
};
use hgl_ai_kit::{Draft, Hub};
use serde_json::{Value, json};
use std::path::Path;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::unix::pipe,
    process::Command,
};

pub const TURN: &str = "evt.bridge.turn";
/// While there, the next push of `main` is held. The hook removes it.
const LANDING: &str = "hold-landing";
/// The same for the next push of the mark without `main`. After a landing's push the
/// lander sends one, a fence, before it counts the attempt or tries again.
const SETTLING: &str = "hold-settling";

pub struct Barrier<'a> {
    root: &'a Path,
    /// The end that lets a held push go.
    open: pipe::Sender,
}

impl<'a> Barrier<'a> {
    pub async fn install(root: &'a Path, forge: &Forge) -> Self {
        ok(Command::new("mkfifo")
            .arg(root.join("held"))
            .arg(root.join("open")))
        .await;
        let [landing, settling, held, open] =
            [LANDING, SETTLING, "held", "open"].map(|name| quoted(&root.join(name)));
        let hook = format!(
            "#!/bin/sh\ncase $(cat) in\n\
             *{MAIN}*) rmdir {landing} 2>/dev/null || exit 0 ;;\n\
             *{MARK}*) rmdir {settling} 2>/dev/null || exit 0 ;;\n\
             *) exit 0 ;;\nesac\n\
             echo held > {held}\nread x < {open}\n"
        );
        put(
            &forge.bare().join("hooks/pre-receive.d/barrier"),
            &hook,
            0o755,
        );
        // Open for reading too, and held to the end: neither the open nor a write waits
        // for the hook, which can end before it reads.
        let mut open = pipe::OpenOptions::new();
        let open = open
            .read_write(true)
            .open_sender(root.join("open"))
            .unwrap();
        Self { root, open }
    }

    /// Until the hook holds a push.
    async fn held(&self) {
        let held = pipe::OpenOptions::new().open_receiver(self.root.join("held"));
        let mut said = [0; 5];
        held.unwrap().read_exact(&mut said).await.unwrap();
        assert_eq!(&said, b"held\n");
    }

    pub async fn open(&mut self) {
        self.open.write_all(b"go\n").await.unwrap();
    }

    /// Ask to land the task, and hold its push: the lander has read everything. An event
    /// comes first. It returns the mark from before the push.
    pub async fn ask(&self, farm: &mut Farm<'_>, task: &Task) -> String {
        std::fs::create_dir(self.root.join(LANDING)).unwrap();
        farm.ask(task).await;
        tokio::select! {
            () = self.held() => {}
            m = farm.events.until("never", |_| false) => panic!("{}", m.body),
        }
        assert_eq!(forge_ref(farm.forge, MAIN).await.as_ref(), Some(&task.main));
        let fence = forge_ref(farm.forge, MARK).await;
        fence.expect("the lander's fence passed the receiver")
    }

    /// Let the held push of this task go. Once it is answered, and before the lander
    /// pushes anything more, both refs are where they were. It takes no event.
    pub async fn refused(&mut self, forge: &Forge, task: &Task, fence: &str) {
        std::fs::create_dir(self.root.join(SETTLING)).unwrap();
        self.open().await;
        self.held().await;
        assert_eq!(forge_ref(forge, MAIN).await.as_ref(), Some(&task.main));
        assert_eq!(forge_ref(forge, MARK).await.as_deref(), Some(fence));
        self.open().await;
    }
}

/// A task that landed on the attempt after a refused one.
pub struct Retried {
    /// The place of the turn that the first attempt was refused for.
    pub late: u64,
    pub merge: String,
    /// The mark of the attempt that landed.
    pub mark: Value,
}

/// Land a task where `turn` is stored between the lander's last read and the receiver's
/// check. The first attempt moves neither ref and is counted by the place of the turn.
/// The next one lands. `before`: how many attempts are counted already.
pub async fn retried(
    barrier: &mut Barrier<'_>,
    farm: &mut Farm<'_>,
    task: &Task,
    turn: Draft,
    before: usize,
) -> Retried {
    let fence = barrier.ask(farm, task).await;
    let late = farm.bridge.publish(turn).await.unwrap().place.seq;
    barrier.refused(farm.forge, task, &fence).await;
    let merge = farm.landed(task).await;
    farm.closed(task, &merge).await;

    let attempts = counted(farm, before + 2).await;
    let (refused, taken) = (&attempts[before], &attempts[before + 1]);
    let passed = &refused["outcome"]["hub"];
    assert_eq!(passed["subject"], TURN, "{refused}");
    assert_eq!(
        (&passed["stream"], &passed["found"]),
        (&json!("EVT"), &json!(late))
    );
    assert!(passed["after"].as_u64().unwrap() < late);
    assert_eq!(taken["outcome"], "landed");

    // The attempt that landed is a mark of the forge, after the fence. The refused one
    // is not.
    assert_eq!(mark_of(farm, &fence, refused).await, None);
    let mark = mark_of(farm, &fence, taken).await;
    let mark = mark.expect("the mark of the landing");
    Retried { late, merge, mark }
}

/// What became of the attempts so far, which are this many.
pub async fn counted(farm: &Farm<'_>, many: usize) -> Vec<Value> {
    let rows = |v: &Value| v["counted"].as_array().cloned().unwrap_or_default();
    let enough = |v: &Value| rows(v).len() >= many;
    let doc = document(&farm.state, "doc.lander.dispatch.demo", enough).await;
    let counted = rows(&doc.value);
    assert_eq!(counted.len(), many, "{counted:?}");
    counted
}

/// The mark that states this attempt, if the forge took it after `fence`.
pub async fn mark_of(farm: &Farm<'_>, fence: &str, attempt: &Value) -> Option<Value> {
    let marks = stated(farm.forge, fence).await;
    marks.into_iter().find(|m| m["nonce"] == attempt["nonce"])
}
