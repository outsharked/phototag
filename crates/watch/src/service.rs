//! The long-running service behind `--serve`: a scanner that keeps the index
//! in step with the photo roots, and a worker that tags pending files one at
//! a time. The web UI reads [`Service::status`] and calls the control methods.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, UNIX_EPOCH};

use anyhow::{Context, Result};
use tokio::sync::Notify;
use walkdir::WalkDir;

use crate::client::{TaggerClient, UnprocessableImage};
use crate::config::{RootConfig, WatchSettings};
use crate::exif::ExifTool;
use crate::index::{now, Counts, Index, ScannedFile};
use crate::pipeline::merge_keywords;

/// Settings the service runs with. Built from the TOML config; the config
/// page can change them at runtime.
#[derive(Debug, Clone)]
pub struct RuntimeSettings {
    pub roots: Vec<RootConfig>,
    pub watch: WatchSettings,
    pub scan_interval: Duration,
    pub max_attempts: i64,
    pub server_url: String,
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
    pub current: Option<CurrentFile>,
    pub tagged_last_hour: i64,
    pub scan: ScanState,
    pub last_worker_error: Option<String>,
}

#[derive(Debug, Default)]
struct WorkerState {
    paused: bool,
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

/// What the worker did with one file.
#[derive(Debug, PartialEq, Eq)]
pub enum WorkResult {
    Idle,
    Tagged,
    Failed,
    Skipped,
}

pub struct Service {
    pub index: Arc<Index>,
    exif: ExifTool,
    settings: Mutex<RuntimeSettings>,
    state: Mutex<WorkerState>,
    wake_worker: Notify,
    wake_scanner: Notify,
    last_scan_id: AtomicI64,
}

impl Service {
    pub fn new(
        index: Arc<Index>,
        exif: ExifTool,
        settings: RuntimeSettings,
        paused: bool,
    ) -> Arc<Service> {
        Arc::new(Service {
            index,
            exif,
            settings: Mutex::new(settings),
            state: Mutex::new(WorkerState {
                paused,
                ..Default::default()
            }),
            wake_worker: Notify::new(),
            wake_scanner: Notify::new(),
            last_scan_id: AtomicI64::new(0),
        })
    }

    pub fn settings(&self) -> RuntimeSettings {
        self.settings.lock().unwrap().clone()
    }

    pub fn set_settings(&self, s: RuntimeSettings) {
        *self.settings.lock().unwrap() = s;
        self.wake_scanner.notify_one();
    }

    fn state(&self) -> std::sync::MutexGuard<'_, WorkerState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn status(&self) -> Result<Status> {
        let counts = self.index.counts()?;
        let tagged_last_hour = self.index.events_since("tagged", now() - 3600)?;
        let st = self.state();
        Ok(Status {
            counts,
            paused: st.paused,
            current: st.current.clone(),
            tagged_last_hour,
            scan: st.scan.clone(),
            last_worker_error: st.last_error.clone(),
        })
    }

    /// Pauses the worker. A file already being tagged finishes first.
    pub fn pause(&self) {
        self.state().paused = true;
        let _ = self.index.log_event(None, "paused", None);
    }

    pub fn resume(&self) {
        self.state().paused = false;
        let _ = self.index.log_event(None, "resumed", None);
        self.wake_worker.notify_one();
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
        for root in &settings.roots {
            let listing = list_root(root.path.clone(), settings.watch.clone()).await?;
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
                summary.seen += 1;
                let Some(path_str) = path.to_str() else {
                    tracing::warn!(path = %path.display(), "skipping non-UTF-8 path");
                    continue;
                };
                if self
                    .index
                    .touch_if_unchanged(path_str, size, mtime, scan_id)?
                {
                    continue;
                }
                summary.new_or_changed += 1;
                match self.exif.read_keywords(&path).await {
                    Ok(keywords) => {
                        self.index.upsert_scanned(
                            &ScannedFile {
                                path: path_str,
                                root: &root.name,
                                size,
                                mtime,
                                keywords: &keywords,
                            },
                            scan_id,
                        )?;
                    }
                    Err(e) => {
                        summary.unreadable += 1;
                        let id = self.index.upsert_scanned(
                            &ScannedFile {
                                path: path_str,
                                root: &root.name,
                                size,
                                mtime,
                                keywords: &[],
                            },
                            scan_id,
                        )?;
                        self.index
                            .mark_skipped(id, &format!("can't read metadata: {e:#}"))?;
                    }
                }
            }
            summary.removed += self.index.prune_unseen(&root.name, scan_id)? as u64;
        }
        Ok(summary)
    }

    /// Tags the next queued file, if any.
    pub async fn work_one(&self) -> Result<WorkResult> {
        let settings = self.settings();
        let Some((id, path)) = self
            .index
            .next_pending(1, settings.max_attempts)?
            .into_iter()
            .next()
        else {
            return Ok(WorkResult::Idle);
        };
        self.state().current = Some(CurrentFile {
            id,
            path: path.clone(),
            started: now(),
        });
        let client = TaggerClient::new(settings.server_url.clone());
        let started = Instant::now();
        let outcome = self.tag_file(id, Path::new(&path), &client).await;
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

    async fn tag_file(&self, id: i64, path: &Path, client: &TaggerClient) -> Result<()> {
        let started = Instant::now();
        let existing = self.exif.read_keywords(path).await?;
        let new_content = client.tag_image(path).await?;
        let merged = merge_keywords(&existing, &new_content);
        self.exif.write_keywords(path, &merged).await?;
        let ms = started.elapsed().as_millis() as i64;
        self.index.mark_tagged(id, &merged, &new_content, ms)?;
        if let Ok((size, mtime)) = stat(path) {
            self.index.update_stat(id, size, mtime)?;
        }
        tracing::info!(path = %path.display(), keywords = ?new_content, ms, "tagged");
        Ok(())
    }

    /// The worker loop: tags files while not paused; sleeps when the queue is
    /// empty until woken (scan found files, retry, resume) or a minute passes.
    /// Backs off after failures so an unreachable server doesn't burn every
    /// file's attempts in seconds.
    pub async fn run_worker(self: Arc<Self>) {
        let mut consecutive_failures = 0u32;
        loop {
            if self.state().paused {
                self.wake_worker.notified().await;
                continue;
            }
            match self.work_one().await {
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

/// Lists a root's matching files with size and mtime, on a blocking thread
/// (walking a network share is slow). The outer error is a task failure; the
/// inner one means the root itself is missing or unreadable.
async fn list_root(
    root: PathBuf,
    watch: WatchSettings,
) -> Result<Result<Vec<(PathBuf, u64, i64)>>> {
    tokio::task::spawn_blocking(move || -> Result<Vec<(PathBuf, u64, i64)>> {
        let meta = std::fs::metadata(&root).with_context(|| format!("{}", root.display()))?;
        if !meta.is_dir() {
            anyhow::bail!("{} is not a directory", root.display());
        }
        let mut out = Vec::new();
        for entry in WalkDir::new(&root) {
            let entry = match entry {
                Ok(e) => e,
                Err(e) if e.depth() == 0 => {
                    return Err(anyhow::anyhow!("listing {}: {e}", root.display()))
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
