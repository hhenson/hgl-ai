//! Figures and rows of the host file that a worker reads again each time it needs them:
//! a change needs no restart, and a value that is not valid leaves the last
//! good ones in force.
use super::{ROLE, Settings, rules};
use hgl_ai_kit::settings;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

type Pick<T> = Box<dyn Fn(&Settings) -> crate::Result<T> + Send + Sync>;

type RulePick<T> = fn(&rules::Figures) -> &Option<T>;

/// The figures in force, and why the file's are not.
pub(super) struct Source<T> {
    file: Option<PathBuf>,
    pick: Pick<T>,
    rules: Option<(Arc<rules::Rules>, RulePick<T>)>,
    last: Mutex<(T, Option<String>)>,
}

impl<T: Clone> Source<T> {
    pub fn new(
        first: T,
        file: Option<PathBuf>,
        pick: impl Fn(&Settings) -> crate::Result<T> + Send + Sync + 'static,
    ) -> Self {
        Self {
            file,
            pick: Box::new(pick),
            rules: None,
            last: Mutex::new((first, None)),
        }
    }

    pub fn follow(&mut self, rules: &Arc<rules::Rules>, pick: RulePick<T>) {
        self.rules = Some((rules.clone(), pick));
    }

    pub fn now(&self) -> (T, Option<String>) {
        if let Some((rules, pick)) = &self.rules
            && let Some(figures) = rules.get(*pick)
        {
            return (figures, None);
        }
        let mut last = self.last.lock().unwrap();
        if let Some(file) = &self.file {
            let read = settings::load_from::<Settings>(file, ROLE)
                .map_err(|e| e.to_string())
                .and_then(|cfg| (self.pick)(&cfg).map_err(|e| e.to_string()));
            match read {
                Ok(figures) => *last = (figures, None),
                // Only the first line: the rest of a parse error quotes the file.
                Err(why) => last.1 = Some(why.lines().next().unwrap_or_default().to_owned()),
            }
        }
        last.clone()
    }
}
