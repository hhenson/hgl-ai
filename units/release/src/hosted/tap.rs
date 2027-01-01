//! The formula of a release, and the tap's pull request with it.

use std::fs;

use anyhow::{Context as _, Result, bail, ensure};
use hgl_ai_kit::command::Done;
use serde_json::json;

use super::{Run, files};
use crate::{
    formula,
    github::figures::{App, Public},
    published::{self, Page},
    tap::{Pull, Tap, the_one},
};

/// The App's key in a file that only this login can read, which is where the client reads it.
struct Key(std::path::PathBuf);

impl Key {
    fn new(run: &Run) -> Result<Self> {
        use std::{io::Write as _, os::unix::fs::OpenOptionsExt as _};
        let text = run.word("TAP_APP_PRIVATE_KEY");
        let text =
            text.context("set the TAP_APP_PRIVATE_KEY secret to the tap App's private key")?;
        let name = format!("tap-app-key-{}", hgl_ai_kit::hub::new_id());
        let key = Self(run.temp()?.join(name));
        let mut options = fs::OpenOptions::new();
        let file = options.write(true).create_new(true).mode(0o600);
        writeln!(file.open(&key.0)?, "{text}")?;
        Ok(key)
    }
}

impl Drop for Key {
    fn drop(&mut self) {
        drop(fs::remove_file(&self.0));
    }
}

impl Run {
    fn template(&self, path: &str) -> Result<String> {
        let text = fs::read_to_string(self.root.join(path));
        text.with_context(|| format!("the checkout has no {path}"))
    }

    fn the_tap(&self, version: &str) -> Result<Tap> {
        let tap = Tap::of(self.entry()?, version)?;
        tap.context("the release list has no tap for this release")
    }

    /// Render the one formula by the checksum files of the archives that were built.
    pub(super) fn formula(&self, out: &str) -> Result<Done> {
        let version = self.version()?;
        let tap = self.the_tap(version)?;
        let [of] = &tap.formulae[..] else {
            bail!("the release list has more than one formula for this release");
        };
        let template = of.template.as_deref();
        let template = template.context("the release list names no template of the formula")?;
        let sums = files::sums(&self.dist()?, &self.files(version)?)?;
        let template = self.template(template)?;
        let slug = self.word("GITHUB_REPOSITORY")?;
        let text = formula::render(&template, slug, version, &sums)?;
        let to = self.root.join(out);
        if let Some(dir) = to.parent() {
            fs::create_dir_all(dir)?;
        }
        fs::write(to, text)?;
        Ok(Done::new(json!({ "formula": of.name }), ""))
    }

    /// Open the tap's pull request where there is none, or check the one that is there, open or
    /// merged.
    pub(super) async fn tap(&self) -> Result<Done> {
        let (version, commit) = (self.version()?, self.commit()?);
        let tap = self.the_tap(version)?;
        let app_id = self.word("TAP_APP_ID").ok().and_then(|id| id.parse().ok());
        let app_id =
            app_id.context("set the TAP_APP_ID repository variable to the tap App's id")?;
        let key = Key::new(self)?;
        let key_file = key.0.to_str().context("RUNNER_TEMP is no text")?.to_owned();

        let public = self.public()?;
        let client = self.client(public.clone())?;
        let session = self.session(&client)?;
        self.has_tag(&session, version, commit).await?;
        let page = session.released(version).await?;
        let mut page = page.with_context(|| format!("the release {version} is not published"))?;
        // A bottle that the list does not name vouches for no stanza.
        let wanted = published::wanted(self.entry()?, version, |_| false)?;
        let wanted = wanted.context("the release list has no release page")?;
        page.files.retain(|file| {
            let name = &file.asset.name;
            let mut bottles = wanted.bottles.iter().chain(&wanted.optional);
            !name.ends_with(".bottle.tar.gz") || bottles.any(|bottle| bottle == name)
        });
        let mut rendered = Vec::new();
        for of in &tap.formulae {
            let name = &of.name;
            let template = of.template.as_deref();
            let template = template.with_context(|| format!("{name} has no template"))?;
            let template = self.template(template)?;
            let sums = page.sums(name, version);
            let text = formula::render(&template, &page.slug, version, &sums)?;
            rendered.push((name.as_str(), text));
        }

        let app = App { app_id, key_file };
        let client = self.client(Public { app, ..public })?;
        let session = client.formula(&tap.repo).await?;
        let pulls = session.pulls(&tap.branch).await?;
        if let Some(pull) = the_one(&tap, &pulls)? {
            let text = is_right(&session, pull, version, &rendered, &page).await?;
            return Ok(Done::new(json!({ "pull": pull.number }), text));
        }
        let title = format!("{} {version}", self.entry()?.repo);
        for (name, text) in &rendered {
            let file = formula::file(name);
            session.put_text(&tap.branch, &file, text, &title).await?;
        }
        let (web, slug) = (self.word("GITHUB_SERVER_URL")?, &page.slug);
        let run = self.word("GITHUB_RUN_ID")?;
        let body = format!(
            "The formula of [{title}]({}), rendered from the checksums of the published archives in \
             [this run]({web}/{slug}/actions/runs/{run}).",
            page.url
        );
        let url = session.open_pull(&tap.branch, &title, &body).await?;
        Ok(Done::new(json!({ "opened": url }), url))
    }
}

/// Check the formulae at the head and, once it is merged, as they came to `main`: each is the
/// rendered one, or that with the stanza of a published bottle.
async fn is_right(
    session: &crate::github::Session<'_>,
    pull: &Pull,
    version: &str,
    rendered: &[(&str, String)],
    page: &Page,
) -> Result<String> {
    let number = pull.number;
    let read = async |file: &str, at: &str| {
        let text = session.text(file, at).await?;
        text.with_context(|| format!("the tap has no {file} at {at}"))
    };
    let mut said = String::new();
    for at in std::iter::once(&pull.head).chain(&pull.merged) {
        for (name, want) in rendered {
            let file = formula::file(name);
            let found = read(&file, at).await?;
            ensure!(
                formula::is_rendered(name, version, want, &found, page),
                "tap pull request #{number}: {file} at {at} is neither the rendered formula nor \
                 that with the stanza of a published bottle"
            );
            let is_bottled = found != *want;
            if is_bottled {
                // The bottle was built from the first commit, before its stanza was added.
                let first = session.first_commit(number).await?;
                ensure!(
                    read(&file, &first).await? == *want,
                    "tap pull request #{number}: the formula commit {first} was changed"
                );
            }
            let kind = if is_bottled { "stanza" } else { "exact" };
            said += &format!("tap pull request #{number}: {file} at {at} is right ({kind})\n");
        }
    }
    Ok(said + "no other one is opened\n")
}
