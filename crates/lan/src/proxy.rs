//! The ssh ProxyCommand (`ProxyCommand hgl-ai lan ssh-proxy %h %p`): resolve, connect,
//! then relay stdin and stdout. ssh still checks the host key against the name it was
//! given, so a LAN endpoint that changes hands after the probe fails closed.

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio::net::TcpStream;
use tokio::time::timeout;

use crate::{Path, Probe, Resolution, Resolver, Service};

/// Connects to `peer` on the resolved path; a LAN endpoint that no longer answers falls
/// back to Tailscale and is forgotten.
pub async fn connect<P: Probe>(
    resolver: &Resolver<P>,
    peer: &str,
    service: Service,
) -> io::Result<(TcpStream, Resolution)> {
    let r = resolver.resolve(peer, service).await;
    if let Path::Lan(addr) = r.path {
        match timeout(resolver.step(), TcpStream::connect(addr)).await {
            Ok(Ok(s)) => return Ok((s, r)),
            _ => {
                tracing::warn!(peer, endpoint = %addr, "LAN endpoint stopped answering; using tailscale");
                resolver.forget(peer);
            }
        }
    }
    let s = TcpStream::connect((peer, service.port())).await?;
    Ok((
        s,
        Resolution {
            path: Path::Tailscale,
            cached: false,
            ..r
        },
    ))
}

/// Relays `input` to `stream` and `stream` to `output` until the far end closes. End of
/// `input` half-closes the stream; the relay still waits for the far end.
pub async fn relay<I, O, S>(mut input: I, mut output: O, stream: S) -> io::Result<()>
where
    I: AsyncRead + Unpin,
    O: AsyncWrite + Unpin,
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (mut rd, mut wr) = tokio::io::split(stream);
    let up = async {
        tokio::io::copy(&mut input, &mut wr).await?;
        wr.shutdown().await
    };
    let down = async {
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let n = rd.read(&mut buf).await?;
            if n == 0 {
                return output.flush().await;
            }
            output.write_all(&buf[..n]).await?;
            output.flush().await?;
        }
    };
    tokio::pin!(up, down);
    tokio::select! {
        r = &mut down => r,
        r = &mut up => {
            r?;
            down.await
        }
    }
}

struct Stdout(tokio::io::Stdout);

impl AsyncWrite for Stdout {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        stdout_result(Pin::new(&mut self.0).poll_write(cx, buf))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        stdout_result(Pin::new(&mut self.0).poll_flush(cx))
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        stdout_result(Pin::new(&mut self.0).poll_shutdown(cx))
    }
}

fn stdout_result<T>(result: Poll<io::Result<T>>) -> Poll<io::Result<T>> {
    match result {
        Poll::Ready(Err(e)) if e.kind() == io::ErrorKind::BrokenPipe => std::process::exit(0),
        result => result,
    }
}

/// The ProxyCommand: one connection to `peer:port`.
pub async fn ssh<P: Probe>(resolver: &Resolver<P>, peer: &str, port: u16) -> io::Result<()> {
    let (stream, _) = connect(resolver, peer, Service::Ssh(port)).await?;
    let _ = stream.set_nodelay(true);
    relay(tokio::io::stdin(), Stdout(tokio::io::stdout()), stream).await
}
