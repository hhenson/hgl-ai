//! Where a unit is in its repository.

/// The one unit of a repository without `units/`, or what `units/` does not hold. It is
/// at the root and has this name in every repository.
pub(crate) const REPOSITORY: &str = "repository";

/// The repository whose recipes are activated where none is named.
pub(crate) const HOME: &str = "hgl-ai";

/// The directory of `unit`, as a Git pathspec from the root.
pub(crate) fn dir(unit: &str) -> String {
    if unit == REPOSITORY {
        ".".into()
    } else {
        format!("units/{unit}")
    }
}

/// `path` of `unit`, from the root. A Git object name (`HEAD:PATH`) takes no `./`.
pub(crate) fn path(unit: &str, path: &str) -> String {
    if unit == REPOSITORY {
        path.into()
    } else {
        format!("units/{unit}/{path}")
    }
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
}
