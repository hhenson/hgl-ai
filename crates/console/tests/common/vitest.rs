/// Create a writable scratch directory under `$TMPDIR` with a wrapper Vitest config so
/// Vite's bundled config (`.vite-temp`), `cacheDir`, `fsModuleCachePath`, and
/// `attachmentsDir` all stay out of a read-only `crates/console/web` checkout (hgl-ai#669).
pub fn prepare_vitest_scratch(
    web: &std::path::Path,
) -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
    let scratch = tempfile::tempdir().unwrap();
    let scratch_dir =
        std::fs::canonicalize(scratch.path()).unwrap_or_else(|_| scratch.path().to_path_buf());
    // Stop Vite's findNearestNodeModules(dirname(config)) inside writable scratch.
    std::fs::create_dir_all(scratch_dir.join("node_modules")).unwrap();
    let config_path = scratch_dir.join("vitest.config.mjs");
    let base_config = serde_json::to_string(&web.join("vite.config.ts")).unwrap();
    let root_dir = serde_json::to_string(web).unwrap();
    let cache_dir = serde_json::to_string(&scratch_dir.join("vite-cache")).unwrap();
    let fs_module_cache = serde_json::to_string(&scratch_dir.join("vitest-cache")).unwrap();
    let attachments_dir = serde_json::to_string(&scratch_dir.join("attachments")).unwrap();
    let config_source = format!(
        "import base from {base_config};\n\
         export default async (env) => {{\n\
           const resolved = typeof base === \"function\" ? await base(env) : base;\n\
           return {{\n\
             ...resolved,\n\
             root: {root_dir},\n\
             cacheDir: {cache_dir},\n\
             test: {{\n\
               ...resolved.test,\n\
               fsModuleCachePath: {fs_module_cache},\n\
               attachmentsDir: {attachments_dir},\n\
             }},\n\
           }};\n\
         }};\n"
    );
    std::fs::write(&config_path, config_source).unwrap();
    (scratch, scratch_dir, config_path)
}
