# phototag web UI: implementation plan

Spec: [`../specs/2026-12-13-web-ui-design.md`](../specs/2026-12-13-web-ui-design.md).

Each task ends with `cargo test --workspace`, `cargo clippy --workspace --all-targets -- -D warnings`
and `cargo fmt --check` passing, plus a commit.

## Choices

| Need | Choice | Why |
|---|---|---|
| SQLite | `rusqlite` with the `bundled` feature (FTS5 included) | No system library; FTS5 for search |
| Templates | `askama` | Checked at compile time; no runtime template files |
| Interactivity | htmx, vendored in `crates/watch/assets/` and embedded with `include_bytes!` | No CDN, no build step |
| Thumbnails | the `image` crate (already a dependency of server) | Same code path as server-side resizing |
| exiftool | one long-lived `exiftool -stay_open True -@ -` process behind a mutex | Spawning once per file over SMB is slow; ~40k files |

## Task 0: dev prerequisites

- `exiftool` must be installed on the dev machine (`libimage-exiftool-perl`). The existing exif
  tests already fail without it.
- Add a note to AGENTS.md.

## Task 1: persistent exiftool (`exif.rs`)

- `ExifTool` struct that owns the `-stay_open` child process:
  - `read_keywords(path)`, `write_keywords(path, &[String])`.
  - Requests are serialised through a `tokio::sync::Mutex`.
  - If the process dies, it's restarted once.
- **Writes keep the file's mtime** (`-P`).
- **PNG:** `XMP-dc:Subject` only, since PNG has no IPTC block. The other formats keep writing
  both fields.
- Keep the current free functions as thin wrappers until the callers have moved over.
- **Tests:**
  - round-trip on JPEG, PNG and TIFF fixtures;
  - the mtime is unchanged after a write;
  - unicode keywords;
  - the process restarts after being killed.

## Task 2: rejected keywords (`pipeline.rs`)

- Constant `REJECTED_PREFIX = "phototag:rejected:"`. Helpers:
  - `rejected_set(&[String])`;
  - `is_phototag_keyword(kw)`, true for a marker or a rejection; the UI hides these.
- `merge_keywords` drops new AI keywords that are in the file's rejected set, comparing
  case-insensitively.
- **Tests:** a re-tag doesn't bring back a rejected keyword; rejections survive a re-tag; marker
  handling is unchanged.

## Task 3: index (`index.rs`, new)

- **Schema:** the five tables in the spec, plus a `schema_version` table and migrations applied on
  open.
- **Database setup:**
  - WAL mode;
  - a single writer connection behind a mutex;
  - a pool of read connections, or a new one per request; low volume either way.
- **API:**
  - `upsert_scanned(path, root, size, mtime, keywords)`: derives the status from the marker and
    keeps `source` for keywords it already knows;
  - `next_pending(limit)`;
  - `mark_tagged`, `mark_failed`, `set_keywords`;
  - `counts()`, `recent(kind, page)`, `search(query, status, page)`;
  - `log_event`.
- **Keyword sources:**
  - Keywords seen on a file's first scan before it has a marker are `existing`.
  - After tagging, new ones are `ai`.
  - UI additions are `user`.
  - When the index is rebuilt from tagged files, the origin is unknown, so non-phototag keywords
    are stored as `file`. The spec's three sources apply when there's history, and the UI treats
    `file` like `existing`.
- **Tests:**
  - scan → counts;
  - rebuilding from the files gives the same tags;
  - FTS search with AND and prefix;
  - paging;
  - migration from an empty database.

## Task 4: scanner and worker (`service.rs`, new)

- **Scanner:** walks the roots with `walkdir`, keeping files with configured extensions. A file
  whose size and mtime are unchanged since the last scan is skipped without calling exiftool; that
  matters over SMB. The scan is logged as an event with its counts.
- **Worker loop:**
  - takes `next_pending` (newest mtime first; failures retried up to `max_retries`);
  - calls `phototag-server`, merges the keywords and writes them;
  - updates the index and logs events.
- **Shared state:** `Arc<ServiceState>` holds paused / running / current file and a rate window,
  read by the UI.
- **Pause** stops the loop before it takes the next file.
- **Scheduler:** a scan on start, then every `scan_interval`. A "scan now" from the UI triggers
  one, deduplicated if a scan is already running.
- **CLI:** `--backfill` still works with no UI (scan + drain, then exit). A new `serve`
  subcommand runs the service.
- **Tests:**
  - against a fake `phototag-server`: pending → tagged, failure → retry → failed after N;
  - pause stops the loop;
  - unchanged files aren't re-read.

## Task 5: `phototag-server GET /config`

- Returns `{model, max_edge, prompt}` so the UI can show them (read-only).
- **Test:** the handler returns the config values.

## Task 6: UI skeleton and dashboard (`web/`, new)

- The axum router lives in `phototag-watch`.
- **Base layout:** nav with Dashboard / History / Search / Config. Minimal CSS, embedded.
- **Dashboard:**
  - counts and a progress bar;
  - rate over the last hour and time remaining;
  - the current file and worker state;
  - pause/resume and scan-now buttons;
  - htmx polls a `/fragments/status` partial every 5 s.
- **Tests:** handlers render with a seeded index; the pause button changes state.

## Task 7: thumbnails and previews

- `GET /thumb/{id}` (~300 px) and `GET /preview/{id}` (~1600 px).
  - Generated on demand, EXIF orientation applied.
  - Cached under `cache_dir/<id>-<mtime>-<size>.jpg`.
  - Generation is limited to 2 at a time so a page full of thumbnails can't swamp the CPU.
- Only ids from the index are accepted, never paths.
- **Tests:** generates once and then serves from the cache; an unknown id is a 404.

## Task 8: history and failures

- Recently tagged photos as a thumbnail grid with keyword chips, paged.
- A failures tab with the error and a retry button. Retry resets the attempts and sets the file
  back to pending.
- **Tests:** ordering, paging, retry.

## Task 9: photo page and editing

- Shows the preview, keywords grouped by source (phototag markers hidden), and the event log.
- **Actions:**
  - **Remove:** writes a `phototag:rejected:<kw>` when the keyword is `ai`, or just removes it
    otherwise.
  - **Add:** the keyword becomes `user`.
  - **Re-tag:** queues the file at high priority; additive.
- **Writes go to the file first, then the index.** If the file write fails, the error is shown and
  nothing changes in the index.
- **Tests:**
  - add/remove round-trip on a real file;
  - removing an AI keyword writes a rejection, and a re-tag doesn't restore it;
  - a write error leaves the index unchanged.

## Task 10: search

- A query box (AND across terms, `term*` for prefix) and a status filter, with paged thumbnail
  results.
- Keyword chips everywhere link to `/search?q=<kw>`.
- **Tests:** query parsing, including quotes and special characters being escaped for FTS5.

## Task 11: config page

- Editable:
  - roots (name, path; the path must exist and be a directory);
  - extensions;
  - scan interval;
  - max retries;
  - the `phototag-server` URL.
- Values are stored in `settings` and override the TOML. Each field shows where its current value
  comes from.
- The server's model, max edge and prompt are shown read-only from `GET /config`.
- **Changes apply to the next scan.** Changing roots triggers a scan.
- **Tests:** validation; the override order; a changed root is scanned.

## Task 12: packaging and docs

- **Dockerfile** for `phototag-watch`: a Debian slim runtime with `libimage-exiftool-perl`.
- An example `docker-compose.yml` with both services, using placeholder paths.
- Update README and AGENTS.md: the UI, the `serve` subcommand, the index being a rebuildable
  cache, and rejection keywords.

## Task 13: deployment (homelab repo, separate)

- **Plain services, no Docker:** both binaries (built in the `Dockerfile`'s
  `build` stage) run under systemd in a container shared with other small
  services, each with its own user. `exiftool` comes from the distribution.
- **The photo share** is mounted read-write on the host and passed into that
  container, owned by phototag's user only; the index and thumbnails are on
  local disk.
- **`phototag-server`** listens on localhost, with `PHOTOTAG_GATEWAY_URL` set
  to the gateway's profile and `PHOTOTAG_GATEWAY_MODEL=@vision`.
- **Changes** come from an fsfeed instance on the NAS (`[service.changes]`).
- **Reverse proxy:** a LAN-only hostname.
- **First run:** a scan, then the backfill starts, newest first.
