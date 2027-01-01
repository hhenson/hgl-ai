//! What a formula of the tap may say (hgl-ai#4356): `formula_right` of `tooling/release-run.sh`,
//! and `formula` and `check` of `ci/tap-formula.sh`. A formula is Ruby that Homebrew runs, so a
//! line that cannot be checked is refused. Nothing here reads or writes.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::LazyLock,
};

use anyhow::{Context as _, Result, bail, ensure};
use regex::Regex;

use crate::{
    published::{Page, short},
    redact::line,
    tap::Formula,
};

macro_rules! pattern {
    ($name:ident, $text:literal) => {
        static $name: LazyLock<Regex> = LazyLock::new(|| Regex::new($text).expect("a pattern"));
    };
}

pattern!(URL, r#"^\s*url\s+"([^"]*)"$"#);
pattern!(ROOT_URL, r#"^\s*root_url\s+"([^"]*)"$"#);
pattern!(SHA256, r#"^\s*sha256\s+"([0-9a-f]{64})"$"#);
pattern!(
    BOTTLE,
    r#"^\s*sha256\s+(?:cellar:[^"]*,\s+)?([a-z0-9_]+):\s+"([0-9a-f]{64})"$"#
);
pattern!(COMMENT, r"^\s*#(?:[^{]|$)");
// A word that names an address or a checksum, wherever it stands in a line.
pattern!(
    WORD,
    r"(?:^|[^A-Za-z0-9_])(?:url|root_url|mirror|sha256)(?:[^A-Za-z0-9_]|$)"
);
// The middle of a hyphened word, as in a text such as `<hub-url-from-the-server>`.
pattern!(HYPHENED, r"[A-Za-z0-9]-url-[A-Za-z0-9]");
pattern!(DIGEST_OF, r"\{\{sha256:([A-Za-z0-9_-]+)\}\}");

/// The formula's file in the tap.
pub fn file(name: &str) -> String {
    format!("Formula/{name}.rb")
}

/// Check that the formula installs from each of its own archives and from nothing else, each with
/// the checksum of the file that is published, and that its bottles are those that are published.
pub fn is_right(of: &Formula, version: &str, text: &str, page: &Page) -> Result<()> {
    let file = file(&of.name);
    // The address that still wants its checksum: its file, and what is published for that.
    let mut open: Option<(&str, &str)> = None;
    let (mut archives, mut bottles) = (BTreeSet::new(), BTreeSet::new());
    let mut roots = 0;
    let published = page.bottles(&of.name, version);
    for text in text.lines() {
        if let Some(found) = URL.captures(text) {
            let url = &found[1];
            ensure!(open.is_none(), "{file} has an address without a checksum");
            let its = page.files.iter().find(|file| file.url == url);
            let its = its.with_context(|| {
                format!(
                    "{file} names {}, which is no file of this release",
                    line(url)
                )
            })?;
            let asset = its.asset.name.as_str();
            ensure!(
                of.archives.iter().any(|own| own == asset),
                "{file} names {asset}, which is no archive of this formula"
            );
            ensure!(archives.insert(asset), "{file} names {asset} twice");
            let sum = page.digest(asset);
            let sum = sum.with_context(|| format!("GitHub gives no checksum of {asset}"))?;
            open = Some((asset, sum));
        } else if let Some(found) = ROOT_URL.captures(text) {
            ensure!(
                page.base() == Some(&found[1]),
                "{file} has its bottle at {}, not at this release",
                line(&found[1])
            );
            roots += 1;
        } else if let Some(found) = SHA256.captures(text) {
            let (asset, sum) = open.take().with_context(|| {
                format!("{file} has the checksum {} for no file", short(&found[1]))
            })?;
            ensure!(
                &found[1] == sum,
                "{file} has the checksum {} for {asset}, and the published file has {}",
                short(&found[1]),
                short(sum)
            );
        } else if let Some(found) = BOTTLE.captures(text) {
            let on = published.iter().find(|(tag, _)| *tag == &found[1]);
            ensure!(
                on.and_then(|(_, sum)| *sum) == Some(&found[2]),
                "{file} has the checksum {} for its bottle on {}, which is not that of a published \
                 file",
                short(&found[2]),
                &found[1]
            );
            ensure!(
                bottles.insert(found[1].to_owned()),
                "{file} names its bottle on {} twice",
                &found[1]
            );
        } else if !COMMENT.is_match(text) && WORD.is_match(&HYPHENED.replace_all(text, "")) {
            bail!(
                "{file} has a line that cannot be checked: {}",
                line(text.trim())
            );
        }
    }
    ensure!(open.is_none(), "{file} has an address without a checksum");
    let lacks = of
        .archives
        .iter()
        .filter(|own| !archives.contains(own.as_str()));
    let lacks: Vec<_> = lacks.map(String::as_str).collect();
    ensure!(
        lacks.is_empty() && !archives.is_empty(),
        "{file} does not name {}",
        lacks.join(", ")
    );
    // Each that is named is published, and none twice.
    ensure!(
        bottles.len() == published.len(),
        "{file} names {} bottles, and {} are published",
        bottles.len(),
        published.len()
    );
    for on in &of.bottles {
        ensure!(bottles.contains(on), "{file} has no bottle on {on}");
    }
    ensure!(
        roots == usize::from(!bottles.is_empty()),
        "{file} says {roots} times where its bottles are"
    );
    Ok(())
}

/// The formula from its template: `{{web}}` for the site of the release, where it is known,
/// `{{repo}}`, `{{version}}`, and `{{sha256:TARGET}}` for the checksum of the archive on that target.
/// `sums`: those checksums.
pub fn render(
    template: &str,
    web: Option<&str>,
    slug: &str,
    version: &str,
    sums: &BTreeMap<String, String>,
) -> Result<String> {
    let template = match web {
        Some(web) => template.replace("{{web}}", web),
        None => template.to_owned(),
    };
    let mut text = template
        .replace("{{repo}}", slug)
        .replace("{{version}}", version);
    let targets: Vec<String> = DIGEST_OF
        .captures_iter(&text)
        .map(|found| found[1].to_owned())
        .collect();
    for target in targets {
        let sum = sums.get(&target);
        let sum = sum.with_context(|| format!("no archive on {target} is published"))?;
        text = text.replace(&format!("{{{{sha256:{target}}}}}"), sum);
    }
    ensure!(
        !text.contains("{{"),
        "the template of the formula holds a placeholder that is not known"
    );
    Ok(text)
}

/// Whether the formula is the rendered one, or that with the stanza of a published bottle after
/// its licence, and not one line else.
pub fn is_rendered(name: &str, version: &str, rendered: &str, found: &str, page: &Page) -> bool {
    if found == rendered {
        return true;
    }
    let Some(base) = page.base() else {
        return false;
    };
    let is_with = |stanza: &str| {
        let Some((head, tail)) = found.split_once(stanza) else {
            return false;
        };
        let before = head
            .strip_suffix("\n\n")
            .and_then(|head| head.lines().last());
        before.is_some_and(|before| before.starts_with("  license "))
            && format!("{head}{tail}") == rendered
    };
    let bottles = page.bottles(name, version).into_iter();
    let mut bottles = bottles.filter_map(|(tag, sum)| Some((tag, sum?)));
    bottles.any(|(tag, sum)| {
        let cellars = ["", "cellar: :any, ", "cellar: :any_skip_relocation, "];
        cellars.iter().any(|cellar| {
            is_with(&format!(
                "  bottle do\n    root_url \"{base}\"\n    sha256 {cellar}{tag}: \"{sum}\"\n  end\n\n"
            ))
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::published::tests::page;
    use hgl_ai_kit::adaptor::stamp::sha256_hex;

    const V: &str = "2026.12.11";
    const TEMPLATE: &str = "class Demo < Formula\n  homepage \"https://pages.example/{{repo}}\"\n  \
        url \"https://pages.example/{{repo}}/releases/download/{{version}}/demo-{{version}}-mac.tar.gz\"\n  \
        sha256 \"{{sha256:mac}}\"\n  license \"MIT\"\n\n  on_linux do\n    \
        url \"https://pages.example/{{repo}}/releases/download/{{version}}/demo-{{version}}-linux.tar.gz\"\n    \
        sha256 \"{{sha256:linux}}\"\n  end\nend\n";
    fn demo() -> Formula {
        Formula {
            name: "demo".into(),
            target: "tap-demo".into(),
            template: None,
            archives: ["mac", "linux"]
                .map(|on| format!("demo-{V}-{on}.tar.gz"))
                .into(),
            bottles: Vec::new(),
        }
    }

    const BOTTLE_FILE: &str = "demo-2026.12.11.arm64_tahoe.bottle.tar.gz";

    fn files(with_bottle: bool) -> Page {
        let mut files = vec![
            ("demo-2026.12.11-mac.tar.gz", "mac"),
            ("demo-2026.12.11-linux.tar.gz", "linux"),
        ];
        files.extend(with_bottle.then_some((BOTTLE_FILE, "bottle")));
        page(&files)
    }

    fn rendered() -> String {
        let sums = ["mac", "linux"].map(|on| (on.to_owned(), sha256_hex(on.as_bytes())));
        render(TEMPLATE, None, "some/demo", V, &sums.into()).unwrap()
    }

    /// The formula as the bottle's workflow leaves it.
    fn bottled(base: &str, more: &str, bottle: &str) -> String {
        let sum = sha256_hex(bottle.as_bytes());
        let stanza = format!(
            "  bottle do\n{more}    root_url \"{base}\"\n    \
             sha256 cellar: :any_skip_relocation, arm64_tahoe: \"{sum}\"\n  end\n\n"
        );
        rendered().replace("\"MIT\"\n\n", &format!("\"MIT\"\n\n{stanza}"))
    }

    fn is_it(found: &str, page: &Page) -> bool {
        is_rendered("demo", V, &rendered(), found, page)
    }

    #[test]
    fn a_formula_names_the_published_files_and_their_checksums() {
        let page = files(false);
        let right = |text: &str| is_right(&demo(), V, text, &page);
        let good = rendered();
        assert!(!good.contains("{{"));
        right(&good).unwrap();
        for (from, to, why) in [
            (sha256_hex(b"mac"), sha256_hex(b"other"), "has the checksum"),
            // Of the other archive.
            (sha256_hex(b"mac"), sha256_hex(b"linux"), "has the checksum"),
            (V.into(), "2026.12.10".into(), "no file of this release"),
            (
                "    sha256".into(),
                "    # sha256".into(),
                "without a checksum",
            ),
            ("  license".into(), "  sha256".into(), "cannot be checked"),
        ] {
            let error = right(&good.replace(&from, &to)).unwrap_err().to_string();
            assert!(error.contains(why), "{error}");
        }
        assert!(right("class Demo < Formula\nend\n").is_err());
    }

    /// Both are files of the release with their right checksums.
    #[test]
    fn a_formula_installs_from_each_of_its_own_archives_alone() {
        let other = "other-2026.12.11-linux.tar.gz";
        let page = page(&[
            ("demo-2026.12.11-mac.tar.gz", "mac"),
            ("demo-2026.12.11-linux.tar.gz", "linux"),
            (other, "other"),
        ]);
        let right = |text: &str| is_right(&demo(), V, text, &page).unwrap_err().to_string();
        let swap = |name: &str, text: &str| {
            let swapped = rendered().replace("demo-2026.12.11-linux.tar.gz", name);
            swapped.replace(&sha256_hex(b"linux"), &sha256_hex(text.as_bytes()))
        };
        let why = right(&swap(other, "other"));
        assert!(why.contains("no archive of this formula"), "{why}");
        let why = right(&swap("demo-2026.12.11-mac.tar.gz", "mac"));
        assert!(why.contains("twice"), "{why}");
        let start = rendered();
        let start = start.split("  on_linux").next().unwrap();
        let why = right(&format!("{start}end\n"));
        assert!(why.contains("does not name demo-2026.12.11-linux"), "{why}");
    }

    /// `lines` of v2's `test-release-run.sh`.
    #[test]
    fn a_line_with_an_address_in_another_form_is_refused() {
        let page = files(false);
        let url = &page.files[0].url;
        let sum = sha256_hex(b"mac");
        let with = |text: &str| {
            let text = rendered().replace("\"MIT\"\n", &format!("\"MIT\"\n{text}\n"));
            is_right(&demo(), V, &text, &page)
        };
        for bad in [
            format!("url(\"{url}\")"),
            format!("sha256(\"{sum}\")"),
            format!("  url \"{url}\", using: :nounzip"),
            format!("url \"{url}\"; url \"https://other.example/x\""),
            "mirror \"https://other.example/x\"".into(),
            format!("root_url \"{url}\", using: X"),
            "url".into(),
            "version \"1\"; url \"https://other.example/x\"".into(),
            "x \"#{url \"https://other.example/x\"}\"".into(),
            "#{url \"https://other.example/x\"}".into(),
        ] {
            let why = with(&bad).unwrap_err().to_string();
            assert!(why.contains("cannot be checked"), "{bad}: {why}");
        }
        for good in [
            "# the url and its sha256",
            "  x --hub <hub-url-from-server>",
        ] {
            with(good).unwrap();
        }
        let shown = with("url \"\u{1b}[2J\u{202e}\"  x").unwrap_err();
        assert!(!shown.to_string().contains(['\u{1b}', '\u{202e}']));
    }

    #[test]
    fn a_bottle_is_a_published_one_and_each_is_named() {
        let page = files(true);
        let base = page.base().unwrap().to_owned();
        let right = |text: &str| is_right(&demo(), V, text, &page);
        right(&bottled(&base, "", "bottle")).unwrap();
        for (text, why) in [
            (rendered(), "names 0 bottles, and 1 are published"),
            (bottled(&base, "", "other"), "not that of a published file"),
            (
                bottled("https://other.example/x", "", "bottle"),
                "not at this release",
            ),
        ] {
            let error = right(&text).unwrap_err().to_string();
            assert!(error.contains(why), "{error}");
        }
        // One platform twice, no place, and none where the list wants one.
        let good = bottled(&base, "", "bottle");
        let row = good.lines().find(|l| l.contains("arm64_tahoe")).unwrap();
        let twice = good.replace(row, &format!("{row}\n{row}"));
        assert!(right(&twice).unwrap_err().to_string().contains("twice"));
        let nowhere = good.replace(&format!("    root_url \"{base}\"\n"), "");
        let why = right(&nowhere).unwrap_err().to_string();
        assert!(why.contains("0 times"), "{why}");
        let wants = Formula {
            bottles: vec!["arm64_tahoe".into()],
            ..demo()
        };
        is_right(&wants, V, &good, &page).unwrap();
        assert!(is_right(&wants, V, &rendered(), &files(false)).is_err());
        let none = files(false);
        assert!(is_right(&demo(), V, &bottled(&base, "", "bottle"), &none).is_err());
    }

    /// `ci/test-release.sh`: "a stanza with another source, a further line or its digest in a
    /// comment does not verify".
    #[test]
    fn a_formula_is_the_rendered_one_with_at_most_a_bottle() {
        let page = files(true);
        let base = page.base().unwrap().to_owned();
        let stanza = bottled(&base, "", "bottle");
        assert!(is_it(&rendered(), &page) && is_it(&stanza, &page));
        for bad in [
            bottled("https://pages.example/other", "", "bottle"),
            bottled(&base, "    extra_call\n", "bottle"),
            bottled(&base, "", "other"),
            stanza.replace("    sha256 cellar", "    # sha256 cellar"),
            format!("{stanza}  # edited\n"),
            format!("{}  # edited\n", rendered()),
            // The stanza is right and stands elsewhere.
            format!(
                "{}{}",
                rendered(),
                &stanza[stanza.find("  bottle").unwrap()..]
            ),
        ] {
            assert!(!is_it(&bad, &page), "{bad}");
        }
        // The bottle is not published.
        assert!(!is_it(&stanza, &files(false)));
    }

    #[test]
    fn a_template_is_rendered_whole_or_not_at_all() {
        let sums: BTreeMap<_, _> = [("mac".to_owned(), sha256_hex(b"mac"))].into();
        let error = render(TEMPLATE, None, "some/demo", V, &sums).unwrap_err();
        assert!(error.to_string().contains("linux"), "{error}");
        assert!(render("{{other}}", None, "some/demo", V, &sums).is_err());
    }
}
