//! Minimal HTTP/1.1 client for the two things this server proxies to:
//! the radio backend and Icecast (both loopback), and the secondary file
//! store (any plain HTTP file server). No client crate: this is ~200 lines
//! and keeps the binary small. Requests are buffered (radio uploads cap at
//! 20 MiB, secondary PUTs are local-file reads); responses are streamed
//! chunk-by-chunk, never buffered whole.

use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::task::{Context, Poll};

use futures_util::stream::Stream;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

pub type BodyStream = Pin<Box<dyn Stream<Item = io::Result<Vec<u8>>> + Send>>;

pub struct HttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: BodyStream,
}

impl HttpResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
}

enum BodyKind {
    Length(u64),
    Chunked,
    CloseDelimited,
}

/// Stateful body reader: parses Content-Length / Transfer-Encoding: chunked
/// / close-delimited bodies incrementally, yielding up to 64 KiB per item.
struct BodyReader {
    inner: BufReader<TcpStream>,
    kind: BodyKind,
    chunk_left: u64, // bytes left in the current chunk (chunked mode)
}

impl BodyReader {
    async fn next_chunk(&mut self) -> io::Result<Option<Vec<u8>>> {
        match self.kind {
            BodyKind::Length(ref mut remaining) => {
                if *remaining == 0 { return Ok(None); }
                let mut buf = vec![0u8; (*remaining).min(64 * 1024) as usize];
                self.inner.read_exact(&mut buf).await?;
                *remaining -= buf.len() as u64;
                Ok(Some(buf))
            }
            BodyKind::Chunked => loop {
                if self.chunk_left == 0 {
                    let mut line = String::new();
                    self.inner.read_line(&mut line).await?;
                    let size = usize::from_str_radix(line.trim().split(';').next().unwrap_or("0"), 16)
                        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "bad chunk size"))?;
                    if size == 0 {
                        // Trailer headers until blank line.
                        loop {
                            let mut l = String::new();
                            self.inner.read_line(&mut l).await?;
                            if l == "\r\n" || l == "\n" || l.is_empty() { break; }
                        }
                        return Ok(None);
                    }
                    self.chunk_left = size as u64;
                }
                let mut buf = vec![0u8; self.chunk_left.min(64 * 1024) as usize];
                self.inner.read_exact(&mut buf).await?;
                self.chunk_left -= buf.len() as u64;
                if self.chunk_left == 0 {
                    // CRLF after chunk data.
                    let mut crlf = [0u8; 2];
                    self.inner.read_exact(&mut crlf).await?;
                }
                return Ok(Some(buf));
            },
            BodyKind::CloseDelimited => {
                let mut buf = vec![0u8; 64 * 1024];
                match self.inner.read(&mut buf).await? {
                    0 => Ok(None),
                    n => Ok(Some(buf[..n].to_vec())),
                }
            }
        }
    }
}

fn make_body_stream(reader: BodyReader) -> BodyStream {
    // Simple approach: pre-collect nothing; drive with a loop future that
    // yields via async-stream-like manual state: keep reader + a pending
    // future that returns (reader, result).
    struct S {
        reader: Option<BodyReader>,
        pending: Option<Pin<Box<dyn Future<Output = (BodyReader, io::Result<Option<Vec<u8>>>)> + Send>>>,
        done: bool,
    }
    impl Stream for S {
        type Item = io::Result<Vec<u8>>;
        fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            if self.done { return Poll::Ready(None); }
            if self.pending.is_none() {
                let Some(reader) = self.reader.take() else { self.done = true; return Poll::Ready(None); };
                self.pending = Some(Box::pin(async move {
                    let mut r = reader;
                    let out = r.next_chunk().await;
                    (r, out)
                }));
            }
            let fut = self.pending.as_mut().unwrap();
            match fut.as_mut().poll(cx) {
                Poll::Ready((reader, out)) => {
                    self.pending = None;
                    self.reader = Some(reader);
                    match out {
                        Ok(Some(bytes)) => Poll::Ready(Some(Ok(bytes))),
                        Ok(None) => { self.done = true; Poll::Ready(None) }
                        Err(e) => { self.done = true; Poll::Ready(Some(Err(e))) }
                    }
                }
                Poll::Pending => Poll::Pending,
            }
        }
    }
    Box::pin(S { reader: Some(reader), pending: None, done: false })
}

pub fn parse_http_url(url: &str) -> Option<(SocketAddr, String)> {
    let rest = url.strip_prefix("http://")?;
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], rest[i..].to_string()),
        None => (rest, "/".to_string()),
    };
    let addr: SocketAddr = if authority.contains(':') {
        authority.parse().ok()?
    } else {
        format!("{authority}:80").parse().ok()?
    };
    Some((addr, path))
}

/// Perform one HTTP/1.1 request. `extra_headers` are sent as given;
/// Content-Length is set from `body`. Returns the response with a streamed body.
pub async fn request(
    addr: SocketAddr,
    method: &str,
    path: &str,
    extra_headers: &[(String, String)],
    body: &[u8],
    timeout: Option<std::time::Duration>,
) -> io::Result<HttpResponse> {
    let fut = async {
        let mut stream = TcpStream::connect(addr).await?;
        let mut head = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
        for (k, v) in extra_headers {
            head.push_str(&format!("{k}: {v}\r\n"));
        }
        if !body.is_empty() || method == "POST" || method == "PUT" {
            head.push_str(&format!("Content-Length: {}\r\n", body.len()));
        }
        head.push_str("\r\n");
        stream.write_all(head.as_bytes()).await?;
        stream.write_all(body).await?;

        let mut reader = BufReader::with_capacity(16 * 1024, stream);
        let mut status_line = String::new();
        reader.read_line(&mut status_line).await?;
        let status: u16 = status_line
            .split_whitespace().nth(1)
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, format!("bad status line: {status_line:?}")))?;
        let mut headers = Vec::new();
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).await?;
            if line == "\r\n" || line == "\n" || line.is_empty() { break; }
            if let Some((k, v)) = line.split_once(':') {
                headers.push((k.trim().to_string(), v.trim().to_string()));
            }
        }
        let kind = if headers.iter().any(|(k, v)| k.eq_ignore_ascii_case("transfer-encoding") && v.to_ascii_lowercase().contains("chunked")) {
            BodyKind::Chunked
        } else if let Some(v) = headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("content-length")).map(|(_, v)| v.as_str()) {
            BodyKind::Length(v.trim().parse().unwrap_or(0))
        } else {
            BodyKind::CloseDelimited
        };
        let body = make_body_stream(BodyReader { inner: reader, kind, chunk_left: 0 });
        Ok(HttpResponse { status, headers, body })
    };
    match timeout {
        Some(d) => tokio::time::timeout(d, fut).await.map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "HTTP timeout"))?,
        None => fut.await,
    }
}
