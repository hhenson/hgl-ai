//! A scripted `gh` for orchestration tests: each run is matched by a substring of its
//! joined arguments, in order of the rules.
use std::sync::Mutex;

use super::*;

// Feed typed landing writes through the scripted runner and its race hooks.
#[macro_export]
macro_rules! scripted_landing {
    () => {
        async fn landing_write(
            &self,
            request: &$crate::exec::MergeRequest,
            write: $crate::exec::LandingWrite,
        ) -> $crate::Result<$crate::exec::Output> {
            self.exec(request.args(write), Some(request.body(write)))
                .await
        }
    };
}
#[allow(unused_imports)]
pub use crate::scripted_landing;

#[derive(Default)]
pub struct FakeGh {
    /// (pattern, output, used once)
    pub rules: Mutex<Vec<(String, Output, bool)>>,
    pub calls: Mutex<Vec<String>>,
    /// (joined arguments, standard input) of each run given one.
    pub inputs: Mutex<Vec<(String, String)>>,
    /// (joined arguments, role token override) recorded for each run.
    pub tokens: Mutex<Vec<(String, Option<String>)>>,
    /// The remote (URL) of each conditional branch update, in order.
    pub remotes: Mutex<Vec<String>>,
}

impl FakeGh {
    /// The bot's last read before the privileged write, and a previously posted
    /// exact-head approval for tests concerned only with the merge and its aftermath.
    pub fn approved_landing(self, full: &str, head: &str, main: &str, pr: &str) -> Self {
        let pull = format!("repos/{full}/pulls/7");
        let owner = full.split('/').next().unwrap();
        let reviews =
            serde_json::json!([{"user":{"login":owner},"state":"APPROVED","commit_id":head}]);
        self.on(
            &format!("--include -- {pull}/reviews"),
            &reviews.to_string(),
        )
        .on(&format!("--hostname github.com -- {pull}"), pr)
        .on(
            &format!("--hostname github.com -- repos/{full}/git/ref/heads/main"),
            &serde_json::json!({"object":{"sha":main}}).to_string(),
        )
    }

    fn push(self, pattern: &str, out: Output, once: bool) -> Self {
        self.rules.lock().unwrap().push((pattern.into(), out, once));
        self
    }
    pub fn on(self, pattern: &str, stdout: &str) -> Self {
        self.push(
            pattern,
            Output {
                ok: true,
                stdout: stdout.into(),
                stderr: String::new(),
            },
            false,
        )
    }
    /// Answers the first matching run only.
    pub fn once(self, pattern: &str, stdout: &str) -> Self {
        self.push(
            pattern,
            Output {
                ok: true,
                stdout: stdout.into(),
                stderr: String::new(),
            },
            true,
        )
    }
    /// Fails the first matching run only.
    pub fn push_fail_once(self, pattern: &str, stderr: &str) -> Self {
        self.push(
            pattern,
            Output {
                ok: false,
                stdout: String::new(),
                stderr: stderr.into(),
            },
            true,
        )
    }
    pub fn fail(self, pattern: &str, stderr: &str) -> Self {
        self.push(
            pattern,
            Output {
                ok: false,
                stdout: String::new(),
                stderr: stderr.into(),
            },
            false,
        )
    }
    /// A failed included API call still writes the response status and body to stdout.
    pub fn fail_included_once(
        self,
        pattern: &str,
        status: u16,
        headers: &str,
        message: &str,
    ) -> Self {
        self.push(
            pattern,
            Output {
                ok: false,
                stdout: format!(
                    "HTTP/2 {status}\n{headers}\n{}",
                    serde_json::json!({"message": message})
                ),
                stderr: format!("gh: {message} (HTTP {status})"),
            },
            true,
        )
    }
    pub fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
    /// The `body` field of the JSON each run sent on standard input, for runs whose
    /// arguments contain `fragment` (a comment posted through the forge port).
    pub fn sent_bodies(&self, fragment: &str) -> Vec<String> {
        self.inputs
            .lock()
            .unwrap()
            .iter()
            .filter(|(args, _)| args.contains(fragment))
            .filter_map(|(_, input)| serde_json::from_str::<serde_json::Value>(input).ok())
            .filter_map(|v| v["body"].as_str().map(str::to_owned))
            .collect()
    }
    pub fn recorded_tokens(&self) -> Vec<(String, Option<String>)> {
        self.tokens.lock().unwrap().clone()
    }
}

/// A selector for an issue comment page in the GitHub adapter fixture.
pub enum CommentPage {
    Any,
    Offset(u32),
    Size(u32),
}

impl CommentPage {
    fn pattern(self) -> String {
        match self {
            Self::Any => "per_page=".into(),
            Self::Offset(page) => format!("&page={page}"),
            Self::Size(size) => format!("per_page={size}"),
        }
    }
}

pub struct CommentRequest {
    pub page: Option<u32>,
    pub size: Option<u32>,
    pub included: bool,
}

/// Script the GitHub issue-comment adapter at its runner boundary. Consumers
/// exercise the typed port and observe requests without depending on the runner.
#[derive(Default)]
pub struct GithubCommentFixture(FakeGh);

impl GithubCommentFixture {
    pub fn page(self, page: CommentPage, reply: &str) -> Self {
        Self(self.0.on(&page.pattern(), reply))
    }

    pub fn page_once(self, page: CommentPage, reply: &str) -> Self {
        Self(self.0.once(&page.pattern(), reply))
    }

    pub fn writer(self, login: &str) -> Self {
        Self(
            self.0
                .on("user", &serde_json::json!({ "login": login }).to_string()),
        )
    }

    pub fn writer_once(self, login: &str) -> Self {
        Self(
            self.0
                .once("user", &serde_json::json!({ "login": login }).to_string()),
        )
    }

    pub fn post(self, reply: &str) -> Self {
        Self(self.0.on("-X POST", reply))
    }

    pub fn refuse_once(self, status: u16, headers: &str, message: &str) -> Self {
        Self(
            self.0
                .fail_included_once("-X POST", status, headers, message),
        )
    }

    pub fn port(&self) -> impl crate::forge::IssueComments + '_ {
        crate::forge::Adapter::Github(crate::forge::github::GithubForge::new(&self.0, "example"))
    }

    pub fn requests(&self) -> Vec<CommentRequest> {
        self.0
            .calls()
            .iter()
            .map(|call| {
                let query_value = |key: &str| {
                    call.split(['?', '&', ' ']).find_map(|part| {
                        part.strip_prefix(key).and_then(|value| value.parse().ok())
                    })
                };
                CommentRequest {
                    page: query_value("page="),
                    size: query_value("per_page="),
                    included: call.split_whitespace().any(|arg| arg == "--include"),
                }
            })
            .collect()
    }

    pub fn posts(&self) -> Vec<String> {
        self.0.sent_bodies("-X POST")
    }
}

impl Gh for FakeGh {
    scripted_landing!();
    /// Scripted: the call `git-push-if BRANCH COMMIT EXPECTED` (or `git-delete-if BRANCH
    /// EXPECTED`) is answered by the rules, after the guards; an answer that says
    /// "up-to-date" is [`BranchUpdated::AlreadyThere`] and a refusal is an error, as the
    /// real push's would be.
    async fn update_branch_if(
        &self,
        update: &BranchUpdate<'_>,
        guards: &[crate::guard::Guard<'_>],
    ) -> Result<BranchUpdated> {
        let args = match update.commit {
            Some(commit) => vec![
                "git-push-if".to_string(),
                update.branch.to_string(),
                commit.to_string(),
                update.expected.to_string(),
            ],
            None => vec![
                "git-delete-if".to_string(),
                update.branch.to_string(),
                update.expected.to_string(),
            ],
        };
        let shown = args.join(" ");
        for guard in guards {
            guard.check(&shown).await?;
        }
        self.remotes.lock().unwrap().push(update.url.to_owned());
        let out = self.exec_with_token(args, None, update.token).await?;
        if !out.ok {
            return Err(Error::Command {
                args: shown,
                msg: out.stderr,
                http_status: None,
            });
        }
        Ok(if out.stdout.contains("up-to-date") {
            BranchUpdated::AlreadyThere
        } else {
            BranchUpdated::Done
        })
    }

    fn git_write_token(&self) -> Result<Option<&str>> {
        Ok(None)
    }

    async fn exec(&self, args: Vec<String>, stdin: Option<Vec<u8>>) -> Result<Output> {
        self.exec_with_token(args, stdin, None).await
    }

    async fn exec_with_token(
        &self,
        args: Vec<String>,
        stdin: Option<Vec<u8>>,
        token: Option<&str>,
    ) -> Result<Output> {
        let joined = args.join(" ");
        self.calls.lock().unwrap().push(joined.clone());
        self.tokens
            .lock()
            .unwrap()
            .push((joined.clone(), token.map(str::to_owned)));
        if let Some(i) = stdin {
            let i = String::from_utf8_lossy(&i).into_owned();
            self.inputs.lock().unwrap().push((joined.clone(), i));
        }
        let mut rules = self.rules.lock().unwrap();
        match rules
            .iter()
            .position(|(p, _, _)| joined.contains(p.as_str()))
        {
            Some(i) => {
                let out = rules[i].1.clone();
                if rules[i].2 {
                    rules.remove(i);
                }
                Ok(out)
            }
            // Most gate fixtures have only the target PR.
            None if joined.starts_with("api --method GET --hostname github.com --include -- ")
                && joined.ends_with("/pulls?state=open&per_page=100") =>
            {
                Ok(Output {
                    ok: true,
                    stdout: "[]".into(),
                    stderr: String::new(),
                })
            }
            // Most landing scripts have no repository configuration files.
            None if args.iter().any(|a| {
                a.contains("/contents/recipes/") || a.contains("/contents/release.toml?ref=")
            }) =>
            {
                Ok(Output {
                    stderr: "gh: Not Found (HTTP 404)".into(),
                    ..Output::default()
                })
            }
            None => Err(Error::Command {
                args: joined,
                msg: "no fake rule".into(),
                http_status: None,
            }),
        }
    }
}
