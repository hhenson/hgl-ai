//! Local Windows builder storage. Keep each checked directory open without
//! delete sharing for as long as a caller uses a path below it.
#[path = "job.rs"]
pub mod job;
pub mod prepared;

pub use hgl_ai_kit::windows::Claim;
use hgl_ai_kit::windows::{Directory, Lock};
use std::{
    io::{self, Read},
    path::Path,
    process::ExitStatus,
};

/// Root leadership and individual build ownership have independent lifetimes
/// (#4955). A draining builder retains each build until publication and
/// checkout release, even after giving up intake.
pub struct BuilderRoot {
    root: Directory,
    live: Directory,
}

impl BuilderRoot {
    pub fn open(root: &Path) -> io::Result<Self> {
        let root = Directory::open(root, true)?;
        let live = Directory::open(&root.path().join("live"), true)?;
        Ok(Self { root, live })
    }

    pub fn try_lead(&self) -> io::Result<Option<Claim<'_>>> {
        self.root.claim("builder.lock", false)
    }

    pub fn try_build(&self, id: &str) -> io::Result<Option<Claim<'_>>> {
        crate::build::check_build_id(id).map_err(io::Error::other)?;
        self.live.claim(id, false)
    }

    pub fn lead(&self) -> io::Result<Claim<'_>> {
        Ok(self
            .root
            .claim("builder.lock", true)?
            .expect("blocking lock"))
    }

    pub fn build(&self, id: &str) -> io::Result<Claim<'_>> {
        crate::build::check_build_id(id).map_err(io::Error::other)?;
        Ok(self.live.claim(id, true)?.expect("blocking lock"))
    }
}

/// A prepared tree can also be used outside a service root by build-one.
/// Lock in the tree so aliases and different roots agree on the same file.
pub struct Checkout {
    lock: Lock,
    tree: Directory,
}

impl Checkout {
    pub fn try_open(tree: &Path) -> io::Result<Option<Self>> {
        Self::acquire(tree, false)
    }

    pub fn open(tree: &Path) -> io::Result<Self> {
        Ok(Self::acquire(tree, true)?.expect("blocking lock"))
    }

    fn acquire(tree: &Path, wait: bool) -> io::Result<Option<Self>> {
        let tree = Directory::open(tree, false)?;
        let Some(lock) = tree.lock(".hgl-ai-checkout.lock", wait)? else {
            return Ok(None);
        };
        if lock.file().metadata()?.len() != 0 {
            return Err(io::Error::other("previous checkout cleanup unconfirmed"));
        }
        Ok(Some(Self { lock, tree }))
    }

    // Pin the recipe through worker cleanup. Keep the pin inside the checkout
    // borrow so the next holder can replace the recipe as soon as it acquires.
    fn with_step<T>(
        &mut self,
        name: &str,
        run: impl FnOnce(&mut Self, &crate::Step) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        let mut file = self.tree.read("recipe.toml")?;
        let mut text = String::new();
        file.read_to_string(&mut text)?;
        let recipe = crate::Recipe::parse(&text).map_err(crate::RecipeError::told)?;
        let step = crate::powershell::select(&recipe, name)?;
        run(self, step)
    }

    /// Leave a marker if the supervisor itself dies or cannot confirm cleanup.
    pub fn supervise<T>(&mut self, run: impl FnOnce() -> anyhow::Result<T>) -> anyhow::Result<T> {
        self.lock.file().set_len(1)?;
        let value = run()?;
        self.lock.file().set_len(0)?;
        Ok(value)
    }
}

/// What the fetch service sets for each step, for the recipe's variables to refer to.
const STEP_ENV: [&str; 5] = [
    "HGL_AI_BUILD_ID",
    "HGL_AI_SRC",
    "HGL_AI_BUILD_DIR",
    "CARGO_TARGET_DIR",
    "CARGO_BUILD_BUILD_DIR",
];

/// The supervisor owns the checkout and has assigned this process to the job.
pub fn run_in_job(
    tree: &Path,
    name: &str,
    jobs: Option<std::num::NonZeroUsize>,
) -> anyhow::Result<ExitStatus> {
    let tree = Directory::open(tree, false)?;
    let mut text = String::new();
    tree.read("recipe.toml")?.read_to_string(&mut text)?;
    let jobs = jobs.map_or_else(
        || prepared::hub::LiveStepWidth::new().reread(),
        std::num::NonZeroUsize::get,
    );
    let known = STEP_ENV
        .iter()
        .filter_map(|key| Some(((*key).to_owned(), std::env::var(key).ok()?)))
        .collect();
    let mut cmd = crate::powershell::plan_with_jobs(tree.path(), &text, name, jobs, known)?;
    let cwd = cmd.get_current_dir().expect("PowerShell plan sets cwd");
    anyhow::ensure!(cwd.starts_with(tree.path()), "cwd outside checkout");
    let _cwd = Directory::open(cwd, false)?;
    Ok(cmd.status()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_kit::windows::validate;
    use std::fs;

    const FIRST: &str = "20261227-010203-abcdef";
    const SECOND: &str = "20261227-010204-123456";

    #[test]
    fn prepared_step_releases_recipe_before_checkout_and_build_claim() {
        let dir = tempfile::tempdir().unwrap();
        let root = BuilderRoot::open(&dir.path().join("builder")).unwrap();
        let build = root.try_build(FIRST).unwrap().unwrap();
        let path = dir.path().join("recipe.toml");
        let replacement = dir.path().join("next.toml");
        fs::write(&replacement, "new").unwrap();
        fs::write(
            &path,
            r#"
repo = "tiny"
[[step]]
name = "one"
run = "exit 0"
[[step]]
name = "two"
memcap_gb = 2
run.windows = "exit 0"
"#,
        )
        .unwrap();
        let mut checkout = Checkout::open(dir.path()).unwrap();
        assert!(checkout.with_step("missing", |_, _| Ok(())).is_err());
        assert_eq!(
            checkout
                .with_step("one", |_, step| Ok(step.memcap_bytes()))
                .unwrap(),
            crate::recipe::DEFAULT_MEMCAP_GB << 30
        );
        checkout
            .with_step("two", |held, step| {
                assert_eq!(step.memcap_bytes(), 2 << 30);
                held.supervise(|| {
                    assert!(fs::write(&path, "new").is_err());
                    assert!(fs::remove_file(&path).is_err());
                    Ok(())
                })
            })
            .unwrap();
        // The recipe must already be writable before the checkout unlocks.
        fs::File::options().write(true).open(&path).unwrap();
        drop(checkout);
        let _next = Checkout::try_open(dir.path()).unwrap().unwrap();
        fs::rename(replacement, &path).unwrap();
        assert!(root.try_build(FIRST).unwrap().is_none());
        drop(build);
        assert!(root.try_build(FIRST).unwrap().is_some());
    }

    #[test]
    fn a_pinned_checkout_allows_output_but_failed_cleanup_blocks_reuse() {
        let dir = tempfile::tempdir().unwrap();
        let mut checkout = Checkout::try_open(dir.path()).unwrap().unwrap();
        let out = dir.path().join("out");
        fs::create_dir(&out).unwrap();
        fs::write(out.join("artifact"), b"output").unwrap();
        checkout.supervise(|| Ok(())).unwrap();
        drop(checkout);

        let mut next = Checkout::try_open(dir.path()).unwrap().unwrap();
        assert!(
            next.supervise::<()>(|| anyhow::bail!("cleanup failed"))
                .is_err()
        );
        drop(next);
        assert!(Checkout::try_open(dir.path()).is_err());
    }

    #[test]
    fn handover_leaves_build_and_checkout_with_the_draining_builder() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("build root").join("lane");
        let tree = dir.path().join("prepared tree");
        fs::create_dir(&tree).unwrap();
        let old = BuilderRoot::open(&path).unwrap();
        let lead = old.try_lead().unwrap().unwrap();
        let build = old.try_build(FIRST).unwrap().unwrap();
        let checkout = Checkout::try_open(&tree).unwrap().unwrap();

        let next = BuilderRoot::open(&path).unwrap();
        assert!(next.try_lead().unwrap().is_none());
        drop(lead);
        let _new_lead = next.try_lead().unwrap().unwrap();
        let _other = next.try_build(SECOND).unwrap().unwrap();
        assert!(next.try_build(FIRST).unwrap().is_none());
        assert!(Checkout::try_open(&tree).unwrap().is_none());
        assert!(fs::remove_file(path.join("live").join(FIRST)).is_err());
        assert!(fs::rename(&tree, dir.path().join("moved")).is_err());

        drop(checkout);
        let _again = Checkout::try_open(&tree).unwrap().unwrap();
        assert!(next.try_build(FIRST).unwrap().is_none());
        drop(build);
        let _recovered = next.try_build(FIRST).unwrap().unwrap();
    }

    #[test]
    fn rejects_ambiguous_names_before_opening_or_creating_anything() {
        for name in [
            r"C:relative",
            r"\rooted",
            r"\\host\share",
            r"\\.\C:\path",
            r"..\outside",
            "trailing.",
            "trailing ",
            "file:stream",
            r"sub\Nul.txt",
            "Com¹",
        ] {
            assert!(validate(Path::new(name)).is_err(), "{name}");
        }
        let dir = tempfile::tempdir().unwrap();
        let root = BuilderRoot::open(dir.path()).unwrap();
        for id in [r"..\builder.lock", "CON", "bad:stream", "process.1.1"] {
            assert!(root.try_build(id).is_err(), "{id}");
        }
        assert_eq!(fs::read_dir(dir.path().join("live")).unwrap().count(), 0);
    }
}
