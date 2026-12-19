//! The base of a pull-request build whose requester named none (hgl-ai#2497).
//!
//! With no base nothing is compared, so path selection is `unavailable` and every step
//! runs. Submission sets the base to the default branch's head instead, so every builder,
//! whatever its version, gets a job it can select steps for. `--base none` keeps the old
//! behaviour on purpose; a pull-request build whose default cannot be read is refused.

use hgl_ai_proto::build::BuildJob;

/// The keyword of `build run --base` that asks for no base on purpose.
pub const NO_BASE: &str = "none";

/// The default branch and its head when the request was admitted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefaultBase {
    pub branch: String,
    pub sha: String,
}

impl DefaultBase {
    /// The line submission prints: `base: main <sha> (defaulted)`.
    pub fn line(&self) -> String {
        format!("base: {} {} (defaulted)", self.branch, self.sha)
    }
}

/// The default branch and its head from `git ls-remote --symref REMOTE HEAD`:
/// `ref: refs/heads/main<TAB>HEAD`, then `<sha><TAB>HEAD`. Anything else is `None`.
pub fn parse_default_head(out: &str) -> Option<DefaultBase> {
    let mut branch = None;
    let mut sha = None;
    for line in out.lines() {
        let (left, name) = line.split_once('\t')?;
        if name != "HEAD" {
            continue;
        }
        if let Some(r) = left.strip_prefix("ref: ") {
            branch = Some(r.strip_prefix("refs/heads/")?.to_owned());
        } else {
            sha = Some(left.to_owned());
        }
    }
    let (branch, sha) = (branch?, sha?);
    hgl_ai_proto::check_head(&sha).ok()?;
    hgl_ai_proto::build::check_base(&branch).ok()?;
    Some(DefaultBase { branch, sha })
}

/// Whether `job` would compare nothing for want of a base: an ordinary pushed build with
/// no base, naming a pull request or built off the default branch. A gate, a named-step,
/// full, measurement, worktree or projected job is no such job.
pub fn wants_base(job: &BuildJob, off_default_branch: bool) -> bool {
    job.base.is_none()
        && job.verdict.is_none()
        && !job.full
        && !job.measurement
        && job.steps.is_none()
        && job.worktree_trigger.is_none()
        && !job.worktree
        && job.source.is_none()
        && job.train_base.is_empty()
        && (job.issue > 0 || off_default_branch)
}

/// Admit `job`'s base: set it to `default`'s head where [`wants_base`] holds, and say which
/// was chosen. A head that is the default branch's own head, with no pull request, is a
/// build of that branch and keeps none; a pull request at that head takes it (nothing
/// changed, so path-filtered steps are unrelated). Err: a pull-request build that still
/// has no base, which is refused rather than run in full. `seat`: a seat is refused a
/// base-less pull-request build anyway (hgl-ai#2471), so it is not offered `--base none`.
pub fn admit_base(
    job: &mut BuildJob,
    off_default_branch: bool,
    default: Option<DefaultBase>,
    seat: bool,
) -> Result<Option<DefaultBase>, String> {
    if !wants_base(job, off_default_branch) {
        return Ok(None);
    }
    match default {
        Some(d) if d.sha == job.head && job.issue == 0 => Ok(None),
        Some(d) => {
            job.base = Some(d.sha.clone());
            Ok(Some(d))
        }
        None if job.issue > 0 => Err(format!(
            "refused: a build of {} #{} with no base would run every step unselected, and its \
             default branch's head could not be read; give `--base main` (or the base it \
             merges onto), or {}",
            job.repo,
            job.issue,
            if seat {
                "name the steps with `--steps`".to_owned()
            } else {
                format!("`--base {NO_BASE}` to run every step on purpose")
            }
        )),
        None => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAIN: &str = "1111111111111111111111111111111111111111";
    const HEAD: &str = "2222222222222222222222222222222222222222";

    fn job() -> BuildJob {
        BuildJob {
            measurement: false,
            train_base: Vec::new(),
            v: hgl_ai_proto::build::BUILD_VERSION,
            id: "20261219-140000-abcdef".into(),
            repo: "hgl-ai".into(),
            head: HEAD.into(),
            base: None,
            issue: 2497,
            steps: None,
            recipe_rev: Some(3),
            keep_going: false,
            cold: false,
            worktree: false,
            worktree_trigger: None,
            source: None,
            verdict: None,
            full: false,
            at_ready: false,
            reply_to: hgl_ai_proto::build::reply_seat("20261219-140000-abcdef").unwrap(),
            notify: None,
            requester: "seat@host".into(),
        }
    }

    fn main() -> DefaultBase {
        DefaultBase {
            branch: "main".into(),
            sha: MAIN.into(),
        }
    }

    #[test]
    fn the_default_head_is_read_from_ls_remote_symref() {
        let out = format!("ref: refs/heads/main\tHEAD\n{MAIN}\tHEAD\n");
        assert_eq!(parse_default_head(&out), Some(main()));
        for bad in [
            String::new(),
            format!("{MAIN}\tHEAD\n"),
            "ref: refs/heads/main\tHEAD\n".into(),
            format!("ref: refs/tags/v1\tHEAD\n{MAIN}\tHEAD\n"),
            "ref: refs/heads/main\tHEAD\nnot-a-sha\tHEAD\n".into(),
            format!("ref: refs/heads/-x\tHEAD\n{MAIN}\tHEAD\n"),
            format!("ref: refs/heads/main HEAD\n{MAIN} HEAD\n"),
        ] {
            assert_eq!(parse_default_head(&bad), None, "{bad:?}");
        }
        assert_eq!(main().line(), format!("base: main {MAIN} (defaulted)"));
    }

    #[test]
    fn a_base_less_pull_request_build_takes_the_default_head() {
        let mut j = job();
        assert_eq!(
            admit_base(&mut j, false, Some(main()), false),
            Ok(Some(main()))
        );
        assert_eq!(j.base.as_deref(), Some(MAIN));
        // Off the default branch with no pull request too.
        let mut j = job();
        j.issue = 0;
        assert_eq!(
            admit_base(&mut j, true, Some(main()), false),
            Ok(Some(main()))
        );
        assert_eq!(j.base.as_deref(), Some(MAIN));
    }

    #[test]
    fn a_named_base_and_jobs_that_are_not_iteration_builds_keep_theirs() {
        let cases: [fn(&mut BuildJob); 9] = [
            |j| j.base = Some("release".into()),
            |j| j.verdict = Some("linux".into()),
            |j| j.full = true,
            |j| j.measurement = true,
            |j| j.steps = Some(vec!["fmt".into()]),
            |j| j.worktree = true,
            |j| j.worktree_trigger = Some(hgl_ai_proto::build::Trigger::Manual),
            |j| j.source = Some("/src".into()),
            |j| j.train_base = vec![MAIN.into(), HEAD.into()],
        ];
        for (i, set) in cases.iter().enumerate() {
            let mut j = job();
            set(&mut j);
            let before = j.clone();
            assert_eq!(
                admit_base(&mut j, true, Some(main()), false),
                Ok(None),
                "case {i}"
            );
            assert_eq!(j, before, "case {i}");
        }
        // The default branch itself, with no pull request, is a full build as before.
        let mut j = job();
        j.issue = 0;
        assert_eq!(admit_base(&mut j, false, Some(main()), false), Ok(None));
        assert_eq!(admit_base(&mut j, false, None, false), Ok(None));
        assert_eq!(j.base, None);
        // The default branch's own head, with no pull request, is a build of that branch.
        let mut j = job();
        (j.head, j.issue) = (MAIN.into(), 0);
        assert_eq!(admit_base(&mut j, true, Some(main()), false), Ok(None));
        assert_eq!(j.base, None);
    }

    /// r26: a pull request at the default branch's head is never sent base-less.
    #[test]
    fn a_pull_request_at_the_default_head_takes_it_as_its_base() {
        for off in [false, true] {
            let mut j = job();
            j.head = MAIN.into();
            assert_eq!(
                admit_base(&mut j, off, Some(main()), false),
                Ok(Some(main()))
            );
            assert_eq!(j.base.as_deref(), Some(MAIN));
        }
    }

    #[test]
    fn a_pull_request_build_with_no_readable_default_is_refused() {
        let mut j = job();
        let why = admit_base(&mut j, true, None, false).unwrap_err();
        assert!(
            why.starts_with("refused: a build of hgl-ai #2497 with no base"),
            "{why}"
        );
        assert!(
            why.contains("`--base main`") && why.contains("`--base none`"),
            "{why}"
        );
        assert_eq!(j.base, None);
        // A seat, refused `--base none` anyway (hgl-ai#2471), is offered the steps instead.
        let why = admit_base(&mut j, true, None, true).unwrap_err();
        assert!(
            why.contains("`--base main`") && why.contains("`--steps`"),
            "{why}"
        );
        assert!(!why.contains("--base none"), "{why}");
        // Off the default branch with no pull request it runs as before.
        j.issue = 0;
        assert_eq!(admit_base(&mut j, true, None, false), Ok(None));
    }
}
