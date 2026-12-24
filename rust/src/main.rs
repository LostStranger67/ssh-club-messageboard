mod config;
mod http;
mod storage;

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use sha2::Digest;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::body::{Body, Bytes};
use axum::extract::{ConnectInfo, DefaultBodyLimit, Multipart, Path as AxumPath, Query, State};
use axum::http::{header, HeaderValue, Method, StatusCode, Uri};
use axum::middleware::Next;
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{any, get, post};
use axum::{Json, Router};
use base64::Engine as _;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::broadcast;

use config::Config;
use storage::TieredStore;

// ---------------------------------------------------------------------------
// Config / state
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct AppState {
    cfg: Config,
    db: Arc<Mutex<Connection>>,
    storage: TieredStore,
    events: broadcast::Sender<SseEvent>,
    sse_counts: Arc<Mutex<HashMap<IpAddr, usize>>>,
    /// scope -> ip -> (window_start_epoch, count)
    rate: Arc<Mutex<HashMap<(String, IpAddr), RateEntry>>>,
    pending_pixels: Arc<Mutex<HashMap<String, Value>>>,
}

#[derive(Clone)]
enum SseEvent {
    NewMessage(Value),
    NewThread(Value),
    ThreadArchived(Value),
    GraffitiUpdate(Vec<Value>),
    GraffitiDecay(Value),
}

impl SseEvent {
    fn name(&self) -> &'static str {
        match self { Self::NewMessage(_) => "newMessage", Self::NewThread(_) => "newThread",
            Self::ThreadArchived(_) => "threadArchived", Self::GraffitiUpdate(_) => "graffitiUpdate",
            Self::GraffitiDecay(_) => "graffitiDecay" }
    }
    fn payload(&self) -> Value {
        match self { Self::NewMessage(v) | Self::NewThread(v) | Self::ThreadArchived(v) | Self::GraffitiDecay(v) => v.clone(),
            Self::GraffitiUpdate(v) => Value::Array(v.clone()) }
    }
}

// ---------------------------------------------------------------------------
// Small helpers (no extra crates)
// ---------------------------------------------------------------------------

type RateEntry = (u64, u64); // (window_start_epoch, count)

fn now_epoch_ms() -> i64 { SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0) }
fn now_epoch() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0) }

/// Format epoch seconds as RFC 3339 UTC (`2026-..T..Z`), replacing chrono.
fn now_iso() -> String {
    let secs = now_epoch();
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    // Civil-from-days (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", rem / 3600, (rem % 3600) / 60, rem % 60)
}

fn tripcode(salt: &str, secret: &str) -> String {
    let digest = sha2::Sha256::digest(format!("{}{}", secret.trim(), salt).as_bytes());
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest)[..16].to_string()
}

fn bad(msg: impl Into<String>) -> (StatusCode, Json<Value>) {
    (StatusCode::BAD_REQUEST, Json(json!({ "error": msg.into() })))
}
fn err_resp(status: StatusCode, msg: impl Into<String>) -> (StatusCode, Json<Value>) {
    (status, Json(json!({ "error": msg.into() })))
}
fn internal<E: std::fmt::Display>(e: E) -> (StatusCode, Json<Value>) {
    eprintln!("Internal error: {e}");
    (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": "Internal server error" })))
}

/// Fixed-window per-IP rate limit. Returns false when over the limit.
fn rate_ok(state: &AppState, scope: &str, ip: IpAddr, limit: u32, window: Duration) -> bool {
    let now = now_epoch();
    let mut map = state.rate.lock().unwrap();
    // Opportunistic sweep so stale (scope, ip) entries cannot grow forever.
    if map.len() > 10_000 {
        map.retain(|_, (start, _)| now.saturating_sub(*start) < 900);
    }
    let key = (scope.to_string(), ip);
    let entry = map.entry(key).or_insert((now, 0));
    if now.saturating_sub(entry.0) >= window.as_secs() {
        *entry = (now, 0);
    }
    entry.1 += 1;
    entry.1 <= limit as u64
}

fn is_trusted_proxy(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            v4.is_loopback() || v4.is_private() || v4.is_link_local()
                || v4.octets()[0] == 100 && (16..=31).contains(&v4.octets()[1]) // CGNAT 100.64/10
        }
        IpAddr::V6(v6) => v6.is_loopback() || (v6.segments()[0] & 0xfe00) == 0xfc00, // ULA fc00::/7
    }
}

fn client_ip(headers: &axum::http::HeaderMap, conn: &ConnectInfo<SocketAddr>) -> IpAddr {
    // Trust X-Forwarded-For only from private/loopback peers (the reverse
    // proxy / WireGuard), mirroring the old `trust proxy: uniquelocal`.
    // Walk right-to-left: the leftmost entry is attacker-controlled.
    if is_trusted_proxy(conn.0.ip()) {
        if let Some(xff) = headers.get("x-forwarded-for").and_then(|v| v.to_str().ok()) {
            let mut leftmost: Option<IpAddr> = None;
            for part in xff.rsplit(',') {
                if let Ok(ip) = part.trim().parse::<IpAddr>() {
                    leftmost = Some(ip); // last parsed (walking right-to-left) is the leftmost
                    if !is_trusted_proxy(ip) { return ip; }
                }
            }
            if let Some(ip) = leftmost { return ip; }
        }
    }
    conn.0.ip()
}

/// Sniff the real type from magic bytes (replaces the `file-type` crate).
/// Returns (mime, extension).
fn sniff_type(head: &[u8]) -> Option<(&'static str, &'static str)> {
    let starts = |p: &[u8]| head.starts_with(p);
    if starts(&[0xFF, 0xD8, 0xFF]) { return Some(("image/jpeg", "jpg")); }
    if starts(&[0x89, 0x50, 0x4E, 0x47]) { return Some(("image/png", "png")); }
    if starts(b"GIF8") { return Some(("image/gif", "gif")); }
    if starts(b"RIFF") && head.len() >= 12 && &head[8..12] == b"WAVE" { return Some(("audio/wav", "wav")); }
    if starts(b"OggS") { return Some(("audio/ogg", "ogg")); }
    if starts(b"fLaC") { return Some(("audio/flac", "flac")); }
    if starts(b"\x1A\x45\xDF\xA3") { return Some(("video/webm", "webm")); }
    if head.len() >= 12 && &head[4..8] == b"ftyp" {
        // Check the major brand so HEIC/AVIF/MOV are not mislabeled .mp4.
        if matches!(&head[8..12], b"isom" | b"iso2" | b"mp41" | b"mp42" | b"avc1" | b"M4V " | b"dash") {
            return Some(("video/mp4", "mp4"));
        }
    }
    // MP3: ID3 tag, or a real MPEG-1 Layer III frame sync (not just any 0xFF).
    if starts(b"ID3") {
        return Some(("audio/mpeg", "mp3"));
    }
    if head.len() >= 3 && head[0] == 0xFF && head[1] & 0xE0 == 0xE0 {
        let version = (head[1] >> 3) & 0x3; // 3 = MPEG1 (1 is reserved)
        let layer = (head[1] >> 1) & 0x3;   // 1 = Layer III
        let bitrate_idx = (head[2] >> 4) & 0xF;
        let rate_idx = (head[2] >> 2) & 0x3;
        if version == 3 && layer == 1 && (1..=14).contains(&bitrate_idx) && rate_idx != 3 {
            return Some(("audio/mpeg", "mp3"));
        }
    }
    None
}

#[derive(Debug, Deserialize)]
struct MediaStream {
    codec_type: Option<String>,
    codec_name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct MediaProbe {
    streams: Vec<MediaStream>,
}

/// Codecs that current desktop/mobile browsers can reliably play in each
/// container. Other accepted formats retain their existing behavior.
fn codec_supported(mime: &str, stream: &MediaStream) -> bool {
    let Some(kind) = stream.codec_type.as_deref() else { return true };
    if !matches!(kind, "audio" | "video") { return true; }
    let Some(codec) = stream.codec_name.as_deref() else { return false };
    match (mime, kind) {
        ("video/mp4", "video") => codec == "h264",
        ("video/mp4", "audio") => matches!(codec, "aac" | "mp3"),
        ("video/webm", "video") => matches!(codec, "vp8" | "vp9" | "av1"),
        ("video/webm", "audio") => matches!(codec, "vorbis" | "opus"),
        _ => true,
    }
}

fn unsupported_codec(mime: &str, streams: &[MediaStream]) -> Option<String> {
    streams.iter().find_map(|stream| {
        let kind = stream.codec_type.as_deref()?;
        if !matches!(kind, "audio" | "video") || codec_supported(mime, stream) { return None; }
        let codec = stream.codec_name.as_deref().unwrap_or("unknown");
        let supported = match (mime, kind) {
            ("video/mp4", "video") => "H.264",
            ("video/mp4", "audio") => "AAC or MP3",
            ("video/webm", "video") => "VP8, VP9, or AV1",
            ("video/webm", "audio") => "Vorbis or Opus",
            _ => return None,
        };
        Some(format!("Unsupported {kind} codec '{codec}' for {mime}; supported codecs: {supported}"))
    })
}

static MEDIA_PROBE_SEM: std::sync::LazyLock<tokio::sync::Semaphore> =
    std::sync::LazyLock::new(|| tokio::sync::Semaphore::new(2));

/// Inspect container streams without decoding or re-encoding them. MP4 and
/// WebM are fail-closed: if ffprobe cannot establish the codecs, do not publish
/// a file that may be unplayable in the browser.
async fn validate_codecs(cfg: &Config, input: &Path, mime: &str) -> Result<(), String> {
    if !matches!(mime, "video/mp4" | "video/webm") { return Ok(()); }
    let _permit = MEDIA_PROBE_SEM.acquire().await
        .map_err(|_| "Media codec probe is unavailable".to_string())?;
    let input = input.to_string_lossy().into_owned();
    let output = tokio::time::timeout(
        Duration::from_secs(30),
        tokio::process::Command::new(&cfg.ffprobe_path)
            .args(["-v", "error", "-show_entries", "stream=codec_type,codec_name", "-of", "json", input.as_str()])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .output(),
    ).await;
    let output = match output {
        Ok(Ok(output)) => output,
        Ok(Err(e)) => return Err(format!("Could not run ffprobe: {e}")),
        Err(_) => return Err("Timed out while inspecting media codecs".into()),
    };
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr);
        eprintln!("[media] ffprobe failed for {input}: {}", detail.trim());
        return Err("Could not inspect media codecs".into());
    }
    let probe: MediaProbe = serde_json::from_slice(&output.stdout)
        .map_err(|e| format!("Could not parse media codec probe: {e}"))?;
    if probe.streams.is_empty() {
        return Err("No audio or video streams found".into());
    }
    if let Some(error) = unsupported_codec(mime, &probe.streams) { return Err(error); }
    Ok(())
}

fn sanitize_stem(name: &str) -> String {
    let stem = Path::new(name).file_stem().and_then(|s| s.to_str()).unwrap_or("");
    let s: String = stem.chars()
        .map(|c| if c.is_whitespace() { '-' } else { c })
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    if s.is_empty() { "file".into() } else { s }
}

/// Spawn ffmpeg (argv array, never a shell) to make a 200px JPEG thumb.
/// Returns the thumb path on success, None on any failure (upload proceeds
/// without a thumbnail, as before).
static THUMB_SEM: std::sync::LazyLock<tokio::sync::Semaphore> =
    std::sync::LazyLock::new(|| tokio::sync::Semaphore::new(2));

async fn make_thumb(cfg: &Config, input: &Path, thumb: &Path, video: bool) -> Option<PathBuf> {
    let _permit = THUMB_SEM.acquire().await.ok()?;
    async fn run(cfg: &Config, input: &Path, thumb: &Path, at: Option<&str>) -> bool {
        let mut args: Vec<String> = vec!["-y".into(), "-i".into(), input.to_string_lossy().into_owned()];
        if let Some(t) = at { args.extend(["-ss".into(), t.into()]); }
        args.extend([
            "-vf".into(), "scale='if(gt(iw,ih),200,-2)':'if(gt(iw,ih),-2,200)'".into(), "-frames:v".into(), "1".into(), "-q:v".into(), "4".into(),
            thumb.to_string_lossy().into_owned()]);
        let status = tokio::time::timeout(Duration::from_secs(30), tokio::process::Command::new(&cfg.ffmpeg_path).args(&args)
            .kill_on_drop(true)
            .stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null())
            .status()).await;
        status.is_ok_and(|s| s.is_ok_and(|st| st.success()))
            && tokio::fs::metadata(thumb).await.map(|m| m.len() > 0).unwrap_or(false)
    }
    if video {
        // 1s first (avoids black fade-ins), then 0s, as before.
        if run(cfg, input, thumb, Some("00:00:01")).await { return Some(thumb.to_path_buf()); }
        if run(cfg, input, thumb, Some("00:00:00")).await { return Some(thumb.to_path_buf()); }
        None
    } else {
        run(cfg, input, thumb, None).await.then(|| thumb.to_path_buf())
    }
}

async fn quarantine(state: &AppState, url_path: &Option<String>) {
    let Some(p) = url_path.as_deref().filter(|p| !p.is_empty()) else { return };
    let name = Path::new(p).file_name().and_then(|n| n.to_str()).unwrap_or("");
    if name.is_empty() { return; }
    let from = state.cfg.upload_dir.join(name);
    match tokio::fs::rename(&from, state.cfg.quarantine_dir.join(name)).await {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            // Already evicted to the secondary: fetch it into quarantine
            // before deleting the secondary copy, so the forensic copy
            // survives. Only drop the secondary copy if we saved it (or
            // it was already gone).
            if state.cfg.secondary.is_some() && state.storage.fetch_to_quarantine(name).await {
                state.storage.delete_from_secondary(name).await;
            }
        }
        Err(e) => eprintln!("Could not quarantine {name}: {e}"),
    }
}

fn push_in_background(state: &AppState, key: String) {
    if !state.cfg.push_on_upload || state.cfg.secondary.is_none() { return; }
    let store = state.storage.clone();
    tokio::spawn(async move {
        if let Err(e) = store.push_to_secondary(&key).await {
            eprintln!("[storage] background push {key} failed: {e}");
        }
    });
}

// ---------------------------------------------------------------------------
// DB bootstrap (idempotent — opens the existing messageboard.db directly)
// ---------------------------------------------------------------------------

fn init_db(conn: &Connection) {
    let _ = conn.execute_batch(
        "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; \
         PRAGMA busy_timeout=5000; PRAGMA foreign_keys=ON; PRAGMA cache_size=-2000; PRAGMA temp_store=MEMORY;");
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS threads (
            id INTEGER PRIMARY KEY AUTOINCREMENT, createdAt TEXT NOT NULL,
            lastBump TEXT NOT NULL, messageCount INTEGER NOT NULL DEFAULT 0,
            isArchived BOOLEAN NOT NULL DEFAULT 0);
         CREATE TABLE IF NOT EXISTS messages (
            id INTEGER PRIMARY KEY AUTOINCREMENT, threadId INTEGER NOT NULL,
            text TEXT NOT NULL, signature TEXT NOT NULL, hash TEXT,
            mediaUrl TEXT, thumbnailUrl TEXT, timestamp TEXT NOT NULL,
            isHeadPost BOOLEAN NOT NULL DEFAULT 0,
            FOREIGN KEY (threadId) REFERENCES threads (id) ON DELETE CASCADE);
         CREATE INDEX IF NOT EXISTS idx_messages_threadId ON messages (threadId);
         CREATE INDEX IF NOT EXISTS idx_threads_lastBump ON threads (lastBump);
         CREATE TABLE IF NOT EXISTS graffiti (
            x INTEGER, y INTEGER, char TEXT, brightness REAL DEFAULT 1.0,
            color INTEGER DEFAULT 0, timestamp INTEGER, PRIMARY KEY (x, y));")
        .expect("schema bootstrap failed");
    let has_color: bool = match conn.prepare("PRAGMA table_info(graffiti)") {
        Ok(mut stmt) => stmt.query_map([], |r| r.get::<_, String>(1))
            .ok().into_iter().flatten().filter_map(Result::ok).any(|n| n == "color"),
        Err(_) => false,
    };
    if !has_color {
        conn.execute("ALTER TABLE graffiti ADD COLUMN color INTEGER DEFAULT 0", []).unwrap();
    }
}

// ---------------------------------------------------------------------------
// Row types (field names match the old JSON responses)
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct ThreadSummary {
    #[serde(rename = "threadId")] thread_id: i64,
    #[serde(rename = "messageCount")] message_count: i64,
    #[serde(rename = "lastBump")] last_bump: String,
    text: String, signature: String,
    hash: Option<String>,
    #[serde(rename = "mediaUrl")] media_url: Option<String>,
    #[serde(rename = "thumbnailUrl")] thumbnail_url: Option<String>,
    timestamp: String,
}

#[derive(Serialize)]
struct MessageRow {
    id: i64, #[serde(rename = "threadId")] thread_id: i64, text: String,
    signature: String, hash: Option<String>,
    #[serde(rename = "mediaUrl")] media_url: Option<String>,
    #[serde(rename = "thumbnailUrl")] thumbnail_url: Option<String>,
    timestamp: String,
    #[serde(rename = "isHeadPost")] is_head_post: bool,
}

/// Empty/whitespace signatures (posted before the Anonymous fallback
/// was applied, or via clients that send an empty field) display as
/// "Anonymous" — same as the old Node backend's `signature || 'Anonymous'`.
fn display_signature(s: &str) -> &str {
    if s.trim().is_empty() { "Anonymous" } else { s }
}

fn map_message(r: &rusqlite::Row<'_>) -> rusqlite::Result<MessageRow> {
    let signature: String = r.get(3)?;
    Ok(MessageRow {
        id: r.get(0)?, thread_id: r.get(1)?, text: r.get(2)?, signature: display_signature(&signature).into(),
        hash: r.get(4)?, media_url: r.get(5)?, thumbnail_url: r.get(6)?,
        timestamp: r.get(7)?, is_head_post: r.get::<_, i64>(8)? != 0,
    })
}

// ---------------------------------------------------------------------------
// Upload preparation (shared by thread creation and replies)
// ---------------------------------------------------------------------------

/// Lock the DB, recovering a poisoned mutex instead of panicking (with
/// `panic = "abort"` a poisoned lock must never take the process down).
fn db_lock(db: &Arc<Mutex<Connection>>) -> std::sync::MutexGuard<'_, Connection> {
    db.lock().unwrap_or_else(|e| e.into_inner())
}

struct Prepared {
    text: String, signature: String, timestamp: String,
    hash: Option<String>, media_url: Option<String>, thumbnail_url: Option<String>,
}

enum PrepError { Bad(String) }

/// Removes the staged upload on drop unless disarmed (after promotion),
/// so every early-error return cleans up instead of leaking files.
struct StagedGuard(Option<PathBuf>);
impl Drop for StagedGuard {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() { let _ = std::fs::remove_file(p); }
    }
}

static UPLOAD_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

async fn prepare_message(state: &AppState, mut multipart: Multipart) -> Result<Prepared, PrepError> {
    let mut text = String::new();
    let mut signature: Option<String> = None;
    let mut secret: Option<String> = None;
    let mut staged: Option<(PathBuf, String)> = None; // (path, original filename)
    let mut staged_guard = StagedGuard(None);

    while let Some(field) = match multipart.next_field().await {
        Ok(f) => f, Err(e) => return Err(PrepError::Bad(e.to_string())),
    } {
        let mut field = field;
        match field.name().unwrap_or("") {
            "text" => text = field.text().await.map_err(|e| PrepError::Bad(e.to_string()))?,
            "signature" => signature = Some(field.text().await.map_err(|e| PrepError::Bad(e.to_string()))?),
            "secret" => secret = Some(field.text().await.map_err(|e| PrepError::Bad(e.to_string()))?),
            "media" => {
                // A second media field replaces the first: drop its file.
                if let Some((old, _)) = staged.take() { let _ = tokio::fs::remove_file(&old).await; staged_guard.0 = None; }
                let filename = field.file_name().unwrap_or("file").to_string();
                let seq = UPLOAD_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let path = state.cfg.staging_dir.join(format!("upload-{}-{seq}-{}", now_epoch_ms(), sanitize_stem(&filename)));
                staged_guard.0 = Some(path.clone());
                let mut file = tokio::fs::File::create(&path).await.map_err(|e| PrepError::Bad(e.to_string()))?;
                let mut size: u64 = 0;
                while let Some(chunk) = match field.chunk().await {
                    Ok(c) => c, Err(e) => return Err(PrepError::Bad(e.to_string())),
                } {
                    size += chunk.len() as u64;
                    if size > 20 * 1024 * 1024 { return Err(PrepError::Bad("File too large (max 20MB)".into())); }
                    tokio::io::AsyncWriteExt::write_all(&mut file, &chunk).await.map_err(|e| PrepError::Bad(e.to_string()))?;
                }
                staged = Some((path, filename));
            }
            _ => { while let Ok(Some(_)) = field.chunk().await {} }
        }
    }

    if text.trim_end().is_empty() && staged.is_none() { return Err(PrepError::Bad("Message must have text or media.".into())); }
    if text.chars().count() > 5000 { return Err(PrepError::Bad("Message too long (max 5000 characters).".into())); }
    if let Some(s) = &signature { if s.chars().count() > 50 { return Err(PrepError::Bad("Signature too long (max 50 characters).".into())); } }
    if let Some(s) = &secret { if s.chars().count() > 72 { return Err(PrepError::Bad("Invalid signature code.".into())); } }

    let mut media_url = None;
    let mut thumbnail_url = None;
    if let Some((staged_path, orig_name)) = staged {
        let mut head = [0u8; 32];
        let mut f = tokio::fs::File::open(&staged_path).await.map_err(|e| PrepError::Bad(e.to_string()))?;
        let n = tokio::io::AsyncReadExt::read(&mut f, &mut head).await.map_err(|e| PrepError::Bad(e.to_string()))?;
        let Some((mime, ext)) = sniff_type(&head[..n]) else {
            let _ = tokio::fs::remove_file(&staged_path).await;
            return Err(PrepError::Bad("Invalid file type.".into()));
        };
        drop(f);
        if let Err(message) = validate_codecs(&state.cfg, &staged_path, mime).await {
            let _ = tokio::fs::remove_file(&staged_path).await;
            return Err(PrepError::Bad(message));
        }
        let seq = UPLOAD_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let base = format!("{}-{}-{seq}", sanitize_stem(&orig_name), now_epoch_ms());
        let final_name = format!("{base}.{ext}");
        let dest = state.cfg.upload_dir.join(&final_name);
        tokio::fs::rename(&staged_path, &dest).await.map_err(|e| PrepError::Bad(e.to_string()))?;
        staged_guard.0 = None; // promoted: no longer the guard's file
        push_in_background(state, final_name.clone());
        if mime.starts_with("image/") || mime.starts_with("video/") {
            let thumb_name = format!("{base}_thumb.jpg");
            let thumb_path = state.cfg.upload_dir.join(&thumb_name);
            if make_thumb(&state.cfg, &dest, &thumb_path, mime.starts_with("video/")).await.is_some() {
                thumbnail_url = Some(format!("/uploads/{thumb_name}"));
                push_in_background(state, thumb_name);
            }
        }
        media_url = Some(format!("/uploads/{final_name}"));
    }

    Ok(Prepared {
        text: text.trim_end().to_string(),
        signature: signature.filter(|s| !s.trim().is_empty()).unwrap_or_else(|| "Anonymous".into()),
        timestamp: now_iso(),
        hash: secret.filter(|s| !s.is_empty()).map(|s| tripcode(&state.cfg.salt, &s)),
        media_url, thumbnail_url,
    })
}

fn full_message(id: i64, thread_id: i64, p: &Prepared, head: bool) -> Value {
    json!({"id": id, "threadId": thread_id, "text": p.text, "signature": p.signature,
        "timestamp": p.timestamp, "hash": p.hash, "mediaUrl": p.media_url,
        "thumbnailUrl": p.thumbnail_url, "isHeadPost": head})
}

// ---------------------------------------------------------------------------
// Handlers: board API
// ---------------------------------------------------------------------------

async fn list_threads(State(s): State<AppState>) -> Response {
    let db = db_lock(&s.db);
    let mut stmt = match db.prepare(
        "SELECT t.id, t.messageCount, t.lastBump, m.text, m.signature, m.hash, m.mediaUrl, m.thumbnailUrl, m.timestamp
         FROM threads t JOIN messages m ON t.id = m.threadId
         WHERE t.isArchived = 0 AND m.isHeadPost = 1 ORDER BY t.lastBump DESC") {
        Ok(s) => s, Err(e) => return internal(e).into_response(),
    };
    let rows = match stmt.query_map([], |r| Ok(ThreadSummary {
        thread_id: r.get(0)?, message_count: r.get(1)?, last_bump: r.get(2)?,
        text: r.get(3)?, signature: r.get(4)?, hash: r.get(5)?, media_url: r.get(6)?,
        thumbnail_url: r.get(7)?, timestamp: r.get(8)? })) {
        Ok(rows) => rows.collect::<Result<Vec<_>, _>>()
            .map(|mut v| { for t in &mut v { if t.signature.trim().is_empty() { t.signature = "Anonymous".into(); } } v }),
        Err(e) => return internal(e).into_response(),
    };
    match rows { Ok(v) => Json(v).into_response(), Err(e) => internal(e).into_response() }
}

async fn get_thread(State(s): State<AppState>, AxumPath(thread_id): AxumPath<i64>) -> Response {
    let db = db_lock(&s.db);
    let mut stmt = match db.prepare("SELECT * FROM messages WHERE threadId = ? ORDER BY timestamp ASC") {
        Ok(s) => s, Err(e) => return internal(e).into_response(),
    };
    let rows = match stmt.query_map([thread_id], map_message) {
        Ok(rows) => rows.collect::<Result<Vec<_>, _>>(),
        Err(e) => return internal(e).into_response(),
    };
    match rows {
        Ok(v) if !v.is_empty() => Json(v).into_response(),
        Ok(_) => err_resp(StatusCode::NOT_FOUND, "Thread not found").into_response(),
        Err(e) => internal(e).into_response(),
    }
}


fn insert_thread(db: &mut Connection, p: &Prepared) -> rusqlite::Result<(i64, i64)> {
    let tx = db.transaction()?;
    tx.execute("INSERT INTO threads (createdAt, lastBump, messageCount) VALUES (?1, ?2, 1)", params![p.timestamp, p.timestamp])?;
    let tid = tx.last_insert_rowid();
    tx.execute("INSERT INTO messages (threadId, text, signature, hash, mediaUrl, thumbnailUrl, timestamp, isHeadPost) VALUES (?1,?2,?3,?4,?5,?6,?7,1)",
        params![tid, p.text, p.signature, p.hash, p.media_url, p.thumbnail_url, p.timestamp])?;
    let mid = tx.last_insert_rowid();
    tx.commit()?;
    Ok((tid, mid))
}
fn insert_reply(db: &mut Connection, thread_id: i64, p: &Prepared) -> rusqlite::Result<Option<i64>> {
    let exists = db.query_row("SELECT 1 FROM threads WHERE id = ?1", [thread_id], |r| r.get::<_, i64>(0)).optional()?.is_some();
    if !exists { return Ok(None); }
    let tx = db.transaction()?;
    tx.execute("INSERT INTO messages (threadId, text, signature, hash, mediaUrl, thumbnailUrl, timestamp, isHeadPost) VALUES (?1,?2,?3,?4,?5,?6,?7,0)",
        params![thread_id, p.text, p.signature, p.hash, p.media_url, p.thumbnail_url, p.timestamp])?;
    let mid = tx.last_insert_rowid();
    tx.execute("UPDATE threads SET lastBump = ?1, messageCount = messageCount + 1 WHERE id = ?2", params![p.timestamp, thread_id])?;
    tx.commit()?;
    Ok(Some(mid))
}
/// (mediaUrl, thumbnailUrl, wasHeadPost, threadId) for quarantine.
type QuarantineRow = (Option<String>, Option<String>, bool, i64);

/// Returns the quarantine row, or None.
fn delete_message_db(db: &mut Connection, id: i64, hash: &str) -> rusqlite::Result<Option<QuarantineRow>> {
    let tx = db.transaction()?;
    let found = tx.query_row("SELECT isHeadPost, threadId, mediaUrl, thumbnailUrl FROM messages WHERE id = ?1 AND hash = ?2",
        params![id, hash], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, Option<String>>(2)?, r.get::<_, Option<String>>(3)?))).optional()?;
    let Some((head, thread_id, media, thumb)) = found else { return Ok(None); };
    if head != 0 {
        // Deleting a thread's head post banishes the whole thread to the
        // necroweb: scrub the head post and archive the thread (replies
        // stay, reachable via /api/archived-threads and /thread/{id}).
        tx.execute("UPDATE messages SET text='[DELETED]', signature='[DELETED]', hash='', mediaUrl='', thumbnailUrl='' WHERE id = ?1", [id])?;
        tx.execute("UPDATE threads SET isArchived = 1 WHERE id = ?1", [thread_id])?;
    } else {
        tx.execute("DELETE FROM messages WHERE id = ?1", [id])?;
        tx.execute("UPDATE threads SET messageCount = messageCount - 1 WHERE id = ?1", [thread_id])?;
    }
    tx.commit()?;
    Ok(Some((media, thumb, head != 0, thread_id)))
}

async fn create_thread(State(s): State<AppState>, headers: axum::http::HeaderMap,
                       conn: ConnectInfo<SocketAddr>, mp: Multipart) -> Response {
    if !rate_ok(&s, "thread", client_ip(&headers, &conn), 10, Duration::from_secs(900)) {
        return err_resp(StatusCode::TOO_MANY_REQUESTS, "Too many requests").into_response();
    }
    let p = match prepare_message(&s, mp).await {
        Ok(p) => p, Err(PrepError::Bad(m)) => return bad(m).into_response(),
    };
    // Scope the DB call so the mutex guard drops before any await below.
    let insert_result = {
        let mut guard = db_lock(&s.db);
        insert_thread(&mut guard, &p)
    };
    let (thread_id, message_id) = match insert_result {
        Ok(ids) => ids, Err(e) => {
            // Upload already promoted: remove it so a failed insert does
            // not leave an orphan file behind.
            if let Some(u) = &p.media_url { quarantine(&s, &Some(u.clone())).await; }
            if let Some(u) = &p.thumbnail_url { quarantine(&s, &Some(u.clone())).await; }
            return internal(e).into_response();
        },
    };
    check_archive(&s);
    let msg = full_message(message_id, thread_id, &p, true);
    // Wire format kept identical to the Node backend: {threadId, message}.
    // The frontends destructure exactly this shape.
    let payload = json!({"threadId": thread_id, "message": msg});
    let _ = s.events.send(SseEvent::NewMessage(payload.clone()));
    let _ = s.events.send(SseEvent::NewThread(payload));
    (StatusCode::CREATED, Json(json!({"status": "Thread created", "threadId": thread_id}))).into_response()
}

async fn reply_thread(State(s): State<AppState>, headers: axum::http::HeaderMap,
                      conn: ConnectInfo<SocketAddr>, AxumPath(thread_id): AxumPath<i64>, mp: Multipart) -> Response {
    if !rate_ok(&s, "reply", client_ip(&headers, &conn), 30, Duration::from_secs(900)) {
        return err_resp(StatusCode::TOO_MANY_REQUESTS, "Too many requests").into_response();
    }
    // Existence first: don't upload media for a thread that doesn't exist.
    {
        let db = db_lock(&s.db);
        let exists = db.query_row("SELECT 1 FROM threads WHERE id = ?1", [thread_id], |r| r.get::<_, i64>(0))
            .optional().unwrap_or(None).is_some();
        if !exists { return err_resp(StatusCode::NOT_FOUND, "Thread not found.").into_response(); }
    }
    let p = match prepare_message(&s, mp).await {
        Ok(p) => p, Err(PrepError::Bad(m)) => return bad(m).into_response(),
    };
    // Scope the DB call so the mutex guard drops before any await below
    // (a guard live across an await makes the handler future !Send).
    let mid_result = {
        let mut guard = db_lock(&s.db);
        insert_reply(&mut guard, thread_id, &p)
    };
    let mid = match mid_result {
        Ok(Some(mid)) => mid,
        Ok(None) => {
            if let Some(u) = &p.media_url { quarantine(&s, &Some(u.clone())).await; }
            if let Some(u) = &p.thumbnail_url { quarantine(&s, &Some(u.clone())).await; }
            return err_resp(StatusCode::NOT_FOUND, "Thread not found.").into_response();
        }
        Err(e) => {
            if let Some(u) = &p.media_url { quarantine(&s, &Some(u.clone())).await; }
            if let Some(u) = &p.thumbnail_url { quarantine(&s, &Some(u.clone())).await; }
            return internal(e).into_response();
        }
    };
    let msg = full_message(mid, thread_id, &p, false);
    let _ = s.events.send(SseEvent::NewMessage(json!({"threadId": thread_id, "message": msg.clone()})));
    (StatusCode::CREATED, Json(json!({"status": "Post Successful!", "message": msg}))).into_response()
}

async fn delete_message(State(s): State<AppState>, headers: axum::http::HeaderMap,
                        conn: ConnectInfo<SocketAddr>, AxumPath(id): AxumPath<i64>, Json(body): Json<Value>) -> Response {
    if !rate_ok(&s, "delete", client_ip(&headers, &conn), 20, Duration::from_secs(900)) {
        return err_resp(StatusCode::TOO_MANY_REQUESTS, "Too many requests").into_response();
    }
    let secret = body.get("secret").and_then(Value::as_str).unwrap_or("").trim();
    if secret.is_empty() { return bad("No signature code provided").into_response(); }
    let hash = tripcode(&s.cfg.salt, secret);
    let row = match delete_message_db(&mut db_lock(&s.db), id, &hash) {
        Ok(Some(row)) => row,
        Ok(None) => return err_resp(StatusCode::FORBIDDEN, "Invalid signature code or message not found").into_response(),
        Err(e) => return internal(e).into_response(),
    };
    quarantine(&s, &row.0).await;
    quarantine(&s, &row.1).await;
    if row.2 {
        // Head post deleted: tell open front pages to drop the card now
        // instead of waiting for a reload.
        let _ = s.events.send(SseEvent::ThreadArchived(json!({"threadId": row.3})));
        return Json(json!({"success": true, "archived": true})).into_response();
    }
    Json(json!({"success": true})).into_response()
}

fn check_archive(s: &AppState) {
    let db = db_lock(&s.db);
    let count: i64 = db.query_row("SELECT COUNT(*) FROM threads WHERE isArchived = 0", [], |r| r.get(0)).unwrap_or(0);
    if count > s.cfg.thread_limit {
        if let Ok(Some(id)) = db.query_row("SELECT id FROM threads WHERE isArchived = 0 ORDER BY lastBump ASC LIMIT 1", [], |r| r.get::<_, i64>(0)).optional() {
            if db.execute("UPDATE threads SET isArchived = 1 WHERE id = ?1", [id]).is_ok() {
                let _ = s.events.send(SseEvent::ThreadArchived(json!({"threadId": id})));
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Graffiti
// ---------------------------------------------------------------------------

async fn graffiti_config(State(s): State<AppState>) -> Response {
    let mut r = Json(json!({"width": s.cfg.wall_width, "height": s.cfg.wall_height, "maxPixels": s.cfg.max_pixels()})).into_response();
    r.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("public, max-age=300"));
    r
}

async fn get_graffiti(State(s): State<AppState>) -> Response {
    let db = db_lock(&s.db);
    let mut stmt = match db.prepare("SELECT x, y, char, brightness, color FROM graffiti") {
        Ok(s) => s, Err(e) => return internal(e).into_response(),
    };
    let rows = match stmt.query_map([], |r| Ok(json!([r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?, r.get::<_, f64>(3)?, r.get::<_, i64>(4)?]))) {
        Ok(rows) => rows.collect::<Result<Vec<_>, _>>(),
        Err(e) => return internal(e).into_response(),
    };
    match rows { Ok(v) => Json(v).into_response(), Err(e) => internal(e).into_response() }
}

#[derive(Deserialize)]
struct GraffitiBody { pixels: Vec<Value> }

async fn post_graffiti(State(s): State<AppState>, headers: axum::http::HeaderMap,
                       conn: ConnectInfo<SocketAddr>, Json(body): Json<GraffitiBody>) -> Response {
    if !rate_ok(&s, "graffiti", client_ip(&headers, &conn), 500, Duration::from_secs(300)) {
        return err_resp(StatusCode::TOO_MANY_REQUESTS, "Too many requests").into_response();
    }
    let pixels = &body.pixels;
    if pixels.is_empty() { return bad("Invalid data").into_response(); }
    if pixels.len() > s.cfg.max_pixels() { return err_resp(StatusCode::PAYLOAD_TOO_LARGE, format!("Too many pixels in one request (max {})", s.cfg.max_pixels())).into_response(); }
    let mut unique: HashMap<String, Value> = HashMap::new();
    for p in pixels {
        let x = p.get("x").and_then(Value::as_i64);
        let y = p.get("y").and_then(Value::as_i64);
        let (Some(x), Some(y)) = (x, y) else { return bad("Pixel out of bounds").into_response() };
        if !(0..s.cfg.wall_width).contains(&x) || !(0..s.cfg.wall_height).contains(&y) { return bad("Pixel out of bounds").into_response(); }
        let ch = p.get("char").and_then(Value::as_str).unwrap_or("");
        if !(1..=2).contains(&ch.chars().count()) { return bad("Invalid char").into_response(); }
        if ch.chars().any(|c| { let cp = c as u32; cp < 32 || (0x7f..=0x9f).contains(&cp) || (0x200b..=0x200f).contains(&cp) }) {
            return bad("Invalid char").into_response();
        }
        let ci = p.get("color").and_then(Value::as_i64).unwrap_or(0);
        if !((0..=7).contains(&ci) || ci == 8 || (800..=877).contains(&ci)) { return bad("Invalid color index").into_response(); }
        unique.insert(format!("{x},{y}"), json!({"x": x, "y": y, "char": ch, "color": ci, "brightness": 1.0}));
    }
    let rows: Vec<Value> = unique.into_values().collect();
    let ts = now_epoch_ms();
    // Run the transaction off the Tokio worker threads: a max-size paste
    // is tens of thousands of upserts and must not stall SSE serving.
    let db = s.db.clone();
    let rows_for_db = rows.clone();
    let result = tokio::task::spawn_blocking(move || -> rusqlite::Result<()> {
        let mut db = db_lock(&db);
        let tx = db.transaction()?;
        {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO graffiti (x, y, char, brightness, color, timestamp) VALUES (?1,?2,?3,1.0,?4,?5) \
                 ON CONFLICT(x, y) DO UPDATE SET char=excluded.char, brightness=1.0, color=excluded.color, timestamp=excluded.timestamp")?;
            for row in &rows_for_db {
                stmt.execute(params![row["x"].as_i64().unwrap_or(0), row["y"].as_i64().unwrap_or(0), row["char"].as_str().unwrap_or(""), row["color"].as_i64().unwrap_or(0), ts])?;
            }
        }
        tx.commit()?;
        Ok(())
    }).await;
    match result {
        Ok(Ok(())) => {},
        Ok(Err(e)) => return internal(e).into_response(),
        Err(e) => return internal(e).into_response(),
    }
    // Queue for aggregated fanout (merged per cell, flushed every 500 ms).
    {
        let mut pending = s.pending_pixels.lock().unwrap();
        for row in rows { pending.insert(format!("{},{}", row["x"], row["y"]), row); }
    }
    Json(json!({"success": true})).into_response()
}

// ---------------------------------------------------------------------------
// SSE
// ---------------------------------------------------------------------------

async fn updates(State(s): State<AppState>, headers: axum::http::HeaderMap,
                 conn: ConnectInfo<SocketAddr>) -> Response {
    let ip = client_ip(&headers, &conn);
    {
        let mut counts = s.sse_counts.lock().unwrap();
        if *counts.get(&ip).unwrap_or(&0) >= 20 {
            return err_resp(StatusCode::SERVICE_UNAVAILABLE, "Too many open streams from your address").into_response();
        }
        *counts.entry(ip).or_insert(0) += 1;
    }
    let rx = s.events.subscribe();
    let counts = s.sse_counts.clone();
    struct SseState {
        rx: broadcast::Receiver<SseEvent>,
        ip: IpAddr,
        counts: Arc<Mutex<HashMap<IpAddr, usize>>>,
    }
    impl Drop for SseState {
        fn drop(&mut self) {
            if let Ok(mut counts) = self.counts.lock() {
                if let Some(n) = counts.get_mut(&self.ip) {
                    *n = n.saturating_sub(1);
                    if *n == 0 { counts.remove(&self.ip); }
                }
            }
        }
    }
    let stream = futures_util::stream::unfold(
        SseState { rx, ip, counts },
        |mut st| async move {
            let frame = tokio::select! {
                msg = st.rx.recv() => match msg {
                    Ok(ev) => Some(format!("event: {}\ndata: {}\n\n", ev.name(), serde_json::to_string(&ev.payload()).unwrap_or_default())),
                    // Fell behind: keep the stream alive (clients can
                    // re-sync on next event); only end on channel close.
                    Err(broadcast::error::RecvError::Lagged(_)) => Some(": lagged\n\n".to_string()),
                    Err(broadcast::error::RecvError::Closed) => None,
                },
                _ = tokio::time::sleep(Duration::from_secs(30)) => Some(": ping\n\n".to_string()),
            };
            frame.map(|f| (Ok::<_, io::Error>(Bytes::from(f)), st))
        });
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .header(header::CONNECTION, "keep-alive")
        .body(Body::from_stream(stream)).unwrap()
}

// ---------------------------------------------------------------------------
// Static / pages / uploads / proxies
// ---------------------------------------------------------------------------

fn mime_static(path: &Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()).as_deref() {
        Some("html") => "text/html; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("js") => "text/javascript; charset=utf-8",
        Some("json") => "application/json",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("svg") => "image/svg+xml",
        Some("woff2") => "font/woff2",
        Some("woff") => "font/woff",
        Some("ttf") => "font/ttf",
        Some("ico") => "image/x-icon",
        Some("txt") => "text/plain; charset=utf-8",
        Some("xml") => "application/xml",
        _ => "application/octet-stream",
    }
}

async fn serve_page(state: &AppState, file: &str) -> Response {
    match tokio::fs::read(state.cfg.public_dir.join(file)).await {
        Ok(bytes) => Response::builder().header(header::CONTENT_TYPE, mime_static(Path::new(file)))
            .body(Body::from(bytes)).unwrap(),
        Err(_) => err_resp(StatusCode::NOT_FOUND, "Page not found.").into_response(),
    }
}

async fn fallback(State(s): State<AppState>, uri: Uri) -> Response {
    let rel = uri.path().trim_start_matches('/');
    let rel = if rel.is_empty() { "index.html" } else { rel };
    // Only serve files inside public/ — reject any traversal segment.
    if rel.split('/').any(|seg| seg == "..") {
        return err_resp(StatusCode::NOT_FOUND, "Not found").into_response();
    }
    match tokio::fs::read(s.cfg.public_dir.join(rel)).await {
        Ok(bytes) => Response::builder().header(header::CONTENT_TYPE, mime_static(Path::new(rel)))
            .body(Body::from(bytes)).unwrap(),
        Err(_) => err_resp(StatusCode::NOT_FOUND, "Not found").into_response(),
    }
}

async fn thread_page(State(s): State<AppState>, AxumPath(id): AxumPath<i64>) -> Response {
    let exists = db_lock(&s.db).query_row("SELECT 1 FROM threads WHERE id = ?1", [id], |r| r.get::<_, i64>(0)).optional().unwrap_or(None).is_some();
    if exists { serve_page(&s, "messageboard.html").await } else { err_resp(StatusCode::NOT_FOUND, "Thread not found.").into_response() }
}

async fn wall_page(State(s): State<AppState>) -> Response {
    match tokio::fs::read_to_string(s.cfg.public_dir.join("graffiti.html")).await {
        Ok(html) => {
            let vars = format!(":root{{--wall-cols:{};--wall-rows:{};}}", s.cfg.wall_width, s.cfg.wall_height);
            Html(html.replace("</head>", &format!("<style>{vars}</style>\n</head>"))).into_response()
        }
        Err(_) => err_resp(StatusCode::NOT_FOUND, "Page not found.").into_response(),
    }
}

async fn archived(State(s): State<AppState>, Query(q): Query<HashMap<String, String>>) -> Response {
    let page: i64 = q.get("page").and_then(|v| v.parse().ok()).unwrap_or(1).max(1);
    let db = db_lock(&s.db);
    let total: i64 = db.query_row("SELECT COUNT(*) FROM threads WHERE isArchived = 1", [], |r| r.get(0)).unwrap_or(0);
    let mut stmt = match db.prepare(
        "SELECT t.id, t.messageCount, t.lastBump, m.text, m.signature, m.hash, m.mediaUrl, m.thumbnailUrl
         FROM threads t JOIN messages m ON t.id = m.threadId
         WHERE t.isArchived = 1 AND m.isHeadPost = 1 ORDER BY t.lastBump DESC LIMIT ?1 OFFSET ?2") {
        Ok(s) => s, Err(e) => return internal(e).into_response(),
    };
    let rows = match stmt.query_map(params![20, (page - 1) * 20], |r| Ok(json!({
        "threadId": r.get::<_, i64>(0)?, "messageCount": r.get::<_, i64>(1)?, "lastBump": r.get::<_, String>(2)?,
        "text": r.get::<_, String>(3)?, "signature": display_signature(&r.get::<_, String>(4)?).to_string(), "hash": r.get::<_, Option<String>>(5)?,
        "mediaUrl": r.get::<_, Option<String>>(6)?, "thumbnailUrl": r.get::<_, Option<String>>(7)?
    }))) {
        Ok(rows) => rows.collect::<Result<Vec<_>, _>>(),
        Err(e) => return internal(e).into_response(),
    };
    match rows {
        Ok(threads) => Json(json!({"threads": threads, "page": page, "totalPages": (total + 19) / 20, "total": total})).into_response(),
        Err(e) => internal(e).into_response(),
    }
}

async fn serve_upload(State(s): State<AppState>, AxumPath(key): AxumPath<String>,
                      headers: axum::http::HeaderMap) -> Response {
    let range = headers.get(header::RANGE).and_then(|v| v.to_str().ok()).map(|v| v.to_string());
    s.storage.serve(&key, range.as_deref()).await
}

/// Forward /radio/api/* to the local radio backend (raw HTTP, streamed
/// response; request bodies buffered up to 32 MiB — radio uploads cap at 20).
async fn radio_proxy(State(s): State<AppState>, headers: axum::http::HeaderMap,
                     conn: ConnectInfo<SocketAddr>, uri: Uri,
                     method: Method, body: Body) -> Response {
    // Use the raw (still percent-encoded) path_and_query: AxumPath would
    // decode %0d%0a into request-line-breaking bytes and drop the query
    // string entirely.
    let raw = uri.path_and_query().map(|pq| pq.as_str()).unwrap_or("/");
    let (raw_path, raw_query) = match raw.split_once('?') { Some((p, q)) => (p, Some(q)), None => (raw, None) };
    let suffix = raw_path.strip_prefix("/radio/api").unwrap_or("");
    let target = if suffix.is_empty() { "/api".to_string() } else { format!("/api{suffix}") };
    let target = match raw_query { Some(q) => format!("{target}?{q}"), None => target };
    if target.bytes().any(|b| b <= 0x1F || b == 0x7F) || target.contains(' ') || target.contains('#') {
        return bad("Invalid request target").into_response();
    }
    let bytes = match axum::body::to_bytes(body, 32 * 1024 * 1024).await {
        Ok(b) => b, Err(_) => return err_resp(StatusCode::PAYLOAD_TOO_LARGE, "Request too large").into_response(),
    };
    let mut hdrs: Vec<(String, String)> = vec![("X-Forwarded-For".into(), client_ip(&headers, &conn).to_string())];
    for k in ["authorization", "content-type"] {
        if let Some(v) = headers.get(k).and_then(|v| v.to_str().ok()) { hdrs.push((k.into(), v.into())); }
    }
    match http::request(&s.cfg.radio_addr, method.as_str(), &target, &hdrs, &bytes, Some(Duration::from_secs(120))).await {
        Ok(resp) => {
            let mut builder = Response::builder().status(resp.status);
            for (k, v) in &resp.headers {
                if k.eq_ignore_ascii_case("connection") || k.eq_ignore_ascii_case("transfer-encoding") { continue; }
                if let (Ok(name), Ok(val)) = (k.parse::<axum::http::HeaderName>(), HeaderValue::from_str(v)) {
                    builder = builder.header(name, val);
                }
            }
            builder.body(Body::from_stream(resp.body)).unwrap()
        }
        Err(e) => { eprintln!("Radio proxy error: {e}"); err_resp(StatusCode::BAD_GATEWAY, "Radio service unavailable").into_response() }
    }
}

async fn stream_proxy(State(s): State<AppState>) -> Response {
    let Some((addr, path)) = http::parse_http_url(&s.cfg.icecast_url) else {
        return err_resp(StatusCode::BAD_GATEWAY, "Stream unavailable").into_response();
    };
    match http::request(&addr, "GET", &path, &[], &[], Some(Duration::from_secs(10))).await {
        Ok(resp) if resp.status < 400 => {
            let mut builder = Response::builder().status(resp.status);
            for (k, v) in &resp.headers {
                if k.eq_ignore_ascii_case("connection") || k.eq_ignore_ascii_case("transfer-encoding") { continue; }
                if let (Ok(name), Ok(val)) = (k.parse::<axum::http::HeaderName>(), HeaderValue::from_str(v)) {
                    builder = builder.header(name, val);
                }
            }
            builder.body(Body::from_stream(resp.body)).unwrap()
        }
        Ok(resp) => { eprintln!("Icecast replied {}", resp.status); err_resp(StatusCode::BAD_GATEWAY, "Stream unavailable").into_response() }
        Err(e) => { eprintln!("Error connecting to Icecast: {e}"); err_resp(StatusCode::BAD_GATEWAY, "Stream unavailable").into_response() }
    }
}

async fn security_headers(req: axum::http::Request<Body>, next: Next) -> Response {
    let mut resp = next.run(req).await;
    let h = resp.headers_mut();
    h.insert("X-Content-Type-Options", HeaderValue::from_static("nosniff"));
    h.insert("X-Frame-Options", HeaderValue::from_static("DENY"));
    h.insert("Referrer-Policy", HeaderValue::from_static("no-referrer"));
    h.insert("Content-Security-Policy", HeaderValue::from_static(
        "default-src 'self'; script-src 'self' https://cdn.jsdelivr.net 'unsafe-inline'; \
         style-src 'self' 'unsafe-inline'; img-src 'self' data: blob:; media-src 'self' blob:; \
         font-src 'self'; connect-src 'self'; frame-ancestors 'none'; base-uri 'self'; form-action 'self'; object-src 'none'"));
    resp
}

fn router(state: AppState) -> Router {
    let graffiti_limit = DefaultBodyLimit::max(state.cfg.graffiti_body_limit());
    Router::new()
        .route("/api/threads", get(list_threads))
        .route("/api/thread/{threadId}", get(get_thread))
        .route("/api/thread", post(create_thread).route_layer(DefaultBodyLimit::max(21 * 1024 * 1024)))
        .route("/api/thread/{threadId}/reply", post(reply_thread).route_layer(DefaultBodyLimit::max(21 * 1024 * 1024)))
        .route("/api/delete/{messageID}", post(delete_message))
        .route("/api/graffiti/config", get(graffiti_config))
        .route("/api/graffiti", get(get_graffiti).post(post_graffiti).route_layer(graffiti_limit))
        .route("/api/updates", get(updates))
        .route("/api/archived-threads", get(archived))
        .route("/thread/{threadId}", get(thread_page))
        .route("/radio", get(|State(s): State<AppState>| async move { serve_page(&s, "radio.html").await }))
        .route("/admin", get(|State(s): State<AppState>| async move { serve_page(&s, "admin.html").await }))
        .route("/wall", get(wall_page))
        .route("/necroweb", get(|State(s): State<AppState>| async move { serve_page(&s, "necroweb.html").await }))
        .route("/stream", get(stream_proxy))
        .route("/uploads/{key}", get(serve_upload))
        .route("/radio/api/{*rest}", any(radio_proxy))
        .fallback(fallback)
        .layer(axum::middleware::from_fn(security_headers))
        .with_state(state)
}

fn main() {
    // Single-threaded startup first (Config::from_env loads .env via
    // std::env::set_var, which is UB once other threads are running),
    // then build the Tokio runtime and block_on the async body.
    let root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let root = std::env::var("MESSAGEBOARD_ROOT").map(PathBuf::from).unwrap_or(root);
    let cfg = Config::from_env(&root);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2).enable_all()
        .build().expect("tokio runtime");
    runtime.block_on(async move { run(cfg).await });
}

async fn run(cfg: Config) {
    for d in [&cfg.upload_dir, &cfg.staging_dir, &cfg.quarantine_dir] {
        std::fs::create_dir_all(d).unwrap_or_else(|e| panic!("cannot create {d:?}: {e}"));
    }
    let conn = Connection::open(&cfg.db_path).unwrap_or_else(|e| panic!("cannot open db: {e}"));
    init_db(&conn);
    let (tx, _rx) = broadcast::channel::<SseEvent>(1024);
    let state = AppState {
        cfg: cfg.clone(), db: Arc::new(Mutex::new(conn)), storage: TieredStore::new(&cfg),
        events: tx, sse_counts: Arc::new(Mutex::new(HashMap::new())),
        rate: Arc::new(Mutex::new(HashMap::new())), pending_pixels: Arc::new(Mutex::new(HashMap::new())),
    };

    // Graffiti fanout: merge per cell, flush one frame per 500 ms.
    {
        let s = state.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(500)).await;
                let frame: Vec<Value> = {
                    let mut p = s.pending_pixels.lock().unwrap();
                    if p.is_empty() { continue; }
                    p.drain().map(|(_, v)| v).collect()
                };
                let _ = s.events.send(SseEvent::GraffitiUpdate(frame));
            }
        });
    }
    // Graffiti decay every 48 h.
    {
        let s = state.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(48 * 3600)).await;
                let db = db_lock(&s.db);
                let _ = db.execute("UPDATE graffiti SET brightness = brightness * 0.7", []);
                let _ = db.execute("DELETE FROM graffiti WHERE brightness < 0.1", []);
                let _ = s.events.send(SseEvent::GraffitiDecay(json!({"factor": 0.7, "threshold": 0.1})));
            }
        });
    }
    // Staging sweep + secondary-fill promotion + cap enforcement.
    {
        let s = state.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(60)).await;
                let cutoff = SystemTime::now() - Duration::from_secs(3600);
                if let Ok(mut rd) = tokio::fs::read_dir(&s.cfg.staging_dir).await {
                    while let Ok(Some(e)) = rd.next_entry().await {
                        if let Ok(m) = e.metadata().await {
                            if m.modified().map(|t| t < cutoff).unwrap_or(false) {
                                let _ = tokio::fs::remove_file(e.path()).await;
                            }
                        }
                    }
                }
                s.storage.finalize_fills().await;
            }
        });
    }
    if cfg.secondary.is_some() {
        let s = state.clone();
        tokio::spawn(async move { s.storage.backfill_secondary().await; });
    }

    let listener = tokio::net::TcpListener::bind(cfg.bind_addr).await
        .unwrap_or_else(|e| panic!("cannot bind {}: {e}", cfg.bind_addr));
    eprintln!("Message Board (Rust) listening on {}", cfg.bind_addr);
    if let Some(sec) = &cfg.secondary {
        eprintln!("Secondary storage: {} (cache cap {} bytes)", sec.base_url, cfg.cache_max_bytes);
    }
    axum::serve(listener, router(state).into_make_service_with_connect_info::<SocketAddr>())
        .await.unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conn(ip: &str) -> ConnectInfo<SocketAddr> {
        ConnectInfo(ip.parse::<SocketAddr>().unwrap())
    }

    #[test]
    fn client_ip_rightmost_untrusted_wins() {
        // Leftmost is attacker-controlled; the rightmost untrusted hop is
        // the real client.
        let mut h = axum::http::HeaderMap::new();
        h.insert("x-forwarded-for", "1.2.3.4, 5.6.7.8".parse::<HeaderValue>().unwrap());
        assert_eq!(client_ip(&h, &conn("127.0.0.1:1234")), "5.6.7.8".parse::<IpAddr>().unwrap());
        // Untrusted peer: XFF ignored entirely.
        let mut h = axum::http::HeaderMap::new();
        h.insert("x-forwarded-for", "1.2.3.4".parse::<HeaderValue>().unwrap());
        assert_eq!(client_ip(&h, &conn("8.8.8.8:1234")), "8.8.8.8".parse::<IpAddr>().unwrap());
        // All-private chain falls back to the leftmost entry.
        let mut h = axum::http::HeaderMap::new();
        h.insert("x-forwarded-for", "10.0.0.1, 192.168.1.1".parse::<HeaderValue>().unwrap());
        assert_eq!(client_ip(&h, &conn("127.0.0.1:1234")), "10.0.0.1".parse::<IpAddr>().unwrap());
    }

    #[test]
    fn sniff_type_cases() {
        assert_eq!(sniff_type(b"\xff\xd8\xff\x00"), Some(("image/jpeg", "jpg")));
        // MP4 brand check: isom is MP4, heic is not.
        let mut mp4 = vec![0, 0, 0, 0x18];
        mp4.extend_from_slice(b"ftypisom");
        assert_eq!(sniff_type(&mp4), Some(("video/mp4", "mp4")));
        let mut heic = vec![0, 0, 0, 0x18];
        heic.extend_from_slice(b"ftypheic");
        assert_eq!(sniff_type(&heic), None);
        // MPEG-1 Layer III header (FF FB 90 00) is mp3; random FF E0 is not.
        assert_eq!(sniff_type(&[0xFF, 0xFB, 0x90, 0x00]), Some(("audio/mpeg", "mp3")));
        assert_eq!(sniff_type(&[0xFF, 0xE0, 0x00, 0x10]), None);
        assert_eq!(sniff_type(b"ID3\x04\x00\x00"), Some(("audio/mpeg", "mp3")));
    }

    #[test]
    fn codec_validation_cases() {
        let stream = |kind: &str, codec: &str| MediaStream {
            codec_type: Some(kind.into()),
            codec_name: Some(codec.into()),
        };
        assert!(unsupported_codec("video/mp4", &[
            stream("video", "h264"), stream("audio", "aac"),
        ]).is_none());
        let error = unsupported_codec("video/mp4", &[
            stream("video", "mpeg4"), stream("audio", "aac"),
        ]).unwrap();
        assert!(error.contains("mpeg4"));
        assert!(error.contains("H.264"));
        // An audio-only MP4 is still a valid upload.
        assert!(unsupported_codec("video/mp4", &[stream("audio", "aac")]).is_none());
        assert!(unsupported_codec("video/mp4", &[stream("audio", "ac3")]).is_some());
        assert!(unsupported_codec("video/webm", &[
            stream("video", "vp9"), stream("audio", "opus"),
        ]).is_none());
        assert!(unsupported_codec("video/webm", &[stream("video", "mpeg4")]).is_some());

        let probe: MediaProbe = serde_json::from_str(
            r#"{"streams":[{"codec_name":"mpeg4","codec_type":"video"},{"codec_name":"aac","codec_type":"audio"}]}"#,
        ).unwrap();
        assert!(unsupported_codec("video/mp4", &probe.streams).is_some());
    }
}
