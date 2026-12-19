//! Replacement for the Liquidsoap source on oracle-proxy.
//!
//! What it does (everything the current radio.liq does, nothing more):
//!   * watches MUSIC_DIR / JINGLES_DIR, rescanning every few seconds
//!   * plays music in sorted order, one jingle every 6th track (5:1)
//!   * takes priority requests over a telnet server (`user_requests.push
//!     <path>`, replies with a line ending in END — same protocol the
//!     Rust radio backend already speaks)
//!   * reads ID3 artist/title via ffprobe (fallback "Unknown")
//!   * re-encodes each track to MP3 192k/stereo with ffmpeg and pushes it
//!     as a raw audio HTTP source to Icecast (metadata goes via the
//!     Icecast admin API, not inline ICY blocks)
//!
//! Icecast stays as the distributor (nginx /stream + /status-json.xsl are
//! untouched). Memory: this binary + one ffmpeg child (~5–25 MiB total)
//! vs. ~270 MiB for Liquidsoap.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

#[derive(Clone, Debug)]
struct Config {
    music_dir: PathBuf,
    jingles_dir: PathBuf,
    icecast: SocketAddr,
    icecast_mount: String,
    icecast_password: String,
    /// Icecast admin credentials for the /admin/metadata API — this is
    /// how the stream title is published (Liquidsoap did it this way;
    /// ICY blocks alone do not update status-json).
    icecast_admin_user: String,
    icecast_admin_password: Option<String>,
    telnet_bind: SocketAddr,
    ffmpeg: String,
    ffprobe: String,
    bitrate: String, // "192k"
    sample_rate: u32, // parsed once, e.g. 44100
    reload_secs: u64,
}

impl Config {
    fn from_env() -> Self {
        Config {
            music_dir: PathBuf::from(env("MUSIC_DIR").unwrap_or_else(|| "/home/ubuntu/radio/music".into())),
            jingles_dir: PathBuf::from(env("JINGLES_DIR").unwrap_or_else(|| "/home/ubuntu/radio/jingles".into())),
            icecast: env("ICECAST_ADDR").and_then(|v| v.parse().ok())
                .unwrap_or_else(|| "127.0.0.1:8000".parse().unwrap()),
            icecast_mount: env("ICECAST_MOUNT").unwrap_or_else(|| "/stream.mp3".into()),
            icecast_admin_user: env("ICECAST_ADMIN_USER").unwrap_or_else(|| "admin".into()),
            icecast_admin_password: env("ICECAST_ADMIN_PASSWORD"),
            icecast_password: env("ICECAST_SOURCE_PASSWORD").unwrap_or_else(|| {
                eprintln!("FATAL: ICECAST_SOURCE_PASSWORD is not set (see radio.liq / icecast.xml).");
                std::process::exit(1);
            }),
            telnet_bind: env("TELNET_BIND_ADDR").and_then(|v| v.parse().ok())
                .unwrap_or_else(|| "10.8.0.1:1234".parse().unwrap()),
            ffmpeg: env("FFMPEG_PATH").unwrap_or_else(|| "ffmpeg".into()),
            ffprobe: env("FFPROBE_PATH").unwrap_or_else(|| "ffprobe".into()),
            bitrate: env("STREAM_BITRATE").unwrap_or_else(|| "192k".into()),
            sample_rate: env("STREAM_SAMPLE_RATE").and_then(|v| v.parse().ok())
                .filter(|v| *v > 0).unwrap_or(44_100),
            reload_secs: env("PLAYLIST_RELOAD_SECS").and_then(|v| v.parse().ok()).unwrap_or(5),
        }
    }
}

// ---------------------------------------------------------------------------
// Playlist: sorted file lists, rescanned on a timer (reload_mode="watch")
// ---------------------------------------------------------------------------

fn scan_dir(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = match std::fs::read_dir(dir) {
        Ok(rd) => rd.filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.is_file() && matches!(p.extension().and_then(|x| x.to_str()),
                Some("mp3" | "ogg" | "wav" | "flac" | "opus" | "m4a" | "aac" | "aiff")))
            .collect(),
        Err(_) => Vec::new(),
    };
    files.sort();
    files
}

struct Playlist {
    music: Vec<PathBuf>,
    jingles: Vec<PathBuf>,
    music_idx: usize,
    jingle_idx: usize,
    since_jingle: u32,
}

impl Playlist {
    fn new() -> Self {
        Self { music: Vec::new(), jingles: Vec::new(), music_idx: 0, jingle_idx: 0, since_jingle: 0 }
    }
    fn reload(&mut self, cfg: &Config) {
        self.music = scan_dir(&cfg.music_dir);
        self.jingles = scan_dir(&cfg.jingles_dir);
        // Clamp cursors after a rescan so a deleted current file doesn't stick.
        if self.music_idx >= self.music.len() { self.music_idx = 0; }
        if self.jingle_idx >= self.jingles.len() { self.jingle_idx = 0; }
    }
    /// Next track from the rotation: every 6th pick is a jingle (when any
    /// exist), everything else is music. Mirrors rotate(weights=[5,1]).
    fn next(&mut self) -> Option<PathBuf> {
        if self.music.is_empty() && self.jingles.is_empty() { return None; }
        self.since_jingle += 1;
        if self.since_jingle >= 6 && !self.jingles.is_empty() {
            self.since_jingle = 0;
            let f = self.jingles[self.jingle_idx % self.jingles.len()].clone();
            self.jingle_idx += 1;
            return Some(f);
        }
        if self.music.is_empty() {
            let f = self.jingles[self.jingle_idx % self.jingles.len()].clone();
            self.jingle_idx += 1;
            return Some(f);
        }
        let f = self.music[self.music_idx % self.music.len()].clone();
        self.music_idx += 1;
        Some(f)
    }
}

// ---------------------------------------------------------------------------
// Metadata via ffprobe
// ---------------------------------------------------------------------------

async fn probe_metadata(cfg: &Config, path: &Path) -> (String, String) {
    let out = tokio::process::Command::new(&cfg.ffprobe)
        .args(["-v", "quiet", "-print_format", "json", "-show_format"])
        .arg(path)
        .stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::null())
        .output().await;
    let Ok(out) = out else { return ("Unknown".into(), "Unknown".into()) };
    let Ok(meta) = serde_json::from_slice::<serde_json::Value>(&out.stdout) else {
        return ("Unknown".into(), "Unknown".into());
    };
    let tags = meta.get("format").and_then(|f| f.get("tags"));
    let get = |k: &str| tags.and_then(|t| t.get(k).or_else(|| t.get(k.to_uppercase())))
        .and_then(|v| v.as_str()).unwrap_or("").to_string();
    let (artist, title) = (get("artist"), get("title"));
    if artist.is_empty() || title.is_empty() {
        eprintln!("[source] missing metadata for {} (artist={artist:?} title={title:?})", path.display());
        ("Unknown".into(), "Unknown".into())
    } else {
        (artist, title)
    }
}

// ---------------------------------------------------------------------------
// Telnet request queue (liquidsoap `user_requests` protocol)
// ---------------------------------------------------------------------------

struct Queue {
    pending: VecDeque<PathBuf>,
}

async fn serve_telnet(cfg: &Config, queue: Arc<Mutex<Queue>>) {
    let listener = match TcpListener::bind(cfg.telnet_bind).await {
        Ok(l) => l,
        Err(e) => { eprintln!("FATAL: telnet bind {} failed: {e}", cfg.telnet_bind); std::process::exit(1); }
    };
    eprintln!("[source] telnet request queue on {}", cfg.telnet_bind);
    loop {
        let (mut stream, _) = match listener.accept().await { Ok(v) => v, Err(_) => continue };
        let cfg = cfg.clone();
        let queue = queue.clone();
        tokio::spawn(async move {
            let mut buf = String::new();
            let mut chunk = [0u8; 1024];
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            while !buf.contains('\n') && buf.len() <= 4096 {
                match tokio::time::timeout_at(deadline, stream.read(&mut chunk)).await {
                    Ok(Ok(0)) => break,
                    Ok(Ok(n)) => buf.push_str(&String::from_utf8_lossy(&chunk[..n])),
                    _ => break,
                }
            }
            if buf.len() > 4096 { return; }
            let reply = match handle_request(&cfg, &queue, buf.trim()).await {
                Ok(()) => "queued\nEND\n".to_string(),
                Err(msg) => format!("{msg}\nEND\n"),
            };
            let _ = stream.write_all(reply.as_bytes()).await;
        });
    }
}

async fn handle_request(cfg: &Config, queue: &Arc<Mutex<Queue>>, line: &str) -> Result<(), String> {
    let Some(path_str) = line.strip_prefix("user_requests.push ") else {
        return Err("unknown command".into());
    };
    let path = PathBuf::from(path_str.trim());
    // Only queue files under the music dir — the radio backend always
    // sends ORACLE_MUSIC_PATH + filename. (Liquidsoap would play anything;
    // this is a deliberate tightening, the backend is the only caller.)
    let canonical = tokio::fs::canonicalize(&path).await.map_err(|_| "not found".to_string())?;
    let music_root = tokio::fs::canonicalize(&cfg.music_dir).await.unwrap_or_else(|_| cfg.music_dir.clone());
    if !canonical.starts_with(&music_root) || !canonical.is_file() {
        return Err("invalid path".into());
    }
    let mut q = queue.lock().unwrap();
    if q.pending.len() >= 100 { return Err("queue full".into()); }
    q.pending.push_back(canonical);
    Ok(())
}

// ---------------------------------------------------------------------------
// Icecast source push (raw audio only — no ICY metadata blocks here).
// Icecast expects a raw audio stream from its source and injects metadata
// itself for listeners that request it; blocks pushed by the source leak
// into plain browser requests as junk bytes that strict demuxers (Chrome)
// refuse to play. Titles are published via the admin API instead.
// ---------------------------------------------------------------------------

/// Length of the MP3 frame starting at `buf[0..2]` (sync), or None if this
/// is not a MPEG-1 Layer III frame. ffmpeg output is always that.
fn frame_len(buf: &[u8]) -> Option<usize> {
    if buf.len() < 4 || buf[0] != 0xFF || buf[1] & 0xE0 != 0xE0 { return None; }
    let version = (buf[1] >> 3) & 0x3; // 3 = MPEG1
    let layer = (buf[1] >> 1) & 0x3;   // 1 = Layer III
    if version != 3 || layer != 1 { return None; }
    let bitrate_idx = (buf[2] >> 4) & 0xF;
    let rate_idx = (buf[2] >> 2) & 0x3;
    // Index 0 (free) and 15 (bad) are reserved; valid indices are 1..=14.
    if !(1..=14).contains(&bitrate_idx) || !(0..=2).contains(&rate_idx) { return None; }
    let bitrate = [32_000, 40_000, 48_000, 56_000, 64_000, 80_000, 96_000, 112_000,
                   128_000, 160_000, 192_000, 224_000, 256_000, 320_000][(bitrate_idx - 1) as usize];
    let rate = [44_100, 48_000, 32_000][rate_idx as usize];
    let padding = ((buf[2] >> 1) & 1) as usize;
    Some(144 * bitrate as usize / rate + padding)
}

fn percent_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Publish the current track title via Icecast's admin metadata API.
/// (This is what Liquidsoap's output.icecast did; ICY metadata blocks
/// alone do not update status-json.xsl.) Best effort: failures are
/// logged, the stream keeps playing.
async fn publish_title(cfg: &Config, title: &str) {
    let Some(password) = &cfg.icecast_admin_password else {
        eprintln!("[source] ICECAST_ADMIN_PASSWORD unset; skipping admin metadata publish");
        return;
    };
    // Icecast 2.4.4 admin API: mode=updinfo, song=<title> (the old
    // mode=upd&send=1&data= form is rejected with "No such action").
    let path = format!("/admin/metadata?mount={}&mode=updinfo&song={}",
        percent_encode(&cfg.icecast_mount), percent_encode(title));
    let mut stream = match tokio::time::timeout(Duration::from_secs(5), TcpStream::connect(cfg.icecast)).await {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => { eprintln!("[source] admin metadata connect failed: {e}"); return; }
        Err(_) => { eprintln!("[source] admin metadata connect timed out"); return; }
    };
    let head = format!("GET {path} HTTP/1.0\r\nHost: {}\r\nAuthorization: Basic {}\r\nConnection: close\r\n\r\n",
        cfg.icecast, basic_auth(&format!("{}:{password}", cfg.icecast_admin_user)));
    match tokio::time::timeout(Duration::from_secs(5), stream.write_all(head.as_bytes())).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => { eprintln!("[source] admin metadata write failed: {e}"); return; }
        Err(_) => { eprintln!("[source] admin metadata write timed out"); return; }
    }
    let _ = stream.shutdown().await;
    // Read the first response line to confirm Icecast accepted the update
    // (a wrong admin password is otherwise silently swallowed).
    let mut line = Vec::new();
    let mut buf = [0u8; 256];
    loop {
        match tokio::time::timeout(Duration::from_secs(5), stream.read(&mut buf)).await {
            Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
            Ok(Ok(n)) => {
                line.extend_from_slice(&buf[..n]);
                if line.contains(&b'\n') { break; }
                if line.len() > 1024 { break; }
            }
        }
    }
    let first = String::from_utf8_lossy(&line);
    if !first.contains(" 200") {
        eprintln!("[source] admin metadata publish rejected: {}", first.lines().next().unwrap_or("(no reply)"));
    }
}

async fn connect_icecast(cfg: &Config) -> Result<TcpStream, String> {
    let mut stream = TcpStream::connect(cfg.icecast).await.map_err(|e| e.to_string())?;
    let head = format!(
        "PUT {} HTTP/1.0\r\n\
         Host: {}\r\n\
         Authorization: Basic {}\r\n\
         Content-Type: audio/mpeg\r\n\
         icy-name: SSH-CLUB Radio\r\n\
         icy-genre: Various\r\n\
         icy-description: Example Liquidsoap + Icecast stream\r\n\
         icy-pub: 0\r\n\
         Connection: close\r\n\r\n",
        cfg.icecast_mount, cfg.icecast,
        basic_auth(&format!("source:{}", cfg.icecast_password)));
    stream.write_all(head.as_bytes()).await.map_err(|e| e.to_string())?;
    // Read the HTTP response head; icecast replies 200 OK before audio.
    let mut resp = [0u8; 512];
    let mut got = 0usize;
    while got < resp.len() {
        let n = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut resp[got..]))
            .await.map_err(|_| "icecast connect timeout".to_string())?
            .map_err(|e| e.to_string())?;
        if n == 0 { break; }
        got += n;
        if String::from_utf8_lossy(&resp[..got]).contains("\r\n\r\n") { break; }
    }
    let head_str = String::from_utf8_lossy(&resp[..got]);
    if !head_str.starts_with("HTTP/1.0 200") && !head_str.starts_with("HTTP/1.1 200") {
        return Err(format!("icecast rejected source: {}", head_str.lines().next().unwrap_or("")));
    }
    Ok(stream)
}

fn basic_auth(credentials: &str) -> String {
    // Base64 of "user:password".
    let input = credentials.to_string();
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in input.as_bytes().chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        out.push(ALPHABET[(b[0] >> 2) as usize] as char);
        out.push(ALPHABET[(((b[0] & 3) << 4) | (b[1] >> 4)) as usize] as char);
        out.push(if chunk.len() > 1 { ALPHABET[(((b[1] & 0xF) << 2) | (b[2] >> 6)) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { ALPHABET[(b[2] & 0x3F) as usize] as char } else { '=' });
    }
    out
}

/// Stream one track's ffmpeg stdout into the icecast connection, writing
/// raw audio only. Frames are paced to realtime (1152 samples per
/// MPEG-1 Layer III frame) so the source never runs ahead of the
/// broadcast into Icecast's queue.
/// Position `carry` at the start of the first complete MPEG-1 Layer III
/// frame, discarding any non-frame prefix (ID3v2 tags, cover art, false
/// syncs such as JPEG `FF E0`). Returns the frame length once `carry`
/// starts with a valid frame header, or `None` if more bytes are needed.
/// Always makes forward progress: a false sync at offset 0 is skipped by
/// searching for the next candidate starting at index 1.
fn resync(carry: &mut Vec<u8>) -> Option<usize> {
    loop {
        if carry.len() < 4 { return None; }
        if let Some(len) = frame_len(carry) { return Some(len); }
        match carry[1..].windows(2).position(|w| w[0] == 0xFF && w[1] & 0xE0 == 0xE0) {
            Some(rel) => { carry.drain(..(rel + 1)); }
            None => {
                // No candidate: keep only the last byte (it may be the
                // first half of a sync split across chunk boundaries).
                let keep = carry.len().saturating_sub(1);
                carry.drain(..keep);
                return None;
            }
        }
    }
}

async fn play_track(cfg: &Config, stream: &mut TcpStream, path: &Path, _title: &str) -> Result<(), String> {
    let mut child = tokio::process::Command::new(&cfg.ffmpeg)
        .args(["-y", "-i", &path.to_string_lossy(), "-vn", "-map_metadata", "-1",
               "-id3v2_version", "0", "-write_xing", "0", "-f", "mp3",
               "-b:a", &cfg.bitrate, "-ar", &cfg.sample_rate.to_string(), "-ac", "2", "-threads", "1", "-"])
        .kill_on_drop(true)
        .stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::null())
        .spawn().map_err(|e| e.to_string())?;
    let mut out = child.stdout.take().ok_or("no ffmpeg stdout")?;
    let mut carry: Vec<u8> = Vec::new();
    let mut played_samples: u64 = 0;
    let mut started: Option<tokio::time::Instant> = None;
    let mut chunk = [0u8; 16384];
    loop {
        let n = out.read(&mut chunk).await.map_err(|e| e.to_string())?;
        if n == 0 { break; }
        carry.extend_from_slice(&chunk[..n]);
        while let Some(len) = resync(&mut carry) {
            if carry.len() < len { break; }
            stream.write_all(&carry[..len]).await.map_err(|e| e.to_string())?;
            carry.drain(..len);
            // Pace: MPEG-1 Layer III frames carry 1152 samples.
            played_samples += 1152;
            let start = *started.get_or_insert_with(tokio::time::Instant::now);
            let target = Duration::from_secs_f64(played_samples as f64 / cfg.sample_rate as f64);
            if let Some(delay) = target.checked_sub(start.elapsed()) {
                if delay > Duration::from_millis(2) { tokio::time::sleep(delay).await; }
            }
        }
        stream.flush().await.map_err(|e| e.to_string())?;
    }
    let status = child.wait().await.map_err(|e| e.to_string())?;
    if !status.success() { return Err(format!("ffmpeg exited {status} for {}", path.display())); }
    // Leftover `carry` is non-frame garbage (or a partial frame): drop it
    // rather than dumping unpaced bytes into the stream.
    Ok(())
}

fn main() {
    let cfg = Config::from_env();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2).enable_all()
        .build().expect("tokio runtime");
    runtime.block_on(async move { run(cfg).await });
}

async fn run(cfg: Config) {
    eprintln!("[source] music={} jingles={} icecast={}{} bitrate={}", 
        cfg.music_dir.display(), cfg.jingles_dir.display(), cfg.icecast, cfg.icecast_mount, cfg.bitrate);
    let queue = Arc::new(Mutex::new(Queue { pending: VecDeque::new() }));
    {
        let cfg = cfg.clone();
        let queue = queue.clone();
        tokio::spawn(async move { serve_telnet(&cfg, queue).await });
    }
    let mut playlist = Playlist::new();
    playlist.reload(&cfg);
    let mut last_reload = tokio::time::Instant::now();
    let mut icecast: Option<TcpStream> = None;
    let mut retry_track: Option<PathBuf> = None;
    loop {
        if last_reload.elapsed() >= Duration::from_secs(cfg.reload_secs) {
            playlist.reload(&cfg);
            last_reload = tokio::time::Instant::now();
        }
        // A track whose connect failed is retried verbatim — no cursor
        // rewinding, no dropped queue entries.
        let next = retry_track.take()
            .or_else(|| queue.lock().unwrap().pending.pop_front())
            .or_else(|| playlist.next());
        let Some(path) = next else {
            eprintln!("[source] no playable files; waiting");
            tokio::time::sleep(Duration::from_secs(cfg.reload_secs)).await;
            continue;
        };
        if icecast.is_none() {
            match connect_icecast(&cfg).await {
                Ok(s) => icecast = Some(s),
                Err(e) => {
                    eprintln!("[source] icecast connect failed: {e}; retrying {path:?} in 5s");
                    retry_track = Some(path);
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    continue;
                }
            }
        }
        let (artist, title) = probe_metadata(&cfg, &path).await;
        let full_title = format!("{artist} - {title}");
        publish_title(&cfg, &full_title).await;
        eprintln!("[source] playing {path:?} ({full_title})");
        let stream = icecast.as_mut().unwrap();
        if let Err(e) = play_track(&cfg, stream, &path, &full_title).await {
            eprintln!("[source] track failed: {e}");
            // Drop the connection; the next track reconnects.
            icecast = None;
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 417-byte MPEG-1 Layer III frame at 128 kbps / 44.1 kHz.
    fn valid_frame() -> Vec<u8> {
        let mut f = vec![0xFF, 0xFB, 0x90, 0x00];
        f.resize(417, 0x00);
        f
    }

    #[test]
    fn resync_skips_id3_and_jpeg_false_sync() {
        let mut carry = Vec::new();
        carry.extend_from_slice(b"ID3\x04\x00\x00\x00\x00\x00\x10"); // ID3 header
        carry.extend_from_slice(&[0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10]); // JPEG SOI + APP0 (FF E0 false sync)
        carry.extend_from_slice(&valid_frame());
        let len = resync(&mut carry).expect("should find the real frame");
        assert_eq!(len, 417);
        assert_eq!(carry, valid_frame());
    }

    #[test]
    fn resync_false_sync_at_offset_zero_makes_progress() {
        // FF E0 at 0 is a false sync (JPEG APP0); resync must skip it, not stall.
        let mut carry = vec![0xFF, 0xE0, 0x00, 0x10, 0x41, 0x42];
        carry.extend_from_slice(&valid_frame());
        assert_eq!(resync(&mut carry), Some(417));
        assert_eq!(carry, valid_frame());
    }

    #[test]
    fn resync_keeps_last_byte_when_no_candidate() {
        let mut carry = vec![0x41, 0x42, 0x43, 0xFF];
        assert_eq!(resync(&mut carry), None);
        assert_eq!(carry, vec![0xFF]); // possible half-sync preserved
    }

    #[test]
    fn frame_len_cases() {
        assert_eq!(frame_len(&[0xFF, 0xFB, 0x90, 0x00]), Some(417));
        assert_eq!(frame_len(&[0xFF, 0xE0, 0x00, 0x10]), None); // JPEG, not MPEG
        assert_eq!(frame_len(&[0xFF, 0xFB]), None); // too short
        assert_eq!(frame_len(&[0xFF, 0xF3, 0x90, 0x00]), None); // MPEG2, not MPEG1
    }
}
