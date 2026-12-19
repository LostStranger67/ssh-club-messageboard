# Rust radio backend (`messageboard-radio`)

Replacement for `../radio/server.js`. Same HTTP API, same `catalog.db`
(opened in place), same `radio/public/` pages. The board backend
(`../rust`) proxies `/radio/api/*` to it on loopback, unchanged.

## Build & run

```bash
cd radio-rust && cargo build --release
RADIO_ROOT=/path/to/radio ./target/release/messageboard-radio
```

`RADIO_ROOT` defaults to the working directory (the `radio/` directory in
production, where `.env`, `catalog.db`, `uploads/`, `normalized/` and
`public/` live). `.env` is loaded with dotenv `override: true` semantics,
as before. Required, fail-closed: `ADMIN_PASSWORD`, `ORACLE_VPN_IP`.
Binds `127.0.0.1:$PORT` (3456) unless `BIND_ADDR` is set.

## Behaviour preserved from Node

- Admin session tokens (in-memory, 7 days, hourly sweep), constant-time
  password check, loopback-only `X-Forwarded-For` trust, per-IP rate
  limits (request 10/min, upload 3/min, login 5/15 min).
- Songs catalogue + search, docket, news (public + admin CRUD).
- Song requests: telnet `user_requests.push` to `ORACLE_VPN_IP:1234`
  (configurable), request-count bump.
- Uploads: ffprobe validation (audio stream, 5–600 s), ffmpeg
  normalization to 128 kbps/44.1 kHz/stereo MP3 with ID3 metadata,
  `scp` to the Oracle music dir, then the catalogue insert.
  Artist/title sanitization and the license registry are unchanged.
- Admin jingle uploads and song metadata edits (remote ID3 sync via
  `ssh` + `ffmpeg`, fire-and-forget).
- **No shell anywhere**: every external command is an argv array;
  values embedded in remote ssh commands are POSIX single-quoted.

## Differences

- `NOW_PLAYING_URL` (default `http://127.0.0.1:8000/status-json.xsl`):
  radio now runs next to Icecast, so the local status endpoint replaces
  the old public HTTPS fetch. An `https://` URL still works via the
  `curl` subprocess (no TLS stack linked); a plain `http://` URL goes
  through the built-in client. Still cached for 10 s.
- `SSH_HOST` (default `oracle-proxy`), `ORACLE_TELNET_PORT` (1234),
  `ORACLE_MUSIC_PATH` / `ORACLE_JINGLES_PATH`, `FFMPEG_PATH` /
  `FFPROBE_PATH`, `CATALOG_PATH` are configurable.
- `/api/songs` title fallback now actually uses the filename (the Node
  query never selected it, so missing titles fell back to "Untitled").
- ~3.0 MiB binary, ~10 MiB RSS idle, 2 worker threads, single
  serialized SQLite connection (WAL, 2 MiB page cache).

## Deployment

See `messageboard-radio.service` (template) — same layout as the old
unit, just `ExecStart` pointing at the Rust binary, working directory
still the `radio/` tree.
