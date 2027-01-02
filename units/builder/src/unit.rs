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

/// `path` of `unit`, from the root. A Git object name (`HEAD:PATH`) takes no `./`.
#[cfg(any(unix, test))]
pub(crate) fn path(unit: &str, path: &str) -> String {
    match unit {
        REPOSITORY => path.into(),
        _ => format!("{}/{path}", dir(unit)),
    }
}

/// The unit in whose directory the steps of `unit` run and its Cargo package is.
#[cfg(any(unix, test))]
pub(crate) fn package(unit: &str) -> &str {
    if unit == CONTRACTS { KIT } else { unit }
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
}
