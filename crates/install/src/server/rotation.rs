//! A release rotation spans registry replacement, a confirmed hub reload
//! and the publication of the credential and pin. Only user apply can resume it.
use super::*;

pub(super) fn require_finished(reg: &Registry) -> Result<()> {
    if let Some(r) = &reg.release_rotation {
        return Err(other(format!(
            "release rotation for {} is pending. Run `hgl-ai server user apply` before changing users",
            r.name
        )));
    }
    Ok(())
}

fn admin(sys: &dyn System, cfg: &Config) -> Result<hgl_ai_bus::Credential> {
    let path = users::cred_path(&sys.env().config_dir(), &format!("{}-admin", cfg.host));
    token::read_credential(sys, &path)?
        .filter(|c| c.role() == Some("admin"))
        .ok_or_else(|| other("release rotation needs the hub admin credential for its pin"))
}

// write_atomic syncs file contents. Order the directory entries as well, since
// the credential and registry directories can be on different filesystems.
pub(super) fn sync_dir(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    std::fs::File::open(dir)
        .and_then(|f| f.sync_all())
        .map_err(io_at(dir))?;
    Ok(())
}

pub(super) fn staged(credential: &Path) -> PathBuf {
    credential.with_extension("cred.next")
}

/// An interruption before the registry save leaves the original key in service
/// and at most an unused staged file, replaced on retry.
pub(super) fn begin(sys: &dyn System, cfg: &Config, reg: &mut Registry, name: &str) -> Result<()> {
    let Some(user) = reg.get(name).filter(|u| u.role == Role::ControllerBridge) else {
        return Ok(());
    };
    users::check_public_key(&user.nkey)?;
    if !sys.dry_run() {
        admin(sys, cfg)?;
    }
    reg.release_rotation = Some(users::ReleaseRotation {
        name: name.to_owned(),
        predecessor: user.nkey.clone(),
        through: None,
    });
    Ok(())
}

/// Called only after confirmation and under the same registry lock. Persist
/// the cutoff before publishing the pin so no retry extends its authority.
pub(super) async fn finish(
    sys: &dyn System,
    hub: &impl Hub,
    cfg: &Config,
    srv: &hgl_ai_config::Server,
    data_dir: &Path,
    reg: &mut Registry,
) -> Result<()> {
    let Some(rotation) = reg.release_rotation.as_mut() else {
        return Ok(());
    };
    let name = rotation.name.clone();
    let predecessor = rotation.predecessor.clone();
    users::check_name(&name)?;
    users::check_public_key(&predecessor)?;
    let through = match rotation.through {
        Some(through) => through,
        None => {
            let mut local = cfg.clone();
            local.hub.url = local_url(&srv.listen, srv.port);
            let through = hub
                .state_sequence(&local, admin(sys, cfg)?)
                .await
                .map_err(other)?;
            rotation.through = Some(through);
            reg.save(sys, data_dir)?;
            sync_dir(data_dir)?;
            through
        }
    };

    let env = sys.env();
    let cred = users::cred_path(&env.config_dir(), &name);
    let next = staged(&cred);
    let user = reg
        .get(&name)
        .filter(|u| u.role == Role::ControllerBridge && u.nkey != predecessor)
        .ok_or_else(|| other("missing replacement release user"))?;
    let publishing = sys.exists(&next);
    let source = if publishing { &next } else { &cred };
    if cred_key(sys, source).as_deref() != Some(&user.nkey) {
        return Err(other(format!(
            "replacement release credential missing or incorrect at {}",
            env.contract(source)
        )));
    }

    let pin = hgl_ai_bus::release_pin_path(&cred);
    users::write_cred(sys, &pin, &format!("{predecessor} {through}\n"))?;
    let dir = cred.parent().unwrap();
    sync_dir(dir)?;
    if publishing {
        sys.rename(&next, &cred).map_err(io_at(&cred))?;
        sync_dir(dir)?;
    }
    reg.release_rotation = None;
    reg.save(sys, data_dir)?;
    sync_dir(data_dir)?;
    sys.say(&format!(
        "copy {} and {} together before bridge handover. Remove the pin after startup reports used=false and always before replacing HGL_STATE.",
        env.contract(&cred), env.contract(&pin)
    ));
    Ok(())
}
