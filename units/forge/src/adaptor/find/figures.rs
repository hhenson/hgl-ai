use crate::invalid;
use serde::Deserialize;
use std::path::PathBuf;

/// `[forge.find]` of the host file.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Figures {
    /// Where the copy is. Read at the start only.
    pub dir: Option<String>,
    /// Between two requests of the copy to the forge.
    pub pace_ms: u32,
    /// Everything is listed again after this.
    pub every_s: u32,
    /// Whether a repository is public is asked again after this.
    pub visibility_s: u32,
    /// What failed is tried again after this.
    pub retry_s: u32,
    /// The issues of one answer, where the request names no number, and at most.
    pub rows: u32,
    /// The hits of one issue.
    pub hits: u32,
    /// Characters of a hit's sentence on each side of it.
    pub side_chars: u32,
    /// The health check warns of a search that takes this long.
    pub slow_ms: u32,
    /// How long the command waits for its answer.
    pub answer_wait_s: u32,
}

impl Default for Figures {
    fn default() -> Self {
        Self {
            dir: None,
            pace_ms: 1000,
            every_s: 21600,
            visibility_s: 60,
            retry_s: 60,
            rows: 20,
            hits: 5,
            side_chars: 200,
            slow_ms: 500,
            answer_wait_s: 30,
        }
    }
}

impl Figures {
    pub(in crate::adaptor) fn valid(self) -> crate::Result<Self> {
        let Self {
            dir: _,
            pace_ms,
            every_s,
            visibility_s,
            retry_s,
            rows,
            hits,
            side_chars,
            slow_ms,
            answer_wait_s,
        } = self;
        let all = [
            pace_ms,
            every_s,
            visibility_s,
            retry_s,
            rows,
            hits,
            side_chars,
            slow_ms,
            answer_wait_s,
        ];
        if all.contains(&0) {
            return Err(invalid("a figure of [forge.find] is 0"));
        }
        if self.dir.is_some() && self.place().is_none() {
            return Err(invalid("dir of [forge.find] is not an absolute path"));
        }
        Ok(self)
    }

    /// `dir`, else `hgl-ai/forge/issues` of `$XDG_STATE_HOME` or of `.local/state` at home.
    pub(in crate::adaptor) fn place(&self) -> Option<PathBuf> {
        let absolute = |path: PathBuf| path.is_absolute().then_some(path);
        if let Some(dir) = &self.dir {
            return absolute(hgl_ai_kit::settings::expand(dir).ok()?);
        }
        let var = |name| std::env::var_os(name).map(PathBuf::from).and_then(absolute);
        let state = var("XDG_STATE_HOME").or_else(|| Some(var("HOME")?.join(".local/state")));
        Some(state?.join("hgl-ai/forge/issues"))
    }
}

impl std::fmt::Display for Figures {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            pace_ms,
            every_s,
            visibility_s,
            retry_s,
            ..
        } = self;
        write!(
            f,
            "pace_ms {pace_ms}, every_s {every_s}, visibility_s {visibility_s}, retry_s {retry_s}"
        )
    }
}
