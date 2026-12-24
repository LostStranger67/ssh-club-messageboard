# Rust backend (`messageboard`)

Replacement for the Node `index.js` board backend. Same HTTP API, same
SQLite file (`messageboard.db`), same `public/` tree — the existing
frontend works unchanged. The radio service has its own Rust port in `../radio-rust`
(`messageboard-radio`), reached via the `/radio/api/*` proxy over
loopback.

## Why Rust here

The target is the resource-constrained reverse-proxy host. Measured on a
dev box: ~3.1 MiB release binary, ~6 MiB RSS idle, 2 Tokio worker threads,
one serialized SQLite connection (WAL, 2 MiB page cache, no mmap).
No Node runtime, no libvips/sharp, no bundled ffmpeg binary — thumbnails
shell out to the system `ffmpeg` (argv array, never a shell). MP4/WebM
uploads are inspected with `ffprobe` and rejected unless their codecs are
browser-compatible; the server does not re-encode uploads.

## Build & run

```bash
cd rust && cargo build --release
MESSAGEBOARD_ROOT=/path/to/repo ./target/release/messageboard
```

`FFPROBE_PATH` defaults to `ffprobe` and can override the probe binary.
`MESSAGEBOARD_ROOT` defaults to the working directory; `.env` is loaded
from there (existing environment variables win). `BIND_ADDR` defaults to
`127.0.0.1:$PORT` (3000) — on the proxy host that is exactly what the
reverse proxy needs; set it explicitly if you want the old WireGuard
bind. `DATABASE_PATH` defaults to `$MESSAGEBOARD_ROOT/messageboard.db`
and is opened in place, so a cutover is: stop Node, start Rust.

## Codec validation

MP4 uploads accept H.264 video with AAC or MP3 audio. WebM uploads accept
VP8, VP9, or AV1 video with Vorbis or Opus audio. Audio-only MP4/WebM files
are allowed. A failed or timed-out probe rejects the upload before it is
promoted to public storage. Other accepted image/audio formats keep their
existing behavior.

## Tiered upload storage

Uploads live in `public/uploads/` (primary, local). The primary is a
capped LRU cache — most recent files only, default **5 GiB** — backed by
an optional **secondary file store** on the main machine.

| Env | Default | Meaning |
|---|---|---|
| `STORAGE_SECONDARY_URL` | unset (local only) | `http://host[:port][/prefix]` of any plain HTTP file server that serves files by path |
| `STORAGE_CACHE_MAX_BYTES` | `5GiB` | Primary cap (`5GiB`, `500MB`, or bare bytes) |
| `STORAGE_CACHE_WRITE_THROUGH` | `true` | Cache secondary misses into the primary while streaming them |
| `STORAGE_PUSH_ON_UPLOAD` | `true` | Push fresh uploads to the secondary in the background |
| `STORAGE_CACHE_MIN_AGE_SECS` | `60` | Never evict files younger than this |
| `STORAGE_EVICT_WITHOUT_SECONDARY` | `false` | With no secondary configured, eviction deletes the only copy — opt in explicitly if you want that |
| `STORAGE_SECONDARY_TIMEOUT_SECS` | `30` | Secondary request timeout |
| `STORAGE_SECONDARY_AUTH_HEADER` / `_VALUE` | unset | e.g. `Authorization` / `Bearer …` (or `STORAGE_SECONDARY_BEARER_TOKEN`) |

Behaviour:

- **Hit** → stream from the primary, refresh its mtime (LRU touch).
- **Miss** → fetch from the secondary, stream to the client (Range
  forwarded), and tee the bytes into a unique `.fill-*` temp file that is
  promoted into the primary only on verified EOF (byte count matches
  `Content-Length`); aborts and disconnects delete the temp file.
- **Eviction** (primary over cap) → oldest files are pushed to the
  secondary first; only a successful push allows the local delete, so
  eviction never loses data. With no secondary configured, eviction is
  disabled unless `STORAGE_EVICT_WITHOUT_SECONDARY=true`.
- **Uploads** → land in the primary immediately, pushed to the secondary
  in the background; startup backfills any primary file the secondary
  doesn't have yet (HEAD probe, then PUT).
- **Quarantine** (deleted posts) → local move + best-effort secondary
  DELETE (servers without DELETE support are fine).

The secondary only needs HTTP GET/HEAD (reads); PUT/DELETE are used when
available. nginx, Caddy, `python3 -m http.server` (reads only), or any
static file server works. To add a non-HTTP backend (S3, SMB, …),
implement its GET/HEAD/PUT/DELETE behind `TieredStore` in
`src/storage.rs` — handlers only ever call `storage.serve()` /
`push_to_secondary()` / `delete_from_secondary()`.

Notes / limits: secondary is HTTP only (put it on the WireGuard/VPN
network, as the old backend was); request bodies to the radio proxy are
buffered up to 32 MiB (radio uploads cap at 20 MiB); uploads are capped
at 20 MiB, as before.

## Deployment

See `messageboard.service` (template) — copy to `/etc/systemd/system/`,
adjust `WorkingDirectory`/`ExecStart`, `systemctl daemon-reload &&
systemctl enable --now messageboard`. The radio unit is unchanged.
