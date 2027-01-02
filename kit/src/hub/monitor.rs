//! HTTP/1.0 reader for the hub's monitor port (`/varz`, `/jsz`, hgl-ai#8830).

use std::net::SocketAddr;

use anyhow::{Context, Result, ensure};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;

/// Read the body of a 200 response for `path` from the hub's monitor port at `monitor`.
/// Refuses a reply over `most` bytes, a non-200 status, malformed headers, or a body whose
/// length differs from its `Content-Length`.
pub async fn get(monitor: SocketAddr, path: &str, most: u64) -> Result<Vec<u8>> {
    check_path(path)?;
    let socket = TcpStream::connect(monitor)
        .await
        .context("the hub's monitor port cannot be reached")?;
    exchange(socket, monitor, path, most).await
}

fn check_path(path: &str) -> Result<()> {
    ensure!(
        path.starts_with('/') && !path.bytes().any(|b| b <= b' ' || b == 0x7f),
        "invalid monitor path {path:?}"
    );
    Ok(())
}

// new-copy: exception: moved to kit for hgl-ai#8830; bridge and watcher copies removed in hgl-ai#8830
async fn exchange<S>(mut stream: S, monitor: SocketAddr, path: &str, most: u64) -> Result<Vec<u8>>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    // To a request of HTTP/1.0 the body comes whole, and ends with the connection.
    let request = format!("GET {path} HTTP/1.0\r\nHost: {monitor}\r\n\r\n");
    stream.write_all(request.as_bytes()).await?;
    stream.flush().await?;
    let mut answer = Vec::new();
    stream
        .take(most.saturating_add(1))
        .read_to_end(&mut answer)
        .await?;
    ensure!(
        answer.len() as u64 <= most,
        "the hub's monitor answer for {path} is over {most} bytes"
    );
    body(&answer).map(Into::into)
}

/// The body of a 200 response, refusing a body that differs from its `Content-Length`.
// new-copy: exception: moved to kit for hgl-ai#8830; bridge and watcher copies removed in hgl-ai#8830
pub fn body(answer: &[u8]) -> Result<&[u8]> {
    const END: &[u8] = b"\r\n\r\n";
    let end = answer.windows(END.len()).position(|w| w == END);
    let end = end.context("the hub's monitor port does not speak HTTP")?;
    let head = String::from_utf8_lossy(&answer[..end]);
    let mut lines = head.lines();
    let status = lines.next().unwrap_or_default();
    let mut words = status.split_ascii_whitespace();
    let http = words
        .next()
        .is_some_and(|w| matches!(w, "HTTP/1.0" | "HTTP/1.1"));
    ensure!(
        http && words.next() == Some("200"),
        "the hub's monitor port gave no 200"
    );
    let body = &answer[end + END.len()..];
    for header in lines {
        let (name, value) = header.split_once(':').context("invalid HTTP header")?;
        if name.eq_ignore_ascii_case("Content-Length") {
            let value = value.trim();
            ensure!(
                !value.is_empty()
                    && value.bytes().all(|b| b.is_ascii_digit())
                    && value.parse::<usize>() == Ok(body.len()),
                "the monitor body differs from its Content-Length"
            );
        }
    }
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_whole_200_answer_counts() {
        let answer = b"HTTP/1.0 200 OK\r\nContent-Type: application/json\r\n\r\n{\"a\":1}";
        assert_eq!(body(answer).unwrap(), b"{\"a\":1}");
        let http11 = b"HTTP/1.1 200 OK\r\nA: b\r\n\r\n{}";
        assert_eq!(body(http11).unwrap(), b"{}");

        for n in [7, 8, 6, 0] {
            let reply = format!("HTTP/1.0 200 OK\r\ncontent-length: {n}\r\n\r\n{{\"a\":1}}");
            assert_eq!(body(reply.as_bytes()).is_ok(), n == 7, "length {n}");
        }
        for bad in [
            "HTTP/1.0 404 Not Found\r\n\r\n{}",
            "HTTP/1.0 503 Service Unavailable\r\n\r\n{}",
            "HTTP/1.0 200 OK\r\n",
            "HTTP/1.0 200 OK",
            "HTTP/1.0\r\n200 : x\r\n\r\n{}",
            "HTTP/2 200 OK\r\n\r\n{}",
            "HTTP/1.0 200 OK\r\nNotAHeader\r\n\r\n{}",
            "HTTP/1.0 200 OK\r\nContent-Length: \r\n\r\n{}",
            "HTTP/1.0 200 OK\r\nContent-Length: +2\r\n\r\n{}",
            "HTTP/1.0 200 OK\r\nContent-Length: 2\r\nContent-Length: 3\r\n\r\n{}",
            "INFO {}\r\n\r\n200",
            "",
        ] {
            assert!(body(bad.as_bytes()).is_err(), "{bad:?}");
        }
    }

    async fn round_trip(
        addr: SocketAddr,
        path: &str,
        most: u64,
        reply: &'static [u8],
    ) -> (String, Result<Vec<u8>>) {
        let (client, mut server) = tokio::io::duplex(4096);
        let serve = async move {
            let mut req = Vec::new();
            let mut buf = [0u8; 256];
            while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = server.read(&mut buf).await.unwrap();
                if n == 0 {
                    break;
                }
                req.extend_from_slice(&buf[..n]);
            }
            server.write_all(reply).await.unwrap();
            server.shutdown().await.unwrap();
            String::from_utf8(req).unwrap()
        };
        tokio::join!(serve, exchange(client, addr, path, most))
    }

    #[tokio::test]
    async fn exchange_sends_http_1_0_and_enforces_the_byte_limit() {
        let v4: SocketAddr = "127.0.0.1:8323".parse().unwrap();
        let reply = b"HTTP/1.0 200 OK\r\nContent-Length: 7\r\n\r\n{\"a\":1}";
        let (req, got) = round_trip(v4, "/varz", reply.len() as u64, reply).await;
        assert_eq!(req, "GET /varz HTTP/1.0\r\nHost: 127.0.0.1:8323\r\n\r\n");
        assert_eq!(got.unwrap(), b"{\"a\":1}");

        // One byte over the limit is refused.
        let (_, over) = round_trip(v4, "/varz", (reply.len() - 1) as u64, reply).await;
        let err = over.unwrap_err().to_string();
        assert!(err.contains("is over"), "{err}");

        // A short body is refused even when within the byte limit.
        let short = b"HTTP/1.0 200 OK\r\nContent-Length: 10\r\n\r\n{\"a\":1}";
        let (_, cut) = round_trip(v4, "/jsz?streams=true&config=true", 1024, short).await;
        let err = cut.unwrap_err().to_string();
        assert!(err.contains("Content-Length"), "{err}");

        // IPv6 host formatting uses brackets as HTTP Host requires.
        let v6: SocketAddr = "[::1]:8323".parse().unwrap();
        let (req, got) = round_trip(v6, "/jsz?streams=true&config=true", 1024, reply).await;
        assert_eq!(
            req,
            "GET /jsz?streams=true&config=true HTTP/1.0\r\nHost: [::1]:8323\r\n\r\n"
        );
        assert_eq!(got.unwrap(), b"{\"a\":1}");
    }

    #[test]
    fn invalid_paths_are_refused() {
        for ok in ["/varz", "/jsz?streams=true&config=true"] {
            assert!(check_path(ok).is_ok(), "{ok}");
        }
        for bad in ["", "varz", "/varz HTTP/1.1", "/varz\r\nX: 1", "/varz\n"] {
            assert!(check_path(bad).is_err(), "{bad:?}");
        }
    }
}
