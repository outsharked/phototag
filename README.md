# phototag

Local-LLM image keyword tagging. Two binaries:

- **`phototag-server`** — stateless HTTP service. `POST /tag` with raw image
  bytes (and optionally `?folder=…&taken=YYYY-MM` as context), get back
  `{"keywords": [...], "caption": "...", "raw": "..."}`. Calls a configured
  OpenAI-compatible vision model; writes nothing to disk itself.
  `POST /faces` finds the faces in an image (see "Faces").
- **`phototag-watch`** — runs as a service with a web UI (`--serve`),
  watches configured photo library root paths, or (with `--backfill`)
  walks them once. For any image without a
  current-version `phototag:v...` marker, calls `phototag-server` and
  writes the returned keywords into the file's own
  `IPTC:Keywords`/`XMP-dc:Subject` metadata via `exiftool`, alongside
  whatever keywords (if any) were already there, and the caption into
  `XMP-dc:Description`/`IPTC:Caption-Abstract` when the photo has no
  description yet. See "Version tracking" below. With `--serve` it also
  transcribes video and audio into `.srt` subtitles next to each file
  (see "Video and audio").
See `docs/specs/2026-12-13-web-ui-design.md` for the service and UI.
See `AGENTS.md` for architecture and conventions, and
`docs/specs/2026-07-21-phototag-design.md` and
`docs/specs/2026-07-22-version-marker-reindex-design.md` for the full
design.

## Building

```bash
cargo build --release
```

`phototag-watch` also needs `exiftool` on `PATH` at runtime.

## Running with Docker

One `Dockerfile` builds both images:

```bash
docker build -t phototag-server .
docker build -t phototag-watch --target watch .
```

`docker-compose.example.yml` runs both: `phototag-watch --serve` with the
photo library mounted read-write (keywords go into the files), its config
file, and a `/data` volume on local disk for the index and thumbnails.

## Running without Docker

The two programs are single binaries. To run them as ordinary services
(for example under systemd), build them on a system whose C library is no
newer than the target's — the `build` stage of the `Dockerfile` uses Debian
bookworm, so its binaries run on bookworm and later:

```bash
docker build --target build -t phototag-build .
id=$(docker create phototag-build)
docker cp "$id":/build/target/release/phototag-server .
docker cp "$id":/build/target/release/phototag-watch .
docker rm "$id"
```

Then install `exiftool` (Debian: `libimage-exiftool-perl`) and, for video and
audio, `ffmpeg`, and run
`phototag-server` with its environment variables and
`phototag-watch --serve --config …` as a user that can write the photos.
Keep `phototag-server` on `127.0.0.1` if nothing else needs it.

## Running `phototag-server`

```bash
PHOTOTAG_GATEWAY_URL=http://your-llm-gateway:8080/v1 \
PHOTOTAG_GATEWAY_MODEL=your-vision-model \
cargo run -p phototag-server
```

### The prompt

The built-in prompt asks for a one-sentence caption, then 3–8 keywords
someone would search for, as JSON (sent with a JSON schema and temperature 0,
so a photo gets the same answer every time). The photo's folder and date go
in as context. The server then cleans the keywords: singular forms, synonyms
merged (`live music` → `concert`), filler, colours and counts dropped, plain
Latin text only. It was chosen in a blind comparison against alternatives on
a sample of real photos (see "Comparing prompts and image sizes").
`PHOTOTAG_PROMPT` replaces it; a custom prompt must ask for the same JSON,
and may use `{context}`.

## Video and audio

`phototag-watch --serve` transcribes the speech in video and audio files
(`[watch] media_extensions`; empty turns this off) into a SubRip sidecar next
to each one: `party.mp4` → `party.srt`, `memo.m4a` → `memo.srt`. Players load
it as subtitles, and search tools index it as text. The recording itself is
never written to.

- An existing `.srt` (or `.vtt`) is never replaced: such a file counts as
  done, and its words are searchable in the UI.
- Clips under 3 seconds (phone "motion photos") and files with no sound
  are skipped without a request.
- An audio file that is music is left alone, so an album doesn't become a
  folder of lyrics. `phototag-server` decides, with a small sound classifier
  it carries (YAMNet, on the CPU): at least half of it sounds like music and
  under 40% like speech. Video is always transcribed, since home videos often
  have music playing.
- No speech found: no sidecar; the index records it, so it isn't retried.
- ffprobe and ffmpeg must be on `PATH`. ffmpeg also makes the thumbnails of
  videos and of audio with cover art.

`phototag-server` does the transcription with a
[whisper.cpp](https://github.com/ggml-org/whisper.cpp) server
(`POST /transcribe` with a 16 kHz mono WAV; `phototag-watch` extracts it):

```bash
PHOTOTAG_WHISPER_URL=http://your-whisper-server:8080   # /inference is appended
PHOTOTAG_WHISPER_TIMEOUT_SECS=600                      # default
```

Unset, `/transcribe` answers 501 and media files fail. Start whisper.cpp with
voice-activity detection (`--vad --vad-model ggml-silero-v5.1.2.bin`);
without it, silence and music come back as invented text ("Thank you."). Even
with it, whisper fills unclear sound with stock phrases, so segments that are
only such a phrase ("Thank you.", "Thanks for watching!", `[Music]`) are
dropped; a transcript left empty counts as no speech. Language is detected
per file.

## Faces

`phototag-server` finds the faces in a photo (`POST /faces` with the image as
the body). For each one it returns a box, five landmarks, a score and an
embedding: 128 numbers that are alike for faces of the same person. It
doesn't know or store names.

It runs on the CPU with two small models the binary carries (OpenCV's YuNet
and SFace): nothing to configure, and no GPU or gateway needed. Embeddings
are biometric data, so treat the replies accordingly.

With `[faces] enabled = true`, `phototag-watch --serve` goes through the
library in the background, quiet hours or not, and keeps the faces and their
embeddings in its index. It matches them against faces that have been named,
and groups the ones it doesn't know.

Names go into the photos, where other programs find them: a face region
(`XMP-mwg-rs:RegionInfo`, which digiKam, Lightroom and Immich read), the
keyword `Anna`, and `People/Anna` in the hierarchical keywords. Regions and
names already in a photo are read too, and changes made to them in another
program are followed.

In the UI, turn it on under Config, then go to **People**:

- Name a group of look-alike faces, or open it first to untick strays. Click
  the name box to pick somebody known, or type a new name.
- **Review** asks about matches phototag isn't sure of, one at a time.
- A person's page shows all their faces, to correct, rename or merge.
- A photo's page shows the faces in it, each with its name.

Every name given is matched against the faces still without one, so a few go
a long way. How sure phototag must be to name or suggest is under Config too.

Embeddings stay in the index, which is never sent anywhere. To get rid of
them, turn faces off and delete the index: the rest of it is rebuilt from the
photos, but faces marked as ignored are forgotten.

## Running `phototag-watch`
Copy `phototag-watch.example.toml`, fill in real paths and your
`phototag-server` URL, then:

```bash
cargo run -p phototag-watch -- --config your-config.toml           # watch mode
cargo run -p phototag-watch -- --config your-config.toml --backfill # one-shot catch-up
cargo run -p phototag-watch -- --config your-config.toml --backfill --reindex-outdated # also re-tag files from an older phototag-watch version
```

## The service and web UI (`--serve`)

```bash
cargo run -p phototag-watch -- --config your-config.toml --serve [--paused]
```

The `[service]` config section sets the index path, the thumbnail cache, the
listen address (default `0.0.0.0:8081`), how often the roots are rescanned
(default daily) and how many attempts a file gets. The service:

- **scans** the roots at start, on schedule and on demand, recording every
  image in a SQLite index. Unchanged files (same size and mtime) aren't
  read again. Files that disappear leave the index; a root that is missing
  (say, an unmounted share) is left alone rather than emptied;
- **leaves alone** what `[watch] ignore` lists, `.gitignore`-style and relative
  to each root (also on the config page). Tagging writes into the files, so a
  root that holds more than photos should list backups, source code and the
  like: `ignore = ["/backups/", "/code/", "Screenshots/"]`. NAS housekeeping
  folders (`ignore_dirs`) are always skipped;
- **tags** queued files one at a time, newest first: pending files, then
  failures with attempts left. A file `phototag-server` can't decode (HTTP
  422, e.g. HEIC) is marked *skipped*, not retried;
- **serves the UI**: what goes on in the background in the header of every
  page (click it for details and to pause or resume), a dashboard, history of tagged photos and of failures (with
  retry), a page per photo (preview, keywords by source, add/remove,
  re-tag), keyword search, and a config page.

**Pause and quiet hours.** Pause on the dashboard holds tagging until you
press Resume, restarts included. Quiet hours do the same on a weekly
schedule, in the machine's local time, so a GPU in the room you work in
stays quiet: set `quiet_hours = ["Mon-Fri 09:00-18:00"]` under `[service]`
or on the config page. Each window is days then a time range: `Mon-Fri`,
`Sat,Sun`, `weekdays`, `weekends` or `daily`, and an end before the start
runs past midnight (`daily 23:00-07:00`). A photo already being tagged
finishes first. During quiet hours the dashboard offers **Run now**, which
tags until those quiet hours end (restarts included); the next ones apply
as usual, and **Quiet again** ends the override early.
**Libraries on a NAS.** Watching files doesn't work over SMB or NFS, so
for a library mounted from a NAS, run
[fsfeed](https://github.com/jamietre/fsfeed) on the NAS and add a
`[service.changes]` section (see `phototag-watch.example.toml`). phototag
then polls it every few minutes for changed paths, checks each against the
disk, and rescans a root when fsfeed asks. The full rescan then defaults to
weekly instead of daily. The dashboard shows the feed's last poll and any
error.

The UI has no login: put it on a trusted network or behind your own
authentication.

**The index is a cache.** Keywords live in the files; delete the index and
the next scan rebuilds it. What's lost is history: timings, errors, and
which keywords came from the model (those found on an already-tagged file
are shown as "on the file"). Settings changed on the config page are kept
in the index as overrides of the TOML file; "reset" returns to the file.

**Removing a keyword** the model added writes `phototag:rejected:<keyword>`
into the file, so re-tagging never adds it back; adding it by hand lifts the
rejection. Like the version marker, these entries are hidden in the UI.

## Version tracking

Every file `phototag-watch` tags gets a `phototag:v{version}` keyword
added alongside the content keywords, recording which `phototag-watch`
version indexed it. On later runs, a file with a marker at or above the
current version is skipped entirely (no LLM call). A file with an older
marker is also skipped by default — pass `--reindex-outdated` (with
`--backfill`) to re-tag those too. Reindexing only ever adds keywords; it
never removes anything already on the file, including keywords added by
hand.

Descriptions, whether phototag wrote them or not, are searchable in the web
UI along with the keywords, and shown on each photo's page. The model's raw
reply is kept in the index too.

## Comparing prompts and image sizes

`eval/compare.py` runs a random sample of your own photos through several
prompts and image sizes against your model server, then writes one HTML page
showing the results side by side, unlabelled, so you can pick the best one
blind. Run `python3 eval/compare.py --help` for the steps. It only reads the
photos.
