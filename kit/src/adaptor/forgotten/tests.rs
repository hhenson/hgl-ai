use super::*;
use crate::adaptor::binding::Serves;
use crate::adaptor::login::forgotten_mark;
use crate::testing::forgotten_mark::with_substituted_marks;
use crate::testing::hub_process::OwnedDir;
use std::fs;
use std::os::unix::fs::symlink;

const OLD: &str = "name\r\nkeep\nid\nname\nlast";
const KEPT: &str = "keep\nlast\n";

fn binding() -> Binding {
    Binding {
        serves: Serves::Control {
            name: "triage".into(),
        },
        number: 1,
    }
}

fn fixture() -> (OwnedDir, Mark) {
    let login = OwnedDir::new("kit-mark").unwrap();
    let mut mark = Mark::open(login.path(), &binding(), true).unwrap();
    mark.append().unwrap().write_all(OLD.as_bytes()).unwrap();
    (login, mark)
}

fn begin(mark: &mut Mark) -> io::Result<Option<Pending<'_>>> {
    mark.begin(
        "name",
        "id",
        |old| {
            assert_eq!(old, OLD);
            Ok(b"new tag".to_vec())
        },
        |_| Ok(()),
    )
}

#[test]
fn interruption_preserves_status_and_next_import_recovers_before_filtering() {
    let (login, mut mark) = fixture();
    let path = forgotten_mark(login.path(), &binding());
    assert!(begin(&mut mark).unwrap().is_some());
    assert_eq!(fs::read_to_string(&path).unwrap(), KEPT);

    let mut retry = Mark::open(login.path(), &binding(), false).unwrap();
    assert_eq!(retry.read().unwrap().unwrap(), OLD);
    assert!(
        retry
            .begin("other", "other-id", |_| unreachable!(), |_| unreachable!())
            .unwrap()
            .is_none()
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), OLD);
    begin(&mut retry)
        .unwrap()
        .unwrap()
        .publish(&File::open(login.path()).unwrap(), "tag")
        .unwrap();
    assert_eq!(fs::read(login.path().join("tag")).unwrap(), b"new tag");
    assert_eq!(mark.read().unwrap().unwrap(), KEPT);
    assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
}

#[test]
fn recovery_handles_both_names_for_one_inode_and_cleanup_after_commit() {
    let (login, mut mark) = fixture();
    let path = forgotten_mark(login.path(), &binding());
    let backup = path.with_file_name(format!(".import-{}", binding().key()));
    let staged = path.with_file_name(format!(".import-tag-{}", binding().key()));
    fs::write(&staged, "tag").unwrap();
    fs::hard_link(&path, &backup).unwrap();
    mark.recover().unwrap();
    assert!(!backup.exists() && !staged.exists());
    assert_eq!(mark.read().unwrap().unwrap(), OLD);

    assert!(begin(&mut mark).unwrap().is_some());
    fs::rename(&staged, login.path().join("tag")).unwrap();
    assert_eq!(mark.read().unwrap().unwrap(), KEPT);
    mark.recover().unwrap();
    mark.recover().unwrap();
    assert!(!backup.exists());
    assert_eq!(mark.read().unwrap().unwrap(), KEPT);
}

#[test]
fn failures_restore_exact_bytes_and_forget_appends_after_recovery() {
    let (login, mut mark) = fixture();
    let path = forgotten_mark(login.path(), &binding());
    let check = || {
        assert_eq!(fs::read_to_string(&path).unwrap(), OLD);
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
    };
    assert!(
        mark.begin(
            "name",
            "id",
            |_| Ok(vec![]),
            |_| Err(io::Error::other("guard"))
        )
        .is_err()
    );
    check();
    begin(&mut mark).unwrap().unwrap().rollback().unwrap();
    check();
    let dir = File::open(login.path()).unwrap();
    assert!(
        begin(&mut mark)
            .unwrap()
            .unwrap()
            .publish(&dir, "sessions")
            .is_err()
    );
    check();
    assert!(begin(&mut mark).unwrap().is_some());
    mark.append().unwrap().write_all(b"\nmore\n").unwrap();
    assert_eq!(mark.read().unwrap().unwrap(), format!("{OLD}\nmore\n"));
}

#[test]
fn missing_mark_is_never_created_by_import_and_substitutions_are_refused() {
    let login = OwnedDir::new("kit-mark").unwrap();
    let path = forgotten_mark(login.path(), &binding());
    assert!(
        matches!(Mark::open(login.path(), &binding(), false), Err(e) if e.kind() == io::ErrorKind::NotFound)
    );
    assert!(!path.parent().unwrap().exists());
    let mut mark = Mark::open(login.path(), &binding(), true).unwrap();
    assert!(begin(&mut mark).unwrap().is_none());
    assert!(!path.exists());
    let target = std::path::absolute(login.path().join("outside")).unwrap();
    fs::write(&target, OLD).unwrap();
    let mut refused = || {
        assert!(mark.read().is_err());
        assert!(mark.append().is_err());
        assert!(begin(&mut mark).is_err());
    };
    with_substituted_marks(login.path(), &[&binding()], &target, |_| refused());
    fs::create_dir(&path).unwrap();
    refused();
    assert_eq!(fs::read_to_string(target).unwrap(), OLD);
}

#[test]
fn linked_parents_are_refused_and_held_directory_survives_substitution() {
    for parent in ["sessions", "sessions/.forgotten"] {
        let (login, mut mark) = fixture();
        let parent = login.path().join(parent);
        let held = login.path().join("held");
        fs::rename(&parent, &held).unwrap();
        let outside = OwnedDir::new("kit-other").unwrap();
        let foreign = forgotten_mark(outside.path(), &binding());
        fs::create_dir_all(foreign.parent().unwrap()).unwrap();
        fs::write(&foreign, OLD).unwrap();
        let target = outside
            .path()
            .join(parent.strip_prefix(login.path()).unwrap());
        symlink(std::path::absolute(target).unwrap(), &parent).unwrap();
        for create in [false, true] {
            assert!(Mark::open(login.path(), &binding(), create).is_err());
        }
        assert!(begin(&mut mark).unwrap().is_some());
        assert_eq!(fs::read_to_string(&foreign).unwrap(), OLD);
        mark.recover().unwrap();
        assert_eq!(mark.read().unwrap().unwrap(), OLD);
    }
}

#[test]
fn substituted_recovery_records_leave_the_mark_alone() {
    let (login, mut mark) = fixture();
    let path = forgotten_mark(login.path(), &binding());
    for prefix in [".import-", ".import-tag-"] {
        let record = path.with_file_name(format!("{prefix}{}", binding().key()));
        symlink(std::path::absolute(&path).unwrap(), &record).unwrap();
        assert!(mark.recover().is_err());
        assert!(begin(&mut mark).is_err());
        assert!(record.is_symlink());
        assert_eq!(fs::read_to_string(&path).unwrap(), OLD);
        fs::remove_file(record).unwrap();
    }
}
