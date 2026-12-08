use std::{fs, path::Path};

fn main() {
    let lock = Path::new("../../containers/versions.toml");
    println!("cargo:rerun-if-changed={}", lock.display());
    let text = fs::read_to_string(lock).expect("read bundled artifact lock");
    let manifest: toml::Table = toml::from_str(&text).expect("parse bundled artifact lock");
    let profile = manifest["artifact_sources"]
        .as_str()
        .expect("artifact_sources path");
    let profile = lock.with_file_name(profile);
    println!("cargo:rerun-if-changed={}", profile.display());
    // Copy the selected profile into the build output so the installed binary
    // can use its release's inputs without a source checkout.
    fs::copy(
        profile,
        Path::new(&std::env::var_os("OUT_DIR").unwrap()).join("artifact-sources.toml"),
    )
    .expect("bundle artifact source profile");
}
