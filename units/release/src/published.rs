//! What has to be out after a release, by the list, and whether what was read there is it
//! (hgl-ai#4356, from `check_files` of `tooling/release-run.sh`). Nothing here reads or writes.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context as _, Result, bail, ensure};
use hgl_ai_kit::glob;

use crate::{
    assets::Asset,
    list::{AdapterTarget, AdapterTargetKind, Entry, How, Target},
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

/// An archive that a release page has to have.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Archive {
    pub name: String,
    /// Whether its checksum file has to be there. One that is there has to be right.
    pub has_sidecar: bool,
    pub companions: Vec<String>,
}

impl Archive {
    pub fn sidecar(&self) -> String {
        format!("{}.sha256", self.name)
    }

    /// Each file that has to be there for it.
    fn needed(&self) -> Vec<String> {
        let companions = self.companions.iter();
        let mut all = vec![self.name.clone()];
        all.extend(self.has_sidecar.then(|| self.sidecar()));
        all.extend(companions.map(|extension| format!("{}.{extension}", self.name)));
        all
    }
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
        Target::GithubRelease {
            assets,
            companions,
            targets,
            ..
        } => {
            let named = assets.iter().flat_map(|asset| {
                let asset = asset.replace("{version}", version);
                match asset.contains("{target}") {
                    true => targets
                        .iter()
                        .map(|target| asset.replace("{target}", target))
                        .collect(),
                    false => vec![asset],
                }
            });
            let archive = |name| Archive {
                name,
                has_sidecar: true,
                companions: companions.clone(),
            };
            Aim::Files(named.map(archive).collect())
        }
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
                has_sidecar: false,
                companions: Vec::new(),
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
    Ok(())
}

/// The files that have to be there and are not, or not whole.
pub fn missing(archives: &[Archive], page: &Page) -> Vec<String> {
    let is_whole = |name: &String| {
        let file = page.file(name);
        file.is_some_and(|file| file.asset.state == "uploaded" && file.asset.size > 0)
    };
    let needed = archives.iter().flat_map(Archive::needed);
    needed.filter(|name| !is_whole(name)).collect()
}

/// The files of the page that the list does not name. A checksum file beside its archive is
/// named, and so is a bottle of one of the listed formulae: the tap's step compares it.
pub fn unlisted(r: &Entry, version: &str, page: &Page) -> Vec<String> {
    let (mut named, mut formulae) = (BTreeSet::new(), Vec::new());
    for aim in aims(r, version).into_iter().filter_map(|(_, aim)| aim.ok()) {
        match aim {
            Aim::Files(archives) => {
                for archive in archives {
                    named.extend(archive.needed());
                    named.insert(archive.sidecar());
                }
            }
            Aim::Formula(formula) => formulae.push(formula),
            Aim::Market(_) => {}
        }
    }
    let names = page.files.iter().map(|file| &file.asset.name);
    let is_bottle = |name: &str| {
        let mut formulae = formulae.iter();
        formulae.any(|formula| bottle_of(name, formula, version).is_some())
    };
    let others = names.filter(|name| !named.contains(*name) && !is_bottle(name));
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
        let side = archive.sidecar();
        if page.file(&side).is_none() && !archive.has_sidecar {
            continue;
        }
        let text = sum_of(&side)?.text.as_deref().unwrap_or_default();
        let mut words = text.split_whitespace();
        let said = words.next().unwrap_or_default();
        // A `*` before the name marks a file that was read as binary.
        let of = words.next().map(|of| of.trim_start_matches('*'));
        ensure!(
            of.is_none_or(|of| of == archive.name) && words.next().is_none(),
            "{side} is not of {} alone",
            archive.name
        );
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

/// The patterns of the list that no file of the package matches.
pub fn lacking(patterns: &[String], version: &str, of: &Indexed) -> Vec<String> {
    let patterns = patterns.iter().map(|p| p.replace("{version}", version));
    let lacks = |pattern: &String| !of.files.iter().any(|file| glob(pattern, &file.name));
    patterns.filter(lacks).collect()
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

    fn archives(repo: &str) -> Vec<Archive> {
        let list = List::own().unwrap();
        match aim(list.release(repo).unwrap(), "assets", V).unwrap() {
            Aim::Files(archives) => archives,
            other => panic!("{other:?}"),
        }
    }

    /// The files that v2's `release-run.conf` named for each repository.
    #[test]
    fn the_list_names_every_file_of_a_release_page() {
        let needed = |repo: &str| -> Vec<String> {
            archives(repo).iter().flat_map(Archive::needed).collect()
        };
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
        let list = List::own().unwrap();
        let r = list.release("hgl-compiler").unwrap();
        let archives = archives("hgl-compiler");
        let names: Vec<_> = archives.iter().flat_map(Archive::needed).collect();
        let bottle = format!("hgl-{V}.arm64_tahoe.bottle.tar.gz");
        let mut files: Vec<_> = names.iter().map(|name| (&**name, "x")).collect();
        files.push((&bottle, "x"));
        let whole = page(&files);
        assert!(missing(&archives, &whole).is_empty());
        assert!(unlisted(r, V, &whole).is_empty());

        // One that is not there, one whose upload broke off, and one that is empty.
        for change in 0..3 {
            let mut part = whole.clone();
            match change {
                0 => drop(part.files.remove(2)),
                1 => part.files[2].asset.state = "starter".into(),
                _ => part.files[2].asset.size = 0,
            }
            assert_eq!(missing(&archives, &part), names[2..3], "{change}");
        }
        for name in [
            "extra.tar.gz",
            "hgl-2026.12.10.arm64_tahoe.bottle.tar.gz",
            "other-2026.12.11.arm64_tahoe.bottle.tar.gz",
            "hgl-2026.12.11.a-b.bottle.tar.gz",
        ] {
            let mut more = files.clone();
            more.push((name, "x"));
            assert_eq!(unlisted(r, V, &page(&more)), [name]);
        }
    }

    #[test]
    fn every_file_is_compared_with_its_checksum() {
        let archive = Archive {
            name: "a.zip".into(),
            has_sidecar: true,
            companions: vec!["json".into()],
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
        for good in ["", "  a.zip\n", " *a.zip\n"] {
            side(&format!("{sum}{good}")).unwrap();
        }
        // Another checksum, that of another archive, more than one, and none.
        let other = format!("{}  a.zip", sha256_hex(b"two"));
        for bad in [
            other.as_str(),
            &format!("{sum}  b.zip"),
            &format!("{sum}  a.zip {sum}"),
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
        (plain[0].has_sidecar, plain[0].companions) = (false, Vec::new());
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
    }
}
