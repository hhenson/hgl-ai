//! What the unit's tests share.

use super::auth;
use std::path::Path;

/// The `config.toml` of a login in a file.
pub const CONFIG: &str = "[providers.\"managed:kimi-code\".oauth]\nstorage = \"file\"\n\
                          key = \"oauth/kimi-code\"\n";

/// A native login in `home` that does not end.
pub fn sign_in_native(home: &Path) {
    use std::os::unix::fs::PermissionsExt as _;
    let kimi = home.join(auth::NATIVE);
    let credentials = kimi.join(auth::CREDENTIALS_DIR);
    hgl_ai_kit::adaptor::login::private_dir(&credentials).unwrap();
    for (file, text) in [
        (kimi.join(auth::CONFIG_FILE), CONFIG),
        (
            credentials.join("kimi-code.json"),
            r#"{"access_token":"fixture"}"#,
        ),
    ] {
        std::fs::write(&file, text).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
}
