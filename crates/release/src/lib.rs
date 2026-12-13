#![allow(clippy::result_large_err)]
//! Release watch, release-back promotion, bump planning and execution, and Homebrew tap
//! flows for hgl-ai (docs/design.md §8, §12.6, §13 CRATE-3).

pub mod builds;
pub mod bump;
pub mod release;
pub mod release_back;
pub mod tap;

pub(crate) use hgl_ai_forge::{
    Error, Result, Settings, exec, forge, guard, invalid, io_err, redacted_gh_error, short,
};

#[cfg(all(test, feature = "integration-tests"))]
pub(crate) mod live_tests {
    use hgl_ai_test_hub::{HubOptions, TestHub};

    pub(crate) struct Hub {
        _inner: TestHub,
        url: String,
    }

    impl Hub {
        pub(crate) fn url_for_test(&self) -> &str {
            &self.url
        }
    }

    pub(crate) fn hub() -> Option<Hub> {
        let inner = HubOptions::flags()
            .require(cfg!(feature = "integration-tests"))
            .try_start()?;
        let url = inner.url().to_string();
        Some(Hub { _inner: inner, url })
    }
}

#[cfg(test)]
pub(crate) mod testutil {
    use std::time::Duration;

    use hgl_ai_config::{Config, Pin};

    use crate::Settings;

    /// Settings of a host named `test`, with explicit submodule pins for the pin fixtures.
    pub fn settings() -> Settings {
        let mut cfg = Config::new("test");
        cfg.paths.data_dir = "/nonexistent/hgl-ai-test".into();
        let follow = |path: &str| Pin {
            path: path.into(),
            repo: Some(path.into()),
            from: None,
            submodule: None,
        };
        let via = |path: &str, sub: &str| Pin {
            path: path.into(),
            repo: None,
            from: Some("hgl-compiler".into()),
            submodule: Some(sub.into()),
        };
        cfg.github.pins = vec![
            follow("hgl-compiler"),
            via("hgl_spec", "spec/hgl_spec"),
            via("hgl_core", "spec/hgl_core"),
        ];
        let mut s = Settings::from_config(&cfg).unwrap();
        s.api_retry = Duration::from_millis(5);
        // The fleet account of the fixtures.
        s.note_authors.push("octo".into());
        s
    }

    /// A token file named for each Forgejo profile of `cfg`, as a fleet with one sets
    /// (hgl-ai#1220); the files are not read.
    pub fn name_forgejo_tokens(cfg: &mut Config) {
        let ids: Vec<String> = cfg
            .forge
            .iter()
            .flat_map(|f| &f.profiles)
            .filter(|(_, p)| !p.provider.is_github())
            .map(|(id, _)| id.clone())
            .collect();
        for id in ids {
            let file = format!("/nonexistent/{id}.token");
            cfg.github.profile_tokens.insert(id, file);
        }
    }

    pub fn fixture(name: &str) -> String {
        let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../gh/tests/fixtures")
            .join(name);
        std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
    }

    pub fn json(name: &str) -> serde_json::Value {
        serde_json::from_str(&fixture(name)).unwrap_or_else(|e| panic!("{name}: {e}"))
    }
}
