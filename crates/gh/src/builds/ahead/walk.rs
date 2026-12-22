//! Walk a queue's projected bases. Each step depends only on its two commits, so a queue
//! that changes behind a place, or returns to an earlier order, repeats none of the work
//! before it (hgl-ai#3047).
use super::*;
use crate::gate::release::Cut;
use crate::land::history::Step;

/// What one place needs of Git and the recipe.
pub(super) trait Merges {
    /// The root tree of the commit `main` (hgl-ai#2932); `None`: not read.
    async fn root(&self, main: &str) -> Option<String>;
    /// The tree of `head` merged onto `base`; `None`: a conflict.
    async fn landing_tree(&self, base: &str, head: &str) -> Result<Option<String>>;
    async fn cut(&self, base: &str, head: &str) -> Result<Cut>;
    /// Whether every path is exempt; `None`: not read.
    async fn skips(&self, base: &str, head: &str) -> Result<Option<bool>>;
    /// The base behind `head`.
    async fn step(&self, base: &str, head: &str) -> Result<Step>;
}

/// The merges read from a scratch repository that holds main and every head.
pub(super) struct Scratch<'a> {
    pub path: &'a std::path::Path,
    pub bus: &'a Bus,
    pub repo: &'a str,
    pub recipe: u64,
    pub patterns: &'a [regex::Regex],
}

impl Scratch<'_> {
    fn url(&self) -> Result<&str> {
        self.path
            .to_str()
            .ok_or_else(|| invalid("invalid Git scratch path"))
    }
}

impl Merges for Scratch<'_> {
    async fn root(&self, main: &str) -> Option<String> {
        // What a commit merges onto itself.
        self.landing_tree(main, main).await.ok().flatten()
    }

    async fn landing_tree(&self, base: &str, head: &str) -> Result<Option<String>> {
        Ok(match history::merge_tree(self.path, base, head).await? {
            Prediction::Clean(tree) => Some(tree),
            _ => None,
        })
    }

    async fn cut(&self, base: &str, head: &str) -> Result<Cut> {
        crate::gate::release::position_cut(
            self.bus,
            self.url()?,
            self.repo,
            head,
            base,
            self.recipe,
        )
        .await
    }

    async fn skips(&self, base: &str, head: &str) -> Result<Option<bool>> {
        history::skips_paths_read(self.url()?, base, head, self.patterns).await
    }

    async fn step(&self, base: &str, head: &str) -> Result<Step> {
        Step::take(self.path, base, head).await
    }
}

#[derive(Default)]
struct Place {
    tree: Option<Option<String>>,
    cut: Option<Cut>,
    skips: Option<bool>,
    step: Option<Step>,
}

/// The places walked in one scratch repository, by base and head. Failed reads, an unread
/// path comparison and a release cut that could not be classified are not kept.
#[derive(Default)]
pub(crate) struct Walked {
    /// The recipe revision and skip paths the classifications were read under.
    policy: (u64, Vec<String>),
    /// The root tree of each main walked from.
    roots: BTreeMap<String, String>,
    places: BTreeMap<(String, String), Place>,
}

impl Walked {
    /// Orders can keep changing on one main. Start again rather than grow.
    const MOST: usize = 4096;

    pub(super) fn under(&mut self, recipe: u64, patterns: &[regex::Regex]) -> &mut Self {
        let policy = (recipe, patterns.iter().map(ToString::to_string).collect());
        if self.policy != policy || self.places.len() > Self::MOST {
            self.places.clear();
            self.roots.clear();
            self.policy = policy;
        }
        self
    }

    /// Add the buildable prefix of `heads` on `main` to `report`.
    pub(super) async fn walk(
        &mut self,
        merges: &impl Merges,
        repo: &str,
        main: &str,
        heads: Vec<(u64, String)>,
        report: &mut Report,
    ) -> Result<()> {
        if heads.is_empty() {
            return Ok(());
        }
        // Only a proof for reuse: unread, the ordinary gate still judges the positions.
        if !self.roots.contains_key(main)
            && let Some(root) = merges.root(main).await
        {
            self.roots.insert(main.to_owned(), root);
        }
        let mut base_tree = self.roots.get(main).cloned();
        let mut base = main.to_owned();
        let mut parts: Vec<String> = Vec::new();
        let mut ahead: Vec<Part> = Vec::new();
        let mut heads = heads.into_iter().peekable();
        while let Some((pr, head)) = heads.next() {
            if parts.len() > MAX_TRAIN_BASE {
                report.stopped = Some(format!(
                    "{repo} #{pr}: projected base exceeds {MAX_TRAIN_BASE} parts"
                ));
                break;
            }
            let place = self.places.entry((base.clone(), head.clone())).or_default();
            let tree = match &place.tree {
                Some(tree) => tree.clone(),
                None => place
                    .tree
                    .insert(merges.landing_tree(&base, &head).await?)
                    .clone(),
            };
            let Some(tree) = tree else {
                report.stopped = Some(format!("{repo} #{pr}: merge conflict on {base}"));
                break;
            };
            let cut = match &place.cut {
                Some(cut) => cut.clone(),
                None => {
                    let cut = merges.cut(&base, &head).await?;
                    if !matches!(cut, Cut::Unknown(_)) {
                        place.cut = Some(cut.clone());
                    }
                    cut
                }
            };
            let skip = cut == Cut::No
                && match place.skips {
                    Some(skips) => skips,
                    // An unread comparison exempts nothing in this walk.
                    None => {
                        place.skips = merges.skips(&base, &head).await?;
                        place.skips == Some(true)
                    }
                };
            let pos = Position {
                pr,
                head,
                base: base.clone(),
                tree,
                base_tree: base_tree.clone(),
                parts: parts.clone(),
                base_main: (!ahead.is_empty()).then(|| main.to_owned()),
                ahead: ahead.clone(),
                skip,
                release: Some(cut),
                states: Vec::new(),
            };
            // The builder replays predecessor merges head-first. Even a clean
            // replay can differ from the base-first landing (e.g. merge=union).
            // Keep this PR's build but never give that base to a follower.
            if let Some((next, _)) = heads.peek() {
                let step = match &place.step {
                    Some(step) => step,
                    None => place.step.insert(merges.step(&base, &pos.head).await?),
                };
                let agrees = match &step.prediction {
                    Prediction::Contained => true,
                    Prediction::Clean(projected) => *projected == pos.tree,
                    Prediction::Conflict(_) => false,
                };
                if !agrees {
                    report.stopped = Some(format!(
                        "{repo} #{next}: projected base after #{pr} differs from its landing tree"
                    ));
                    report.positions.push(pos);
                    break;
                }
                step.apply(&pos.head, &mut base, &mut parts);
                // They agree: the next base's root is the tree this place lands.
                base_tree = Some(pos.tree.clone());
            }
            ahead.push(Part {
                pr,
                head: pos.head.clone(),
            });
            report.positions.push(pos);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::forgejo::Fixture;
    use sha2::{Digest, Sha256};
    use std::cell::RefCell;
    use tokio::time::{Instant, advance};

    fn id(parts: &[&str]) -> String {
        hex::encode(&Sha256::digest(parts.join(" "))[..20])
    }

    fn head(pr: u64) -> String {
        id(&["head", &pr.to_string()])
    }

    /// Merges that always apply, a second of virtual time each.
    #[derive(Default)]
    struct Scripted(RefCell<BTreeMap<&'static str, usize>>);

    impl Scripted {
        async fn work(&self, call: &'static str) {
            *self.0.borrow_mut().entry(call).or_default() += 1;
            advance(Duration::from_secs(1)).await;
        }

        /// Roots, trees, cuts, skips and steps since the last look at them.
        fn made(&self) -> [usize; 5] {
            let made = self.0.take();
            ["root", "tree", "cut", "skip", "step"]
                .map(|call| made.get(call).copied().unwrap_or_default())
        }
    }

    impl Merges for Scripted {
        async fn root(&self, main: &str) -> Option<String> {
            self.work("root").await;
            Some(id(&["root", main]))
        }
        async fn landing_tree(&self, base: &str, head: &str) -> Result<Option<String>> {
            self.work("tree").await;
            Ok(Some(id(&["tree", base, head])))
        }
        async fn cut(&self, _: &str, _: &str) -> Result<Cut> {
            self.work("cut").await;
            Ok(Cut::No)
        }
        async fn skips(&self, _: &str, _: &str) -> Result<Option<bool>> {
            self.work("skip").await;
            Ok(Some(false))
        }
        async fn step(&self, base: &str, head: &str) -> Result<Step> {
            self.work("step").await;
            Ok(Step::clean(
                id(&["tree", base, head]),
                id(&["commit", base, head]),
            ))
        }
    }

    /// hgl-ai#3047: 20 open pull requests and a queue that changes twice.
    #[tokio::test(start_paused = true)]
    async fn a_queue_that_changes_twice_repeats_no_unchanged_work() {
        let fx = Fixture::new(&["demo"]);
        fx.api.set(|r| {
            for pr in 1..=20 {
                r.pull(pr, &head(pr));
            }
        });
        let main = id(&["main"]);
        let git = Scripted::default();
        let mut walked = Walked::default();
        let mut read = BTreeMap::new();
        // #20 joins behind the rest, then a hold takes #15 out.
        for (queue, made) in [
            ((1..=19).collect::<Vec<u64>>(), [1, 19, 19, 19, 18]),
            ((1..=20).collect(), [0, 1, 1, 1, 1]),
            ((1..=20).filter(|pr| *pr != 15).collect(), [0, 5, 5, 5, 4]),
            // Unchanged, and back to an order walked before.
            ((1..=20).filter(|pr| *pr != 15).collect(), [0; 5]),
            ((1..=20).collect(), [0; 5]),
        ] {
            let targets: Vec<Target> = queue
                .iter()
                .map(|&pr| Target {
                    pr,
                    expected: Some(head(pr)),
                })
                .collect();
            let started = Instant::now();
            let (heads, mut report) = fx
                .run(async {
                    let forge = crate::forge::for_repo(&fx.gh, &fx.s, "demo")?;
                    pins(&forge, "demo", &targets, &mut read).await
                })
                .await
                .unwrap();
            walked
                .under(1, &[])
                .walk(&git, "demo", &main, heads.clone(), &mut report)
                .await
                .unwrap();
            assert_eq!(git.made(), made, "{queue:?}");
            let work = made.iter().sum::<usize>() as u64;
            assert_eq!(started.elapsed(), Duration::from_secs(work));
            // What is kept gives the projection a fresh walk gives.
            let mut fresh = Report::default();
            Walked::default()
                .walk(&Scripted::default(), "demo", &main, heads, &mut fresh)
                .await
                .unwrap();
            assert_eq!(report.positions, fresh.positions);
            assert_eq!(report.positions.len(), queue.len());
            // Each base's root is what the place before it lands (hgl-ai#2932).
            let mut root = id(&["root", &main]);
            for pos in &report.positions {
                assert_eq!(pos.base_tree.as_ref(), Some(&root), "#{}", pos.pr);
                root.clone_from(&pos.tree);
            }
        }
        let reads = fx.api.calls();
        for pr in 1..=20 {
            let path = format!("/pulls/{pr}");
            let n = reads.iter().filter(|c| c.path.ends_with(&path)).count();
            assert_eq!(n, 1, "#{pr} is read once in one look");
        }

        // Another recipe or main is other work.
        let queue = || (1..=3).map(|pr| (pr, head(pr))).collect::<Vec<_>>();
        for (recipe, main, made) in [
            (2, &main, [1, 3, 3, 3, 2]),
            (2, &id(&["moved"]), [1, 3, 3, 3, 2]),
        ] {
            walked
                .under(recipe, &[])
                .walk(&git, "demo", main, queue(), &mut Report::default())
                .await
                .unwrap();
            assert_eq!(git.made(), made);
        }
    }

    #[tokio::test]
    async fn a_failed_or_unclassified_read_is_asked_again() {
        struct Failing(RefCell<Vec<Result<Cut>>>);
        impl Merges for Failing {
            async fn root(&self, _: &str) -> Option<String> {
                None
            }
            async fn landing_tree(&self, _: &str, _: &str) -> Result<Option<String>> {
                Ok(Some("tree".into()))
            }
            async fn cut(&self, _: &str, _: &str) -> Result<Cut> {
                self.0.borrow_mut().pop().unwrap()
            }
            async fn skips(&self, _: &str, _: &str) -> Result<Option<bool>> {
                Ok(Some(false))
            }
            async fn step(&self, _: &str, _: &str) -> Result<Step> {
                unreachable!("nothing follows the only place")
            }
        }
        let git = Failing(RefCell::new(vec![
            Ok(Cut::Yes),
            Ok(Cut::Unknown("unread".into())),
            Err(invalid("hub unreachable")),
        ]));
        let mut walked = Walked::default();
        let mut cuts = Vec::new();
        for _ in 0..4 {
            let mut report = Report::default();
            let walk = walked.walk(&git, "demo", "main", vec![(7, head(7))], &mut report);
            let read = walk.await.is_ok();
            let release = report.positions.pop().and_then(|pos| pos.release);
            assert_eq!(read, release.is_some());
            cuts.push(release);
        }
        assert_eq!(
            cuts,
            [
                None,
                Some(Cut::Unknown("unread".into())),
                Some(Cut::Yes),
                Some(Cut::Yes)
            ]
        );
    }

    /// One failed diff of an exempt head must not outlive its walk.
    #[tokio::test]
    async fn an_unread_path_comparison_is_asked_again() {
        struct Diffs(RefCell<Vec<Option<bool>>>);
        impl Merges for Diffs {
            async fn root(&self, _: &str) -> Option<String> {
                None
            }
            async fn landing_tree(&self, _: &str, _: &str) -> Result<Option<String>> {
                Ok(Some("tree".into()))
            }
            async fn cut(&self, _: &str, _: &str) -> Result<Cut> {
                Ok(Cut::No)
            }
            async fn skips(&self, _: &str, _: &str) -> Result<Option<bool>> {
                Ok(self.0.borrow_mut().pop().unwrap())
            }
            async fn step(&self, _: &str, _: &str) -> Result<Step> {
                unreachable!("nothing follows the only place")
            }
        }
        for read in [true, false] {
            let git = Diffs(RefCell::new(vec![Some(read), None]));
            let mut walked = Walked::default();
            // Unread, then read, then kept.
            for skip in [false, read, read] {
                let mut report = Report::default();
                walked
                    .walk(&git, "demo", "main", vec![(7, head(7))], &mut report)
                    .await
                    .unwrap();
                assert_eq!(report.positions[0].skip, skip);
            }
        }
    }
}
