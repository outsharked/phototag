# phototag Development Guide

## Project Overview

Local-LLM image keyword tagging. Two Rust binaries in one Cargo workspace:

- **`phototag-server`** (`crates/server`) — stateless HTTP service. `POST /tag`
  takes image bytes, forwards them to a local vision LLM via an
  OpenAI-compatible gateway, and returns a parsed keyword list. No
  filesystem access, no database.
- **`phototag-watch`** (`crates/watch`) — service with web UI (`--serve`),
  filesystem watcher, and backfill tool.
  Watches configured photo library root paths, and for any image with no
  current-version `phototag:v{version}` marker keyword, POSTs it to
  `phototag-server`, then writes the returned keywords into the file's own
  `IPTC:Keywords`/`XMP-dc:Subject` metadata via `exiftool` — alongside
  whatever keywords (if any) were already there, plus the marker itself.
  Also runs in `--backfill` mode: a one-shot walk of the configured roots
  instead of watching, used for the initial catch-up pass and as the
  manual recovery path after an outage (no automatic retry). `--backfill
  --reindex-outdated` additionally re-tags files whose marker is older
  than the running binary's version, purely additively (existing keywords,
  including ones added by hand, are never removed).

`POST /faces` (`crates/server/src/faces.rs`) finds the faces in an image and
returns a box and a 128-number embedding for each, on the CPU, with two models
compiled in from `crates/server/models/`. With `[faces] enabled`,
`phototag-watch --serve` runs a second worker (`Service::run_face_worker`) that
sends it every photo once; `crates/watch/src/faces.rs` keeps the faces in the
index, matches them against named ones and groups the rest. Only faces named by
a person are examples to match against, never automatic matches. The same worker
writes names into the files (`regions.rs` plans the edit): `faces.written_name`
is what the file has, and any face whose name differs is written. Region
positions in files are relative to the image as stored, everywhere else to the
photo the right way up. The pages are in `web/people.rs`, their queries in
`people.rs`; after changing who a face is, call `Service::faces_changed`. See
`docs/specs/2026-12-18-face-recognition-design.md`.

`--serve` also transcribes video and audio (`media.rs`, `[watch]
media_extensions`): ffmpeg extracts a 16 kHz WAV, `phototag-server`'s
`POST /transcribe` (`crates/server/src/transcribe.rs`) sends it to a
whisper.cpp server and drops whisper's filler, and the subtitles go into a
`.srt` sidecar next to the file, never replacing one. Media rows share the
index and queue with photos; their `marker` is `subtitles`, `no-speech` or
`music` (audio files only: the server's `music.rs` runs YAMNet, compiled in
from `crates/server/models/`, before whisper),
and their words are the searchable description.

`--serve` (`service.rs`, `web/`) keeps a SQLite index (`index.rs`) of
every image: status, keywords with their source (existing / ai / user /
file), an event log, and UI settings overrides (`settings.rs`). The index
is a rebuildable cache: the files stay the source of truth, so a scan
recreates it. A background scanner fills it; a single worker tags queued
files; the UI is server-rendered askama templates (`crates/watch/templates`)
with vendored htmx (`crates/watch/assets`), no JS build step. The UI
addresses photos only by index id, never by a path from the browser.
Keyword edits are read-modify-write on the file under a lock shared with
the worker, file first, index only after the write succeeds. Removing a
model keyword writes `phototag:rejected:<kw>` into the file;
`pipeline::merge_keywords` never re-adds a rejected keyword.

What to skip is decided in one place, `ignore.rs` (`[watch] ignore_dirs` and the
gitignore-style `ignore`); anything that finds or writes files must ask it.

Keywords are written directly into each image's own metadata, so any
downstream tool (photo library, file browser, search index) picks them up
without depending on this project. See
`docs/specs/2026-07-22-version-marker-reindex-design.md` for the full
design of the marker/reindex system.

- **Language:** Rust
- **Async runtime:** `tokio`
- **HTTP server:** `axum` (`crates/server`)
- **HTTP client:** `reqwest` (`crates/watch` → `crates/server`)
- **Filesystem watching:** `notify` (`crates/watch`)
- **Index:** SQLite via `rusqlite` (bundled, FTS5 for keyword search)
- **Web UI:** `axum` + `askama` templates + htmx (vendored)
- **Images:** `image` (server: downscaling; watch: thumbnails)
- **Config format:** TOML (`serde` + `toml`)
- **Logging:** `tracing` + `tracing-subscriber`

## Workspace Layout

```
crates/
├── common/   — shared API types (tag request/response), config structs
├── server/   — `phototag-server` binary
└── watch/    — `phototag-watch` binary (--serve, watch mode, --backfill)
    ├── templates/  — askama HTML templates (compiled in)
    └── assets/     — CSS and vendored htmx (compiled in)
```

## Deployment

This repo holds source only. Deployment-specific details (host addresses,
gateway URLs, actual watch paths, systemd units, container-orchestration
files) live in a separate private ops repo, not here. Any config file
committed to this repo is a generic example with placeholder values.

- `phototag-server` is built as a Docker image and deployed as a
  container-orchestration stack.
- `phototag-watch` can run as a container (`docker build --target watch`)
  with the photo share mounted read-write, or as a plain binary next to the
  library. Keep its `/data` (index, thumbnails) on local disk, not on the
  photo share: SQLite over a network filesystem is unreliable.

## Development prerequisites

- **`exiftool` must be on `PATH`** (Debian/Ubuntu: `libimage-exiftool-perl`).
  `phototag-watch` and its tests run it for every metadata read and write; the
  exif tests fail without it.
- `phototag-watch` keeps one `exiftool -stay_open` process alive
  (`exif::ExifTool`) instead of spawning one per file. In that mode `--`
  can't end options, because it would make the `-execute` lines that follow
  into file names. Paths starting with `-` get a `./` prefix instead.

## Documentation

- Design specs: `docs/specs/`
- Implementation plans: `docs/plans/`

Specs and plans are stored directly under `docs/specs/` and `docs/plans/`,
**not** in a `superpowers/` (or other tool-specific) subfolder — this
overrides any skill or tool default that suggests otherwise.
