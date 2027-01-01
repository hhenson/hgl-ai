//! What has to be out after a release, by the list, and whether what was read there is it
//! (hgl-ai#4356, from `check_files` of `tooling/release-run.sh`). Nothing here reads or writes.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context as _, Result, bail, ensure};
use hgl_ai_kit::glob;
use serde::{Deserialize, Serialize};

use crate::{
    assets::Asset,
    list::{AdapterTarget, AdapterTargetKind, Archive, Entry, How, SHA256, Target},
    redact::line,
    tap::Tap,
};

/// A file of a release page, and where the public gets it.
#[derive(Clone, Debug)]
pub struct PageFile {
    pub asset: Asset,
    pub url: String,
}

impl PageFile {
    fn base(&self) -> Option<&str> {
        self.url.strip_suffix(&self.asset.name)?.strip_suffix('/')
    }
}

/// The release page of a tag, which is out.
#[derive(Clone, Debug)]
pub struct Page {
    pub url: String,
    /// `OWNER/NAME` of its repository.
    pub slug: String,
    pub files: Vec<PageFile>,
}

impl Page {
    pub fn file(&self, name: &str) -> Option<&PageFile> {
        self.files.iter().find(|file| file.asset.name == name)
    }

    /// The SHA-256 that GitHub computed for a file that is there whole.
    pub fn digest(&self, name: &str) -> Option<&str> {
        let asset = &self.file(name)?.asset;
        let digest = asset.digest.as_deref()?.strip_prefix("sha256:")?;
        (asset.state == "uploaded").then_some(digest)
    }

    /// The checksum of each archive of a formula, by its target.
    pub fn sums(&self, formula: &str, version: &str) -> BTreeMap<String, String> {
        let before = format!("{formula}-{version}-");
        let names = self.files.iter().map(|file| file.asset.name.as_str());
        let of = names.filter_map(|name| {
            let target = name.strip_prefix(&before)?.strip_suffix(".tar.gz")?;
            Some((target.to_owned(), self.digest(name)?.to_owned()))
        });
        of.collect()
    }

    /// The address that each file is below. `None`: they have no one address.
    pub fn base(&self) -> Option<&str> {
        let first = self.files.first()?.base()?;
        let same = |file: &PageFile| file.base() == Some(first);
        self.files.iter().all(same).then_some(first)
    }

    /// The bottles of a formula: the platform of each, and its SHA-256 where GitHub gives it.
    pub fn bottles(&self, formula: &str, version: &str) -> Vec<(&str, Option<&str>)> {
        let names = self.files.iter().map(|file| file.asset.name.as_str());
        names
            .filter_map(|name| Some((bottle_of(name, formula, version)?, self.digest(name))))
            .collect()
    }
}

/// The platform of a bottle, where the file is one of this formula at this version.
fn bottle_of<'a>(name: &'a str, formula: &str, version: &str) -> Option<&'a str> {
    let rest = name.strip_prefix(formula)?.strip_prefix('-')?;
    let tag = rest.strip_prefix(version)?.strip_prefix('.')?;
    let tag = tag.strip_suffix(".bottle.tar.gz")?;
    let plain = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_';
    (!tag.is_empty() && tag.bytes().all(plain)).then_some(tag)
}

/// What the unit found when it read a file whole.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Sum {
    pub sha256: String,
    pub size: u64,
    /// Of a small file that is text.
    pub text: Option<String>,
}

/// A file of a package at the index, with the checksum that the index gives for it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexFile {
    pub name: String,
    pub url: String,
    pub size: u64,
    pub sha256: String,
    /// It was taken back.
    pub yanked: bool,
}

/// A package at the index, at one version.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Indexed {
    /// Its page for people.
    pub page: String,
    pub files: Vec<IndexFile>,
}

/// The checksum file of an archive.
fn sidecar(archive: &Archive) -> String {
    format!("{}.{SHA256}", archive.name)
}

/// Each file that has to be there for an archive.
fn needed(archive: &Archive) -> Vec<String> {
    let beside = archive.beside.iter();
    let beside = beside.map(|extension| format!("{}.{extension}", archive.name));
    std::iter::once(archive.name.clone())
        .chain(beside)
        .collect()
}

/// Each file that may be there for an archive.
fn named(archive: &Archive) -> Vec<String> {
    let mut all = needed(archive);
    all.push(sidecar(archive));
    all
}

/// The archives of a target at a version.
pub fn archives_at(target: &Target, version: &str) -> Vec<Archive> {
    let all = target.archives().into_iter();
    all.map(|archive| Archive {
        name: archive.name.replace("{version}", version),
        ..archive
    })
    .collect()
}

/// What makes a file of a page the one that was read: another upload has another number.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Identity {
    pub id: u64,
    pub name: String,
    pub size: u64,
    /// `None`: it is not there whole.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

/// Files that were read whole and compared, and by which archives of the list. Of another list the
/// same files are compared anew.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Compared {
    pub files: Vec<Identity>,
    pub archives: Vec<Archive>,
}

/// All files of a page, in the order of their names.
pub fn identity(page: &Page) -> Vec<Identity> {
    let of = |file: &PageFile| Identity {
        id: file.asset.id,
        name: file.asset.name.clone(),
        size: file.asset.size,
        sha256: page.digest(&file.asset.name).map(str::to_owned),
    };
    let mut all: Vec<_> = page.files.iter().map(of).collect();
    all.sort_by(|a, b| a.name.cmp(&b.name));
    all
}

/// All that the release page has to have by the list, and what it may have besides.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Wanted {
    /// The targets that say so.
    pub targets: Vec<String>,
    pub archives: Vec<Archive>,
    /// The files of the bottles that have to be there, and of those that may be.
    pub bottles: Vec<String>,
    pub optional: Vec<String>,
    /// The files that only targets name whose check was set aside: nothing is said of them.
    pub aside: BTreeSet<String>,
}

/// `None`: the list has no release page to check. `is_aside`: whether the check of the target of
/// this name was set aside. That is of the files that no other target names. With no other target
/// `targets` is empty.
pub fn wanted(r: &Entry, version: &str, is_aside: impl Fn(&str) -> bool) -> Result<Option<Wanted>> {
    let mut wanted = Wanted::default();
    let mut has_page = false;
    let mut add = |wanted: &mut Wanted, name: &str, archives: Vec<Archive>| {
        has_page = true;
        match is_aside(name) {
            true => wanted.aside.extend(archives.iter().flat_map(named)),
            false => {
                wanted.targets.push(name.to_owned());
                wanted.archives.extend(archives);
            }
        }
    };
    match &r.how {
        How::Sources(of) => {
            for target in &of.targets {
                match target {
                    Target::GithubRelease { name, .. } => {
                        add(&mut wanted, name, archives_at(target, version));
                    }
                    Target::HomebrewTap {
                        formula,
                        bottles,
                        optional_bottles,
                        ..
                    } => {
                        let file = |on: &String| format!("{formula}-{version}.{on}.bottle.tar.gz");
                        wanted.bottles.extend(bottles.iter().map(file));
                        wanted.optional.extend(optional_bottles.iter().map(file));
                    }
                }
            }
        }
        How::Adapter(of) => {
            for target in &of.target {
                if target.kind == AdapterTargetKind::GithubRelease
                    && let Aim::Files(archives) = of_adapter(target, version)?
                {
                    add(&mut wanted, &target.name, archives);
                }
            }
        }
    }
    // What another target or a formula names too is still asked for.
    let kept = wanted.archives.iter().flat_map(named);
    let kept = kept.chain(wanted.bottles.iter().chain(&wanted.optional).cloned());
    let kept: BTreeSet<String> = kept.collect();
    wanted.aside.retain(|name| !kept.contains(name));
    Ok(has_page.then_some(wanted))
}

/// What the step `check-NAME` looks at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Aim {
    /// The files of the release page.
    Files(Vec<Archive>),
    /// This formula in the tap.
    Formula(String),
    /// The plugin of this number at the Marketplace.
    Market(String),
}

fn of_target(target: &Target, version: &str) -> Aim {
    match target {
        Target::GithubRelease { .. } => Aim::Files(archives_at(target, version)),
        Target::HomebrewTap { formula, .. } => Aim::Formula(formula.clone()),
    }
}

/// An adapter's inputs are its own, so each is checked here.
fn of_adapter(target: &AdapterTarget, version: &str) -> Result<Aim> {
    let name = &target.name;
    match target.kind {
        AdapterTargetKind::GithubRelease => {
            let assets = target.inputs.get("assets").and_then(toml::Value::as_array);
            let assets = assets.into_iter().flatten().map(toml::Value::as_str);
            let assets: Option<Vec<&str>> = assets.collect();
            let assets = assets.filter(|all| {
                !all.is_empty() && all.iter().all(|a| !a.is_empty() && !a.contains("{target}"))
            });
            let assets = assets
                .with_context(|| format!("the list does not say which files {name} has to have"))?;
            let archive = |asset: &str| Archive {
                name: asset.replace("{version}", version),
                beside: Vec::new(),
            };
            Ok(Aim::Files(assets.into_iter().map(archive).collect()))
        }
        AdapterTargetKind::JetbrainsMarketplace => {
            let plugin = target.inputs.get("plugin").and_then(|v| v.as_integer());
            let plugin = plugin.filter(|id| *id > 0).with_context(|| {
                format!("the list does not name the `plugin` of {name}, its number there")
            })?;
            Ok(Aim::Market(plugin.to_string()))
        }
        AdapterTargetKind::HomebrewTap | AdapterTargetKind::Script => {
            bail!("this version of the unit cannot check {name}, which is an adapter's")
        }
    }
}

/// Every target of a release, by its name.
fn aims(r: &Entry, version: &str) -> Vec<(String, Result<Aim>)> {
    match &r.how {
        How::Sources(of) => {
            let targets = of.targets.iter();
            targets
                .map(|t| (t.name().to_owned(), Ok(of_target(t, version))))
                .collect()
        }
        How::Adapter(of) => {
            let targets = of.target.iter();
            targets
                .map(|t| (t.name.clone(), of_adapter(t, version)))
                .collect()
        }
    }
}

/// What the target of this name has to have.
pub fn aim(r: &Entry, name: &str, version: &str) -> Result<Aim> {
    let mut aims = aims(r, version).into_iter();
    let found = aims.find(|(of, _)| of == name).map(|(_, aim)| aim);
    found.with_context(|| format!("the list has no target {name}"))?
}

/// Whether one of its targets is at the Marketplace.
pub fn has_market(r: &Entry) -> bool {
    let is_market = |t: &AdapterTarget| t.kind == AdapterTargetKind::JetbrainsMarketplace;
    matches!(&r.how, How::Adapter(of) if of.target.iter().any(is_market))
}

/// That the unit can do every step after the tag by the list. It is asked before the tag, since
/// what is out cannot be taken back.
pub fn can_check(r: &Entry) -> Result<()> {
    for (_, aim) in aims(r, "1") {
        aim?;
    }
    Tap::of(r, "1")?;
    ensure!(
        r.pypi.is_empty() || !r.pypi_files.is_empty(),
        "the list does not say in `pypi_files` which files a package of `pypi` has to have"
    );
    Ok(())
}

/// The files that have to be there and are not, or not whole.
pub fn missing(wanted: &Wanted, page: &Page) -> Vec<String> {
    let is_whole = |name: &String| {
        let file = page.file(name);
        file.is_some_and(|file| file.asset.state == "uploaded" && file.asset.size > 0)
    };
    let needed = wanted.archives.iter().flat_map(needed);
    let all = needed.chain(wanted.bottles.iter().cloned());
    all.filter(|name| !is_whole(name)).collect()
}

/// The files of the page that the list does not name. A checksum file beside its archive is
/// named, also where it does not have to be there.
pub fn unlisted(wanted: &Wanted, page: &Page) -> Vec<String> {
    let archives = wanted.archives.iter().flat_map(named);
    let bottles = wanted.bottles.iter().chain(&wanted.optional);
    let others = bottles.chain(&wanted.aside).cloned();
    let named: BTreeSet<String> = archives.chain(others).collect();
    let names = page.files.iter().map(|file| &file.asset.name);
    let others = names.filter(|name| !named.contains(*name));
    others.map(|name| line(name)).collect()
}

/// Compare every file of the page, as it was read whole, with what GitHub says of it, and each
/// archive with its checksum file.
pub fn compare(archives: &[Archive], page: &Page, read: &BTreeMap<String, Sum>) -> Result<()> {
    let sum_of = |name: &str| {
        let sum = read.get(name);
        sum.with_context(|| format!("{} was not read", line(name)))
    };
    for file in &page.files {
        let name = &file.asset.name;
        let sum = sum_of(name)?;
        let said = page.digest(name);
        let said = said.with_context(|| format!("GitHub gives no checksum of {}", line(name)))?;
        ensure!(
            sum.sha256 == said && sum.size == file.asset.size,
            "{} has the checksum {}, and GitHub gives {} for it",
            line(name),
            short(&sum.sha256),
            short(said)
        );
    }
    for archive in archives {
        let side = sidecar(archive);
        let is_needed = archive.beside.iter().any(|extension| extension == SHA256);
        if page.file(&side).is_none() && !is_needed {
            continue;
        }
        let text = sum_of(&side)?.text.as_deref().unwrap_or_default();
        let said = sum_beside(text, &archive.name);
        let (said, _) = said.with_context(|| format!("{side} is not of {} alone", archive.name))?;
        let own = &sum_of(&archive.name)?.sha256;
        ensure!(
            said == own,
            "{} has the checksum {}, and {side} says {}",
            archive.name,
            short(own),
            short(&line(said))
        );
    }
    Ok(())
}

/// What the checksum file beside an archive says, and whether it names the archive. `None`: it
/// names another file, or is not one line as `sha256sum` writes it. A name can hold spaces, so all
/// that comes after the separator is the name.
fn sum_beside<'a>(text: &'a str, archive: &str) -> Option<(&'a str, bool)> {
    // Blanks around a digest alone are no name.
    let bare = text.trim();
    if !bare.contains(char::is_whitespace) {
        return Some((bare, false));
    }
    let record = text.strip_suffix('\n').unwrap_or(text);
    let record = record.strip_suffix('\r').unwrap_or(record);
    let (sum, of) = record.split_once(' ')?;
    // The second character is the mode: a space, or `*` for a file that was read as binary. Some
    // tools write none.
    let of = of.strip_prefix([' ', '*']).unwrap_or(of);
    (of == archive).then_some((sum, true))
}

/// The same of a file that this unit's workflow made, which always names its archive.
pub(crate) fn sum_named<'a>(text: &'a str, archive: &str) -> Option<&'a str> {
    let (sum, is_named) = sum_beside(text, archive)?;
    is_named.then_some(sum)
}

/// The patterns of the list that no file of the package matches.
pub fn lacking(patterns: &[String], version: &str, of: &Indexed) -> Vec<String> {
    let patterns = patterns.iter().map(|p| p.replace("{version}", version));
    let lacks = |pattern: &String| !of.files.iter().any(|file| glob(pattern, &file.name));
    patterns.filter(lacks).collect()
}

/// The files of the package that no pattern of the list matches.
pub fn unmatched(patterns: &[String], version: &str, of: &Indexed) -> Vec<String> {
    let patterns: Vec<_> = patterns
        .iter()
        .map(|p| p.replace("{version}", version))
        .collect();
    let is_named = |name: &str| patterns.iter().any(|pattern| glob(pattern, name));
    let names = of.files.iter().map(|file| file.name.as_str());
    names.filter(|name| !is_named(name)).map(line).collect()
}

/// Whether a file of the index, as it was read whole, is the one that the index describes.
pub fn is_as_indexed(file: &IndexFile, read: &Sum) -> Result<()> {
    let name = line(&file.name);
    ensure!(!file.yanked, "{name} was taken back at the package index");
    ensure!(
        read.sha256 == file.sha256 && read.size == file.size,
        "{name} has the checksum {}, and the package index gives {} for it",
        short(&read.sha256),
        short(&line(&file.sha256))
    );
    Ok(())
}

pub(crate) fn short(sum: &str) -> &str {
    sum.get(..12).unwrap_or(sum)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::List;
    use hgl_ai_kit::adaptor::stamp::sha256_hex;

    const V: &str = "2026.12.11";

    /// A page with these files, each `(name, text)`.
    pub(crate) fn page(files: &[(&str, &str)]) -> Page {
        let file = |(n, (name, text)): (usize, &(&str, &str))| PageFile {
            asset: Asset {
                id: n as u64 + 1,
                name: (*name).into(),
                state: "uploaded".into(),
                size: text.len() as u64,
                digest: Some(format!("sha256:{}", sha256_hex(text.as_bytes()))),
            },
            url: format!("https://pages.example/some/demo/releases/download/{V}/{name}"),
        };
        Page {
            url: format!("https://pages.example/some/demo/releases/tag/{V}"),
            slug: "some/demo".into(),
            files: files.iter().enumerate().map(file).collect(),
        }
    }

    fn sums(files: &[(&str, &str)]) -> BTreeMap<String, Sum> {
        let sum = |(name, text): &(&str, &str)| {
            let sum = Sum {
                sha256: sha256_hex(text.as_bytes()),
                size: text.len() as u64,
                text: Some((*text).into()),
            };
            ((*name).to_owned(), sum)
        };
        files.iter().map(sum).collect()
    }

    fn wanted_of(repo: &str) -> Wanted {
        let list = List::own().unwrap();
        wanted(list.release(repo).unwrap(), V, |_| false)
            .unwrap()
            .unwrap()
    }

    /// The files that v2's `release-run.conf` named for each repository.
    #[test]
    fn the_list_names_every_file_of_a_release_page() {
        let needed = |repo: &str| -> Vec<String> {
            wanted_of(repo).archives.iter().flat_map(needed).collect()
        };
        // The bottle of one formula has to be there, and that of another may be.
        let bottles = |repo: &str| (wanted_of(repo).bottles, wanted_of(repo).optional);
        let bottle = |name: &str| vec![format!("{name}-{V}.arm64_tahoe.bottle.tar.gz")];
        assert_eq!(bottles("hgl-compiler"), (bottle("hgl"), Vec::new()));
        assert_eq!(bottles("hgl-ai"), (Vec::new(), bottle("hgl-ai")));
        let list = List::own().unwrap();
        let hgraph = list.release("hgraph").unwrap();
        assert_eq!(wanted(hgraph, V, |_| false).unwrap(), None);
        let mut compiler = Vec::new();
        for name in ["hgl", "hgl-debug"] {
            for on in ["macos-arm64", "linux-x86_64"] {
                let archive = format!("{name}-{V}-{on}.tar.gz");
                compiler.extend([archive.clone(), format!("{archive}.sha256")]);
            }
        }
        assert_eq!(needed("hgl-compiler"), compiler);
        let own = needed("hgl-ai");
        assert_eq!(own.len(), 9);
        let bundle = format!("hgl-ai-{V}-aarch64-apple-darwin.tar.gz.sigstore.json");
        assert!(own.contains(&bundle));
        let plugin = [format!("hgl-jetbrains-plugin-{V}.zip")];
        assert_eq!(needed("hgl_jetbrains_plugin"), plugin);
    }

    #[test]
    fn what_is_missing_and_what_nobody_listed_is_named() {
        let wanted = wanted_of("hgl-compiler");
        let names: Vec<_> = wanted.archives.iter().flat_map(needed).collect();
        let bottle = format!("hgl-{V}.arm64_tahoe.bottle.tar.gz");
        let mut files: Vec<_> = names.iter().map(|name| (&**name, "x")).collect();
        files.push((&bottle, "x"));
        let whole = page(&files);
        assert!(missing(&wanted, &whole).is_empty());
        assert!(unlisted(&wanted, &whole).is_empty());
        let mut without = whole.clone();
        without.files.pop();
        assert_eq!(missing(&wanted, &without), [bottle.as_str()]);

        // One that is not there, one whose upload broke off, and one that is empty.
        for change in 0..3 {
            let mut part = whole.clone();
            match change {
                0 => drop(part.files.remove(2)),
                1 => part.files[2].asset.state = "starter".into(),
                _ => part.files[2].asset.size = 0,
            }
            assert_eq!(missing(&wanted, &part), names[2..3], "{change}");
        }
        for name in [
            "extra.tar.gz",
            "hgl-2026.12.10.arm64_tahoe.bottle.tar.gz",
            "other-2026.12.11.arm64_tahoe.bottle.tar.gz",
            "hgl-2026.12.11.a-b.bottle.tar.gz",
            // Of another platform, and of a formula that has none.
            "hgl-2026.12.11.sonoma.bottle.tar.gz",
            "hgl-debug-2026.12.11.arm64_tahoe.bottle.tar.gz",
        ] {
            let mut more = files.clone();
            more.push((name, "x"));
            assert_eq!(unlisted(&wanted, &page(&more)), [name]);
        }
    }

    /// Both name one archive and one companion, and each has a companion of its own.
    #[test]
    fn a_file_that_an_active_target_names_too_is_not_set_aside() {
        let target = |name: &str, own: &str| {
            format!(
                "[[release.target]]\nname = \"{name}\"\nkind = \"github-release\"\n\
                 assets = [\"a-{{version}}.zip\", \"{name}-{{version}}.zip\"]\n\
                 companions = [\"both\", \"{own}\"]\nchecksums = \"sha256\"\n"
            )
        };
        let text = format!(
            "[[release]]\nrepo = \"demo\"\n[release.version]\nscheme = \"semver\"\n\
             tag = \"{{version}}\"\nnext = \"tag\"\nsources = []\n[release.trigger]\n\
             kind = \"none\"\ntimeout = \"1m\"\n{}{}",
            target("one", "x"),
            target("two", "y")
        );
        let list = List::parse(&text, "holder").unwrap();
        let r = list.release("demo").unwrap();
        let of = wanted(r, "1", |name| name == "one").unwrap().unwrap();
        assert_eq!(of.targets, ["two"]);
        let aside: Vec<_> = of.aside.iter().map(String::as_str).collect();
        let own = [
            "a-1.zip.x",
            "one-1.zip",
            "one-1.zip.both",
            "one-1.zip.sha256",
            "one-1.zip.x",
        ];
        assert_eq!(aside, own);
        let none = wanted(r, "1", |_| true).unwrap().unwrap();
        assert!(none.targets.is_empty() && none.aside.contains("a-1.zip"));
    }

    #[test]
    fn every_file_is_compared_with_its_checksum() {
        let archive = Archive {
            name: "a.zip".into(),
            beside: vec![SHA256.into(), "json".into()],
        };
        let archives = [archive];
        let sum = sha256_hex(b"one");
        let side = |text: &str| -> Result<()> {
            let files = [
                ("a.zip", "one"),
                ("a.zip.sha256", text),
                ("a.zip.json", "p"),
            ];
            compare(&archives, &page(&files), &sums(&files))
        };
        for good in [
            "",
            "\n",
            " ",
            "\t",
            " \n",
            "\t\r\n",
            "  a.zip\n",
            " *a.zip\n",
            "  a.zip\r\n",
            " a.zip\n",
        ] {
            side(&format!("{sum}{good}")).unwrap();
        }
        // Another checksum, that of another archive, more than one, and none.
        let other = format!("{}  a.zip", sha256_hex(b"two"));
        for bad in [
            other.as_str(),
            &format!("{sum}  b.zip"),
            &format!("{sum}  a.zip {sum}"),
            &format!("{sum}   a.zip\n"),
            &format!("{sum}\na.zip\n"),
            &format!("{sum}  a.zip\n{sum}  a.zip\n"),
            "x",
        ] {
            let why = side(bad).unwrap_err().to_string();
            assert!(why.contains("a.zip.sha256"), "{why}");
        }
        // What is there is not what GitHub says, though the checksum file is right for it.
        let good = format!("{sum}  a.zip");
        let files = [
            ("a.zip", "one"),
            ("a.zip.sha256", &*good),
            ("a.zip.json", "p"),
        ];
        for name in ["a.zip", "a.zip.json"] {
            let mut read = sums(&files);
            read.insert(name.into(), sums(&[(name, "changed")])[name].clone());
            let why = compare(&archives, &page(&files), &read).unwrap_err();
            assert!(why.to_string().contains(name), "{why}");
            read.remove(name);
            assert!(compare(&archives, &page(&files), &read).is_err());
        }
        let mut silent = page(&files);
        silent.files[2].asset.digest = None;
        assert!(compare(&archives, &silent, &sums(&files)).is_err());

        // A list that asks for no checksum file still wants one that is there to be right.
        let mut plain = archives.to_vec();
        plain[0].beside = Vec::new();
        let alone = [("a.zip", "one")];
        compare(&plain, &page(&alone), &sums(&alone)).unwrap();
        let wrong = [("a.zip", "one"), ("a.zip.sha256", "x")];
        assert!(compare(&plain, &page(&wrong), &sums(&wrong)).is_err());
    }

    #[test]
    fn a_package_needs_a_file_for_each_pattern_and_each_as_the_index_says() {
        let list = List::own().unwrap();
        let patterns = &list.release("hgraph").unwrap().pypi_files;
        let file = |name: &str| IndexFile {
            name: name.into(),
            url: "https://files.example/x".into(),
            size: 1,
            sha256: sha256_hex(b"x"),
            yanked: false,
        };
        let names = [
            "hgraph-0.9.42.tar.gz",
            "hgraph-0.9.42-cp312-abi3-manylinux_2_28_x86_64.whl",
            "hgraph-0.9.42-cp312-abi3-macosx_26_0_arm64.whl",
            "hgraph-0.9.42-cp312-abi3-win_amd64.whl",
        ];
        let mut of = Indexed {
            page: "https://index.example/hgraph".into(),
            files: names.map(file).into(),
        };
        assert!(lacking(patterns, "0.9.42", &of).is_empty());
        assert!(unmatched(patterns, "0.9.42", &of).is_empty());
        let other = "hgraph-0.9.42-cp312-abi3-musllinux_1_2_aarch64.whl";
        of.files.push(file(other));
        assert_eq!(unmatched(patterns, "0.9.42", &of), [other]);
        of.files.pop();
        of.files.pop();
        assert_eq!(
            lacking(patterns, "0.9.42", &of),
            ["*-0.9.42-*win_amd64.whl"]
        );
        assert_eq!(lacking(patterns, "0.9.43", &of).len(), 4);

        let read = |text: &str| sums(&[("x", text)])["x"].clone();
        let mut one = file("x.whl");
        is_as_indexed(&one, &read("x")).unwrap();
        assert!(is_as_indexed(&one, &read("y")).is_err());
        one.yanked = true;
        assert!(is_as_indexed(&one, &read("x")).is_err());
    }

    #[test]
    fn the_files_have_one_address() {
        let two = page(&[("a", "1"), ("b", "2")]);
        let base = format!("https://pages.example/some/demo/releases/download/{V}");
        assert_eq!(two.base(), Some(&*base));
        let mut other = two.clone();
        other.files[1].url = "https://pages.example/elsewhere/b".into();
        assert_eq!(other.base(), None);
        other.files[1].url = "x".into();
        assert_eq!(other.base(), None);
        assert_eq!(page(&[]).base(), None);
    }

    /// Before the tag: what the unit could not do after it.
    #[test]
    fn a_list_that_leaves_a_later_step_open_is_named_before_the_tag() {
        let list = List::own().unwrap();
        for r in &list.releases {
            let can = can_check(r);
            // Its number at the Marketplace is still to be put into the list.
            assert_eq!(can.is_err(), r.repo == "hgl_jetbrains_plugin", "{can:?}");
        }
        // The contract lets `pypi` stand alone. No package could pass then.
        let own = include_str!("../release.toml");
        let (before, rest) = own.split_once("pypi_files = [").unwrap();
        let (_, after) = rest.split_once("]\n").unwrap();
        let list = List::parse(&format!("{before}{after}"), "holder").unwrap();
        let why = can_check(list.release("hgraph").unwrap()).unwrap_err();
        assert!(why.to_string().contains("`pypi_files`"), "{why}");
    }
}
