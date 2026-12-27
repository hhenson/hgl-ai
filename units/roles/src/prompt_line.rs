//! The line that brings the adaptor its prompt (hgl-ai#6097).
//!
//! An adaptor takes the end of its stdin for the end of its prompt. With a pipe it so takes
//! the death of its role for a whole prompt, or an empty one, and starts a model that no
//! recovery knows. So stdin is a socket, and a word that the role has not read lies in it
//! until the prompt is whole. Where the role's end closes over such a word, Linux gives the
//! reader `ECONNRESET` in place of the end, and an adaptor that cannot read its prompt
//! starts nothing. It gives that once: whoever reads on after it gets the end. Elsewhere the reader gets the end, as with a pipe.
use anyhow::Result;
use std::{io::Write as _, os::fd::OwnedFd, os::unix::net::UnixStream as Pair, process::Stdio};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::UnixStream,
};

pub struct PromptLine(UnixStream);

impl PromptLine {
    /// The role's end, and the stdin of the command.
    pub fn new() -> Result<(Self, Stdio)> {
        let (line, stdin) = Self::pair()?;
        Ok((line, OwnedFd::from(stdin).into()))
    }

    fn pair() -> Result<(Self, Pair)> {
        let (role, mut stdin) = Pair::pair()?;
        stdin.write_all(b"\n")?;
        // Only this end: the adaptor's reads wait.
        role.set_nonblocking(true)?;
        Ok((Self(UnixStream::from_std(role)?), stdin))
    }

    pub async fn write(&mut self, prompt: &str) -> Result<()> {
        Ok(self.0.write_all(prompt.as_bytes()).await?)
    }

    /// The prompt is whole: the adaptor may act on it. Dropped without this, it may not.
    pub async fn end(mut self) -> Result<()> {
        self.0.read_exact(&mut [0]).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read as _;

    #[tokio::test]
    async fn only_a_prompt_that_was_ended_has_an_end() {
        for (text, ended) in [("", false), ("half", false), ("whole", true)] {
            let (mut line, mut stdin) = PromptLine::pair().unwrap();
            line.write(text).await.unwrap();
            if ended {
                line.end().await.unwrap();
            } else {
                drop(line);
            }
            let mut read = Vec::new();
            let end = stdin.read_to_end(&mut read);
            assert_eq!(read, text.as_bytes());
            if ended || cfg!(not(target_os = "linux")) {
                end.unwrap();
            } else {
                let kind = end.unwrap_err().kind();
                assert_eq!(kind, std::io::ErrorKind::ConnectionReset);
            }
        }
    }
}
