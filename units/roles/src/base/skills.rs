//! Only main supplies the catalogue. Opening a skill still goes through record.
use crate::{
    Result,
    child::Prefix,
    git::TreeGit,
    job::{Job, matches},
    limits::{Limits, SKILL_BYTES},
    lines::REPO,
    open,
};
use serde::Deserialize;
use serde_json::Value;
use std::path::Path;

const HEADING: &str = "Skills for your role. Open a relevant skill with its command.\n";
const HEADER_BYTES: u64 = 16384;

pub(super) fn sources(j: &Job, rules: &Value, limits: &Limits) -> Vec<String> {
    let mut repos = Vec::new();
    let rows = &rules["context"]["skills"];
    if !rows.is_object() || limits.count(&SKILL_BYTES) == 0 {
        return repos;
    }
    let allowed = open::readable(j, limits);
    let group = if j.seat["kind"] == "worker" {
        "workers"
    } else {
        "control"
    };
    for key in ["all", group, &j.role] {
        for source in rows[key]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            let repo = if source == "{task}" { j.repo() } else { source };
            if !repo.starts_with('-')
                && matches(repo, REPO)
                && allowed.iter().any(|r| r == repo)
                && !repos.iter().any(|r| r == repo)
            {
                repos.push(repo.to_owned());
            }
        }
    }
    repos
}

#[derive(Deserialize)]
struct Skill {
    name: Option<String>,
    description: String,
    metadata: Metadata,
}

#[derive(Deserialize)]
struct Metadata {
    roles: Vec<String>,
}

pub(super) struct Index<'a> {
    role: &'a str,
    cap: usize,
    pub(super) text: String,
}

impl<'a> Index<'a> {
    pub(super) fn new(j: &'a Job, limits: &Limits) -> Self {
        Self {
            role: &j.role,
            cap: limits.count(&SKILL_BYTES) as usize,
            text: String::new(),
        }
    }

    pub(super) async fn add(
        &mut self,
        repo: &str,
        git: &TreeGit,
        dir: &Path,
        main: &str,
    ) -> Result<()> {
        // ls-tree orders the paths by bytes. Ignore links, submodules and nested skills.
        let args = ["ls-tree", "-rz", main, "--", ".agents/skills/"];
        let tree = git.stoppable_bytes(dir, args).await?;
        for (i, entry) in tree.split(|b| *b == 0).enumerate() {
            // Let Control poll replies even across runs of non-skill paths.
            if i > 0 && i.is_multiple_of(64) {
                tokio::task::yield_now().await;
            }
            if git.stop.stopped() || self.text.len() >= self.cap {
                break;
            }
            let Ok(entry) = std::str::from_utf8(entry) else {
                continue;
            };
            let Some((object, path)) = entry.split_once('\t') else {
                continue;
            };
            let Some(name) = path
                .strip_prefix(".agents/skills/")
                .and_then(|p| p.strip_suffix("/SKILL.md"))
            else {
                continue;
            };
            if !object.starts_with("100") || !matches(name, REPO) {
                continue;
            }
            let at = format!("{main}:{path}");
            let args = ["cat-file", "blob", &at];
            let prefix = Prefix::FrontMatter(HEADER_BYTES);
            let out = git.stoppable_output(dir, args, None, Some(prefix)).await?;
            // A complete header can close the pipe before cat-file finishes.
            if let Ok(skill) = serde_yaml_ng::from_slice(&out.stdout) {
                self.include(repo, name, path, skill);
            }
        }
        Ok(())
    }

    fn include(&mut self, repo: &str, name: &str, path: &str, skill: Skill) {
        if skill.name.as_deref().is_some_and(|n| n != name)
            || !skill.metadata.roles.iter().any(|role| role == self.role)
        {
            return;
        }
        let description = skill
            .description
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if description.is_empty() || description.contains(char::is_control) {
            return;
        }
        let heading = if self.text.is_empty() { HEADING } else { "" };
        let line = format!("- {name} — {description} (hgl-ai record {repo} {path})\n");
        if self.text.len() + heading.len() + line.len() <= self.cap {
            self.text.push_str(heading);
            self.text.push_str(&line);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        base::{Base, TIP},
        job::example,
        prompt, scripted,
    };
    use serde_json::json;

    #[tokio::test]
    async fn reviewer_sees_only_matching_main_skills_across_sessions() {
        let f = scripted::fixture();
        let dir = f.dir.join("src");
        // The fixture's HEAD is topic. The only listing requested must be main.
        std::fs::write(dir.join(".git/HEAD"), "ref: refs/heads/topic\n").unwrap();
        let branch = dir.join(".agents/skills/branch-only");
        std::fs::create_dir_all(&branch).unwrap();
        let review = "---\nname: audit\ndescription: >-\n  Review\n  changes\nmetadata:\n  roles: [reviewer]\n---\nBody";
        std::fs::write(
            branch.join("SKILL.md"),
            review.replace("audit", "branch-only"),
        )
        .unwrap();
        let tree = "100644 blob a\t.agents/skills/audit/SKILL.md\0\
                    100644 blob b\t.agents/skills/build/SKILL.md\0\
                    100644 blob c\t.agents/skills/check/SKILL.md\0";
        let rules = json!({"context":{"skills":{"all":["private"],"workers":["{task}"],"reviewer":["demo"]}}});
        let limits = Limits::default();
        let mut j = Job::parse(&example("review-with-effort")).unwrap();
        let mut prompts = Vec::new();
        for session in ["first", "second"] {
            j.binding.session = Some(session.into());
            assert_eq!(sources(&j, &rules, &limits), ["demo"]);
            f.script.expect(&[
                ("ls-tree -rz refs/layers/main -- .agents/skills/", 0, tree),
                (
                    "cat-file blob refs/layers/main:.agents/skills/audit/SKILL.md",
                    0,
                    review,
                ),
                (
                    "cat-file blob refs/layers/main:.agents/skills/build/SKILL.md",
                    0,
                    "---\ndescription: Build\nmetadata:\n  roles:\n    - implementor\n---\n",
                ),
                (
                    "cat-file blob refs/layers/main:.agents/skills/check/SKILL.md",
                    0,
                    "---\ndescription: Check\nmetadata:\n  roles: [review-final]\n---\n",
                ),
            ]);
            let mut index = Index::new(&j, &limits);
            index.add("demo", &f.trees.git, &dir, TIP).await.unwrap();
            prompts.push(prompt::start(&Base {
                skills: index.text,
                ..Base::default()
            }));
        }
        f.script.done();
        assert_eq!(prompts[0], prompts[1]);
        assert_eq!(
            prompts[0],
            format!(
                "{HEADING}- audit — Review changes (hgl-ai record demo .agents/skills/audit/SKILL.md)\n"
            )
        );
    }

    #[test]
    fn sources_follow_the_seat_group_and_record_permissions() {
        let mut j = Job::parse(&example("review-with-effort")).unwrap();
        let limits = Limits::default();
        let rows = |skills: Value| sources(&j, &json!({"context":{"skills":skills}}), &limits);
        assert_eq!(rows(json!({"all":["demo","private"]})), ["demo"]);
        assert!(rows(json!({"control":["demo"]})).is_empty());
        assert!(rows(json!({"implementor":["demo"]})).is_empty());
        j.seat["kind"] = json!("topic");
        j.role = "architect".into();
        let rules = json!({"context":{"skills":{"workers":["demo"],"control":["private"]}}});
        assert!(sources(&j, &rules, &limits).is_empty());
        let rules = json!({"context":{"skills":{"control":["demo"]}}});
        assert_eq!(sources(&j, &rules, &limits), ["demo"]);
    }

    #[tokio::test]
    async fn a_controller_end_interrupts_a_stalled_header_and_skips_the_next() {
        let mut f = scripted::fixture();
        let dir = f.dir.join("src");
        let j = Job::parse(&example("review-with-effort")).unwrap();
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        let mut control = crate::soft_limit::Control::new(&j, rx);
        f.trees.git.under(control.stop.clone());
        f.script.expect(&[(
            "ls-tree",
            0,
            "100644 blob a\t.agents/skills/a/SKILL.md\0\
             100644 blob b\t.agents/skills/b/SKILL.md\0",
        )]);
        f.script
            .expect_silence("cat-file blob refs/layers/main:.agents/skills/a/SKILL.md");
        let mut index = Index::new(&j, &Limits::default());
        // Control polls the scan first. Only a pending read lets it take this end.
        tx.send(json!({"turn":j.turn_id,"reason":"stop","decision":{"action":"end"}}))
            .await
            .unwrap();
        let scan = index.add("demo", &f.trees.git, &dir, TIP);
        assert!(control.step(scan).await.is_err());
        assert!(control.ended().is_some());
        assert!(index.text.is_empty());
        f.script.done();
    }

    #[tokio::test]
    async fn only_the_header_is_read_and_only_whole_lines_fit() {
        let bytes =
            b"---\r\ndescription: Check\r\nmetadata:\r\n  roles:\r\n    - reviewer\r\n---\r\nBody";
        let mut input = bytes.as_slice();
        let prefix = Prefix::FrontMatter(HEADER_BYTES);
        let yaml = prefix.read(&mut input).await.unwrap();
        let skill = serde_yaml_ng::from_slice(&yaml).unwrap();
        assert_eq!(input, b"Body");
        let mut index = Index {
            role: "reviewer",
            cap: HEADING.len(),
            text: String::new(),
        };
        index.include("demo", "check", ".agents/skills/check/SKILL.md", skill);
        assert!(index.text.is_empty());
        assert!(
            prefix
                .read(b"---\ndescription: unclosed".as_slice())
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            Prefix::FrontMatter(9)
                .read(b"---\nx\n---more".as_slice())
                .await
                .unwrap()
                .is_empty()
        );
    }
}
