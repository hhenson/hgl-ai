//! The programs of landed main that a turn may run (hgl-ai#7877): what the schema cannot
//! check of `turn_programs`.
use crate::validate::{map, no_new_fault, rows, text};
use anyhow::Result;
use hgl_ai_kit::hub;
use serde_json::Value;
use std::collections::BTreeSet;

/// The most rows of one repository, as the contract has it.
const MAX_ROWS: usize = 8;

fn faults(doc: &Value) -> Vec<String> {
    let mut faults = Vec::new();
    for (repo, programs) in map(&doc["turn_programs"]) {
        if !hub::is_repo(repo) {
            faults.push(format!("turn_programs has an invalid repository: `{repo}`"));
        }
        let mut seen = BTreeSet::new();
        for (i, row) in rows(programs).enumerate() {
            let (name, file) = (text(&row["name"]), text(&row["file"]));
            let at = format!("turn_programs.{repo}[{i}] ({name})");
            if i >= MAX_ROWS {
                faults.push(format!("{at}: a repository has at most {MAX_ROWS} rows"));
            }
            if !seen.insert(name) {
                faults.push(format!("{at}: an earlier row has this name"));
            }
            if file.rsplit('/').next() != Some(name) {
                faults.push(format!("{at}: name is not the last part of file {file}"));
            }
        }
    }
    faults
}

pub fn check(doc: &Value, old: &Value) -> Result<()> {
    no_new_fault("turn_programs", faults, doc, old)
}
