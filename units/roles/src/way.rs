//! The operator's ways past a stall, as the text of the stalled state names them
//! (design/v3/3-contracts.md, "The way out"). A role runs none of them.
use crate::{
    TreeError,
    job::Job,
    redact::{escape, redact, single_line},
    review::Kind,
    work::WORK_FILE,
};

/// The longest reason of a result, in bytes.
const MOST: usize = 512;

/// `why` with the way past it, for the one [`single_line`] that every reason goes through at
/// last. That escapes quotes, so the room is counted as it will be then: a long reason is
/// cut, and never the way.
pub fn with(why: &str, way: &str) -> String {
    let mut room = MOST.saturating_sub(escape(way).len() + 2);
    // Masked before it is cut: half a secret is not known as one.
    let why = redact(why);
    if escape(&why).len() <= room {
        return format!("{why}. {way}");
    }
    room = room.saturating_sub('…'.len_utf8());
    let fits = |c: &char| {
        let bytes = escape(&c.to_string()).len();
        let fits = bytes <= room;
        room = room.saturating_sub(bytes);
        fits
    };
    let cut: String = why.chars().take_while(fits).collect();
    format!("{cut}…. {way}")
}

/// What a way may take, so that some of the reason stays before it.
const WAY: usize = MOST - 60;

/// `way`, or where long names make it too long, the same with the place and its task named
/// once at its start.
fn fit(way: String, key: &str) -> String {
    if escape(&way).len() <= WAY {
        return way;
    }
    let mut parts = key.splitn(3, '=').skip(1);
    let task = [parts.next(), parts.next()].map(Option::unwrap_or_default);
    let short = way.replace(key, "KEY").replace(&task.join("#"), "REPO#N");
    format!("With KEY (HOST=REPO=N) {key}: {short}")
}

/// Past a checkout or a journal that no turn can use, or a checkout at another branch than
/// the turn's: the place is made anew.
pub fn renew(key: &str) -> String {
    fit(
        format!(
            "The way past it, for the operator: `hgl-ai bridge override tree remove {key} \
             --reason TEXT` saves the work, but push or drop unpushed work of a submodule first. \
             Push what it saved to the branch of the task, move the saved file away, then \
             `hgl-ai tree reopen {key} --reason TEXT`"
        ),
        key,
    )
}

/// Past tree's `removed`. It has one code for a place that is gone and for a turn of an
/// earlier life of the task, and only its `reopen` tells them apart. An old turn's pull
/// request and head say nothing of the task now, so no command here has them.
pub fn removed(j: &Job) -> String {
    let (key, repo, issue) = (j.key(), j.repo(), j.issue());
    let step = format!("`hgl-ai coordinator override step {repo}#{issue}");
    let now = match &j.review {
        Some(r) if r.kind == Kind::Review => {
            format!("for a review due now {step} review --pr PR --head HEAD --reason TEXT`")
        }
        // The coordinator asks for these itself, once for each head.
        Some(_) => format!("see what the task needs now: `hgl-ai coordinator why {repo}#{issue}`"),
        None => format!("for work due now {step} assign --reason TEXT`"),
    };
    let way = format!(
        "If the task goes on: `hgl-ai tree reopen {key} --reason TEXT`. If that says \
         `not-removed`, the turn is of an earlier life: `hgl-ai bridge override drop NOTE --at \
         REVISION --reason TEXT` if its note waits, and {now}"
    );
    fit(way, &key)
}

/// The coordinator's step that asks for the turn's work again. No step asks for a sign-off
/// or a contract read: there the change lands without it.
pub fn step(j: &Job) -> String {
    let (repo, issue) = (j.repo(), j.issue());
    match &j.review {
        Some(r) if r.kind == Kind::Review => format!(
            "`hgl-ai coordinator override step {repo}#{issue} review --pr {} --head {} \
             --reason TEXT`",
            r.pr, r.head
        ),
        Some(r) => format!(
            "`hgl-ai land override merge {repo}#{} {} --reason TEXT`",
            r.pr, r.head
        ),
        None => {
            format!("`hgl-ai coordinator override step {repo}#{issue} assign --reason TEXT`")
        }
    }
}

/// Past a turn that gave no verdict.
pub fn unanswered(j: &Job) -> String {
    format!("The way past it, for the operator: {}", step(j))
}

/// After a turn that paid an older debt and could not go on to its own note.
pub fn paid(j: &Job) -> String {
    format!(
        "The owed round end is paid, and the next turn goes on. If the note does not come \
         again: {}",
        step(j)
    )
}

/// Past a place that a closing turn cannot remove.
pub fn remove(key: &str) -> String {
    format!(
        "The way past it, for the operator: `hgl-ai bridge override tree remove {key} --reason TEXT`, \
         which saves the work first, but refuses unpushed work of a submodule: push or drop \
         that in the checkout, then ask again"
    )
}

/// Past a question that nothing will answer, for the operator whose `ready` it refused.
pub fn question(ids: &[String], repo: &str, issue: u64) -> String {
    format!(
        "Ready refused: this task waits for the answer of the owner to {}, and no override \
         stands in for one. If nothing will answer: `hgl-ai thread override close ID --reason \
         TEXT`, then `hgl-ai coordinator override step {repo}#{issue} assign --reason TEXT` for \
         a turn that withdraws it, then this override again",
        single_line(&ids.join(", "), 60)
    )
}

/// The error of a read of the journal. A file that is no journal is so at every turn.
pub fn unread(e: anyhow::Error, key: &str) -> anyhow::Error {
    let journal = match e.downcast_ref() {
        Some(TreeError::Json { path, .. } | TreeError::Io { path, .. }) => {
            path.ends_with(WORK_FILE)
        }
        _ => false,
    };
    if journal {
        // The path in the error is masked, so the file is named here.
        let why = format!("the journal {WORK_FILE} cannot be read: {e}");
        anyhow::anyhow!(with(&why, &renew(key)))
    } else {
        e
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::job::example;

    #[test]
    fn a_long_reason_leaves_the_way_whole() {
        let way = renew("host-a=demo=12");
        // Quotes and control characters grow when the reason is made one line.
        for why in ["word ".repeat(500), "it's \"so\"\n".repeat(200)] {
            let told = single_line(&with(&why, &way), MOST);
            assert!(told.ends_with(&way), "{told}");
            assert!(told.contains("…. "), "{told}");
        }
        let told = single_line(&with("the tree's own", &way), MOST);
        assert_eq!(told, format!("the tree\\'s own. {way}"));
    }

    #[test]
    fn a_way_reads_as_it_is_typed() {
        let key = "host-a=demo=12";
        let asked = ["q-0123abcd".to_owned()];
        for way in [renew(key), remove(key), question(&asked, "demo", 12)] {
            assert_eq!(single_line(&way, MOST), way);
            assert!(!way.contains("KEY"), "{way}");
        }
    }

    /// Every way with the longest names that a request can have, after the last escaping.
    #[test]
    fn the_longest_names_leave_each_way_whole() {
        let (repo, head) = ("r".repeat(100), "a".repeat(40));
        let (issue, pr) = (9_999_999_999_999_999_999_u64, u64::MAX);
        let mut work = Job::parse(&example("assign")).unwrap();
        let mut review = Job::parse(&example("review-with-effort")).unwrap();
        for j in [&mut work, &mut review] {
            j.binding.host = "h".repeat(32);
            j.seat["repo"] = repo.clone().into();
            j.seat["issue"] = issue.into();
        }
        let asked: Vec<_> = (0..20).map(|n| format!("q-{n:08}")).collect();
        let mut ways = vec![
            question(&asked, &repo, issue),
            renew(&work.key()),
            remove(&work.key()),
        ];
        assert_eq!(ways[1].matches(&work.key()).count(), 1, "{}", ways[1]);
        assert!(ways[1].contains("`hgl-ai tree reopen KEY --reason TEXT`"));
        ways.extend([removed(&work), unanswered(&work), paid(&work)]);
        for kind in [Kind::Review, Kind::Signoff, Kind::Read] {
            let r = review.review.as_mut().unwrap();
            (r.kind, r.pr, r.head) = (kind, pr, head.clone());
            ways.extend([removed(&review), unanswered(&review), paid(&review)]);
        }
        assert_eq!(single_line(&ways[0], MOST), ways[0]);
        for way in &ways[1..] {
            let told = single_line(&with(&"it's so ".repeat(100), way), MOST);
            assert!(told.starts_with("it\\'s so"), "{told}");
            assert!(told.ends_with(way.as_str()), "{told}");
        }
    }
}
