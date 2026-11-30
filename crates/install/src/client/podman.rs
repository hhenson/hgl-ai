//! Additive Linux builder installation. The owner script uses the role account
//! for Podman, the Quadlet and every write to its home.
use std::path::Path;

use super::ClientOpts;
use crate::sys::shell_quote;
use crate::{Cmd, Result, System, other};
use hgl_ai_config::builder::valid_digest;
use sha2::{Digest, Sha256};

pub const UNIT: &str = "hgl-ai-builder-podman.container";
pub const SERVICE: &str = "hgl-ai-builder-podman.service";
pub const NAME: &str = "hgl-ai-builder-podman";

pub(crate) fn digest(image: &str) -> Option<&str> {
    let (name, digest) = image.split_once('@')?;
    (name.len() <= 255
        && name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name.contains('/')
        && name
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b".-/:_".contains(&c))
        && valid_digest(digest))
    .then_some(digest)
}

fn owner_script(o: &ClientOpts, image: &str, credential: &Path) -> Result<String> {
    let digest = digest(image).ok_or_else(|| {
        other("supply a fully qualified --builder-image pinned by sha256 manifest digest")
    })?;
    let credential = credential
        .to_str()
        .filter(|s| s.len() <= 4096 && !s.contains(char::is_control) && credential.is_absolute())
        .ok_or_else(|| other("invalid builder credential path"))?;
    if !o.hub.split_once("://").is_some_and(|(scheme, address)| {
        matches!(scheme, "nats" | "tls" | "ws" | "wss")
            && !address.is_empty()
            && address.len() <= 1024
            && address
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b".-_:[]/".contains(&c))
    }) {
        return Err(other("use a hub URL without inline credentials"));
    }
    hgl_ai_config::Config::new(&o.host)
        .validate()
        .map_err(|_| other("invalid host label"))?;
    let label = format!("{}-podman", o.host);
    hgl_ai_proto::build::builder_inbox(&label)
        .map_err(|_| other("host label with -podman suffix exceeds the builder inbox limit"))?;
    let config = format!(
        r#"host = "{label}"
[hub]
url = "{}"
token_file = "/etc/hgl-builder/hub.cred"
[paths]
work_root = "/var/lib/hgl-builder"
data_dir = "/var/lib/hgl-builder/data"
[builder]
image_digest = "{digest}"
credential = "/etc/hgl-builder/hub.cred""#,
        o.hub
    );
    let file = format!("{:x}.toml", Sha256::digest(config.as_bytes()));
    let unit = include_str!("podman.container")
        .replace("@IMAGE@", image)
        .replace("@CONFIG@", &file);
    let profile = hex::encode(Sha256::digest(unit.as_bytes()));
    let steps = include_str!("podman-install.sh")
        .replace("@CONFIG_TEXT@", &config)
        .replace("@UNIT_TEXT@", unit.trim_end());
    Ok(format!(
        "#!/bin/sh\nimage={}\ncredential={}\nhub={}\nlabel={}\nconfig={}\nprofile={}\n{steps}",
        shell_quote(image),
        shell_quote(credential),
        shell_quote(&o.hub),
        label,
        file,
        profile
    ))
}

pub fn install(
    sys: &dyn System,
    o: &ClientOpts,
    image: &str,
    credential: &str,
    print: bool,
) -> Result<()> {
    let path = std::path::absolute(sys.env().expand(credential))
        .map_err(|_| other("invalid builder credential path"))?;
    let script = owner_script(o, image, &path)?;
    sys.say(&script);
    if print {
        return Ok(());
    }
    if !sys.confirm("Apply these Linux builder steps as root?") {
        return Err(other("builder installation cancelled"));
    }
    let result = sys
        .run(&Cmd::new("sudo").args(["/bin/sh", "-c", &script]).terminal())
        .map_err(|_| other("could not run builder installation"))?;
    if !result.ok() {
        return Err(other(format!(
            "builder installation failed ({})",
            result.status_text()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owner_script_pins_the_manifest_and_keeps_the_native_label() {
        let mut opts = super::super::tests::opts();
        let pin = format!("localhost/hgl-ai-builder@sha256:{}", "a".repeat(64));
        let plan = owner_script(&opts, &pin, Path::new("/owner's key")).unwrap();
        let config = plan
            .split_once("<<'HGL_CONFIG'\n")
            .unwrap()
            .1
            .split_once("\nHGL_CONFIG")
            .unwrap()
            .0;
        let cfg: hgl_ai_config::Config = toml::from_str(config).unwrap();
        cfg.validate().unwrap();
        assert_eq!(cfg.host, format!("{}-podman", opts.host));
        assert_eq!(cfg.builder.image_digest.as_deref(), digest(&pin));
        assert!(plan.contains(&format!("Image={pin}\n")));
        assert!(plan.contains("flock -x 9"));
        assert!(!plan.contains("restart hgl-ai-builder.service"));
        for bad in [
            "repo:latest",
            "repo@sha256:invalid",
            &pin.replace('/', "\nVolume=/"),
        ] {
            assert!(owner_script(&opts, bad, Path::new("/cred")).is_err());
        }
        opts.hub = "nats://private-value@host".into();
        let error = owner_script(&opts, &pin, Path::new("/cred"))
            .unwrap_err()
            .to_string();
        assert!(!error.contains("private-value"));
    }
}
