# Migration plan: home Node → oracle-proxy Rust

Scouted 2026-12-19 via `ssh oracle-proxy` (read-only, plus a throwaway
test instance in `/tmp` on the remote — removed afterwards). No code was
compiled on the remote; both binaries were built here and shipped with
`scp`, and the board binary was verified to start on the remote.

## Scout findings

### Remote (oracle-proxy, `10.8.0.1`)

| | |
|---|---|
| Host | Oracle Cloud, Ubuntu 24.04, x86_64, **2 vCPU, 954 MiB RAM, 0 swap**, 45 GB disk (32 GB free) |
| Running | nginx 1.24 (2 workers, ~31 MiB), **liquidsoap ~262 MiB RSS** (→ replaced by `radio-source/`, ~3 MiB, see below), icecast2 ~4 MiB, systemd-resolved, Oracle cloud agent |
| No | node, cargo, rustc — shipping prebuilt binaries is the only option |
| WG | `wg0 = 10.8.0.1/24`; peers include home `10.8.0.2` (handshake seconds ago) |
| Radio files | `~/radio/music` (4.9 GB, 619 catalogued songs), `~/radio/jingles`, `~/radio/deleted` |
| Telnet | liquidsoap listens on `10.8.0.1:1234` (`user_requests` queue) |
| Icecast | `127.0.0.1:8000` — `/stream.mp3` and `/status-json.xsl` are already local |
| SSH | **no `oracle-proxy` alias** in `~/.ssh/config` (see "Local mode" below) |
| Current traffic | everything except `/stream` + `/status-json.xsl` proxies to `10.8.0.2:3000` (`/git/` → `10.8.0.2/git/`, `/meet/` → `10.8.0.2:4000`, `anime-club.tr` → `10.8.0.2:3100`, `chat.*` → `10.8.0.8:3000`) |

### Home (this machine, `home-machine`, `10.8.0.2`)

| | |
|---|---|
| Host | Debian 13, x86_64, 4 vCPU, 23 GiB RAM, 225 GB disk (142 GB free) |
| Running | Node board on `10.8.0.2:3000`, Node radio on `127.0.0.1:3456` |
| Data | `messageboard.db` 3.4 MB (52 threads, ~6.5k messages), `public/uploads` **1.1 GB** (well under the 5 GB cap — full copy at cutover), `radio/catalog.db` 228 KB |
| Secondary | no nginx; `python3` available → `secondary/secondary_server.py` (stdlib, PUT/GET/HEAD/DELETE, Range, optional bearer token, WG-bind only) |

### Binary compatibility

Home glibc 2.41 vs remote 2.39, but the release binary runs on the
remote as-is (verified live). Re-verify after each rebuild with the
smoke test in step 1 below; if a future build ever fails, switch to a
musl static build (`x86_64-unknown-linux-musl` + `zig cc`) — the code
needs no libc-specific features.

## Target topology

```
internet ── Cloudflare ──▶ nginx (oracle-proxy :443)
                              ├─ / , /api/updates, /radio/api/ ──▶ 127.0.0.1:3000   (Rust board, NEW)
                              │                                      └─ proxies /radio/api → 127.0.0.1:3456 (Rust radio, NEW)
                              ├─ /stream ──────────▶ 127.0.0.1:8000/stream.mp3     (Icecast, unchanged)
                              ├─ /status-json.xsl ─▶ 127.0.0.1:8000                (unchanged)
                              └─ /git/, /meet/ ────▶ 10.8.0.2                      (unchanged)
Rust board primary cache: /opt/ssh-club-messageboard/public/uploads (cap 5 GiB)
Rust board secondary:     http://10.8.0.2:9000/uploads  (this machine, secondary_server.py)
Rust radio:               ~/radio tree on the remote (music/jingles/deleted, catalog.db)
                          SSH_HOST=local, ORACLE_VPN_IP=10.8.0.1 (telnet to itself),
                          NOW_PLAYING_URL=http://127.0.0.1:8000/status-json.xsl
```

## Capacity estimate (measured, not guessed)

Load-tested the shipped board binary on the remote against a copy of the
production DB + `public/`:

| Test | Result |
|---|---|
| Static `GET /index.html`, 20 workers × 200 | 200/200, ~124 req/s |
| `GET /api/threads`, 20 × 200 | 200/200, ~142 req/s |
| `GET /api/graffiti`, 20 × 100 | 100/100, ~129 req/s |
| `POST /api/graffiti`, 10 × 50 | 50/50, ~260 req/s |
| 50 simultaneous SSE `/api/updates` streams | all open, RSS 8.4 MiB total |

These rates are Python-client-bound, so the server ceiling is higher;
the real constraints are elsewhere:

- **Memory is the binding limit, and liquidsoap dominated it.** With
  `radio-source/` replacing liquidsoap (~3 MiB + one ffmpeg child),
  budget: source ~15 MiB + nginx 31 MiB + board ~8 MiB + radio ~10 MiB +
  system ~250 MiB ≈ **315 MiB of 954 MiB**, leaving ~640 MiB headroom.
  Both Rust services together idle at ~15 MiB vs. ~120 MiB for the two
  Node processes — the Rust rewrite buys ~100 MiB, i.e. roughly a third
  of the remaining headroom. SSE streams cost well under 1 MiB each
  (50 streams ≈ +2 MiB over idle).
- **Hard cap: nginx `worker_connections 768`** across 2 workers —
  that bounds total concurrent connections (SSE + HTTP + `/stream`
  relay), not just board traffic. Board also caps SSE at 20/IP.
- **CPU**: 2 vCPUs shared with the radio source's single ffmpeg encode
  thread. API/static/graffiti are trivial; the only other heavy path is
  ffmpeg thumbnails on upload (1 core, seconds per file) — fine for
  occasional posts, not for an upload storm.

**Verdict: comfortably 200–500 concurrent visitors** (SSE + browsing),
and **1,000+ SSE streams** if `worker_connections` is raised. The
remaining levers are the nginx connection cap and listener count, not
the board or the radio source. Add a 512 MiB swapfile as cheap
insurance (there is currently none).

## Radio source cutover (independent of the board)

```bash
cargo build --release --manifest-path radio-source/Cargo.toml
scp radio-source/target/release/radio-source oracle-proxy:/opt/ssh-club-messageboard/radio-source/target/release/
ssh oracle-proxy 'sudo cp radio-source/radio-source.service /etc/systemd/system/  # (copy from repo, fill in ICECAST_SOURCE_PASSWORD)
  sudo systemctl daemon-reload && sudo systemctl disable --now liquidsoap && sudo systemctl enable --now radio-source'
```

Verify: `curl -s http://127.0.0.1:8000/status-json.xsl` shows the
`/stream.mp3` source with a live `title`, and `journalctl -u
radio-source` shows tracks playing. Rollback is the reverse two commands
— both feed the same Icecast mount. (Done as a separate step so the
board migration can be validated without touching the live stream.)

## Cutover steps

Prerequisite: this repo on the `rust-backend` branch, built here:

```bash
cargo build --release --manifest-path rust/Cargo.toml
cargo build --release --manifest-path radio-rust/Cargo.toml
```

1. **Smoke-test the binaries on the remote** (no install yet):
   ```bash
   scp rust/target/release/messageboard radio-rust/target/release/messageboard-radio oracle-proxy:/tmp/
   ssh oracle-proxy 'mkdir -p /tmp/mbtest/{public/uploads,upload_tmp,deleted-user-content} /tmp/rt2/{uploads,normalized,public}
     BIND_ADDR=127.0.0.1:13099 DATABASE_PATH=/tmp/mbtest/t.db MESSAGEBOARD_ROOT=/tmp/mbtest timeout 4 /tmp/messageboard; echo board:$?
     ADMIN_PASSWORD=x ORACLE_VPN_IP=127.0.0.1 RADIO_ROOT=/tmp/rt2 BIND_ADDR=127.0.0.1:13457 timeout 4 /tmp/messageboard-radio; echo radio:$?'
   ```
   (Both should print their listening line; exit 124 = killed by timeout = OK.)

2. **Install the secondary on this machine** (stays here forever):
   ```bash
   sudo cp secondary/messageboard-secondary.service /etc/systemd/system/
   sudo systemctl daemon-reload && sudo systemctl enable --now messageboard-secondary
   # pick a shared token; put the same value in the board unit below
   ```

3. **Stage data on the remote** (stop the home Node services first so
   SQLite files are quiescent; `sqlite3 .backup` is nicer than `cp`):
   ```bash
   sudo systemctl stop messageboard messageboard-radio   # home units
   ssh oracle-proxy 'sudo mkdir -p /opt/ssh-club-messageboard/public/uploads /opt/ssh-club-messageboard/upload_tmp /opt/ssh-club-messageboard/deleted-user-content /opt/ssh-club-messageboard/radio/{uploads,normalized}'
   rsync -a --exclude uploads public/ oracle-proxy:/opt/ssh-club-messageboard/public/
   rsync -a public/uploads/ oracle-proxy:/opt/ssh-club-messageboard/public/uploads/   # 1.1 GB, one-off
   rsync -a messageboard.db oracle-proxy:/opt/ssh-club-messageboard/
   rsync -a radio/catalog.db oracle-proxy:/opt/ssh-club-messageboard/radio/
   scp rust/target/release/messageboard oracle-proxy:/opt/ssh-club-messageboard/rust/target/release/
   scp radio-rust/target/release/messageboard-radio oracle-proxy:/opt/ssh-club-messageboard/radio-rust/target/release/
   ```

4. **Secrets on the remote** (must match home exactly — `HASH_SALT`
   changes every tripcode): copy `.env` → `/opt/ssh-club-messageboard/.env`
   and `radio/.env` → `/opt/ssh-club-messageboard/radio/.env`, then set
   in the radio env: `ORACLE_VPN_IP=10.8.0.1`, `SSH_HOST=local`.
   (Board env gets `BIND_ADDR=127.0.0.1:3000` from the unit.)

5. **Install units** from `rust/messageboard.service` and
   `radio-rust/messageboard-radio.service` (fill in the shared
   `STORAGE_SECONDARY_AUTH_VALUE` token), `daemon-reload`, then start
   **radio first, then board**, and verify locally on the remote:
   ```bash
   curl -s 127.0.0.1:3456/api/songs | head -c 100
   curl -s 127.0.0.1:3000/api/threads | head -c 100
   curl -s -X POST -H 'Content-Type: application/json' -d '{"password":"…"}' 127.0.0.1:3456/api/admin/login
   ```

6. **Flip nginx** — only three `proxy_pass` lines in
   `/etc/nginx/sites-enabled/ssh-club`: `10.8.0.2:3000` →
   `127.0.0.1:3000` for `location /`, `location /api/updates`, and
   `location /radio/api/`. Leave `/stream`, `/status-json.xsl`,
   `/git/`, `/meet/` and every other vhost untouched.
   ```bash
   sudo nginx -t && sudo systemctl reload nginx
   ```

7. **Verify from the internet**: board loads, post a thread, open SSE,
   request a song (telnet → liquidsoap), upload a small image
   (thumbnail + secondary push), admin login. Watch
   `systemctl status` and `free -m` for 10 minutes.

8. **Leave the home services stopped** (or `disable` them). This
   machine now only runs `messageboard-secondary` — uploads beyond the
   5 GiB primary cap accumulate there, fetched back on demand.

## Rollback

Flip the three nginx `proxy_pass` lines back to `10.8.0.2:3000`,
`nginx -t && reload`, restart the home Node units. Data written by the
Rust backends is in the same SQLite schema, so the old code reads it
fine; only `public/uploads` files pushed to the secondary would need
re-fetching (the Rust board re-caches them on demand if you flip back
with the Rust board still running — simplest: roll back only if the
flip itself failed, not for content reasons).

## Notes

- **Local mode** (`SSH_HOST=local`, radio-rust): uploads copy into
  `ORACLE_MUSIC_PATH` instead of `scp`, song delete renames locally,
  ID3 sync runs `ffmpeg` directly — no ssh alias needed on the remote.
  `ORACLE_VPN_IP=10.8.0.1` still works for telnet (liquidsoap binds
  the WG interface, not loopback).
- The board's tiered store pushes fresh uploads to the secondary in the
  background and backfills on startup, so the 1.1 GB initial copy is
  not a one-way door.
- Consider next: 512 MiB swapfile; raise `worker_connections` to 2048
  if SSE counts grow; liquidsoap memory is the next scaling bottleneck.

## Cutover gotchas (found live, 2026-12-19)

- **ufw blocks the secondary**: home default-deny incoming needs
  `ufw allow from 10.8.0.1 to any port 9000 proto tcp`.
- **Quote the bearer value in the unit**: systemd splits unquoted
  `Environment=` values at spaces, so `STORAGE_SECONDARY_AUTH_VALUE=Bearer <token>`
  arrives as just `Bearer` and every push 401s (and the token line is
  reported "Invalid environment assignment"). Use `="Bearer <token>"`.
- **Icecast title API**: `command_metadata` in Icecast 2.4.4 requires
  `mode=updinfo&song=<title>` — the `mode=upd&send=1&data=` form is
  rejected with "No such action". ICY metadata blocks alone never update
  `status-json.xsl`.
