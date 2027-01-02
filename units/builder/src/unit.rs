//! Where a unit is in its repository.

/// The one unit of a repository without `units/`, or what `units/` does not hold. It is
/// at the root and has this name in every repository.
pub(crate) const REPOSITORY: &str = "repository";

/// The repository whose recipes are activated where none is named, and whose
/// installed recipes live at the root of `placement/`. Judge selection uses
/// `[builder].judge_repository` instead.
#[cfg(unix)]
pub(crate) const HOME: &str = "hgl-ai";

/// The kit: a target that is no unit.
pub(crate) const KIT: &str = "kit";

/// The contracts: a target that is no unit. The kit's package tests them.
pub(crate) const CONTRACTS: &str = "contracts";

/// Whether `unit` is the kit or the contracts. They have no recipe of their own: main has
/// a reviewed plan for each.
#[cfg(any(unix, test))]
pub(crate) fn is_area(unit: &str) -> bool {
    matches!(unit, KIT | CONTRACTS)
}

/// The directory of `unit`, as a Git pathspec from the root.
pub(crate) fn dir(unit: &str) -> String {
    match unit {
        REPOSITORY => ".".into(),
        KIT | CONTRACTS => unit.into(),
        _ => format!("units/{unit}"),
    }
}

/// The directory of a shared library, as a Git pathspec from the root.
pub(crate) fn lib_dir(unit: &str) -> String {
    format!("libs/{unit}")
}

/// Whether `dir` is a shared library directory (`libs/<name>`).
#[cfg(any(unix, test))]
pub(crate) fn is_lib_dir(dir: &str) -> bool {
    dir.starts_with("libs/")
}

/// `path` of `unit`, from the root. A Git object name (`HEAD:PATH`) takes no `./`.
#[cfg(test)]
pub(crate) fn path(unit: &str, path: &str) -> String {
    path_in(&dir(unit), path)
}

/// `path` below `dir`, from the root. A Git object name (`HEAD:PATH`) takes no `./`.
#[cfg(any(unix, test))]
pub(crate) fn path_in(dir: &str, path: &str) -> String {
    if dir == "." {
        path.into()
    } else {
        format!("{dir}/{path}")
    }
}

/// The directories where `unit` can live: its unit directory, then its library directory.
#[cfg(any(unix, test))]
pub(crate) fn dirs(unit: &str) -> Vec<String> {
    match unit {
        REPOSITORY => vec![".".into()],
        KIT | CONTRACTS => vec![unit.into()],
        _ => vec![dir(unit), lib_dir(unit)],
    }
}

/// The unit in whose directory the steps of `unit` run and its Cargo package is.
#[cfg(any(unix, test))]
pub(crate) fn package(unit: &str) -> &str {
    if unit == CONTRACTS { KIT } else { unit }
}

/// The directory in which the steps of `unit` run, given `unit`'s own directory.
#[cfg(any(unix, test))]
pub(crate) fn package_dir(unit: &str, own_dir: &str) -> String {
    if unit == CONTRACTS {
        KIT.into()
    } else {
        own_dir.to_owned()
    }
}

/// The manifest file name of a target directory (`lib.toml` or `unit.toml`).
#[cfg(any(unix, test))]
pub(crate) fn manifest_name(dir: &str) -> &'static str {
    if is_lib_dir(dir) {
        "lib.toml"
    } else {
        "unit.toml"
    }
}

/// Resolve `unit`'s directory from `git ls-tree <rev> -- units/<unit> libs/<unit>`.
/// Returns `None` if neither exists, or an error if both exist.
pub(crate) fn from_ls_tree(unit: &str, list: &str) -> anyhow::Result<Option<String>> {
    let unit_dir = dir(unit);
    let lib = lib_dir(unit);
    let mut found_unit = false;
    let mut found_lib = false;
    for line in list.lines() {
        let Some((_, path)) = line.split_once('\t') else {
            continue;
        };
        if path == unit_dir {
            found_unit = true;
        } else if path == lib {
            found_lib = true;
        }
    }
    anyhow::ensure!(
        !(found_unit && found_lib),
        "both {unit_dir} and {lib} exist"
    );
    Ok(found_unit
        .then_some(unit_dir)
        .or_else(|| found_lib.then_some(lib)))
}

/// The directory of the reviewed plan of `unit` of `repo`, from the root.
#[cfg(any(unix, test))]
pub(crate) fn plan(repo: &str, unit: &str) -> String {
    format!("units/builder/plans/{repo}/{unit}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_unit_repository_is_at_the_root_and_every_other_under_units() {
        assert_eq!(dir("demo"), "units/demo");
        assert_eq!(path("demo", "recipe.toml"), "units/demo/recipe.toml");
        // A step's directory is an input of its work key.
        assert_eq!(path("demo", "."), "units/demo/.");
        assert_eq!(dir(REPOSITORY), ".");
        assert_eq!(path(REPOSITORY, "recipe.toml"), "recipe.toml");
        assert_eq!(path(REPOSITORY, "."), ".");
        assert_eq!(path(REPOSITORY, ""), "");
    }

    #[test]
    fn the_kit_and_the_contracts_are_at_the_root_and_both_run_in_the_kits_package() {
        assert_eq!(dir(KIT), "kit");
        assert_eq!(dir(CONTRACTS), "contracts");
        assert_eq!(
            path(CONTRACTS, "builder/hub.toml"),
            "contracts/builder/hub.toml"
        );
        for (unit, step) in [
            (KIT, "kit/."),
            (CONTRACTS, "kit/."),
            ("demo", "units/demo/."),
        ] {
            assert_eq!(path(package(unit), "."), step);
        }
        assert_eq!(package(REPOSITORY), REPOSITORY);
        assert!(is_area(KIT) && is_area(CONTRACTS));
        assert!(!is_area(REPOSITORY) && !is_area("kits"));
        assert_eq!(plan("hgl-ai", KIT), "units/builder/plans/hgl-ai/kit");
    }

    #[test]
    fn a_library_lives_under_libs_and_resolves_from_ls_tree() {
        assert_eq!(lib_dir("recipe"), "libs/recipe");
        assert!(is_lib_dir("libs/recipe"));
        assert!(!is_lib_dir("units/recipe") && !is_lib_dir("."));
        assert_eq!(
            path_in("libs/recipe", "recipe.toml"),
            "libs/recipe/recipe.toml"
        );
        assert_eq!(path_in("libs/recipe", "."), "libs/recipe/.");
        assert_eq!(path_in(".", "recipe.toml"), "recipe.toml");
        assert_eq!(dirs("recipe"), ["units/recipe", "libs/recipe"]);
        assert_eq!(dirs(KIT), ["kit"]);
        assert_eq!(dirs(CONTRACTS), ["contracts"]);
        assert_eq!(dirs(REPOSITORY), ["."]);
        assert_eq!(package_dir("recipe", "libs/recipe"), "libs/recipe");
        assert_eq!(package_dir(CONTRACTS, "contracts"), "kit");
        assert_eq!(manifest_name("libs/recipe"), "lib.toml");
        assert_eq!(manifest_name("units/demo"), "unit.toml");

        assert_eq!(from_ls_tree("recipe", "").unwrap(), None);
        assert_eq!(
            from_ls_tree("demo", "040000 tree a\tunits/demo\n").unwrap(),
            Some("units/demo".into())
        );
        assert_eq!(
            from_ls_tree("recipe", "040000 tree a\tlibs/recipe\n").unwrap(),
            Some("libs/recipe".into())
        );
        let both = "040000 tree a\tlibs/recipe\n040000 tree b\tunits/recipe\n";
        let why = from_ls_tree("recipe", both).unwrap_err().to_string();
        assert_eq!(why, "both units/recipe and libs/recipe exist");
    }
}
