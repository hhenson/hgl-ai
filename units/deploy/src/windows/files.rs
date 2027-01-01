//! The files of a pair: `journal`, `lock`, and in each of `a` and `b` the program, `program`
//! (what it is), `since` (the last event before its last start) and `instance` (its last
//! process that was healthy).
//!
//! A slot has a program only where the text beside it names one with the SHA-256 of the
//! file. So a cut between the two files leaves no program, and never a wrong one.
use super::{Mark, Selection, Slot};
use crate::image::Image;
use anyhow::{Context as _, Result, bail, ensure};
use hgl_ai_kit::Place;
use sha2::{Digest as _, Sha256};
use std::fs::{self, File, TryLockError};
use std::io::{ErrorKind, Read as _, Write as _};
use std::path::{Path, PathBuf};

/// What a slot has instead of a program.
const NONE: &str = "none\n";

/// The line in `program`: `COMMIT.BUILD SHA256 MARK`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Program {
    pub(super) release: String,
    pub(super) digest: String,
    pub(super) mark: Mark,
}

impl Program {
    /// The commit that the program states.
    pub(super) fn commit(&self) -> Result<String> {
        Ok(Image::parse(&self.release)?.version)
    }

    fn parse(line: &str) -> Option<Self> {
        let words: Vec<_> = line.strip_suffix('\n')?.split(' ').collect();
        let [release, digest, mark] = words[..] else {
            return None;
        };
        Image::parse(release).ok()?;
        Some(Self {
            release: release.into(),
            digest: digest.into(),
            mark: Mark::parse(mark)?,
        })
    }

    fn line(&self) -> String {
        format!("{} {} {}\n", self.release, self.digest, self.mark.word())
    }
}

impl Mark {
    const ALL: [Self; 3] = [Self::Fresh, Self::Proved, Self::Rejected];

    pub(super) fn word(self) -> &'static str {
        match self {
            Self::Fresh => "fresh",
            Self::Proved => "proved",
            Self::Rejected => "rejected",
        }
    }

    fn parse(word: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|mark| mark.word() == word)
    }
}

/// `PID BEGAN ID`, with the start in Unix milliseconds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Instance {
    pub(super) pid: u32,
    pub(super) began: i64,
    pub(super) id: String,
}

pub(super) struct Files {
    root: PathBuf,
    program: String,
    /// No link is on the way to a slot, and none can get there meanwhile.
    #[cfg(windows)]
    _pins: [hgl_ai_kit::windows::Directory; 2],
}

impl Files {
    pub(super) fn open(root: &Path, program: &str) -> Result<Self> {
        for slot in ["a", "b"] {
            let dir = root.join(slot);
            ensure!(dir.is_dir(), "no directory {}", dir.display());
        }
        #[cfg(windows)]
        let pin = |slot| {
            let dir = root.join(slot);
            hgl_ai_kit::windows::Directory::open(&dir, false)
                .with_context(|| format!("unsafe directory {}", dir.display()))
        };
        Ok(Self {
            root: root.into(),
            program: program.into(),
            #[cfg(windows)]
            _pins: [pin("a")?, pin("b")?],
        })
    }

    /// Held until the file is dropped, also by a crash.
    pub(super) fn lock(&self) -> Result<File> {
        let mut options = fs::OpenOptions::new();
        let options = options.create(true).truncate(false).write(true);
        let file = options.open(self.root.join("lock"))?;
        match file.try_lock() {
            Ok(()) => Ok(file),
            Err(TryLockError::WouldBlock) => bail!("another command is at work on this pair"),
            Err(TryLockError::Error(e)) => Err(e.into()),
        }
    }

    fn dir(&self, slot: Slot) -> PathBuf {
        self.root.join(slot.letter())
    }

    pub(super) fn program(&self, slot: Slot) -> PathBuf {
        self.dir(slot).join(&self.program)
    }

    fn staged(&self, slot: Slot) -> PathBuf {
        self.dir(slot).join(format!("{}.new", self.program))
    }

    /// None: it is missing or says nothing that is known.
    pub(super) fn journal(&self) -> Result<Option<Selection>> {
        let text = read(&self.root.join("journal"))?;
        Ok(text.as_deref().and_then(Selection::parse))
    }

    pub(super) fn write_journal(&self, to: Selection) -> Result<()> {
        let text = to.text().context("no selection for a journal")?;
        publish(&self.root.join("journal"), &format!("{text}\n"))
    }

    /// What the text says, whatever the file is.
    pub(super) fn noted(&self, slot: Slot) -> Result<Option<Program>> {
        let text = read(&self.dir(slot).join("program"))?;
        Ok(text.as_deref().and_then(Program::parse))
    }

    pub(super) fn note(&self, slot: Slot, program: &Program) -> Result<()> {
        publish(&self.dir(slot).join("program"), &program.line())
    }

    /// The program of a slot, if its file is the one that the text names.
    pub(super) fn whole(&self, slot: Slot) -> Result<Option<Program>> {
        let Some(noted) = self.noted(slot)? else {
            return Ok(None);
        };
        let file = match File::open(self.program(slot)) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            file => file?,
        };
        let same = copy(file, None)? == noted.digest;
        Ok(same.then_some(noted))
    }

    /// Copy a program to its place beside that of the slot, and check what was copied.
    pub(super) fn stage(&self, slot: Slot, from: &Path, digest: &str) -> Result<()> {
        let open = File::open(from).with_context(|| format!("cannot read {}", from.display()));
        let to = self.staged(slot);
        let mut file = File::create(&to)?;
        let found = copy(open?, Some(&mut file))?;
        file.sync_all()?;
        drop(file);
        if found != digest {
            fs::remove_file(&to)?;
            bail!("{} has the SHA-256 {found}, not {digest}", from.display());
        }
        // What the disk has now, and not what was meant for it.
        same(&to, digest)
    }

    /// The staged program is that of the slot, if it still has this digest. It can be called
    /// again after a failure.
    pub(super) fn put(&self, slot: Slot, release: &str, digest: &str) -> Result<()> {
        let (staged, program) = (self.staged(slot), self.program(slot));
        if staged.try_exists()? {
            same(&staged, digest)?;
            publish(&self.dir(slot).join("program"), NONE)?;
            replace(&staged, &program)?;
        } else {
            // It got to its place before the failure.
            same(&program, digest).context("no staged program")?;
        }
        self.note(
            slot,
            &Program {
                release: release.into(),
                digest: digest.into(),
                mark: Mark::Fresh,
            },
        )
    }

    pub(super) fn clear(&self, slot: Slot) -> Result<()> {
        publish(&self.dir(slot).join("program"), NONE)?;
        match fs::remove_file(self.program(slot)) {
            // It is no program of the slot any more. The next one takes its place.
            Err(e) if e.kind() == ErrorKind::NotFound || held(&e) => Ok(()),
            done => Ok(done?),
        }
    }

    pub(super) fn since(&self, slot: Slot) -> Result<Option<Place>> {
        let text = read(&self.dir(slot).join("since"))?;
        let place = text.as_deref().and_then(|text| {
            let (stream, seq) = text.strip_suffix('\n')?.split_once(' ')?;
            Some(Place::new(stream, seq.parse().ok()?))
        });
        Ok(place)
    }

    pub(super) fn note_since(&self, slot: Slot, place: &Place) -> Result<()> {
        let text = format!("{} {}\n", place.stream, place.seq);
        publish(&self.dir(slot).join("since"), &text)
    }

    pub(super) fn instance(&self, slot: Slot) -> Option<Instance> {
        let text = read(&self.dir(slot).join("instance")).ok()??;
        let words: Vec<_> = text.strip_suffix('\n')?.split(' ').collect();
        let [pid, began, id] = words[..] else {
            return None;
        };
        Some(Instance {
            pid: pid.parse().ok()?,
            began: began.parse().ok()?,
            id: id.into(),
        })
    }

    pub(super) fn note_instance(&self, slot: Slot, now: &Instance) -> Result<()> {
        let text = format!("{} {} {}\n", now.pid, now.began, now.id);
        publish(&self.dir(slot).join("instance"), &text)
    }
}

/// Windows lets nobody replace or remove the program of a process.
fn held(e: &std::io::Error) -> bool {
    /// `ERROR_ACCESS_DENIED` and `ERROR_SHARING_VIOLATION`.
    const HELD: [Option<i32>; 2] = [Some(5), Some(32)];
    cfg!(windows) && HELD.contains(&e.raw_os_error())
}

pub(super) fn in_use(e: &anyhow::Error) -> bool {
    e.downcast_ref().is_some_and(held)
}

fn read(path: &Path) -> Result<Option<String>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(String::from_utf8_lossy(&bytes).into_owned())),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("cannot read {}", path.display())),
    }
}

/// An error if the file has another SHA-256.
fn same(path: &Path, digest: &str) -> Result<()> {
    let found = copy(File::open(path)?, None)?;
    let name = path.display();
    ensure!(
        found == digest,
        "{name} has the SHA-256 {found}, not {digest}"
    );
    Ok(())
}

/// The SHA-256 of what is read, and a copy of just that.
fn copy(mut from: File, mut to: Option<&mut File>) -> Result<String> {
    let mut sum = Sha256::new();
    let mut part = vec![0; 1 << 20];
    loop {
        match from.read(&mut part)? {
            0 => return Ok(hex::encode(sum.finalize())),
            n => {
                sum.update(&part[..n]);
                if let Some(to) = &mut to {
                    to.write_all(&part[..n])?;
                }
            }
        }
    }
}

/// Replace a text: all of it or nothing, and on the disk.
fn publish(path: &Path, text: &str) -> Result<()> {
    let mut name = path.as_os_str().to_owned();
    name.push(".new");
    let new = PathBuf::from(name);
    let mut file = File::create(&new)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    drop(file);
    replace(&new, path)
}

#[cfg(windows)]
fn replace(from: &Path, to: &Path) -> Result<()> {
    super::native::replace(from, to)
}

#[cfg(not(windows))]
fn replace(from: &Path, to: &Path) -> Result<()> {
    fs::rename(from, to)?;
    let dir = to.parent().context("a file with no directory")?;
    Ok(File::open(dir)?.sync_all()?)
}
