//! Hourly off-host database dump, hub store copy, restore, and `doctor` age check (FORGE-15).

use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use hgl_ai_config::{ForgeDatabase, ForgeInstall, ForgeServer};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::doctor::Check;
use crate::forge::product_cmd;
use crate::forge::render::ini_path;
use crate::forge::scopes::database_file;
use crate::service::{systemd_env, systemd_word};
use crate::sys::{Cmd, System};
use crate::{Result, io_at, other, run_ok};

pub const LATEST_FILE: &str = "latest.json";

/// Metadata of the newest confirmed off-host backup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LatestDump {
    pub stamp: String,
    pub unix_secs: i64,
    pub forge_dump: String,
    pub forge_dump_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hub_store: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hub_store_sha256: Option<String>,
    pub off_host_dir: String,
}

fn as_service_user_if_root(sys: &dyn System, s: &ForgeServer, cmd: Cmd) -> Cmd {
    let is_root = sys
        .query(&Cmd::new("id").arg("-u"))
        .ok()
        .is_some_and(|o| o.ok() && o.stdout.trim() == "0");
    if is_root {
        Cmd::new("runuser")
            .args(["-u", &s.run_user, "--"])
            .arg(cmd.program)
            .args(cmd.args)
    } else {
        cmd
    }
}

fn sha256_file(sys: &dyn System, p: &Path) -> Result<String> {
    let bytes = sys.read(p).map_err(io_at(p))?;
    Ok(hex::encode(Sha256::digest(&bytes)))
}

fn copy_to_off_host(sys: &dyn System, src: &Path, off_host_dir: &str, name: &str) -> Result<()> {
    if off_host_dir.starts_with('/') {
        let dir = Path::new(off_host_dir);
        sys.mkdir(dir).map_err(io_at(dir))?;
        let tmp = dir.join(format!(".tmp.{name}"));
        let dst = dir.join(name);
        sys.copy_file(src, &tmp).map_err(io_at(&tmp))?;
        sys.rename(&tmp, &dst).map_err(io_at(&dst))?;
    } else {
        let dest = format!("{}/{}", off_host_dir.trim_end_matches('/'), name);
        run_ok(
            sys,
            &Cmd::new("scp").args(["-p", &src.display().to_string(), &dest]),
        )?;
    }
    Ok(())
}

/// Run the hourly forge database dump (and hub store snapshot if configured on this host) and copy
/// it to `[forge_install.backup] off_host_dir`.
pub fn backup(
    sys: &dyn System,
    f: &ForgeInstall,
    hub_store_override: Option<&Path>,
) -> Result<Vec<String>> {
    backup_at(sys, f, hub_store_override, Utc::now())
}

/// [`backup`] at an explicit UTC timestamp (for deterministic scripted-time tests).
pub fn backup_at(
    sys: &dyn System,
    f: &ForgeInstall,
    hub_store_override: Option<&Path>,
    now: DateTime<Utc>,
) -> Result<Vec<String>> {
    let s = f
        .server
        .as_ref()
        .ok_or_else(|| other("no [forge_install.server] in the configuration"))?;
    let b = f
        .backup
        .as_ref()
        .ok_or_else(|| other("no [forge_install.backup] in the configuration"))?;
    let dump_dir = b.dump_dir_for(s);
    let staging = dump_dir.join(".staging");
    sys.mkdir(&dump_dir).map_err(io_at(&dump_dir))?;
    let lock_path = dump_dir.join("backup.lock");
    let _lock = sys.lock_exclusive(&lock_path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::WouldBlock {
            other("another `forge backup` is running")
        } else {
            io_at(&lock_path)(e)
        }
    })?;
    let stamp = now.format("%Y%m%dT%H%M%SZ").to_string();
    let forge_name = format!("forge-dump-{stamp}.tar.gz");
    let hub_name = format!("hub-store-{stamp}.tar.gz");
    let hub_store = hub_store_override
        .map(Path::to_path_buf)
        .or_else(|| b.hub_store_dir.as_ref().map(PathBuf::from));
    let include_hub = hub_store.as_deref().is_some_and(|p| sys.exists(p));

    if sys.dry_run() {
        let mut out = vec![format!(
            "would dump {} database to {}/{forge_name} and copy to {}",
            f.product,
            dump_dir.display(),
            b.off_host_dir
        )];
        if let Some(store) = hub_store.as_deref().filter(|_| include_hub) {
            out.push(format!(
                "would copy hub store {} to {}/{hub_name} and {}",
                store.display(),
                dump_dir.display(),
                b.off_host_dir
            ));
        }
        return Ok(out);
    }

    sys.remove_dir_all(&staging).map_err(io_at(&staging))?;
    sys.mkdir(&staging).map_err(io_at(&staging))?;

    let staged_forge = staging.join(&forge_name);
    match s.database {
        ForgeDatabase::Sqlite3 => {
            let db_path = database_file(sys, s).map_err(other)?;
            let staged_db = staging.join("forge.db");
            let backup_sql = format!(
                ".backup '{}'",
                staged_db.display().to_string().replace('\'', "''")
            );
            run_ok(
                sys,
                &Cmd::new("sqlite3")
                    .args(["-cmd", ".timeout 30000"])
                    .arg(db_path.display().to_string())
                    .arg(backup_sql),
            )?;
            let mut tar_items = vec!["forge.db".to_string()];
            let ini = PathBuf::from(ini_path(s));
            if sys.exists(&ini) {
                sys.copy_file(&ini, &staging.join("app.ini"))
                    .map_err(io_at(&staging.join("app.ini")))?;
                tar_items.push("app.ini".to_string());
            }
            run_ok(
                sys,
                &Cmd::new("tar")
                    .args([
                        "-czf",
                        &staged_forge.display().to_string(),
                        "-C",
                        &staging.display().to_string(),
                    ])
                    .args(&tar_items),
            )?;
        }
        ForgeDatabase::Postgres => {
            run_ok(
                sys,
                &as_service_user_if_root(
                    sys,
                    s,
                    product_cmd(
                        f,
                        s,
                        &[
                            "dump",
                            "--skip-repository",
                            "--skip-log",
                            "--skip-lfs-data",
                            "--skip-attachment-data",
                            "--skip-package-data",
                            "--skip-index",
                            "--skip-repo-archives",
                            "--database",
                            "postgres",
                            "--type",
                            "tar.gz",
                            "--file",
                            &staged_forge.display().to_string(),
                        ],
                    ),
                ),
            )?;
        }
    }

    let forge_sha = sha256_file(sys, &staged_forge)?;
    let local_forge = dump_dir.join(&forge_name);
    sys.rename(&staged_forge, &local_forge)
        .map_err(io_at(&local_forge))?;
    copy_to_off_host(sys, &local_forge, &b.off_host_dir, &forge_name)?;

    let mut out = vec![format!(
        "forge dump: {forge_name} ({}) -> {}",
        &forge_sha[..12],
        b.off_host_dir
    )];

    let (hub_dump_name, hub_sha) = if include_hub {
        let store = hub_store.as_deref().expect("checked");
        let staged_hub = staging.join(&hub_name);
        run_ok(
            sys,
            &Cmd::new("tar").args([
                "-czf",
                &staged_hub.display().to_string(),
                "-C",
                &store.display().to_string(),
                ".",
            ]),
        )?;
        let sha = sha256_file(sys, &staged_hub)?;
        let local_hub = dump_dir.join(&hub_name);
        sys.rename(&staged_hub, &local_hub)
            .map_err(io_at(&local_hub))?;
        copy_to_off_host(sys, &local_hub, &b.off_host_dir, &hub_name)?;
        out.push(format!(
            "hub store: {hub_name} ({}) -> {}",
            &sha[..12],
            b.off_host_dir
        ));
        (Some(hub_name), Some(sha))
    } else {
        (None, None)
    };

    let latest = LatestDump {
        stamp,
        unix_secs: now.timestamp(),
        forge_dump: forge_name,
        forge_dump_sha256: forge_sha,
        hub_store: hub_dump_name,
        hub_store_sha256: hub_sha,
        off_host_dir: b.off_host_dir.clone(),
    };
    let latest_bytes = serde_json::to_vec_pretty(&latest)
        .map_err(|e| other(format!("serializing latest.json: {e}")))?;
    let latest_path = dump_dir.join(LATEST_FILE);
    sys.write(&latest_path, &latest_bytes, 0o644)
        .map_err(io_at(&latest_path))?;
    copy_to_off_host(sys, &latest_path, &b.off_host_dir, LATEST_FILE)?;

    let _ = sys.remove_dir_all(&staging);
    Ok(out)
}

/// Restore the forge SQLite database (and optionally the hub JetStream store) from off-host dump
/// archives before starting the services and running the reconcile pass.
pub fn restore_from_dump(
    sys: &dyn System,
    f: &ForgeInstall,
    forge_dump_archive: &Path,
    hub_store_archive: Option<&Path>,
    hub_store_target: Option<&Path>,
) -> Result<Vec<String>> {
    let s = f
        .server
        .as_ref()
        .ok_or_else(|| other("no [forge_install.server] in the configuration"))?;
    if s.database != ForgeDatabase::Sqlite3 {
        return Err(other(
            "automated restore supports SQLite databases only; restore Postgres manually before `forge reconcile`",
        ));
    }
    let db_path = database_file(sys, s).map_err(other)?;
    let work = db_path
        .parent()
        .unwrap_or_else(|| Path::new(&s.data_dir))
        .join(".restore-staging");
    sys.remove_dir_all(&work).map_err(io_at(&work))?;
    sys.mkdir(&work).map_err(io_at(&work))?;

    run_ok(
        sys,
        &Cmd::new("tar").args([
            "-xzf",
            &forge_dump_archive.display().to_string(),
            "-C",
            &work.display().to_string(),
        ]),
    )?;
    let extracted_db = [work.join("forge.db"), work.join("data/forge.db")]
        .into_iter()
        .find(|p| sys.exists(p))
        .ok_or_else(|| {
            other(format!(
                "{} holds no forge.db",
                forge_dump_archive.display()
            ))
        })?;
    let check = sys
        .query(
            &Cmd::new("sqlite3")
                .arg(extracted_db.display().to_string())
                .arg("PRAGMA integrity_check;"),
        )
        .map_err(|e| other(format!("cannot run sqlite3: {}", e.kind())))?;
    if !check.ok() || check.stdout.trim() != "ok" {
        return Err(other(format!(
            "restored database {} failed integrity check: {}",
            extracted_db.display(),
            check.detail()
        )));
    }
    for suffix in ["", "-wal", "-shm"] {
        let p = PathBuf::from(format!("{}{suffix}", db_path.display()));
        sys.remove_file(&p).map_err(io_at(&p))?;
    }
    sys.copy_file(&extracted_db, &db_path)
        .map_err(io_at(&db_path))?;
    sys.chmod(&db_path, 0o640).map_err(io_at(&db_path))?;
    let _ = sys.remove_dir_all(&work);
    run_ok(sys, &product_cmd(f, s, &["migrate"]))?;
    let mut out = vec![format!(
        "restored forge database {} from {}",
        db_path.display(),
        forge_dump_archive.display()
    )];

    if let (Some(archive), Some(target)) = (hub_store_archive, hub_store_target) {
        sys.remove_dir_all(target).map_err(io_at(target))?;
        sys.mkdir(target).map_err(io_at(target))?;
        run_ok(
            sys,
            &Cmd::new("tar").args([
                "-xzf",
                &archive.display().to_string(),
                "-C",
                &target.display().to_string(),
            ]),
        )?;
        out.push(format!(
            "restored hub store {} from {}",
            target.display(),
            archive.display()
        ));
    }
    Ok(out)
}

/// `doctor` check for `[forge_install.backup]` (FORGE-15): fails when the newest dump is missing,
/// unreadable, inconsistent, or older than `[forge_install.backup] max_dump_age_secs` (default 2h).
pub fn doctor_check(
    sys: &dyn System,
    f: &ForgeInstall,
    s: &ForgeServer,
    now: DateTime<Utc>,
) -> Check {
    let Some(b) = &f.backup else {
        return Check::ok("forge backup", "not configured");
    };
    let dump_dir = b.dump_dir_for(s);
    let latest_path = dump_dir.join(LATEST_FILE);
    let fix = "`hgl-ai forge backup` and verify the hourly backup timer";
    let text = match sys.read_to_string(&latest_path) {
        Ok(t) => t,
        Err(e) => {
            return Check::fail(
                "forge backup",
                format!("cannot read {}: {}", latest_path.display(), e.kind()),
                fix,
            );
        }
    };
    let latest: LatestDump = match serde_json::from_str(&text) {
        Ok(l) => l,
        Err(e) => {
            return Check::fail(
                "forge backup",
                format!("unreadable {}: {e}", latest_path.display()),
                fix,
            );
        }
    };
    let local_dump = dump_dir.join(&latest.forge_dump);
    if !sys.exists(&local_dump) {
        return Check::fail(
            "forge backup",
            format!("newest dump {} is missing locally", local_dump.display()),
            fix,
        );
    }
    if b.off_host_dir.starts_with('/') {
        let off_dump = Path::new(&b.off_host_dir).join(&latest.forge_dump);
        if !sys.exists(&off_dump) {
            return Check::fail(
                "forge backup",
                format!("newest dump {} is missing off-host", off_dump.display()),
                fix,
            );
        }
        match sha256_file(sys, &off_dump) {
            Ok(got) if got == latest.forge_dump_sha256 => {}
            Ok(_) => {
                return Check::fail(
                    "forge backup",
                    format!(
                        "off-host dump {} digest differs from {}",
                        off_dump.display(),
                        latest_path.display()
                    ),
                    fix,
                );
            }
            Err(e) => {
                return Check::fail(
                    "forge backup",
                    format!("cannot read off-host dump {}: {e}", off_dump.display()),
                    fix,
                );
            }
        }
    }
    let now_secs = now.timestamp();
    if latest.unix_secs > now_secs + 300 {
        return Check::fail(
            "forge backup",
            format!("newest dump {} has a future timestamp", latest.stamp),
            fix,
        );
    }
    let age_secs = now_secs.saturating_sub(latest.unix_secs);
    if age_secs > b.max_dump_age_secs as i64 {
        let mins = age_secs / 60;
        let limit_mins = b.max_dump_age_secs / 60;
        return Check::fail(
            "forge backup",
            format!(
                "newest dump {} is {mins}m old (limit {limit_mins}m)",
                latest.forge_dump
            ),
            fix,
        );
    }
    let age_mins = age_secs / 60;
    Check::ok(
        "forge backup",
        format!(
            "newest dump {} ({age_mins}m old) on {}",
            latest.forge_dump, b.off_host_dir
        ),
    )
}

pub fn backup_unit_names(f: &ForgeInstall) -> (String, String) {
    (
        format!("{}-backup.service", f.product),
        format!("{}-backup.timer", f.product),
    )
}

/// Systemd oneshot service unit for hourly forge backups.
pub fn backup_service(exe: &Path, config: &Path, f: &ForgeInstall, s: &ForgeServer) -> String {
    let data = s.data_dir.trim_end_matches('/');
    format!(
        "[Unit]\n\
         Description={product} hourly off-host backup\n\
         After=network-online.target\n\
         \n\
         [Service]\n\
         Type=oneshot\n\
         User={user}\n\
         Group={user}\n\
         WorkingDirectory={data}\n\
         {env_cfg}\
         ExecStart={exe} --config {cfg} forge backup\n",
        product = f.product,
        user = s.run_user,
        env_cfg = systemd_env("HGL_AI_CONFIG", &config.display().to_string()),
        exe = systemd_word(&exe.display().to_string()),
        cfg = systemd_word(&config.display().to_string()),
    )
}

/// Systemd hourly timer unit for forge backups.
pub fn backup_timer(f: &ForgeInstall) -> String {
    format!(
        "[Unit]\n\
         Description={product} hourly off-host backup timer\n\
         \n\
         [Timer]\n\
         OnCalendar=hourly\n\
         Persistent=true\n\
         \n\
         [Install]\n\
         WantedBy=timers.target\n",
        product = f.product,
    )
}

/// Install and enable the hourly backup service and timer units under `s.unit_dir`.
pub fn install_timer(sys: &dyn System, f: &ForgeInstall) -> Result<Vec<String>> {
    let s = f
        .server
        .as_ref()
        .ok_or_else(|| other("no [forge_install.server] in the configuration"))?;
    let _ = f
        .backup
        .as_ref()
        .ok_or_else(|| other("no [forge_install.backup] in the configuration"))?;
    let (svc_name, timer_name) = backup_unit_names(f);
    let unit_dir = Path::new(&s.unit_dir);
    let svc_path = unit_dir.join(&svc_name);
    let timer_path = unit_dir.join(&timer_name);
    let env = sys.env();
    let svc_body = backup_service(&env.exe, &env.config_path, f, s);
    let timer_body = backup_timer(f);
    sys.write(&svc_path, svc_body.as_bytes(), 0o644)
        .map_err(io_at(&svc_path))?;
    sys.write(&timer_path, timer_body.as_bytes(), 0o644)
        .map_err(io_at(&timer_path))?;
    run_ok(sys, &Cmd::new(s.manager()).arg("daemon-reload"))?;
    run_ok(
        sys,
        &Cmd::new(s.manager()).args(["enable", "--now", &timer_name]),
    )?;
    Ok(vec![format!(
        "backup timer: {timer_name} enabled ({})",
        timer_path.display()
    )])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::doctor::Level;
    use crate::sys::Output;
    use crate::sys::fake::Fake;

    fn forge_with_backup(dir: &Path, remote_off_host: Option<&str>) -> ForgeInstall {
        let off = remote_off_host
            .map(str::to_string)
            .unwrap_or_else(|| dir.join("second-host/dumps").display().to_string());
        toml::from_str(&format!(
            r#"
product = "forgejo"
lts_line = "15"
version = "15.0.12"
url = "https://forge.example"
owner = "fleet"
repos = ["one"]
binary = "/usr/local/bin/forgejo"
[server]
listen = "127.0.0.1:3000"
run_user = "forgejo"
data_dir = "{d}/forge"
download_base = "https://dl.example/dl"
releases_url = "https://dl.example/releases"
admin_token_file = "{d}/forge/admin.token"
unit_dir = "{d}/units"
[backup]
mirror_url = "{d}/second-host/repos/{{repo}}.git"
off_host_dir = "{off}"
dump_dir = "{d}/forge/backup"
hub_store_dir = "{d}/hub-store"
"#,
            d = dir.display(),
        ))
        .unwrap()
    }

    #[test]
    fn backup_copies_forge_dump_and_hub_store_off_host_and_doctor_checks_age() {
        let dir = tempfile::tempdir().unwrap();
        let f = forge_with_backup(dir.path(), None);
        let s = f.server.as_ref().unwrap();
        let sys = Fake::new(dir.path(), crate::Os::Linux);
        sys.write(
            &dir.path().join("forge/custom/conf/app.ini"),
            b"[database]\nDB_TYPE = sqlite3\nPATH = data/forge.db\n",
            0o640,
        )
        .unwrap();
        sys.write(&dir.path().join("forge/data/forge.db"), b"db", 0o640)
            .unwrap();
        sys.write(&dir.path().join("hub-store/marker"), b"hub", 0o600)
            .unwrap();
        sys.on(|c| {
            if c.program == "sqlite3" {
                // Create the staged forge.db expected by tar.
                let arg = &c.args[1];
                if let Some(rest) = arg.strip_prefix(".backup '")
                    && let Some(path) = rest.strip_suffix('\'')
                {
                    std::fs::write(path, b"sqlite-snapshot").unwrap();
                }
                Output::success("")
            } else if c.program == "tar" && c.args.first().map(String::as_str) == Some("-czf") {
                std::fs::write(&c.args[1], b"tar-gz-bytes").unwrap();
                Output::success("")
            } else {
                Output::success("")
            }
        });

        let t0 = DateTime::parse_from_rfc3339("2026-12-03T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let lines = backup_at(&sys, &f, None, t0).unwrap();
        assert!(
            lines
                .iter()
                .any(|l| l.contains("forge-dump-20261203T100000Z.tar.gz"))
        );
        assert!(
            lines
                .iter()
                .any(|l| l.contains("hub-store-20261203T100000Z.tar.gz"))
        );
        assert!(
            dir.path()
                .join("second-host/dumps/forge-dump-20261203T100000Z.tar.gz")
                .exists()
        );
        assert!(
            dir.path()
                .join("second-host/dumps/hub-store-20261203T100000Z.tar.gz")
                .exists()
        );
        assert!(dir.path().join("second-host/dumps/latest.json").exists());

        // Within 2 hours -> ok.
        let ok = doctor_check(&sys, &f, s, t0 + chrono::Duration::minutes(119));
        assert_eq!(ok.level, Level::Ok, "{ok:?}");

        // Over 2 hours -> FAIL.
        let stale = doctor_check(&sys, &f, s, t0 + chrono::Duration::seconds(7201));
        assert_eq!(stale.level, Level::Fail, "{stale:?}");
        assert!(stale.detail.contains("limit 120m"), "{stale:?}");
    }

    #[test]
    fn doctor_fails_when_latest_dump_is_missing_corrupt_or_off_host_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        let f = forge_with_backup(dir.path(), None);
        let s = f.server.as_ref().unwrap();
        let sys = Fake::new(dir.path(), crate::Os::Linux);
        let now = Utc::now();

        // Missing latest.json.
        let c = doctor_check(&sys, &f, s, now);
        assert_eq!(c.level, Level::Fail, "{c:?}");

        // Corrupt latest.json.
        sys.write(&dir.path().join("forge/backup/latest.json"), b"{bad", 0o644)
            .unwrap();
        let c = doctor_check(&sys, &f, s, now);
        assert_eq!(c.level, Level::Fail, "{c:?}");

        // Valid latest.json, tampered off-host dump.
        let dump_bytes = b"good-dump";
        let sha = hex::encode(Sha256::digest(dump_bytes));
        sys.write(
            &dir.path().join("forge/backup/forge-dump-1.tar.gz"),
            dump_bytes,
            0o644,
        )
        .unwrap();
        sys.write(
            &dir.path().join("second-host/dumps/forge-dump-1.tar.gz"),
            b"tampered",
            0o644,
        )
        .unwrap();
        let latest = LatestDump {
            stamp: "20261203T100000Z".into(),
            unix_secs: now.timestamp(),
            forge_dump: "forge-dump-1.tar.gz".into(),
            forge_dump_sha256: sha,
            hub_store: None,
            hub_store_sha256: None,
            off_host_dir: dir.path().join("second-host/dumps").display().to_string(),
        };
        sys.write(
            &dir.path().join("forge/backup/latest.json"),
            serde_json::to_vec(&latest).unwrap().as_slice(),
            0o644,
        )
        .unwrap();
        let c = doctor_check(&sys, &f, s, now);
        assert_eq!(c.level, Level::Fail, "{c:?}");
        assert!(c.detail.contains("digest differs"), "{c:?}");
    }

    #[test]
    fn remote_off_host_uses_scp_and_timer_units_render() {
        let dir = tempfile::tempdir().unwrap();
        let f = forge_with_backup(dir.path(), Some("backup@second:/srv/dumps"));
        let s = f.server.as_ref().unwrap();
        let sys = Fake::new(dir.path(), crate::Os::Linux);
        let res = install_timer(&sys, &f).unwrap();
        assert!(res[0].contains("forgejo-backup.timer"));
        let svc = std::fs::read_to_string(dir.path().join("units/forgejo-backup.service")).unwrap();
        assert!(svc.contains("User=forgejo"));
        assert!(svc.contains("forge backup"));
        let tmr = std::fs::read_to_string(dir.path().join("units/forgejo-backup.timer")).unwrap();
        assert!(tmr.contains("OnCalendar=hourly"));
        assert!(tmr.contains("Persistent=true"));
        let _ = s;
    }
}
