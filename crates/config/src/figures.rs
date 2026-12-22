//! The step pool's admission figures: `[builder] step_*` (docs/build.md, Admission figures).
//! The running builder reads them again when its file changes (hgl-ai#3066).
use crate::Builder;
use serde::{Deserialize, Deserializer};

macro_rules! figures {
    ($($key:ident = $default:expr, $min:literal..=$max:literal;)*) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub struct Figures { $(pub $key: u32,)* }

        impl Default for Figures {
            fn default() -> Self { Self { $($key: $default,)* } }
        }

        impl Figures {
            /// The configured figures, or which one is out of range.
            pub fn new(b: &Builder) -> Result<Self, String> {
                $(if b.$key.is_some_and(|n| !($min..=$max).contains(&n)) {
                    return Err(format!("builder.{} must be from {} to {}", stringify!($key), $min, $max));
                })*
                Ok(Self { $($key: b.$key.unwrap_or($default),)* })
            }

            pub(crate) fn any_set(b: &Builder) -> bool {
                $(b.$key.is_some() ||)* false
            }

            pub fn rows(&self) -> Vec<(&'static str, String)> {
                vec![$((stringify!($key), self.$key.to_string()),)*]
            }
        }
    };
}

// The pool size and the host reserve are not here: their defaults depend on the host.
figures! {
    // These two were settings before they had a range: a file that was valid stays so.
    step_peak_margin_percent = 10, 0..=4294967295u32;
    step_peak_runs = 10, 0..=50;
    step_backfill_seconds = 120, 0..=4294967295u32;
    step_small_mib = 1024, 0..=1048576;
    step_small_total_mib = 4096, 0..=1048576;
    // Within five minutes the steps of a full Linux builder together grew by 8% of
    // their summed expected growth at the median and 21% at p90 (hgl-ai#3066).
    step_growth_percent = 25, 0..=100;
    step_growth_largest_percent = 100, 0..=100;
    step_min_jobs = 2, 0..=1024;
    step_sdk_jobs = 4, 0..=1024;
    step_max_parallel = 8, 0..=1024;
    step_cpu_sample_ms = if cfg!(target_os = "macos") { 1000 } else { 2000 }, 100..=60000;
    step_cpu_burst_ms = 250, 10..=60000;
    step_poll_ms = 1000, 100..=60000;
    step_reprobe_heartbeats = 32, 0..=1024;
    step_census_seconds = 60, 0..=86400;
    step_census_retries = 8, 0..=1024;
}

/// A figure is a whole number; `"off"` is 0.
pub(crate) fn figure<'de, D: Deserializer<'de>>(d: D) -> Result<Option<u32>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged, expecting = "a whole number or \"off\"")]
    enum Figure {
        Number(u32),
        Word(String),
    }
    match Figure::deserialize(d)? {
        Figure::Number(n) => Ok(Some(n)),
        Figure::Word(s) if s == "off" => Ok(Some(0)),
        Figure::Word(s) => Err(serde::de::Error::custom(format!(
            "{s:?}: use a whole number or \"off\""
        ))),
    }
}
