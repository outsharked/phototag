# phototag Development Guide

## Project Overview

Local-LLM image keyword tagging. Two Rust binaries in one Cargo workspace:

- **`phototag-server`** (`crates/server`) — stateless HTTP service. `POST /tag`
  takes image bytes, forwards them to a local vision LLM via an
  OpenAI-compatible gateway, and returns a parsed keyword list. No
  filesystem access, no database.
- **`phototag-watch`** (`crates/watch`) — filesystem watcher + backfill tool.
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
- **Config format:** TOML (`serde` + `toml`)
- **Logging:** `tracing` + `tracing-subscriber`

## Workspace Layout

```
crates/
├── common/   — shared API types (tag request/response), config structs
├── server/   — `phototag-server` binary
└── watch/    — `phototag-watch` binary (watch mode + --backfill)
```

## Deployment

This repo holds source only. Deployment-specific details (host addresses,
gateway URLs, actual watch paths, systemd units, container-orchestration
files) live in a separate private ops repo, not here. Any config file
committed to this repo is a generic example with placeholder values.

- `phototag-server` is built as a Docker image and deployed as a
  container-orchestration stack.
- `phototag-watch` is cross-compiled for `armv7-unknown-linux-gnueabihf` and
  deployed to the NAS hosting the photo library as a systemd service.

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
