use crate::invalid;
use hgl_ai_kit::hub::nats::MAX_MESSAGE_BYTES;
use serde::Deserialize;
use std::path::PathBuf;

/// The most bytes of an answer's value: the envelope around it needs some of a message.
const MAX_ANSWER_BYTES: usize = MAX_MESSAGE_BYTES - (16 << 10);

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
    /// What the forge said of a repository holds for so many of `visibility_s`.
    pub visibility_looks: u32,
    /// What failed is tried again after this.
    pub retry_s: u32,
    /// The forge's clock can be behind by this when listing edited comments.
    pub skew_s: u32,
    /// A comment list that changes while it is read is begun again so often.
    pub comment_tries: u32,
    /// The issues of one answer, where the request names no number, and at most.
    pub rows: u32,
    /// The hits of one issue.
    pub hits: u32,
    /// The longest hit in characters: a text can repeat the words without an end.
    pub hit_chars: u32,
    /// Characters of a hit's sentence on each side of it.
    pub side_chars: u32,
    /// The most encoded bytes of one page of a search, list or whole-issue answer.
    pub answer_bytes: usize,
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
            visibility_looks: 3,
            retry_s: 60,
            skew_s: 3600,
            comment_tries: 3,
            rows: 20,
            hits: 5,
            hit_chars: 1000,
            side_chars: 200,
            answer_bytes: 256 << 10,
            slow_ms: 500,
            answer_wait_s: 30,
        }
    }
}

impl Figures {
    pub(crate) fn valid(self) -> crate::Result<Self> {
        let counts_and_intervals = [
            self.pace_ms,
            self.every_s,
            self.visibility_s,
            self.visibility_looks,
            self.retry_s,
            self.skew_s,
            self.comment_tries,
            self.rows,
            self.hits,
            self.hit_chars,
            self.side_chars,
            self.slow_ms,
            self.answer_wait_s,
        ];
        if counts_and_intervals.contains(&0) || self.answer_bytes == 0 {
            return Err(invalid("a figure of [forge.find] is 0"));
        }
        if self.answer_bytes > MAX_ANSWER_BYTES {
            return Err(invalid(
                "answer_bytes of [forge.find] leaves less than 16 KiB of a hub message",
            ));
        }
        if self.dir.is_some() && self.place().is_none() {
            return Err(invalid("dir of [forge.find] is not an absolute path"));
        }
        Ok(self)
    }

    pub(in crate::adaptor) fn public_for_s(&self) -> u64 {
        u64::from(self.visibility_s) * u64::from(self.visibility_looks)
    }

    pub(in crate::adaptor) fn limit_visibility(&mut self, local: &Self) {
        if self.public_for_s() > local.public_for_s() {
            self.visibility_s = local.visibility_s;
            self.visibility_looks = local.visibility_looks;
        }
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
            visibility_looks,
            hits,
            retry_s,
            ..
        } = self;
        write!(
            f,
            "pace_ms {pace_ms}, every_s {every_s}, visibility_s {visibility_s}, \
             visibility_looks {visibility_looks}, public_cache_s {}, hits {hits}, retry_s {retry_s}",
            self.public_for_s()
        )
    }
}
