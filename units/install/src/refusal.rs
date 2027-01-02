//! A refusal of a file or a folder: its path, and each condition that it does not meet.
//! The caller gives the owner as a value. No check in here asks who runs it.
use anyhow::{Context, Result, anyhow, ensure};
use hgl_ai_kit::settings::{ConfigError, parse_at};
use rustix::{
    fs::{FileType, Stat},
    io::Errno,
};
use serde::de::DeserializeOwned;
use std::{
    error::Error,
    fmt,
    fs::Metadata,
    io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

/// Who root is on this host, and where root keeps what this installer reads. The entry point
/// gives it (`root_of`): the program the real root, a fixture its own login and folders.
#[derive(Clone)]
pub struct Root {
    pub uid: u32,
    /// Where root keeps the public keys and the logins that are set apart.
    pub kept: PathBuf,
    /// The last folder above a file of root's that is checked.
    pub top: PathBuf,
}

/// A closed set of words for another login: each has a code, which alone is sent, and its text.
macro_rules! closed {
    ($(#[$about:meta])* $name:ident { $($item:ident $code:literal $text:literal,)* }) => {
        $(#[$about])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum $name { $($item,)* }
        impl $name {
            pub const ALL: &[Self] = &[$(Self::$item,)*];
            pub fn code(self) -> &'static str {
                match self { $(Self::$item => $code,)* }
            }
            pub fn text(self) -> &'static str {
                match self { $(Self::$item => $text,)* }
            }
            pub fn of_code(code: &str) -> Option<Self> {
                Self::ALL.iter().copied().find(|one| one.code() == code)
            }
        }
    };
}

closed! {
    /// What the helper of a further user checks.
    Part {
        Call "call" "the call",
        Home "home" "the account home",
        Above "above-home" "a folder above the account home",
        Bin "bin" "bin of the account home",
        Settings "host-file" "host.toml of the account home",
        Seat "seat" "the seat program",
        Turn "confined-turn" "the program confined-turn",
        Start "start" "the start of the program",
        Request "request" "the request",
        Group "places-group" "the group of the task places",
        Shared "shared-folder" "the folder that the bridge shares",
        Source "source" "the shared source",
        New "new-folder" "a new folder in the shared one",
        NewSource "new-source" "a new source in the shared folder",
    }
}

closed! {
    /// Why that is refused.
    Cause {
        Missing "missing" "it is not there",
        Denied "denied" "the system denies the access",
        Link "link" "it is a link",
        System "system" "the system reports another error",
        Kind "kind" "it is not of the right kind",
        Path "path" "its path is not the real absolute one, or has a colon",
        Owner "owner" "it has another owner",
        Group "group" "it has another group",
        Mode "mode" "its mode is wrong",
        HardLinks "hard-links" "it does not have one hard link alone",
        Device "device" "it is on another file system",
        Empty "empty" "it is empty",
        Large "large" "it is too large",
        Bytes "bytes" "it has other bytes",
        Root "root" "root may not make it",
        User "user" "its user is not known",
        Encoding "encoding" "it has a word that is not UTF-8",
        Runtime "runtime" "its runtime is missing or not supported",
        Operation "operation" "its operation is not supported",
        Probe "probe" "it names no probe",
        Json "json" "it is not valid JSON",
        Object "object" "it is no JSON object",
        Unsaid "unsaid" "its cause has details that stay with its login",
    }
}

/// A refusal in two wordings: all of it for the login whose files it is about, and a text
/// without a path or a value of a file. Its cause is what another login gets.
#[derive(Debug)]
pub struct Told {
    full: String,
    open: String,
    cause: Cause,
}

impl Told {
    pub fn new(full: impl Into<String>, open: impl Into<String>, cause: Cause) -> Self {
        let (full, open) = (full.into(), open.into());
        Self { full, open, cause }
    }

    /// `path`, named as `what`, is refused as `wrong`, which holds no path.
    pub fn of(what: &str, path: &Path, wrong: &str, cause: Cause) -> Self {
        Self::new(
            format!("{what} {}: {wrong}", path.display()),
            format!("{}: {wrong}", what.trim_end_matches(':')),
            cause,
        )
    }
}

impl From<Cause> for Told {
    fn from(cause: Cause) -> Self {
        Self::new(cause.text(), cause.text(), cause)
    }
}

impl fmt::Display for Told {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.full)
    }
}

impl Error for Told {}

/// The first error of the system below `e`.
fn system(e: &anyhow::Error) -> Option<io::Error> {
    e.chain().find_map(|e| match e.downcast_ref::<io::Error>() {
        Some(e) => Some(match e.raw_os_error() {
            Some(code) => io::Error::from_raw_os_error(code),
            // Its own text can be anybody's.
            None => e.kind().into(),
        }),
        None => e.downcast_ref::<Errno>().map(|e| (*e).into()),
    })
}

/// `e` without a path or a value: the words of a [`Told`], or else those of the system. Any
/// other text can hold one, and is left out.
pub fn told(e: &anyhow::Error) -> String {
    if let Some(told) = e.downcast_ref::<Told>() {
        return told.open.clone();
    }
    system(e).map_or_else(|| Cause::Unsaid.text().into(), |e| e.to_string())
}

fn cause(e: &anyhow::Error) -> Cause {
    if let Some(told) = e.downcast_ref::<Told>() {
        return told.cause;
    }
    let Some(e) = system(e) else {
        return Cause::Unsaid;
    };
    match e.kind() {
        io::ErrorKind::NotFound => Cause::Missing,
        io::ErrorKind::PermissionDenied => Cause::Denied,
        io::ErrorKind::NotADirectory => Cause::Kind,
        _ if e.raw_os_error() == Some(Errno::LOOP.raw_os_error()) => Cause::Link,
        _ => Cause::System,
    }
}

/// A failure of the helper: all of it, and what its caller may know.
#[derive(Debug)]
struct Failed {
    full: String,
    part: Part,
    cause: Cause,
}

impl fmt::Display for Failed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.full)
    }
}

impl Error for Failed {}

/// The same failure, which is of `part`. One that has a part already keeps it.
pub fn part<T, E: Into<anyhow::Error>>(part: Part, result: Result<T, E>) -> Result<T> {
    result.map_err(|e| {
        let e = e.into();
        if e.is::<Failed>() {
            return e;
        }
        let (full, cause) = (format!("{e:#}"), cause(&e));
        Failed { full, part, cause }.into()
    })
}

/// What another login may know of a failure of the helper.
pub fn known(e: &anyhow::Error) -> (Part, Cause) {
    match e.downcast_ref::<Failed>() {
        Some(failed) => (failed.part, failed.cause),
        None => (Part::Call, cause(e)),
    }
}

/// Collects what is wrong. Each step adds its words if its condition fails.
#[must_use]
pub struct Found {
    kind: FileType,
    mode: u32,
    uid: u32,
    gid: u32,
    links: u64,
    dev: u64,
    len: u64,
    wrong: Vec<String>,
    /// Of the first that is wrong.
    cause: Option<Cause>,
}

impl Found {
    /// The types of the fields are those of the system.
    #[allow(clippy::unnecessary_cast)]
    pub fn new(m: &Metadata) -> Self {
        Self {
            kind: FileType::from_raw_mode(m.mode() as _),
            mode: m.mode() & 0o7777,
            uid: m.uid(),
            gid: m.gid(),
            links: m.nlink(),
            dev: m.dev(),
            len: m.len(),
            wrong: vec![],
            cause: None,
        }
    }

    /// The same of an entry of an open folder.
    #[allow(clippy::unnecessary_cast)]
    pub fn of(s: &Stat) -> Self {
        Self {
            kind: FileType::from_raw_mode(s.st_mode),
            mode: s.st_mode as u32 & 0o7777,
            uid: s.st_uid,
            gid: s.st_gid,
            links: s.st_nlink as u64,
            dev: s.st_dev as u64,
            len: s.st_size as u64,
            wrong: vec![],
            cause: None,
        }
    }

    pub fn also(self, ok: bool, why: impl Into<String>) -> Self {
        self.check(ok, Cause::Unsaid, why)
    }

    fn check(mut self, ok: bool, cause: Cause, why: impl Into<String>) -> Self {
        if !ok {
            self.wrong.push(why.into());
            self.cause.get_or_insert(cause);
        }
        self
    }

    pub fn folder(self) -> Self {
        let ok = self.kind == FileType::Directory;
        self.check(ok, Cause::Kind, "it is not a folder")
    }

    pub fn file(self) -> Self {
        let ok = self.kind == FileType::RegularFile;
        self.check(ok, Cause::Kind, "it is no plain file")
    }

    pub fn owner(self, uid: u32) -> Self {
        let has = self.uid;
        self.check(
            has == uid,
            Cause::Owner,
            format!("UID {has} owns it, not {uid}"),
        )
    }

    pub fn group(self, gid: u32) -> Self {
        let has = self.gid;
        self.check(
            has == gid,
            Cause::Group,
            format!("its group is GID {has}, not {gid}"),
        )
    }

    /// Only the owner can write it.
    pub fn closed(self) -> Self {
        let mode = self.mode;
        let why = format!("its mode {mode:04o} lets others write it");
        self.check(mode & 0o022 == 0, Cause::Mode, why)
    }

    /// The permissions are `wanted`. The bits above 0777 do not count.
    pub fn mode(self, wanted: u32) -> Self {
        let mode = self.mode & 0o777;
        let why = format!("its mode is {mode:04o}, not {wanted:04o}");
        self.check(mode == wanted, Cause::Mode, why)
    }

    /// The same, and the bits above 0777 count.
    pub fn exactly(self, wanted: u32) -> Self {
        let mode = self.mode;
        let why = format!("its mode is {mode:04o}, not {wanted:04o}");
        self.check(mode == wanted, Cause::Mode, why)
    }

    /// At least one of `bits` is set, which lets somebody do `what`.
    pub fn any(self, bits: u32, what: &str) -> Self {
        let mode = self.mode;
        let why = format!("its mode {mode:04o} does not let {what}");
        self.check(mode & bits != 0, Cause::Mode, why)
    }

    /// The owner of a folder can do all there.
    pub fn usable(self) -> Self {
        let ok = self.mode & 0o700 == 0o700;
        self.check(ok, Cause::Mode, "its owner cannot read, write and enter it")
    }

    /// It has one name: none was added, and it was not removed since it was opened. A folder
    /// has a link for each folder in it, so its links tell nothing, and only `file` refuses it.
    pub fn one_link(self) -> Self {
        let has = self.links;
        let ok = has == 1 || self.kind == FileType::Directory;
        self.check(
            ok,
            Cause::HardLinks,
            format!("it has {has} hard links, not 1"),
        )
    }

    pub fn device(self, dev: u64) -> Self {
        let ok = self.dev == dev;
        self.check(ok, Cause::Device, "it is on another file system")
    }

    pub fn filled(self) -> Self {
        let ok = self.len > 0;
        self.check(ok, Cause::Empty, "it is empty")
    }

    pub fn at_most(self, limit: u64) -> Self {
        let has = self.len;
        let why = format!("it has {has} bytes, more than {limit}");
        self.check(has <= limit, Cause::Large, why)
    }

    /// What is wrong, in words.
    pub fn wrong(self) -> Option<String> {
        (!self.wrong.is_empty()).then(|| self.wrong.join(", and "))
    }

    /// Refuse `path`, named as `what`, if anything is wrong.
    pub fn accept(self, what: &str, path: &Path) -> Result<()> {
        let cause = self.cause.unwrap_or(Cause::Unsaid);
        if let Some(wrong) = self.wrong() {
            return Err(Told::of(what, path, &wrong, cause).into());
        }
        Ok(())
    }
}

/// The TOML of the file `path`, named as `what` where it is refused.
pub fn parsed<T: DeserializeOwned>(text: &str, what: &str, path: &Path) -> Result<T> {
    // The parser's own text can quote a value, and so a credential: only the kit's words for
    // the fault, with its place or its key, are shown.
    toml::from_str(text).map_err(|_| match toml::from_str::<toml::Table>(text) {
        Ok(table) => refused::<T>(table.into(), what, path),
        Err(_) => {
            let fault = match parse_at::<toml::Table>(text, path, PART) {
                Err(ConfigError::Parse { fault, at, .. }) => match at {
                    Some((line, column)) => format!("{fault} at line {line}, column {column}"),
                    None => fault.into(),
                },
                _ => "not valid TOML".into(),
            };
            anyhow!("{what} {}: {fault}", path.display())
        }
    })
}

/// The same for a part of the file that is TOML already.
pub fn typed<T: DeserializeOwned>(part: toml::Value, what: &str, path: &Path) -> Result<T> {
    let found = part.clone().try_into();
    // As above, the parser's text stays out.
    found.map_err(|_| refused::<T>(part, what, path))
}

/// The table that stands for a part of a file, for the kit takes a unit's table alone.
const PART: &str = "part";

/// Why `part` is no `T`, in the words of the kit, which hold no value.
fn refused<T: DeserializeOwned>(part: toml::Value, what: &str, path: &Path) -> anyhow::Error {
    let whole = toml::Table::from_iter([(PART.to_owned(), part)]).to_string();
    let fault = match parse_at::<T>(&whole, path, PART) {
        Err(ConfigError::Table { fault, .. }) => fault,
        Err(ConfigError::Invalid(_)) => "it is not a table".into(),
        _ => "a value that is not accepted".into(),
    };
    anyhow!("{what} {}: {fault}", path.display())
}

/// Each folder above `path`, up to `top`, is one of `uid` that nobody else can write.
pub fn above(path: &Path, top: &Path, uid: u32, what: &str) -> Result<()> {
    for dir in path.ancestors().skip(1) {
        let m = look(dir)?;
        let found = Found::new(&m).folder().owner(uid).closed();
        found.accept(what, dir)?;
        if dir == top {
            break;
        }
    }
    Ok(())
}

/// A home that a service can name: the real absolute path, which a list of paths can hold.
pub fn real_home(home: &Path, what: &str) -> Result<()> {
    let at = home.display();
    let wrong = |wrong| Told::of(what, home, wrong, Cause::Path);
    ensure!(home.is_absolute(), wrong("it is not absolute"));
    let colon = home.as_os_str().as_encoded_bytes().contains(&b':');
    ensure!(!colon, wrong("it has a colon"));
    let real = home.canonicalize();
    let real = real.with_context(|| format!("{what} {at}: cannot find its real path"))?;
    ensure!(
        real == home,
        Told::new(
            format!("{what} {at}: its real path is {}", real.display()),
            format!("{what}: its real path is another"),
            Cause::Path,
        )
    );
    Ok(())
}

/// The same where nothing may be there. Any other failure is none of an absence.
pub fn seen(path: &Path) -> Result<Option<Metadata>> {
    match path.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        found => found
            .map(Some)
            .with_context(|| format!("cannot look at {}", path.display())),
    }
}

/// What is at `path` itself, and not where a link leads.
pub fn look(path: &Path) -> Result<Metadata> {
    path.symlink_metadata()
        .with_context(|| format!("cannot look at {}", path.display()))
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use hgl_ai_kit::testing::hub_process::OwnedDir;
    use std::{fs, os::unix::fs::PermissionsExt};

    pub fn chmod(path: &Path, mode: u32) {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    /// A folder of this login with mode 0700, by its real path, and the login.
    pub fn place() -> (OwnedDir, PathBuf, u32) {
        let dir = OwnedDir::new("refusal").unwrap();
        let path = dir.path().canonicalize().unwrap();
        chmod(&path, 0o700);
        let uid = path.metadata().unwrap().uid();
        (dir, path, uid)
    }

    pub fn file(path: &Path, text: &str, mode: u32) {
        fs::write(path, text).unwrap();
        chmod(path, mode);
    }

    /// What stands for root in a test: this login, its folder in `home`, and nothing above the
    /// folder that holds `home`.
    pub fn root_of(home: &Path) -> Root {
        Root {
            uid: unsafe { libc::geteuid() },
            kept: home.join("by-root"),
            top: home.parent().unwrap_or(home).into(),
        }
    }

    /// What the refusal says, with its causes.
    pub fn why<T>(result: Result<T>) -> String {
        format!("{:#}", result.err().expect("not refused"))
    }

    #[test]
    fn each_condition_has_its_words() {
        let (_dir, root, uid) = place();
        let path = root.join("f");
        file(&path, "text", 0o664);
        let m = path.symlink_metadata().unwrap();
        let (gid, other) = (m.gid(), uid + 1);
        let found = || Found::new(&m);
        let fine = found().file().owner(uid).group(gid).mode(0o664);
        let fine = fine.exactly(0o664).one_link().filled().at_most(4);
        let fine = fine.device(m.dev()).any(0o400, "its owner read it");
        assert_eq!(fine.wrong(), None);
        for (found, words) in [
            (found().folder(), "it is not a folder".into()),
            (
                found().owner(other),
                format!("UID {uid} owns it, not {other}"),
            ),
            (
                found().group(gid + 1),
                format!("its group is GID {gid}, not {}", gid + 1),
            ),
            (
                found().closed(),
                "its mode 0664 lets others write it".into(),
            ),
            (found().mode(0o600), "its mode is 0664, not 0600".into()),
            (found().exactly(0o600), "its mode is 0664, not 0600".into()),
            (
                found().any(0o100, "its owner run it"),
                "its mode 0664 does not let its owner run it".into(),
            ),
            (
                found().device(m.dev() + 1),
                "it is on another file system".into(),
            ),
            (found().at_most(3), "it has 4 bytes, more than 3".into()),
        ] {
            assert_eq!(found.wrong(), Some(words));
        }
        assert_eq!(
            why(found().folder().closed().accept("unsafe x", &path)),
            format!(
                "unsafe x {}: it is not a folder, and its mode 0664 lets others write it",
                path.display()
            )
        );
        let says = |path: &Path, check: fn(Found) -> Found| {
            let m = path.symlink_metadata().unwrap();
            check(Found::new(&m)).wrong().unwrap()
        };
        fs::hard_link(&path, root.join("g")).unwrap();
        assert_eq!(says(&path, |f| f.one_link()), "it has 2 hard links, not 1");
        // Opened, and removed since.
        let gone = root.join("gone");
        file(&gone, "", 0o600);
        let open = fs::File::open(&gone).unwrap();
        fs::remove_file(&gone).unwrap();
        let m = open.metadata().unwrap();
        let said = Found::new(&m).file().one_link().wrong();
        assert_eq!(said.unwrap(), "it has 0 hard links, not 1");
        // An entry of an open folder is judged alike.
        let all = |f: Found| {
            let f = f.folder().owner(other).group(gid + 1).closed();
            let f = f.mode(0o600).one_link().device(m.dev() + 1);
            f.at_most(3).wrong().unwrap()
        };
        let m = path.symlink_metadata().unwrap();
        let entry = rustix::fs::lstat(&path).unwrap();
        assert_eq!(all(Found::of(&entry)), all(Found::new(&m)));
        assert_eq!(says(&root, |f| f.file()), "it is no plain file");
        file(&path, "", 0o600);
        assert_eq!(says(&path, |f| f.filled()), "it is empty");
        // A link is neither, wherever it leads.
        std::os::unix::fs::symlink(&root, root.join("link")).unwrap();
        assert!(says(&root.join("link"), |f| f.folder()).contains("not a folder"));
    }

    #[test]
    fn a_cause_is_told_without_a_path_or_a_value() {
        let (_dir, root, _) = place();
        let path = root.join("s3cret");
        file(&path, "", 0o640);
        let m = path.symlink_metadata().unwrap();
        let accept = || Found::new(&m).mode(0o600).accept("unsafe file", &path);
        let open = |result: Result<()>| told(&result.unwrap_err());
        let mode = "unsafe file: its mode is 0640, not 0600";
        assert_eq!(open(accept()), mode);
        // Also below words that hold the path, which stay for the login itself.
        let said = accept().with_context(|| format!("of {}", path.display()));
        assert_eq!(open(said), mode);

        let gone = look(&root.join("s3cret-too")).map(drop);
        let said = open(gone);
        assert!(
            said.ends_with("(os error 2)") && !said.contains("s3cret"),
            "{said}"
        );
        let denied = Err(Errno::ACCESS).context("s3cret");
        assert!(open(denied).ends_with("(os error 13)"));
        let own = io::Error::new(io::ErrorKind::TimedOut, "s3cret ran out of time");
        assert_eq!(open(Err(own.into())), "timed out");
        assert_eq!(open(Err(anyhow!("s3cret"))), Cause::Unsaid.text());

        let link = root.join("link");
        std::os::unix::fs::symlink(&root, &link).unwrap();
        assert_eq!(
            open(real_home(&link, "invalid home")),
            "invalid home: its real path is another"
        );
        for home in ["s3cret", "/s3cret:"] {
            let said = open(real_home(Path::new(home), "invalid home"));
            assert!(!said.contains("s3cret"), "{said}");
        }
    }

    #[test]
    fn a_failure_of_the_helper_has_a_part_and_a_cause_of_the_closed_sets() {
        let (_dir, root, uid) = place();
        let path = root.join("f");
        file(&path, "text", 0o640);
        let m = path.symlink_metadata().unwrap();
        let of = |result: Result<()>| known(&part(Part::Bin, result).unwrap_err()).1;
        let found = |check: fn(Found) -> Found| of(check(Found::new(&m)).accept("x", &path));
        assert_eq!(found(Found::folder), Cause::Kind);
        assert_eq!(found(|f| f.mode(0o600)), Cause::Mode);
        assert_eq!(found(|f| f.at_most(3)), Cause::Large);
        assert_eq!(found(|f| f.also(false, "s3cret")), Cause::Unsaid);
        let other = || Found::new(&m).owner(uid + 1);
        assert_eq!(of(other().accept("x", &path)), Cause::Owner);
        // The first of two.
        assert_eq!(of(other().mode(0o600).accept("x", &path)), Cause::Owner);
        for (code, cause) in [
            (Errno::NOENT, Cause::Missing),
            (Errno::ACCESS, Cause::Denied),
            (Errno::NOTDIR, Cause::Kind),
            (Errno::LOOP, Cause::Link),
            (Errno::IO, Cause::System),
        ] {
            assert_eq!(of(Err(code).context("s3cret")), cause);
        }
        assert_eq!(of(Err(anyhow!("s3cret"))), Cause::Unsaid);
        // The inner part is the closer one, and the login itself reads all.
        let accept = || Found::new(&m).mode(0o600).accept("x", &path);
        let inner = part(Part::Request, part(Part::Bin, accept()));
        assert_eq!(why(part(Part::Bin, accept())), why(accept()));
        assert_eq!(known(&inner.unwrap_err()), (Part::Bin, Cause::Mode));
        let bare = known(&accept().unwrap_err());
        assert_eq!(bare, (Part::Call, Cause::Mode));
        // No code is there twice.
        for one in Part::ALL {
            assert_eq!(Part::of_code(one.code()), Some(*one));
        }
        for one in Cause::ALL {
            assert_eq!(Cause::of_code(one.code()), Some(*one));
        }
    }

    #[test]
    fn a_home_is_refused_with_the_check_that_failed() {
        let (_dir, root, _) = place();
        let check = |home: &Path| real_home(home, "invalid home");
        check(&root).unwrap();
        let (colon, link, gone) = (root.join("a:b"), root.join("link"), root.join("gone"));
        fs::create_dir(&colon).unwrap();
        std::os::unix::fs::symlink(&root, &link).unwrap();
        for (home, wrong) in [
            (Path::new("home"), "it is not absolute".into()),
            (&colon, "it has a colon".into()),
            (&link, format!("its real path is {}", root.display())),
        ] {
            let said = format!("invalid home {}: {wrong}", home.display());
            assert_eq!(why(check(home)), said);
        }
        let said = why(check(&gone));
        let at = format!(
            "invalid home {}: cannot find its real path: ",
            gone.display()
        );
        assert!(
            said.starts_with(&at) && said.contains("os error 2"),
            "{said}"
        );
    }

    #[test]
    fn only_what_is_not_there_is_absent() {
        let (_dir, root, _) = place();
        let path = root.join("f");
        assert!(seen(&path).unwrap().is_none());
        file(&path, "", 0o600);
        assert!(seen(&path).unwrap().is_some());
        let below = path.join("g");
        let said = why(seen(&below));
        let at = format!("cannot look at {}: ", below.display());
        assert!(
            said.starts_with(&at) && said.contains("os error 20"),
            "{said}"
        );
    }

    #[test]
    fn a_malformed_file_is_named_without_its_text() {
        #[derive(Debug, serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Record {
            #[allow(dead_code)]
            keys: Vec<String>,
        }
        let path = Path::new("/f/record");
        let read = |text| parsed::<toml::Table>(text, "invalid record", path);
        assert!(read("a = 1").is_ok());
        assert_eq!(
            why(read("a = 1\na = 's3cret'\n")),
            "invalid record /f/record: duplicate key at line 2, column 1"
        );
        // The parser quotes a value of a wrong type.
        let wrong = "keys = 's3cret'\n";
        let own = toml::from_str::<Record>(wrong).unwrap_err();
        assert!(own.message().contains("s3cret"));
        for (text, fault) in [
            (wrong, "a value of the wrong type, in `keys`"),
            ("keys = []\nother = 's3cret'\n", "unknown key `other`"),
            ("", "missing key `keys`"),
        ] {
            let said = why(parsed::<Record>(text, "invalid record", path));
            assert_eq!(said, format!("invalid record /f/record: {fault}"));
            let part = toml::Value::Table(toml::from_str(text).unwrap());
            let said = why(typed::<Record>(part, "invalid part", path));
            assert_eq!(said, format!("invalid part /f/record: {fault}"));
        }
        let part = toml::Value::from("s3cret");
        assert_eq!(
            why(typed::<Record>(part, "invalid part", path)),
            "invalid part /f/record: it is not a table"
        );
    }

    #[test]
    fn each_folder_above_is_checked_up_to_the_top() {
        let (_dir, root, uid) = place();
        let inner = root.join("a/b");
        fs::create_dir_all(&inner).unwrap();
        chmod(&root.join("a"), 0o755);
        chmod(&inner, 0o755);
        let file = inner.join("file");
        let check = |uid| above(&file, &root, uid, "unsafe parent");
        check(uid).unwrap();
        assert_eq!(
            why(check(uid + 1)),
            format!(
                "unsafe parent {}: UID {uid} owns it, not {}",
                inner.display(),
                uid + 1
            )
        );
        for dir in [root.join("a"), root.clone()] {
            chmod(&dir, 0o775);
            assert_eq!(
                why(check(uid)),
                format!(
                    "unsafe parent {}: its mode 0775 lets others write it",
                    dir.display()
                )
            );
            chmod(&dir, 0o755);
        }
        // Above the top nothing is asked.
        above(&file, &inner, uid, "unsafe parent").unwrap();
        let gone = why(above(&root.join("x/y"), &root, uid, "unsafe parent"));
        let at = format!("cannot look at {}: ", root.join("x").display());
        assert!(
            gone.starts_with(&at) && gone.contains("os error 2"),
            "{gone}"
        );
    }
}
