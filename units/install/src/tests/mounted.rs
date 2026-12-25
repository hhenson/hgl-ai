//! A hub whose `nats` folder is a filesystem of its own (hgl-ai#4200). Rootless podman gives
//! the test a mount namespace, in which this same test runs once more as a child: there this
//! user is root and may mount. Podman cannot start in the profile that the tester gives a
//! step (hgl-ai#3921), so `tests.toml` leaves it out.
use super::*;
use std::process::Command;

const INSIDE: &str = "HGL_INSTALL_TEST_MOUNTS";

/// The mounts of a test, without which its directory cannot be removed.
struct Mounts(Vec<PathBuf>);
impl Mounts {
    fn add(&mut self, args: &[&str], at: &Path) -> Result<()> {
        let done = Command::new("mount").args(args).arg(at).status()?;
        ensure!(done.success(), "cannot mount {}", at.display());
        self.0.push(at.into());
        Ok(())
    }
    fn tmpfs(&mut self, at: &Path) -> Result<()> {
        self.add(&["-t", "tmpfs", "-o", "mode=700", "tmpfs"], at)
    }
    fn pop(&mut self) -> Result<()> {
        let at = self.0.pop().context("no mount")?;
        ensure!(Command::new("umount").arg(at).status()?.success());
        Ok(())
    }
}
impl Drop for Mounts {
    fn drop(&mut self) {
        for at in self.0.iter().rev() {
            let _ = Command::new("umount").arg("-l").arg(at).status();
        }
    }
}

#[test]
fn a_hub_on_a_filesystem_of_its_own_is_changed_and_copied_like_any_other() -> Result<()> {
    if std::env::var_os(INSIDE).is_some() {
        let run = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        return run.block_on(inside());
    }
    let test = "a_hub_on_a_filesystem_of_its_own_is_changed_and_copied_like_any_other";
    let name = format!("{}::{test}", module_path!().split_once("::").unwrap().1);
    let out = Command::new("podman")
        .args(["unshare", "unshare", "--mount"])
        .arg(std::env::current_exe()?)
        .args(["--exact", &name, "--nocapture"])
        .env(INSIDE, "1")
        .output()
        .context("a mount needs rootless Podman")?;
    let said = String::from_utf8_lossy(&out.stdout) + String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{said}");
    assert!(said.contains("1 passed"), "{said}");
    Ok(())
}

async fn inside() -> Result<()> {
    let (dir, mut p, paths, server) = setup()?;
    let root = paths.root.clone();
    drop(paths);
    let mut mounts = Mounts(vec![]);
    let manager = FixtureManager::new(&dir, server, &p);
    let refused = async |p: &Profile, why: &str| {
        for mode in [Mode::Prepare, Mode::Apply] {
            let said = run(p, &manager, mode).await.unwrap_err().to_string();
            assert!(said.contains(why), "{said}");
        }
    };

    // A new hub does not begin there, and says what to do.
    mounts.tmpfs(&root)?;
    refused(&p, "Unmount it, run install apply, and move").await;
    assert_eq!(fs::read_dir(&root)?.count(), 0);
    mounts.pop()?;
    run(&p, &manager, Mode::Apply).await?;

    // As the README moves it: the hub stops, and its folder goes to the other filesystem.
    let stop = || manager.hub.take().map(|mut hub| hub.stop_graceful());
    stop();
    let disk = dir.path().join("disk");
    fs::create_dir(&disk)?;
    mounts.tmpfs(&disk)?;
    let copied = Command::new("cp")
        .arg("-a")
        .arg(root.join("."))
        .arg(&disk)
        .status()?;
    ensure!(copied.success());
    mounts.add(&["--bind", disk.to_str().unwrap()], &root)?;
    assert_ne!(
        root.metadata()?.dev(),
        root.parent().unwrap().metadata()?.dev()
    );
    run(&p, &manager, Mode::Prepare).await?;
    run(&p, &manager, Mode::Apply).await?;
    run(&p, &manager, Mode::Verify).await?;

    // A new key reaches the running hub.
    p.other_hosts = vec!["two".into()];
    let reloads = manager.reloads.get();
    run(&p, &manager, Mode::Prepare).await?;
    run(&p, &manager, Mode::Apply).await?;
    run(&p, &manager, Mode::Verify).await?;
    assert_eq!(manager.reloads.get(), reloads + 2);
    let key = Credential::load("bridge.two", &root.join("credentials/bridge.two.cred"))?;
    let clock = std::sync::Arc::new(hgl_ai_kit::UtcClock);
    NatsHub::connect_with(&manager.url(), &key, clock).await?;

    // Doctor and stage read the same files.
    let conf = fs::read_to_string(root.join("nats.conf"))?;
    let settings = crate::client::Settings::bootstrap(&p.host, &p.account, &hub::endpoint(&conf)?);
    crate::client::Host::open_at(p.home.clone(), false)?.audit(&settings)?;

    // The store's copy, as a snapshot takes it from the stopped hub.
    assert!(super::super::buckets(&p.home)?.contains("bridge"));
    stop();
    let copy = dir.path().join("copy");
    DirBuilder::new().mode(0o700).create(&copy)?;
    let copied = Command::new("bash")
        .args(["-o", "pipefail", "-c"])
        .arg(r#"umask 077; tar -cf - -C "$1" store | tar --no-same-owner -xf - -C "$2""#)
        .arg("sh")
        .args([&root, &copy])
        .status()?;
    ensure!(copied.success());
    let layout = hub::contracts()?;
    crate::forge::check_established(&copy.join("store"), &layout, &Default::default())?;

    // The store stays with its folder.
    mounts.tmpfs(&root.join("store"))?;
    refused(&p, "unsafe store directory").await;
    mounts.pop()?;
    // Without its mount the folder is empty. No second hub begins there.
    mounts.tmpfs(&root)?;
    refused(&p, "mount it first").await;
    mounts.pop()?;
    run(&p, &manager, Mode::Apply).await?;
    run(&p, &manager, Mode::Verify).await?;
    stop();
    Ok(())
}
