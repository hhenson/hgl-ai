//! `close_issue` of version 3 (hgl-ai#4550): the reason first, then the close.
use super::*;

const BOTH: [&str; 2] = ["POST issues/12/comments", "PATCH issues/12"];

fn close(key: &str) -> Value {
    json!({"op":"close_issue","key":key,"repo":"demo","number":12,"comment":"A duplicate of demo#13."})
}

impl Rig {
    fn v3(&self, id: &str, body: &Value) -> Message {
        let mut msg = self.message(id, "bridge.host-a", body);
        msg.env.v = 3;
        msg.env.role = Some("triage".into());
        msg
    }

    fn closed(&self, id: &str, body: &Value) -> bool {
        let reply = self.end(self.begin(self.v3(id, body)));
        is_closed(&reply)
    }

    fn not_closed(&self, id: &str, body: &Value) -> String {
        let reply = self.end(self.begin(self.v3(id, body)));
        assert_eq!(reply.state, State::Refused, "{reply:?}");
        reply.reason.unwrap()
    }

    /// Somebody else does this to issue 12.
    fn set_state(&self, state: &str) {
        self.board(|b| b.issues.get_mut(&12).unwrap()["state"] = json!(state));
    }

    fn state(&self) -> Value {
        self.board(|b| b.issues[&12]["state"].clone())
    }

    fn restart_with_new_writer(&mut self) {
        self.board(|b| b.writer = 8);
        self.restart();
        Arc::get_mut(&mut self.ingress).unwrap().rows =
            binding::table(vec![json!({"repo":"demo","writer_id":8})]);
    }

    async fn remove_saved_writer(&self, key: &str) {
        let name = format!("doc.forge.write.{}", crate::fact::digest(key));
        let hub = &self.ingress.hub;
        let mut doc = hub.doc_get(&name).await.unwrap().unwrap();
        assert_eq!(
            doc.value["sent"].as_object_mut().unwrap().remove("writer"),
            Some(json!(WRITER))
        );
        hub.doc_update(&name, doc.value, doc.revision)
            .await
            .unwrap();
    }
}

/// What a `done` reply says, which is as the contract has it.
fn is_closed(reply: &Reply) -> bool {
    assert_eq!(reply.state, State::Done, "{reply:?}");
    let value = reply.value.as_ref().unwrap();
    let dir = contracts();
    let errors = contract::check(&[dir.path().to_owned()], "forge-write-result.v2", value);
    assert!(errors.is_empty(), "{value}: {errors:?}");
    assert_eq!(
        (&value["op"], &value["key"]),
        (&json!("close_issue"), &json!("k"))
    );
    value["closed"].as_bool().unwrap()
}

#[tokio::test(start_paused = true)]
async fn an_issue_gets_the_reason_and_is_closed_once_for_the_key() {
    let mut rig = Rig::new();
    let mut body = close("k");
    body["comment"] = json!("It has password: abcdef0123456789");
    assert!(rig.closed("a", &body));
    assert_eq!(rig.ingress.find.take_heard(), [("demo".to_owned(), 12)]);
    assert_eq!(
        (rig.writes(), rig.state()),
        (BOTH.map(String::from).into(), json!("closed"))
    );
    rig.board(|b| {
        let text = "It has [redacted]\n\n<!-- hgl-ai-key:k -->\n";
        assert_eq!(b.comments[&12][0]["body"], text);
    });
    rig.restart();
    let again = rig.end(rig.begin(rig.v3("a", &body)));
    assert!(again.repeated && is_closed(&again));
    // Under another request it was closed by an earlier attempt, and also once somebody
    // has opened it again: a new close takes a new key.
    assert!(!rig.closed("b", &body));
    rig.set_state("open");
    assert!(!rig.closed("c", &body));
    assert_eq!(
        (rig.writes(), rig.state()),
        (BOTH.map(String::from).into(), json!("open"))
    );
    let why = rig.not_closed("d", &close("k"));
    assert!(why.contains("the key names another write"), "{why}");
}

#[tokio::test(start_paused = true)]
async fn a_close_after_a_lost_answer_makes_nothing_twice() {
    for faults in [vec![Fault::Done], vec![Fault::Fine, Fault::Done]] {
        let rig = Rig::new();
        rig.board(|b| b.faults.extend(faults));
        assert!(rig.closed("a", &close("k")));
        assert_eq!(
            (rig.writes(), rig.waited()),
            (BOTH.map(String::from).into(), 5)
        );
        assert!(!rig.closed("b", &close("k")));
        assert_eq!(rig.writes(), BOTH);
    }
    // One that never arrived is made again once it cannot arrive.
    let [comment, patch] = BOTH;
    for (faults, writes) in [
        (vec![Fault::Lost], [comment, comment, patch]),
        (vec![Fault::Fine, Fault::Lost], [comment, patch, patch]),
    ] {
        let rig = Rig::new();
        rig.board(|b| b.faults.extend(faults));
        assert!(rig.closed("a", &close("k")));
        assert_eq!(
            (rig.writes(), rig.waited()),
            (writes.map(String::from).into(), 120)
        );
        assert_eq!(rig.board(|b| b.comments[&12].len()), 1);
    }
}

#[tokio::test(start_paused = true)]
async fn a_stop_at_any_point_of_a_close_makes_nothing_twice() {
    // The document is written as the key is bound, before and after the comment is sent,
    // once it is found, before and after the close is sent, and once that is confirmed.
    for at in 1..=6 {
        let mut rig = Rig::new();
        let key = format!("doc.forge.write.{}", crate::fact::digest("k"));
        rig.bus.cut(&key, at);
        let msg = rig.v3("a", &close("k"));
        let mut asked = rig.begin(msg.clone());
        assert!(poll(&mut asked).is_none(), "{at}");
        drop(asked);
        rig.restart();
        // This request closed it, though the program stopped since.
        assert!(is_closed(&rig.end(rig.begin(msg))), "{at}");
        assert_eq!(rig.writes(), BOTH, "{at}");
        assert_eq!(rig.state(), "closed");
    }
}

#[tokio::test(start_paused = true)]
async fn the_request_that_closed_it_says_so_also_after_another_was_answered() {
    let mut rig = Rig::new();
    // It is closed, and the program stops before that is saved.
    rig.bus
        .cut(&format!("doc.forge.write.{}", crate::fact::digest("k")), 5);
    let first = rig.v3("a", &close("k"));
    assert!(poll(&mut rig.begin(first.clone())).is_none());
    assert_eq!(rig.state(), "closed");
    rig.restart();
    assert!(!rig.closed("b", &close("k")));
    assert!(is_closed(&rig.end(rig.begin(first))));
    assert!(!rig.closed("b", &close("k")));
    assert_eq!(rig.writes(), BOTH);
}

#[tokio::test(start_paused = true)]
async fn an_issue_that_is_closed_already_gets_no_comment() {
    let rig = Rig::new();
    rig.set_state("closed");
    assert!(!rig.closed("a", &close("k")));
    assert!(!rig.closed("b", &close("k")));
    assert!(rig.writes().is_empty());
    // One that somebody closes after the comment is not closed by this.
    let rig = Rig::new();
    rig.board(|b| b.faults.push_back(Fault::Done));
    let mut asked = rig.begin(rig.v3("a", &close("k")));
    assert!(poll(&mut asked).is_none());
    rig.set_state("closed");
    assert!(!is_closed(&rig.end(asked)));
    assert_eq!(rig.writes(), BOTH[..1]);
    // Also where the comment never arrived: it is not made on the closed issue.
    let rig = Rig::new();
    rig.board(|b| b.faults.push_back(Fault::Lost));
    let mut asked = rig.begin(rig.v3("a", &close("k")));
    assert!(poll(&mut asked).is_none());
    rig.set_state("closed");
    rig.clock.advance(chrono::Duration::seconds(120));
    assert!(!is_closed(&rig.end(asked)));
    assert_eq!(rig.writes(), BOTH[..1]);
    assert!(rig.board(|b| !b.comments.contains_key(&12)));
}

#[tokio::test(start_paused = true)]
async fn an_issue_that_somebody_opened_again_since_is_not_closed_again() {
    let rig = Rig::new();
    rig.board(|b| b.faults.extend([Fault::Fine, Fault::Done]));
    let mut asked = rig.begin(rig.v3("a", &close("k")));
    assert!(poll(&mut asked).is_none());
    rig.set_state("open");
    assert!(is_closed(&rig.end(asked)));
    assert_eq!(
        (rig.writes(), rig.state()),
        (BOTH.map(String::from).into(), json!("open"))
    );
}

#[tokio::test(start_paused = true)]
async fn a_lost_close_reply_then_a_writer_change_preserves_the_reopen() {
    for legacy in [false, true] {
        let mut rig = Rig::new();
        rig.board(|b| b.faults.extend([Fault::Fine, Fault::Done]));
        let msg = rig.v3("a", &close("k"));
        let mut asked = rig.begin(msg.clone());
        assert!(poll(&mut asked).is_none());
        drop(asked);
        assert_eq!(rig.state(), "closed");
        if legacy {
            rig.remove_saved_writer("k").await;
        }

        rig.set_state("open");
        rig.board(|b| b.record(12, json!({"type":"reopen"})));
        rig.restart_with_new_writer();
        rig.clock.advance(chrono::Duration::seconds(121));

        let reply = rig.end(rig.begin(msg));
        if legacy {
            assert_eq!(reply.state, State::Refused);
            assert!(reply.reason.unwrap().contains("its writer was not saved"));
        } else {
            assert!(is_closed(&reply));
        }
        assert_eq!(rig.writes(), BOTH);
        assert_eq!(rig.state(), "open");
    }
}

#[tokio::test(start_paused = true)]
async fn a_lost_reason_reply_then_a_writer_change_does_not_repeat_the_comment() {
    for legacy in [false, true] {
        let mut rig = Rig::new();
        rig.board(|b| b.faults.push_back(Fault::Done));
        let msg = rig.v3("a", &close("k"));
        let mut asked = rig.begin(msg.clone());
        assert!(poll(&mut asked).is_none());
        drop(asked);
        assert_eq!(rig.writes(), BOTH[..1]);
        if legacy {
            rig.remove_saved_writer("k").await;
        }
        rig.restart_with_new_writer();
        rig.clock.advance(chrono::Duration::seconds(121));

        let reply = rig.end(rig.begin(msg));
        if legacy {
            assert_eq!(reply.state, State::Refused);
            assert!(reply.reason.unwrap().contains("its writer was not saved"));
            assert_eq!(rig.writes(), BOTH[..1]);
            assert_eq!(rig.state(), "open");
        } else {
            assert!(is_closed(&reply));
            assert_eq!(rig.writes(), BOTH);
            assert_eq!(rig.state(), "closed");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_legacy_reason_can_retry_after_rotation_when_the_other_key_owns_the_comment() {
    let [key, named] = clashing();
    let mut rig = Rig::new();
    rig.old_comment("A duplicate of demo#13.", &named);
    rig.old_document(&comment(&named, 12), Some(50)).await;
    rig.board(|b| b.faults.push_back(Fault::Lost));
    let msg = rig.v3("a", &close(&key));
    let mut asked = rig.begin(msg.clone());
    assert!(poll(&mut asked).is_none());
    drop(asked);
    assert_eq!(rig.writes(), BOTH[..1]);
    rig.remove_saved_writer(&key).await;
    rig.restart_with_new_writer();
    rig.clock.advance(chrono::Duration::seconds(121));

    let reply = rig.end(rig.begin(msg));
    assert_eq!(reply.state, State::Done, "{reply:?}");
    assert_eq!(reply.value.unwrap()["closed"], true);
    assert_eq!(rig.writes(), [BOTH[0], BOTH[0], BOTH[1]]);
    assert_eq!(rig.state(), "closed");
}

#[tokio::test(start_paused = true)]
async fn a_close_reads_only_the_recent_timeline_and_in_one_answer() {
    const OLD: &str = "2020-01-01T00:00:00Z";
    // With recent rows before the close, and with none.
    for recent in [120, 0] {
        let rig = Rig::new();
        rig.board(|b| {
            // This account closed it before, too, which is not the close of this key.
            b.record(12, json!({"type":"close","updated_at":OLD}));
            for _ in 0..120 {
                b.record(12, json!({"type":"comment","updated_at":OLD}));
            }
            if recent > 0 {
                b.record(12, json!({"type":"close"}));
            }
            for _ in 0..recent {
                b.record(12, json!({"type":"comment"}));
            }
            b.faults.extend([Fault::Fine, Fault::Lost, Fault::Done]);
        });
        let mut asked = rig.begin(rig.v3("a", &close("k")));
        // The first close never arrived, and no older one is taken for it.
        for _ in 0..24 {
            assert!(poll(&mut asked).is_none());
            assert_eq!(rig.writes(), BOTH);
            rig.clock.advance(chrono::Duration::seconds(5));
        }
        assert!(poll(&mut asked).is_none());
        let writes = [BOTH[0], BOTH[1], BOTH[1]];
        assert_eq!(rig.writes(), writes);
        // The second did. Since then a row before it was deleted, and somebody opened the
        // issue again.
        rig.board(|b| {
            b.timeline.get_mut(&12).unwrap().remove(1);
            b.record(12, json!({"type":"reopen"}));
        });
        rig.set_state("open");
        assert!(is_closed(&rig.end(asked)));
        assert_eq!(
            (rig.writes(), rig.state()),
            (writes.map(String::from).into(), json!("open"))
        );
        // No page has a place that a hidden or a deleted row could shift.
        rig.board(|b| {
            let mut reads = b.reads.iter().filter(|read| read.contains("/timeline"));
            assert!(reads.all(|read| read.starts_with("issues/12/timeline?page=0&since=")));
        });
    }
}

#[tokio::test(start_paused = true)]
async fn a_close_looked_for_long_after_is_found_or_made_whatever_came_since() {
    // It never arrived, or only its answer was lost.
    for (fault, arrived) in [(Fault::Lost, false), (Fault::Done, true)] {
        let mut rig = Rig::new();
        let start = rig.clock.now();
        let at = |minutes: i64| {
            let at = start + chrono::Duration::minutes(minutes);
            json!(at.format("%Y-%m-%dT%H:%M:%SZ").to_string())
        };
        rig.board(|b| {
            // An older close of this account, within the time that is read.
            b.record(12, json!({"type":"close","updated_at":at(-5)}));
            b.faults.extend([Fault::Fine, fault]);
        });
        let mut asked = rig.begin(rig.v3("a", &close("k")));
        assert!(poll(&mut asked).is_none());
        assert_eq!(rig.writes(), BOTH);
        drop(asked);
        rig.restart();
        rig.clock.advance(chrono::Duration::days(1));
        rig.board(|b| {
            for row in b.timeline.get_mut(&12).unwrap().iter_mut().skip(1) {
                row["updated_at"] = at(0);
            }
            // Many in a short time, and then few.
            for n in 0..200 {
                let minutes = if n < 100 { 1 + n / 10 } else { 7 * (n - 99) };
                b.record(12, json!({"type":"comment","updated_at":at(minutes)}));
            }
            b.largest = 40;
        });
        rig.set_state("open");
        assert_eq!(rig.closed("b", &close("k")), !arrived);
        let [comment, patch] = BOTH;
        let (writes, state) = if arrived {
            (vec![comment, patch], "open")
        } else {
            (vec![comment, patch, patch], "closed")
        };
        assert_eq!(
            (rig.writes(), rig.state()),
            (writes.into_iter().map(String::from).collect(), json!(state))
        );
        assert!(rig.board(|b| b.reads.iter().any(|read| read.contains("&before="))));
    }
}

#[tokio::test(start_paused = true)]
async fn only_the_operator_and_a_bridge_for_triage_close_an_issue() {
    let rig = Rig::new();
    for (sender, role) in [
        ("bridge.host-a", None),
        ("bridge.host-a", Some("implementor")),
        ("bridge.host-a", Some("controller")),
        ("bridge", Some("triage")),
        ("release", Some("triage")),
        ("owner", Some("triage")),
        ("integration", Some("triage")),
        ("coordinator", Some("triage")),
    ] {
        let mut msg = rig.v3("a", &close("k"));
        msg.env.sender = sender.into();
        msg.env.role = role.map(Into::into);
        let reply = rig.end(rig.begin(msg));
        assert_eq!(reply.state, State::Refused, "{sender} {role:?}");
    }
    assert!(rig.board(|b| b.reads.is_empty() && b.writes.is_empty()));
    let keys = || async { rig.ingress.hub.doc_keys("doc.forge.write.").await.unwrap() };
    assert!(keys().await.is_empty());
    // Once the key is bound, another role still learns nothing of it.
    assert!(rig.closed("b", &close("k")));
    let mut other = rig.v3("c", &close("k"));
    other.env.role = Some("reviewer".into());
    let reply = rig.end(rig.begin(other));
    assert!(reply.reason.unwrap().contains("only the operator"));
    let rig = Rig::new();
    let mut msg = rig.v3("a", &close("k"));
    (msg.env.sender, msg.env.role) = ("operator".into(), None);
    assert!(is_closed(&rig.end(rig.begin(msg))));
}

#[tokio::test(start_paused = true)]
async fn a_pull_request_or_no_issue_is_refused_and_nothing_is_written() {
    let rig = Rig::new();
    rig.board(|b| b.issues.get_mut(&12).unwrap()["pull_request"] = json!({"merged":false}));
    let why = rig.not_closed("a", &close("k"));
    assert!(why.contains("demo#12 is a pull request"), "{why}");
    let mut nowhere = close("k2");
    nowhere["number"] = json!(99);
    let why = rig.not_closed("b", &nowhere);
    assert!(why.contains("no issue #99"), "{why}");
    assert!(rig.writes().is_empty());
}

#[tokio::test(start_paused = true)]
async fn what_the_forge_refuses_of_a_close_goes_on_under_the_same_key() {
    // Without the reason it is not closed.
    let rig = Rig::new();
    rig.board(|b| b.faults.push_back(Fault::Status(403)));
    let why = rig.not_closed("a", &close("k"));
    assert!(why.contains("HTTP 403"), "{why}");
    assert_eq!(
        (rig.writes(), rig.state()),
        (vec![BOTH[0].to_owned()], json!("open"))
    );
    assert!(rig.closed("b", &close("k")));
    // It waits on an open issue: the reason is there, and is not written again.
    let rig = Rig::new();
    rig.board(|b| b.faults.extend([Fault::Fine, Fault::Status(412)]));
    let why = rig.not_closed("a", &close("k"));
    assert!(why.contains("the reason is on demo#12"), "{why}");
    assert!(why.contains("waits on an open one"), "{why}");
    assert!(rig.closed("b", &close("k")));
    assert_eq!(rig.writes(), [BOTH[0], BOTH[1], BOTH[1]]);
}

#[tokio::test(start_paused = true)]
async fn version_3_has_the_older_writes_and_the_older_ones_have_no_close() {
    let rig = Rig::new();
    for v in [1, 2] {
        let mut msg = rig.v3("a", &close("k"));
        msg.env.v = v;
        assert_eq!(rig.end(rig.begin(msg)).state, State::Refused);
    }
    let posted = rig.end(rig.begin(rig.v3("b", &comment("k", 12))));
    assert_eq!(posted.state, State::Done);
    // The same write, whatever version it is asked in.
    let again = rig.done("c", "bridge.host-a", &comment("k", 12));
    assert_eq!(Some(again), posted.value);
    assert_eq!(rig.writes(), BOTH[..1]);
}

#[tokio::test(start_paused = true)]
async fn a_close_that_waits_for_a_landings_does_not_take_it_for_its_own() {
    let rig = Rig::new();
    let hub = rig.ingress.hub.as_ref();
    let repo = rig.ingress.repos.values().next().unwrap();
    let closes = &rig.ingress.landings.closes;
    // A landing has its turn, and the issue is open.
    let landing = closes.turn(hub, repo, 12, 120).await;
    assert_eq!(landing.claim(WRITER, "landing", None).await, Ok(true));
    let mut asked = rig.begin(rig.v3("a", &close("k")));
    let reads = rig.board(|b| b.reads.len());
    assert!(poll(&mut asked).is_none());
    // Not the state, and no timeline from before the landing's close.
    let read = rig.board(|b| b.reads[reads..].to_vec());
    assert!(!read.iter().any(|r| r.starts_with("issues/12")), "{read:?}");
    assert_eq!(rig.writes(), Vec::<String>::new());
    // The landing closes it and has no answer, and somebody opens it again.
    rig.board(|b| {
        b.record(12, json!({"type":"close"}));
        b.record(12, json!({"type":"reopen"}));
    });
    landing.ended("landing", false).await;
    drop(landing);
    assert!(is_closed(&rig.end(asked)));
    assert_eq!(rig.writes(), BOTH);
    assert!(rig.waited() >= 120, "{}", rig.waited());
    let landing = closes.turn(hub, repo, 12, 120).await;
    assert_eq!(landing.claim(WRITER, "landing", None).await, Ok(false));
}

#[tokio::test(start_paused = true)]
async fn a_later_landing_does_not_confirm_a_lost_close() {
    enum Case {
        Reopened,
        StillClosed,
        ClosedByKeyFirst,
        RetryRefused,
    }
    use Case::*;
    for case in [Reopened, StillClosed, ClosedByKeyFirst, RetryRefused] {
        let own = matches!(case, ClosedByKeyFirst);
        let reopen = !matches!(case, StillClosed);
        let rig = Rig::new();
        let patch = if own { Fault::Done } else { Fault::Lost };
        rig.board(|b| b.faults.extend([Fault::Fine, patch]));
        let mut asked = rig.begin(rig.v3("a", &close("k")));
        assert!(poll(&mut asked).is_none());
        assert_eq!(rig.writes(), BOTH);
        if own {
            assert_eq!(rig.state(), "closed");
            rig.board(|b| b.record(12, json!({"type":"reopen"})));
            rig.set_state("open");
        }
        assert_eq!(rig.state(), "open");
        rig.clock.advance(chrono::Duration::seconds(120));

        let hub = rig.ingress.hub.as_ref();
        let repo = rig.ingress.repos.values().next().unwrap();
        let landing = rig.ingress.landings.closes.turn(hub, repo, 12, 120).await;
        assert_eq!(landing.claim(WRITER, "landing", None).await, Ok(true));
        rig.board(|b| {
            b.record(12, json!({"type":"close"}));
            if reopen {
                b.record(12, json!({"type":"reopen"}));
            }
        });
        if !reopen {
            rig.set_state("closed");
        }
        landing.ended("landing", true).await;
        drop(landing);

        if matches!(case, RetryRefused) {
            rig.board(|b| b.faults.push_back(Fault::Status(412)));
            assert_eq!(rig.end(asked).state, State::Refused);
            assert!(rig.closed("b", &close("k")));
            assert_eq!(rig.writes(), [BOTH[0], BOTH[1], BOTH[1], BOTH[1]]);
            assert_eq!(rig.state(), "closed");
            continue;
        }
        assert_eq!(is_closed(&rig.end(asked)), reopen);
        assert_eq!(rig.board(|b| b.comments[&12].len()), 1);
        if reopen && !own {
            assert_eq!(rig.writes(), [BOTH[0], BOTH[1], BOTH[1]]);
        } else {
            assert_eq!(rig.writes(), BOTH);
        }
        assert_eq!(rig.state(), if own { "open" } else { "closed" });
    }
}

#[tokio::test(start_paused = true)]
async fn a_close_that_was_only_accepted_can_still_arrive() {
    let rig = Rig::new();
    rig.board(|b| b.faults.extend([Fault::Fine, Fault::Status(202)]));
    let mut asked = rig.begin(rig.v3("a", &close("k")));
    assert!(poll(&mut asked).is_none());
    assert_eq!(rig.writes(), BOTH);
    // No landing closes the issue meanwhile.
    let hub = rig.ingress.hub.as_ref();
    let repo = rig.ingress.repos.values().next().unwrap();
    let landing = rig.ingress.landings.closes.turn(hub, repo, 12, 120).await;
    let claimed = landing.claim(WRITER, "landing", None).await;
    assert!(claimed.unwrap_err().contains("can still arrive"));
    drop(landing);
    // It is never sent again, and is found once it is done.
    rig.clock.advance(chrono::Duration::seconds(200));
    assert!(poll(&mut asked).is_none());
    rig.board(|b| b.record(12, json!({"type":"close"})));
    rig.set_state("closed");
    assert!(is_closed(&rig.end(asked)));
    assert_eq!(rig.writes(), BOTH);
}

#[tokio::test(start_paused = true)]
async fn a_post_that_was_only_accepted_is_never_sent_again() {
    for (body, path) in [
        (new_issue("k", &[]), "POST issues"),
        (comment("k", 12), "POST issues/12/comments"),
        (close("k"), "POST issues/12/comments"),
    ] {
        let rig = Rig::new();
        rig.board(|b| b.faults.push_back(Fault::Status(202)));
        let msg = match body["op"].as_str() {
            Some("close_issue") => rig.v3("a", &body),
            _ => rig.message("a", "bridge.host-a", &body),
        };
        let reply = rig.end(rig.begin(msg));
        assert_eq!(reply.state, State::Refused, "{path}: {reply:?}");
        assert!(rig.waited() > 120, "{path}");
        assert_eq!(rig.writes(), [path]);
    }
}

#[tokio::test(start_paused = true)]
async fn expiry_while_saving_a_close_releases_the_claim_without_a_patch() {
    let rig = Rig::new();
    let body = close("k");
    rig.board(|b| b.faults.extend([Fault::Fine, Fault::Status(412)]));
    assert!(rig.not_closed("a", &body).contains("waits on an open one"));
    let key = format!("doc.forge.write.{}", crate::fact::digest("k"));
    let saving = rig.bus.gate(&format!("wrote:{key}"));
    let mut msg = rig.v3("b", &body);
    msg.env.until = Some(rig.clock.now() + chrono::Duration::seconds(1));
    let mut asked = rig.begin(msg);
    assert!(poll(&mut asked).is_none());
    saving.reached().await;
    rig.clock.advance(chrono::Duration::seconds(1));
    saving.open();
    assert_eq!(poll(&mut asked).unwrap().state, State::Refused);
    assert_eq!(rig.writes(), BOTH);
    assert!(rig.closed("c", &body));
    assert_eq!(rig.writes(), [BOTH[0], BOTH[1], BOTH[1]]);
}
