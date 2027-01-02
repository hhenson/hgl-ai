//! Placement reads pushed objects. A gate may require a merge tree, but
//! its temporary objects must never enter the configured source repository.
use super::*;

impl Lane {
    pub(crate) fn package_versions(&self, src: &str, rev: &str) -> Result<Value> {
        self.packages_at(src, rev, rev)
    }

    fn packages_at(&self, src: &str, tree: &str, first: &str) -> Result<Value> {
        crate::check_head(tree)?;
        crate::check_head(first)?;
        let list: Value = toml::from_str(&self.git(
            src,
            &["show", &format!("{tree}:units/release/release.toml")],
        )?)?;
        let mut versions = json!({});
        let mut known = BTreeMap::new();
        for os in ["linux", "macos"] {
            for arch in ["x86_64", "aarch64"] {
                let mut inputs = json!({});
                for unit in crate::service::release_units(&list, os, arch)? {
                    let dir = crate::unit::dir(unit);
                    let version = match known.get(unit) {
                        Some(v) => v,
                        None => {
                            // version_at follows the first parent. A unit changed
                            // by a non-fast-forward gate has the synthetic merge
                            // commit as its version, never a saved main artifact.
                            let version = if tree != first
                                && !self
                                    .git(
                                        src,
                                        &[
                                            "diff-tree",
                                            "--no-commit-id",
                                            "--name-only",
                                            "-r",
                                            first,
                                            tree,
                                            "--",
                                            &dir,
                                        ],
                                    )?
                                    .is_empty()
                            {
                                Value::Null
                            } else {
                                self.version_at(src, &dir, first)?.into()
                            };
                            known.entry(unit).or_insert(version)
                        }
                    };
                    inputs[unit] = version.clone();
                }
                versions[format!("{os}-{arch}")] = inputs;
            }
        }
        Ok(versions)
    }

    // Compare the same candidate tests and release paths as the checkout.
    // Missing evidence leaves both triggers possible for placement.
    fn release_cut(&self, dir: &str, base: &str, tree: &str) -> Option<bool> {
        use crate::build::StepSelection;
        let text = self
            .git(dir, &["show", &format!("{tree}:tests.toml")])
            .ok()?;
        let tests = Recipe::test_plan(&text).ok()?;
        let Some(release) = tests.release else {
            return Some(false);
        };
        match crate::selection::compare(
            self.exec.as_ref(),
            dir,
            Some((base, tree)),
            &release.globs(),
        ) {
            StepSelection::Matched => Some(true),
            StepSelection::Unrelated => Some(false),
            _ => None,
        }
    }

    // Use the same fast-forward policy as tree. For a divergent gate,
    // read the merged files from an isolated, index-free object directory.
    pub(crate) fn gate_metadata(
        &self,
        src: &str,
        base: &str,
        head: &str,
        unit: &str,
        kept_repository: bool,
        compiling: bool,
    ) -> Result<(Recipe, Value, Option<bool>)> {
        crate::check_head(base)?;
        crate::check_head(head)?;
        let read = |dir: &str, tree: &str, first: &str| -> Result<_> {
            crate::check_head(tree)?;
            let unit_dir = self
                .dir_at(dir, tree, unit)?
                .unwrap_or_else(|| crate::unit::dir(unit));
            let file = crate::unit::path_in(&unit_dir, "recipe.toml");
            let text = self.git(dir, &["show", &format!("{tree}:{file}")])?;
            let packages = if unit == "release" {
                self.packages_at(dir, tree, first)?
            } else {
                Value::Null
            };
            let cut = if kept_repository {
                self.release_cut(dir, base, tree)
            } else {
                None
            };
            let candidate = if compiling {
                Recipe::compile_candidate(&text)?
            } else {
                Recipe::parse(&text)?
            };
            Ok((candidate, packages, cut))
        };
        let ancestor = self.git(src, &["merge-base", base, head])?;
        if ancestor == base {
            return read(src, head, head);
        }
        if ancestor == head {
            return read(src, base, base);
        }

        let objects = self.git(
            src,
            &[
                "rev-parse",
                "--path-format=absolute",
                "--git-path",
                "objects",
            ],
        )?;
        ensure!(!objects.contains(['\n', '\r']), "invalid Git object path");
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        fs::create_dir_all(root.join("objects/info"))?;
        fs::create_dir(root.join("refs"))?;
        fs::write(root.join("HEAD"), format!("{base}\n"))?;
        fs::write(root.join("objects/info/alternates"), format!("{objects}\n"))?;
        let merge = |dir: &str| -> Result<_> {
            let tree = self.git(
                dir,
                &[
                    "--no-replace-objects",
                    "merge-tree",
                    "--write-tree",
                    "--no-messages",
                    base,
                    head,
                ],
            )?;
            read(dir, &tree, base)
        };
        if let Some(ssh) = &self.ssh {
            let dir = format!(
                "{}/placement-{}",
                self.cfg.remote.as_ref().context("missing remote")?.root,
                crate::build::new_build_id()
            );
            let result = ssh
                .upload_tree(root, &dir)
                .map_err(|e| anyhow::anyhow!("preparing placement: {e:?}"))
                .and_then(|()| merge(&dir));
            ssh.remove(&dir)
                .map_err(|e| anyhow::anyhow!("cleaning placement: {e:?}"))?;
            result
        } else {
            merge(root.to_str().context("invalid placement directory")?)
        }
    }
}
