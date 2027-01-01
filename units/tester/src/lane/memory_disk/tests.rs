use super::*;
use std::cell::Cell;

fn no_mount(_: &fs::File, _: &str) -> Result<Option<String>> {
    panic!("unexpected mount lookup")
}

#[test]
fn only_simple_volume_names_and_nonzero_sizes() {
    assert_eq!(name("/Volumes/Test 1_2.3-a"), Some("Test 1_2.3-a"));
    for bad in [
        "",
        ".hidden",
        "-flag",
        " space",
        "space ",
        "two/parts",
        "a\nb",
        "stép",
        &"a".repeat(256),
    ] {
        assert_eq!(name(&format!("/Volumes/{bad}")), None);
    }
    let never = |_: &str, _: &[&str]| -> Result<String> { panic!("unexpected command") };
    setup(Path::new("/Volumes/test"), 0, no_mount, &never).unwrap();
    let root = tempfile::tempdir().unwrap();
    assert!(setup(&root.path().join("missing"), 1, no_mount, &never).is_err());
    let link = root.path().join("link");
    std::os::unix::fs::symlink(root.path(), &link).unwrap();
    assert!(setup(&link, 1, no_mount, &never).is_err());
}

#[test]
fn already_mounted_even_outside_volumes_is_left_alone() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("two  words");
    fs::create_dir(&dir).unwrap();
    setup(&dir, 32, |_, _| Ok(Some("/dev/disk4s1".into())), &|_, _| {
        panic!("unexpected command")
    })
    .unwrap();
}

/// The disk of an earlier tester counts with its own size (hgl-ai#8186).
#[test]
fn a_mounted_disk_image_has_its_size_and_a_real_disk_none() {
    let root = tempfile::tempdir().unwrap();
    let size = |path: &Path, device: Device, info: &str| {
        size_at(path, device, &|tool, args| match (tool, args) {
            (DISK, ["info", "/dev/disk10s1" | "/dev/disk10s1s1"]) => {
                Ok("APFS Container: disk10".into())
            }
            (DISK, ["info", "/dev/disk10"]) => Ok("APFS Physical Store: disk9".into()),
            (DISK, ["info", "/dev/disk9"]) => Ok(info.into()),
            _ => panic!("{tool} {args:?}"),
        })
    };
    let volume: Device = |_| Ok("/dev/disk10s1".into());
    let eight = "Disk Size: 8.6 GB (8589934592 Bytes) (exactly 16777216 512-Byte-Units)";
    let image = format!("  Protocol:  Disk Image\n  {eight}");
    assert_eq!(size(root.path(), volume, &image).unwrap(), 8);
    let real = format!("Protocol: PCI-Express\n{eight}");
    for device in [volume, |_| Ok("/dev/disk10s1s1".into())] {
        assert_eq!(size(root.path(), device, &real).unwrap(), 0);
    }
    assert_eq!(size(root.path(), |_| Ok("host:/x".into()), "").unwrap(), 0);
    // What is not known is no answer.
    assert!(size(root.path(), volume, eight).is_err());
    assert!(size(root.path(), volume, "Protocol: Disk Image").is_err());
    assert!(size(root.path(), |_| bail!("no answer"), &image).is_err());

    // Another name of the directory is the same disk.
    let link = root.path().join("link");
    std::os::unix::fs::symlink(root.path(), &link).unwrap();
    assert_eq!(size(&link, volume, &image).unwrap(), 8);
    assert_eq!(size(&link.join(""), volume, &image).unwrap(), 8);
    // No run gets one that is missing or no directory. Any other failure tells nothing.
    let file = root.path().join("file");
    fs::write(&file, "").unwrap();
    for none in [root.path().join("missing"), file] {
        assert_eq!(size(&none, volume, &image).unwrap(), 0);
    }
    let around = root.path().join("around");
    std::os::unix::fs::symlink(&around, &around).unwrap();
    assert!(size(&around, volume, &image).is_err());
}

#[test]
fn only_the_new_volume_gets_private_permissions() {
    for (foreign, replaced) in [(false, false), (true, false), (false, true)] {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("Test Disk");
        let old = root.path().join("old");
        let path = dir.to_str().unwrap();
        fs::create_dir(&dir).unwrap();
        let detached = Cell::new(false);
        let run = |tool: &str, args: &[&str]| -> Result<String> {
            match (tool, args) {
                (DISK, ["list"]) => Ok("/dev/disk0 (internal)".into()),
                (IMAGE, ["attach", "-nomount", "ram://67108864"]) => Ok("/dev/disk9  \n".into()),
                (DISK, ["erasevolume", "APFS", "Test Disk", "/dev/disk9"]) => {
                    fs::create_dir(&dir)?;
                    fs::set_permissions(&dir, fs::Permissions::from_mode(0o755))?;
                    Ok(String::new())
                }
                (DISK, ["info", "/dev/disk10s1"]) => Ok("APFS Container: disk10".into()),
                (DISK, ["info", "/dev/disk10"]) => {
                    if replaced {
                        fs::rename(&dir, &old)?;
                        fs::create_dir(&dir)?;
                        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755))?;
                    }
                    let store = if foreign { "disk90s1" } else { "disk9s1" };
                    Ok(format!("  APFS Physical Store:  {store}"))
                }
                (IMAGE, ["detach", "/dev/disk9"]) => {
                    detached.set(true);
                    Ok(String::new())
                }
                _ => panic!("{tool} {args:?}"),
            }
        };
        let volume = |_: &fs::File, _: &str| Ok(Some("/dev/disk10s1".into()));
        let failed = foreign || replaced;
        assert_eq!(create(path, "Test Disk", 32, volume, &run).is_err(), failed);
        assert_eq!(detached.get(), failed);
        if replaced {
            assert_eq!(old.metadata().unwrap().permissions().mode() & 0o777, 0o755);
        }
        let mode = dir.metadata().unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, if failed { 0o755 } else { 0o700 });
    }
}

#[test]
fn preserves_nonempty_directory_and_releases_image_on_erase_failure() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("scratch");
    let at = path.to_str().unwrap();
    fs::create_dir(&path).unwrap();
    let keep = path.join(".keep");
    fs::write(&keep, "data").unwrap();
    assert!(
        create(at, "test", 1, no_mount, &|_, _| panic!(
            "unexpected command"
        ))
        .is_err()
    );
    assert_eq!(fs::read_to_string(&keep).unwrap(), "data");
    fs::remove_file(keep).unwrap();
    let forced = Cell::new(false);
    let result = create(at, "test", 1, no_mount, &|tool, args| match (tool, args) {
        (DISK, ["list"]) => Ok(String::new()),
        (IMAGE, ["attach", "-nomount", "ram://2097152"]) => Ok("/dev/disk7".into()),
        (DISK, ["erasevolume", "APFS", "test", "/dev/disk7"]) => bail!("erase failed"),
        (IMAGE, ["detach", "/dev/disk7"]) => bail!("busy"),
        (IMAGE, ["detach", "-force", "/dev/disk7"]) => {
            forced.set(true);
            Ok(String::new())
        }
        _ => panic!("{tool} {args:?}"),
    });
    assert_eq!(result.unwrap_err().to_string(), "erase failed");
    assert!(forced.get());
}

#[test]
fn remount_candidate_must_belong_to_the_new_disk() {
    let list = "Container disk4\nAPFS Physical Store Disk: disk90s1\nAPFS Volume Disk: disk4s1\n\
                Container disk10\nAPFS Physical Store Disk: disk9s1\nAPFS Volume Disk: disk10s1";
    for source in [list, ""] {
        let found = find_volume(
            "/dev/disk9",
            "Formatting disk10s1 as APFS",
            &|_, args| match args {
                ["apfs", "list"] => Ok(source.into()),
                ["info", "/dev/disk10s1"] => Ok("APFS Physical Store: disk9s1".into()),
                _ => panic!("{args:?}"),
            },
        );
        assert_eq!(found.as_deref(), Some("/dev/disk10s1"));
    }
}

#[test]
fn unexpected_attach_output_never_formats_and_only_detaches_a_proven_new_image() {
    let before = "/dev/disk7 (disk image)";
    let info = "Whole: Yes\nProtocol: Disk Image\nDisk Size: 1 GB (1073741824 Bytes)\nMounted: No";
    for (raw, old, bytes, detach) in [
        ("notice /dev/rdisk9s1", before, 1 << 30, true),
        ("notice /dev/disk9", before, 2 << 30, false),
        ("notice /dev/disk9", "", 1 << 30, false),
        ("notice /dev/disk7", before, 1 << 30, false),
        ("/dev/disk9\n/dev/disk8", before, 1 << 30, false),
    ] {
        let detached = Cell::new(false);
        let result = unexpected(raw, old, bytes, &|tool, args| match (tool, args) {
            (DISK, ["info", "/dev/disk9"]) => Ok(info.into()),
            (IMAGE, ["detach", "/dev/disk9"]) => {
                detached.set(true);
                Ok(String::new())
            }
            _ => panic!("{tool} {args:?}"),
        });
        assert!(result.is_err());
        assert_eq!(detached.get(), detach);
    }
}

#[cfg(target_os = "macos")]
#[test]
fn mount_lookup_uses_the_descriptor_even_when_given_another_path() {
    let root = directory("/").unwrap();
    let devices = directory("/dev").unwrap();
    assert!(mounted(&root, "/").unwrap().is_some());
    assert!(mounted(&devices, "/dev").unwrap().is_some());
    assert!(mounted(&root, "/dev").unwrap().is_none());
    assert!(mounted(&devices, "/").unwrap().is_none());
}
