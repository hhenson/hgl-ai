use super::*;
use serde_json::json;

const HEAD: &str = "1abc111111111111111111111111111111111111";
const BASE: &str = "2222222222222222222222222222222222222222";

fn rule() -> Rule {
    serde_json::from_value(json!({
        "id": "PC-10", "status": "trial", "kind": "judgement",
        "catches": "Interrupted writes", "check": "Is a restart tested?",
        "applies": ["crates/**/*.rs", "diff:added check"],
        "ask": "Report a restart test", "example": "Example", "sources": ["issue"]
    }))
    .unwrap()
}

fn file(name: &str, patch: &str) -> ChangedFile {
    ChangedFile {
        filename: name.into(),
        previous_filename: None,
        additions: 1,
        deletions: 0,
        patch: Some(patch.into()),
    }
}

#[test]
fn selects_active_and_trial_judgement_rules_on_matching_paths() {
    let mut rule = rule();
    assert!(usable(&rule, "alpha", "owner/alpha"));
    rule.status = Status::Active;
    rule.repos = Some(vec!["OwNeR/AlPhA".into()]);
    assert!(usable(&rule, "alpha", "owner/alpha"));
    assert!(!usable(&rule, "beta", "owner/beta"));
    let matches = |file: &ChangedFile| {
        rule.applies
            .iter()
            .any(|pattern| Scope::compile(pattern).unwrap().matches(file))
    };
    assert!(matches(&file("crates/lib.rs", "x")));
    assert!(matches(&file("crates/nested/lib.rs", "x")));
    assert!(!matches(&file("crates/nested/lib.toml", "x")));
    assert!(matches(&file("README.md", "+added check")));
    let mut renamed = file("elsewhere/note.txt", "x");
    renamed.previous_filename = Some("crates/old.rs".into());
    assert!(matches(&renamed));
    rule.status = Status::Retired;
    assert!(!usable(&rule, "alpha", "owner/alpha"));
    rule.status = Status::Active;
    rule.kind = Kind::Mechanical;
    assert!(!usable(&rule, "alpha", "owner/alpha"));
}

fn comment(id: u64, author: Option<&str>, body: &str) -> Comment {
    serde_json::from_value(json!({
        "id": id, "user": author.map(|login| json!({ "login": login })),
        "created_at": "2026-11-01T00:00:00Z", "updated_at": "2026-11-01T00:00:00Z",
        "body": body,
    }))
    .unwrap()
}

#[test]
fn ready_requires_github_author_and_full_current_head() {
    let authors = ["fleet".into()];
    let valid = format!("[codex] Ready: alpha#7 at {}\n", HEAD.to_uppercase());
    let short = format!("[codex] Ready: alpha#7 at {}", &HEAD[..8]);
    let trusted = || comment(1, Some("Fleet"), &valid);
    let forged = || comment(2, Some("outsider"), &format!("{valid}\nSender: fleet"));
    assert!(ready(vec![forged()], &authors, HEAD).is_none());
    assert!(ready(vec![comment(2, Some("fleet[bot]"), &valid)], &authors, HEAD).is_none());
    assert!(ready(vec![comment(2, None, &valid)], &authors, HEAD).is_none());
    assert_eq!(
        ready(vec![forged(), trusted()], &authors, HEAD).unwrap().id,
        1
    );
    assert!(
        ready(
            vec![trusted(), comment(2, Some("fleet"), &short)],
            &authors,
            HEAD
        )
        .is_none()
    );
    assert!(
        ready(
            vec![trusted(), comment(2, Some("fleet"), "[codex] Sent back")],
            &authors,
            HEAD
        )
        .is_none()
    );
}

#[test]
fn drops_ungrounded_and_out_of_scope_findings_and_redacts_output() {
    let secret = ["ghp_", &"x".repeat(30)].concat();
    let patch = format!("@@ -1 +1,2 @@\n+write new state\n+{secret}");
    let files = [
        file("crates/lib.rs", &patch),
        file("README.md", "+same issue"),
    ];
    let evidence: Vec<_> = files
        .iter()
        .map(|f| Evidence {
            source: f,
            file: f.filename.clone(),
            patch: redact(f.patch.as_deref().unwrap()),
        })
        .collect();
    let rule = rule();
    let rules = [Applicable {
        rule: &rule,
        files: vec![&evidence[0]],
    }];
    let mut run = Run {
        repo: "alpha".into(),
        pr: 7,
        head: HEAD.into(),
        main: BASE.into(),
        ready_comment: 1,
        rules_version: 30,
        seat: Seat::new("scan").unwrap(),
        runtime: Runtime::Codex,
        model: "cheap".into(),
        effort: None,
        checked_rules: vec![rule.id.clone()],
        status: RunStatus::Failed,
        verdict: None,
        findings: Vec::new(),
        tokens: None,
    };
    let finding = |rule: &str, file: &str, quote: &str| {
        json!({
            "rule": rule, "file": file, "line": 1, "quote": quote,
            "why": format!("No restart test. {secret}")
        })
    };
    let answer = json!({
        "repo": "alpha", "pr": 7, "head": HEAD, "rules_version": 30, "model": "cheap",
        "verdict": "pass", "findings": [
            finding("PC-99", "crates/lib.rs", "write new state"),
            finding("PC-10", "README.md", "same issue"),
            finding("PC-10", "crates/lib.rs", "fabricated excerpt"),
            finding("PC-10", "crates/lib.rs", &secret),
            {"missing": "field"},
            finding("PC-10", "crates/lib.rs", "write new state"),
            finding("PC-10", "crates/lib.rs", "write new state")
        ],
    });
    let input = prompt(
        &run,
        &format!("Ready with {secret}\u{1b}[31m"),
        &evidence,
        &rules,
    )
    .unwrap();
    assert!(!input.contains(&secret) && !input.contains('\u{1b}'));
    assert!(input.contains("[redacted]"));

    run.finish(
        Reply {
            status: RunStatus::Complete,
            text: answer.to_string(),
            tokens: None,
        },
        &rules,
    );
    assert_eq!(run.verdict, Some(Verdict::Findings));
    assert_eq!(run.findings.len(), 1);
    assert_eq!(run.findings[0].why, "No restart test. [redacted]");
    assert!(!serde_json::to_string(&run).unwrap().contains(&secret));
}
