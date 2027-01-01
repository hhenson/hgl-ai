//! Reading what a release published (hgl-ai#4356): the files of its release page, the package
//! index, the Marketplace, and the pull request of the tap. An answer that is not whole is an
//! error, never a part. The index and the Marketplace get no credential.

use anyhow::{Context as _, Result, anyhow, bail, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use hgl_ai_kit::hub::is_head;
use serde_json::Value;

use super::{
    Client, Session, address, app,
    figures::Public,
    http::{Get, Got},
    limit,
};
use crate::{
    assets::Asset,
    list::Entry,
    published::{self, IndexFile, Indexed, Page, PageFile, Sum},
    redact::line,
    tap::{Changed, Checked, Pull},
};

/// A checksum file is one line. More of a file than this is read and not kept.
const MOST_TEXT: usize = 4096;

/// The whole list as `read` takes each entry, or an error.
fn whole<T>(all: &[Value], what: &str, read: impl Fn(&Value) -> Option<T>) -> Result<Vec<T>> {
    let all: Option<Vec<T>> = all.iter().map(read).collect();
    all.with_context(|| format!("GitHub gave {what} that cannot be read"))
}

fn word(value: &Value) -> Option<String> {
    value.as_str().map(str::to_owned)
}

fn sum(got: Got) -> Sum {
    Sum {
        sha256: got.sha256,
        size: got.size,
        text: got.kept.and_then(|bytes| String::from_utf8(bytes).ok()),
    }
}

impl Session<'_> {
    pub(super) async fn released(&self, tag: &str) -> Result<Option<Page>> {
        let Some(page) = self.get(&["releases", "tags", tag], &[]).await? else {
            return Ok(None);
        };
        ensure!(
            page["draft"] == false && page["tag_name"] == tag,
            "GitHub answered with another release page than that of {tag}"
        );
        let files = page["assets"].as_array();
        let files = files.context("GitHub gave a release page without its files")?;
        let files = whole(files, "a file of a release page", |file| {
            let asset = serde_json::from_value::<Asset>(file.clone()).ok()?;
            let url = word(&file["browser_download_url"])?;
            Some(PageFile { asset, url })
        })?;
        let url = word(&page["html_url"]);
        Ok(Some(Page {
            url: url.context("GitHub gave a release page without its address")?,
            slug: format!("{}/{}", self.owner, self.repo),
            files,
        }))
    }

    pub(super) async fn file(&self, id: u64) -> Result<Sum> {
        let id = id.to_string();
        let url = self.url(&["releases", "assets", &id], &[])?;
        let authorization = self.with_token(app::Secret::bearer).await?;
        let got = self.client.http.read(Get {
            url: &url,
            authorization: Some(&authorization),
            accept: "application/octet-stream",
            max: self.figures.max_file,
            keep: MOST_TEXT,
            wait: limit(self.figures.file_wait),
        });
        let got = got.await?;
        ensure!(
            got.status == 200,
            "GitHub answered {} to a file of the release",
            got.status
        );
        Ok(sum(got))
    }

    pub(super) async fn pulls(&self, branch: &str) -> Result<Vec<Pull>> {
        let head = format!("{}:{branch}", self.owner);
        let query = [("head", &*head), ("base", "main"), ("state", "all")];
        let all = self.all(&["pulls"], &query, None).await?;
        let pulls = whole(&all, "a pull request", |pull| {
            let head = word(&pull["head"]["sha"]).filter(|head| is_head(head))?;
            let is_its = pull["head"]["ref"] == branch && pull["base"]["ref"] == "main";
            let is_merged = pull["merged_at"].is_string();
            let is_open = pull["state"] == "open";
            let merged = match is_merged {
                true => Some(word(&pull["merge_commit_sha"]).filter(|at| is_head(at))?),
                false => None,
            };
            let number = pull["number"].as_u64()?;
            let url = line(pull["html_url"].as_str()?);
            let pull = Pull {
                number,
                head,
                url,
                merged,
            };
            // One of another branch is no answer to what was asked.
            is_its.then_some((is_open || is_merged).then_some(pull))
        })?;
        Ok(pulls.into_iter().flatten().collect())
    }

    pub(super) async fn changed(&self, pull: &Pull) -> Result<Vec<Changed>> {
        let files = match pull.merged {
            // What it changed does not move any more.
            Some(_) => {
                let number = pull.number.to_string();
                self.all(&["pulls", &number, "files"], &[], None).await?
            }
            // The files of this head itself: the branch can move between two reads. GitHub names
            // at most 300, and with more than the formulae one of the first is another file.
            None => {
                let range = format!("main...{}", pull.head);
                let compared = self.get(&["compare", &range], &[]).await?;
                let compared = compared.context("GitHub does not have the pull request's head")?;
                let files = compared["files"].as_array().cloned();
                files.unwrap_or_default()
            }
        };
        ensure!(
            !files.is_empty(),
            "GitHub names no file of pull request {}",
            pull.number
        );
        whole(&files, "a file of a pull request", |file| {
            Some(Changed {
                file: word(&file["filename"])?,
                status: word(&file["status"])?,
            })
        })
    }

    /// GitHub lists the oldest first.
    pub(super) async fn first_commit(&self, number: u64) -> Result<String> {
        let number = number.to_string();
        let first = self.first(&["pulls", &number, "commits"], |_| true).await?;
        let first = first.and_then(|commit| word(&commit["sha"]));
        let first = first.filter(|at| is_head(at));
        first.with_context(|| format!("GitHub gave no first commit of pull request {number}"))
    }

    pub(super) async fn text(&self, path: &str, at: &str) -> Result<Option<String>> {
        ensure!(at == "main" || is_head(at), "not a commit");
        let mut parts = vec!["contents"];
        parts.extend(path.split('/'));
        let Some(file) = self.get(&parts, &[("ref", at)]).await? else {
            return Ok(None);
        };
        // It has line ends of its own.
        let text: Option<String> = match file["encoding"] == "base64" {
            true => file["content"]
                .as_str()
                .map(|t| t.split_whitespace().collect()),
            false => None,
        };
        let text = text.and_then(|text| STANDARD.decode(text).ok());
        let text = text.and_then(|bytes| String::from_utf8(bytes).ok());
        let text = text.with_context(|| format!("GitHub gave {path} without its text"))?;
        Ok(Some(text))
    }

    pub(super) async fn checked(&self, head: &str) -> Result<Vec<Checked>> {
        ensure!(is_head(head), "not a commit");
        let path = ["commits", head, "check-runs"];
        let runs = self.all(&path, &[], Some("check_runs")).await?;
        whole(&runs, "a check", |run| {
            Some(Checked {
                id: run["id"].as_u64()?,
                name: word(&run["name"])?,
                head: word(&run["head_sha"])?,
                app: word(&run["app"]["slug"]).unwrap_or_default(),
                is_over: run["status"].as_str()? == "completed",
                conclusion: word(&run["conclusion"]),
            })
        })
    }
}

fn index(figures: &Public) -> Result<&str> {
    let base = figures.index_base.as_deref();
    base.context("[release.public] index_base is not set, so no package can be checked")
}

fn market(figures: &Public) -> Result<&str> {
    let base = figures.market_base.as_deref();
    base.context("[release.public] market_base is not set, so no plugin can be checked")
}

impl Client {
    /// See [`crate::sources::Publisher::can_check`].
    pub(super) fn has_places(&self, r: &Entry) -> Result<()> {
        published::can_check(r)?;
        let figures = self.figures.now(&self.list);
        if !r.pypi.is_empty() {
            index(&figures)?;
        }
        if published::has_market(r) {
            market(&figures)?;
        }
        Ok(())
    }

    /// An answer in JSON from another place than GitHub. `None`: there is no such thing.
    async fn elsewhere(&self, figures: &Public, url: &str, who: &str) -> Result<Option<Value>> {
        let got = self.http.read(Get {
            url,
            authorization: None,
            accept: "application/json",
            max: figures.max_bytes,
            keep: figures.max_bytes,
            wait: limit(figures.answer_wait),
        });
        let got = got.await.with_context(|| format!("{who} cannot be read"))?;
        match got.status {
            200 => {
                let value = serde_json::from_slice(&got.kept.unwrap_or_default());
                value.map_err(|_| anyhow!("the answer of {who} is not JSON"))
            }
            404 => Ok(None),
            status => bail!("{who} answered {status}"),
        }
    }

    pub(super) async fn at_index(&self, package: &str, version: &str) -> Result<Option<Indexed>> {
        let figures = self.figures.now(&self.list);
        let url = address(index(&figures)?, &[package, version, "json"], &[])?;
        let of = self.elsewhere(&figures, &url, "the package index");
        let Some(of) = of.await? else {
            return Ok(None);
        };
        let bad = || format!("the package index gave {package} in a way that cannot be read");
        let files = of["urls"].as_array().with_context(bad)?.iter().map(|file| {
            Some(IndexFile {
                name: word(&file["filename"])?,
                url: word(&file["url"])?,
                size: file["size"].as_u64()?,
                sha256: word(&file["digests"]["sha256"])?,
                yanked: file["yanked"].as_bool().unwrap_or(false),
            })
        });
        let files: Option<Vec<_>> = files.collect();
        Ok(Some(Indexed {
            page: word(&of["info"]["release_url"]).with_context(bad)?,
            files: files.with_context(bad)?,
        }))
    }

    pub(super) async fn read_indexed(&self, file: &IndexFile) -> Result<Sum> {
        let figures = self.figures.now(&self.list);
        let name = line(&file.name);
        let got = self.http.read(Get {
            url: &file.url,
            authorization: None,
            accept: "application/octet-stream",
            max: figures.max_file,
            keep: 0,
            wait: limit(figures.file_wait),
        });
        let got = got
            .await
            .with_context(|| format!("{name} cannot be read from the package index"))?;
        ensure!(
            got.status == 200,
            "the package index answered {} to {name}",
            got.status
        );
        Ok(sum(got))
    }

    /// The newest versions come first, and one that was just published is among them, also
    /// while the Marketplace has not approved it.
    pub(super) async fn at_market(&self, plugin: &str, version: &str) -> Result<Option<String>> {
        let figures = self.figures.now(&self.list);
        let base = market(&figures)?;
        let url = address(base, &["api", "plugins", plugin, "updates"], &[])?;
        let of = self.elsewhere(&figures, &url, "the Marketplace").await?;
        let of = of.with_context(|| format!("the Marketplace has no plugin {plugin}"))?;
        let updates = of.as_array();
        let updates = updates.context("the Marketplace's answer is no list of versions")?;
        let has = updates.iter().any(|update| update["version"] == version);
        match has {
            true => address(base, &["plugin", plugin], &[]).map(Some),
            false => Ok(None),
        }
    }
}
