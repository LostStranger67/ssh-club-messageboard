//! Minimal HTTP/1.1 client for the two things this server proxies to:
//! the radio backend and Icecast (both loopback), and the secondary file
//! store (any plain HTTP file server). No client crate: this is ~200 lines
//! and keeps the binary small. Requests are buffered (radio uploads cap at
//! 20 MiB, secondary PUTs are local-file reads); responses are streamed
//! chunk-by-chunk, never buffered whole.

use std::io;

use futures_util::stream::{self, Stream};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

pub type BodyStream = std::pin::Pin<Box<dyn Stream<Item = io::Result<Vec<u8>>> + Send>>;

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

const MAX_LINE: usize = 8192;
const MAX_HEADERS: usize = 64;

/// Read one line with a hard length cap, so a misbehaving upstream cannot
/// OOM us via an unbounded `read_line`. Requires the terminating `\n`.
async fn read_line_capped(reader: &mut BufReader<TcpStream>) -> io::Result<String> {
    let mut buf = Vec::new();
    loop {
        let avail = reader.fill_buf().await?;
        if avail.is_empty() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "header line truncated"));
        }
        let pos = avail.iter().position(|&b| b == b'\n').map(|p| p + 1).unwrap_or(avail.len());
        buf.extend_from_slice(&avail[..pos]);
        if buf.len() > MAX_LINE {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "header line too long"));
        }
        let ended = avail.get(pos - 1) == Some(&b'\n');
        reader.consume(pos);
        if ended { break; }
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn bad_token(kind: &str, s: &str) -> io::Result<()> {
    if s.bytes().any(|b| b <= 0x1F || b == 0x7F) || s.contains(' ') {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("control/space character in HTTP {kind}")));
    }
    Ok(())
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
            BodyKind::Chunked => {
                if self.chunk_left == 0 {
                    let line = read_line_capped(&mut self.inner).await?;
                    let size = usize::from_str_radix(line.trim().split(';').next().unwrap_or("0"), 16)
                        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "bad chunk size"))?;
                    if size == 0 {
                        // Trailer headers until blank line.
                        loop {
                            let l = read_line_capped(&mut self.inner).await?;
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
                    // CRLF (or bare LF) after chunk data.
                    let _ = read_line_capped(&mut self.inner).await?;
                }
                Ok(Some(buf))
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
    Box::pin(stream::unfold(reader, |mut r| async move {
        match r.next_chunk().await {
            Ok(Some(bytes)) => Some((Ok(bytes), r)),
            Ok(None) => None,
            Err(e) => {
                // Poison the reader so the stream terminates after this error.
                r.kind = BodyKind::Length(0);
                Some((Err(e), r))
            }
        }
    }))
}

/// Split `host[:port]` (IPv6 as `[::1]:port` or bare `::1`) into parts.
fn split_authority(authority: &str) -> (String, u16) {
    if let Some(rest) = authority.strip_prefix('[') {
        if let Some(end) = rest.find(']') {
            let host = rest[..end].to_string();
            let port = rest[end + 1..].strip_prefix(':').and_then(|p| p.parse().ok()).unwrap_or(80);
            return (host, port);
        }
        return (authority.to_string(), 80);
    }
    if authority.matches(':').count() == 1 {
        if let Some((host, port)) = authority.rsplit_once(':') {
            if let Ok(port) = port.parse::<u16>() {
                return (host.to_string(), port);
            }
        }
    }
    (authority.to_string(), 80)
}

async fn connect(authority: &str) -> io::Result<TcpStream> {
    let (host, port) = split_authority(authority);
    let mut last_err = None;
    for addr in tokio::net::lookup_host((host.as_str(), port)).await? {
        match TcpStream::connect(addr).await {
            Ok(s) => return Ok(s),
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err.unwrap_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no addresses resolved")))
}

pub fn parse_http_url(url: &str) -> Option<(String, String)> {
    let rest = url.strip_prefix("http://")?;
    let (authority, path) = match rest.find('/') {
        Some(i) => (rest[..i].to_string(), rest[i..].to_string()),
        None => (rest.to_string(), "/".to_string()),
    };
    Some((authority, path))
}

/// Perform one HTTP/1.1 request. `authority` is `host[:port]` (hostnames
/// resolved via DNS). `extra_headers` are sent as given; Content-Length is
/// set from `body`. Returns the response with a streamed body.
pub async fn request(
    authority: &str,
    method: &str,
    path: &str,
    extra_headers: &[(String, String)],
    body: &[u8],
    timeout: Option<std::time::Duration>,
) -> io::Result<HttpResponse> {
    bad_token("method", method)?;
    bad_token("path", path)?;
    if path.contains('#') {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "fragment in HTTP request target"));
    }
    for (k, v) in extra_headers {
        bad_token("header name", k)?;
        if k.is_empty() || v.bytes().any(|b| b <= 0x1F || b == 0x7F) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "bad header name/value"));
        }
    }
    let fut = async {
        let mut stream = connect(authority).await?;
        let mut head = format!("{method} {path} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n");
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
        let status_line = read_line_capped(&mut reader).await?;
        let status: u16 = status_line
            .split_whitespace().nth(1)
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, format!("bad status line: {status_line:?}")))?;
        let mut headers = Vec::new();
        loop {
            let line = read_line_capped(&mut reader).await?;
            if line == "\r\n" || line == "\n" || line.is_empty() { break; }
            if headers.len() >= MAX_HEADERS {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "too many response headers"));
            }
            if let Some((k, v)) = line.split_once(':') {
                headers.push((k.trim().to_string(), v.trim().to_string()));
            }
        }
        let bodyless = method.eq_ignore_ascii_case("HEAD") || matches!(status, 100..=199 | 204 | 304);
        let kind = if bodyless {
            BodyKind::Length(0)
        } else if headers.iter().any(|(k, v)| k.eq_ignore_ascii_case("transfer-encoding") && v.to_ascii_lowercase().contains("chunked")) {
            BodyKind::Chunked
        } else if let Some(v) = headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("content-length")).map(|(_, v)| v.as_str()) {
            let n: u64 = v.trim().parse()
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "bad Content-Length"))?;
            BodyKind::Length(n)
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

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn serve_once(handler: impl FnOnce(&mut Vec<u8>) -> Vec<u8> + Send + 'static) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut req = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                let n = stream.read(&mut buf).await.unwrap();
                if n == 0 { break; }
                req.extend_from_slice(&buf[..n]);
                if req.windows(4).any(|w| w == b"\r\n\r\n") { break; }
            }
            let resp = handler(&mut req);
            stream.write_all(&resp).await.unwrap();
            stream.flush().await.unwrap();
        });
        addr.to_string()
    }

    #[tokio::test]
    async fn rejects_crlf_in_path_and_headers() {
        assert!(request("127.0.0.1:1", "GET", "/x\r\nEvil: 1", &[], &[], None).await.is_err());
        assert!(request("127.0.0.1:1", "GET", "/x y", &[], &[], None).await.is_err());
        assert!(request("127.0.0.1:1", "GET", "/x#frag", &[], &[], None).await.is_err());
        assert!(request("127.0.0.1:1", "GET", "/x", &[("X-Test".into(), "a\r\nEvil: 1".into())], &[], None).await.is_err());
    }

    #[tokio::test]
    async fn head_with_content_length_yields_zero_body() {
        let addr = serve_once(|_| b"HTTP/1.1 200 OK\r\nContent-Length: 42\r\n\r\n".to_vec()).await;
        let resp = request(&addr, "HEAD", "/", &[], &[], None).await.unwrap();
        assert_eq!(resp.status, 200);
        let mut n = 0;
        use futures_util::StreamExt;
        let mut body = resp.body;
        while let Some(chunk) = body.next().await { n += chunk.unwrap().len(); }
        assert_eq!(n, 0);
    }

    #[tokio::test]
    async fn chunked_with_crlf_and_bare_lf() {
        let addr = serve_once(|_| {
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n".to_vec()
        }).await;
        let resp = request(&addr, "GET", "/", &[], &[], None).await.unwrap();
        use futures_util::StreamExt;
        let mut body = resp.body;
        let mut all = Vec::new();
        while let Some(chunk) = body.next().await { all.extend_from_slice(&chunk.unwrap()); }
        assert_eq!(all, b"hello");
        // Bare-LF chunk terminator.
        let addr = serve_once(|_| {
            b"HTTP/1.1 200 OK\nTransfer-Encoding: chunked\n\n3\nabc\n0\n\n".to_vec()
        }).await;
        let resp = request(&addr, "GET", "/", &[], &[], None).await.unwrap();
        let mut body = resp.body;
        let mut all = Vec::new();
        while let Some(chunk) = body.next().await { all.extend_from_slice(&chunk.unwrap()); }
        assert_eq!(all, b"abc");
    }

    #[tokio::test]
    async fn bad_content_length_is_error() {
        let addr = serve_once(|_| b"HTTP/1.1 200 OK\r\nContent-Length: nope\r\n\r\n".to_vec()).await;
        assert!(request(&addr, "GET", "/", &[], &[], None).await.is_err());
    }

    #[test]
    fn parse_url_and_authority_split() {
        assert_eq!(parse_http_url("http://localhost:8000/stream"), Some(("localhost:8000".into(), "/stream".into())));
        assert_eq!(parse_http_url("http://10.8.0.2:9000/uploads"), Some(("10.8.0.2:9000".into(), "/uploads".into())));
        assert_eq!(split_authority("example.com"), ("example.com".to_string(), 80));
        assert_eq!(split_authority("127.0.0.1:3456"), ("127.0.0.1".to_string(), 3456));
        assert_eq!(split_authority("[::1]:8000"), ("::1".to_string(), 8000));
    }
}
