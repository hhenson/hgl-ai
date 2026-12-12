//! The Homebrew tap.
//!
//! - `gh tap formula --version V --checksums DIR` renders `Formula/hgl-ai.rb` from
//!   `packaging/hgl-ai.rb.tmpl` (compiled in) with the release archives' URLs and
//!   checksums; the release workflow runs it with the binary it just built.
//! - `gh tap release VERSION` is the bottle flow of the tap's main formula: after the tap
//!   pull request's commit is reviewed clean, run the source repository's bottle workflow
//!   for that commit, check the published bottle against the stanza it gave, put the stanza
//!   on the pull request's branch and ask for a review. Landing is then `gh land`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use base64::Engine as _;
use regex::Regex;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::exec::{self, Gh};
use crate::forge::Comment;
use crate::{Error, Result, Settings, invalid, io_err, short};

/// The release targets, as in `hgl-ai-YEAR.MONTH.COUNT-<target>.tar.gz`.
pub const TARGETS: [&str; 3] = [
    "aarch64-apple-darwin",
    "aarch64-unknown-linux-musl",
    "x86_64-unknown-linux-musl",
];

pub const TEMPLATE: &str = include_str!("../../../packaging/hgl-ai.rb.tmpl");

/// `owner/name` of this repository, whose releases the formula installs.
pub fn this_repository() -> &'static str {
    env!("CARGO_PKG_REPOSITORY")
        .trim_start_matches("https://github.com/")
        .trim_end_matches('/')
}

static HEX64: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[0-9a-f]{64}$").unwrap());
static VERSION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[1-9][0-9]{3}\.([1-9]|1[0-2])\.[1-9][0-9]*$").unwrap());

fn validate_version(version: &str) -> Result<()> {
    if !VERSION.is_match(version) {
        return Err(invalid("expected a bare YEAR.MONTH.COUNT release version"));
    }
    Ok(())
}

pub fn archive_name(version: &str, target: &str) -> String {
    format!("hgl-ai-{version}-{target}.tar.gz")
}

pub fn archive_url(repo: &str, version: &str, target: &str) -> String {
    format!(
        "https://github.com/{repo}/releases/download/{version}/{}",
        archive_name(version, target)
    )
}

/// Checksums from `<dir>/hgl-ai-V-<target>.tar.gz.sha256` (`sha256sum` output).
pub fn read_checksums(dir: &Path, version: &str) -> Result<BTreeMap<String, String>> {
    validate_version(version)?;
    let mut out = BTreeMap::new();
    for t in TARGETS {
        let p = dir.join(format!("{}.sha256", archive_name(version, t)));
        let text =
            std::fs::read_to_string(&p).map_err(io_err(format!("reading {}", p.display())))?;
        let sum = text
            .split_whitespace()
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        if !HEX64.is_match(&sum) {
            return Err(invalid(format!("{}: not a SHA-256", p.display())));
        }
        out.insert(t.to_string(), sum);
    }
    Ok(out)
}

/// The formula for `version`, from `template`.
pub fn render_formula(
    template: &str,
    repo: &str,
    version: &str,
    sums: &BTreeMap<String, String>,
) -> Result<String> {
    validate_version(version)?;
    let mut s = template
        .replace("{{repo}}", repo)
        .replace("{{version}}", version);
    for t in TARGETS {
        let sum = sums
            .get(t)
            .ok_or_else(|| invalid(format!("no checksum for {t}")))?;
        s = s.replace(
            &format!("{{{{url:{t}}}}}", t = t),
            &archive_url(repo, version, t),
        );
        s = s.replace(&format!("{{{{sha256:{t}}}}}", t = t), sum);
    }
    if let Some(i) = s.find("{{") {
        let rest: String = s[i..].chars().take(40).collect();
        return Err(invalid(format!("template placeholder left: {rest}")));
    }
    Ok(s)
}

/// The bottle checksum for `tag` in the stanza `bottle.rb`.
pub fn bottle_sha(stanza: &str, tag: &str) -> Option<String> {
    let re = Regex::new(&format!(r#"{}:\s*"([0-9a-f]{{64}})""#, regex::escape(tag))).ok()?;
    re.captures(stanza).map(|m| m[1].to_string())
}

/// Whether the stanza's `root_url` is the release `version`.
pub fn root_url_ok(stanza: &str, version: &str) -> bool {
    stanza.contains(&format!("releases/download/{version}\""))
}

/// The formula with the stanza after `anchor` (which must occur once, in a formula that has
/// no bottle yet).
pub fn place_stanza(formula: &str, stanza: &str, anchor: &str) -> Result<String> {
    if formula.matches(anchor).count() != 1 {
        return Err(invalid(format!(
            "the formula does not hold {anchor:?} exactly once"
        )));
    }
    if formula.contains("bottle do") {
        return Err(invalid("the formula already has a bottle stanza"));
    }
    Ok(formula.replacen(
        anchor,
        &format!("{anchor}{}\n\n", stanza.trim_end_matches('\n')),
        1,
    ))
}

/// A tap pull request's formula in one of the two states §8's flow gives it (FORGE-12).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TapFormula {
    /// Exactly the rendered formula.
    Exact,
    /// The rendered formula plus the bottle stanza the bottle run added, verified.
    Stanza,
}

/// Judge `found` (the formula on a tap pull request) against `rendered` (from the tagged
/// template and the published digests). It is valid when equal, or when removing one bottle
/// stanza placed after `anchor` gives `rendered` exactly, the stanza's `root_url` is the
/// rendered version's release and its `bottle_tag` checksum is `bottle_sha256`, the digest of
/// the published bottle, as `tap release` verifies it. Anything else is an error.
pub fn check_formula(
    rendered: &str,
    found: &str,
    anchor: &str,
    bottle_tag: &str,
    bottle_sha256: Option<&str>,
) -> Result<TapFormula> {
    if found == rendered {
        return Ok(TapFormula::Exact);
    }
    let differs = || invalid("the tap formula differs from the rendered formula");
    let at = match rendered
        .match_indices(anchor)
        .map(|(i, _)| i)
        .collect::<Vec<_>>()[..]
    {
        [i] => i + anchor.len(),
        _ => {
            return Err(invalid(format!(
                "the rendered formula does not hold {anchor:?} exactly once"
            )));
        }
    };
    let (head, tail) = rendered.split_at(at);
    let middle = found
        .strip_prefix(head)
        .and_then(|rest| rest.strip_suffix(tail))
        .ok_or_else(differs)?;
    let stanza = middle.strip_suffix("\n\n").ok_or_else(differs)?;
    if !stanza.starts_with("  bottle do\n") || !stanza.ends_with("\n  end") {
        return Err(differs());
    }
    if place_stanza(rendered, stanza, anchor)? != found {
        return Err(differs());
    }
    let version = rendered_version(rendered)?;
    if !root_url_ok(stanza, &version) {
        return Err(invalid(format!(
            "the bottle stanza's root_url is not release {version}"
        )));
    }
    let want = bottle_sha(stanza, bottle_tag)
        .ok_or_else(|| invalid(format!("no {bottle_tag} checksum in the bottle stanza")))?;
    // The stanza is executable Ruby. Do not let an extra line, a different
    // source, or a digest hidden in a comment pass as the verified addition.
    let lines: Vec<_> = stanza.lines().collect();
    let ["  bottle do", root, sum, "  end"] = lines.as_slice() else {
        return Err(differs());
    };
    let root = root
        .strip_prefix("    root_url \"")
        .and_then(|s| s.strip_suffix('"'))
        .ok_or_else(differs)?;
    if !root.ends_with(&format!("/releases/download/{version}"))
        || !rendered.contains(&format!("\"{root}/"))
        || !["", "cellar: :any, ", "cellar: :any_skip_relocation, "]
            .iter()
            .any(|cellar| *sum == format!("    sha256 {cellar}{bottle_tag}: \"{want}\""))
    {
        return Err(differs());
    }
    match bottle_sha256 {
        Some(got) if got.eq_ignore_ascii_case(&want) => Ok(TapFormula::Stanza),
        Some(got) => Err(invalid(format!(
            "the published bottle {got} is not the stanza's {want}"
        ))),
        None => Err(invalid(
            "the formula has a bottle stanza; pass the published bottle to verify it",
        )),
    }
}

/// The one release version the rendered formula's archive URLs name.
fn rendered_version(rendered: &str) -> Result<String> {
    static URL: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"/releases/download/([^/"\s]+)/"#).unwrap());
    let mut found = URL.captures_iter(rendered).map(|c| c[1].to_string());
    let first = found
        .next()
        .ok_or_else(|| invalid("the rendered formula names no release"))?;
    if found.any(|v| v != first) {
        return Err(invalid("the rendered formula names more than one release"));
    }
    Ok(first)
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// Review-bot reader and request phrase used by [`release`].
pub trait ReviewBot {
    /// The bot's word on `sha`: `Some(true)` clean, `Some(false)` findings, `None` not yet.
    fn review_of(&self, comments: &[Comment], bot_login: &str, sha: &str) -> Option<bool>;

    /// The phrase appended to a pull request comment to ask the bot for a review.
    fn request_phrase(&self) -> &'static str;
}

#[derive(Debug, Clone)]
pub struct TapOpts {
    pub pr: Option<u64>,
    pub sha: Option<String>,
    pub skip_review_wait: bool,
    pub review_wait: Duration,
    pub run_timeout: Duration,
    pub trailer: Option<String>,
    pub dry_run: bool,
}

impl Default for TapOpts {
    fn default() -> Self {
        TapOpts {
            pr: None,
            sha: None,
            skip_review_wait: false,
            review_wait: Duration::from_secs(30 * 60),
            run_timeout: Duration::from_secs(90 * 60),
            trailer: None,
            dry_run: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TapOutcome {
    /// The stanza is on the branch and a review was asked for.
    Pushed(String),
    Would(String),
    /// Something is not as expected; nothing after it was done.
    Stop(String),
}

fn stop(msg: impl Into<String>) -> Result<TapOutcome> {
    Ok(TapOutcome::Stop(format!("STOP: {}", msg.into())))
}

fn find_file(dir: &Path, name: &str) -> Option<PathBuf> {
    for e in std::fs::read_dir(dir).ok()?.flatten() {
        let p = e.path();
        if p.is_dir() {
            if let Some(f) = find_file(&p, name) {
                return Some(f);
            }
        } else if p.file_name().is_some_and(|n| n == name) {
            return Some(p);
        }
    }
    None
}

fn args(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

/// The bottle flow for `version` of the tap's formula.
pub async fn release<G: Gh, B: ReviewBot>(
    gh: &G,
    s: &Settings,
    bot: &B,
    version: &str,
    o: &TapOpts,
) -> Result<TapOutcome> {
    let t = &s.tap;
    let tap = s.full(&t.repo);
    let source = s.full(&t.source_repo);
    let branch = format!("{}{}-{version}", s.branch_prefix, t.formula);
    let (number, head) = match o.pr {
        Some(n) => {
            let pr = exec::get(gh, &format!("repos/{tap}/pulls/{n}")).await?;
            (
                n,
                pr.pointer("/head/sha")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            )
        }
        None => {
            let open = exec::get(
                gh,
                &format!("repos/{tap}/pulls?state=open&head={}:{branch}", s.owner),
            )
            .await?;
            let Some(pr) = open.as_array().and_then(|a| a.first()).cloned() else {
                return stop(format!("no open pull request on {tap} from {branch}"));
            };
            let n = pr.get("number").and_then(Value::as_u64).unwrap_or(0);
            (
                n,
                pr.pointer("/head/sha")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            )
        }
    };
    let sha = o.sha.clone().unwrap_or(head);
    hgl_ai_proto::check_head(&sha)?;

    if !s.review_bot.is_empty() && !o.skip_review_wait {
        let deadline = Instant::now() + o.review_wait;
        loop {
            let list = exec::get_list(
                gh,
                &format!("repos/{tap}/issues/{number}/comments?per_page=100"),
            )
            .await?;
            let comments: Vec<Comment> = list.iter().map(Comment::from_rest).collect();
            match bot.review_of(&comments, &s.review_bot, &sha) {
                Some(true) => break,
                Some(false) => return stop(format!("the bot has findings on {}", short(&sha))),
                None if o.dry_run || Instant::now() >= deadline => {
                    return stop(format!(
                        "no clean review of {} after {:?}",
                        short(&sha),
                        o.review_wait
                    ));
                }
                None => tokio::time::sleep(Duration::from_secs(60)).await,
            }
        }
    }
    let asset = format!("{}-{version}.{}.bottle.tar.gz", t.formula, t.bottle_tag);
    if o.dry_run {
        return Ok(TapOutcome::Would(format!(
            "would run {} on {source} for release {version} at tap commit {}, check {asset} against its stanza and put the stanza on {tap}#{number}{}",
            t.bottle_workflow,
            short(&sha),
            if s.review_bot.is_empty() {
                ""
            } else {
                ", then ask for a bot review"
            }
        )));
    }

    // The bottle run.
    let started = chrono::Utc::now() - chrono::Duration::seconds(5);
    let dispatch = args(&[
        "workflow",
        "run",
        &t.bottle_workflow,
        "--repo",
        &source,
        "--ref",
        "main",
        "-f",
    ]);
    let mut dispatch = dispatch;
    dispatch.extend([
        format!("release_tag={version}"),
        "-f".into(),
        format!("tap_sha={sha}"),
        "-F".into(),
        "publish=true".into(),
    ]);
    if exec::text(gh, dispatch).await.is_err() {
        return stop("could not start the bottle workflow");
    }
    let runs_path = format!(
        "repos/{source}/actions/workflows/{}/runs?event=workflow_dispatch&per_page=10",
        t.bottle_workflow
    );
    let mut run_id = None;
    for _ in 0..12 {
        tokio::time::sleep(Duration::from_secs(10)).await;
        let v = exec::get(gh, &runs_path).await?;
        run_id = v
            .get("workflow_runs")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .find_map(|r| {
                let created = r
                    .get("created_at")
                    .and_then(Value::as_str)
                    .and_then(crate::forge::types::parse_time)?;
                if created >= started {
                    r.get("id").and_then(Value::as_u64)
                } else {
                    None
                }
            });
        if run_id.is_some() {
            break;
        }
    }
    let Some(run_id) = run_id else {
        return stop("the bottle run did not appear");
    };
    let deadline = Instant::now() + o.run_timeout;
    let conclusion = loop {
        let r = exec::get(gh, &format!("repos/{source}/actions/runs/{run_id}")).await?;
        if r.get("status").and_then(Value::as_str) == Some("completed") {
            break r
                .get("conclusion")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
        }
        if Instant::now() >= deadline {
            return stop(format!(
                "bottle run {run_id} not finished after {:?}",
                o.run_timeout
            ));
        }
        tokio::time::sleep(Duration::from_secs(20)).await;
    };
    if conclusion != "success" {
        return stop(format!("bottle run {run_id} ended {conclusion}"));
    }

    // The stanza it gave, against the published bottle.
    std::fs::create_dir_all(s.data_dir.join("gh"))
        .map_err(io_err("creating the download directory"))?;
    let tmp = tempfile::tempdir_in(s.data_dir.join("gh"))
        .map_err(io_err("making a download directory"))?;
    let (dl, published) = (tmp.path().join("run"), tmp.path().join("published"));
    let rid = run_id.to_string();
    let dl_s = dl.display().to_string();
    if exec::text(
        gh,
        args(&["run", "download", &rid, "-R", &source, "-D", &dl_s]),
    )
    .await
    .is_err()
    {
        return stop(format!("could not download the artifacts of run {run_id}"));
    }
    let Some(rb) = find_file(&dl, "bottle.rb") else {
        return stop(format!("no bottle.rb in run {run_id}"));
    };
    let stanza = std::fs::read_to_string(&rb).map_err(io_err("reading bottle.rb"))?;
    let Some(want) = bottle_sha(&stanza, &t.bottle_tag) else {
        return stop(format!("no {} checksum in the stanza", t.bottle_tag));
    };
    if !root_url_ok(&stanza, version) {
        return stop(format!("the stanza's root_url is not release {version}"));
    }
    let pub_s = published.display().to_string();
    if exec::text(
        gh,
        args(&[
            "release", "download", version, "-R", &source, "-p", &asset, "-D", &pub_s,
        ]),
    )
    .await
    .is_err()
    {
        return stop(format!("could not download {asset}"));
    }
    let bytes =
        std::fs::read(published.join(&asset)).map_err(io_err(format!("reading {asset}")))?;
    let got = sha256_hex(&bytes);
    if got != want {
        return stop(format!("published bottle {got} is not the stanza's {want}"));
    }

    // The stanza on the pull request's branch, then a review.
    let path = format!("repos/{tap}/contents/Formula/{}.rb", t.formula);
    let file = exec::get(gh, &format!("{path}?ref={branch}")).await?;
    let blob = file
        .get("sha")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid("no blob sha of the formula"))?
        .to_string();
    let content: String = file
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or("")
        .split_whitespace()
        .collect();
    let text = base64::engine::general_purpose::STANDARD
        .decode(content)
        .map_err(|e| Error::Response {
            what: path.clone(),
            msg: e.to_string(),
        })
        .and_then(|b| {
            String::from_utf8(b).map_err(|e| Error::Response {
                what: path.clone(),
                msg: e.to_string(),
            })
        })?;
    let new_text = match place_stanza(&text, &stanza, &t.anchor) {
        Ok(x) => x,
        Err(e) => return stop(format!("could not place the stanza: {e}")),
    };
    let mut message = format!(
        "{} {version}: the {} bottle\n\nThe stanza the bottle workflow's publish run gave for the {version} release. The bottle's SHA-256 is that of the published file.\n",
        t.formula, t.bottle_tag
    );
    if let Some(tr) = &o.trailer {
        message.push_str(&format!("\n{}\n", tr.trim_end()));
    }
    let encoded = base64::engine::general_purpose::STANDARD.encode(new_text.as_bytes());
    exec::write(
        gh,
        "PUT",
        &path,
        &[
            ("message", &message),
            ("content", &encoded),
            ("sha", &blob),
            ("branch", &branch),
        ],
    )
    .await?;
    let mut body = format!(
        "[{}] The bottle workflow ran against this pull request's commit `{}`: it built the `{}` bottle and published it to the {version} release. The stanza it gave is now here. The published bottle's SHA-256 is `{got}`, the stanza's.",
        s.controller_runtime,
        short(&sha),
        t.bottle_tag,
    );
    if !s.review_bot.is_empty() {
        body.push_str("\n\n");
        body.push_str(bot.request_phrase());
    }
    exec::write(
        gh,
        "POST",
        &format!("repos/{tap}/issues/{number}/comments"),
        &[("body", &body)],
    )
    .await?;
    Ok(TapOutcome::Pushed(format!(
        "STANZA-PUSHED bottle {got} on {}#{number}",
        t.repo
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::fixture;

    fn sums() -> BTreeMap<String, String> {
        [
            ("aarch64-apple-darwin", 'a'),
            ("aarch64-unknown-linux-musl", 'c'),
            ("x86_64-unknown-linux-musl", 'd'),
        ]
        .into_iter()
        .map(|(t, c)| (t.to_string(), c.to_string().repeat(64)))
        .collect()
    }

    #[test]
    fn formula_golden() {
        let golden = std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../gh/tests/golden/hgl-ai.rb.txt"),
        )
        .unwrap();
        let got = render_formula(TEMPLATE, "hhenson/hgl-ai", "2026.11.1", &sums()).unwrap();
        assert_eq!(got, golden);
        assert!(got.contains("bin.install \"hgl-ai\""));
        assert!(got.contains("depends_on \"git\""));
        assert_eq!(this_repository(), "hhenson/hgl-ai");
    }

    #[test]
    fn formula_refusals() {
        for version in [
            "latest",
            "v2026.11.1",
            "0.1.0",
            "2026.00.1",
            "2026.01.1",
            "2026.13.1",
            "2026.11.0",
            "2026.11.01",
            "2026.11.1-rc.1",
        ] {
            assert!(
                render_formula(TEMPLATE, "o/r", version, &sums()).is_err(),
                "{version}"
            );
        }
        assert!(render_formula(TEMPLATE, "o/r", "2027.1.10", &sums()).is_ok());
        let mut few = sums();
        few.remove("x86_64-unknown-linux-musl");
        assert!(render_formula(TEMPLATE, "o/r", "2026.11.1", &few).is_err());
        assert!(render_formula("{{nope}}", "o/r", "2026.11.1", &sums()).is_err());
    }

    #[test]
    fn checksums_from_files() {
        let dir = tempfile::tempdir().unwrap();
        let expected = sums();
        for (t, sum) in &expected {
            let name = archive_name("2026.11.1", t);
            std::fs::write(
                dir.path().join(format!("{name}.sha256")),
                format!("{sum}  {name}\n"),
            )
            .unwrap();
        }
        assert_eq!(read_checksums(dir.path(), "2026.11.1").unwrap(), expected);
        std::fs::write(
            dir.path()
                .join(format!("{}.sha256", archive_name("2026.11.1", TARGETS[0]))),
            "xyz  f\n",
        )
        .unwrap();
        assert!(read_checksums(dir.path(), "2026.11.1").is_err());
        assert!(read_checksums(dir.path(), "2026.11.2").is_err());
    }

    #[test]
    fn bottle_stanza() {
        let stanza = fixture("bottle.rb.txt");
        assert_eq!(
            bottle_sha(&stanza, "arm64_tahoe").as_deref(),
            Some("e14fa4f10c6286176dd6fe221515e15cb5668ca10a2ab0359338f15d1035e2f3")
        );
        assert_eq!(bottle_sha(&stanza, "x86_64_linux"), None);
        assert!(root_url_ok(&stanza, "0.2.12"));
        assert!(!root_url_ok(&stanza, "0.2.1"));
        let formula = fixture("formula-no-bottle.rb.txt");
        let placed = place_stanza(&formula, &stanza, "  license \"MIT\"\n\n").unwrap();
        assert_eq!(placed, fixture("formula-with-bottle.rb.txt"));
        assert!(
            place_stanza(&placed, &stanza, "  license \"MIT\"\n\n").is_err(),
            "already has one"
        );
        assert!(place_stanza(&formula, &stanza, "  license \"GPL\"\n\n").is_err());
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    /// FORGE-12's tap step: the rendered formula exactly, or it plus a verified stanza.
    #[test]
    fn tap_pull_request_formula_states() {
        let anchor = "  license \"MIT\"\n\n";
        let rendered = fixture("formula-no-bottle.rb.txt");
        let with = fixture("formula-with-bottle.rb.txt");
        let good = "e14fa4f10c6286176dd6fe221515e15cb5668ca10a2ab0359338f15d1035e2f3";
        let check = |found: &str, sha: Option<&str>| {
            check_formula(&rendered, found, anchor, "arm64_tahoe", sha)
        };
        assert_eq!(check(&rendered, None).unwrap(), TapFormula::Exact);
        assert_eq!(check(&with, Some(good)).unwrap(), TapFormula::Stanza);
        // A stanza whose digest does not verify, or one not verified at all.
        let err = check(&with, Some(&"0".repeat(64))).unwrap_err().to_string();
        assert!(err.contains("is not the stanza's"), "{err}");
        assert!(check(&with, None).is_err());
        // A changed formula beside the stanza, or with none.
        let changed = with.replace("license \"MIT\"", "license \"MIT\" # x");
        assert!(check(&changed, Some(good)).is_err());
        let edited = rendered.replace("0.2.12-macos", "0.2.13-macos");
        assert!(check(&edited, None).is_err());
        // A stanza for another release.
        let other = with.replace("download/0.2.12\"", "download/0.2.11\"");
        let err = check(&other, Some(good)).unwrap_err().to_string();
        assert!(err.contains("root_url"), "{err}");
        for changed in [
            with.replace("  bottle do", "  bottle do\n    extra_call"),
            with.replace(
                "root_url \"https://github.com/o/",
                "root_url \"https://github.com/other/",
            ),
            with.replace("sha256 cellar:", "# sha256 cellar:"),
        ] {
            assert!(check(&changed, Some(good)).is_err());
        }
        // Something other than a bottle stanza in the same place.
        let foreign = rendered.replacen(anchor, &format!("{anchor}  revision 1\n\n"), 1);
        assert!(check(&foreign, Some(good)).is_err());
    }

    struct StubBot(Option<bool>);

    impl ReviewBot for StubBot {
        fn review_of(&self, _comments: &[Comment], _bot_login: &str, _sha: &str) -> Option<bool> {
            self.0
        }

        fn request_phrase(&self) -> &'static str {
            "request-review"
        }
    }

    #[tokio::test]
    async fn dry_run_stops_before_the_workflow() {
        let s = crate::testutil::settings();
        let tap = crate::exec::ReadOnly(
            crate::exec::fake::FakeGh::default()
                .on("pulls?state=open&head=hhenson:codex/hgl-0.2.12", "[{\"number\":5,\"head\":{\"sha\":\"1f461fa77bba922fe81383df4c475feb58b7c233\"}}]")
                .on("issues/5/comments", &fixture("comments-clean.json")),
        );
        let o = TapOpts {
            dry_run: true,
            ..TapOpts::default()
        };
        let r = release(&tap, &s, &StubBot(Some(true)), "0.2.12", &o)
            .await
            .unwrap();
        assert!(
            matches!(&r, TapOutcome::Would(w) if w.contains("homebrew-bottle.yml") && w.contains("hgl-0.2.12.arm64_tahoe.bottle.tar.gz")),
            "{r:?}"
        );
        let findings = release(&tap, &s, &StubBot(Some(false)), "0.2.12", &o)
            .await
            .unwrap();
        assert!(
            matches!(&findings, TapOutcome::Stop(w) if w.contains("findings")),
            "{findings:?}"
        );
        let pending = release(&tap, &s, &StubBot(None), "0.2.12", &o)
            .await
            .unwrap();
        assert!(
            matches!(&pending, TapOutcome::Stop(w) if w.contains("no clean review")),
            "{pending:?}"
        );
        let none = crate::exec::ReadOnly(
            crate::exec::fake::FakeGh::default().on("pulls?state=open", "[]"),
        );
        assert!(matches!(
            release(&none, &s, &StubBot(Some(true)), "0.2.12", &o)
                .await
                .unwrap(),
            TapOutcome::Stop(_)
        ));
    }
}
