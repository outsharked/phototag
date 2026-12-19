//! The long-running service behind `--serve`: a scanner that keeps the index
//! in step with the photo roots, and a worker that tags pending files one at
//! a time. The web UI reads [`Service::status`] and calls the control methods.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, UNIX_EPOCH};

use anyhow::{Context, Result};
use tokio::sync::Notify;
use walkdir::WalkDir;

use crate::client::{ServerUnavailable, TaggerClient, UnprocessableImage};
use crate::config::{RootConfig, WatchSettings};
use crate::exif::ExifTool;
use crate::faces::{FaceRow, FaceSettings, FaceSource, NamesJob};
use crate::ignore::IgnoreRules;
use crate::index::{now, Counts, Index, ScannedFile};
use crate::pipeline::{is_phototag_keyword, merge_keywords, parse_rejected, rejected_keyword};
use crate::quiet::QuietWindow;
use crate::settings::Overrides;
use phototag_common::TagContext;

/// Settings the service runs with. Built from the TOML config; the config
/// page can change them at runtime.
#[derive(Debug, Clone)]
pub struct RuntimeSettings {
    pub roots: Vec<RootConfig>,
    pub watch: WatchSettings,
    pub scan_interval: Duration,
    pub max_attempts: i64,
    pub server_url: String,
    /// When the worker starts no new tagging (local time).
    pub quiet_hours: Vec<QuietWindow>,
    pub faces: FaceSettings,
}

#[derive(Debug, Clone, Default)]
pub struct ScanState {
    pub running: bool,
    pub last_started: Option<i64>,
    pub last_finished: Option<i64>,
    pub last_summary: Option<String>,
}

#[derive(Debug, Clone)]
pub struct CurrentFile {
    pub id: i64,
    pub path: String,
    pub started: i64,
}

/// A snapshot for the dashboard.
#[derive(Debug, Clone)]
pub struct Status {
    pub counts: Counts,
    pub paused: bool,
    /// In quiet hours: when they end ("18:00", "Mon 09:00").
    pub quiet_until: Option<String>,
    /// Quiet hours overridden with "Run now": when the override ends.
    pub quiet_override_until: Option<String>,
    pub current: Option<CurrentFile>,
    pub tagged_last_hour: i64,
    /// Tagging rate over the last hour's tags, per hour; `None` until there are enough to tell.
    pub tagged_per_hour: Option<i64>,
    pub scan: ScanState,
    pub last_worker_error: Option<String>,
    /// Set when a change feed is configured.
    pub feed: Option<crate::feed::FeedStatus>,
}

/// The rate of `count` events, the first at `first`, up to `now`, per hour: measured over the time they
/// actually span, so the first hour after a start isn't undercounted. `None` with too few to tell.
pub fn per_hour(count: i64, first: i64, now: i64) -> Option<i64> {
    let span = now - first;
    if count < 3 || span < 60 {
        return None;
    }
    Some((count - 1) * 3600 / span)
}

#[derive(Debug, Default)]
struct WorkerState {
    paused: bool,
    faces_paused: bool,
    faces_error: Option<String>,
    /// "Run now" during quiet hours: tagging goes on until this local time.
    quiet_override: Option<jiff::civil::DateTime>,
    current: Option<CurrentFile>,
    last_error: Option<String>,
    scan: ScanState,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ScanSummary {
    pub seen: u64,
    pub new_or_changed: u64,
    pub unreadable: u64,
    pub removed: u64,
}

/// The index setting that keeps a pause across restarts.
const PAUSED_KEY: &str = "paused";
/// The same for looking for faces.
const FACES_PAUSED_KEY: &str = "faces_paused";
/// The index setting that keeps a quiet-hours override ("Run now") across restarts: its end, as a
/// local date-time.
const QUIET_OVERRIDE_KEY: &str = "quiet_override_until";
/// How long "Run now" lasts when quiet hours never end (every minute of the week is quiet).
const ALWAYS_QUIET_OVERRIDE_HOURS: i64 = 24;

/// Index markers for transcribed media (video or audio): it has a subtitle sidecar, or whisper heard no speech.
pub const MARKER_SUBTITLES: &str = "subtitles";
pub const MARKER_NO_SPEECH: &str = "no-speech";
pub const MARKER_MUSIC: &str = "music";

fn plural(n: usize, word: &str) -> String {
    format!("{n} {word}{}", if n == 1 { "" } else { "s" })
}

/// What the worker did with one file.
#[derive(Debug, PartialEq, Eq)]
pub enum WorkResult {
    Idle,
    /// Quiet hours: nothing was started.
    Quiet,
    Tagged,
    Failed,
    Skipped,
}

/// What the face worker did with one file.
#[derive(Debug, PartialEq, Eq)]
pub enum FaceWork {
    Idle,
    /// Looked at; this many faces were kept.
    Found(usize),
    Skipped,
    Failed,
}

/// What the face worker did about the names in one file.
#[derive(Debug, PartialEq, Eq)]
pub enum NameWork {
    Idle,
    Written,
    /// The file isn't what the index knows: nothing was written.
    Changed,
    /// The photo is being tagged or edited: later.
    Busy,
    Failed,
}

/// A lock for each file, as tagging keeps one for as long as the model takes: the other photos
/// shouldn't have to wait for that.
#[derive(Default)]
struct FileLocks(Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>);

impl FileLocks {
    fn of(&self, path: &Path) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.0.lock().unwrap();
        // Those nobody holds or waits for.
        locks.retain(|_, l| Arc::strong_count(l) > 1);
        locks.entry(path.to_path_buf()).or_default().clone()
    }

    async fn lock(&self, path: &Path) -> tokio::sync::OwnedMutexGuard<()> {
        self.of(path).lock_owned().await
    }

    /// `None` if somebody has it.
    fn try_lock(&self, path: &Path) -> Option<tokio::sync::OwnedMutexGuard<()>> {
        self.of(path).try_lock_owned().ok()
    }
}

pub struct Service {
    pub index: Arc<Index>,
    exif: ExifTool,
    /// From the TOML config; UI overrides apply on top.
    base: RuntimeSettings,
    settings: Mutex<RuntimeSettings>,
    state: Mutex<WorkerState>,
    wake_worker: Notify,
    wake_scanner: Notify,
    wake_faces: Notify,
    /// The examples changed since faces were last matched.
    rematch_wanted: AtomicBool,
    /// Held while matching or grouping all faces, which are slow and shouldn't overlap.
    match_lock: tokio::sync::Mutex<()>,
    last_scan_id: AtomicI64,
    /// Held across every read-modify-write of a photo's metadata (tagging, names
    /// and UI edits), so they can't interleave and drop each other's changes.
    write_locks: FileLocks,
    feed: Mutex<Option<crate::feed::FeedStatus>>,
}

impl Service {
    /// `settings` come from the TOML; overrides saved from the UI are loaded
    /// from the index and applied on top.
    pub fn new(
        index: Arc<Index>,
        exif: ExifTool,
        settings: RuntimeSettings,
        paused: bool,
    ) -> Arc<Service> {
        let effective = match Overrides::load(&index) {
            Ok(o) => o.apply(&settings),
            Err(e) => {
                tracing::warn!("ignoring saved settings: {e:#}");
                settings.clone()
            }
        };
        // A pause from the UI lasts until Resume, across restarts.
        let paused = paused
            || matches!(
                index.get_setting(PAUSED_KEY),
                Ok(Some(serde_json::Value::Bool(true)))
            );
        let faces_paused = matches!(
            index.get_setting(FACES_PAUSED_KEY),
            Ok(Some(serde_json::Value::Bool(true)))
        );
        let quiet_override = match index.get_setting(QUIET_OVERRIDE_KEY) {
            Ok(Some(serde_json::Value::String(s))) => s.parse().ok(),
            _ => None,
        };
        Arc::new(Service {
            index,
            exif,
            base: settings,
            settings: Mutex::new(effective),
            state: Mutex::new(WorkerState {
                paused,
                faces_paused,
                quiet_override,
                ..Default::default()
            }),
            wake_worker: Notify::new(),
            wake_scanner: Notify::new(),
            wake_faces: Notify::new(),
            rematch_wanted: AtomicBool::new(false),
            match_lock: tokio::sync::Mutex::new(()),
            last_scan_id: AtomicI64::new(0),
            write_locks: FileLocks::default(),
            feed: Mutex::new(None),
        })
    }

    pub fn settings(&self) -> RuntimeSettings {
        self.settings.lock().unwrap().clone()
    }

    /// The settings from the TOML config, before UI overrides.
    pub fn base_settings(&self) -> &RuntimeSettings {
        &self.base
    }

    /// Switches to `s` now. A change of what's covered (roots,
    /// extensions, ignore patterns) starts a scan.
    pub fn set_settings(&self, s: RuntimeSettings) {
        let rescan = {
            let mut cur = self.settings.lock().unwrap();
            let rescan = cur.roots != s.roots
                || cur.watch.extensions != s.watch.extensions
                || cur.watch.media_extensions != s.watch.media_extensions
                || cur.watch.ignore != s.watch.ignore;
            *cur = s;
            rescan
        };
        if rescan {
            self.wake_scanner.notify_one();
        }
    }

    /// Saves `s` as overrides of the TOML config and switches to it.
    pub fn save_settings(&self, s: RuntimeSettings) -> Result<()> {
        Overrides::diff(&self.base, &s).save(&self.index)?;
        self.index.log_event(None, "settings changed", None)?;
        self.set_settings(s);
        // Quiet hours may have just ended.
        self.wake_worker.notify_one();
        // New thresholds count for faces still without a name.
        self.rematch_wanted.store(true, Ordering::SeqCst);
        self.wake_faces.notify_one();
        Ok(())
    }

    fn state(&self) -> std::sync::MutexGuard<'_, WorkerState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn status(&self) -> Result<Status> {
        let counts = self.index.counts()?;
        let t = now();
        let (tagged_last_hour, first) = self.index.events_window("tagged", t - 3600)?;
        let tagged_per_hour = first.and_then(|f| per_hour(tagged_last_hour, f, t));
        let at = jiff::Zoned::now().datetime();
        let quiet_until = self.quiet_state(at);
        let quiet_override_until = self.quiet_override_at(at);
        let st = self.state();
        Ok(Status {
            counts,
            paused: st.paused,
            quiet_until,
            quiet_override_until,
            current: st.current.clone(),
            tagged_last_hour,
            tagged_per_hour,
            scan: st.scan.clone(),
            last_worker_error: st.last_error.clone(),
            feed: self.feed.lock().unwrap().clone(),
        })
    }

    /// Updates the change feed's dashboard status.
    pub fn update_feed_status(&self, f: impl FnOnce(&mut crate::feed::FeedStatus)) {
        let mut g = self.feed.lock().unwrap();
        f(g.get_or_insert_with(Default::default));
    }

    /// Pauses the worker until [`Service::resume`], restarts included. A file already being tagged
    /// finishes first.
    pub fn pause(&self) {
        self.state().paused = true;
        if let Err(e) = self
            .index
            .set_setting(PAUSED_KEY, &serde_json::Value::Bool(true))
        {
            tracing::warn!("pause won't survive a restart: {e:#}");
        }
        let _ = self.index.log_event(None, "paused", None);
    }

    pub fn resume(&self) {
        self.state().paused = false;
        if let Err(e) = self.index.delete_setting(PAUSED_KEY) {
            tracing::warn!("a restart may pause again: {e:#}");
        }
        let _ = self.index.log_event(None, "resumed", None);
        self.wake_worker.notify_one();
    }

    /// "Run now": tag through the quiet hours in effect at local time `at`, until they end (so the
    /// next quiet hours apply as usual). Kept across restarts. Does nothing outside quiet hours.
    pub fn override_quiet(&self, at: jiff::civil::DateTime) {
        let windows = self.settings().quiet_hours;
        if !crate::quiet::is_quiet(&windows, at) {
            return;
        }
        let until = crate::quiet::quiet_until(&windows, at).unwrap_or_else(|| {
            at.checked_add(jiff::Span::new().hours(ALWAYS_QUIET_OVERRIDE_HOURS))
                .unwrap_or(at)
        });
        self.state().quiet_override = Some(until);
        if let Err(e) = self.index.set_setting(
            QUIET_OVERRIDE_KEY,
            &serde_json::Value::String(until.to_string()),
        ) {
            tracing::warn!("the quiet-hours override won't survive a restart: {e:#}");
        }
        let _ = self.index.log_event(None, "quiet hours overridden", None);
        self.wake_worker.notify_one();
    }

    /// Ends a "Run now" override early: quiet hours apply again.
    pub fn end_quiet_override(&self) {
        self.state().quiet_override = None;
        if let Err(e) = self.index.delete_setting(QUIET_OVERRIDE_KEY) {
            tracing::warn!("a restart may bring the quiet-hours override back: {e:#}");
        }
        let _ = self
            .index
            .log_event(None, "quiet hours override ended", None);
    }

    /// A "Run now" override in effect at local time `at`: when it ends, as shown on the dashboard.
    /// One that has run out is forgotten.
    pub fn quiet_override_at(&self, at: jiff::civil::DateTime) -> Option<String> {
        let until = self.state().quiet_override?;
        if at < until {
            return Some(crate::quiet::describe_end(at, until));
        }
        self.state().quiet_override = None;
        let _ = self.index.delete_setting(QUIET_OVERRIDE_KEY);
        None
    }

    /// Asks the scheduler for a scan now (ignored if one is running).
    pub fn request_scan(&self) {
        self.wake_scanner.notify_one();
    }

    /// Wakes the worker, e.g. after a retry or re-tag request.
    pub fn poke_worker(&self) {
        self.wake_worker.notify_one();
    }

    fn next_scan_id(&self) -> i64 {
        // Unique and increasing, even for two scans in the same second.
        let t = now();
        let prev = self.last_scan_id.load(Ordering::SeqCst);
        let id = t.max(prev + 1);
        self.last_scan_id.store(id, Ordering::SeqCst);
        id
    }

    /// Walks every root, updating the index. Files whose size and mtime are
    /// unchanged since the last scan are not read again. A root that is
    /// missing or can't be listed is left alone (not pruned), so an
    /// unmounted share doesn't empty the index.
    pub async fn scan_all(&self) -> Result<ScanSummary> {
        {
            let mut st = self.state();
            if st.scan.running {
                return Ok(ScanSummary::default());
            }
            st.scan.running = true;
            st.scan.last_started = Some(now());
        }
        let result = self.scan_inner().await;
        let mut st = self.state();
        st.scan.running = false;
        st.scan.last_finished = Some(now());
        st.scan.last_summary = Some(match &result {
            Ok(s) => format!(
                "{} files, {} new or changed, {} unreadable, {} removed",
                s.seen, s.new_or_changed, s.unreadable, s.removed
            ),
            Err(e) => format!("scan failed: {e:#}"),
        });
        drop(st);
        if let Ok(s) = &result {
            if s.new_or_changed > 0 {
                self.wake_worker.notify_one();
                self.wake_faces.notify_one();
            }
        }
        let _ = self
            .index
            .log_event(None, "scan", self.state().scan.last_summary.as_deref());
        result
    }

    async fn scan_inner(&self) -> Result<ScanSummary> {
        let settings = self.settings();
        let scan_id = self.next_scan_id();
        let mut summary = ScanSummary::default();
        let rules = compile(&settings.watch)?;
        for root in &settings.roots {
            let listing = list_dir(
                root.path.clone(),
                root.path.clone(),
                settings.watch.clone(),
                rules.clone(),
            )
            .await?;
            let files = match listing {
                Ok(files) => files,
                Err(e) => {
                    tracing::warn!(root = %root.name, "not scanning root: {e:#}");
                    let _ = self.index.log_event(
                        None,
                        "scan",
                        Some(&format!("root {} skipped: {e:#}", root.name)),
                    );
                    continue;
                }
            };
            for (path, size, mtime) in files {
                self.index_found(&root.name, &path, size, mtime, scan_id, &mut summary)
                    .await?;
            }
            summary.removed += self.index.prune_unseen(&root.name, scan_id)? as u64;
        }
        let names: Vec<&str> = settings.roots.iter().map(|r| r.name.as_str()).collect();
        summary.removed += self.index.prune_other_roots(&names)? as u64;
        Ok(summary)
    }

    /// Records one file found on disk: unchanged files (same size and mtime)
    /// are only marked seen; others have their keywords read and are queued.
    async fn index_found(
        &self,
        root: &str,
        path: &Path,
        size: u64,
        mtime: i64,
        scan_id: i64,
        summary: &mut ScanSummary,
    ) -> Result<()> {
        summary.seen += 1;
        let Some(path_str) = path.to_str() else {
            tracing::warn!(path = %path.display(), "skipping non-UTF-8 path");
            return Ok(());
        };
        if self
            .index
            .touch_if_unchanged(path_str, size, mtime, scan_id)?
        {
            return Ok(());
        }
        summary.new_or_changed += 1;
        if self.settings().watch.is_media(path) {
            // Never opened here: video or audio is done when it has subtitles.
            let words = crate::media::read_sidecar_text(path);
            self.index.upsert_scanned(
                &ScannedFile {
                    path: path_str,
                    root,
                    size,
                    mtime,
                    keywords: &[],
                    description: words.as_deref(),
                    marker: words.as_ref().map(|_| MARKER_SUBTITLES),
                },
                scan_id,
            )?;
            return Ok(());
        }
        let (meta, error) = match self.exif.read_meta(path).await {
            Ok(m) => (m, None),
            Err(e) => (crate::exif::FileMeta::default(), Some(e)),
        };
        let id = self.index.upsert_scanned(
            &ScannedFile {
                path: path_str,
                root,
                size,
                mtime,
                keywords: &meta.keywords,
                description: meta.description.as_deref(),
                marker: None,
            },
            scan_id,
        )?;
        if let Some(e) = error {
            summary.unreadable += 1;
            self.index
                .mark_skipped(id, &format!("can't read metadata: {e:#}"))?;
        }
        Ok(())
    }

    /// The folder `path` is in, relative to the library root holding it (the context the model
    /// gets). `None` for a file directly in a root, or outside every root.
    fn folder_of(&self, path: &Path) -> Option<String> {
        let dir = path.parent()?;
        self.settings().roots.iter().find_map(|r| {
            let rel = dir.strip_prefix(&r.path).ok()?;
            let rel = rel.to_str()?;
            (!rel.is_empty()).then(|| rel.to_string())
        })
    }

    fn root_config(&self, name: &str) -> Option<(RootConfig, WatchSettings)> {
        let s = self.settings();
        let root = s.roots.iter().find(|r| r.name == name)?.clone();
        Some((root, s.watch))
    }

    /// Re-checks one file (relative to a root) after a change notification:
    /// indexes it if it's new or changed, drops it if it's gone.
    pub async fn scan_file(&self, root: &str, rel: &str) -> Result<ScanSummary> {
        let mut summary = ScanSummary::default();
        let Some((cfg, watch)) = self.root_config(root) else {
            anyhow::bail!("no root named {root}");
        };
        let path = cfg.path.join(rel);
        if !watch.matches_extension(&path) || compile(&watch)?.is_ignored(Path::new(rel), false) {
            return Ok(summary);
        }
        match stat(&path) {
            Ok((size, mtime)) if path.is_file() => {
                let scan_id = self.next_scan_id();
                self.index_found(root, &path, size, mtime, scan_id, &mut summary)
                    .await?;
            }
            _ => {
                if let Some(p) = path.to_str() {
                    summary.removed += self.index.remove_path(p)? as u64;
                }
            }
        }
        if summary.new_or_changed > 0 {
            self.wake_worker.notify_one();
            self.wake_faces.notify_one();
        }
        Ok(summary)
    }

    /// Scans a directory (relative to a root) and everything under it,
    /// dropping indexed files there that no longer exist. A directory that's
    /// gone drops its whole subtree.
    pub async fn scan_subtree(&self, root: &str, rel: &str) -> Result<ScanSummary> {
        let mut summary = ScanSummary::default();
        let Some((cfg, watch)) = self.root_config(root) else {
            anyhow::bail!("no root named {root}");
        };
        let rules = compile(&watch)?;
        if rules.is_ignored(Path::new(rel), true) {
            return Ok(summary);
        }
        let dir = cfg.path.join(rel);
        let Some(dir_str) = dir.to_str().map(str::to_string) else {
            return Ok(summary);
        };
        if !dir.is_dir() {
            summary.removed += self.index.remove_under(&dir_str)? as u64;
            return Ok(summary);
        }
        let scan_id = self.next_scan_id();
        let files = list_dir(cfg.path.clone(), dir.clone(), watch, rules).await??;
        for (path, size, mtime) in files {
            self.index_found(root, &path, size, mtime, scan_id, &mut summary)
                .await?;
        }
        summary.removed += self.index.prune_unseen_under(&dir_str, scan_id)? as u64;
        if summary.new_or_changed > 0 {
            self.wake_worker.notify_one();
            self.wake_faces.notify_one();
        }
        Ok(summary)
    }

    /// Forgets a file or directory (relative to a root) that was removed.
    pub fn forget(&self, root: &str, rel: &str, is_dir: bool) -> Result<u64> {
        let Some((cfg, _)) = self.root_config(root) else {
            anyhow::bail!("no root named {root}");
        };
        let path = cfg.path.join(rel);
        let Some(p) = path.to_str() else { return Ok(0) };
        let n = if is_dir {
            self.index.remove_under(p)?
        } else {
            self.index.remove_path(p)?
        };
        Ok(n as u64)
    }

    /// A full scan that starts after any scan already running, so it sees
    /// everything up to now (scan_all returns at once if one is running).
    pub async fn scan_all_fresh(&self) -> Result<ScanSummary> {
        while self.state().scan.running {
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        self.scan_all().await
    }

    /// Tags the next queued file, if any.
    /// In quiet hours at local time `at`: when they end, as shown on the dashboard.
    pub fn quiet_state(&self, at: jiff::civil::DateTime) -> Option<String> {
        let windows = self.settings().quiet_hours;
        if !crate::quiet::is_quiet(&windows, at) || self.quiet_override_at(at).is_some() {
            return None;
        }
        Some(match crate::quiet::quiet_until(&windows, at) {
            Some(end) => crate::quiet::describe_end(at, end),
            None => "never: every hour of the week is quiet".into(),
        })
    }

    pub async fn work_one(&self) -> Result<WorkResult> {
        if self.quiet_state(jiff::Zoned::now().datetime()).is_some() {
            return Ok(WorkResult::Quiet);
        }
        let settings = self.settings();
        let Some((id, path)) = self
            .index
            .next_pending(1, settings.max_attempts)?
            .into_iter()
            .next()
        else {
            return Ok(WorkResult::Idle);
        };
        // Queued before the ignore patterns changed, and no scan has dropped it yet: don't write to it.
        let rules = compile(&settings.watch)?;
        let ignored = |r: &RootConfig| rules.is_ignored_under(&r.path, Path::new(&path), false);
        if settings.roots.iter().any(ignored) {
            self.index.remove_path(&path)?;
            return Ok(WorkResult::Skipped);
        }
        self.state().current = Some(CurrentFile {
            id,
            path: path.clone(),
            started: now(),
        });
        let client = TaggerClient::new(settings.server_url.clone());
        let started = Instant::now();
        let outcome = if settings.watch.is_media(Path::new(&path)) {
            self.transcribe_file(id, Path::new(&path), &client).await
        } else {
            self.tag_file(id, Path::new(&path), &client).await
        };
        let ms = started.elapsed().as_millis() as i64;
        self.state().current = None;
        match outcome {
            Ok(()) => Ok(WorkResult::Tagged),
            Err(e) if e.downcast_ref::<UnprocessableImage>().is_some() => {
                self.index.mark_skipped(id, &format!("{e:#}"))?;
                Ok(WorkResult::Skipped)
            }
            Err(e) => {
                tracing::warn!(path, "tagging failed: {e:#}");
                self.index.mark_failed(id, &format!("{e:#}"), ms)?;
                self.state().last_error = Some(format!("{path}: {e:#}"));
                Ok(WorkResult::Failed)
            }
        }
    }

    /// The speech in a video or audio file into a `.srt` sidecar. Too short, silent, or already subtitled: no
    /// request. No speech, or an audio file that is music: recorded in the index, no sidecar. Video is
    /// transcribed whatever it sounds like, since home videos often have music playing.
    async fn transcribe_file(&self, id: i64, path: &Path, client: &TaggerClient) -> Result<()> {
        let started = Instant::now();
        if let Some(words) = crate::media::read_sidecar_text(path) {
            self.index.mark_transcribed(
                id,
                MARKER_SUBTITLES,
                Some(&words),
                0,
                "already has subtitles",
            )?;
            return Ok(());
        }
        let probe = crate::media::probe(path)
            .await
            .map_err(|e| UnprocessableImage(format!("{e:#}")))?;
        if !probe.has_audio {
            return Err(UnprocessableImage("no sound".into()).into());
        }
        if probe.seconds < crate::media::MIN_SECONDS {
            return Err(UnprocessableImage(format!(
                "too short to transcribe ({:.1} s)",
                probe.seconds
            ))
            .into());
        }
        let wav = crate::media::extract_wav(path, &std::env::temp_dir().join("phototag")).await?;
        let t = client.transcribe(wav, !probe.has_video).await?;
        let ms = started.elapsed().as_millis() as i64;
        let lang = t.language.as_deref().unwrap_or("unknown language");
        match &t.srt {
            Some(srt) => {
                // Under the lock keyword edits use, like every write next to the photos.
                let _guard = self.write_locks.lock(path).await;
                let written = crate::media::write_sidecar(path, srt).await?;
                // One appeared in the meantime: it wins, and its words are what's searched.
                let words = if written {
                    t.text.clone()
                } else {
                    crate::media::read_sidecar_text(path).unwrap_or_default()
                };
                let detail = format!(
                    "{} in {:.0} s of {lang}{}",
                    plural(words.lines().count(), "line"),
                    probe.seconds,
                    if written {
                        ""
                    } else {
                        "; kept the subtitles already there"
                    }
                );
                self.index
                    .mark_transcribed(id, MARKER_SUBTITLES, Some(&words), ms, &detail)?;
                tracing::info!(path = %path.display(), ms, "transcribed: {detail}");
            }
            None if t.music => {
                let detail = format!("music ({:.0} s), not transcribed", probe.seconds);
                self.index
                    .mark_transcribed(id, MARKER_MUSIC, None, ms, &detail)?;
                tracing::info!(path = %path.display(), ms, "{detail}");
            }
            None => {
                let detail = format!("no speech in {:.0} s", probe.seconds);
                self.index
                    .mark_transcribed(id, MARKER_NO_SPEECH, None, ms, &detail)?;
                tracing::info!(path = %path.display(), ms, "{detail}");
            }
        }
        Ok(())
    }

    async fn tag_file(&self, id: i64, path: &Path, client: &TaggerClient) -> Result<()> {
        let started = Instant::now();
        let _guard = self.write_locks.lock(path).await;
        let meta = self.exif.read_meta(path).await?;
        let ctx = TagContext {
            folder: self.folder_of(path),
            taken: meta.taken.clone(),
        };
        let tagged = client.tag_image(path, &ctx).await?;
        let merged = merge_keywords(&meta.keywords, &tagged.keywords);
        // The caption goes in only when the photo has no description: never over someone's own.
        let new_description = match (&meta.description, &tagged.caption) {
            (None, Some(c)) => Some(c.as_str()),
            _ => None,
        };
        self.exif.write_tags(path, &merged, new_description).await?;
        let ms = started.elapsed().as_millis() as i64;
        let description = meta.description.as_deref().or(new_description);
        self.index.mark_tagged(
            id,
            &merged,
            &tagged.keywords,
            ms,
            description,
            tagged.raw.as_deref(),
        )?;
        if let Ok((size, mtime)) = stat(path) {
            self.index.update_stat(id, size, mtime)?;
        }
        tracing::info!(path = %path.display(), keywords = ?tagged.keywords, caption = tagged.caption.as_deref().unwrap_or(""), ms, "tagged");
        Ok(())
    }

    /// Adds a keyword from the UI. It goes to the file first, then the index
    /// (as `user`); a rejection of the same keyword is lifted.
    pub async fn add_keyword(&self, id: i64, keyword: &str) -> Result<()> {
        let keyword = keyword.trim();
        if keyword.is_empty() {
            anyhow::bail!("keyword is empty");
        }
        if keyword.contains(['\n', '\r', ',']) {
            anyhow::bail!("a keyword can't contain commas or line breaks");
        }
        if is_phototag_keyword(keyword) || keyword.to_lowercase().starts_with("phototag:") {
            anyhow::bail!("keywords starting with phototag: are reserved");
        }
        self.edit(
            id,
            &format!("added {keyword}"),
            &[keyword.to_string()],
            |kws| {
                let lower = keyword.to_lowercase();
                kws.retain(|k| parse_rejected(k).map(|r| r.to_lowercase()) != Some(lower.clone()));
                if !kws.iter().any(|k| k.to_lowercase() == lower) {
                    kws.push(keyword.to_string());
                }
            },
        )
        .await
    }

    /// Removes a keyword from the UI. A keyword the model added is recorded
    /// as rejected in the file, so re-tagging doesn't bring it back.
    pub async fn remove_keyword(&self, id: i64, keyword: &str) -> Result<()> {
        let lower = keyword.trim().to_lowercase();
        // The name of somebody in the photo: then it isn't them, and the face loses its name too.
        let theirs = |f: &FaceRow| {
            f.source != Some(FaceSource::Suggested)
                && f.person.as_ref().is_some_and(|p| p.to_lowercase() == lower)
        };
        let faces: Vec<i64> = self
            .index
            .faces_in(id)?
            .iter()
            .filter(|f| theirs(f))
            .map(|f| f.id)
            .collect();
        if !faces.is_empty() {
            self.index.reject_faces(&faces)?;
            self.write_names_in(id).await?;
            self.rematch_wanted.store(true, Ordering::SeqCst);
            self.wake_faces.notify_one();
        }
        let has = |k: &crate::index::Keyword| k.keyword.to_lowercase() == lower;
        let keywords = self.index.file(id)?.context("no such file")?.keywords;
        if !faces.is_empty() && !keywords.iter().any(has) {
            return Ok(());
        }
        let from_ai = keywords
            .iter()
            .any(|k| has(k) && k.source == crate::index::Source::Ai);
        let detail = if from_ai {
            format!("rejected {keyword}")
        } else {
            format!("removed {keyword}")
        };
        self.edit(id, &detail, &[], |kws| {
            kws.retain(|k| is_phototag_keyword(k) || k.to_lowercase() != lower);
            if from_ai {
                let rejection = rejected_keyword(&lower);
                if !kws.contains(&rejection) {
                    kws.push(rejection);
                }
            }
        })
        .await
    }

    /// Every keyword on a file, phototag bookkeeping included.
    pub async fn read_file_keywords(&self, path: &Path) -> Result<Vec<String>> {
        self.exif.read_keywords(path).await
    }

    /// Queues a file to be tagged again, ahead of everything else. Additive:
    /// keywords are only ever added, and rejected ones stay out.
    pub fn retag(&self, id: i64) -> Result<()> {
        self.index.request_retag(id)?;
        self.index.log_event(Some(id), "retag requested", None)?;
        self.wake_worker.notify_one();
        Ok(())
    }

    /// Read-modify-write of a file's keywords: the file is written first and
    /// the index only after that succeeds.
    async fn edit(
        &self,
        id: i64,
        detail: &str,
        added: &[String],
        change: impl FnOnce(&mut Vec<String>),
    ) -> Result<()> {
        let file = self.index.file(id)?.context("no such file")?;
        let path = PathBuf::from(&file.path);
        let _guard = self.write_locks.lock(&path).await;
        let mut keywords = self.exif.read_keywords(&path).await?;
        change(&mut keywords);
        self.exif.write_keywords(&path, &keywords).await?;
        self.index.set_keywords(id, &keywords, added, detail)?;
        if let Ok((size, mtime)) = stat(&path) {
            self.index.update_stat(id, size, mtime)?;
        }
        Ok(())
    }

    /// The worker loop: tags files while not paused; sleeps when the queue is
    /// empty until woken (scan found files, retry, resume) or a minute passes.
    /// Backs off after failures so an unreachable server doesn't burn every
    /// file's attempts in seconds.
    pub async fn run_worker(self: Arc<Self>) {
        let mut consecutive_failures = 0u32;
        let mut was_quiet = false;
        loop {
            if self.state().paused {
                self.wake_worker.notified().await;
                continue;
            }
            let result = self.work_one().await;
            let quiet = matches!(result, Ok(WorkResult::Quiet));
            if quiet != was_quiet {
                let _ = self.index.log_event(
                    None,
                    if quiet {
                        "quiet hours"
                    } else {
                        "quiet hours ended"
                    },
                    None,
                );
                was_quiet = quiet;
            }
            match result {
                Ok(WorkResult::Quiet) => {
                    // Checked every half minute; saving settings wakes it sooner.
                    let _ =
                        tokio::time::timeout(Duration::from_secs(30), self.wake_worker.notified())
                            .await;
                }
                Ok(WorkResult::Idle) => {
                    consecutive_failures = 0;
                    let _ =
                        tokio::time::timeout(Duration::from_secs(60), self.wake_worker.notified())
                            .await;
                }
                Ok(WorkResult::Failed) => {
                    consecutive_failures += 1;
                    let wait = if consecutive_failures >= 5 { 60 } else { 5 };
                    tokio::time::sleep(Duration::from_secs(wait)).await;
                }
                Ok(_) => consecutive_failures = 0,
                Err(e) => {
                    tracing::error!("worker error: {e:#}");
                    self.state().last_error = Some(format!("{e:#}"));
                    tokio::time::sleep(Duration::from_secs(10)).await;
                }
            }
        }
    }

    /// Looks for faces in the next photo. Fails only when phototag-server or the index is the problem.
    pub async fn find_faces_in_one(self: &Arc<Self>) -> Result<FaceWork> {
        let settings = self.settings();
        let Some(job) = self.index.next_face_job(settings.max_attempts)? else {
            return Ok(FaceWork::Idle);
        };
        let path = Path::new(&job.path);
        let rules = compile(&settings.watch)?;
        let ignored = |r: &RootConfig| rules.is_ignored_under(&r.path, path, false);
        if !settings.watch.is_photo(path) || settings.roots.iter().any(ignored) {
            self.index.skip_faces(job.id)?;
            return Ok(FaceWork::Skipped);
        }
        let client = TaggerClient::new(settings.server_url.clone());
        let found = async {
            let image = tokio::fs::read(path).await.context("reading the photo")?;
            let found = client.find_faces(image).await?;
            Ok::<_, anyhow::Error>((found, self.exif.read_people(path).await?))
        };
        let (found, people) = match found.await {
            Ok(f) => f,
            Err(e) if e.is::<ServerUnavailable>() => return Err(e),
            Err(e) => {
                let unreadable = e.is::<UnprocessableImage>();
                tracing::warn!(path = job.path, "looking for faces failed: {e:#}");
                self.index
                    .faces_failed(job.id, &format!("{e:#}"), unreadable)?;
                return Ok(if unreadable {
                    FaceWork::Skipped
                } else {
                    FaceWork::Failed
                });
            }
        };
        let svc = self.clone();
        let kept = tokio::task::spawn_blocking(move || {
            // If they disagree about which way up the photo is, the names in it can't be placed.
            let people = (people.upright_size() == (found.width, found.height)).then_some(&people);
            svc.index.store_faces(&job, &found, people, &settings.faces)
        })
        .await??;
        // `None`: the file changed meanwhile and is still queued.
        Ok(kept.map_or(FaceWork::Skipped, FaceWork::Found))
    }

    /// Writes the names of the people in the next photo that doesn't have them yet into its file.
    pub async fn write_names_to_one(&self) -> Result<NameWork> {
        let settings = self.settings();
        let Some(job) = self.index.next_names_job(settings.max_attempts, None)? else {
            return Ok(NameWork::Idle);
        };
        let Some(_guard) = self.write_locks.try_lock(Path::new(&job.file.path)) else {
            return Ok(NameWork::Busy);
        };
        match self.write_names(&job, &settings).await {
            Ok(work) => Ok(work),
            Err(e) => {
                tracing::warn!(path = job.file.path, "writing names failed: {e:#}");
                self.index.names_failed(job.file.id, &format!("{e:#}"))?;
                Ok(NameWork::Failed)
            }
        }
    }

    /// With the file's lock held.
    async fn write_names(&self, job: &NamesJob, settings: &RuntimeSettings) -> Result<NameWork> {
        let (id, path) = (job.file.id, Path::new(&job.file.path));
        let rules = compile(&settings.watch)?;
        let ignored = |r: &RootConfig| rules.is_ignored_under(&r.path, path, false);
        if settings.roots.iter().any(ignored) {
            anyhow::bail!("the file is ignored now");
        }
        let (size, mtime) = stat(path)?;
        if !job.file.is_current(size, mtime) {
            // Tagged meanwhile, or changed by someone else: then it's read again before anything
            // is written over it.
            let file = self.index.file(id)?.context("no such file")?;
            if (file.size, file.mtime) != (size, mtime) {
                let mut summary = ScanSummary::default();
                let scan = self.next_scan_id();
                self.index_found(&file.root, path, size, mtime, scan, &mut summary)
                    .await?;
            }
            return Ok(NameWork::Changed);
        }
        let people = self.exif.read_people(path).await?;
        if people.upright_size() != job.upright_size {
            anyhow::bail!("can't tell which way up the photo is");
        }
        let root = &settings.faces.people_root;
        let edit = people.edit(&job.changes, root, &job.ours);
        self.exif.write_people(path, &edit, root).await?;
        let (size, mtime) = stat(path)?;
        self.index.update_stat(id, size, mtime)?;
        self.index
            .names_written(job, &edit.keywords_after(&people.keywords))?;
        Ok(NameWork::Written)
    }

    /// Writes the names in one photo now, for somebody looking at it.
    pub async fn write_names_in(&self, file: i64) -> Result<()> {
        let settings = self.settings();
        for _ in 0..3 {
            let Some(job) = self.index.next_names_job(i64::MAX, Some(file))? else {
                return Ok(());
            };
            let _guard = self.write_locks.lock(Path::new(&job.file.path)).await;
            if let Err(e) = self.write_names(&job, &settings).await {
                self.index.names_failed(file, &format!("{e:#}"))?;
                return Err(e);
            }
        }
        Ok(())
    }

    /// To be called after faces were named, rejected, ignored or restored: matches the others
    /// again, and has the names written. Returns when that's done or after a moment, whichever
    /// comes first; it goes on in the background.
    pub async fn faces_changed(self: &Arc<Self>) {
        self.rematch_wanted.store(true, Ordering::SeqCst);
        let svc = self.clone();
        let matching = tokio::spawn(async move {
            svc.rematch_if_wanted().await;
            svc.wake_faces.notify_one();
        });
        let _ = tokio::time::timeout(Duration::from_millis(700), matching).await;
    }

    async fn rematch_if_wanted(self: &Arc<Self>) {
        let _guard = self.match_lock.lock().await;
        if !self.rematch_wanted.swap(false, Ordering::SeqCst) {
            return;
        }
        let svc = self.clone();
        self.log_matching(move || svc.index.rematch_faces(&svc.settings().faces).map(drop))
            .await;
    }

    /// Matches and groups all faces, once there are no more photos to look at.
    async fn regroup(self: &Arc<Self>) {
        self.rematch_wanted.store(true, Ordering::SeqCst);
        self.rematch_if_wanted().await;
        let _guard = self.match_lock.lock().await;
        let svc = self.clone();
        self.log_matching(move || svc.index.regroup_faces()).await;
    }

    async fn log_matching(&self, f: impl FnOnce() -> Result<()> + Send + 'static) {
        match tokio::task::spawn_blocking(f).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => tracing::error!("matching faces: {e:#}"),
            Err(e) => tracing::error!("matching faces: {e}"),
        }
    }

    /// Stops looking for faces until [`Service::resume_faces`], restarts included. Names given
    /// meanwhile are still written.
    pub fn pause_faces(&self) -> Result<()> {
        self.state().faces_paused = true;
        self.index
            .set_setting(FACES_PAUSED_KEY, &serde_json::Value::Bool(true))
    }

    pub fn resume_faces(&self) -> Result<()> {
        self.state().faces_paused = false;
        self.wake_faces.notify_one();
        self.index.delete_setting(FACES_PAUSED_KEY)
    }

    /// Whether looking for faces is paused, and what last went wrong with it.
    pub fn faces_state(&self) -> (bool, Option<String>) {
        let st = self.state();
        (st.faces_paused, st.faces_error.clone())
    }

    /// The face worker loop: goes through the photos in the background, whatever the quiet hours or
    /// a pause of the tagging, as it doesn't use the GPU. Does nothing while faces are turned off.
    pub async fn run_face_worker(self: Arc<Self>) {
        let mut consecutive_failures = 0u32;
        let mut found_some = false;
        let mut names_failed = 0u32;
        let mut names_after = None;
        loop {
            if !self.settings().faces.enabled {
                self.wake_faces.notified().await;
                continue;
            }
            self.rematch_if_wanted().await;
            if names_after.is_none_or(|t| t <= std::time::Instant::now()) {
                match self.write_names_to_one().await {
                    Ok(NameWork::Idle | NameWork::Busy) => {}
                    Ok(NameWork::Failed) => {
                        // Several in a row: the photos are probably out of reach for now. Don't
                        // use up everyone's attempts.
                        names_failed += 1;
                        if names_failed >= 5 {
                            let wait = Duration::from_secs(60);
                            names_after = Some(std::time::Instant::now() + wait);
                        }
                        continue;
                    }
                    Ok(_) => {
                        names_failed = 0;
                        names_after = None;
                        continue;
                    }
                    Err(e) => tracing::error!("writing names: {e:#}"),
                }
            }
            if self.state().faces_paused {
                let wait = Duration::from_secs(60);
                let _ = tokio::time::timeout(wait, self.wake_faces.notified()).await;
                continue;
            }
            let found = self.find_faces_in_one().await;
            match &found {
                Ok(FaceWork::Failed) => {}
                Ok(_) => self.state().faces_error = None,
                Err(e) => self.state().faces_error = Some(format!("{e:#}")),
            }
            let wait = match found {
                Ok(work @ (FaceWork::Found(_) | FaceWork::Skipped)) => {
                    found_some |= matches!(work, FaceWork::Found(1..));
                    consecutive_failures = 0;
                    continue;
                }
                Ok(FaceWork::Idle) if found_some => {
                    found_some = false;
                    self.regroup().await;
                    continue;
                }
                Ok(FaceWork::Idle) => 60,
                Ok(FaceWork::Failed) => {
                    consecutive_failures += 1;
                    if consecutive_failures >= 5 {
                        60
                    } else {
                        5
                    }
                }
                Err(e) => {
                    tracing::warn!("{e:#}");
                    60
                }
            };
            let wait = Duration::from_secs(wait);
            let _ = tokio::time::timeout(wait, self.wake_faces.notified()).await;
        }
    }

    /// The scan scheduler: scans at start, then every `scan_interval` or when
    /// asked.
    pub async fn run_scheduler(self: Arc<Self>) {
        loop {
            if let Err(e) = self.scan_all().await {
                tracing::error!("scan failed: {e:#}");
            }
            let interval = self.settings().scan_interval;
            let _ = tokio::time::timeout(interval, self.wake_scanner.notified()).await;
        }
    }
}

fn compile(watch: &WatchSettings) -> Result<IgnoreRules> {
    watch
        .ignore_rules()
        .map_err(|e| anyhow::anyhow!(e.join("; ")))
}

/// Lists the matching files in `dir` (`root` or a folder in it) with size and mtime, on a blocking
/// thread (walking a network share is slow). The outer error is a task failure; the inner one means
/// `dir` itself is missing or unreadable.
async fn list_dir(
    root: PathBuf,
    dir: PathBuf,
    watch: WatchSettings,
    rules: IgnoreRules,
) -> Result<Result<Vec<(PathBuf, u64, i64)>>> {
    tokio::task::spawn_blocking(move || -> Result<Vec<(PathBuf, u64, i64)>> {
        let meta = std::fs::metadata(&dir).with_context(|| format!("{}", dir.display()))?;
        if !meta.is_dir() {
            anyhow::bail!("{} is not a directory", dir.display());
        }
        let mut out = Vec::new();
        let walk = WalkDir::new(&dir).into_iter().filter_entry(|e| {
            e.depth() == 0 || !rules.is_ignored_under(&root, e.path(), e.file_type().is_dir())
        });
        for entry in walk {
            let entry = match entry {
                Ok(e) => e,
                Err(e) if e.depth() == 0 => {
                    return Err(anyhow::anyhow!("listing {}: {e}", dir.display()))
                }
                Err(e) => {
                    tracing::warn!("skipping unreadable entry: {e}");
                    continue;
                }
            };
            if !entry.file_type().is_file() || !watch.matches_extension(entry.path()) {
                continue;
            }
            if let Ok((size, mtime)) = stat(entry.path()) {
                out.push((entry.into_path(), size, mtime));
            }
        }
        Ok(out)
    })
    .await
    .context("scan task panicked")
}

fn stat(path: &Path) -> Result<(u64, i64)> {
    let m = std::fs::metadata(path)?;
    let mtime = m
        .modified()?
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    Ok((m.len(), mtime))
}
