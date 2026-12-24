//! Tiered upload storage.
//!
//! Primary  = a local directory on the constrained host, capped at
//!            `STORAGE_CACHE_MAX_BYTES` (default 5 GiB). Only the most
//!            recent files stay here — LRU by file mtime.
//! Secondary = any plain HTTP file server reachable over the VPN
//!            (`STORAGE_SECONDARY_URL=http://host:port[/prefix]`). It only
//!            needs to serve files by path: GET/HEAD for reads, PUT for
//!            writes, DELETE for quarantine (all best-effort on the latter
//!            two; a server that supports only GET still works for reads).
//!
//! Read path:  local hit -> stream it (and refresh its mtime = LRU touch).
//!             local miss -> fetch from secondary, stream to the client,
//!             and (unless a Range request) tee the bytes into a staging
//!             file, then atomically promote it into the primary and run
//!             cap enforcement.
//! Write path: uploads land in the primary immediately, then are pushed to
//!             the secondary in the background so the post returns fast.
//! Eviction:   when the primary exceeds the cap, the oldest files are
//!             pushed to the secondary first (if configured and the push
//!             succeeds) and only then deleted locally — data is never
//!             lost to eviction. Without a secondary, eviction just
//!             deletes (same behaviour as a plain cache).
//!
//! The secondary client is deliberately HTTP-only and transport-agnostic:
//! nginx, Caddy, `python3 -m http.server` (reads only), a tiny Go file
//! server, etc. all satisfy it. If a future backend needs something else
//! (S3, SMB…), implement the same three operations behind `Secondary`
//! and swap it in — callers only use `TieredStore`.

use std::io;
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use axum::body::Body;
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::Response;
use futures_util::stream::StreamExt;
use tokio::fs::File;
use tokio::io::AsyncReadExt;
use tokio_util::io::ReaderStream;

use crate::config::Config;
use crate::http::{self, BodyStream};

pub fn mime_for(name: &str) -> &'static str {
    match name.rsplit('.').next().map(|e| e.to_ascii_lowercase()).as_deref() {
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("png") => "image/png",
        Some("gif") => "image/gif",
        Some("mp4") => "video/mp4",
        Some("webm") => "video/webm",
        Some("mp3") => "audio/mpeg",
        Some("ogg") => "audio/ogg",
        Some("wav") => "audio/wav",
        Some("flac") => "audio/flac",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::SecondaryConfig;
    use axum::body::to_bytes;
    use futures_util::StreamExt;
    use std::sync::atomic::{AtomicU64, Ordering};
    

    fn range(v: &str, len: u64) -> &'static str {
        match TieredStore::parse_range(v, len) {
            RangeResult::Whole => "whole",
            RangeResult::Single(s, e) => Box::leak(format!("{s}-{e}").into_boxed_str()),
            RangeResult::Unsatisfiable => "unsat",
        }
    }

    #[test]
    fn parse_range_cases() {
        assert_eq!(range("bytes=0-9", 100), "0-9");
        assert_eq!(range("bytes=10-", 100), "10-99");
        assert_eq!(range("bytes=-500", 1000), "500-999");
        assert_eq!(range("bytes=-99999", 100), "0-99");
        assert_eq!(range("bytes=-0", 100), "unsat");
        assert_eq!(range("bytes=100-50", 200), "unsat"); // inverted: no underflow
        assert_eq!(range("bytes=100-", 100), "unsat"); // start == len
        assert_eq!(range("bytes=0-5, 10-15", 100), "whole"); // multi-range
        assert_eq!(range("bytes=0-9999", 100), "0-99"); // clamped
        assert_eq!(range("bytes=-500", 0), "unsat"); // 0-byte file
        assert_eq!(range("bytes=0-", 0), "unsat");
        assert_eq!(range("nonsense", 100), "unsat");
        assert_eq!(range("bytes=abc-def", 100), "unsat");
    }

    #[test]
    fn valid_key_cases() {
        assert!(!valid_key(".fill-abc"));
        assert!(!valid_key(".."));
        assert!(!valid_key("."));
        assert!(!valid_key("a/b"));
        assert!(!valid_key("a\\b"));
        assert!(!valid_key(""));
        assert!(!valid_key(".hidden"));
        assert!(valid_key("img-123_thumb.jpg"));
        assert!(valid_key("a.mp3"));
    }

    fn test_store(dir: &std::path::Path, authority: String) -> TieredStore {
        let cfg = Config {
            bind_addr: "127.0.0.1:0".parse().unwrap(),
            db_path: dir.join("db"),
            public_dir: dir.join("public"),
            upload_dir: dir.join("uploads"),
            staging_dir: dir.join("staging"),
            quarantine_dir: dir.join("quarantine"),
            salt: "test".into(),
            thread_limit: 20, wall_width: 200, wall_height: 55,
            ffmpeg_path: "ffmpeg".into(),
            ffprobe_path: "ffprobe".into(),
            radio_addr: "127.0.0.1:3456".into(),
            icecast_url: "http://127.0.0.1:8000/stream".into(),
            secondary: Some(SecondaryConfig {
                base_url: format!("http://{authority}/uploads"),
                authority, prefix: "/uploads".into(),
                auth_header: None, auth_value: None,
                timeout: Duration::from_secs(5),
            }),
            cache_max_bytes: u64::MAX,
            cache_write_through: true,
            push_on_upload: false,
            cache_min_age_secs: 0,
            evict_without_secondary: false,
        };
        std::fs::create_dir_all(&cfg.upload_dir).unwrap();
        std::fs::create_dir_all(&cfg.quarantine_dir).unwrap();
        TieredStore::new(&cfg)
    }

    fn tmp_dir(tag: &str) -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!("tiered-test-{tag}-{}", N.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Fake secondary: serves `body` for any GET under /uploads/ with a
    /// correct Content-Length, then closes.
    async fn fake_secondary(body: Vec<u8>) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else { break };
                let body = body.clone();
                tokio::spawn(async move {
                    let mut req = Vec::new();
                    let mut buf = [0u8; 1024];
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    loop {
                        match stream.read(&mut buf).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                req.extend_from_slice(&buf[..n]);
                                if req.windows(4).any(|w| w == b"\r\n\r\n") { break; }
                            }
                        }
                    }
                    let head = format!("HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(&body).await;
                    let _ = stream.flush().await;
                });
            }
        });
        addr
    }

    #[tokio::test]
    async fn completed_fill_promotes() {
        let dir = tmp_dir("promote");
        let body: Vec<u8> = (0..5000u32).map(|i| (i % 251) as u8).collect();
        let authority = fake_secondary(body.clone()).await;
        let store = test_store(&dir, authority);
        let resp = store.serve("img-1.jpg", None).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        assert_eq!(bytes.as_ref(), body.as_slice());
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(std::fs::read(dir.join("uploads/img-1.jpg")).unwrap(), body);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn aborted_fill_does_not_promote() {
        let dir = tmp_dir("abort");
        let body = vec![7u8; 200_000];
        let authority = fake_secondary(body).await;
        let store = test_store(&dir, authority);
        let resp = store.serve("img-2.jpg", None).await;
        let mut stream = resp.into_body().into_data_stream();
        // Consume one chunk then drop (client disconnect before EOF).
        let _first = stream.next().await;
        drop(stream);
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(!dir.join("uploads/img-2.jpg").exists(), "aborted fill must not promote");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn concurrent_misses_do_not_corrupt() {
        let dir = tmp_dir("concurrent");
        let body: Vec<u8> = (0..10_000u32).map(|i| (i % 251) as u8).collect();
        let authority = fake_secondary(body.clone()).await;
        let store = test_store(&dir, authority);
        let (r1, r2) = tokio::join!(store.serve("same.jpg", None), store.serve("same.jpg", None));
        let b1 = to_bytes(r1.into_body(), usize::MAX).await.unwrap();
        let b2 = to_bytes(r2.into_body(), usize::MAX).await.unwrap();
        assert_eq!(b1.as_ref(), body.as_slice());
        assert_eq!(b2.as_ref(), body.as_slice());
        tokio::time::sleep(Duration::from_millis(50)).await;
        // Whichever fill wins, the cached file must be exactly one copy.
        assert_eq!(std::fs::read(dir.join("uploads/same.jpg")).unwrap(), body);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Monotonic-ish unique suffix for fill temp files (pid + epoch ns), so
/// concurrent fills of the same key never share a temp file.
fn unique_fill_id() -> u128 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let ns = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_nanos()).unwrap_or(0);
    (std::process::id() as u128) << 96 | (ns & 0xffff_ffff_ffff_ffff) << 32 | n as u128
}

/// Owns one in-progress `.fill-*` temp file. Promotes to `dest` only on
/// verified EOF; `Drop` (client disconnect, upstream error) deletes it.
struct FillGuard {
    tmp: PathBuf,
    dest: PathBuf,
    file: Option<File>,
    written: u64,
    expected_len: Option<u64>,
    caching: bool,
}

impl FillGuard {
    async fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        match self.file.as_mut() {
            Some(f) => tokio::io::AsyncWriteExt::write_all(f, bytes).await,
            None => Err(io::Error::new(io::ErrorKind::NotFound, "fill file closed")),
        }
    }

    /// Called on clean upstream EOF: promote iff the byte count matches
    /// the upstream Content-Length (or none was given).
    async fn finish(mut self) {
        if !self.caching { return; }
        if self.expected_len.is_none_or(|n| n == self.written) {
            drop(self.file.take());
            if let Err(e) = tokio::fs::rename(&self.tmp, &self.dest).await {
                eprintln!("[storage] fill promote {} failed: {e}", self.dest.display());
                let _ = tokio::fs::remove_file(&self.tmp).await;
            }
        } else {
            self.discard();
        }
    }

    /// Abandon the fill: close and delete the temp file, never promote.
    fn discard(&mut self) {
        self.caching = false;
        if let Some(f) = self.file.take() { drop(f); }
        let tmp = self.tmp.clone();
        tokio::spawn(async move { let _ = tokio::fs::remove_file(tmp).await; });
    }
}

impl Drop for FillGuard {
    fn drop(&mut self) {
        // Stream dropped before EOF (client disconnect / error): never
        // promote. The file handle closes with the guard; remove the temp
        // file asynchronously (best effort — sweeper also reaps staleness).
        if self.caching {
            self.caching = false;
            self.file.take();
            let tmp = self.tmp.clone();
            tokio::spawn(async move { let _ = tokio::fs::remove_file(tmp).await; });
        }
    }
}

/// Upload filenames are generated by the server from sanitised stems, so a
/// valid key is a single safe path segment. Anything else is rejected
/// outright — this is the path-traversal boundary for both tiers.
pub fn valid_key(key: &str) -> bool {
    !key.is_empty()
        && !key.starts_with('.')
        && key != ".."
        && !key.contains('/')
        && !key.contains('\\')
        && key.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// Result of parsing a `Range` header against a known length.
pub enum RangeResult {
    Whole,            // no Range header or multi-range -> 200 OK
    Single(u64, u64), // valid inclusive (start, end) -> 206 Partial Content
    Unsatisfiable,    // malformed or out-of-bounds -> 416
}

#[derive(Clone)]
pub struct TieredStore {
    pub primary: PathBuf,
    pub cfg: Config,
}

impl TieredStore {
    pub fn new(cfg: &Config) -> Self {
        Self { primary: cfg.upload_dir.clone(), cfg: cfg.clone() }
    }

    fn local_path(&self, key: &str) -> PathBuf { self.primary.join(key) }

    /// Parse a `Range` header against a known length.
    pub fn parse_range(value: &str, len: u64) -> RangeResult {
        let Some(v) = value.strip_prefix("bytes=").map(str::trim) else { return RangeResult::Unsatisfiable };
        if v.contains(',') { return RangeResult::Whole; } // multi-range: ignore, serve whole file
        let Some((a, b)) = v.split_once('-') else { return RangeResult::Unsatisfiable };
        let (a, b) = (a.trim(), b.trim());
        if a.is_empty() && b.is_empty() { return RangeResult::Unsatisfiable; }
        if a.is_empty() {
            // Suffix range: last N bytes.
            let Ok(n) = b.parse::<u64>() else { return RangeResult::Unsatisfiable };
            if n == 0 || len == 0 { return RangeResult::Unsatisfiable; }
            return RangeResult::Single(len.saturating_sub(n), len - 1);
        }
        let Ok(start) = a.parse::<u64>() else { return RangeResult::Unsatisfiable };
        if start >= len { return RangeResult::Unsatisfiable; }
        if b.is_empty() { return RangeResult::Single(start, len - 1); }
        let Ok(end) = b.parse::<u64>() else { return RangeResult::Unsatisfiable };
        if start > end { return RangeResult::Unsatisfiable; }
        RangeResult::Single(start, end.min(len - 1))
    }

    async fn serve_local(&self, key: &str, range: Option<&str>) -> io::Result<Option<Response>> {
        let path = self.local_path(key);
        let meta = match tokio::fs::metadata(&path).await {
            Ok(m) if m.is_file() => m,
            _ => return Ok(None),
        };
        let len = meta.len();
        // LRU touch: mtime is the recency signal eviction sorts by.
        if let Ok(f) = File::open(&path).await { let _ = f.set_modified(SystemTime::now()).await; }
        if len == 0 {
            return Ok(Some(Response::builder().status(StatusCode::OK)
                .header(header::CONTENT_TYPE, mime_for(key))
                .header(header::CONTENT_LENGTH, "0")
                .header(header::ACCEPT_RANGES, "bytes")
                .header("x-storage", "local")
                .body(Body::empty()).unwrap()));
        }
        let (status, start, end) = match range {
            Some(r) => match Self::parse_range(r, len) {
                RangeResult::Single(s, e) => (StatusCode::PARTIAL_CONTENT, s, e),
                RangeResult::Whole => (StatusCode::OK, 0, len - 1),
                RangeResult::Unsatisfiable => return Ok(Some(Response::builder().status(StatusCode::RANGE_NOT_SATISFIABLE)
                    .header(header::CONTENT_RANGE, format!("bytes */{len}")).body(Body::empty()).unwrap())),
            },
            None => (StatusCode::OK, 0, len - 1),
        };
        let mut file = File::open(&path).await?;
        tokio::io::AsyncSeekExt::seek(&mut file, io::SeekFrom::Start(start)).await?;
        let take = end - start + 1;
        let stream = ReaderStream::new(file.take(take));
        let mut builder = Response::builder().status(status)
            .header(header::CONTENT_TYPE, mime_for(key))
            .header(header::CONTENT_LENGTH, take.to_string())
            .header(header::ACCEPT_RANGES, "bytes")
            .header("x-storage", "local");
        if status == StatusCode::PARTIAL_CONTENT {
            builder = builder.header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{len}"));
        }
        Ok(Some(builder.body(Body::from_stream(stream)).unwrap()))
    }

    /// Serve one upload key, falling through to the secondary on a miss.
    pub async fn serve(&self, key: &str, range: Option<&str>) -> Response {
        if !valid_key(key) {
            return Response::builder().status(StatusCode::NOT_FOUND).body(Body::empty()).unwrap();
        }
        if let Ok(Some(resp)) = self.serve_local(key, range).await {
            return resp;
        }
        let Some(sec) = &self.cfg.secondary else {
            return Response::builder().status(StatusCode::NOT_FOUND).body(Body::empty()).unwrap();
        };
        // Secondary: fetch (forwarding Range), stream to client; cache a
        // full-body fill on the primary unless the caller asked for a range.
        let mut hdrs: Vec<(String, String)> = Vec::new();
        if let Some((h, v)) = sec.auth() { hdrs.push((h.to_string(), v.to_string())); }
        if let Some(r) = range { hdrs.push(("Range".into(), r.into())); }
        let resp = match http::request(&sec.authority, "GET", &sec.path_for(key), &hdrs, &[], Some(sec.timeout)).await {
            Ok(r) => r,
            Err(e) => {
                eprintln!("[storage] secondary fetch {key} failed: {e}");
                return Response::builder().status(StatusCode::BAD_GATEWAY)
                    .body(Body::from("Secondary storage unavailable")).unwrap();
            }
        };
        if resp.status == 404 {
            return Response::builder().status(StatusCode::NOT_FOUND).body(Body::empty()).unwrap();
        }
        if !(200..300).contains(&resp.status) {
            eprintln!("[storage] secondary {key} -> {}", resp.status);
            return Response::builder().status(StatusCode::BAD_GATEWAY)
                .body(Body::from("Secondary storage unavailable")).unwrap();
        }
        let mut builder = Response::builder().status(if resp.status == 206 { StatusCode::PARTIAL_CONTENT } else { StatusCode::OK })
            .header("x-storage", "secondary");
        let mut saw_content_type = false;
        for (k, v) in &resp.headers {
            let name: header::HeaderName = match k.parse() { Ok(n) => n, Err(_) => continue };
            if matches!(name.as_str(), "connection" | "transfer-encoding" | "content-length") {
                // content-length is re-added below from the upstream value
                // (streamed body preserves it exactly); hop-by-hop headers go.
                if !name.as_str().eq_ignore_ascii_case("content-length") { continue; }
            }
            let is_ct = name == header::CONTENT_TYPE;
            if let Ok(val) = HeaderValue::from_str(v) { builder = builder.header(name, val); }
            if is_ct { saw_content_type = true; }
        }
        if !saw_content_type {
            builder = builder.header(header::CONTENT_TYPE, mime_for(key));
        }
        if range.is_none() && self.cfg.cache_write_through && resp.status == 200 {
            // Tee the body into a per-transfer unique temp file (kept open
            // for the life of the stream) and promote it into the primary
            // only on verified EOF. Any abort deletes the temp file.
            let expected_len = resp.header("Content-Length").and_then(|v| v.trim().parse::<u64>().ok());
            let tmp = self.primary.join(format!(".fill-{key}-{}", unique_fill_id()));
            match File::create(&tmp).await {
                Ok(file) => builder.body(Body::from_stream(self.start_fill(key, expected_len, tmp, file, resp.body))).unwrap(),
                Err(e) => {
                    eprintln!("[storage] cache fill {key} start failed: {e}; serving without cache");
                    builder.body(Body::from_stream(resp.body)).unwrap()
                }
            }
        } else {
            builder.body(Body::from_stream(resp.body)).unwrap()
        }
    }

    /// Create a unique temp file for a write-through fill of `key` and
    /// wrap the upstream body in a stream that tees bytes into it and
    /// promotes it on verified EOF (see `FillGuard`).
    fn start_fill(
        &self, key: &str, expected_len: Option<u64>, tmp: PathBuf, file: File, upstream: BodyStream,
    ) -> futures_util::stream::BoxStream<'static, io::Result<Vec<u8>>> {
        let dest = self.local_path(key);
        let guard = FillGuard { tmp: tmp.clone(), dest, file: Some(file), written: 0, expected_len, caching: true };
        let stream = futures_util::stream::unfold((upstream, guard), |(mut upstream, mut guard)| async move {
            match upstream.next().await {
                Some(Ok(bytes)) => {
                    if guard.caching {
                        match guard.write(&bytes).await {
                            Ok(()) => guard.written += bytes.len() as u64,
                            Err(e) => {
                                eprintln!("[storage] cache fill write failed: {e}; disabling cache for rest of stream");
                                guard.caching = false;
                                guard.discard();
                            }
                        }
                    }
                    Some((Ok(bytes), (upstream, guard)))
                }
                Some(Err(e)) => {
                    guard.discard();
                    Some((Err(e), (upstream, guard)))
                }
                None => {
                    guard.finish().await;
                    None
                }
            }
        });
        Box::pin(stream)
    }

    /// Sweep stale `.fill-*` leftovers (crashed process) older than an hour
    /// and enforce the cap. Promotions happen only in `start_fill`'s stream
    /// on verified EOF — never here.
    pub async fn finalize_fills(&self) {
        let Ok(mut rd) = tokio::fs::read_dir(&self.primary).await else { return };
        while let Ok(Some(entry)) = rd.next_entry().await {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.starts_with(".fill-") { continue; }
            let stale = entry.metadata().await.ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.elapsed().ok())
                .map(|d| d > Duration::from_secs(3600)).unwrap_or(false);
            if stale { let _ = tokio::fs::remove_file(entry.path()).await; }
        }
        self.enforce_cap().await;
    }

    /// Push a local file to the secondary (best effort; logs and returns
    /// Ok(()) only on a 2xx). Used by background upload pushes and by
    /// eviction, where failure must block the local delete.
    pub async fn push_to_secondary(&self, key: &str) -> io::Result<()> {
        let Some(sec) = &self.cfg.secondary else { return Ok(()) };
        let path = self.local_path(key);
        let meta = tokio::fs::metadata(&path).await?;
        let mut file = File::open(&path).await?;
        let mut buf = vec![0u8; meta.len() as usize];
        file.read_exact(&mut buf).await?;
        let mut hdrs: Vec<(String, String)> = Vec::new();
        if let Some((h, v)) = sec.auth() { hdrs.push((h.to_string(), v.to_string())); }
        let resp = http::request(&sec.authority, "PUT", &sec.path_for(key), &hdrs, &buf, Some(sec.timeout)).await?;
        if !(200..300).contains(&resp.status) {
            return Err(io::Error::other(format!("secondary PUT {key} -> {}", resp.status)));
        }
        Ok(())
    }

    /// Fetch a key from the secondary into the quarantine directory.
    /// Returns true if a file was saved (or the key was not there).
    pub async fn fetch_to_quarantine(&self, key: &str) -> bool {
        let Some(sec) = &self.cfg.secondary else { return false };
        let mut hdrs: Vec<(String, String)> = Vec::new();
        if let Some((h, v)) = sec.auth() { hdrs.push((h.to_string(), v.to_string())); }
        let Ok(resp) = http::request(&sec.authority, "GET", &sec.path_for(key), &hdrs, &[], Some(sec.timeout)).await else {
            return false;
        };
        if resp.status == 404 { return true; }
        if !(200..300).contains(&resp.status) { return false; }
        let dest = self.cfg.quarantine_dir.join(key);
        if let Err(e) = tokio::fs::create_dir_all(&self.cfg.quarantine_dir).await {
            eprintln!("[storage] quarantine dir create failed: {e}");
            return false;
        }
        let mut file = match tokio::fs::File::create(&dest).await {
            Ok(f) => f, Err(e) => { eprintln!("[storage] quarantine write {key} failed: {e}"); return false; }
        };
        use futures_util::StreamExt as _;
        let mut body = resp.body;
        while let Some(chunk) = body.next().await {
            match chunk {
                Ok(bytes) => if tokio::io::AsyncWriteExt::write_all(&mut file, &bytes).await.is_err() { return false; },
                Err(_) => return false,
            }
        }
        true
    }

    /// Best-effort delete on the secondary (quarantine). Servers without
    /// DELETE support just get a 405 and the local copy is still gone.
    pub async fn delete_from_secondary(&self, key: &str) {
        let Some(sec) = &self.cfg.secondary else { return };
        let mut hdrs: Vec<(String, String)> = Vec::new();
        if let Some((h, v)) = sec.auth() { hdrs.push((h.to_string(), v.to_string())); }
        match http::request(&sec.authority, "DELETE", &sec.path_for(key), &hdrs, &[], Some(sec.timeout)).await {
            Ok(r) if !(200..300).contains(&r.status) => eprintln!("[storage] secondary DELETE {key} -> {}", r.status),
            Err(e) => eprintln!("[storage] secondary DELETE {key} failed: {e}"),
            _ => {}
        }
    }

    /// Push every file in the primary that is missing from the secondary
    /// (startup backfill after a fresh deploy onto the proxy host).
    pub async fn backfill_secondary(&self) {
        let Some(sec) = &self.cfg.secondary else { return };
        let Ok(mut rd) = tokio::fs::read_dir(&self.primary).await else { return };
        while let Ok(Some(entry)) = rd.next_entry().await {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with(".fill-") || !valid_key(&name) { continue; }
            let Ok(meta) = entry.metadata().await else { continue };
            if !meta.is_file() { continue; }
            let mut hdrs: Vec<(String, String)> = Vec::new();
            if let Some((h, v)) = sec.auth() { hdrs.push((h.to_string(), v.to_string())); }
            match http::request(&sec.authority, "HEAD", &sec.path_for(&name), &hdrs, &[], Some(sec.timeout)).await {
                Ok(r) if (200..300).contains(&r.status) => {}
                _ => match self.push_to_secondary(&name).await {
                    Ok(()) => eprintln!("[storage] backfilled {name} to secondary"),
                    Err(e) => eprintln!("[storage] backfill {name} failed: {e}"),
                },
            }
        }
    }

    /// Evict least-recently-used files until the primary fits the cap.
    pub async fn enforce_cap(&self) {
        // Without a secondary there is no other copy: deleting here would
        // destroy user uploads. Only evict locally when explicitly opted in
        // with STORAGE_EVICT_WITHOUT_SECONDARY=true.
        if self.cfg.secondary.is_none() && !self.cfg.evict_without_secondary { return; }
        let Ok(mut rd) = tokio::fs::read_dir(&self.primary).await else { return };
        let mut files: Vec<(PathBuf, u64, SystemTime)> = Vec::new();
        let mut total: u64 = 0;
        while let Ok(Some(entry)) = rd.next_entry().await {
            let Ok(meta) = entry.metadata().await else { continue };
            if !meta.is_file() { continue; }
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with(".fill-") { continue; }
            total = total.saturating_add(meta.len());
            files.push((entry.path(), meta.len(), meta.modified().unwrap_or(SystemTime::UNIX_EPOCH)));
        }
        if total <= self.cfg.cache_max_bytes { return; }
        files.sort_by_key(|(_, _, mtime)| *mtime);
        let min_age = Duration::from_secs(self.cfg.cache_min_age_secs);
        for (path, size, mtime) in files {
            if total <= self.cfg.cache_max_bytes { break; }
            if mtime.elapsed().map(|d| d < min_age).unwrap_or(true) { continue; }
            let key = path.file_name().unwrap().to_string_lossy().into_owned();
            if !valid_key(&key) { continue; }
            // Push before deleting; if the push fails, keep the local copy
            // rather than losing the only retrievable bytes.
            if self.cfg.secondary.is_some() {
                if let Err(e) = self.push_to_secondary(&key).await {
                    eprintln!("[storage] eviction of {key} held: secondary push failed: {e}");
                    continue;
                }
            }
            match tokio::fs::remove_file(&path).await {
                Ok(()) => { eprintln!("[storage] evicted {key} ({size} bytes), primary over cap"); total = total.saturating_sub(size); }
                Err(e) => eprintln!("[storage] eviction of {key} failed: {e}"),
            }
        }
    }
}
