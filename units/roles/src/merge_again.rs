//! `hgl-ai roles merge-again`: a worker that spoiled the role's merge of main gets one file
//! of it back, or the whole merge afresh (hgl-ai#4572). It has no Git of its own.
use crate::{
    note_send::{TurnHandler, TurnSend},
    prompt::conflict_line,
};
use anyhow::{Context, Result, bail, ensure};
use hgl_ai_kit::command::Done;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

#[derive(Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Again {
    /// From the root of the checkout; none for the whole merge.
    file: Option<String>,
}

pub async fn send_in_turn(env: &crate::Env, args: &[String]) -> Result<Done> {
    let turn = TurnSend::detect(env, "roles merge-again")?;
    let sent = turn.submit("merge_again", &parse(args)?).await?;
    let mut text = match sent["file"].as_str() {
        Some(file) => format!("{file} is again as the merge left it."),
        None => "The merge began again. What was changed since the last commit is gone.".into(),
    };
    let left = sent["conflicts"].as_array().context("no conflicts")?;
    if !left.is_empty() {
        text += "\nThe conflicts of the merge:";
    }
    for line in left.iter().filter_map(Value::as_str) {
        text += "\n";
        text += line;
    }
    Ok(Done::new(sent, text))
}

fn parse(args: &[String]) -> Result<Again> {
    let file = match args {
        [] => None,
        [flag, file] if flag == "--file" => Some(file.as_str()),
        [one] if one.starts_with("--file=") => one.strip_prefix("--file="),
        _ => bail!("usage: hgl-ai roles merge-again [--file FILE]"),
    };
    ensure!(file != Some(""), "--file needs a file");
    Ok(Again {
        file: file.map(str::to_owned),
    })
}

/// Says no from its drop on: the exchange ended, with its command or with the run.
struct Wanted(Arc<AtomicBool>);

impl Drop for Wanted {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

impl TurnHandler<'_> {
    /// `gone` ends when the command that asked does. Git works beside the runtime, which
    /// goes on to serve the run and to take a controller's end. What has begun ends under
    /// the work lock, and the round end waits for that.
    pub async fn merge_again(
        &self,
        again: Again,
        gone: impl Future<Output = ()>,
    ) -> Result<Value, String> {
        if !self.job.writes() || self.job.test_writer() {
            return Err("only an implementor's turn has a merge to settle".into());
        }
        let wanted = Wanted(Arc::new(AtomicBool::new(true)));
        let (trees, dir) = (self.trees.clone(), self.dir.to_owned());
        let (file, still) = (again.file.clone(), wanted.0.clone());
        let work = tokio::task::spawn_blocking(move || {
            trees.merge_again(&dir, file.as_deref(), || still.load(Ordering::SeqCst))
        });
        let done = tokio::select! {
            done = work => done.map_err(|e| e.to_string())?,
            () = gone => return Err("the command that asked is gone".into()),
        };
        let conflicts = done.map_err(|e| e.to_string())?;
        let lines: Vec<_> = conflicts.iter().map(conflict_line).collect();
        Ok(json!({"file":again.file,"conflicts":lines}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_names_one_file_or_none() {
        let parsed = |args: &[&str]| {
            let args: Vec<_> = args.iter().map(|s| (*s).to_owned()).collect();
            parse(&args).map(|again| again.file)
        };
        assert_eq!(parsed(&[]).unwrap(), None);
        for args in [&["--file", "src/a b"][..], &["--file=src/a b"]] {
            assert_eq!(parsed(args).unwrap().as_deref(), Some("src/a b"));
        }
        for bad in [
            &["--file"][..],
            &["--file="],
            &["--file", ""],
            &["src/a"],
            &["--file", "a", "b"],
        ] {
            assert!(parsed(bad).is_err(), "{bad:?}");
        }
    }
}
