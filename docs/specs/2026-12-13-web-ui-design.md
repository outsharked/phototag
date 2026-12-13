# phototag web UI: progress, review, search, config

Status: draft for review, 2026-12-13.

## Goal

A small web UI for running phototag over a whole photo library (~40k images, a first pass of
about 3–4 days at ~7 s each). It should let you:

- see progress, and pause or resume;
- look through recent results and failures;
- fix tags on a photo, with the fix written back into the file;
- search by tag;
- change configuration without editing files.

**Not a photo manager:** no albums, no editing photos, no face recognition, no ratings.

## Shape

- **`phototag-watch` becomes a long-running service** that owns the work queue, a SQLite index
  and an HTTP server for the UI. `phototag-server` is unchanged: it stays the stateless
  image → keywords service.
- **Deployment:** a Docker stack, with the photo share mounted read-write into the container and
  `exiftool` in the image. The UI is plain server-rendered HTML with htmx for the interactive bits,
  so the assets are embedded in the binary and there's no frontend build.

```
browser ──HTTP──▶ phototag-watch (UI + scheduler + SQLite index)
                      │  exiftool read/write
                      ▼
                  photo share  ──POST /tag──▶ phototag-server ──▶ gateway (@vision)
```

## Source of truth

- **The files are authoritative.** Keywords live in each file's `IPTC:Keywords` /
  `XMP-dc:Subject`, and "tagged" means the file carries a `phototag:v…` marker, as today.
- **The SQLite index is a cache** that can be rebuilt from the files at any time. A scan walks the
  roots, reads each file's keywords and marker, and updates the index. Deleting the database
  loses only history (timings, error messages), never tags.

### Index (SQLite)

| Table | Holds |
|---|---|
| `files` | path (unique), root, size, mtime, status (`pending` / `tagged` / `failed` / `skipped`), marker version, last attempt, last error, duration in ms |
| `keywords` | file id, keyword, source (`ai` / `user` / `existing`) |
| `keywords_fts` | FTS5 over keywords, for search |
| `events` | time, file id, kind (`tagged` / `failed` / `edited` / `scan`), detail; feeds the history page |
| `settings` | key → JSON; editable config, see below |

**`source`:**
- `existing`: keywords already on the file before phototag first touched it (hand-added).
- `ai`: what the model returned.
- `user`: what you added in the UI.

## Work loop

- One worker sends one image at a time to `phototag-server`. A higher concurrency setting is
  possible later; one is right for a single GPU card.
- **Order:** pending files first, newest mtime first, so recent photos get tagged early. Failed
  files are retried at most N times (config).
- **Scheduling:** a scan of the roots runs on start and then on an interval (default nightly).
  A network share gives no reliable change notifications, so new photos are picked up by the
  scan rather than by inotify. Watch mode stays available for local disks.
- **Pause / resume** from the UI. A running request finishes; nothing is cancelled mid-file.
- **`exiftool -stay_open`:** one exiftool process is kept alive across files. That's much faster
  than spawning it once per file over SMB.

## Tag editing and write-back

- The photo page shows the image (a downscaled preview) and its keywords, grouped by source.
  - **Remove** any keyword. **Add** keywords (stored as `user`).
  - **Re-tag** a photo, e.g. after a prompt change. That adds to the keywords, never replaces them.
- **Edits are written to the file immediately** via exiftool, then the index is updated.
- **A removed AI keyword stays removed.** It's recorded in a `rejected` list: in the index, and in
  the file as `phototag:rejected:<keyword>`, hidden in the UI. A later re-tag skips it, so a
  correction survives a rebuild of the index.
  - **Decided (2026-12-13):** rejections are written into the file, so they survive a rebuild of
    the index, consistent with the files being the source of truth. Other photo apps will show
    these `phototag:rejected:*` keywords; that's accepted.
- Writes keep the file's modification time (`-P`), so photo apps that sort by mtime don't jump.

## Pages

1. **Dashboard:**
   - counts by status, with a progress bar;
   - rate over the last hour and an estimated time remaining;
   - the current file, worker state, and the pause/resume button;
   - the last scan time and a "scan now" button.
2. **History:**
   - recently tagged photos as a thumbnail grid with their keywords, paged;
   - a failures tab with the error and a retry button.
3. **Photo:** the preview, keywords by source, editing as above, and that file's event log.
4. **Search:**
   - keywords with AND across terms and prefix matching (`beach dog*`), plus a status filter;
   - results as a thumbnail grid;
   - clicking a keyword chip anywhere runs a search for it.
5. **Config:**
   - roots (name, path), file types, the scan interval, and the retry limit;
   - the `phototag-server` URL;
   - pause on startup.
   - Image size and prompt stay in `phototag-server`'s environment. The page shows them read-only
     via a new `GET /config` on the server.

**Thumbnails:** generated on demand at ~300 px and cached on local disk (not on the share). EXIF
orientation is applied.

## Configuration

- **TOML file:** sets the listen address, the database path, the thumbnail-cache path and the
  initial roots.
- **Settings page:** values saved there override the TOML. The page always shows which values come
  from where.

## Security

- **No login.** The UI is LAN-only, behind the existing reverse proxy's internal-networks
  restriction.
- **No path parameters from the browser.** The UI refers to files by index id, never by path, so
  a request can't reach files outside the configured roots.

## Testing

- **Index:** scan → index, then rebuilding from files gives the same index.
- **Write-back:** add/remove round-trips through exiftool on real JPEG/PNG/TIFF fixtures, and the
  mtime is kept.
- **Rejected keywords** survive a re-tag.
- **HTTP handlers** tested with a fake `phototag-server`.
- **Real exiftool required:** CI and dev need `exiftool` installed. Today's exif tests already
  fail without it.

## Deployment (ops repo)

- **Image:** `phototag-watch` + exiftool.
- **Stack:** the photo share mounted read-write; data (SQLite + thumbnails) on a local volume.
- **Reverse proxy:** a LAN-only hostname.
- **Server:** `phototag-server` as a second service in the same stack, with
  `PHOTOTAG_GATEWAY_MODEL=@vision` via the gateway.

## Out of scope (first version)

- Bulk edits (rename a keyword everywhere, delete a keyword from all files).
- HEIC decoding (12 files here; they show as `skipped` with the reason).
- Multiple workers, auth, multi-user.
