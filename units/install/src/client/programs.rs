//! Print the package's part of a stage profile without opening a host.
use super::{Program, digest, mac, unit_manifest};
use crate::hub::{AGENT, DEPLOY};
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::hub::is_host;
use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
};

pub fn run(args: &[&str]) -> Result<()> {
    let output = render(args)?;
    report!("{}", output.trim_end());
    Ok(())
}

fn render(mut args: &[&str]) -> Result<String> {
    let mut root = None;
    let mut replace = false;
    let mut contracts = false;
    let mut roles = BTreeSet::new();
    while let [arg, rest @ ..] = args {
        args = rest;
        match *arg {
            "--root" => {
                let [dir, more @ ..] = rest else {
                    anyhow::bail!("--root needs a directory");
                };
                ensure!(
                    !dir.is_empty() && !dir.starts_with("--"),
                    "--root needs a directory"
                );
                ensure!(root.is_none(), "repeated --root");
                root = Some(PathBuf::from(dir));
                args = more;
            }
            "--replace" => replace = true,
            "--contracts" => contracts = true,
            role => {
                ensure!(roles.insert(role.to_owned()), "repeated role {role}");
            }
        }
    }
    let root = match root {
        Some(dir) => dir,
        None => package_root(&std::env::current_exe()?)?,
    };
    let root = root
        .canonicalize()
        .with_context(|| root.display().to_string())?;
    if roles.is_empty() {
        let units = root.join("units");
        for entry in fs::read_dir(&units).with_context(|| units.display().to_string())? {
            let entry = entry?;
            if entry.file_type()?.is_dir() || entry.file_type()?.is_symlink() {
                let name = entry.file_name().into_string().map_err(|_| {
                    anyhow::anyhow!("invalid unit name: {}", entry.path().display())
                })?;
                roles.insert(name);
            }
        }
        ensure!(!roles.is_empty(), "no units in {}", units.display());
    }
    let mut output = String::new();
    for role in roles {
        let program = program(&root, &role, replace)?;
        output.push_str(&format!("[program.\"{role}\"]\n"));
        output.push_str(&toml::to_string(&program)?);
    }
    if contracts {
        let path = resolve(&root, &root.join("contracts"))?;
        let files = mac::tree(&path, false).with_context(|| path.display().to_string())?;
        ensure!(!files.is_empty(), "empty contract tree: {}", path.display());
        output.push_str("[contracts]\n");
        output.push_str(&toml::to_string(&super::Policy {
            path,
            sha256: mac::tree_digest(&files),
        })?);
    }
    Ok(output)
}

pub(super) fn package_root(exe: &Path) -> Result<PathBuf> {
    let units = exe.ancestors().nth(3).context("use --root DIR")?;
    ensure!(units.ends_with("units"), "use --root DIR");
    Ok(units.parent().context("use --root DIR")?.to_owned())
}

fn resolve(root: &Path, path: &Path) -> Result<PathBuf> {
    let resolved = path
        .canonicalize()
        .with_context(|| path.display().to_string())?;
    ensure!(
        resolved.starts_with(root),
        "{} is outside the package",
        path.display()
    );
    Ok(resolved)
}

fn file(root: &Path, path: &Path) -> Result<PathBuf> {
    let resolved = resolve(root, path)?;
    ensure!(
        resolved
            .metadata()
            .with_context(|| path.display().to_string())?
            .is_file(),
        "{} is not a regular file",
        path.display()
    );
    Ok(resolved)
}

fn program(root: &Path, role: &str, replace: bool) -> Result<Program> {
    let (unit, host) = role
        .split_once('.')
        .map_or((role, None), |(unit, host)| (unit, Some(host)));
    ensure!(
        is_host(unit)
            && !unit.starts_with(|c: char| c.is_ascii_digit())
            && host.is_none_or(is_host),
        "invalid role {role}"
    );
    let unit = if unit == AGENT { DEPLOY } else { unit };
    let dir = root.join("units").join(unit);
    let source = dir.join("unit.toml");
    let manifest = file(root, &source)?;
    let text = fs::read_to_string(&manifest).with_context(|| source.display().to_string())?;
    let declared = unit_manifest(&text).with_context(|| source.display().to_string())?;
    ensure!(
        declared.name == unit,
        "{} names {} instead of {unit}",
        source.display(),
        declared.name
    );
    let binary = if unit == "cli" {
        root.join("bin/hgl-ai")
    } else {
        dir.join("bin").join(format!("hgl-ai-{unit}"))
    };
    let path = file(root, &binary)?;
    let bytes = fs::read(&path).with_context(|| path.display().to_string())?;
    Ok(Program {
        path,
        manifest,
        sha256: digest(&bytes),
        replace,
        settings: Default::default(),
        includes: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::Stage;
    use hgl_ai_kit::testing::hub_process::OwnedDir;
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::symlink;

    fn package() -> Result<OwnedDir> {
        let dir = OwnedDir::new("programs")?;
        let root = dir.path();
        fs::create_dir_all(root.join("bin"))?;
        for name in ["cli", "bridge", "deploy"] {
            let unit = root.join("units").join(name);
            fs::create_dir_all(&unit)?;
            fs::write(
                unit.join("unit.toml"),
                format!("name='{name}'\njob='fixture'\nplatforms=['linux-x86_64']\n"),
            )?;
        }
        for name in ["bridge", "deploy"] {
            let bin = root.join("units").join(name).join("bin");
            fs::create_dir(&bin)?;
            fs::write(bin.join(format!("hgl-ai-{name}")), name)?;
        }
        fs::write(root.join("bin/hgl-ai"), b"front")?;
        Ok(dir)
    }

    fn stage(args: &[&str]) -> Result<Stage> {
        let header = "machine='machine'\nuser='user'\nhost='one'\nendpoint='nats://localhost'\n";
        Ok(toml::from_str(&(header.to_owned() + &render(args)?))?)
    }

    #[test]
    fn the_whole_package_and_selected_roles_parse_as_stage() -> Result<()> {
        let dir = package()?;
        let root = dir.path().canonicalize()?;
        let path = root.to_str().unwrap();
        let all = stage(&["--root", path])?;
        assert_eq!(all.program.len(), 3);
        assert!(all.contracts.is_none());
        for (role, binary) in [
            ("cli", "bin/hgl-ai"),
            ("bridge", "units/bridge/bin/hgl-ai-bridge"),
            ("deploy", "units/deploy/bin/hgl-ai-deploy"),
        ] {
            let entry = &all.program[role];
            assert_eq!(entry.path, root.join(binary));
            assert_eq!(
                entry.manifest,
                root.join("units").join(role).join("unit.toml")
            );
            assert_eq!(
                entry.sha256,
                format!("{:x}", Sha256::digest(fs::read(&entry.path)?))
            );
            assert!(!entry.replace);
        }

        fs::create_dir_all(root.join("contracts/a"))?;
        fs::write(root.join("contracts/a/b"), "one\n")?;
        fs::write(root.join("contracts/a.c"), "two\n")?;
        let selected = stage(&["bridge.one", "--root", path, "--replace", "--contracts"])?;
        assert_eq!(selected.program.len(), 1);
        assert!(selected.program["bridge.one"].replace);
        assert_eq!(
            selected.program["bridge.one"].sha256,
            all.program["bridge"].sha256
        );
        let contracts = selected.contracts.unwrap();
        assert_eq!(contracts.path, root.join("contracts"));
        assert_eq!(
            contracts.sha256,
            "8252ebb8baccc2d91edabed2c1a56034ba4f0d9d6253943af1d0b73a5639aed5"
        );
        Ok(())
    }

    #[test]
    fn both_agent_roles_use_the_deploy_unit() -> Result<()> {
        let dir = package()?;
        let root = dir.path().canonicalize()?;
        let selected = stage(&[
            "--root",
            root.to_str().unwrap(),
            "deploy-agent",
            "deploy-agent.one",
        ])?;
        assert_eq!(selected.program.len(), 2);
        for role in ["deploy-agent", "deploy-agent.one"] {
            let entry = &selected.program[role];
            assert_eq!(entry.manifest, root.join("units/deploy/unit.toml"));
            assert_eq!(entry.path, root.join("units/deploy/bin/hgl-ai-deploy"));
            assert_eq!(entry.sha256, format!("{:x}", Sha256::digest(b"deploy")));
        }
        Ok(())
    }

    #[test]
    fn links_are_resolved_and_bad_inputs_name_the_file() -> Result<()> {
        let dir = package()?;
        let root = dir.path().canonicalize()?;
        let outside = OwnedDir::new("outside")?;
        let args = ["--root", root.to_str().unwrap(), "bridge"];
        let binary = root.join("units/bridge/bin/hgl-ai-bridge");
        let manifest = root.join("units/bridge/unit.toml");
        let refused = |path: &str| {
            let error = render(&args).unwrap_err();
            assert!(format!("{error:#}").contains(path), "{error:#}");
        };
        fs::remove_file(&binary)?;
        refused("hgl-ai-bridge");
        fs::create_dir(&binary)?;
        refused("hgl-ai-bridge");
        fs::remove_dir(&binary)?;
        symlink(root.join("bin/hgl-ai"), &binary)?;
        assert_eq!(
            stage(&args)?.program["bridge"].path,
            root.join("bin/hgl-ai")
        );
        fs::remove_file(&binary)?;
        fs::write(outside.path().join("program"), b"outside")?;
        symlink(outside.path().join("program"), &binary)?;
        refused("hgl-ai-bridge");
        fs::remove_file(&binary)?;
        fs::write(&binary, b"inside")?;
        fs::remove_file(&manifest)?;
        refused("unit.toml");
        symlink(outside.path().join("program"), &manifest)?;
        refused("unit.toml");
        fs::remove_file(&manifest)?;
        symlink(root.join("units/cli/unit.toml"), &manifest)?;
        refused("unit.toml");
        let unknown = render(&["--root", root.to_str().unwrap(), "unknown"]).unwrap_err();
        assert!(format!("{unknown:#}").contains("unknown"));
        assert!(render(&["--root", root.to_str().unwrap(), "../bridge"]).is_err());
        Ok(())
    }
}
