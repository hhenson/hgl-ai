//! `[forge.risk]` of the host file. Each refresh reads it again: a change
//! needs no restart, a value that is not valid leaves the last good ones in
//! force, and the health check `risk` shows those.
use crate::adaptor::Settings;
use hgl_ai_kit::settings;
use serde::Deserialize;
use std::path::PathBuf;
use std::sync::Mutex;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Figures {
    /// Most issues that a pull request may name before its closing set is
    /// unknown. Each costs a read of that issue's timeline.
    pub references: usize,
    /// A refresh that could not read the forge or the hub is made again after this.
    pub retry_s: u32,
}

impl Default for Figures {
    fn default() -> Self {
        Self {
            references: 64,
            retry_s: 30,
        }
    }
}

impl Figures {
    pub(in crate::adaptor) fn valid(self) -> crate::Result<Self> {
        if self.references == 0 || self.retry_s == 0 {
            return Err(crate::invalid("a figure of [forge.risk] is 0"));
        }
        Ok(self)
    }
}

impl std::fmt::Display for Figures {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            references,
            retry_s,
        } = self;
        write!(f, "references {references}, retry_s {retry_s}")
    }
}

/// The figures in force, and why the file's are not.
pub(super) struct Source {
    file: Option<PathBuf>,
    last: Mutex<(Figures, Option<String>)>,
}

impl Source {
    pub fn new(first: Figures, file: Option<PathBuf>) -> Self {
        Self {
            file,
            last: Mutex::new((first, None)),
        }
    }

    pub fn now(&self) -> (Figures, Option<String>) {
        let mut last = self.last.lock().unwrap();
        if let Some(file) = &self.file {
            let read = settings::load_from::<Settings>(file, crate::adaptor::ROLE)
                .map_err(|e| e.to_string())
                .and_then(|cfg| cfg.risk.valid().map_err(|e| e.to_string()));
            match read {
                Ok(figures) => *last = (figures, None),
                // Only the first line: the rest of a parse error quotes the file.
                Err(why) => last.1 = Some(why.lines().next().unwrap_or_default().to_owned()),
            }
        }
        last.clone()
    }
}
