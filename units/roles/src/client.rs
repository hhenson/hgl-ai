//! The client of a turn (hgl-ai#8575). The role that serves a turn goes on with the program it
//! was started from. So the commands in the turn come from a copy of that one, and not from
//! the staged place, where a later program can stand by then. `hgl-ai` starts it
//! (units/cli/src/worker_client.rs).
use crate::Env;
use std::{
    ffi::OsStr,
    fs::File,
    io,
    os::unix::fs::{FileExt as _, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::OnceLock,
};
use tempfile::TempDir;

/// Names the copy to `hgl-ai` in the turn.
pub const CLIENT_ENV: &str = "HGL_AI_ROLES_CLIENT";

static SERVING: OnceLock<File> = OnceLock::new();

/// Keep the file of this process open, for the turn that it may serve. The program calls this
/// before all else. Without it, as in a test that is not the program, a turn has the staged
/// client.
pub fn hold() {
    match serving() {
        Ok(file) => drop(SERVING.set(file)),
        Err(e) => tracing::warn!("the file of this program cannot be kept: {e}"),
    }
}

#[cfg(target_os = "linux")]
fn serving() -> io::Result<File> {
    File::open("/proc/self/exe")
}

/// macOS has the file by its path alone, and another can stand there since the start. Then
/// this process becomes that one, before it has done anything: what serves the turn and what
/// the turn starts are one program.
#[cfg(not(target_os = "linux"))]
fn serving() -> io::Result<File> {
    use std::os::unix::process::CommandExt as _;
    /// Set for the second start, which makes no third.
    const AGAIN: &str = "HGL_AI_ROLES_AGAIN";
    let path = std::env::current_exe()?;
    serving_at(&path, image(), std::env::var_os(AGAIN).is_some(), |path| {
        std::process::Command::new(path)
            .args(std::env::args_os().skip(1))
            .env(AGAIN, "1")
            .exec()
    })
}

#[cfg(any(test, not(target_os = "linux")))]
fn serving_at(
    path: &Path,
    header: &[u8],
    again: bool,
    exec: impl FnOnce(&Path) -> io::Error,
) -> io::Result<File> {
    let file = File::open(path)?;
    if begins_with(&file, header)? {
        return Ok(file);
    }
    if again {
        return Err(io::Error::other("it is not the one at its path"));
    }
    Err(exec(path))
}

/// The Mach-O header of this process with its load commands, as its file begins. The linker's
/// UUID of the program is among them.
#[cfg(not(target_os = "linux"))]
fn image() -> &'static [u8] {
    unsafe extern "C" {
        fn _dyld_get_image_header(index: u32) -> *const u8;
    }
    /// `mach_header_64`, with `sizeofcmds` as its sixth word.
    const HEADER: usize = 32;
    // SAFETY: image 0 is the program itself. It stays mapped, and begins with its header and
    // the load commands, of the length that the header gives.
    unsafe {
        let start = _dyld_get_image_header(0);
        let commands = start.cast::<u32>().add(5).read();
        std::slice::from_raw_parts(start, HEADER + commands as usize)
    }
}

#[cfg(any(test, not(target_os = "linux")))]
fn begins_with(file: &File, bytes: &[u8]) -> io::Result<bool> {
    let mut read = vec![0; bytes.len()];
    match file.read_exact_at(&mut read, 0) {
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(false),
        done => done.map(|()| read == bytes),
    }
}

fn copy_all(from: &File, to: &mut File) -> io::Result<()> {
    let mut buf = [0u8; 64 * 1024];
    let mut offset = 0u64;
    loop {
        match from.read_at(&mut buf, offset) {
            Ok(0) => return Ok(()),
            Ok(n) => {
                io::Write::write_all(to, &buf[..n])?;
                offset += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
}

/// The program for the commands of one turn, in a directory of its own. It is gone when this
/// is dropped.
pub struct Client {
    _keep: TempDir,
    dir: PathBuf,
}

impl Client {
    /// None where it cannot be made: the turn then has the staged client.
    pub fn of(env: &Env) -> Option<Self> {
        Self::make(env, SERVING.get()?)
            .inspect_err(|e| tracing::warn!("the turn gets the staged client: {e}"))
            .ok()
    }

    fn make(env: &Env, serving: &File) -> io::Result<Self> {
        let parent = env
            .get(OsStr::new("TMPDIR"))
            .filter(|v| !v.is_empty())
            .map_or_else(std::env::temp_dir, PathBuf::from)
            .canonicalize()?;
        let keep = tempfile::Builder::new()
            .prefix("roles-client-")
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in(parent)?;
        let dir = keep.path().to_owned();
        let client = Self { _keep: keep, dir };
        let mut options = File::options();
        options.write(true).create_new(true).mode(0o500);
        copy_all(serving, &mut options.open(client.program())?)?;
        Ok(client)
    }

    /// What the run has to be able to read.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The value of [`CLIENT_ENV`].
    pub fn program(&self) -> PathBuf {
        self.dir.join("hgl-ai-roles")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn a_turn_has_the_program_that_serves_it_after_an_exchange() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let staged = root.join("staged");
        fs::write(&staged, "old").unwrap();
        let serving = File::open(&staged).unwrap();
        fs::write(root.join("new"), "new").unwrap();
        fs::rename(root.join("new"), &staged).unwrap();
        let env: Env = [("TMPDIR".into(), root.into())].into();
        for _ in 0..2 {
            let client = Client::make(&env, &serving).unwrap();
            let program = client.program();
            assert_eq!(fs::read(&program).unwrap(), b"old");
            assert_eq!(
                program.metadata().unwrap().permissions().mode() & 0o777,
                0o500
            );
            assert!(program.starts_with(client.dir()));
            drop(client);
            assert!(!program.parent().unwrap().exists());
        }
    }

    #[test]
    fn a_file_is_known_by_how_it_begins() {
        let mut file = tempfile::tempfile().unwrap();
        io::Write::write_all(&mut file, b"header and more").unwrap();
        assert!(begins_with(&file, b"header").unwrap());
        assert!(!begins_with(&file, b"Header").unwrap());
        assert!(!begins_with(&file, b"header and more than that").unwrap());
    }

    #[test]
    fn a_replaced_program_restarts_once_and_stops_on_the_second_mismatch() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("roles");
        fs::write(&path, b"old-image-body").unwrap();
        let kept = serving_at(&path, b"old-image", false, |_| panic!("must not restart")).unwrap();
        assert!(begins_with(&kept, b"old-image").unwrap());

        fs::write(&path, b"new-image-body").unwrap();
        let mut restarted = None;
        let err = serving_at(&path, b"old-image", false, |p| {
            restarted = Some(p.to_owned());
            io::Error::other("exec")
        })
        .unwrap_err();
        assert_eq!(restarted.as_deref(), Some(path.as_path()));
        assert_eq!(err.to_string(), "exec");

        let err = serving_at(&path, b"old-image", true, |_| {
            panic!("must not restart twice")
        })
        .unwrap_err();
        assert!(err.to_string().contains("not the one at its path"), "{err}");
    }

    /// The program that was at the path at the start, and another that took its place.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_kept_file_is_that_of_the_running_program() {
        let own = File::open(std::env::current_exe().unwrap()).unwrap();
        assert!(begins_with(&own, image()).unwrap());
        assert!(!begins_with(&File::open("/bin/sh").unwrap(), image()).unwrap());
    }
}
