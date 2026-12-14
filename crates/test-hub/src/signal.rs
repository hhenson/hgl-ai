//! Pipe rendezvous for a test and its scripted children.
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    net::unix::pipe,
};

/// A line written by a child can arrive before the test awaits it.
pub struct Signal {
    reader: tokio::sync::Mutex<BufReader<pipe::Receiver>>,
    _writer: fs::File,
}

fn fifo(path: &Path) -> (pipe::Receiver, fs::File) {
    let name = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: name is a live NUL-terminated path.
    assert_eq!(
        unsafe { libc::mkfifo(name.as_ptr(), 0o600) },
        0,
        "{}",
        std::io::Error::last_os_error()
    );
    let reader = pipe::OpenOptions::new().open_receiver(path).unwrap();
    let writer = fs::OpenOptions::new().write(true).open(path).unwrap();
    (reader, writer)
}

impl Signal {
    pub fn new(path: &Path) -> Self {
        let (reader, writer) = fifo(path);
        Self {
            reader: tokio::sync::Mutex::new(BufReader::new(reader)),
            _writer: writer,
        }
    }

    pub async fn next(&self) -> String {
        let mut line = String::new();
        self.reader.lock().await.read_line(&mut line).await.unwrap();
        line.trim_end().to_owned()
    }
}

/// Hold one child at `read -r token < path`. Release it even on unwind.
/// A later invocation (e.g. after redelivery) reads the regular file.
pub struct Gate {
    path: PathBuf,
    _reader: pipe::Receiver,
    writer: fs::File,
}

impl Gate {
    pub fn new(path: &Path) -> Self {
        let (reader, writer) = fifo(path);
        Self {
            path: path.into(),
            _reader: reader,
            writer,
        }
    }

    pub fn release(&self) {
        self.open().unwrap();
    }

    fn open(&self) -> std::io::Result<()> {
        let mut next = self.path.as_os_str().to_owned();
        next.push(".open");
        fs::write(&next, "go\n")?;
        fs::rename(next, &self.path)?;
        (&self.writer).write_all(b"go\n")
    }
}

impl Drop for Gate {
    fn drop(&mut self) {
        if !self.path.is_file() {
            let _ = self.open();
        }
    }
}
