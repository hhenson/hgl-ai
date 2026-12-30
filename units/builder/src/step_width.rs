const VARIABLES: [&str; 3] = [
    "CARGO_BUILD_JOBS",
    "RUST_TEST_THREADS",
    "CMAKE_BUILD_PARALLEL_LEVEL",
];

pub(crate) fn bound_windows_jobs(max: usize, env: &mut Vec<(String, String)>) {
    // Windows environment names are case-insensitive.
    for (key, _) in &mut *env {
        for name in VARIABLES {
            if key.eq_ignore_ascii_case(name) {
                *key = name.into();
            }
        }
    }
    bound_jobs(max, env);
}

/// Return the CMake limit exported to native build scripts.
pub(crate) fn bound_jobs(max: usize, env: &mut Vec<(String, String)>) -> usize {
    // The processor grant sets Cargo and the test runner. A narrower
    // CMake limit for native build scripts is reported separately.
    let [cargo, tests, name] = VARIABLES;
    env.retain(|(key, _)| key != cargo && key != tests);
    env.push((cargo.into(), max.to_string()));
    env.push((tests.into(), max.to_string()));
    let jobs = env
        .iter()
        .rev()
        .find(|(k, _)| k == name)
        .and_then(|(_, v)| v.parse::<usize>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(max)
        .min(max);
    env.retain(|(k, _)| k != name);
    env.push((name.into(), jobs.to_string()));
    jobs
}
