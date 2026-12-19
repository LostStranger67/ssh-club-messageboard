# Rust radio source (`radio-source`)

Drop-in replacement for the Liquidsoap source on oracle-proxy. Icecast
stays as the distributor — nginx, `/stream`, and `/status-json.xsl` are
untouched; only the process feeding Icecast changes.

Measured on the remote against real Icecast: **~3 MiB RSS** for this
binary (plus one ffmpeg child, ~10–25 MiB) vs. **~272 MiB** for
Liquidsoap. Binary is 625 KiB, built here and shipped with `scp` —
never compiled on the remote.

## What it does (everything `radio.liq` does, nothing more)

- Watches `MUSIC_DIR` / `JINGLES_DIR`, rescanning every
  `PLAYLIST_RELOAD_SECS` (default 5 s).
- Plays music in sorted order; every 6th pick is a jingle (5:1,
  matching `rotate(weights=[5,1])`).
- Telnet request queue on `TELNET_BIND_ADDR` (default `10.8.0.1:1234`):
  `user_requests.push <path-under-music-dir>` → replies with a line
  ending in `END`. Requests play at the next track boundary. The Rust
  radio backend already speaks this protocol unchanged.
- ID3 artist/title via ffprobe (fallback `Unknown`), published to Icecast's
  admin metadata API (`mode=updinfo&song=…`) on each track change — that's
  what makes `status-json.xsl` show the title (ICY blocks alone don't).
- Re-encodes each track to MP3 192k / 44.1 kHz / stereo with ffmpeg
  (single thread) and pushes raw audio frames to Icecast as an HTTP
  source, **paced to realtime** so the source never runs ahead into
  Icecast's queue. (No ICY metadata blocks are pushed by the source —
  they leak into plain browser requests; titles go via the admin API.)

Not replicated (deliberately — nothing used them): `placeholders/`,
`fugzy_voicelines/`, telnet admin commands other than `user_requests.push`.

## Config (env)

| Env | Default |
|---|---|
| `MUSIC_DIR` / `JINGLES_DIR` | `/home/ubuntu/radio/music`, `/home/ubuntu/radio/jingles` |
| `ICECAST_ADDR` / `ICECAST_MOUNT` | `127.0.0.1:8000`, `/stream.mp3` |
| `ICECAST_SOURCE_PASSWORD` | **required** (fail-closed) |
| `ICECAST_ADMIN_USER` / `ICECAST_ADMIN_PASSWORD` | `admin` / required for title publishing |
| `TELNET_BIND_ADDR` | `10.8.0.1:1234` |
| `STREAM_BITRATE` / `STREAM_SAMPLE_RATE` | `192k` / `44100` |
| `FFMPEG_PATH` / `FFPROBE_PATH` | `ffmpeg` / `ffprobe` |

## Deploy

See `radio-source.service`. Switch over with `systemctl stop liquidsoap`
then `systemctl start radio-source` — if the new source misbehaves,
`systemctl stop radio-source; systemctl start liquidsoap` restores the
old stream immediately (both feed the same mount).
