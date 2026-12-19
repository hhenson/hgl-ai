//! Artifacts live outside the tree and outside the step's writable roots.
//! Stage the entire build privately, publish by one rename.
use crate::{
    build::{StepStatus, StepSummary, Summary},
    exec::{ArtifactTarget, Cancel},
    lane::{Lane, Prepared},
};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::{
    collections::BTreeSet,
    fs,
    io::{BufRead, BufReader},
    path::Path,
};

pub fn pack(lane: &Lane, job: &Prepared, s: &mut Summary, cancel: &Cancel) -> Result<()> {
    let root = lane.cfg.root.join("artifacts");
    fs::create_dir_all(&root)?;
    let tmp = tempfile::tempdir_in(&root)?;
    let mut names = BTreeSet::new();
    for row in &s.steps {
        if row.status != StepStatus::Pass {
            continue;
        }
        let Some(step) = job.recipe.steps.iter().find(|step| step.name == row.name) else {
            continue;
        };
        ensure!(
            step.artifacts.is_empty() || !row.artifacts.is_empty(),
            "{} made no declared artifacts",
            step.name
        );
        for path in &row.artifacts {
            let relative = path
                .strip_prefix("artifacts/")
                .context("invalid artifact name")?;
            ensure!(
                relative.split('/').all(|s| !matches!(s, "" | "." | "..")),
                "unsafe artifact"
            );
            let dest = tmp.path().join(relative);
            fs::create_dir_all(dest.parent().unwrap())?;
            fs::copy(job.opts.log_dir.join(path), dest)?;
        }
        // Cargo's compiler-artifact messages give exact names, including
        // the hashed test programs. Never search an old target directory.
        if step.parser == crate::ParserKind::Cargo {
            let f = fs::File::open(job.opts.log_dir.join(format!("{}.log", row.name)))?;
            for line in BufReader::new(f).lines() {
                let Ok(v) = serde_json::from_str::<Value>(&line?) else {
                    continue;
                };
                if v["reason"] != "compiler-artifact" {
                    continue;
                }
                let Some(exe) = v["executable"].as_str() else {
                    continue;
                };
                let name = v["target"]["name"]
                    .as_str()
                    .context("unnamed cargo target")?;
                ensure!(
                    name.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
                        && !name.is_empty(),
                    "invalid target"
                );
                ensure!(
                    Path::new(exe).starts_with(&job.ws.build),
                    "program outside build directory"
                );
                let kind = if v["profile"]["test"] == true {
                    "tests"
                } else {
                    "bin"
                };
                let rel = format!("pack/{kind}/{name}");
                let dest = tmp.path().join(&rel);
                let parent = dest.parent().unwrap();
                let files = lane.exec.collect(
                    &job.ws,
                    ".",
                    &[exe.into()],
                    &[],
                    ArtifactTarget {
                        dir: parent,
                        seen: &mut BTreeSet::new(),
                    },
                    cancel,
                );
                ensure!(files.len() == 1, "could not collect {name}");
                ensure!(
                    !dest.exists() || dest == files[0],
                    "duplicate executable {name}"
                );
                fs::rename(&files[0], dest)?;
                names.insert(format!("artifacts/{rel}"));
            }
        }
    }
    let unit = job.recipe.unit.as_deref().context("no unit")?;
    let dir = format!("units/{unit}");
    // Keep helper and fixture subdirectories intact. Git enumerates
    // tracked paths, the executor opens each one with its no-follow walk.
    let list = lane.git(
        &job.ws.src,
        &[
            "ls-tree",
            "-r",
            "--name-only",
            "HEAD",
            "--",
            &format!("{dir}/tests.toml"),
            &format!("{dir}/tests"),
            &format!("{dir}/scripts"),
            &format!("{dir}/rehearsal.toml"),
            &format!("{dir}/rehearsal"),
        ],
    )?;
    let mut inventory = std::collections::BTreeMap::<String, Vec<String>>::new();
    for path in list.lines() {
        let rel = path
            .strip_prefix(&format!("{dir}/"))
            .context("unexpected test path")?;
        ensure!(
            rel.split('/')
                .all(|p| !matches!(p, "." | ".." | "") && !p.contains(['*', '?', '$', '\\'])),
            "invalid script name"
        );
        let (base, name) = rel.rsplit_once('/').unwrap_or(("", rel));
        inventory.entry(base.into()).or_default().push(name.into());
    }
    for (base, patterns) in inventory {
        let dest = tmp.path().join("pack").join(&base);
        ensure!(
            !patterns.iter().any(|name| dest.join(name).exists()),
            "test program name collision"
        );
        let files = lane.exec.collect(
            &job.ws,
            &format!("{dir}/{base}"),
            &patterns,
            &[],
            ArtifactTarget {
                dir: &dest,
                seen: &mut BTreeSet::new(),
            },
            cancel,
        );
        ensure!(files.len() == patterns.len(), "missing test file");
        for file in files {
            names.insert(format!(
                "artifacts/{}",
                file.strip_prefix(tmp.path())?.display()
            ));
        }
    }
    ensure!(
        names.contains("artifacts/pack/tests.toml"),
        "no release test recipe"
    );
    ensure!(!cancel.is_cancelled(), "packing ended");
    fs::rename(tmp.path(), root.join(&s.id))?;
    if let Some(row) = s.steps.iter_mut().find(|s| s.name == "pack") {
        row.artifacts.extend(names);
    } else {
        let mut row = StepSummary::new("pack", StepStatus::Pass);
        row.artifacts = names.into_iter().collect();
        s.steps.push(row);
        s.total_steps = Some(s.steps.len() as u32);
    }
    Ok(())
}
