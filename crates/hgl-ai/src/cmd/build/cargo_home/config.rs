use std::path::Path;

use toml::{Table, Value};

/// Cargo resolves settings relative to the parent of its config directory, except
/// includes, which are relative to the config file itself. Rewrite the documented path
/// settings so both config filenames work, including with Cargo versions before `include`.
pub(super) fn rebase(data: &[u8], source: &Path) -> Option<Vec<u8>> {
    let base = source.parent()?;
    let original: Table = std::str::from_utf8(data).ok()?.parse().ok()?;
    let mut config = original.clone();

    for (section, keys) in [
        (
            "build",
            &["target-dir", "dep-info-basedir", "artifact-dir"][..],
        ),
        ("http", &["cainfo", "proxy-cainfo"]),
        ("install", &["root"]),
        ("resolver", &["lockfile-path"]),
    ] {
        if let Some(table) = table(&mut config, section) {
            paths(table, keys, base);
        }
    }
    if let Some(build) = table(&mut config, "build") {
        for key in [
            "rustc",
            "rustc-wrapper",
            "rustc-workspace-wrapper",
            "rustdoc",
        ] {
            program(build.get_mut(key), base);
        }
        if let Some(Value::String(path)) = build.get_mut("build-dir")
            && !path.starts_with("{workspace-root}")
            && !path.starts_with("{cargo-cache-home}")
        {
            let template_base = base.to_str()?.replace('{', "{{").replace('}', "}}");
            absolute(path, Path::new(&template_base));
        }
        for_each_value(build.get_mut("target"), |value| {
            if let Value::String(path) = value
                && path.ends_with(".json")
            {
                absolute(path, base);
            }
        });
    }
    for_each_value(config.get_mut("paths"), |value| {
        if let Value::String(path) = value {
            absolute(path, base);
        }
    });
    for_each_value(config.get_mut("include"), |value| match value {
        Value::String(path) => absolute(path, source),
        Value::Table(include) => paths(include, &["path"], source),
        _ => {}
    });
    if let Some(bases) = table(&mut config, "path-bases") {
        for (_, value) in bases.iter_mut() {
            if let Value::String(path) = value {
                absolute(path, base);
            }
        }
    }
    for entry in entries(&mut config, "source") {
        paths(entry, &["directory", "local-registry"], base);
    }
    for entry in entries(&mut config, "patch") {
        for (_, patch) in entry.iter_mut() {
            if let Value::Table(patch) = patch {
                paths(patch, &["path"], base);
            }
        }
    }
    for entry in entries(&mut config, "env") {
        if entry.get("relative").and_then(Value::as_bool) == Some(true) {
            paths(entry, &["value"], base);
        }
    }
    if let Some(host) = table(&mut config, "host") {
        target_tools(host, base);
    }
    for kind in ["target", "host"] {
        for entry in entries(&mut config, kind) {
            target_tools(entry, base);
        }
    }
    if let Some(doc) = table(&mut config, "doc") {
        command(doc.get_mut("browser"), base);
    }
    for registry in entries(&mut config, "registries") {
        command(registry.get_mut("credential-provider"), base);
    }
    if let Some(aliases) = table(&mut config, "credential-alias") {
        for (_, alias) in aliases.iter_mut() {
            command(Some(alias), base);
        }
    }
    rebase_registry_providers(&mut config, base);

    if config != original {
        return toml::to_string(&config).ok().map(String::into_bytes);
    }
    None
}

fn table<'a>(config: &'a mut Table, key: &str) -> Option<&'a mut Table> {
    config.get_mut(key).and_then(Value::as_table_mut)
}

fn entries<'a>(config: &'a mut Table, key: &str) -> impl Iterator<Item = &'a mut Table> {
    table(config, key)
        .into_iter()
        .flat_map(Table::iter_mut)
        .filter_map(|(_, value)| value.as_table_mut())
}

fn paths(table: &mut Table, keys: &[&str], base: &Path) {
    for key in keys {
        if let Some(Value::String(path)) = table.get_mut(*key)
            && (*key != "target-dir" || !path.is_empty())
        {
            absolute(path, base);
        }
    }
}

fn absolute(path: &mut String, base: &Path) {
    if Path::new(path.as_str()).is_relative()
        && let Some(resolved) = base.join(path.as_str()).to_str()
    {
        *path = resolved.to_owned();
    }
}

fn for_each_value(value: Option<&mut Value>, mut f: impl FnMut(&mut Value)) {
    match value {
        Some(Value::Array(values)) => values.iter_mut().for_each(f),
        Some(value) => f(value),
        None => {}
    }
}

fn program(value: Option<&mut Value>, base: &Path) -> bool {
    if let Some(Value::String(path)) = value
        && Path::new(path.as_str()).is_relative()
        && path.contains(std::path::is_separator)
        && let Some(resolved) = base.join(path.as_str()).to_str()
    {
        *path = resolved.to_owned();
        return true;
    }
    false
}

fn target_tools(table: &mut Table, base: &Path) {
    program(table.get_mut("linker"), base);
    command(table.get_mut("runner"), base);
}

fn command(value: Option<&mut Value>, base: &Path) {
    match value {
        Some(Value::Array(args)) => {
            program(args.first_mut(), base);
        }
        Some(value @ Value::String(_)) => {
            let mut args = command_words(value.as_str().unwrap());
            if program(args.first_mut(), base) {
                *value = Value::Array(args);
            }
        }
        _ => {}
    }
}

fn command_words(command: &str) -> Vec<Value> {
    command
        .split_ascii_whitespace()
        .map(|word| Value::String(word.to_owned()))
        .collect()
}

fn rebase_registry_providers(config: &mut Table, base: &Path) {
    let mut new_aliases = Vec::new();
    let mut aliases = config
        .get("credential-alias")
        .and_then(Value::as_table)
        .into_iter()
        .flat_map(|table| table.keys().cloned())
        .collect::<std::collections::HashSet<_>>();
    if let Some(registry) = table(config, "registry") {
        command(registry.get_mut("credential-provider"), base);
        // The global list takes strings only. Use a Cargo credential alias so the
        // absolute executable path can contain spaces without changing its arguments.
        if let Some(Value::Array(providers)) = registry.get_mut("global-credential-providers") {
            let mut next = 0;
            for provider in providers {
                let Some(text) = provider.as_str() else {
                    continue;
                };
                let mut args = command_words(text);
                if !program(args.first_mut(), base) {
                    continue;
                }
                if !args[0]
                    .as_str()
                    .unwrap()
                    .bytes()
                    .any(|b| b.is_ascii_whitespace())
                {
                    *provider = Value::String(
                        args.iter()
                            .map(|arg| arg.as_str().unwrap())
                            .collect::<Vec<_>>()
                            .join(" "),
                    );
                    continue;
                }
                let name = loop {
                    next += 1;
                    let name = format!("hgl-ai-task-provider-{next}");
                    if aliases.insert(name.clone()) {
                        break name;
                    }
                };
                *provider = Value::String(name.clone());
                new_aliases.push((name, Value::Array(args)));
            }
        }
    }
    if !new_aliases.is_empty() {
        let aliases = config
            .entry("credential-alias")
            .or_insert_with(|| Value::Table(Table::new()));
        if let Value::Table(aliases) = aliases {
            aliases.extend(new_aliases);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rebases_each_documented_config_relative_path() {
        let config = br#"
paths = ['override']
include = ['common.toml', { path = 'extra.toml', optional = true }]
[build]
rustc = 'tools/rustc'
rustc-wrapper = 'tools/wrapper'
rustc-workspace-wrapper = './wrapper'
rustdoc = 'tools/rustdoc'
target = ['host-tuple', 'custom.json']
target-dir = 'target'
build-dir = 'build/{workspace-path-hash}'
dep-info-basedir = '.'
[http]
cainfo = 'cert.pem'
proxy-cainfo = 'proxy.pem'
[install]
root = 'bin-root'
[resolver]
lockfile-path = 'locks/Cargo.lock'
[doc]
browser = 'bin/browser --flag'
[env]
OPENSSL_DIR = { value = 'openssl', relative = true }
UNCHANGED = { value = 'fixture', relative = false }
[patch.crates-io]
pkg = { path = 'patch' }
[source.vendored]
directory = 'vendor'
[source.packages]
local-registry = 'registry'
[target.x86_64-unknown-linux-gnu]
runner = ['bin/runner', 'file with space']
linker = 'bin/linker'
[target.'cfg(unix)']
runner = 'bin/other-runner --flag'
linker = 'bin/other-linker'
[registries.example]
credential-provider = 'bin/registry-helper --flag'
[registry]
credential-provider = ['bin/default-helper', '--flag']
global-credential-providers = ['cargo:token', 'bin/global-helper --flag']
[credential-alias]
helper = ['bin/alias-helper', '--flag']
hgl-ai-task-provider-1 = ['existing']
"#;
        let source = Path::new("/inherited base/.cargo");
        let rebased = rebase(config, source).expect("the Cargo fixture must parse and rebase");
        let output = String::from_utf8(rebased).expect("rebased Cargo config must be UTF-8");
        let output = Value::Table(
            output
                .parse()
                .expect("rebased Cargo config must be valid TOML"),
        );
        for (keys, expected) in [
            (&["build", "rustc"][..], "/inherited base/tools/rustc"),
            (&["build", "rustc-wrapper"], "/inherited base/tools/wrapper"),
            (
                &["build", "rustc-workspace-wrapper"],
                "/inherited base/./wrapper",
            ),
            (&["build", "rustdoc"], "/inherited base/tools/rustdoc"),
            (&["build", "target-dir"], "/inherited base/target"),
            (
                &["build", "build-dir"],
                "/inherited base/build/{workspace-path-hash}",
            ),
            (&["build", "dep-info-basedir"], "/inherited base/."),
            (&["http", "cainfo"], "/inherited base/cert.pem"),
            (&["http", "proxy-cainfo"], "/inherited base/proxy.pem"),
            (&["install", "root"], "/inherited base/bin-root"),
            (
                &["resolver", "lockfile-path"],
                "/inherited base/locks/Cargo.lock",
            ),
            (&["env", "OPENSSL_DIR", "value"], "/inherited base/openssl"),
            (&["env", "UNCHANGED", "value"], "fixture"),
            (
                &["patch", "crates-io", "pkg", "path"],
                "/inherited base/patch",
            ),
            (
                &["source", "vendored", "directory"],
                "/inherited base/vendor",
            ),
            (
                &["source", "packages", "local-registry"],
                "/inherited base/registry",
            ),
            (
                &["target", "x86_64-unknown-linux-gnu", "linker"],
                "/inherited base/bin/linker",
            ),
            (
                &["target", "cfg(unix)", "linker"],
                "/inherited base/bin/other-linker",
            ),
        ] {
            let field = keys.iter().fold(&output, |value, key| &value[*key]);
            assert_eq!(field.as_str(), Some(expected), "{keys:?}");
        }
        for (keys, expected) in [
            (&["paths"][..], &["/inherited base/override"][..]),
            (
                &["build", "target"],
                &["host-tuple", "/inherited base/custom.json"],
            ),
            (
                &["doc", "browser"],
                &["/inherited base/bin/browser", "--flag"],
            ),
            (
                &["target", "x86_64-unknown-linux-gnu", "runner"],
                &["/inherited base/bin/runner", "file with space"],
            ),
            (
                &["target", "cfg(unix)", "runner"],
                &["/inherited base/bin/other-runner", "--flag"],
            ),
            (
                &["registries", "example", "credential-provider"],
                &["/inherited base/bin/registry-helper", "--flag"],
            ),
            (
                &["registry", "credential-provider"],
                &["/inherited base/bin/default-helper", "--flag"],
            ),
            (
                &["registry", "global-credential-providers"],
                &["cargo:token", "hgl-ai-task-provider-2"],
            ),
            (
                &["credential-alias", "hgl-ai-task-provider-2"],
                &["/inherited base/bin/global-helper", "--flag"],
            ),
            (
                &["credential-alias", "helper"],
                &["/inherited base/bin/alias-helper", "--flag"],
            ),
        ] {
            let field = keys.iter().fold(&output, |value, key| &value[*key]);
            let actual: Vec<_> = field
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap())
                .collect();
            assert_eq!(actual, expected, "{keys:?}");
        }
        assert_eq!(
            output["include"][0].as_str(),
            Some("/inherited base/.cargo/common.toml")
        );
        assert_eq!(
            output["include"][1]["path"].as_str(),
            Some("/inherited base/.cargo/extra.toml")
        );
        assert_eq!(output["include"][1]["optional"].as_bool(), Some(true));
    }

    #[test]
    fn leaves_absolute_paths_path_lookup_and_absolute_templates_alone() {
        for config in [
            "[build]\ntarget = '/abs/custom.json'\nrustc-wrapper = 'sccache'\n",
            "[build]\nbuild-dir = '{workspace-root}/build'\n",
            "[build]\nbuild-dir = '{cargo-cache-home}/build'\n",
            "[target.'cfg(unix)']\nrunner = 'runner --flag'\nlinker = 'cc'\n",
        ] {
            assert!(rebase(config.as_bytes(), Path::new("/original/.cargo")).is_none());
        }
    }

    #[test]
    fn rebases_documented_nightly_paths() {
        let config = br#"
[build]
artifact-dir = 'artifacts'
[path-bases]
local = 'packages'
[host]
linker = 'tools/host-linker'
runner = ['tools/host-runner']
[host.x86_64-unknown-linux-gnu]
linker = 'tools/host-arch-linker'
runner = ['tools/host-arch-runner']
"#;
        let output =
            String::from_utf8(rebase(config, Path::new("/original/.cargo")).unwrap()).unwrap();
        let output = Value::Table(output.parse().unwrap());
        for (keys, expected) in [
            (&["build", "artifact-dir"][..], "/original/artifacts"),
            (&["path-bases", "local"], "/original/packages"),
            (&["host", "linker"], "/original/tools/host-linker"),
            (
                &["host", "x86_64-unknown-linux-gnu", "linker"],
                "/original/tools/host-arch-linker",
            ),
        ] {
            let field = keys.iter().fold(&output, |value, key| &value[*key]);
            assert_eq!(field.as_str(), Some(expected), "{keys:?}");
        }
        assert_eq!(
            output["host"]["runner"][0].as_str(),
            Some("/original/tools/host-runner")
        );
        assert_eq!(
            output["host"]["x86_64-unknown-linux-gnu"]["runner"][0].as_str(),
            Some("/original/tools/host-arch-runner")
        );
    }
}
