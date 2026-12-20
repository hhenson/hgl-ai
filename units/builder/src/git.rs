use std::ffi::OsString;
use std::path::{Path, PathBuf};
/// How to run `git`: the program and extra environment (tests isolate the user's config).
#[derive(Debug, Clone)]
pub struct Git {
    pub program: PathBuf,
    pub env: Vec<(OsString, OsString)>,
}

impl Default for Git {
    fn default() -> Self {
        Git {
            program: PathBuf::from("git"),
            env: Vec::new(),
        }
    }
}

/// What a finished `git` command printed.
#[derive(Debug, Clone)]
pub struct Out {
    pub ok: bool,
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

impl Git {
    /// A runner that ignores the user's and the system's git configuration.
    pub fn isolated(global_config: &Path) -> Self {
        Git {
            program: PathBuf::from("git"),
            env: vec![
                (
                    "GIT_CONFIG_GLOBAL".into(),
                    global_config.as_os_str().to_owned(),
                ),
                ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
            ],
        }
    }
}
pub fn dir_size(p: &Path) -> u64 {
    let Ok(m) = std::fs::symlink_metadata(p) else {
        return 0;
    };
    if !m.is_dir() {
        return m.len();
    }
    let mut total = 0;
    let mut stack = vec![p.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            let Ok(m) = std::fs::symlink_metadata(e.path()) else {
                continue;
            };
            if m.is_dir() {
                stack.push(e.path());
            } else {
                total += m.len();
            }
        }
    }
    total
}
