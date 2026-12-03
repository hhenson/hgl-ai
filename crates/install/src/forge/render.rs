//! The forge's `app.ini` and its service unit, rendered from `[forge]`. Secrets are
//! passed in, never derived and never part of the configuration the repository tracks.

use std::path::Path;

use hgl_ai_config::{ForgeDatabase, ForgeInstall, ForgeServer};

/// The four secrets of a running forge, generated once on the host.
#[derive(Clone, PartialEq, Eq)]
pub struct Secrets {
    pub secret_key: String,
    pub internal_token: String,
    pub jwt_secret: String,
    pub lfs_jwt_secret: String,
}

impl std::fmt::Debug for Secrets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secrets(..)")
    }
}

/// The keys of `app.ini` that hold [`Secrets`].
pub const SECRET_KEYS: [&str; 4] = [
    "SECRET_KEY",
    "INTERNAL_TOKEN",
    "JWT_SECRET",
    "LFS_JWT_SECRET",
];

impl Secrets {
    /// Read the secrets out of an existing `app.ini`, so a second install keeps them.
    pub fn from_ini(text: &str) -> Option<Secrets> {
        let get = |key: &str| {
            text.lines().find_map(|l| {
                let (k, v) = l.split_once('=')?;
                (k.trim() == key && !v.trim().is_empty()).then(|| v.trim().to_string())
            })
        };
        Some(Secrets {
            secret_key: get("SECRET_KEY")?,
            internal_token: get("INTERNAL_TOKEN")?,
            jwt_secret: get("JWT_SECRET")?,
            lfs_jwt_secret: get("LFS_JWT_SECRET")?,
        })
    }
}

/// `host` and `port` of `listen`.
pub fn split_listen(listen: &str) -> Option<(&str, u16)> {
    let (host, port) = listen.rsplit_once(':')?;
    Some((host.trim_matches(['[', ']']), port.parse().ok()?))
}

/// `<data_dir>/custom/conf/app.ini`.
pub fn ini_path(s: &ForgeServer) -> String {
    format!("{}/custom/conf/app.ini", s.data_dir.trim_end_matches('/'))
}

/// Where the hub-resident tokens are written, one file per user.
pub fn tokens_dir(s: &ForgeServer) -> String {
    format!("{}/tokens", s.data_dir.trim_end_matches('/'))
}

/// `app.ini`. The service answers only to signed-in users, takes no registrations, sends
/// no mail, runs no workflows, and has no quota: nothing limits a fleet user's API use
/// (FORGE-4). Git goes over HTTP with a token; there is no SSH server.
pub fn app_ini(f: &ForgeInstall, s: &ForgeServer, secrets: &Secrets) -> Option<String> {
    let (host, port) = split_listen(&s.listen)?;
    let data = s.data_dir.trim_end_matches('/');
    let db = match s.database {
        ForgeDatabase::Sqlite3 => format!(
            "DB_TYPE = sqlite3\nPATH = {data}/data/forge.db\n\
             SQLITE_JOURNAL_MODE = WAL\nSQLITE_TIMEOUT = 30000\n"
        ),
        // The connection settings of another database are the owner's to add.
        ForgeDatabase::Postgres => "DB_TYPE = postgres\n".to_string(),
    };
    Some(format!(
        "; Written by `hgl-ai forge install`; the next run rewrites everything but the secrets.\n\
         APP_NAME = {product}\n\
         RUN_USER = {user}\n\
         RUN_MODE = prod\n\
         WORK_PATH = {data}\n\
         \n\
         [server]\n\
         PROTOCOL = http\n\
         HTTP_ADDR = {host}\n\
         HTTP_PORT = {port}\n\
         ROOT_URL = {url}/\n\
         DISABLE_SSH = true\n\
         OFFLINE_MODE = true\n\
         LFS_START_SERVER = false\n\
         LFS_JWT_SECRET = {lfs_jwt_secret}\n\
         APP_DATA_PATH = {data}/data\n\
         \n\
         [database]\n\
         {db}\
         \n\
         [repository]\n\
         ROOT = {data}/repos\n\
         DEFAULT_BRANCH = {branch}\n\
         \n\
         [security]\n\
         INSTALL_LOCK = true\n\
         SECRET_KEY = {secret_key}\n\
         INTERNAL_TOKEN = {internal_token}\n\
         \n\
         [oauth2]\n\
         JWT_SECRET = {jwt_secret}\n\
         \n\
         [service]\n\
         DISABLE_REGISTRATION = true\n\
         REQUIRE_SIGNIN_VIEW = true\n\
         ENABLE_NOTIFY_MAIL = false\n\
         DEFAULT_KEEP_EMAIL_PRIVATE = true\n\
         \n\
         [mailer]\n\
         ENABLED = false\n\
         \n\
         [actions]\n\
         ENABLED = false\n\
         \n\
         [quota]\n\
         ENABLED = false\n\
         \n\
         [picture]\n\
         DISABLE_GRAVATAR = true\n\
         \n\
         [session]\n\
         PROVIDER = file\n\
         \n\
         [log]\n\
         MODE = console\n\
         LEVEL = info\n",
        product = f.product,
        user = s.run_user,
        url = f.service_url().trim_end_matches('/'),
        branch = f.main_branch,
        secret_key = secrets.secret_key,
        internal_token = secrets.internal_token,
        jwt_secret = secrets.jwt_secret,
        lfs_jwt_secret = secrets.lfs_jwt_secret,
    ))
}

/// The unit's file name: `<product>.service`.
pub fn unit_name(f: &ForgeInstall) -> String {
    format!("{}.service", f.product)
}

/// The systemd unit that runs the forge as `run_user` from `app.ini`, hardened for a
/// service that needs only its own directory.
pub fn systemd_unit(f: &ForgeInstall, s: &ForgeServer, also_writable: &[String]) -> String {
    let data = s.data_dir.trim_end_matches('/');
    let user = &s.run_user;
    let writable = std::iter::once(data.to_string())
        .chain(also_writable.iter().cloned())
        .collect::<Vec<_>>()
        .join(" ");
    format!(
        "[Unit]\n\
         Description={product} (the fleet's forge)\n\
         After=network-online.target\n\
         Wants=network-online.target\n\
         \n\
         [Service]\n\
         Type=simple\n\
         User={user}\n\
         Group={user}\n\
         WorkingDirectory={data}\n\
         Environment=\"HOME={data}\"\n\
         Environment=\"USER={user}\"\n\
         Environment=\"FORGEJO_WORK_DIR={data}\"\n\
         ExecStart={binary} web --config {ini}\n\
         Restart=always\n\
         RestartSec=2\n\
         UMask=0027\n\
         NoNewPrivileges=true\n\
         PrivateTmp=true\n\
         ProtectSystem=strict\n\
         ProtectHome=true\n\
         ReadWritePaths={writable}\n\
         \n\
         [Install]\n\
         WantedBy=multi-user.target\n",
        product = f.product,
        binary = f.binary,
        ini = ini_path(s),
    )
}

/// The path of the unit file.
pub fn unit_path(f: &ForgeInstall, s: &ForgeServer) -> std::path::PathBuf {
    Path::new(&s.unit_dir).join(unit_name(f))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn forge() -> ForgeInstall {
        toml::from_str(
            r#"
product = "forgejo"
lts_line = "15"
version = "15.0.12"
url = "https://forge.example/forge/"
owner = "fleet"
repos = ["one"]
binary = "/usr/local/bin/forgejo"
[server]
listen = "127.0.0.1:3000"
run_user = "forgejo"
data_dir = "/var/lib/forgejo/"
download_base = "https://dl.example/dl"
releases_url = "https://dl.example/releases"
admin_token_file = "/var/lib/forgejo/admin.token"
"#,
        )
        .unwrap()
    }

    fn secrets() -> Secrets {
        Secrets {
            secret_key: "sk".into(),
            internal_token: "it".into(),
            jwt_secret: "jw".into(),
            lfs_jwt_secret: "lf".into(),
        }
    }

    #[test]
    fn the_ini_is_closed_to_the_public_and_unlimited() {
        let f = forge();
        let ini = app_ini(&f, f.server.as_ref().unwrap(), &secrets()).unwrap();
        for want in [
            "HTTP_ADDR = 127.0.0.1",
            "HTTP_PORT = 3000",
            "ROOT_URL = https://forge.example/forge/",
            "INSTALL_LOCK = true",
            "DISABLE_REGISTRATION = true",
            "REQUIRE_SIGNIN_VIEW = true",
            "DISABLE_SSH = true",
            "[quota]\nENABLED = false",
            "[actions]\nENABLED = false",
            "SQLITE_JOURNAL_MODE = WAL",
            "PATH = /var/lib/forgejo/data/forge.db",
            "WORK_PATH = /var/lib/forgejo",
        ] {
            assert!(ini.contains(want), "{want}\n{ini}");
        }
    }

    #[test]
    fn the_service_is_told_its_public_address_not_the_one_this_host_connects_to() {
        let mut f = forge();
        // A profile's web base is the public address; `url` is where this host connects.
        f.url = "http://127.0.0.1:3000".into();
        f.public_url = "https://web.example/forge".into();
        f.api_base = "https://api.example/v1".into();
        let ini = app_ini(&f, f.server.as_ref().unwrap(), &secrets()).unwrap();
        assert!(
            ini.contains("ROOT_URL = https://web.example/forge/"),
            "{ini}"
        );
        assert!(!ini.contains("127.0.0.1:3000/"), "{ini}");
    }

    #[test]
    fn a_second_install_keeps_the_secrets_it_finds() {
        let f = forge();
        let ini = app_ini(&f, f.server.as_ref().unwrap(), &secrets()).unwrap();
        assert_eq!(Secrets::from_ini(&ini), Some(secrets()));
        assert_eq!(Secrets::from_ini("SECRET_KEY = x\n"), None);
        assert!(!format!("{:?}", secrets()).contains("sk"));
    }

    #[test]
    fn the_unit_runs_the_binary_as_its_user_from_its_ini() {
        let f = forge();
        let unit = systemd_unit(&f, f.server.as_ref().unwrap(), &["/srv/db".to_string()]);
        assert!(unit.contains("User=forgejo\n"));
        assert!(unit.contains(
            "ExecStart=/usr/local/bin/forgejo web --config /var/lib/forgejo/custom/conf/app.ini\n"
        ));
        assert!(unit.contains("ReadWritePaths=/var/lib/forgejo /srv/db\n"));
        assert_eq!(unit_name(&f), "forgejo.service");
    }

    #[test]
    fn listen_addresses_split() {
        assert_eq!(split_listen("127.0.0.1:3000"), Some(("127.0.0.1", 3000)));
        assert_eq!(split_listen("[::1]:3000"), Some(("::1", 3000)));
        assert_eq!(split_listen("host"), None);
        assert_eq!(split_listen("host:x"), None);
    }
}
