# SSH Club Message Board
an underground messageboard for those who want to hang out

A lightweight anonymous imageboard-like system built with SQLite. The
board backend is Rust (`rust/`) and the radio backend is Rust too
(`radio-rust/`); the Node originals remain as fallbacks.

## Features
- Threaded discussions
- Media upload (images, video, audio)
- Tripcode-style identity
- Real-time updates via Server-Sent Events
- Graffiti wall (300x150 shared ASCII canvas with decay + blink)
- DoNotEn.tr radio backend (requests, uploads, license registry)

## Setup
```bash
cd rust && cargo build --release
cp .env.example .env   # set HASH_SALT
./rust/target/release/messageboard   # tables are created automatically on first run
```

Uploads use tiered storage: the most recent `STORAGE_CACHE_MAX_BYTES`
(default 5 GiB) stay in `public/uploads/` on this host; older files are
pushed to a secondary HTTP file server (`STORAGE_SECONDARY_URL`) and
fetched back on demand. See `rust/README.md`.

The radio backend runs as its own service (`cd radio-rust`, build and
run `messageboard-radio` with `RADIO_ROOT` pointing at `radio/` — it
refuses to start without `ADMIN_PASSWORD`). Deployment files
(systemd units, nginx config) are machine configuration and deliberately
not part of this repo; a Rust-backend template lives in
`rust/messageboard.service` and
`radio-rust/messageboard-radio.service`.

## Admin tools
- `node helper_scripts/admin_delete.js post|thread|tripcode <id>`
- `python3 helper_scripts/messageboard_tool.py --help`
