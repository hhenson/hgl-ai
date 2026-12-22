//! Single-line settings used by the offline check. Forgejo 15 loads Go INI
//! 1.67.3 with IgnoreContinuation and the default lookup and comment rules.

use anyhow::{Result, ensure};
use std::collections::BTreeMap;

type Sections<'a> = BTreeMap<&'a str, BTreeMap<&'a str, &'a str>>;
pub(super) struct Ini<'a>(BTreeMap<&'a str, BTreeMap<&'a str, String>>);

fn value(raw: &str) -> Result<&str> {
    let raw = raw.trim();
    // Backticks and triple quotes protect comment characters. Ordinary
    // surrounding quotes are removed only *after* splitting off comments.
    for quote in ["\"\"\"", "`"] {
        if let Some(rest) = raw.strip_prefix(quote) {
            let (v, tail) = rest
                .rsplit_once(quote)
                .ok_or_else(|| anyhow::anyhow!("unsupported multiline app.ini value"))?;
            ensure!(
                tail.trim().is_empty() || tail.trim_start().starts_with(['#', ';']),
                "unsupported app.ini quoting"
            );
            return Ok(v);
        }
    }
    let v = raw.split(['#', ';']).next().unwrap_or_default().trim();
    for quote in ['\'', '"'] {
        if let Some(inner) = v.strip_prefix(quote).and_then(|r| r.strip_suffix(quote))
            && !inner.contains(quote)
        {
            return Ok(inner);
        }
    }
    Ok(v)
}

// Bound both expansion work and total output across references. Reject
// cycles, unresolved names and unsupported dynamic references together.
fn expand(
    raw: &Sections<'_>,
    section: &str,
    key: &str,
    mut v: &str,
    depth: usize,
    budget: &mut usize,
    out: &mut String,
) -> Result<()> {
    ensure!(depth < 32, "app.ini interpolation too deep");
    let charge = |n: usize, remaining: &mut usize| -> Result<()> {
        *remaining = remaining
            .checked_sub(n)
            .ok_or_else(|| anyhow::anyhow!("app.ini interpolation too large"))?;
        Ok(())
    };
    charge(v.len() + 1, budget)?;
    while let Some((prefix, after)) = v.split_once("%(") {
        let (name, rest) = after
            .split_once(")s")
            .ok_or_else(|| anyhow::anyhow!("invalid app.ini interpolation"))?;
        ensure!(
            !name.is_empty() && !name.contains(')'),
            "invalid app.ini interpolation"
        );
        out.push_str(prefix);
        let mut current = section;
        let (source, replacement) = loop {
            if (current != section || name != key)
                && let Some(val) = raw.get(current).and_then(|s| s.get(name))
            {
                break (current, *val);
            }
            if current == "DEFAULT" {
                anyhow::bail!("unresolved app.ini interpolation");
            }
            current = current
                .rsplit_once('.')
                .map_or("DEFAULT", |(parent, _)| parent);
        };
        expand(raw, source, name, replacement, depth + 1, budget, out)?;
        v = rest;
    }
    out.push_str(v);
    Ok(())
}

impl<'a> Ini<'a> {
    pub(super) fn parse(text: &'a str) -> Result<Self> {
        let mut raw = Sections::new();
        let mut section = "DEFAULT";
        for line in text.trim_start_matches('\u{feff}').lines() {
            let l = line.trim();
            if l.is_empty() || l.starts_with([';', '#']) {
                continue;
            }
            if let Some(header) = l.strip_prefix('[') {
                let Some((name, tail)) = header.rsplit_once(']') else {
                    anyhow::bail!("invalid app.ini section");
                };
                ensure!(
                    !name.is_empty()
                        && name.len() <= 256
                        && !name.contains(['[', ']'])
                        && (tail.trim().is_empty() || tail.trim_start().starts_with([';', '#'])),
                    "unsupported app.ini section"
                );
                section = name;
                raw.entry(section).or_default();
                continue;
            }
            let Some((k, v)) = l.split_once(['=', ':']) else {
                anyhow::bail!("unsupported app.ini line");
            };
            let key = k.trim();
            ensure!(
                !key.is_empty() && !key.contains(['[', ']', '"', '`']),
                "unsupported app.ini key"
            );
            // Exact section and key names. Later definitions replace earlier
            // ones even across repeated section headers.
            raw.entry(section).or_default().insert(key, value(v)?);
        }
        let mut map = BTreeMap::new();
        let mut budget = 4 << 20;
        for (&section, keys) in &raw {
            let mut fields = BTreeMap::new();
            for (&key, &v) in keys {
                let mut resolved = String::new();
                expand(&raw, section, key, v, 0, &mut budget, &mut resolved)?;
                ensure!(
                    !resolved.contains("%("),
                    "unsupported app.ini interpolation"
                );
                fields.insert(key, resolved);
            }
            map.insert(section, fields);
        }
        Ok(Self(map))
    }

    pub(super) fn get(&self, section: &str, key: &str) -> Option<&str> {
        self.0
            .get(if section.is_empty() {
                "DEFAULT"
            } else {
                section
            })?
            .get(key)
            .map(String::as_str)
    }

    /// Every section with its resolved values, also one without keys.
    pub(super) fn sections(&self) -> BTreeMap<String, BTreeMap<String, String>> {
        self.0
            .iter()
            .map(|(name, keys)| {
                let keys = keys.iter().map(|(k, v)| ((*k).to_owned(), v.clone()));
                ((*name).to_owned(), keys.collect())
            })
            .collect()
    }

    /// Whether only this one key differs.
    pub(super) fn same_but(&self, other: &Self, section: &str, key: &str) -> bool {
        let rest = |ini: &Self| {
            let all = ini.0.iter().flat_map(|(s, keys)| {
                keys.iter()
                    .map(|(k, v)| (s.to_string(), k.to_string(), v.clone()))
            });
            all.filter(|(s, k, _)| s != section || k != key)
                .collect::<Vec<_>>()
        };
        rest(self) == rest(other)
    }

    pub(super) fn storage_sections(&self) -> impl Iterator<Item = &str> {
        self.0
            .keys()
            .copied()
            .filter(|s| *s == "storage" || s.starts_with("storage."))
    }

    pub(super) fn boolean(&self, section: &str, key: &str) -> Option<bool> {
        match self.get(section, key)? {
            "1" | "t" | "T" | "true" | "TRUE" | "True" | "YES" | "yes" | "Yes" | "y" | "ON"
            | "on" | "On" => Some(true),
            "0" | "f" | "F" | "false" | "FALSE" | "False" | "NO" | "no" | "No" | "n" | "OFF"
            | "off" | "Off" => Some(false),
            _ => None,
        }
    }

    /// The file that Forgejo opens for a valid `{key}_URI`. It uses the escaped path as the file
    /// name: `%20` stays three characters. `None` without a URI. An error for a character that
    /// Go's URL parser would escape, since the name would then differ from the spelling here.
    pub(super) fn secret_file(&self, section: &str, key: &str) -> Option<Result<&str>> {
        let uri = self
            .get(section, &format!("{key}_URI"))
            .filter(|uri| !uri.is_empty())?;
        let path = uri.split_once(':').map_or("", |(_, rest)| rest);
        let path = path.strip_prefix("//").unwrap_or(path);
        let kept = |b: u8| b.is_ascii_alphanumeric() || b"-_.~!$&'()*+,;=:@[]%/".contains(&b);
        Some(if path.starts_with('/') && path.bytes().all(kept) {
            Ok(path)
        } else {
            Err(anyhow::anyhow!("unsupported secret file reference"))
        })
    }

    pub(super) fn valid_secret_source(&self, section: &str, key: &str) -> bool {
        let literal = self.get(section, key).unwrap_or_default();
        let uri = self.get(section, &format!("{key}_URI")).unwrap_or_default();
        if uri.is_empty() {
            return !literal.trim().is_empty();
        }
        if !literal.is_empty() {
            return false;
        }

        // The offline profile supports only local, absolute file references.
        // Inspect the spelling, never resolve the path or open its contents.
        let Some((scheme, rest)) = uri.split_once(':') else {
            return false;
        };
        let path = rest.strip_prefix("//").unwrap_or(rest);
        scheme.eq_ignore_ascii_case("file")
            && path.starts_with('/')
            && !path.starts_with("//")
            && !path.ends_with('/')
            && !path.split('/').any(|part| matches!(part, "." | ".."))
            && !path.contains(['?', '#', '\\'])
            && !path.contains(|c: char| c.is_control() || c.is_whitespace())
            && super::valid_escapes(path)
    }
}
