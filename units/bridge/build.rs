fn main() {
    const FILE: &str = "../../rust-toolchain.toml";
    println!("cargo:rerun-if-changed={FILE}");
    let text = std::fs::read_to_string(FILE).unwrap();
    let series = text
        .lines()
        .find_map(|line| line.strip_prefix("channel = \"")?.strip_suffix('"'))
        .expect("rust-toolchain.toml must name a channel");
    assert!(
        series.split('.').all(|part| part.parse::<u32>().is_ok()),
        "rust-toolchain.toml: the channel is no version"
    );
    println!("cargo:rustc-env=HGL_AI_RUST_SERIES={series}");
}
