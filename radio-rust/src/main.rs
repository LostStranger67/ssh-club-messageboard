mod http;

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::body::Body;
use axum::extract::{ConnectInfo, DefaultBodyLimit, Multipart, Path as AxumPath, Query, State};
use axum::http::{header, HeaderValue, StatusCode, Uri};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, patch, post};
use axum::{Json, Router};
use futures_util::StreamExt;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use tokio::io::AsyncReadExt;

use http::HttpResponse;

// ---------------------------------------------------------------------------
// Config
// ---------------------------------------------------------------------------

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

/// Load `.env` with dotenv override:true semantics (the Node radio's
/// `dotenv.config({ override: true })`): values in the file beat the
/// inherited environment. Same as the board, just opposite precedence.
fn load_dotenv(path: &Path) {
    let Ok(text) = std::fs::read_to_string(path) else { return };
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') { continue; }
        let Some((k, v)) = line.split_once('=') else { continue };
        let k = k.trim().trim_start_matches("export ").trim();
        let v = v.trim().trim_matches(|c| c == '"' || c == '\'');
        std::env::set_var(k, v);
    }
}

#[derive(Clone, Debug)]
struct Config {
    bind_addr: SocketAddr,
    db_path: PathBuf,
    upload_dir: PathBuf,
    normalized_dir: PathBuf,
    public_dir: PathBuf,
    admin_password: String,
    oracle_vpn_ip: String,
    telnet_port: u16,
    ssh_host: String,
    music_path: String,   // trailing slash, e.g. /home/ubuntu/radio/music/
    jingles_path: String, // trailing slash
    now_playing_url: String,
    ffmpeg: String,
    ffprobe: String,
}

impl Config {
    fn from_env(root: PathBuf) -> Self {
        load_dotenv(&root.join(".env"));
        let admin_password = env("ADMIN_PASSWORD").unwrap_or_else(|| {
            eprintln!("FATAL: ADMIN_PASSWORD is not set (radio/.env). Refusing to start with a default admin password.");
            std::process::exit(1);
        });
        let oracle_vpn_ip = env("ORACLE_VPN_IP").unwrap_or_else(|| {
            eprintln!("FATAL: ORACLE_VPN_IP is not set (radio/.env).");
            std::process::exit(1);
        });
        let port: u16 = env("PORT").and_then(|v| v.parse().ok()).unwrap_or(3456);
        let db_path = PathBuf::from(env("CATALOG_PATH").unwrap_or_else(|| root.join("catalog.db").to_string_lossy().into_owned()));
        Config {
            bind_addr: env("BIND_ADDR").and_then(|v| v.parse().ok())
                .unwrap_or_else(|| format!("127.0.0.1:{port}").parse().unwrap()),
            db_path,
            upload_dir: root.join("uploads"),
            normalized_dir: root.join("normalized"),
            public_dir: root.join("public"),
            admin_password,
            oracle_vpn_ip,
            telnet_port: env("ORACLE_TELNET_PORT").and_then(|v| v.parse().ok()).unwrap_or(1234),
            ssh_host: env("SSH_HOST").unwrap_or_else(|| "oracle-proxy".into()),
            music_path: ensure_trailing_slash(env("ORACLE_MUSIC_PATH").unwrap_or_else(|| "/home/ubuntu/radio/music/".into())),
            jingles_path: ensure_trailing_slash(env("ORACLE_JINGLES_PATH").unwrap_or_else(|| "/home/ubuntu/radio/jingles/".into())),
            // Radio now runs next to Icecast, so the local status endpoint
            // replaces the old public HTTPS fetch (and needs no TLS stack).
            now_playing_url: env("NOW_PLAYING_URL").unwrap_or_else(|| "http://127.0.0.1:8000/status-json.xsl".into()),
            ffmpeg: env("FFMPEG_PATH").unwrap_or_else(|| "ffmpeg".into()),
            ffprobe: env("FFPROBE_PATH").unwrap_or_else(|| "ffprobe".into()),
        }
    }
}

fn ensure_trailing_slash(mut p: String) -> String {
    if !p.ends_with('/') { p.push('/'); }
    p
}

const TOKEN_TTL_MS: i64 = 7 * 24 * 60 * 60 * 1000;
const DEFAULT_SOURCE_URL: &str = "https://ssh-club.org/radio";

fn license_url(license_type: &str) -> Option<&'static str> {
    Some(match license_type {
        "CC-BY-4.0" => "https://creativecommons.org/licenses/by/4.0/",
        "CC-BY-SA-4.0" => "https://creativecommons.org/licenses/by-sa/4.0/",
        "CC-BY-NC-4.0" => "https://creativecommons.org/licenses/by-nc/4.0/",
        "CC-BY-NC-SA-4.0" => "https://creativecommons.org/licenses/by-nc-sa/4.0/",
        "CC0-1.0" => "https://creativecommons.org/publicdomain/zero/1.0/",
        "DIRECT_CONSENT" => return None,
        "CC-BY-SA-3.0" => "https://creativecommons.org/licenses/by-sa/3.0/",
        "CC-BY-NC-SA-3.0" => "https://creativecommons.org/licenses/by-nc-sa/3.0/",
        "CC-BY-NC-ND-3.0" => "https://creativecommons.org/licenses/by-nc-nd/3.0/",
        "CC-BY-NC-ND-4.0" => "https://creativecommons.org/licenses/by-nc-nd/4.0/",
        "SUNO_AI_FREE" => "https://suno.com/terms",
        _ => return None,
    })
}

fn is_license_type(t: &str) -> bool {
    matches!(t, "CC-BY-4.0" | "CC-BY-SA-4.0" | "CC-BY-NC-4.0" | "CC-BY-NC-SA-4.0"
        | "CC0-1.0" | "DIRECT_CONSENT" | "CC-BY-SA-3.0" | "CC-BY-NC-SA-3.0"
        | "CC-BY-NC-ND-3.0" | "CC-BY-NC-ND-4.0" | "SUNO_AI_FREE")
}

const LICENSE_LIST: &str = "CC-BY-4.0, CC-BY-SA-4.0, CC-BY-NC-4.0, CC-BY-NC-SA-4.0, CC0-1.0, DIRECT_CONSENT, CC-BY-SA-3.0, CC-BY-NC-SA-3.0, CC-BY-NC-ND-3.0, CC-BY-NC-ND-4.0, SUNO_AI_FREE";

#[derive(Clone)]
struct AppState {
    cfg: Config,
    db: Arc<Mutex<Connection>>,
    tokens: Arc<Mutex<HashMap<String, i64>>>, // token -> expiry epoch ms
    rate: Arc<Mutex<HashMap<(String, IpAddr), RateEntry>>>,
    np_cache: Arc<Mutex<Option<(Instant, Value)>>>,
}

fn db_lock(db: &Arc<Mutex<Connection>>) -> std::sync::MutexGuard<'_, Connection> {
    db.lock().unwrap_or_else(|e| e.into_inner())
}

type RateEntry = (u64, u64); // (window_start_epoch, count)

fn now_ms() -> i64 { SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0) }
fn now_secs() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0) }

fn err_resp(status: StatusCode, msg: impl Into<String>) -> (StatusCode, Json<Value>) {
    (status, Json(json!({ "error": msg.into() })))
}
fn bad(msg: impl Into<String>) -> (StatusCode, Json<Value>) { err_resp(StatusCode::BAD_REQUEST, msg) }
fn internal<E: std::fmt::Display>(e: E) -> (StatusCode, Json<Value>) {
    eprintln!("Internal error: {e}");
    (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": "Internal server error" })))
}

fn client_ip(headers: &axum::http::HeaderMap, conn: &ConnectInfo<SocketAddr>) -> IpAddr {
    // X-Forwarded-For is honoured only from loopback peers (the board
    // proxy); anyone else cannot forge per-IP buckets.
    if conn.0.ip().is_loopback() {
        if let Some(xff) = headers.get("x-forwarded-for").and_then(|v| v.to_str().ok()) {
            if let Some(first) = xff.split(',').next().and_then(|s| s.trim().parse::<IpAddr>().ok()) {
                return first;
            }
        }
    }
    conn.0.ip()
}

fn rate_ok(state: &AppState, scope: &str, ip: IpAddr, limit: u32, window: Duration) -> bool {
    let now = now_secs();
    let mut map = state.rate.lock().unwrap();
    if map.len() > 10_000 { map.retain(|_, (start, _)| now.saturating_sub(*start) < 900); }
    let entry = map.entry((scope.to_string(), ip)).or_insert((now, 0));
    if now.saturating_sub(entry.0) >= window.as_secs() { *entry = (now, 0); }
    entry.1 += 1;
    entry.1 <= limit as u64
}

/// Constant-time password comparison (same shape as the Node version).
fn safe_equal(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        let mut acc = 0u8; // burn a compare against itself to keep timing uniform
        for &x in a { acc |= x; }
        let _ = acc;
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b) { diff |= std::hint::black_box(x) ^ std::hint::black_box(y); }
    std::hint::black_box(diff) == 0
}

fn random_hex(bytes: usize) -> std::io::Result<String> {
    let mut buf = vec![0u8; bytes];
    let mut f = std::fs::File::open("/dev/urandom")?;
    std::io::Read::read_exact(&mut f, &mut buf)?;
    Ok(buf.iter().map(|b| format!("{b:02x}")).collect())
}

fn require_admin(state: &AppState, headers: &axum::http::HeaderMap) -> bool {
    let Some(token) = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer ")) else { return false };
    let mut tokens = state.tokens.lock().unwrap();
    match tokens.get(token) {
        Some(&exp) if exp > now_ms() => true,
        Some(_) => { tokens.remove(token); false }
        None => false,
    }
}

// ---------------------------------------------------------------------------
// Subprocess helpers — NO shell, ever (argv arrays only).
// ---------------------------------------------------------------------------

static SUBPROCESS_SEM: std::sync::LazyLock<tokio::sync::Semaphore> =
    std::sync::LazyLock::new(|| tokio::sync::Semaphore::new(2));

/// Run a binary with an explicit argv array; returns stdout on exit 0.
/// Bounded by `timeout_secs` (kill_on_drop) so corrupt media or a hung
/// scp/ssh cannot wedge a handler forever.
async fn run(cfg: &Config, program: &str, args: &[String], timeout_secs: u64) -> Result<String, String> {
    let _ = cfg;
    let _permit = SUBPROCESS_SEM.acquire().await.map_err(|e| e.to_string())?;
    let out = tokio::time::timeout(Duration::from_secs(timeout_secs), tokio::process::Command::new(program).args(args)
        .kill_on_drop(true)
        .stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped())
        .output())
        .await.map_err(|_| format!("{program} timed out after {timeout_secs}s"))?
        .map_err(|e| format!("{program} failed to start: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(format!("{program} exited {}: {}", out.status, String::from_utf8_lossy(&out.stderr).chars().take(300).collect::<String>()))
    }
}

/// POSIX single-quote for the REMOTE shell (ssh command string only).
fn shq(s: &str) -> String { format!("'{}'", s.replace('\'', "'\\''")) }

impl Config {
    /// True when this binary runs on the Oracle host itself (SSH_HOST=local):
    /// file transfers become local copies and ssh commands run directly.
    fn is_local(&self) -> bool { self.ssh_host == "local" }
}

async fn scp_to(cfg: &Config, local: &Path, remote_dir: &str, remote_name: &str) -> Result<(), String> {
    if cfg.is_local() {
        tokio::fs::create_dir_all(remote_dir).await.map_err(|e| e.to_string())?;
        return tokio::fs::copy(local, Path::new(remote_dir).join(remote_name)).await
            .map(|_| ()).map_err(|e| e.to_string());
    }
    run(cfg, "scp", &["-o".into(), "StrictHostKeyChecking=no".into(),
        local.to_string_lossy().into_owned(), format!("{}:{}{}", cfg.ssh_host, remote_dir, remote_name)], 120).await.map(|_| ())
}

async fn queue_song_on_oracle(cfg: &Config, song_path: &str) -> Result<String, String> {
    let mut stream = tokio::time::timeout(Duration::from_secs(5),
        tokio::net::TcpStream::connect((cfg.oracle_vpn_ip.as_str(), cfg.telnet_port)))
        .await.map_err(|_| "Telnet timeout".to_string())?
        .map_err(|e| e.to_string())?;
    tokio::io::AsyncWriteExt::write_all(&mut stream, format!("user_requests.push {song_path}\n").as_bytes())
        .await.map_err(|e| e.to_string())?;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        let n = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut chunk))
            .await.map_err(|_| "Telnet timeout".to_string())?.map_err(|e| e.to_string())?;
        if n == 0 { return Err("Connection closed prematurely".into()); }
        buf.extend_from_slice(&chunk[..n]);
        if String::from_utf8_lossy(&buf).contains("END") {
            return Ok(String::from_utf8_lossy(&buf).trim().to_string());
        }
    }
}

async fn validate_audio(cfg: &Config, path: &Path) -> Result<f64, String> {
    let stdout = run(cfg, &cfg.ffprobe, &["-v".into(), "quiet".into(), "-print_format".into(), "json".into(),
        "-show_format".into(), "-show_streams".into(), path.to_string_lossy().into_owned()], 30).await
        .map_err(|e| format!("File is not valid audio: {e}"))?;
    let meta: Value = serde_json::from_str(&stdout).map_err(|e| format!("Failed to parse audio metadata: {e}"))?;
    let has_audio = meta.get("streams").and_then(Value::as_array)
        .map(|s| s.iter().any(|st| st.get("codec_type").and_then(Value::as_str) == Some("audio"))).unwrap_or(false);
    if !has_audio { return Err("No audio stream found in file.".into()); }
    // ffprobe reports duration as a string ("10.000000") — parse either form.
    let duration = meta.get("format").and_then(|f| f.get("duration"))
        .and_then(|d| d.as_f64().or_else(|| d.as_str().and_then(|s| s.parse::<f64>().ok()))).unwrap_or(f64::NAN);
    if !(5.0..=600.0).contains(&duration) {
        return Err(format!("Invalid duration: {duration}s. Must be between 5s and 600s."));
    }
    Ok(duration)
}

/// Normalize to 128 kbps / 44.1 kHz / stereo MP3. `metadata` entries are
/// passed as separate argv elements (values with spaces stay intact).
async fn normalize(cfg: &Config, input: &Path, output: &Path, metadata: &[(&str, &str)]) -> Result<(), String> {
    let mut args = vec!["-y".into(), "-i".into(), input.to_string_lossy().into_owned(),
        "-map_metadata".into(), "-1".into(),
        "-b:a".into(), "128k".into(), "-ar".into(), "44100".into(), "-ac".into(), "2".into(), "-f".into(), "mp3".into()];
    for (k, v) in metadata { args.extend(["-metadata".into(), format!("{k}={v}")]); }
    args.extend(["-threads".into(), "1".into(), output.to_string_lossy().into_owned()]);
    run(cfg, &cfg.ffmpeg, &args, 120).await.map(|_| ())
}

// ---------------------------------------------------------------------------
// DB bootstrap (idempotent — opens the existing catalog.db directly)
// ---------------------------------------------------------------------------

fn init_db(conn: &Connection) {
    let _ = conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; \
        PRAGMA busy_timeout=5000; PRAGMA foreign_keys=ON; PRAGMA cache_size=-2000; PRAGMA temp_store=MEMORY;");
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS songs (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            filename TEXT UNIQUE NOT NULL,
            source TEXT NOT NULL DEFAULT 'uploaded' CHECK(source IN ('original', 'uploaded')),
            uploaded_at DATETIME DEFAULT CURRENT_TIMESTAMP,
            request_count INTEGER DEFAULT 0,
            last_requested_at DATETIME,
            file_size INTEGER, duration_seconds INTEGER,
            artist TEXT, title TEXT, license_type TEXT, license_url TEXT, source_url TEXT);
         CREATE TABLE IF NOT EXISTS news (
            id INTEGER PRIMARY KEY AUTOINCREMENT, text TEXT NOT NULL,
            created_at DATETIME DEFAULT CURRENT_TIMESTAMP);
         CREATE TABLE IF NOT EXISTS docket (
            id INTEGER PRIMARY KEY AUTOINCREMENT, text TEXT NOT NULL,
            status TEXT NOT NULL CHECK(status IN ('legalized', 'criminalized')),
            created_at DATETIME DEFAULT CURRENT_TIMESTAMP);")
        .expect("schema bootstrap failed");
    let cols: Vec<String> = conn.prepare("PRAGMA table_info(songs)").unwrap()
        .query_map([], |r| r.get(1)).unwrap().filter_map(Result::ok).collect();
    for col in ["artist", "title", "license_type", "license_url", "source_url"] {
        if !cols.iter().any(|c| c == col) {
            conn.execute(&format!("ALTER TABLE songs ADD COLUMN {col} TEXT"), []).unwrap();
        }
    }
}

// ---------------------------------------------------------------------------
// Multipart upload staging (streamed, 20 MiB cap)
// ---------------------------------------------------------------------------

async fn stage_upload(state: &AppState, mut field: axum::extract::multipart::Field<'_>)
    -> Result<(PathBuf, String), (StatusCode, Json<Value>)> {
    let filename = field.file_name().unwrap_or("file").to_string();
    let path = state.cfg.upload_dir.join(format!("field-{}-{}", now_ms(), random_hex(4).unwrap_or_else(|_| "0000".into())));
    let mut file = tokio::fs::File::create(&path).await.map_err(internal)?;
    let mut size: u64 = 0;
    while let Some(chunk) = match field.chunk().await {
        Ok(c) => c, Err(e) => { let _ = tokio::fs::remove_file(&path).await; return Err(bad(e.to_string())); }
    } {
        size += chunk.len() as u64;
        if size > 20 * 1024 * 1024 {
            let _ = tokio::fs::remove_file(&path).await;
            return Err(err_resp(StatusCode::PAYLOAD_TOO_LARGE, "File too large (max 20MB)"));
        }
        tokio::io::AsyncWriteExt::write_all(&mut file, &chunk).await.map_err(internal)?;
    }
    Ok((path, filename))
}

fn sanitize_field(s: &str) -> String {
    // Strip path separators, shell metacharacters, quotes and all control
    // characters. Commands are argv arrays, so this is defence in depth.
    let cleaned: String = s.chars()
        .filter(|c| !c.is_control()
            && !matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '\'' | '`' | '<' | '>' | '|' | ';' | '$' | '&' | '(' | ')' | '{' | '}' | '[' | ']' | '!' | '~' | '#' | '+' | '%' | '='))
        .collect();
    cleaned.split_whitespace().collect::<Vec<_>>().join(" ")
}

// ---------------------------------------------------------------------------
// Handlers: auth / admin songs
// ---------------------------------------------------------------------------

async fn login(State(s): State<AppState>, headers: axum::http::HeaderMap,
               conn: ConnectInfo<SocketAddr>, Json(body): Json<Value>) -> Response {
    if !rate_ok(&s, "login", client_ip(&headers, &conn), 5, Duration::from_secs(900)) {
        return err_resp(StatusCode::TOO_MANY_REQUESTS, "Too many requests from this IP, please try again after a minute").into_response();
    }
    let password = body.get("password").and_then(Value::as_str).unwrap_or("");
    if !safe_equal(password, &s.cfg.admin_password) {
        return err_resp(StatusCode::UNAUTHORIZED, "Unauthorized").into_response();
    }
    let token = match random_hex(32) {
        Ok(t) => t,
        Err(e) => return internal(e).into_response(),
    };
    s.tokens.lock().unwrap().insert(token.clone(), now_ms() + TOKEN_TTL_MS);
    Json(json!({ "token": token, "expiresInMs": TOKEN_TTL_MS })).into_response()
}

async fn admin_songs(State(s): State<AppState>, headers: axum::http::HeaderMap) -> Response {
    if !require_admin(&s, &headers) { return err_resp(StatusCode::UNAUTHORIZED, "Unauthorized").into_response(); }
    let db = db_lock(&s.db);
    let mut stmt = match db.prepare("SELECT * FROM songs ORDER BY uploaded_at DESC") {
        Ok(s) => s, Err(e) => return internal(e).into_response(),
    };
    let cols: Vec<String> = stmt.column_names().iter().map(|c| c.to_string()).collect();
    let rows = match stmt.query_map([], |r| {
        let mut obj = serde_json::Map::new();
        for (i, name) in cols.iter().enumerate() {
            obj.insert(name.clone(), match r.get_ref(i) {
                Ok(rusqlite::types::ValueRef::Null) => Value::Null,
                Ok(rusqlite::types::ValueRef::Integer(n)) => json!(n),
                Ok(rusqlite::types::ValueRef::Real(f)) => json!(f),
                Ok(rusqlite::types::ValueRef::Text(t)) => json!(String::from_utf8_lossy(t).into_owned()),
                Ok(rusqlite::types::ValueRef::Blob(b)) => json!(String::from_utf8_lossy(b).into_owned()),
                Err(_) => Value::Null,
            });
        }
        Ok(Value::Object(obj))
    }) {
        Ok(rows) => rows.collect::<Result<Vec<_>, _>>(),
        Err(e) => return internal(e).into_response(),
    };
    match rows { Ok(v) => Json(json!({ "songs": v })).into_response(), Err(e) => internal(e).into_response() }
}

fn safe_catalog_filename(name: &str) -> bool {
    !name.is_empty() && !name.contains('/') && !name.contains('\\') && !name.contains("..")
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b' '))
}

async fn delete_song(State(s): State<AppState>, headers: axum::http::HeaderMap,
                     AxumPath(id): AxumPath<i64>) -> Response {
    if !require_admin(&s, &headers) { return err_resp(StatusCode::UNAUTHORIZED, "Unauthorized").into_response(); }
    let filename: Option<String> = db_lock(&s.db)
        .query_row("SELECT filename FROM songs WHERE id = ?1", [id], |r| r.get(0)).optional().unwrap_or(None);
    let Some(filename) = filename else {
        return err_resp(StatusCode::NOT_FOUND, "Song not found").into_response();
    };
    if !safe_catalog_filename(&filename) {
        return err_resp(StatusCode::INTERNAL_SERVER_ERROR, "Stored filename is unsafe").into_response();
    }
    let deleted_dir = s.cfg.music_path.replace("music/", "deleted/");
    if deleted_dir == s.cfg.music_path {
        return err_resp(StatusCode::INTERNAL_SERVER_ERROR, "ORACLE_MUSIC_PATH does not contain a music/ segment").into_response();
    }
    let move_result = if s.cfg.is_local() {
        let _ = tokio::fs::create_dir_all(&deleted_dir).await;
        tokio::fs::rename(format!("{}{}", s.cfg.music_path, filename),
            Path::new(&deleted_dir).join(&filename)).await.map_err(|e| e.to_string())
    } else {
        let remote = format!("mv {} {}", shq(&format!("{}{}", s.cfg.music_path, filename)),
            shq(&Path::new(&deleted_dir).join(&filename).to_string_lossy()));
        run(&s.cfg, "ssh", &[s.cfg.ssh_host.clone(), remote], 120).await.map(|_| ())
    };
    if let Err(e) = move_result {
        eprintln!("Move error: {e}");
        return err_resp(StatusCode::INTERNAL_SERVER_ERROR, "Failed to move file to deleted folder").into_response();
    }
    if let Err(e) = db_lock(&s.db).execute("DELETE FROM songs WHERE id = ?1", [id]) {
        eprintln!("DB delete error: {e}");
        return err_resp(StatusCode::INTERNAL_SERVER_ERROR, "File moved but DB delete failed").into_response();
    }
    Json(json!({ "status": "moved_to_deleted", "filename": filename })).into_response()
}

async fn patch_song(State(s): State<AppState>, headers: axum::http::HeaderMap,
                    AxumPath(id): AxumPath<i64>, Json(body): Json<Value>) -> Response {
    if !require_admin(&s, &headers) { return err_resp(StatusCode::UNAUTHORIZED, "Unauthorized").into_response(); }
    let artist = body.get("artist").and_then(Value::as_str).unwrap_or("").to_string();
    let title = body.get("title").and_then(Value::as_str).unwrap_or("").to_string();
    if artist.is_empty() || title.is_empty() { return bad("Artist and title required").into_response(); }
    let filename: Option<String> = db_lock(&s.db)
        .query_row("SELECT filename FROM songs WHERE id = ?1", [id], |r| r.get(0)).optional().unwrap_or(None);
    let Some(filename) = filename else {
        return err_resp(StatusCode::NOT_FOUND, "Song not found").into_response();
    };
    if !safe_catalog_filename(&filename) {
        return err_resp(StatusCode::INTERNAL_SERVER_ERROR, "Stored filename is unsafe").into_response();
    }
    if let Err(e) = db_lock(&s.db).execute("UPDATE songs SET artist = ?1, title = ?2 WHERE id = ?3", params![artist, title, id]) {
        return err_resp(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response();
    }
    // Fire-and-forget ID3 sync on the remote host (as before).
    let cfg = s.cfg.clone();
    let filename = filename.clone();
    let (spawn_artist, spawn_title) = (artist.clone(), title.clone());
    tokio::spawn(async move {
        let (artist, title) = (spawn_artist, spawn_title);
        let target = format!("{}{}", cfg.music_path, filename);
        // Temp lives in normalized_dir (NOT music_path, where radio-source
        // would scan a half-written file) and carries a .tmp suffix.
        let temp = cfg.normalized_dir.join(format!("id3-{filename}.tmp"));
        let temp_str = temp.to_string_lossy().into_owned();
        let result = if cfg.is_local() {
            async {
                let r = run(&cfg, &cfg.ffmpeg, &["-y".into(), "-i".into(), target.clone(), "-c".into(), "copy".into(),
                    "-map_metadata".into(), "-1".into(), "-metadata".into(), format!("artist={artist}"),
                    "-metadata".into(), format!("title={title}"), "-f".into(), "mp3".into(), temp_str.clone()], 120).await;
                if let Err(e) = r { let _ = tokio::fs::remove_file(&temp).await; return Err(e); }
                tokio::fs::rename(&temp, &target).await.map(|_| ()).map_err(|e| e.to_string())
            }.await
        } else {
            let remote = format!("ffmpeg -y -i {} -c copy -map_metadata -1 -metadata artist={} -metadata title={} -f mp3 {} && mv {} {}",
                shq(&target), shq(&artist), shq(&title), shq(&temp_str), shq(&temp_str), shq(&target));
            run(&cfg, "ssh", &[cfg.ssh_host.clone(), remote], 120).await.map(|_| ())
        };
        match result {
            Ok(()) => eprintln!("ID3 updated for {filename}"),
            Err(e) => { let _ = tokio::fs::remove_file(&temp).await; eprintln!("ID3 sync failed for {filename}: {e}"); }
        }
    });
    Json(json!({ "status": "updated", "artist": artist, "title": title })).into_response()
}

async fn upload_jingle(State(s): State<AppState>, headers: axum::http::HeaderMap,
                       mut mp: Multipart) -> Response {
    if !require_admin(&s, &headers) { return err_resp(StatusCode::UNAUTHORIZED, "Unauthorized").into_response(); }
    let mut staged: Option<(PathBuf, String)> = None;
    while let Some(field) = match mp.next_field().await {
        Ok(f) => f, Err(e) => {
            if let Some((p, _)) = &staged { let _ = tokio::fs::remove_file(p).await; }
            return bad(e.to_string()).into_response();
        }
    } {
        let mut field = field;
        if field.name().unwrap_or("") == "jingle" {
            match stage_upload(&s, field).await { Ok(v) => staged = Some(v), Err(r) => return r.into_response() }
        } else {
            while let Ok(Some(_)) = field.chunk().await {}
        }
    }
    let Some((original_path, original_name)) = staged else {
        return bad("No file uploaded").into_response();
    };
    let safe: String = original_name.chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ' '))
        .collect::<String>().split_whitespace().collect::<Vec<_>>().join(" ");
    if safe.is_empty() {
        let _ = tokio::fs::remove_file(&original_path).await;
        return bad("Invalid filename").into_response();
    }
    let suffix = format!("{}-{}", now_ms(), random_hex(3).unwrap_or_else(|_| "000".into()));
    let base = Path::new(&safe).file_stem().and_then(|v| v.to_str()).unwrap_or("jingle");
    let final_name = format!("{base}__{suffix}.mp3");
    let normalized = s.cfg.normalized_dir.join(&final_name);
    let result = async {
        normalize(&s.cfg, &original_path, &normalized, &[]).await?;
        scp_to(&s.cfg, &normalized, &s.cfg.jingles_path, &final_name).await
    }.await;
    let _ = tokio::fs::remove_file(&original_path).await;
    let _ = tokio::fs::remove_file(&normalized).await;
    match result {
        Ok(()) => Json(json!({ "status": "uploaded", "filename": final_name })).into_response(),
        Err(e) => { eprintln!("Jingle upload error: {e}"); internal(e).into_response() }
    }
}

// ---------------------------------------------------------------------------
// Handlers: public catalogue / request / upload
// ---------------------------------------------------------------------------

#[derive(serde::Serialize)]
struct SongOut {
    id: i64, artist: String, title: String, source: String,
    #[serde(rename = "uploaded_at")] uploaded_at: Option<String>,
    #[serde(rename = "request_count")] request_count: i64,
    #[serde(rename = "license_type")] license_type: Option<String>,
    #[serde(rename = "license_url")] license_url: Option<String>,
    #[serde(rename = "source_url")] source_url: String,
}

async fn list_songs(State(s): State<AppState>, Query(q): Query<HashMap<String, String>>) -> Response {
    let search = q.get("q").cloned().unwrap_or_default();
    let db = db_lock(&s.db);
    let result = if search.is_empty() {
        let mut stmt = match db.prepare(
            "SELECT id, artist, title, source, uploaded_at, request_count, license_type, license_url, source_url, filename \
             FROM songs ORDER BY source DESC, uploaded_at DESC") {
            Ok(s) => s, Err(e) => return internal(e).into_response(),
        };
        let rows_iter = stmt.query_map([], song_row);
        match rows_iter {
            Ok(rows) => rows.collect::<Result<Vec<_>, _>>(),
            Err(e) => return internal(e).into_response(),
        }
    } else {
        let like = format!("%{search}%");
        let mut stmt = match db.prepare(
            "SELECT id, artist, title, source, uploaded_at, request_count, license_type, license_url, source_url, filename \
             FROM songs WHERE artist LIKE ?1 OR title LIKE ?1 OR filename LIKE ?1 \
             ORDER BY source DESC, uploaded_at DESC") {
            Ok(s) => s, Err(e) => return internal(e).into_response(),
        };
        let rows_iter = stmt.query_map([like], song_row);
        match rows_iter {
            Ok(rows) => rows.collect::<Result<Vec<_>, _>>(),
            Err(e) => return internal(e).into_response(),
        }
    };
    match result {
        Ok(rows) => Json(json!({ "songs": rows })).into_response(),
        Err(e) => internal(e).into_response(),
    }
}

fn song_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<SongOut> {
    let artist: Option<String> = r.get(1)?;
    let title: Option<String> = r.get(2)?;
    let filename: String = r.get(9)?;
    Ok(SongOut {
        id: r.get(0)?,
        artist: artist.filter(|a| !a.is_empty()).unwrap_or_else(|| "Unknown".into()),
        title: title.filter(|t| !t.is_empty()).unwrap_or_else(|| {
            filename.strip_suffix(".mp3").map(|s| s.to_string()).unwrap_or_else(|| "Untitled".into())
        }),
        source: r.get(3)?,
        uploaded_at: r.get(4)?,
        request_count: r.get(5)?,
        license_type: r.get(6)?,
        license_url: r.get(7)?,
        source_url: r.get::<_, Option<String>>(8)?.filter(|u| !u.is_empty()).unwrap_or_else(|| DEFAULT_SOURCE_URL.into()),
    })
}

async fn request_song(State(s): State<AppState>, headers: axum::http::HeaderMap,
                      conn: ConnectInfo<SocketAddr>, Json(body): Json<Value>) -> Response {
    if !rate_ok(&s, "request", client_ip(&headers, &conn), 10, Duration::from_secs(60)) {
        return err_resp(StatusCode::TOO_MANY_REQUESTS, "Too many requests from this IP, please try again after a minute").into_response();
    }
    let song_id = body.get("songId").and_then(Value::as_i64);
    let Some(song_id) = song_id else {
        return bad("No song ID specified").into_response();
    };
    let filename: Option<String> = db_lock(&s.db)
        .query_row("SELECT filename FROM songs WHERE id = ?1", [song_id], |r| r.get(0)).optional().unwrap_or(None);
    let Some(filename) = filename else {
        return err_resp(StatusCode::NOT_FOUND, "Song not found").into_response();
    };
    let _ = db_lock(&s.db).execute(
        "UPDATE songs SET request_count = request_count + 1, last_requested_at = CURRENT_TIMESTAMP WHERE id = ?1", [song_id]);
    match queue_song_on_oracle(&s.cfg, &format!("{}{}", s.cfg.music_path, filename)).await {
        Ok(response) => Json(json!({ "status": "queued", "response": response })).into_response(),
        Err(e) => { eprintln!("Queue error: {e}"); err_resp(StatusCode::INTERNAL_SERVER_ERROR, "Failed to queue song").into_response() }
    }
}

async fn upload_song(State(s): State<AppState>, headers: axum::http::HeaderMap,
                     conn: ConnectInfo<SocketAddr>, mut mp: Multipart) -> Response {
    if !rate_ok(&s, "upload", client_ip(&headers, &conn), 3, Duration::from_secs(60)) {
        return err_resp(StatusCode::TOO_MANY_REQUESTS, "Too many requests from this IP, please try again after a minute").into_response();
    }
    let (mut artist, mut title, mut license_type, mut source_url) = (String::new(), String::new(), String::new(), String::new());
    let mut staged: Option<PathBuf> = None;
    while let Some(field) = match mp.next_field().await {
        Ok(f) => f, Err(e) => {
            if let Some(p) = &staged { let _ = tokio::fs::remove_file(p).await; }
            return bad(e.to_string()).into_response();
        }
    } {
        let mut field = field;
        match field.name().unwrap_or("") {
            "artist" => artist = field.text().await.unwrap_or_default(),
            "title" => title = field.text().await.unwrap_or_default(),
            "licenseType" => license_type = field.text().await.unwrap_or_default(),
            "sourceUrl" => source_url = field.text().await.unwrap_or_default(),
            "track" => match stage_upload(&s, field).await {
                Ok((p, _)) => staged = Some(p),
                Err(r) => return r.into_response(),
            },
            _ => { while let Ok(Some(_)) = field.chunk().await {} }
        }
    }
    let Some(original_path) = staged else { return bad("No file uploaded").into_response() };
    let safe_artist = sanitize_field(&artist);
    let safe_title = sanitize_field(&title);
    if safe_artist.is_empty() || safe_title.is_empty() {
        let _ = tokio::fs::remove_file(&original_path).await;
        return bad("Artist and title cannot be empty").into_response();
    }
    if safe_artist.chars().count() > 100 || safe_title.chars().count() > 100 {
        let _ = tokio::fs::remove_file(&original_path).await;
        return bad("Artist and title must be at most 100 characters").into_response();
    }
    if !is_license_type(&license_type) {
        let _ = tokio::fs::remove_file(&original_path).await;
        return bad(format!("A valid license is required. Allowed: {LICENSE_LIST}")).into_response();
    }
    let safe_source_url = {
        let raw = source_url.trim();
        if raw.starts_with("http://") || raw.starts_with("https://") { raw.to_string() } else { DEFAULT_SOURCE_URL.into() }
    };
    let suffix = format!("{}-{}", now_ms(), random_hex(3).unwrap_or_else(|_| "000".into()));
    let final_name = format!("{safe_artist} - {safe_title}__{suffix}.mp3");
    let normalized = s.cfg.normalized_dir.join(&final_name);
    let validate = validate_audio(&s.cfg, &original_path).await;
    if let Err(e) = validate {
        let _ = tokio::fs::remove_file(&original_path).await;
        return bad(e).into_response();
    }
    let outcome = async {
        normalize(&s.cfg, &original_path, &normalized, &[
            ("title", safe_title.as_str()), ("artist", safe_artist.as_str()), ("album", "DoNotEn.tr"),
        ]).await?;
        scp_to(&s.cfg, &normalized, &s.cfg.music_path, &final_name).await?;
        Ok::<(), String>(())
    }.await;
    let _ = tokio::fs::remove_file(&original_path).await;
    if let Err(e) = outcome {
        let _ = tokio::fs::remove_file(&normalized).await;
        eprintln!("Upload error: {e}");
        return internal(e).into_response();
    }
    let _ = tokio::fs::remove_file(&normalized).await;
    match db_lock(&s.db).execute(
        "INSERT INTO songs (filename, source, artist, title, uploaded_at, request_count, license_type, license_url, source_url) \
         VALUES (?1, 'uploaded', ?2, ?3, CURRENT_TIMESTAMP, 0, ?4, ?5, ?6)",
        params![final_name, safe_artist, safe_title, license_type, license_url(&license_type), safe_source_url]) {
        Ok(_) => Json(json!({ "status": "uploaded", "filename": final_name })).into_response(),
        Err(e) => {
            eprintln!("DB insert error: {e}");
            err_resp(StatusCode::INTERNAL_SERVER_ERROR, "File was stored, but the catalog insert failed. Tell the radio DJ.").into_response()
        }
    }
}

// ---------------------------------------------------------------------------
// Handlers: docket / news
// ---------------------------------------------------------------------------

fn row_json(r: &rusqlite::Row<'_>, cols: &[String]) -> rusqlite::Result<Value> {
    let mut obj = serde_json::Map::new();
    for (i, name) in cols.iter().enumerate() {
        obj.insert(name.clone(), match r.get_ref(i) {
            Ok(rusqlite::types::ValueRef::Null) => Value::Null,
            Ok(rusqlite::types::ValueRef::Integer(n)) => json!(n),
            Ok(rusqlite::types::ValueRef::Real(f)) => json!(f),
            Ok(rusqlite::types::ValueRef::Text(t)) => json!(String::from_utf8_lossy(t).into_owned()),
            Ok(rusqlite::types::ValueRef::Blob(b)) => json!(String::from_utf8_lossy(b).into_owned()),
            Err(_) => Value::Null,
        });
    }
    Ok(Value::Object(obj))
}

async fn list_docket(State(s): State<AppState>) -> Response {
    let db = db_lock(&s.db);
    let mut stmt = match db.prepare("SELECT * FROM docket ORDER BY created_at DESC") {
        Ok(s) => s, Err(e) => return internal(e).into_response(),
    };
    let cols: Vec<String> = stmt.column_names().iter().map(|c| c.to_string()).collect();
    let rows_iter = stmt.query_map([], |r| row_json(r, &cols));
    match match rows_iter {
        Ok(rows) => rows.collect::<Result<Vec<_>, _>>(),
        Err(e) => return internal(e).into_response(),
    } {
        Ok(v) => Json(json!({ "laws": v })).into_response(),
        Err(e) => internal(e).into_response(),
    }
}

async fn add_docket(State(s): State<AppState>, headers: axum::http::HeaderMap, Json(body): Json<Value>) -> Response {
    if !require_admin(&s, &headers) { return err_resp(StatusCode::UNAUTHORIZED, "Unauthorized").into_response(); }
    let text = body.get("text").and_then(Value::as_str).unwrap_or("");
    let status = body.get("status").and_then(Value::as_str).unwrap_or("");
    if text.is_empty() || !matches!(status, "legalized" | "criminalized") {
        return bad("Invalid law or status").into_response();
    }
    let db = db_lock(&s.db);
    match db.execute("INSERT INTO docket (text, status) VALUES (?1, ?2)", params![text, status]) {
        Ok(_) => Json(json!({ "id": db.last_insert_rowid(), "text": text, "status": status })).into_response(),
        Err(e) => internal(e).into_response(),
    }
}

async fn patch_docket(State(s): State<AppState>, headers: axum::http::HeaderMap,
                      AxumPath(id): AxumPath<i64>, Json(body): Json<Value>) -> Response {
    if !require_admin(&s, &headers) { return err_resp(StatusCode::UNAUTHORIZED, "Unauthorized").into_response(); }
    let status = body.get("status").and_then(Value::as_str).unwrap_or("");
    if !matches!(status, "legalized" | "criminalized") { return bad("Invalid status").into_response(); }
    match db_lock(&s.db).execute("UPDATE docket SET status = ?1 WHERE id = ?2", params![status, id]) {
        Ok(_) => Json(json!({ "status": "updated" })).into_response(),
        Err(e) => internal(e).into_response(),
    }
}

async fn delete_docket(State(s): State<AppState>, headers: axum::http::HeaderMap, AxumPath(id): AxumPath<i64>) -> Response {
    if !require_admin(&s, &headers) { return err_resp(StatusCode::UNAUTHORIZED, "Unauthorized").into_response(); }
    match db_lock(&s.db).execute("DELETE FROM docket WHERE id = ?1", [id]) {
        Ok(_) => Json(json!({ "status": "deleted" })).into_response(),
        Err(e) => internal(e).into_response(),
    }
}

async fn list_news(State(s): State<AppState>) -> Response {
    let db = db_lock(&s.db);
    let mut stmt = match db.prepare("SELECT * FROM news ORDER BY created_at DESC") {
        Ok(s) => s, Err(e) => return internal(e).into_response(),
    };
    let cols: Vec<String> = stmt.column_names().iter().map(|c| c.to_string()).collect();
    let rows_iter = stmt.query_map([], |r| row_json(r, &cols));
    match match rows_iter {
        Ok(rows) => rows.collect::<Result<Vec<_>, _>>(),
        Err(e) => return internal(e).into_response(),
    } {
        Ok(v) => Json(json!({ "news": v })).into_response(),
        Err(e) => internal(e).into_response(),
    }
}

async fn add_news(State(s): State<AppState>, headers: axum::http::HeaderMap, Json(body): Json<Value>) -> Response {
    if !require_admin(&s, &headers) { return err_resp(StatusCode::UNAUTHORIZED, "Unauthorized").into_response(); }
    let text = body.get("text").and_then(Value::as_str).unwrap_or("").trim();
    if text.is_empty() { return bad("News text cannot be empty").into_response(); }
    let db = db_lock(&s.db);
    match db.execute("INSERT INTO news (text) VALUES (?1)", [text]) {
        Ok(_) => Json(json!({ "id": db.last_insert_rowid(), "text": text })).into_response(),
        Err(e) => internal(e).into_response(),
    }
}

async fn delete_news(State(s): State<AppState>, headers: axum::http::HeaderMap, AxumPath(id): AxumPath<i64>) -> Response {
    if !require_admin(&s, &headers) { return err_resp(StatusCode::UNAUTHORIZED, "Unauthorized").into_response(); }
    match db_lock(&s.db).execute("DELETE FROM news WHERE id = ?1", [id]) {
        Ok(_) => Json(json!({ "deleted": id })).into_response(),
        Err(e) => internal(e).into_response(),
    }
}

// ---------------------------------------------------------------------------
// Now playing (10 s cache; HTTP via http.rs, HTTPS via curl subprocess)
// ---------------------------------------------------------------------------

async fn fetch_now_playing(cfg: &Config) -> Result<Value, String> {
    let body: String = if let Some(rest) = cfg.now_playing_url.strip_prefix("https://") {
        let out = tokio::process::Command::new("curl").args(["-s", "--max-time", "5", &cfg.now_playing_url])
            .stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::null())
            .output().await.map_err(|e| e.to_string())?;
        if !out.status.success() || out.stdout.is_empty() { return Err("curl failed".into()); }
        let _ = rest;
        String::from_utf8_lossy(&out.stdout).into_owned()
    } else {
        let Some((addr, path)) = http::parse_http_url(&cfg.now_playing_url) else {
            return Err("bad NOW_PLAYING_URL".into());
        };
        let resp: HttpResponse = http::request(&addr, "GET", &path, &[], &[], Some(Duration::from_secs(5))).await
            .map_err(|e| e.to_string())?;
        if !(200..300).contains(&resp.status) { return Err(format!("status {}", resp.status)); }
        let mut bytes = Vec::new();
        let mut body_stream = resp.body;
        while let Some(chunk) = body_stream.next().await {
            bytes.extend_from_slice(&chunk.map_err(|e| e.to_string())?);
        }
        String::from_utf8_lossy(&bytes).into_owned()
    };
    let data: Value = serde_json::from_str(&body).map_err(|e| e.to_string())?;
    match data.get("icestats").and_then(|i| i.get("source")) {
        Some(src) if src.is_object() => Ok(json!({
            "rawTitle": src.get("title").and_then(Value::as_str).unwrap_or("Stream offline"),
            "listeners": src.get("listeners").and_then(Value::as_i64).unwrap_or(0),
        })),
        _ => Ok(json!({ "title": "Stream offline", "artist": "", "listeners": 0 })),
    }
}

async fn now_playing(State(s): State<AppState>) -> Response {
    if let Some((at, payload)) = &*s.np_cache.lock().unwrap() {
        if at.elapsed() < Duration::from_secs(10) { return Json(payload.clone()).into_response(); }
    }
    match fetch_now_playing(&s.cfg).await {
        Ok(payload) => {
            *s.np_cache.lock().unwrap() = Some((Instant::now(), payload.clone()));
            Json(payload).into_response()
        }
        Err(e) => {
            eprintln!("Now-playing fetch failed: {e}");
            Json(json!({ "title": "Error fetching", "artist": "", "listeners": 0 })).into_response()
        }
    }
}

// ---------------------------------------------------------------------------
// Static + middleware + router
// ---------------------------------------------------------------------------

async fn fallback(State(s): State<AppState>, uri: Uri) -> Response {
    let rel = uri.path().trim_start_matches('/');
    let rel = if rel.is_empty() { "index.html" } else { rel };
    if rel.split('/').any(|seg| seg == "..") {
        return err_resp(StatusCode::NOT_FOUND, "Not found").into_response();
    }
    match tokio::fs::read(s.cfg.public_dir.join(rel)).await {
        Ok(bytes) => Response::builder()
            .header(header::CONTENT_TYPE, match Path::new(rel).extension().and_then(|e| e.to_str()) {
                Some("html") => "text/html; charset=utf-8",
                Some("js") => "text/javascript; charset=utf-8",
                Some("css") => "text/css; charset=utf-8",
                Some("json") => "application/json",
                _ => "application/octet-stream",
            })
            .body(Body::from(bytes)).unwrap(),
        Err(_) => err_resp(StatusCode::NOT_FOUND, "Not found").into_response(),
    }
}

async fn security_headers(req: axum::http::Request<Body>, next: Next) -> Response {
    let mut resp = next.run(req).await;
    let h = resp.headers_mut();
    h.insert("X-Content-Type-Options", HeaderValue::from_static("nosniff"));
    h.insert("Referrer-Policy", HeaderValue::from_static("no-referrer"));
    // No X-Frame-Options on purpose: the player is embedded cross-origin.
    h.insert("Content-Security-Policy", HeaderValue::from_static(
        "default-src 'self'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline'; \
         img-src 'self' data: blob:; media-src 'self' blob: https://ssh-club.org; font-src 'self'; \
         connect-src 'self' https://ssh-club.org; base-uri 'self'; form-action 'self'; object-src 'none'"));
    resp
}

fn router(state: AppState) -> Router {
    Router::new()
        .route("/api/admin/login", post(login))
        .route("/api/admin/songs", get(admin_songs))
        .route("/api/admin/songs/{id}", delete(delete_song).patch(patch_song))
        .route("/api/admin/jingles", post(upload_jingle).route_layer(DefaultBodyLimit::max(21 * 1024 * 1024)))
        .route("/api/songs", get(list_songs))
        .route("/api/request", post(request_song))
        .route("/api/upload", post(upload_song).route_layer(DefaultBodyLimit::max(21 * 1024 * 1024)))
        .route("/api/docket", get(list_docket))
        .route("/api/admin/docket", post(add_docket))
        .route("/api/admin/docket/{id}", patch(patch_docket).delete(delete_docket))
        .route("/api/news", get(list_news))
        .route("/api/admin/news", post(add_news))
        .route("/api/admin/news/{id}", delete(delete_news))
        .route("/api/now-playing", get(now_playing))
        .fallback(fallback)
        .layer(axum::middleware::from_fn(security_headers))
        .with_state(state)
}

fn main() {
    // Single-threaded startup first (Config::from_env loads .env via
    // std::env::set_var), then build the Tokio runtime.
    let root = std::env::var("RADIO_ROOT").map(PathBuf::from)
        .unwrap_or_else(|_| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    let cfg = Config::from_env(root);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2).enable_all()
        .build().expect("tokio runtime");
    runtime.block_on(async move { serve(cfg).await });
}

async fn serve(cfg: Config) {
    for d in [&cfg.upload_dir, &cfg.normalized_dir] {
        std::fs::create_dir_all(d).unwrap_or_else(|e| panic!("cannot create {d:?}: {e}"));
    }
    let conn = Connection::open(&cfg.db_path).unwrap_or_else(|e| panic!("cannot open catalog db: {e}"));
    init_db(&conn);
    let state = AppState {
        cfg: cfg.clone(), db: Arc::new(Mutex::new(conn)),
        tokens: Arc::new(Mutex::new(HashMap::new())),
        rate: Arc::new(Mutex::new(HashMap::new())),
        np_cache: Arc::new(Mutex::new(None)),
    };
    // Sweep expired admin tokens hourly.
    {
        let tokens = state.tokens.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(3600)).await;
                tokens.lock().unwrap().retain(|_, exp| *exp > now_ms());
            }
        });
    }
    // Sweep stale staging / normalized leftovers (>1 h) hourly.
    {
        let cfg = cfg.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(3600)).await;
                for dir in [&cfg.upload_dir, &cfg.normalized_dir] {
                    if let Ok(mut rd) = tokio::fs::read_dir(dir).await {
                        while let Ok(Some(e)) = rd.next_entry().await {
                            let stale = e.metadata().await.ok()
                                .and_then(|m| m.modified().ok())
                                .and_then(|t| t.elapsed().ok())
                                .map(|d| d > Duration::from_secs(3600)).unwrap_or(false);
                            if stale { let _ = tokio::fs::remove_file(e.path()).await; }
                        }
                    }
                }
            }
        });
    }
    let listener = tokio::net::TcpListener::bind(cfg.bind_addr).await
        .unwrap_or_else(|e| panic!("cannot bind {}: {e}", cfg.bind_addr));
    eprintln!("DoNotEn.tr radio backend (Rust) on {}", cfg.bind_addr);
    axum::serve(listener, router(state).into_make_service_with_connect_info::<SocketAddr>())
        .await.unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_normalization() {
        assert_eq!(ensure_trailing_slash("/home/ubuntu/radio/music".into()), "/home/ubuntu/radio/music/");
        assert_eq!(ensure_trailing_slash("/home/ubuntu/radio/music/".into()), "/home/ubuntu/radio/music/");
    }

    #[test]
    fn safe_equal_cases() {
        assert!(safe_equal("hunter2", "hunter2"));
        assert!(!safe_equal("hunter2", "hunter3"));
        assert!(!safe_equal("hunter2", "hunter")); // different length
        assert!(!safe_equal("", "x"));
        assert!(safe_equal("", ""));
    }

    #[test]
    fn sanitize_field_strips_metacharacters() {
        assert_eq!(sanitize_field("AC/DC; rm -rf /"), "ACDC rm -rf");
        assert_eq!(sanitize_field("  Björk  "), "Björk");
        assert_eq!(sanitize_field("a=b+c"), "abc");
    }
}
