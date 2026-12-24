//! The pins of the commit that is built (hgl-ai#4140). A gate and a Ready build take the
//! `rev` of a `[[git]]` entry from it, as they do its source, and the rest of
//! `recipe.toml` from main (README.md, "The pins of a build").
use super::Lane;
use crate::{
    Recipe,
    exec::{Cancel, HostFault, Workspace},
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
            let git = |args: &[&str]| {
                self.exec.git(&mirror, args).map_err(|e| {
                    HostFault(format!("Git dependency {}: {}: {e:?}", pin.name, args[0]))
                })
            };
            let refspec = format!("+{MAIN}:{MAIN}");
            let fetch = [
                "fetch",
                "--quiet",
                "--no-tags",
                "--no-write-fetch-head",
                "--no-recurse-submodules",
                "--",
                url,
                &refspec,
            ];
            let made = git(&["init", "--quiet", "--bare", "--template="])?.ok;
            ensure!(!cancel.is_cancelled(), "ended");
            // All of main's history can take long, so a cancel ends it.
            let fetched = self.exec.git_until(&mirror, &fetch, cancel);
            ensure!(!cancel.is_cancelled(), "ended");
            if !made || !fetched.as_ref().is_ok_and(|out| out.ok) {
                // Git's own message can hold the URL.
                let why = fetched.err().map(|e| format!(": {e:?}"));
                return Err(HostFault(format!(
                    "Git dependency {}: cannot fetch main of {}{}",
                    pin.name,
                    pin.repo,
                    why.unwrap_or_default()
                ))
                .into());
            }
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
}
