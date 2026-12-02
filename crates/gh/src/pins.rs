//! `gh pins sync`: raise the wrapper's submodule pins (ROLE-12). A pin follows a repository's
//! `main`, or the commit a submodule path holds in another pin's new commit (the wrapper pins
//! the specification and core the compiler builds against, not their own `main`).
//!
//! When the pins are current nothing happens. Otherwise an open pin pull request for the new
//! commit is landed, or one is made: a commit on the wrapper's `main` that changes only the
//! gitlinks (GitHub's git data API, so no clone is needed), a branch
//! `<branch_prefix><pin_branch>` and a pull request, which then goes through `gh land`.

use std::time::Duration;

use hgl_ai_bus::Bus;
use hgl_ai_config::Pin;
use serde_json::{Value, json};

use crate::exec::{self, Gh};
use crate::gate::{self, Kind, Outcome};
use crate::guard::{Checked, Guard};
use crate::intent::Lander;
use crate::land::{self, LandOpts};
use crate::landing::{self, Found, Verdict};
use crate::progress::{self, Progress};
use crate::{Error, Result, Settings, invalid, short};

#[derive(Debug, Clone)]
pub struct PinOpts {
    /// What the followed repository's `main` gained, one clause.
    pub what: String,
    pub trailer: Option<String>,
    pub footer: Option<String>,
    pub timeout: Duration,
    pub interval: Duration,
}

impl Default for PinOpts {
    fn default() -> Self {
        PinOpts {
            what: String::new(),
            trailer: None,
            footer: None,
            timeout: Duration::from_secs(25 * 60),
            interval: Duration::from_secs(90),
        }
    }
}

/// The commits the pins should hold, and what they hold now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    /// (wrapper path, wanted commit, where it comes from)
    pub want: Vec<(String, String, String)>,
    /// (wrapper path, commit on the wrapper's main)
    pub have: Vec<(String, Option<String>)>,
}

impl Plan {
    pub fn current(&self) -> bool {
        self.want.iter().all(|(p, sha, _)| {
            self.have
                .iter()
                .any(|(q, h)| q == p && h.as_deref() == Some(sha.as_str()))
        })
    }
    /// The first pin that follows a repository's `main`: it names the branch and the title.
    pub fn primary(&self) -> Option<&(String, String, String)> {
        self.want.first()
    }
}

/// The wanted commit of every pin, given the `main` heads of the followed repositories and
/// the submodule commits read at them. Pins with a `repo` come first.
pub fn plan(
    pins: &[Pin],
    mains: &[(String, String)],
    subs: &[((String, String), String)],
    have: Vec<(String, Option<String>)>,
) -> Result<Plan> {
    let mut want = Vec::new();
    for p in pins.iter().filter(|p| p.repo.is_some()) {
        let repo = p.repo.as_deref().unwrap_or_default();
        let sha = mains
            .iter()
            .find(|(r, _)| r == repo)
            .map(|(_, s)| s.clone())
            .ok_or_else(|| invalid(format!("no main of {repo}")))?;
        want.push((p.path.clone(), sha, format!("{repo} main")));
    }
    for p in pins.iter().filter(|p| p.repo.is_none()) {
        let (Some(from), Some(sub)) = (&p.from, &p.submodule) else {
            continue;
        };
        let sha = subs
            .iter()
            .find(|((f, s), _)| f == from && s == sub)
            .map(|(_, sha)| sha.clone())
            .ok_or_else(|| invalid(format!("no commit of {sub} in {from}")))?;
        want.push((p.path.clone(), sha, format!("{sub} in {from}")));
    }
    Ok(Plan { want, have })
}

fn fill(template: &str, sha: &str) -> String {
    template.replace("{sha8}", short(sha))
}

/// Branch, title, commit message and pull request body of the pin change.
pub fn texts(s: &Settings, p: &Plan, o: &PinOpts) -> Result<(String, String, String, String)> {
    let (_, sha, from) = p.primary().ok_or_else(|| invalid("no pins configured"))?;
    let branch = format!("{}{}", s.branch_prefix, fill(&s.pin_branch, sha));
    let title = fill(&s.pin_title, sha);
    let what = if o.what.is_empty() {
        String::new()
    } else {
        format!(": {}", o.what)
    };
    let primary_repo = from.trim_end_matches(" main");
    let mut lines = vec![format!(
        "`{primary_repo}` `main` at `{}`{what}.",
        short(sha)
    )];
    let others: Vec<String> = p
        .want
        .iter()
        .skip(1)
        .map(|(path, sha, _)| format!("`{path}` at `{}`", short(sha)))
        .collect();
    if !others.is_empty() {
        lines.push(format!(
            "{}: the commits `{primary_repo}` builds against.",
            others.join(" and ")
        ));
    }
    let plain = lines.join("\n").replace('`', "");
    let mut message = format!("{title}\n\n{plain}\n");
    if let Some(t) = &o.trailer {
        message.push_str(&format!("\n{}\n", t.trim_end()));
    }
    let mut body = lines.join("\n\n");
    body.push('\n');
    if let Some(f) = &o.footer {
        body.push_str(&format!("\n{}\n", f.trim_end()));
    }
    Ok((branch, title, message, body))
}

/// The body of the git data API's tree request: the gitlinks on top of `base_tree`.
pub fn tree_request(base_tree: &str, p: &Plan) -> Value {
    let entries: Vec<Value> = p
        .want
        .iter()
        .map(|(path, sha, _)| json!({"path": path, "mode": "160000", "type": "commit", "sha": sha}))
        .collect();
    json!({"base_tree": base_tree, "tree": entries})
}

/// The commit a submodule path holds in `repo` at `rev`, if it is a submodule there.
pub async fn submodule_at<G: Gh>(
    gh: &G,
    s: &Settings,
    repo: &str,
    path: &str,
    rev: &str,
) -> Result<Option<String>> {
    let v = match exec::get(
        gh,
        &format!("repos/{}/contents/{path}?ref={rev}", s.full(repo)),
    )
    .await
    {
        Ok(v) => v,
        Err(Error::Command { msg, .. }) if msg.contains("404") => return Ok(None),
        Err(e) => return Err(e),
    };
    Ok(
        if v.get("type").and_then(Value::as_str) == Some("submodule") {
            v.get("sha").and_then(Value::as_str).map(String::from)
        } else {
            None
        },
    )
}

/// What a sync did.
#[derive(Debug, Clone)]
pub enum Synced {
    Current(String),
    /// Dry run: what it would do.
    Would(String),
    /// A pin pull request landed: only from an outcome landed on its confirmed merge
    /// ([`gate::LandedOutcome`]).
    Landed(gate::LandedOutcome),
    NotLanded(Outcome),
}

impl Synced {
    pub fn line(&self) -> String {
        match self {
            Synced::Current(l) | Synced::Would(l) => l.clone(),
            Synced::Landed(o) => o.outcome().line.clone(),
            Synced::NotLanded(o) => o.line.clone(),
        }
    }
    pub fn ok(&self) -> bool {
        !matches!(self, Synced::NotLanded(_))
    }
}

/// Read the pins and what they should be.
pub async fn read_plan<G: Gh>(gh: &G, s: &Settings) -> Result<Plan> {
    if s.pins.is_empty() {
        return plan(&[], &[], &[], Vec::new());
    }
    let wrapper_head = gate::main_head(gh, s, &s.wrapper).await?;
    read_plan_at(gh, s, &wrapper_head).await
}

/// Read every wrapper gitlink at the same commit, even if `main` moves during the plan.
async fn read_plan_at<G: Gh>(gh: &G, s: &Settings, wrapper_head: &str) -> Result<Plan> {
    let mut mains = Vec::new();
    for repo in s.pin_sources() {
        mains.push((repo.to_string(), gate::main_head(gh, s, repo).await?));
    }
    let mut subs = Vec::new();
    for p in &s.pins {
        if let (Some(from), Some(sub)) = (&p.from, &p.submodule) {
            let src = s
                .pins
                .iter()
                .find(|q| &q.path == from)
                .and_then(|q| q.repo.clone())
                .unwrap_or_default();
            let at = mains
                .iter()
                .find(|(r, _)| *r == src)
                .map(|(_, sha)| sha.clone())
                .unwrap_or_default();
            let sha = submodule_at(gh, s, &src, sub, &at)
                .await?
                .ok_or_else(|| invalid(format!("{sub} is not a submodule of {src}")))?;
            subs.push(((from.clone(), sub.clone()), sha));
        }
    }
    let mut have = Vec::new();
    for p in &s.pins {
        have.push((
            p.path.clone(),
            submodule_at(gh, s, &s.wrapper, &p.path, wrapper_head).await?,
        ));
    }
    plan(&s.pins, &mains, &subs, have)
}

/// Raise the pins. Without `bus`, or with `dry_run`, only says what it would do. Once they
/// are current or landed, the records that owe them are discharged ([`discharge`]).
pub async fn sync<G: Gh>(
    gh: &G,
    s: &Settings,
    bus: Option<&Bus>,
    o: &PinOpts,
    dry_run: bool,
) -> Result<Synced> {
    // The hold read before every GitHub call, a dry run's and the plan's reads included
    // (r5's finding 10 on #257); a stopped call stops the sync: HOLD.
    let checked = Checked::new(gh, Guard::new(bus, None));
    let r = match sync_pins(gh, &checked, s, bus, o, dry_run).await {
        Err(Error::Held { until, before }) => {
            return Ok(Synced::NotLanded(Outcome::new(
                Kind::Hold,
                format!(
                    "{}: hold until {until}; stopped before {before}; the pins are not synced HOLD",
                    s.wrapper
                ),
                true,
                "",
            )));
        }
        r => r?,
    };
    if let (Some(b), false, Synced::Current(_) | Synced::Landed(_)) = (bus, dry_run, &r) {
        // Each source once; a failure (a fenced or failed write, the lock, a read) is the
        // sync's, at once: nothing more is written (r5's finding 1 on #257).
        for repo in s.pin_sources() {
            for l in discharge(gh, s, b, repo, o.timeout).await? {
                eprintln!("{l}");
            }
        }
    }
    Ok(r)
}

/// The fencing design, section 4: each record of `repo` that is finished but for the pins
/// is discharged under `repo`'s landing lock: `PINS` marked on evidence read now (the
/// wrapper's `main` pins `repo` at the record's merge or a descendant), then retired when
/// the stored record says it may go. A record marked before a crash is retired (r5's
/// finding 4 on #257). Nothing is done (no lock taken) when none owes them. Only a valid
/// Merged record with every step done, whose merge `landed.log` does not contradict, is
/// marked or retired (rows 16 to 18; r5's finding 3). Any lander's record may be: a train
/// landing is the coordinator's, and it owes the same pins (hgl-ai#715).
pub(crate) async fn discharge<G: Gh>(
    gh: &G,
    s: &Settings,
    bus: &Bus,
    repo: &str,
    wait: Duration,
) -> Result<Vec<String>> {
    let prefix = progress::key(repo, 0);
    let prefix = prefix.trim_end_matches('0');
    let mut owing = Vec::new();
    for key in bus.state_keys(prefix).await? {
        let Some(n) = key.strip_prefix(prefix).and_then(|n| n.parse::<u64>().ok()) else {
            continue;
        };
        if progress::read(bus, repo, n)
            .await?
            .is_some_and(|p| dischargeable(&p))
        {
            owing.push(n);
        }
    }
    if owing.is_empty() {
        return Ok(Vec::new());
    }
    let who = crate::lock::holder(s, &format!("pins sync: discharge {repo}"));
    let lock = crate::lock::LandLock::acquire(bus, repo, &who, wait).await?;
    let r = async {
        let gh = &Checked::new(gh, Guard::new(Some(bus), Some(&lock)));
        let mut lines = Vec::new();
        for n in owing {
            // Read again under this lock's epoch, `landed.log` with it.
            let Some(mut p) = progress::read(bus, repo, n).await? else {
                continue;
            };
            if !dischargeable(&p) {
                continue;
            }
            let merge = p.merge().map(String::from).unwrap_or_default();
            let logged = progress::logged_merges(bus, repo, n).await?;
            if logged.iter().any(|m| !m.eq_ignore_ascii_case(&merge)) {
                lines.push(format!(
                    "{repo} #{n}: {} has it merged as another commit than its record's {}; left as it is",
                    crate::state::KEY_LANDED,
                    short(&merge)
                ));
                continue;
            }
            if !p.has(progress::PINS) {
                if !pinned_at(gh, s, repo, &merge).await? {
                    lines.push(format!(
                        "{repo} #{n}: the {} pins are not at {} yet; its record still owes them",
                        s.wrapper,
                        short(&merge)
                    ));
                    continue;
                }
                p.mark(progress::PINS);
                crate::intent::step(bus, &lock, repo, n, &p).await?;
            }
            match crate::intent::retire(bus, &lock, repo, n).await? {
                crate::intent::Retired::Deleted => lines.push(format!(
                    "{repo} #{n}: the {} pins are at {}; its landing is finished",
                    s.wrapper,
                    short(&merge)
                )),
                crate::intent::Retired::Left(why) => lines.push(format!(
                    "{repo} #{n}: pins raised; its record is kept: {why}"
                )),
                crate::intent::Retired::Gone => {}
            }
        }
        Ok(lines)
    }
    .await;
    lock.release().await;
    r
}

/// A record [`discharge`] may mark or retire: a valid Merged record (row 17), any lander's
/// (a train landing records the coordinator's and owes the same pins; hgl-ai#715), owing
/// the pins, every other step done.
fn dischargeable(p: &Progress) -> bool {
    p.pins && crate::intent::finished_but_pins(p)
}

/// Whether the wrapper's `main` pins `repo` at `merge` or a descendant: every pin whose
/// source is `repo`, read at one commit of the wrapper's `main` (read once, so every path
/// is of the same revision: r5's finding 6 on #257). A submodule pin equal to `merge`, or one
/// GitHub compares as `identical` to or `ahead` of it; every commit a full id, or it is no
/// evidence.
async fn pinned_at<G: Gh>(gh: &G, s: &Settings, repo: &str, merge: &str) -> Result<bool> {
    if hgl_ai_proto::check_head(merge).is_err() {
        return Ok(false);
    }
    let at = gate::main_head(gh, s, &s.wrapper).await?;
    if hgl_ai_proto::check_head(&at).is_err() {
        return Err(invalid(format!(
            "{} main is not a commit id: {:?}",
            s.wrapper,
            at.chars().take(40).collect::<String>()
        )));
    }
    let mut any = false;
    for p in s.pins.iter().filter(|p| p.repo.as_deref() == Some(repo)) {
        any = true;
        let Some(sha) = submodule_at(gh, s, &s.wrapper, &p.path, &at).await? else {
            return Ok(false);
        };
        if hgl_ai_proto::check_head(&sha).is_err() {
            return Ok(false);
        }
        if sha.eq_ignore_ascii_case(merge) {
            continue;
        }
        let v = exec::get(
            gh,
            &format!("repos/{}/compare/{merge}...{sha}", s.full(repo)),
        )
        .await?;
        let status = v.get("status").and_then(Value::as_str).unwrap_or("");
        if status != "identical" && status != "ahead" {
            return Ok(false);
        }
    }
    Ok(any)
}

/// `gh` checks the hold before each of the sync's own calls; `raw` is given to `land`, which
/// checks its own (and must not wrap a wrapped runner again: `land` calls back here).
async fn sync_pins<G: Gh>(
    raw: &G,
    gh: &Checked<'_, G>,
    s: &Settings,
    bus: Option<&Bus>,
    o: &PinOpts,
    dry_run: bool,
) -> Result<Synced> {
    // A pin pull request merged by an earlier sync whose landing stopped after the merge:
    // finish it first, or the pins read current and its landing is never finished.
    let mut resumed = None;
    if let Some(b) = bus {
        // Row 13: no GitHub call while `hold` holds, a dry run's included.
        if let Some(until) = crate::intent::hold_now(b).await? {
            return Ok(Synced::NotLanded(Outcome::new(
                Kind::Hold,
                format!(
                    "{}: hold until {until}; the pins are not synced HOLD",
                    s.wrapper
                ),
                true,
                "",
            )));
        }
        // Read only: nothing is deleted outside the wrapper's landing lock.
        let mut u = unfinished(gh, s, b, None).await?;
        // An obsolete pin intent (row 8) goes only under the lock, its verdict made again
        // there (not waited for: a pin landing holding it is in flight).
        if !dry_run && !u.obsolete.is_empty() {
            let who = crate::lock::holder(s, "pins sync: obsolete pin intents");
            match crate::lock::LandLock::acquire(b, &s.wrapper, &who, Duration::ZERO).await {
                Ok(lock) => {
                    let again = unfinished(gh, s, b, Some(&lock)).await;
                    lock.release().await;
                    u = again?;
                }
                Err(Error::Locked(_)) => {}
                Err(e) => return Err(e),
            }
        }
        // A pin landing whose verdict is neither CONFIRMED nor MERGE (WAIT, BLOCKED, PARTIAL)
        // is not finished, and the pins are not taken for current over it: the source
        // landing stays PARTIAL, every record kept.
        if let Some(o) = u.stopped {
            return Ok(Synced::NotLanded(o));
        }
        for (n, head) in u.landings {
            if dry_run {
                return Ok(Synced::Would(format!(
                    "would finish the landing of the pin pull request {}#{n}",
                    s.wrapper
                )));
            }
            let l = Box::pin(land::land(
                raw,
                s,
                b,
                &s.wrapper,
                n,
                &head,
                &land_opts(o, None),
            ))
            .await?;
            let finished_meanwhile = l.outcome.kind() == Kind::AlreadyMerged;
            match l.outcome.into_landed() {
                // Finished meanwhile by another sync: done; the plan says what is left.
                Ok(_) if finished_meanwhile => {}
                Ok(landed) => resumed = Some(landed),
                Err(o) => return Ok(Synced::NotLanded(*o)),
            }
        }
    }
    if s.pins.is_empty() {
        return Ok(Synced::Current("no pins configured".into()));
    }
    let wrapper_head = gate::main_head(gh, s, &s.wrapper).await?;
    let p = read_plan_at(gh, s, &wrapper_head).await?;
    let Some((_, primary, _)) = p.primary().cloned() else {
        return Ok(Synced::Current("no pins configured".into()));
    };
    if p.current() {
        let stop = match bus {
            Some(b) if !dry_run => unsettled(gh, s, b, &wrapper_head).await?,
            _ => wrapper_mismatch(gh, s, &wrapper_head).await?,
        };
        if let Some(o) = stop {
            return Ok(Synced::NotLanded(o));
        }
        return Ok(match resumed {
            Some(o) => Synced::Landed(o),
            None => Synced::Current(format!("pins current at {}", short(&primary))),
        });
    }
    let (branch, title, message, body) = texts(s, &p, o)?;
    let w = s.full(&s.wrapper);
    let open = exec::get(
        gh,
        &format!("repos/{w}/pulls?state=open&head={}:{branch}", s.owner),
    )
    .await?;
    let existing = open.as_array().and_then(|a| a.first()).and_then(|pr| {
        Some((
            pr.get("number")?.as_u64()?,
            pr.pointer("/head/sha")?.as_str()?.to_string(),
        ))
    });
    // A branch name reflects only the primary pin; verify all desired gitlinks
    // at the exact PR head before it can be reused or landed.
    if let Some((number, head)) = &existing {
        for (path, wanted, _) in &p.want {
            if submodule_at(gh, s, &s.wrapper, path, head)
                .await?
                .as_deref()
                != Some(wanted)
            {
                return Err(invalid(format!(
                    "open pin pull request {}#{number} at {} has a stale or missing pin {path}; update or close it before syncing",
                    s.wrapper,
                    short(head)
                )));
            }
        }
    }
    let changes: Vec<String> = p
        .want
        .iter()
        .map(|(path, sha, _)| format!("{path} {}", short(sha)))
        .collect();
    let bus = match bus {
        Some(b) if !dry_run => b,
        _ => {
            let what = match &existing {
                Some((n, _)) => format!("would land the open pin pull request {}#{n}", s.wrapper),
                None => format!(
                    "would open \"{title}\" on {branch} ({}) and land it",
                    changes.join(", ")
                ),
            };
            return Ok(Synced::Would(what));
        }
    };
    // Every write through the guard: the hold read right before each (no landing lock is
    // held while the pin pull request is made; `land` takes the wrapper's).
    let g = Guard::new(Some(bus), None);
    let made = match existing {
        Some(e) => Ok(e),
        None => {
            async {
                let main = gate::main_head(gh, s, &s.wrapper).await?;
                let commit = exec::get(gh, &format!("repos/{w}/git/commits/{main}")).await?;
                let base_tree = commit
                    .pointer("/tree/sha")
                    .and_then(Value::as_str)
                    .ok_or_else(|| invalid("no tree of main"))?;
                let tree = g
                    .gh_write_json(
                        gh,
                        "POST",
                        &format!("repos/{w}/git/trees"),
                        &tree_request(base_tree, &p),
                    )
                    .await?;
                let tree = tree
                    .get("sha")
                    .and_then(Value::as_str)
                    .filter(|sha| hgl_ai_proto::check_head(sha).is_ok())
                    .ok_or_else(|| invalid("invalid pin tree sha"))?;
                // A branch an earlier attempt made (its pull request not opened): reused when
                // its tip is the commit this would make (r5's F7 at b8b0ef2b on #257).
                if let Some(tip) = made_before(gh, &w, &branch, &main, tree).await? {
                    let pr = open_pull(gh, &g, &w, &title, &branch, &body).await?;
                    eprintln!(
                        "opened {}#{pr} at {} (its branch made earlier)",
                        s.wrapper,
                        short(&tip)
                    );
                    return Ok((pr, tip));
                }
                let c = g
                    .gh_write_json(
                        gh,
                        "POST",
                        &format!("repos/{w}/git/commits"),
                        &json!({"message": message, "tree": tree, "parents": [main]}),
                    )
                    .await?;
                let sha = c
                    .get("sha")
                    .and_then(Value::as_str)
                    .ok_or_else(|| invalid("no commit sha"))?
                    .to_string();
                point_branch(gh, &g, &w, &branch, &sha).await?;
                let n = open_pull(gh, &g, &w, &title, &branch, &body).await?;
                eprintln!("opened {}#{n} at {}", s.wrapper, short(&sha));
                Ok((n, sha))
            }
            .await
        }
    };
    let (number, head) = match made {
        Ok(e) => e,
        Err(Error::Held { until, before }) => {
            return Ok(Synced::NotLanded(Outcome::new(
                Kind::Hold,
                format!(
                    "{}: hold until {until}; stopped before {before}; the pins are not synced HOLD",
                    s.wrapper
                ),
                true,
                "",
            )));
        }
        Err(e) => return Err(e),
    };
    let l = land::land(
        raw,
        s,
        bus,
        &s.wrapper,
        number,
        &head,
        &land_opts(o, Some(title)),
    )
    .await?;
    // Landed (or landed meanwhile by another sync, which held the lock while this one
    // waited): only on a confirmed merge.
    Ok(match l.outcome.into_landed() {
        Ok(landed) => Synced::Landed(landed),
        Err(o) => Synced::NotLanded(*o),
    })
}

/// The pin pull request of `branch`, opened.
async fn open_pull<G: Gh>(
    gh: &G,
    g: &Guard<'_>,
    w: &str,
    title: &str,
    branch: &str,
    body: &str,
) -> Result<u64> {
    let pr = g
        .gh_write_json(
            gh,
            "POST",
            &format!("repos/{w}/pulls"),
            &json!({"title": title, "head": branch, "base": "main", "body": body}),
        )
        .await?;
    pr.get("number")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid("no pull request number"))
}

/// The tip of `branch` when it is the commit a sync would make now: one commit on `main`
/// (its only parent), changing only the pin paths, each at the commit wanted. Anything else
/// (no branch, another parent, other files, another pin) is `None`.
async fn made_before<G: Gh>(
    gh: &G,
    w: &str,
    branch: &str,
    main: &str,
    tree: &str,
) -> Result<Option<String>> {
    let tip = match exec::get(gh, &format!("repos/{w}/git/ref/heads/{branch}")).await {
        Ok(v) => v
            .pointer("/object/sha")
            .and_then(Value::as_str)
            .map(String::from)
            .filter(|t| hgl_ai_proto::check_head(t).is_ok()),
        Err(e) if exec::is_not_found(&e) => return Ok(None),
        Err(e) => return Err(e),
    };
    let Some(tip) = tip else { return Ok(None) };
    let c = exec::get(gh, &format!("repos/{w}/git/commits/{tip}")).await?;
    let one_parent = c.get("parents").and_then(Value::as_array).is_some_and(|parents| {
        matches!(parents.as_slice(), [p] if p.get("sha").and_then(Value::as_str) == Some(main))
    });
    // Tree equality covers every added, modified and deleted path, including rename sources.
    let same_tree = c.pointer("/tree/sha").and_then(Value::as_str) == Some(tree);
    Ok((one_parent && same_tree).then_some(tip))
}

/// How a pin pull request is landed.
fn land_opts(o: &PinOpts, what: Option<String>) -> LandOpts {
    LandOpts {
        // Made by the tool, not an agent: no author family for a review receipt to differ
        // from (ROLE-11); open blocking threads and checks still gate it.
        gate: gate::Opts {
            tool_made: true,
            ..gate::Opts::default()
        },
        timeout: o.timeout,
        interval: o.interval,
        comment: false,
        notify: false,
        sync_pins: false,
        what,
        ..LandOpts::default()
    }
}

/// A current plan is stale if the wrapper's main moved since the gitlinks were read.
async fn wrapper_mismatch<G: Gh>(gh: &G, s: &Settings, planned: &str) -> Result<Option<Outcome>> {
    let current = gate::main_head(gh, s, &s.wrapper).await?;
    Ok((planned != current).then(|| {
        Outcome::new(
            Kind::Wait,
            format!(
                "{}: pin plan is stale: read at {planned}, main is now {current} WAIT",
                s.wrapper
            ),
            true,
            "",
        )
    }))
}

/// Before reporting the pins current, reassess the pin records and confirm the planned
/// wrapper revision under the wrapper's landing lock, taken without waiting. A stopped
/// sync keeps the source landing PARTIAL.
async fn unsettled<G: Gh>(
    gh: &G,
    s: &Settings,
    bus: &Bus,
    wrapper_head: &str,
) -> Result<Option<Outcome>> {
    let wait = |why: String| {
        Some(Outcome::new(
            Kind::Wait,
            format!(
                "{}: {why}; the pins are not reported current WAIT",
                s.wrapper
            ),
            true,
            "",
        ))
    };
    let who = crate::lock::holder(s, "pins sync: pins current");
    let lock = match crate::lock::LandLock::acquire(bus, &s.wrapper, &who, Duration::ZERO).await {
        Ok(l) => l,
        Err(Error::Locked(m)) => return Ok(wait(format!("a pin landing holds the lock ({m})"))),
        Err(e) => return Err(e),
    };
    let r = async {
        // A failure of the scan (a fenced write, a lost lease before a read) is the sync's
        // error, never a WAIT to retry (r5's F2 at b8b0ef2b on #257).
        let u = unfinished(gh, s, bus, Some(&lock)).await?;
        if let Some(o) = u.stopped {
            return Ok(Some(o));
        }
        if !u.landings.is_empty() {
            let ns: Vec<String> = u.landings.iter().map(|(n, _)| format!("#{n}")).collect();
            return Ok(wait(format!(
                "pin pull request {} merged since the scan, its landing not finished",
                ns.join(", ")
            )));
        }
        let checked = Checked::new(gh, Guard::new(Some(bus), Some(&lock)));
        if let Some(o) = wrapper_mismatch(&checked, s, wrapper_head).await? {
            return Ok(Some(o));
        }
        // The scan counts only while the lease held: lost meanwhile (expired, taken by
        // another lander), a pin landing may have begun that the scan did not see.
        match lock.confirm("reporting the pins current").await {
            Ok(()) => Ok(None),
            Err(Error::LeaseLost(m)) => Ok(wait(m)),
            Err(e) => Err(e),
        }
    }
    .await;
    lock.release().await;
    r
}

/// [`unfinished`]: the pin landings to finish, and the outcome of the first pin record whose
/// verdict stops the sync.
#[derive(Debug, Default)]
pub(crate) struct Unfinished {
    pub landings: Vec<(u64, String)>,
    pub stopped: Option<Outcome>,
    /// Obsolete pin intents a scan without the lock left as they are.
    pub obsolete: Vec<u64>,
}

/// Each of the wrapper's landing records on a pin branch, by its verdict
/// ([`landing::assess`]): CONFIRMED with its record is a pin landing to finish, as (number,
/// head); MERGE (a sync in flight, nothing merged) lets the sync go on; any other verdict
/// stops it. A failed read is the error. Any other wrapper pull request's landing is left to
/// its own command, which knows its notes and comment. Another lander's merged landing
/// stops it with no GitHub call (row 16). Only with the wrapper's landing `lock` is a
/// record changed (an obsolete intent deleted, row 8), the lock confirmed and the record at
/// the revision assessed; without it the scan reads only.
pub(crate) async fn unfinished<G: Gh>(
    gh: &G,
    s: &Settings,
    bus: &Bus,
    lock: Option<&crate::lock::LandLock>,
) -> Result<Unfinished> {
    // Every read after the hold and, with the lock, the lease check (r5's finding 10 on
    // #257): a lost lease stops the scan, its reads included.
    let gh = &Checked::new(gh, Guard::new(Some(bus), lock));
    let prefix = progress::key(&s.wrapper, 0);
    let prefix = prefix.trim_end_matches('0');
    let mut out = Unfinished::default();
    for key in bus.state_keys(prefix).await? {
        let Some(n) = key.strip_prefix(prefix).and_then(|n| n.parse::<u64>().ok()) else {
            continue;
        };
        // The head its record names, as the head asked for: the verdict reads the record
        // itself.
        let Some(p) = progress::read(bus, &s.wrapper, n).await? else {
            continue;
        };
        // Row 16 with no GitHub call: another lander's merged landing. Its recorded branch
        // scopes it: one that is not a pin branch is not this sync's; one that is (or a
        // record that does not say) stops the sync.
        if let Some(o) =
            crate::intent::foreign_merge(&s.wrapper, n, Lander::Controller, &p.head, &p)
        {
            if p.branch.as_deref().is_none_or(|b| is_pin_branch(s, b)) {
                out.stopped.get_or_insert(o);
            }
            continue;
        }
        // Row 13: no read while `hold` holds; the sync stops, every record kept.
        if let Some(until) = crate::intent::hold_now(bus).await? {
            out.stopped = Some(crate::intent::held(&s.wrapper, n, &p.head, &until));
            return Ok(out);
        }
        let a = landing::assess(gh, s, Some(bus), &s.wrapper, n, &p.head).await;
        if let Verdict::Unread(Error::Held { until, .. }) = &a.verdict {
            out.stopped = Some(crate::intent::held(&s.wrapper, n, &p.head, until));
            return Ok(out);
        }
        if a.pr
            .as_ref()
            .is_some_and(|pr| !is_pin_branch(s, &pr.branch))
        {
            continue;
        }
        // The controller's command: an obsolete pin intent goes (row 8), another lander's
        // merged landing is left to it (rows 5, 16).
        // No takeover (row 12 is for the pull request a command lands, not a scan's).
        let (verdict, change) =
            crate::intent::resolve(Lander::Controller, a.verdict, a.record.as_ref(), None);
        match (lock, &change) {
            (_, crate::intent::Change::Keep) => {}
            (None, _) => out.obsolete.push(n),
            // Fenced by the wrapper's landing lock; a failure is the scan's (r5's finding 2
            // on #257).
            (Some(l), c) => crate::intent::change(bus, l, &s.wrapper, n, c).await?,
        }
        match verdict {
            Verdict::Confirmed(m, Found::Recorded(_)) => {
                out.landings.push((n, m.head().to_string()))
            }
            // Its record gone meanwhile: finished by another sync.
            Verdict::Confirmed(..) => {}
            Verdict::Merge(_) => {}
            Verdict::Unread(e) => return Err(e),
            v => {
                if out.stopped.is_none() {
                    out.stopped = Some(v.outcome(&s.wrapper, n, &p.head)?);
                }
            }
        }
    }
    Ok(out)
}

/// Whether `branch` is a pin pull request's: `<branch_prefix><pin_branch>` with every
/// `{sha8}` of `pin_branch` the same eight hex digits, as [`texts`] makes it. The prefix is
/// literal there, so it is here: a `{sha8}` in it is not filled.
pub(crate) fn is_pin_branch(s: &Settings, branch: &str) -> bool {
    let Some(rest) = branch.strip_prefix(s.branch_prefix.as_str()) else {
        return false;
    };
    let Some((before, _)) = s.pin_branch.split_once("{sha8}") else {
        return rest == s.pin_branch;
    };
    rest.strip_prefix(before)
        .and_then(|r| r.get(..8))
        .is_some_and(|sha| {
            sha.bytes().all(|c| c.is_ascii_hexdigit()) && rest == fill(&s.pin_branch, sha)
        })
}

/// Point `refs/heads/<branch>` of `w` at `sha`: a branch left by an earlier attempt is
/// moved there only as a fast-forward, never forced, so an older sync cannot replace a newer
/// tip (r5's finding 7 on #257); one that does not fast-forward (another sync moved it, or a
/// closed attempt's) is refused, to be assessed again by the next sync. Else it is made.
async fn point_branch<G: Gh>(
    gh: &G,
    g: &Guard<'_>,
    w: &str,
    branch: &str,
    sha: &str,
) -> Result<()> {
    match exec::get(gh, &format!("repos/{w}/git/ref/heads/{branch}")).await {
        Ok(_) => {
            match g
                .gh_write_json(
                    gh,
                    "PATCH",
                    &format!("repos/{w}/git/refs/heads/{branch}"),
                    &json!({"sha": sha, "force": false}),
                )
                .await
            {
                Ok(_) => {}
                Err(e) if crate::guard::stopped(&e) => return Err(e),
                Err(e) if exec::http_status(&e.to_string()) == Some(422) => {
                    return Err(invalid(format!(
                        "{w} branch {branch} does not fast-forward to {} (another sync's, or an earlier attempt's); not overwritten: delete it or land its pull request, then sync again ({e})",
                        short(sha)
                    )));
                }
                Err(e) => return Err(e),
            }
        }
        Err(e) if exec::is_not_found(&e) => {
            g.gh_write_json(
                gh,
                "POST",
                &format!("repos/{w}/git/refs"),
                &json!({"ref": format!("refs/heads/{branch}"), "sha": sha}),
            )
            .await?;
        }
        Err(e) => return Err(e),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec::fake::FakeGh;
    use crate::testutil::settings;

    fn sha(c: char) -> String {
        c.to_string().repeat(40)
    }

    fn the_plan(have_compiler: char) -> Plan {
        let s = settings();
        let mains = vec![("hgl-compiler".to_string(), sha('c'))];
        let subs = vec![
            (
                ("hgl-compiler".to_string(), "spec/hgl_spec".to_string()),
                sha('5'),
            ),
            (
                ("hgl-compiler".to_string(), "spec/hgl_core".to_string()),
                sha('6'),
            ),
        ];
        let have = vec![
            ("hgl-compiler".to_string(), Some(sha(have_compiler))),
            ("hgl_spec".to_string(), Some(sha('5'))),
            ("hgl_core".to_string(), Some(sha('6'))),
        ];
        plan(&s.pins, &mains, &subs, have).unwrap()
    }

    #[test]
    fn current_or_not() {
        assert!(the_plan('c').current());
        let p = the_plan('b');
        assert!(!p.current());
        assert_eq!(
            p.want[0],
            ("hgl-compiler".into(), sha('c'), "hgl-compiler main".into())
        );
        assert_eq!(p.want[2].2, "spec/hgl_core in hgl-compiler");
        let s = settings();
        assert!(
            plan(&s.pins, &[], &[], vec![]).is_err(),
            "a followed repository without its main"
        );
    }

    #[test]
    fn pin_texts() {
        let s = settings();
        let o = PinOpts {
            what: "format patterns (hhenson/hgl-compiler#7)".into(),
            trailer: Some("Co-Authored-By: X".into()),
            ..PinOpts::default()
        };
        let (branch, title, message, body) = texts(&s, &the_plan('b'), &o).unwrap();
        assert_eq!(branch, "codex/pins-compiler-cccccccc");
        assert_eq!(title, "Pin the compiler at cccccccc");
        assert_eq!(
            message,
            "Pin the compiler at cccccccc\n\nhgl-compiler main at cccccccc: format patterns (hhenson/hgl-compiler#7).\nhgl_spec at 55555555 and hgl_core at 66666666: the commits hgl-compiler builds against.\n\nCo-Authored-By: X\n"
        );
        assert!(body.starts_with("`hgl-compiler` `main` at `cccccccc`: format patterns"));
        let t = tree_request("t0", &the_plan('b'));
        assert_eq!(t["base_tree"], "t0");
        assert_eq!(
            t["tree"][1],
            json!({"path": "hgl_spec", "mode": "160000", "type": "commit", "sha": sha('5')})
        );
    }

    #[test]
    fn pin_branches() {
        let s = settings();
        assert!(is_pin_branch(&s, "codex/pins-compiler-cccccccc"));
        assert!(is_pin_branch(&s, "codex/pins-compiler-01e99ea5"));
        for b in [
            "codex/980-format-patterns",
            "codex/pins-compiler-",
            "codex/pins-compiler-cccccccc0",
            "codex/pins-compiler-zzzzzzzz",
            "pins-compiler-cccccccc",
        ] {
            assert!(!is_pin_branch(&s, b), "{b}");
        }
        // Every `{sha8}` is filled, with the same commit.
        let mut s = settings();
        s.pin_branch = "pins-{sha8}-compiler-{sha8}".into();
        let p = the_plan('b');
        let (branch, ..) = texts(&s, &p, &PinOpts::default()).unwrap();
        assert_eq!(branch, "codex/pins-cccccccc-compiler-cccccccc");
        assert!(is_pin_branch(&s, &branch));
        for b in [
            "codex/pins-cccccccc-compiler-dddddddd",
            "codex/pins-cccccccc-compiler-{sha8}",
            "codex/pins-cccccccc-compiler-",
        ] {
            assert!(!is_pin_branch(&s, b), "{b}");
        }
        // No placeholder: the name itself.
        s.pin_branch = "pins".into();
        assert!(is_pin_branch(&s, "codex/pins"));
        assert!(!is_pin_branch(&s, "codex/pins-cccccccc"));
        // A `{sha8}` in the prefix is literal, as `texts` writes it (r6 on #133).
        let mut s = settings();
        s.branch_prefix = "team-{sha8}/".into();
        let (branch, ..) = texts(&s, &the_plan('b'), &PinOpts::default()).unwrap();
        assert_eq!(branch, "team-{sha8}/pins-compiler-cccccccc");
        assert!(is_pin_branch(&s, &branch));
        for b in [
            "team-cccccccc/pins-compiler-cccccccc",
            "team-{sha8}/pins-compiler-zzzzzzzz",
            "team-{sha8}/pins-compiler-",
            "codex/pins-compiler-cccccccc",
        ] {
            assert!(!is_pin_branch(&s, b), "{b}");
        }
    }

    #[tokio::test]
    async fn a_branch_left_behind_is_moved_not_made_again() {
        let w = "hhenson/hgl-project";
        let b = "codex/pins-compiler-cccccccc";
        // Left by an earlier attempt: forced to the new commit, no `POST git/refs` (HTTP 422).
        let gh = FakeGh::default()
            .on(
                &format!("{w}/git/ref/heads/{b}"),
                &format!(
                    "{{\"ref\":\"refs/heads/{b}\",\"object\":{{\"sha\":\"{}\"}}}}",
                    sha('1')
                ),
            )
            .on("-X PATCH", "{}");
        point_branch(&gh, &Guard::new(None, None), w, b, &sha('2'))
            .await
            .unwrap();
        let calls = gh.calls();
        assert!(
            calls
                .iter()
                .any(|c| c.contains("-X PATCH") && c.contains(&format!("git/refs/heads/{b}"))),
            "{calls:?}"
        );
        assert!(!calls.iter().any(|c| c.contains("-X POST")), "{calls:?}");
        // r5's finding 7 on #257: a fast-forward only, never forced.
        let sent: Value = serde_json::from_str(&gh.inputs.lock().unwrap()[0].1).unwrap();
        assert_eq!(sent["force"], false, "{sent}");
        // One that does not fast-forward (a newer tip): refused, not overwritten.
        let gh = FakeGh::default()
            .on(&format!("{w}/git/ref/heads/{b}"), "{}")
            .fail("-X PATCH", "gh: Update is not a fast forward (HTTP 422)");
        let e = point_branch(&gh, &Guard::new(None, None), w, b, &sha('2'))
            .await
            .unwrap_err();
        assert!(e.to_string().contains("does not fast-forward"), "{e}");
        assert!(!gh.calls().iter().any(|c| c.contains("-X POST")));
        // Not there: made.
        let gh = FakeGh::default()
            .fail("git/ref/heads/", "gh: Not Found (HTTP 404)")
            .on("-X POST", "{}");
        point_branch(&gh, &Guard::new(None, None), w, b, &sha('2'))
            .await
            .unwrap();
        assert!(
            gh.calls()
                .iter()
                .any(|c| c.contains("-X POST") && c.contains("git/refs"))
        );
        // Any other failure stops it.
        let gh = FakeGh::default().fail("git/ref/heads/", "gh: Server Error (HTTP 502)");
        assert!(
            point_branch(&gh, &Guard::new(None, None), w, b, &sha('2'))
                .await
                .is_err()
        );
        assert_eq!(gh.calls().len(), 1);
    }

    /// r5's F7 at b8b0ef2b on #257: a branch an earlier attempt made (its pull request's
    /// creation failed) is reused when its tip is the commit a sync would make: one commit on
    /// `main`, only the pin paths changed, each at the commit wanted. Anything else is not.
    #[tokio::test]
    async fn a_branch_made_earlier_is_reused_only_when_it_is_the_commit_wanted() {
        let w = "hhenson/hgl-project";
        let branch = "codex/pins-compiler-cccccccc";
        let main = sha('a');
        let tip = sha('e');
        let tree = sha('c');
        for (parents, actual_tree, reused) in [
            (json!([{"sha": main}]), &tree, true),
            (json!([{"sha": main}]), &sha('d'), false),
            (json!([{"sha": sha('9')}]), &tree, false),
            (json!([{"sha": main}, {"sha": sha('9')}]), &tree, false),
        ] {
            let gh = FakeGh::default()
                .on(
                    &format!("{w}/git/ref/heads/{branch}"),
                    &json!({"object":{"sha":tip}}).to_string(),
                )
                .on(
                    &format!("{w}/git/commits/{tip}"),
                    &json!({"parents":parents,"tree":{"sha":actual_tree}}).to_string(),
                );
            assert_eq!(
                made_before(&gh, w, branch, &main, &tree).await.unwrap(),
                reused.then(|| tip.clone())
            );
        }
        let none = FakeGh::default().fail("git/ref/heads/", "gh: Not Found (HTTP 404)");
        assert_eq!(
            made_before(&none, w, branch, &main, &tree).await.unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn pins_current_requires_one_wrapper_revision() {
        let mut s = settings();
        let mut pin = s.pins[0].clone();
        pin.path = "left".into();
        s.pins = vec![pin.clone()];
        pin.path = "right".into();
        s.pins.push(pin);
        let old = sha('a');
        let new = format!("{}b", "a".repeat(39));
        let main = "hgl-project/git/ref/heads/main";
        let git_ref = |sha: &str| json!({"object": {"sha": sha}}).to_string();
        let sub = |c| json!({"type": "submodule", "sha": sha(c)}).to_string();

        for (right_at_old, main_after) in [('b', new.as_str()), ('c', &old), ('c', &new)] {
            let gh = FakeGh::default()
                .on("hgl-compiler/git/ref/heads/main", &git_ref(&sha('c')))
                .once(main, &git_ref(&old))
                .on(main, &git_ref(main_after))
                .on(&format!("hgl-project/contents/left?ref={old}"), &sub('c'))
                .on(
                    &format!("hgl-project/contents/right?ref={old}"),
                    &sub(right_at_old),
                )
                .on(&format!("hgl-project/contents/left?ref={new}"), &sub('b'))
                .on(&format!("hgl-project/contents/right?ref={new}"), &sub('c'))
                // A mutable ref sees left before the push and right after it.
                .on("hgl-project/contents/left?ref=main", &sub('c'))
                .on("hgl-project/contents/right?ref=main", &sub('c'))
                .on("hgl-project/pulls?state=open", "[]");
            let r = sync(&gh, &s, None, &PinOpts::default(), true)
                .await
                .unwrap();
            match (right_at_old, main_after == old) {
                ('b', _) => assert!(matches!(r, Synced::Would(_)), "{r:?}"),
                (_, true) => assert!(matches!(r, Synced::Current(_)), "{r:?}"),
                (_, false) => assert!(
                    matches!(&r, Synced::NotLanded(o) if o.kind() == Kind::Wait
                        && o.line.contains(&old) && o.line.contains(&new)),
                    "{r:?}"
                ),
            }
            let calls = gh.calls();
            let reads: Vec<_> = calls.iter().filter(|c| c.contains("/contents/")).collect();
            assert_eq!(reads.len(), 2, "{calls:?}");
            for path in ["left", "right"] {
                assert!(
                    reads
                        .iter()
                        .any(|c| c.ends_with(&format!("/{path}?ref={old}"))),
                    "{reads:?}"
                );
            }
            assert_eq!(
                calls.iter().filter(|c| c.ends_with(main)).count(),
                if right_at_old == 'b' { 1 } else { 2 },
                "{calls:?}"
            );
        }
    }

    #[tokio::test]
    async fn existing_pr_must_match_every_wanted_pin() {
        let s = settings();
        let sub = |c: char| format!("{{\"type\":\"submodule\",\"sha\":\"{}\"}}", sha(c));
        let make = |other: char| {
            FakeGh::default()
                .on(
                    "hgl-compiler/git/ref/heads/main",
                    &format!("{{\"object\":{{\"sha\":\"{}\"}}}}", sha('c')),
                )
                .on(
                    "hgl-project/git/ref/heads/main",
                    &json!({"object": {"sha": sha('a')}}).to_string(),
                )
                .on("hgl-compiler/contents/spec/hgl_spec", &sub('5'))
                .on("hgl-compiler/contents/spec/hgl_core", &sub('6'))
                .on("hgl-project/contents/hgl-compiler?ref=aaaaaaaa", &sub('b'))
                .on("hgl-project/contents/hgl_spec?ref=aaaaaaaa", &sub('5'))
                .on("hgl-project/contents/hgl_core?ref=aaaaaaaa", &sub('6'))
                .on(
                    "hgl-project/pulls?state=open",
                    &format!("[{{\"number\":7,\"head\":{{\"sha\":\"{}\"}}}}]", sha('d')),
                )
                .on("hgl-project/contents/hgl-compiler?ref=dddddddd", &sub('c'))
                .on("hgl-project/contents/hgl_spec?ref=dddddddd", &sub(other))
                .on("hgl-project/contents/hgl_core?ref=dddddddd", &sub('6'))
        };
        let matching = sync(&make('5'), &s, None, &PinOpts::default(), true)
            .await
            .unwrap();
        assert!(
            matching
                .line()
                .contains("would land the open pin pull request")
        );
        let stale = sync(&make('4'), &s, None, &PinOpts::default(), true)
            .await
            .unwrap_err();
        assert!(stale.to_string().contains("stale or missing pin hgl_spec"));
    }

    #[tokio::test]
    async fn dry_run_reads_only() {
        let s = settings();
        let sub = |c: char| format!("{{\"type\":\"submodule\",\"sha\":\"{}\"}}", sha(c));
        let gh = crate::exec::ReadOnly(
            FakeGh::default()
                .on(
                    "hgl-compiler/git/ref/heads/main",
                    &format!("{{\"object\":{{\"sha\":\"{}\"}}}}", sha('c')),
                )
                .on(
                    "hgl-project/git/ref/heads/main",
                    &json!({"object": {"sha": sha('a')}}).to_string(),
                )
                .on("hgl-compiler/contents/spec/hgl_spec", &sub('5'))
                .on("hgl-compiler/contents/spec/hgl_core", &sub('6'))
                .on("hgl-project/contents/hgl-compiler", &sub('b'))
                .on("hgl-project/contents/hgl_spec", &sub('5'))
                .on("hgl-project/contents/hgl_core", &sub('6'))
                .on("hgl-project/pulls?state=open", "[]"),
        );
        let r = sync(&gh, &s, None, &PinOpts::default(), true)
            .await
            .unwrap();
        assert!(
            matches!(&r, Synced::Would(l) if l.contains("would open \"Pin the compiler at cccccccc\"")),
            "{r:?}"
        );
        assert!(
            gh.0.calls()
                .iter()
                .any(|c| c.contains("contents/spec/hgl_spec?ref=cccccccc"))
        );
    }
}
