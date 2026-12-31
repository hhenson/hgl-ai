//! The pins of the commit that is built (hgl-ai#4140). A gate and a Ready build take the
//! `rev` of a `[[git]]` entry from it, as they do its source, and the rest of
//! `recipe.toml` from main (docs/recipes.md, "The pins of a build").
use super::Lane;
use crate::{
    Recipe,
    exec::{Cancel, Executor, HostFault, Out, Workspace},
};
use anyhow::{Context, Result, ensure};

/// In the build's log directory: each pin that is not main's. No step has this name, and
/// the log of each ends in `.log`.
pub(crate) const LOG: &str = "@pins.txt";
const MAIN: &str = "refs/heads/main";

/// A pin with another `rev` in the commit than on main.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Pin {
    name: String,
    repo: String,
    main: String,
    used: String,
}

/// The pinned commit is not on main of its repository. The same build can pass later.
#[derive(Debug, thiserror::Error)]
#[error("Git dependency {name}: {rev} is not in the history of main of {repo}")]
struct NotLanded {
    name: String,
    repo: String,
    rev: String,
}

/// The entries that both recipes have, by name and repository, with another `rev`.
pub(super) fn moved(landed: &Recipe, commit: &Recipe) -> Vec<Pin> {
    let landed = landed.git_dependencies.iter();
    landed
        .filter_map(|main| {
            let own = commit.git_dependencies.iter();
            let own = own
                .filter(|own| own.name == main.name && own.repo == main.repo)
                .find(|own| own.rev != main.rev)?;
            Some(Pin {
                name: main.name.clone(),
                repo: main.repo.clone(),
                main: main.rev.clone(),
                used: own.rev.clone(),
            })
        })
        .collect()
}

/// Put the revisions of the commit into the recipe of main, and change nothing else of it.
pub(super) fn take(recipe: &mut Recipe, pins: &[Pin]) {
    for dep in &mut recipe.git_dependencies {
        if let Some(pin) = pins.iter().find(|pin| pin.name == dep.name) {
            dep.rev = pin.used.clone();
        }
    }
}

pub(super) fn log(pins: &[Pin]) -> String {
    let line = |pin: &Pin| {
        format!(
            "{} ({}): main has {}, this build uses {}\n",
            pin.name, pin.repo, pin.main, pin.used
        )
    };
    pins.iter().map(line).collect()
}

fn git(exec: &dyn Executor, mirror: &str, pin: &Pin, args: &[&str]) -> Result<Out, HostFault> {
    exec.git(mirror, args)
        .map_err(|e| HostFault(format!("Git dependency {}: {}: {e:?}", pin.name, args[0])))
}

/// Fetch main of the pinned repository, with its whole history, into a new `mirror`. That
/// can take long, so a cancel ends it.
fn fetch_main(
    exec: &dyn Executor,
    mirror: &str,
    pin: &Pin,
    url: &str,
    cancel: &Cancel,
) -> Result<()> {
    // Without a repository of its own there, Git would take one around it, and the fetch
    // would move the main of that.
    let made = git(
        exec,
        mirror,
        pin,
        &["init", "--quiet", "--bare", "--template="],
    )?;
    if !made.ok {
        let why = format!("Git dependency {}: cannot make its mirror", pin.name);
        return Err(HostFault(why).into());
    }
    ensure!(!cancel.is_cancelled(), "ended");
    let refspec = format!("+{MAIN}:{MAIN}");
    let args = [
        "fetch",
        "--quiet",
        "--no-tags",
        "--no-write-fetch-head",
        "--no-recurse-submodules",
        "--",
        url,
        &refspec,
    ];
    let fetched = exec.git_until(mirror, &args, cancel);
    ensure!(!cancel.is_cancelled(), "ended");
    // Git's own message can hold the URL.
    let why = match fetched {
        Ok(out) if out.ok => return Ok(()),
        Ok(_) => String::new(),
        Err(e) => format!(": {e:?}"),
    };
    let (name, repo) = (&pin.name, &pin.repo);
    Err(HostFault(format!(
        "Git dependency {name}: cannot fetch main of {repo}{why}"
    ))
    .into())
}

impl Lane {
    /// Refuse a proof with a pin that has not landed in its own repository. A pin older
    /// than main's is one too, for a revert.
    pub(super) fn pins_landed(&self, ws: &Workspace, pins: &[Pin], cancel: &Cancel) -> Result<()> {
        for pin in pins {
            let url = self.cfg.git_urls.get(&pin.repo);
            let url = url.with_context(|| format!("no configured clone URL for {}", pin.repo))?;
            // Not the mirror that the steps get: that holds the pinned commit alone.
            let mirror = format!("{}/git-main/{}", ws.tmp, pin.name);
            self.prepare_tree(&mirror, &ws.tmp)?;
            fetch_main(self.exec.as_ref(), &mirror, pin, url, cancel)?;
            let git = |args: &[&str]| git(self.exec.as_ref(), &mirror, pin, args);
            // A commit of another branch did not come with main. Each command ends with 1
            // for its "no", and with another code for a fault.
            let commit = format!("{}^{{commit}}", pin.used);
            for args in [
                &[
                    "rev-parse",
                    "--verify",
                    "--quiet",
                    "--end-of-options",
                    &commit,
                ][..],
                &["merge-base", "--is-ancestor", &pin.used, MAIN],
            ] {
                match git(args)?.code {
                    Some(0) => {}
                    Some(1) => {
                        return Err(NotLanded {
                            name: pin.name.clone(),
                            repo: pin.repo.clone(),
                            rev: pin.used.clone(),
                        }
                        .into());
                    }
                    _ => {
                        let why = format!(
                            "Git dependency {}: cannot read the history of {}",
                            pin.name, pin.repo
                        );
                        return Err(HostFault(why).into());
                    }
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::selection::tests::FakeExec;

    const STEP: &str = "[[step]]\nname='build'\nrun='true'\n";

    fn recipe(pins: &[(&str, &str, char)]) -> Recipe {
        let pins = pins.iter().map(|(name, repo, rev)| {
            let rev = rev.to_string().repeat(40);
            format!("[[git]]\nname='{name}'\nrepo='{repo}'\nrev='{rev}'\n")
        });
        let pins: String = pins.collect();
        Recipe::parse(&format!("repo='demo'\n{pins}{STEP}")).unwrap()
    }

    #[test]
    fn only_the_rev_of_an_entry_that_main_has_too_is_the_commits() {
        let main = recipe(&[("compiler", "hgl-compiler", 'a'), ("core", "hgl_core", 'b')]);
        for (own, compiler, core) in [
            (
                &[("compiler", "hgl-compiler", 'a'), ("core", "hgl_core", 'b')][..],
                'a',
                'b',
            ),
            // In another order, and with one that is new.
            (
                &[
                    ("more", "hgl_std", 'e'),
                    ("core", "hgl_core", 'd'),
                    ("compiler", "hgl-compiler", 'c'),
                ],
                'c',
                'd',
            ),
            // One that is gone.
            (&[("core", "hgl_core", 'd')], 'a', 'd'),
            // One that names another repository, and one with another name.
            (
                &[("compiler", "hgl_std", 'c'), ("spec", "hgl_core", 'd')],
                'a',
                'b',
            ),
        ] {
            let mut used = main.clone();
            take(&mut used, &moved(&main, &recipe(own)));
            let want = recipe(&[
                ("compiler", "hgl-compiler", compiler),
                ("core", "hgl_core", core),
            ]);
            assert_eq!(used, want, "{own:?}");
        }
    }

    #[test]
    fn the_log_names_each_pin_that_differs() {
        let main = recipe(&[("compiler", "hgl-compiler", 'a'), ("core", "hgl_core", 'b')]);
        let own = recipe(&[("compiler", "hgl-compiler", 'c'), ("core", "hgl_core", 'b')]);
        let (a, c) = ("a".repeat(40), "c".repeat(40));
        assert_eq!(
            log(&moved(&main, &own)),
            format!("compiler (hgl-compiler): main has {a}, this build uses {c}\n")
        );
        assert!(moved(&main, &main).is_empty());
    }

    #[test]
    fn no_fetch_follows_a_failed_init() {
        let pin = Pin {
            name: "compiler".into(),
            repo: "hgl-compiler".into(),
            main: "a".repeat(40),
            used: "b".repeat(40),
        };
        for (fail, ran, why) in [
            (
                Some("init"),
                &["init"][..],
                "Git dependency compiler: cannot make its mirror",
            ),
            (
                Some("fetch"),
                &["init", "fetch"],
                "Git dependency compiler: cannot fetch main of hgl-compiler",
            ),
        ] {
            let exec = FakeExec {
                fail,
                ..Default::default()
            };
            let done = fetch_main(&exec, "mirror", &pin, "url", &Cancel::default());
            let error = done.unwrap_err();
            assert!(error.is::<HostFault>());
            assert_eq!(error.to_string(), why);
            assert_eq!(*exec.ran.lock().unwrap(), ran);
        }
    }
}
