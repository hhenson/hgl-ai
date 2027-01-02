//! The targets of a gate's commit are the same for each build of it. The first build on
//! this host works them out, and the others take them (hgl-ai#8061).
use crate::exec::Cancel;
use anyhow::{Result, ensure};
use std::{
    collections::{BTreeSet, VecDeque},
    sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError},
};

/// How many answers stay. A host builds few groups at a time.
const KEPT: usize = 64;

/// All that the targets follow from. A commit never changes, nor does the program of an
/// identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Question {
    pub base: String,
    pub tip: String,
    /// The pull request that the build names.
    pub pr: Option<u64>,
    pub judge: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Targets {
    pub units: BTreeSet<String>,
    /// Shared libraries among `units` (from `libs/<name>`).
    pub libs: BTreeSet<String>,
    /// They are of a proved train.
    pub train: bool,
}

#[derive(Default)]
struct State {
    working: Vec<Question>,
    known: VecDeque<(Question, Targets)>,
}

#[derive(Default)]
struct Board {
    state: Mutex<State>,
    changed: Condvar,
}

impl Board {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[derive(Default)]
pub(in crate::lane) struct Shared(Arc<Board>);

/// Ends the work on a question, however it ends.
struct Work<'a>(&'a Board, &'a Question);

impl Drop for Work<'_> {
    fn drop(&mut self) {
        self.0.state().working.retain(|q| q != self.1);
        self.0.changed.notify_all();
    }
}

impl Shared {
    /// The known answer, or that of `work`. While another build works on it this one waits,
    /// and `waits` is called once. Only an answer is kept: after a failure the next build
    /// tries for itself.
    pub(super) fn get(
        &self,
        question: &Question,
        cancel: &Cancel,
        waits: impl Fn(),
        work: impl FnOnce() -> Result<Targets>,
    ) -> Result<Targets> {
        let board = &*self.0;
        let wake = self.0.clone();
        let _hook = cancel.hook(move || {
            // Not between a waiter's look at the cancel and its wait.
            drop(wake.state());
            wake.changed.notify_all();
        });
        let mut idle = None;
        let mut state = board.state();
        loop {
            ensure!(!cancel.is_cancelled(), "ended");
            if let Some((_, targets)) = state.known.iter().find(|(q, _)| q == question) {
                return Ok(targets.clone());
            }
            if !state.working.contains(question) {
                break;
            }
            if idle.is_none() {
                waits();
                idle = Some(crate::service::suspend_budget());
            }
            state = (board.changed.wait(state)).unwrap_or_else(PoisonError::into_inner);
        }
        state.working.push(question.clone());
        drop(state);
        drop(idle);
        let _working = Work(board, question);
        let targets = work()?;
        let mut state = board.state();
        state.known.push_back((question.clone(), targets.clone()));
        while state.known.len() > KEPT {
            state.known.pop_front();
        }
        drop(state);
        Ok(targets)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn question(tip: &str) -> Question {
        Question {
            base: "base".into(),
            tip: tip.into(),
            pr: Some(12),
            judge: "checks".into(),
        }
    }

    fn targets(unit: &str) -> Targets {
        Targets {
            units: BTreeSet::from([unit.into()]),
            libs: BTreeSet::new(),
            train: true,
        }
    }

    fn unused() -> Result<Targets> {
        panic!("worked out again")
    }

    /// One build works on `tip`, and another one waits for it. `meanwhile` can end the wait.
    /// Then the first one is done. Returns what the other one gets.
    fn with_waiter(cancel: &Cancel, meanwhile: impl FnOnce()) -> Result<Targets> {
        let shared = &Shared::default();
        let (started, up) = mpsc::channel();
        let (go, resume) = mpsc::channel::<()>();
        let (waits, waiting) = mpsc::channel();
        std::thread::scope(|scope| {
            let mut go = Some(go);
            scope.spawn(move || {
                let work = || {
                    started.send(()).unwrap();
                    let _ = resume.recv();
                    Ok(targets("demo"))
                };
                shared.get(&question("tip"), &Cancel::default(), || (), work)
            });
            up.recv().unwrap();
            let waiter = scope.spawn(move || {
                let waits = || waits.send(()).unwrap();
                shared.get(&question("tip"), cancel, waits, unused)
            });
            waiting.recv().unwrap();
            // Another commit does not wait for this one.
            let other = || Ok(targets("other"));
            let other = shared.get(&question("other"), &Cancel::default(), || (), other);
            assert_eq!(other.unwrap(), targets("other"));
            meanwhile();
            if !cancel.is_cancelled() {
                go.take();
            }
            waiter.join().unwrap()
        })
    }

    #[test]
    fn a_build_waits_for_the_one_that_works_and_takes_its_answer() {
        let found = with_waiter(&Cancel::default(), || ());
        assert_eq!(found.unwrap(), targets("demo"));
    }

    #[test]
    fn a_cancel_ends_the_wait_and_not_the_work() {
        let cancel = Cancel::default();
        let found = with_waiter(&cancel, || cancel.cancel());
        assert_eq!(found.unwrap_err().to_string(), "ended");
    }

    #[test]
    fn a_failure_is_not_kept_and_no_other_question_takes_an_answer() {
        let shared = Shared::default();
        let cancel = Cancel::default();
        let first = question("tip");
        let failed = shared.get(&first, &cancel, || (), || anyhow::bail!("lost"));
        assert_eq!(failed.unwrap_err().to_string(), "lost");
        let found = shared.get(&first, &cancel, || (), || Ok(targets("demo")));
        assert_eq!(found.unwrap(), targets("demo"));
        assert_eq!(
            shared.get(&first, &cancel, || (), unused).unwrap(),
            targets("demo")
        );
        let edits: [fn(&mut Question); 4] = [
            |q| q.base = "other".into(),
            |q| q.tip = "other".into(),
            |q| q.pr = None,
            |q| q.judge = "other".into(),
        ];
        for (i, edit) in edits.into_iter().enumerate() {
            let mut other = first.clone();
            edit(&mut other);
            let own = targets(&format!("own-{i}"));
            let found = shared.get(&other, &cancel, || (), || Ok(own.clone()));
            assert_eq!(found.unwrap(), own);
        }
    }
}
