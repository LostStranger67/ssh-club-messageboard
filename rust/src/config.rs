use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::Duration;

/// Load `.env` (if present, next to the working directory) without overriding
/// real environment variables — same precedence as the old dotenv setup.
pub fn load_dotenv() {
    static ONCE: OnceLock<()> = OnceLock::new();
    ONCE.get_or_init(|| {
        let Ok(text) = std::fs::read_to_string(".env") else { return };
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') { continue; }
            let Some((k, v)) = line.split_once('=') else { continue };
            let k = k.trim().trim_start_matches("export ").trim();
            let v = v.trim().trim_matches(|c| c == '"' || c == '\'');
            if std::env::var_os(k).is_none() {
                std::env::set_var(k, v);
            }
        }
    });
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

pub fn env_int(name: &str, fallback: i64, min: i64, max: i64) -> i64 {
    match env(name).and_then(|v| v.parse::<i64>().ok()) {
        Some(n) if (min..=max).contains(&n) => n,
        Some(_) => { eprintln!("[config] {name} invalid, using {fallback}"); fallback }
        None => fallback,
    }
}

pub fn env_bool(name: &str, fallback: bool) -> bool {
    match env(name).as_deref() {
        Some("1" | "true" | "yes" | "on") => true,
        Some("0" | "false" | "no" | "off") => false,
        _ => fallback,
    }
}

/// Parse a byte quantity: `5GiB`, `500MB`, `512KiB`, `5368709120` (bare = bytes).
pub fn parse_bytes(raw: &str) -> Option<u64> {
    let raw = raw.trim();
    let (num, mult) = if let Some(n) = raw.strip_suffix("GiB").or_else(|| raw.strip_suffix("gib")) {
        (n, 1024u64 * 1024 * 1024)
    } else if let Some(n) = raw.strip_suffix("MiB").or_else(|| raw.strip_suffix("mib")) {
        (n, 1024u64 * 1024)
    } else if let Some(n) = raw.strip_suffix("KiB").or_else(|| raw.strip_suffix("kib")) {
        (n, 1024)
    } else if let Some(n) = raw.strip_suffix("GB").or_else(|| raw.strip_suffix("gb")) {
        (n, 1_000_000_000)
    } else if let Some(n) = raw.strip_suffix("MB").or_else(|| raw.strip_suffix("mb")) {
        (n, 1_000_000)
    } else if let Some(n) = raw.strip_suffix("KB").or_else(|| raw.strip_suffix("kb")) {
        (n, 1_000)
    } else {
        (raw, 1)
    };
    num.trim().parse::<u64>().ok().map(|n| n.saturating_mul(mult))
}

pub fn env_bytes(name: &str, fallback: u64) -> u64 {
    match env(name).and_then(|v| parse_bytes(&v)) {
        Some(n) => n,
        None if env(name).is_some() => { eprintln!("[config] {name} invalid, using {fallback}"); fallback }
        None => fallback,
    }
}

#[derive(Clone, Debug)]
pub struct SecondaryConfig {
    pub base_url: String,        // e.g. http://10.8.0.1:9000/uploads
    pub authority: String,       // host[:port] parsed from base_url (DNS-resolved at request time)
    pub prefix: String,          // path prefix, e.g. "/uploads" or ""
    pub auth_header: Option<String>,
    pub auth_value: Option<String>,
    pub timeout: Duration,
}

impl SecondaryConfig {
    pub fn parse(base_url: &str) -> Option<Self> {
        let rest = base_url.strip_prefix("http://")?;
        let (authority, prefix) = match rest.find('/') {
            Some(i) => (&rest[..i], rest[i..].to_string()),
            None => (rest, String::new()),
        };
        // Keep prefix as given ("" or "/uploads"); trailing slash trimmed.
        let prefix = prefix.trim_end_matches('/').to_string();
        if authority.is_empty() { return None; }
        Some(Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            authority: authority.to_string(),
            prefix,
            auth_header: env("STORAGE_SECONDARY_AUTH_HEADER"),
            auth_value: env("STORAGE_SECONDARY_AUTH_VALUE")
                .or_else(|| env("STORAGE_SECONDARY_BEARER_TOKEN").map(|t| format!("Bearer {t}"))),
            timeout: Duration::from_secs(env_int("STORAGE_SECONDARY_TIMEOUT_SECS", 30, 1, 300) as u64),
        })
    }

    pub fn path_for(&self, key: &str) -> String {
        format!("{}/{key}", self.prefix)
    }

    /// Extra auth header pair, if configured.
    pub fn auth(&self) -> Option<(&str, &str)> {
        match (&self.auth_header, &self.auth_value) {
            (Some(h), Some(v)) => Some((h, v)),
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Config {
    pub bind_addr: SocketAddr,
    pub db_path: PathBuf,
    pub public_dir: PathBuf,
    pub upload_dir: PathBuf,
    pub staging_dir: PathBuf,
    pub quarantine_dir: PathBuf,
    pub salt: String,
    pub thread_limit: i64,
    pub wall_width: i64,
    pub wall_height: i64,
    pub ffmpeg_path: String,
    pub ffprobe_path: String,
    pub radio_addr: String, // authority host[:port] for the radio backend
    pub icecast_url: String,
    pub secondary: Option<SecondaryConfig>,
    /// Primary-cache cap (default 5 GiB): oldest files beyond this are
    /// pushed to the secondary (if configured) and evicted locally.
    pub cache_max_bytes: u64,
    /// Cache secondary misses on the primary (write-through fill).
    pub cache_write_through: bool,
    /// Push fresh uploads to the secondary in the background.
    pub push_on_upload: bool,
    /// Never evict a file modified within this many seconds (don't fight
    /// in-flight uploads / hot files).
    pub cache_min_age_secs: u64,
    /// Only used when no secondary is configured: allow enforce_cap to
    /// delete the only copy of uploads once over the cap (opt-in).
    pub evict_without_secondary: bool,
}

impl Config {
    pub fn from_env(root: &std::path::Path) -> Self {
        load_dotenv();
        let wall_width = env_int("GRAFFITI_WALL_WIDTH", 200, 10, 2000);
        let wall_height = env_int("GRAFFITI_WALL_HEIGHT", 55, 10, 2000);
        let bind_addr: SocketAddr = env("BIND_ADDR")
            .and_then(|v| v.parse().ok())
            .unwrap_or_else(|| format!("127.0.0.1:{}", env_int("PORT", 3000, 1, 65535)).parse().unwrap());
        let radio_addr = env("RADIO_ADDR").unwrap_or_else(|| "127.0.0.1:3456".into());
        let secondary = env("STORAGE_SECONDARY_URL").and_then(|u| SecondaryConfig::parse(&u));
        if let Some(url) = &env("STORAGE_SECONDARY_URL") {
            if secondary.is_none() {
                eprintln!("[config] STORAGE_SECONDARY_URL={url} is not a valid http://host[:port][/prefix]; secondary storage disabled");
            }
        }
        Config {
            bind_addr,
            db_path: PathBuf::from(env("DATABASE_PATH").unwrap_or_else(|| root.join("messageboard.db").to_string_lossy().into_owned())),
            public_dir: root.join("public"),
            upload_dir: root.join("public/uploads"),
            staging_dir: root.join("upload_tmp"),
            quarantine_dir: root.join("deleted-user-content"),
            salt: env("HASH_SALT").unwrap_or_else(|| "ssh-club-tripcode-salt".into()),
            thread_limit: env_int("THREAD_LIMIT", 20, 1, 10_000),
            wall_width,
            wall_height,
            ffmpeg_path: env("FFMPEG_PATH").unwrap_or_else(|| "ffmpeg".into()),
            ffprobe_path: env("FFPROBE_PATH").unwrap_or_else(|| "ffprobe".into()),
            radio_addr,
            icecast_url: env("ICECAST_STREAM_URL").unwrap_or_else(|| "http://127.0.0.1:8000/stream".into()),
            secondary,
            cache_max_bytes: env_bytes("STORAGE_CACHE_MAX_BYTES", 5 * 1024 * 1024 * 1024),
            cache_write_through: env_bool("STORAGE_CACHE_WRITE_THROUGH", true),
            push_on_upload: env_bool("STORAGE_PUSH_ON_UPLOAD", true),
            cache_min_age_secs: env_int("STORAGE_CACHE_MIN_AGE_SECS", 60, 0, 86_400) as u64,
            evict_without_secondary: env_bool("STORAGE_EVICT_WITHOUT_SECONDARY", false),
        }
    }

    pub fn max_pixels(&self) -> usize { (self.wall_width * self.wall_height * 4) as usize }
    pub fn graffiti_body_limit(&self) -> usize {
        std::cmp::max(1, self.max_pixels() * 48).div_ceil(1024 * 1024) * 1024 * 1024
    }
}
