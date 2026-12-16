//! Common inputs for the backup and restore-gate drills.
use std::path::Path;

use hgl_ai_bus::Bus;
use hgl_ai_config::ForgeInstall;
use hgl_ai_install::forge::{product_cmd, render};
use hgl_ai_install::{RealSystem, System, nats};
use hgl_ai_test_hub::{HubOptions, TestHub};

pub fn start_nats_hub(root: &Path, conf_path: &Path, store_dir: &Path) -> TestHub {
    std::fs::create_dir_all(store_dir).unwrap();
    let _ = std::fs::remove_file(nats::pid_path(store_dir));
    let conf = nats::render_conf("127.0.0.1", 0, store_dir, &nats::Auth::Token("drilltok"));
    HubOptions::conf(conf)
        .dir(root)
        .conf_path(conf_path)
        .start()
}

pub fn restart_nats_hub(hub: &mut TestHub, store_dir: &Path) {
    let _ = std::fs::remove_file(nats::pid_path(store_dir));
    hub.start_same_port();
}

pub async fn connect_bus(port: u16) -> Bus {
    // TestHub has already read the server's INFO line on this port.
    Bus::connect_url(&format!("nats://127.0.0.1:{port}"), Some("drilltok".into()))
        .await
        .unwrap()
}

pub fn initialize_forge(sys: &RealSystem, f: &ForgeInstall, data: &Path) -> (String, String) {
    let s = f.server.as_ref().unwrap();
    for d in ["data", "repos", "tokens", "custom/conf", "log", "backup"] {
        std::fs::create_dir_all(data.join(d)).unwrap();
    }
    let secret = |kind: &str| {
        let out = sys
            .run(&product_cmd(f, s, &["generate", "secret", kind]))
            .unwrap();
        assert!(out.ok(), "generate secret {kind}: {}", out.detail());
        out.stdout.trim().to_string()
    };
    let secrets = render::Secrets {
        secret_key: secret("SECRET_KEY"),
        internal_token: secret("INTERNAL_TOKEN"),
        jwt_secret: secret("JWT_SECRET"),
        lfs_jwt_secret: secret("LFS_JWT_SECRET"),
    };
    let ini = render::app_ini(f, s, &secrets).unwrap();
    let ini_path = render::ini_path(s);
    std::fs::write(&ini_path, &ini).unwrap();
    assert!(sys.run(&product_cmd(f, s, &["migrate"])).unwrap().ok());
    assert!(
        sys.run(&product_cmd(
            f,
            s,
            &[
                "admin",
                "user",
                "create",
                "--admin",
                "--username",
                "fleet",
                "--email",
                "fleet@users.invalid",
                "--random-password",
                "--must-change-password=false",
            ],
        ))
        .unwrap()
        .ok()
    );
    let admin = sys
        .run(&product_cmd(
            f,
            s,
            &[
                "admin",
                "user",
                "generate-access-token",
                "--username",
                "fleet",
                "--token-name",
                "admin",
                "--scopes",
                "all",
                "--raw",
            ],
        ))
        .unwrap()
        .stdout
        .trim()
        .to_string();
    (ini_path, admin)
}
