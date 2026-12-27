use super::*;
use std::cell::Cell;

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
    setup(Path::new("/Volumes/test"), 0, &never).unwrap();
    let root = tempfile::tempdir().unwrap();
    assert!(setup(&root.path().join("missing"), 1, &never).is_err());
    let link = root.path().join("link");
    std::os::unix::fs::symlink(root.path(), &link).unwrap();
    assert!(setup(&link, 1, &never).is_err());
}

#[test]
fn already_mounted_even_outside_volumes_is_left_alone() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("two  words");
    fs::create_dir(&dir).unwrap();
    setup(&dir, 32, &|tool, args| {
        assert_eq!(tool, DF);
        assert_eq!(args, ["-P", dir.to_str().unwrap()]);
        Ok(format!(
            "Filesystem\n/dev/disk4s1  100 1 99  1%  {}\n",
            dir.display()
        ))
    })
    .unwrap();
}

#[test]
fn only_the_new_volume_gets_private_permissions() {
    for foreign in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("Test Disk");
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
                (DF, ["-P", _]) => Ok(format!("Filesystem\n/dev/disk10s1 100 1 99 1% {path}")),
                (DISK, ["info", "/dev/disk10s1"]) => Ok("APFS Container: disk10".into()),
                (DISK, ["info", "/dev/disk10"]) => {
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
        assert_eq!(create(path, "Test Disk", 32, &run).is_err(), foreign);
        assert_eq!(detached.get(), foreign);
        let mode = dir.metadata().unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, if foreign { 0o755 } else { 0o700 });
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
    assert!(create(at, "test", 1, &|_, _| panic!("unexpected command")).is_err());
    assert_eq!(fs::read_to_string(&keep).unwrap(), "data");
    fs::remove_file(keep).unwrap();
    let forced = Cell::new(false);
    let result = create(at, "test", 1, &|tool, args| match (tool, args) {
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
