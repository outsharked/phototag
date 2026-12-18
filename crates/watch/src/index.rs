//! SQLite index of the photo library: per-file status, keywords with their
//! source, an event log, and UI settings.
//!
//! The files are the source of truth (keywords live in their metadata); this
//! index is a cache the scanner can rebuild at any time. Deleting it loses
//! only history (timings, error messages, which keywords came from where).
//!
//! The API is synchronous (rusqlite). One connection behind a mutex is plenty
//! for this volume; async callers use `spawn_blocking`.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use rusqlite::{params, Connection, OptionalExtension};

use crate::pipeline::{find_phototag_marker, is_phototag_keyword};

const SCHEMA_VERSION: i64 = 3;

/// Version 3: faces (see `faces.rs`). `faces_model` is the model that looked for faces in a file;
/// NULL until one has. `written_name` is the name the file has for a face. Names differing only in case are the same person.
const SCHEMA_V3: &str = "
ALTER TABLE files ADD COLUMN faces_model TEXT;
ALTER TABLE files ADD COLUMN faces_attempts INTEGER NOT NULL DEFAULT 0;
ALTER TABLE files ADD COLUMN faces_error TEXT;
ALTER TABLE files ADD COLUMN faces_width INTEGER;
ALTER TABLE files ADD COLUMN faces_height INTEGER;
ALTER TABLE files ADD COLUMN names_attempts INTEGER NOT NULL DEFAULT 0;
ALTER TABLE files ADD COLUMN names_error TEXT;
CREATE INDEX files_faces ON files (faces_attempts, mtime DESC) WHERE faces_model IS NULL;
CREATE TABLE people (
    id   INTEGER PRIMARY KEY,
    name TEXT NOT NULL UNIQUE COLLATE NOCASE
);
CREATE TABLE face_groups (
    id  INTEGER PRIMARY KEY,
    sum BLOB NOT NULL,
    n   INTEGER NOT NULL
);
CREATE TABLE faces (
    id        INTEGER PRIMARY KEY,
    file_id   INTEGER NOT NULL REFERENCES files (id) ON DELETE CASCADE,
    x REAL NOT NULL, y REAL NOT NULL, w REAL NOT NULL, h REAL NOT NULL,
    score     REAL NOT NULL,
    embedding BLOB NOT NULL,
    model     TEXT NOT NULL,
    person_id INTEGER REFERENCES people (id) ON DELETE SET NULL,
    source    TEXT,
    group_id  INTEGER REFERENCES face_groups (id) ON DELETE SET NULL,
    ignored   INTEGER NOT NULL DEFAULT 0,
    written_name TEXT,
    written_auto INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX faces_file ON faces (file_id);
CREATE INDEX faces_person ON faces (person_id);
CREATE INDEX faces_group ON faces (group_id);
CREATE TABLE face_rejections (
    face_id   INTEGER NOT NULL REFERENCES faces (id) ON DELETE CASCADE,
    person_id INTEGER NOT NULL REFERENCES people (id) ON DELETE CASCADE,
    PRIMARY KEY (face_id, person_id)
);
";

/// Version 2: the file's description (searchable) and the model's raw reply. Existing rows get
/// `size = -1` so the next scan reads every file's metadata again and picks up descriptions
/// already in the photos.
const SCHEMA_V2: &str = "
ALTER TABLE files ADD COLUMN description TEXT;
ALTER TABLE files ADD COLUMN raw_reply TEXT;
UPDATE files SET size = -1;
";

const SCHEMA_V1: &str = "
CREATE TABLE files (
    id           INTEGER PRIMARY KEY,
    path         TEXT NOT NULL UNIQUE,
    root         TEXT NOT NULL,
    size         INTEGER NOT NULL,
    mtime        INTEGER NOT NULL,
    status       TEXT NOT NULL,
    marker       TEXT,
    attempts     INTEGER NOT NULL DEFAULT 0,
    last_attempt INTEGER,
    last_error   TEXT,
    duration_ms  INTEGER,
    tagged_at    INTEGER,
    priority     INTEGER NOT NULL DEFAULT 0,
    last_seen    INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX files_queue ON files (status, priority DESC, mtime DESC);
CREATE INDEX files_tagged ON files (tagged_at DESC);
CREATE TABLE keywords (
    file_id  INTEGER NOT NULL REFERENCES files (id) ON DELETE CASCADE,
    keyword  TEXT NOT NULL,
    source   TEXT NOT NULL,
    position INTEGER NOT NULL,
    PRIMARY KEY (file_id, keyword)
);
CREATE VIRTUAL TABLE file_fts USING fts5 (keywords, tokenize = 'unicode61');
CREATE TABLE events (
    id      INTEGER PRIMARY KEY,
    at      INTEGER NOT NULL,
    file_id INTEGER REFERENCES files (id) ON DELETE SET NULL,
    kind    TEXT NOT NULL,
    detail  TEXT
);
CREATE INDEX events_at ON events (at DESC);
CREATE INDEX events_file ON events (file_id, at DESC);
CREATE TABLE settings (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
";

/// Where a file stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Pending,
    Tagged,
    Failed,
    Skipped,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Pending => "pending",
            Status::Tagged => "tagged",
            Status::Failed => "failed",
            Status::Skipped => "skipped",
        }
    }

    pub fn parse(s: &str) -> Option<Status> {
        Some(match s {
            "pending" => Status::Pending,
            "tagged" => Status::Tagged,
            "failed" => Status::Failed,
            "skipped" => Status::Skipped,
            _ => return None,
        })
    }
}

/// Where a keyword came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// On the file before phototag first tagged it (hand-added, camera, ...).
    Existing,
    /// Returned by the model.
    Ai,
    /// Added in the UI.
    User,
    /// The name of somebody in the photo, added with their face.
    Face,
    /// Found on an already-tagged file when the index was built, origin unknown.
    File,
}

impl Source {
    pub fn as_str(self) -> &'static str {
        match self {
            Source::Existing => "existing",
            Source::Ai => "ai",
            Source::User => "user",
            Source::Face => "face",
            Source::File => "file",
        }
    }

    fn parse(s: &str) -> Source {
        match s {
            "ai" => Source::Ai,
            "user" => Source::User,
            "face" => Source::Face,
            "existing" => Source::Existing,
            _ => Source::File,
        }
    }
}

/// What the scanner found on disk for one file.
#[derive(Debug, Clone)]
pub struct ScannedFile<'a> {
    pub path: &'a str,
    pub root: &'a str,
    pub size: u64,
    pub mtime: i64,
    /// Every keyword on the file, phototag bookkeeping included.
    pub keywords: &'a [String],
    /// The file's description, if it has one (for video or audio: its subtitles' words).
    pub description: Option<&'a str>,
    /// Done, whatever the keywords say: a recording's marker (`subtitles` when it has a sidecar).
    pub marker: Option<&'a str>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Keyword {
    pub keyword: String,
    pub source: Source,
}

#[derive(Debug, Clone)]
pub struct FileRow {
    pub id: i64,
    pub path: String,
    pub root: String,
    pub size: u64,
    pub mtime: i64,
    pub status: Status,
    pub marker: Option<String>,
    pub attempts: i64,
    pub last_attempt: Option<i64>,
    pub last_error: Option<String>,
    pub duration_ms: Option<i64>,
    pub tagged_at: Option<i64>,
    /// Visible keywords (phototag bookkeeping excluded), in file order.
    pub keywords: Vec<Keyword>,
    /// The file's description (written by phototag or anyone else).
    pub description: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Counts {
    pub pending: i64,
    pub tagged: i64,
    pub failed: i64,
    pub skipped: i64,
}

impl Counts {
    pub fn total(&self) -> i64 {
        self.pending + self.tagged + self.failed + self.skipped
    }
}

#[derive(Debug, Clone)]
pub struct Event {
    pub id: i64,
    pub at: i64,
    pub file_id: Option<i64>,
    pub kind: String,
    pub detail: Option<String>,
}

/// A page of results plus the total number of matches.
#[derive(Debug, Clone)]
pub struct Page<T> {
    pub items: Vec<T>,
    pub total: i64,
}

pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub struct Index {
    conn: Mutex<Connection>,
}

impl Index {
    pub fn open(path: &Path) -> Result<Index> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        let conn =
            Connection::open(path).with_context(|| format!("opening index {}", path.display()))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        Self::init(conn)
    }

    pub fn open_in_memory() -> Result<Index> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Index> {
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if version > SCHEMA_VERSION {
            bail!(
                "index schema version {version} is newer than this phototag-watch ({SCHEMA_VERSION})"
            );
        }
        if version < SCHEMA_VERSION {
            let steps = [SCHEMA_V1, SCHEMA_V2, SCHEMA_V3][version as usize..].concat();
            conn.execute_batch(&format!(
                "BEGIN; {steps} PRAGMA user_version = {SCHEMA_VERSION}; COMMIT;"
            ))?;
        }
        Ok(Index {
            conn: Mutex::new(conn),
        })
    }

    pub(crate) fn conn(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// True if the index already has `path` with this size and mtime, so the
    /// scanner can skip reading its metadata. Marks it seen in `scan_id`.
    pub fn touch_if_unchanged(
        &self,
        path: &str,
        size: u64,
        mtime: i64,
        scan_id: i64,
    ) -> Result<bool> {
        let n = self.conn().execute(
            "UPDATE files SET last_seen = ?4 WHERE path = ?1 AND size = ?2 AND mtime = ?3",
            params![path, size as i64, mtime, scan_id],
        )?;
        Ok(n > 0)
    }

    /// Records what a scan found. A file with a phototag marker is `tagged`,
    /// otherwise `pending`. Keywords already known keep their source; new ones
    /// are `existing` on an untagged file (they predate phototag) and `file`
    /// on a tagged one (origin unknown).
    pub fn upsert_scanned(&self, f: &ScannedFile, scan_id: i64) -> Result<i64> {
        let marker = f
            .marker
            .map(str::to_string)
            .or_else(|| find_phototag_marker(f.keywords).map(|v| format!("phototag:v{v}")));
        let status = if marker.is_some() {
            Status::Tagged
        } else {
            Status::Pending
        };
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let existing: Option<i64> = tx
            .query_row(
                "SELECT id FROM files WHERE path = ?1",
                params![f.path],
                |r| r.get(0),
            )
            .optional()?;
        let id = match existing {
            Some(id) => {
                // The file changed on disk: its status follows the marker
                // again, and a file without one is retried from scratch.
                tx.execute(
                    "UPDATE files SET root = ?2, size = ?3, mtime = ?4, status = ?5, marker = ?6,
                         attempts = CASE WHEN ?5 = 'pending' THEN 0 ELSE attempts END,
                         last_error = CASE WHEN ?5 = 'pending' THEN NULL ELSE last_error END,
                         last_seen = ?7, description = ?8,
                         faces_model = NULL, faces_attempts = 0, faces_error = NULL,
                         names_attempts = 0, names_error = NULL
                     WHERE id = ?1",
                    params![
                        id,
                        f.root,
                        f.size as i64,
                        f.mtime,
                        status.as_str(),
                        marker,
                        scan_id,
                        f.description
                    ],
                )?;
                id
            }
            None => {
                tx.execute(
                        "INSERT INTO files (path, root, size, mtime, status, marker, last_seen, description)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                        params![
                            f.path,
                            f.root,
                            f.size as i64,
                            f.mtime,
                            status.as_str(),
                            marker,
                            scan_id,
                            f.description
                        ],
                    )?;
                tx.last_insert_rowid()
            }
        };
        let new_source = if status == Status::Tagged {
            Source::File
        } else {
            Source::Existing
        };
        replace_keywords(&tx, id, f.keywords, |_| new_source)?;
        tx.commit()?;
        Ok(id)
    }

    /// Records a file's new size and mtime after phototag itself wrote to it,
    /// so the next scan doesn't treat its own write as a change.
    pub fn update_stat(&self, id: i64, size: u64, mtime: i64) -> Result<()> {
        self.conn().execute(
            "UPDATE files SET size = ?2, mtime = ?3 WHERE id = ?1",
            params![id, size as i64, mtime],
        )?;
        Ok(())
    }

    /// Removes files under `root` that a completed scan `scan_id` didn't see.
    pub fn prune_unseen(&self, root: &str, scan_id: i64) -> Result<usize> {
        let conn = self.conn();
        let ids: Vec<i64> = conn
            .prepare("SELECT id FROM files WHERE root = ?1 AND last_seen < ?2")?
            .query_map(params![root, scan_id], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for id in &ids {
            conn.execute("DELETE FROM file_fts WHERE rowid = ?1", params![id])?;
            conn.execute("DELETE FROM files WHERE id = ?1", params![id])?;
        }
        Ok(ids.len())
    }

    /// Removes files under directory `dir` (an absolute path) that scan
    /// `scan_id` didn't see: the subtree version of `prune_unseen`.
    pub fn prune_unseen_under(&self, dir: &str, scan_id: i64) -> Result<usize> {
        let prefix = format!("{}/", dir.trim_end_matches('/'));
        self.delete_where(
            "substr(path, 1, length(?1)) = ?1 AND last_seen < ?2",
            params![prefix, scan_id],
        )
    }

    /// Removes one file from the index (it's gone from disk).
    pub fn remove_path(&self, path: &str) -> Result<usize> {
        self.delete_where("path = ?1", params![path])
    }

    /// Removes every file under directory `dir` (an absolute path).
    pub fn remove_under(&self, dir: &str) -> Result<usize> {
        let prefix = format!("{}/", dir.trim_end_matches('/'));
        self.delete_where("substr(path, 1, length(?1)) = ?1", params![prefix])
    }

    fn delete_where(&self, filter: &str, args: impl rusqlite::Params + Copy) -> Result<usize> {
        let conn = self.conn();
        conn.execute(
            &format!("DELETE FROM file_fts WHERE rowid IN (SELECT id FROM files WHERE {filter})"),
            args,
        )?;
        Ok(conn.execute(&format!("DELETE FROM files WHERE {filter}"), args)?)
    }

    /// Removes files of roots that are no longer configured.
    pub fn prune_other_roots(&self, roots: &[&str]) -> Result<usize> {
        let conn = self.conn();
        let placeholders = vec!["?"; roots.len()].join(",");
        let filter = if roots.is_empty() {
            String::new()
        } else {
            format!("WHERE root NOT IN ({placeholders})")
        };
        conn.execute(
            &format!("DELETE FROM file_fts WHERE rowid IN (SELECT id FROM files {filter})"),
            rusqlite::params_from_iter(roots.iter()),
        )?;
        Ok(conn.execute(
            &format!("DELETE FROM files {filter}"),
            rusqlite::params_from_iter(roots.iter()),
        )?)
    }

    /// Files for the worker: re-tag requests first, then pending, then failed
    /// ones with attempts left, newest first within each.
    pub fn next_pending(&self, limit: i64, max_attempts: i64) -> Result<Vec<(i64, String)>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT id, path FROM files
             WHERE status = 'pending' OR (status = 'failed' AND attempts < ?2)
             ORDER BY priority DESC, status = 'failed', mtime DESC
             LIMIT ?1",
        )?;
        let rows = stmt
            .query_map(params![limit, max_attempts], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// Records a successful tag. `keywords` is everything now on the file;
    /// those in `ai` (case-insensitive) that weren't known before are `ai`.
    /// `description` is the file's description now; `raw_reply` the model's reply.
    pub fn mark_tagged(
        &self,
        id: i64,
        keywords: &[String],
        ai: &[String],
        duration_ms: i64,
        description: Option<&str>,
        raw_reply: Option<&str>,
    ) -> Result<()> {
        let marker = find_phototag_marker(keywords).map(|v| format!("phototag:v{v}"));
        let ai: HashSet<String> = ai.iter().map(|k| k.to_lowercase()).collect();
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let n = tx.execute(
            "UPDATE files SET status = 'tagged', marker = ?2, attempts = attempts + 1,
                 last_attempt = ?3, last_error = NULL, duration_ms = ?4, tagged_at = ?3, priority = 0,
                 description = ?5, raw_reply = COALESCE(?6, raw_reply)
             WHERE id = ?1",
            params![id, marker, now(), duration_ms, description, raw_reply],
        )?;
        if n == 0 {
            bail!("no indexed file with id {id}");
        }
        replace_keywords(&tx, id, keywords, |k| {
            if ai.contains(&k.to_lowercase()) {
                Source::Ai
            } else {
                Source::Existing
            }
        })?;
        log_event_tx(&tx, Some(id), "tagged", Some(&format!("{duration_ms} ms")))?;
        tx.commit()?;
        Ok(())
    }

    /// Records transcribed video or audio: `marker` is `subtitles` (a sidecar was written) or
    /// `no-speech` or `music`; `text` is the words, searched like a description.
    pub fn mark_transcribed(
        &self,
        id: i64,
        marker: &str,
        text: Option<&str>,
        duration_ms: i64,
        detail: &str,
    ) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let n = tx.execute(
            "UPDATE files SET status = 'tagged', marker = ?2, attempts = attempts + 1,
                 last_attempt = ?3, last_error = NULL, duration_ms = ?4, tagged_at = ?3, priority = 0,
                 description = ?5
             WHERE id = ?1",
            params![id, marker, now(), duration_ms, text],
        )?;
        if n == 0 {
            bail!("no indexed file with id {id}");
        }
        // Media has no keywords; this rebuilds its search text from the new words.
        replace_keywords(&tx, id, &[], |_| Source::Existing)?;
        log_event_tx(&tx, Some(id), "transcribed", Some(detail))?;
        tx.commit()?;
        Ok(())
    }

    /// Records a failed attempt.
    pub fn mark_failed(&self, id: i64, error: &str, duration_ms: i64) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        tx.execute(
            "UPDATE files SET status = 'failed', attempts = attempts + 1, last_attempt = ?2,
                 last_error = ?3, duration_ms = ?4, priority = 0
             WHERE id = ?1",
            params![id, now(), error, duration_ms],
        )?;
        log_event_tx(&tx, Some(id), "failed", Some(error))?;
        tx.commit()?;
        Ok(())
    }

    /// Marks a file as not taggable (e.g. a format the server can't decode).
    pub fn mark_skipped(&self, id: i64, reason: &str) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        tx.execute(
            "UPDATE files SET status = 'skipped', last_attempt = ?2, last_error = ?3, priority = 0
             WHERE id = ?1",
            params![id, now(), reason],
        )?;
        log_event_tx(&tx, Some(id), "skipped", Some(reason))?;
        tx.commit()?;
        Ok(())
    }

    /// Records keywords after an edit in the UI. `keywords` is everything now
    /// on the file; keywords in `added` are `user`, the rest keep their source.
    pub fn set_keywords(
        &self,
        id: i64,
        keywords: &[String],
        added: &[String],
        detail: &str,
    ) -> Result<()> {
        let added: HashSet<String> = added.iter().map(|k| k.to_lowercase()).collect();
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        replace_keywords(&tx, id, keywords, |k| {
            if added.contains(&k.to_lowercase()) {
                Source::User
            } else {
                Source::Existing
            }
        })?;
        log_event_tx(&tx, Some(id), "edited", Some(detail))?;
        tx.commit()?;
        Ok(())
    }

    /// Puts a failed file back in the queue with its attempts reset.
    pub fn retry(&self, id: i64) -> Result<()> {
        self.conn().execute(
            "UPDATE files SET status = 'pending', attempts = 0, last_error = NULL WHERE id = ?1",
            params![id],
        )?;
        Ok(())
    }

    /// Queues a file for re-tagging ahead of everything else.
    pub fn request_retag(&self, id: i64) -> Result<()> {
        self.conn().execute(
            "UPDATE files SET status = 'pending', attempts = 0, priority = 1 WHERE id = ?1",
            params![id],
        )?;
        Ok(())
    }

    pub fn counts(&self) -> Result<Counts> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT status, COUNT(*) FROM files GROUP BY status")?;
        let mut c = Counts::default();
        for row in stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))? {
            let (s, n) = row?;
            match Status::parse(&s) {
                Some(Status::Pending) => c.pending = n,
                Some(Status::Tagged) => c.tagged = n,
                Some(Status::Failed) => c.failed = n,
                Some(Status::Skipped) => c.skipped = n,
                None => {}
            }
        }
        Ok(c)
    }

    /// Number of events of `kind` since `since` (unix seconds).
    pub fn events_since(&self, kind: &str, since: i64) -> Result<i64> {
        Ok(self.conn().query_row(
            "SELECT COUNT(*) FROM events WHERE kind = ?1 AND at >= ?2",
            params![kind, since],
            |r| r.get(0),
        )?)
    }

    /// How many `kind` events since `since`, and when the first of them was.
    pub fn events_window(&self, kind: &str, since: i64) -> Result<(i64, Option<i64>)> {
        Ok(self.conn().query_row(
            "SELECT COUNT(*), MIN(at) FROM events WHERE kind = ?1 AND at >= ?2",
            params![kind, since],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?)
    }

    pub fn file(&self, id: i64) -> Result<Option<FileRow>> {
        let conn = self.conn();
        let row = conn
            .query_row(
                &format!("{FILE_SELECT} WHERE id = ?1"),
                params![id],
                file_row,
            )
            .optional()?;
        match row {
            Some(mut r) => {
                r.keywords = load_keywords(&conn, r.id)?;
                Ok(Some(r))
            }
            None => Ok(None),
        }
    }

    /// Most recently tagged files, newest first.
    pub fn recent_tagged(&self, page: i64, per_page: i64) -> Result<Page<FileRow>> {
        self.page_query(
            "WHERE status = 'tagged'",
            "ORDER BY tagged_at DESC, id DESC",
            &[],
            page,
            per_page,
        )
    }

    /// Files whose latest attempt failed or that were skipped, newest first.
    pub fn failures(&self, page: i64, per_page: i64) -> Result<Page<FileRow>> {
        self.page_query(
            "WHERE status IN ('failed', 'skipped')",
            "ORDER BY last_attempt DESC, id DESC",
            &[],
            page,
            per_page,
        )
    }

    /// Keyword search. Every term must match (AND); a term ending in `*`
    /// matches as a prefix. An empty query lists everything. `status`
    /// narrows to one status.
    pub fn search(
        &self,
        query: &str,
        status: Option<Status>,
        page: i64,
        per_page: i64,
    ) -> Result<Page<FileRow>> {
        let fts = fts_query(query);
        let mut clauses: Vec<String> = Vec::new();
        let mut args: Vec<String> = Vec::new();
        if let Some(q) = &fts {
            args.push(q.clone());
            clauses.push(format!(
                "id IN (SELECT rowid FROM file_fts WHERE file_fts MATCH ?{})",
                args.len()
            ));
        }
        if let Some(s) = status {
            args.push(s.as_str().to_string());
            clauses.push(format!("status = ?{}", args.len()));
        }
        let filter = if clauses.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", clauses.join(" AND "))
        };
        self.page_query(
            &filter,
            "ORDER BY mtime DESC, id DESC",
            &args,
            page,
            per_page,
        )
    }

    fn page_query(
        &self,
        filter: &str,
        order: &str,
        args: &[String],
        page: i64,
        per_page: i64,
    ) -> Result<Page<FileRow>> {
        let conn = self.conn();
        let per_page = per_page.clamp(1, 500);
        let offset = page.max(0) * per_page;
        let total: i64 = conn.query_row(
            &format!("SELECT COUNT(*) FROM files {filter}"),
            rusqlite::params_from_iter(args.iter()),
            |r| r.get(0),
        )?;
        let mut all_args: Vec<rusqlite::types::Value> = args
            .iter()
            .map(|a| rusqlite::types::Value::Text(a.clone()))
            .collect();
        all_args.push(per_page.into());
        all_args.push(offset.into());
        let sql = format!(
            "{FILE_SELECT} {filter} {order} LIMIT ?{} OFFSET ?{}",
            args.len() + 1,
            args.len() + 2
        );
        let mut items: Vec<FileRow> = conn
            .prepare(&sql)?
            .query_map(rusqlite::params_from_iter(all_args.iter()), file_row)?
            .collect::<rusqlite::Result<_>>()?;
        for item in &mut items {
            item.keywords = load_keywords(&conn, item.id)?;
        }
        Ok(Page { items, total })
    }

    pub fn log_event(&self, file_id: Option<i64>, kind: &str, detail: Option<&str>) -> Result<()> {
        let conn = self.conn();
        log_event_tx(&conn, file_id, kind, detail)
    }

    pub fn events_for(&self, file_id: i64, limit: i64) -> Result<Vec<Event>> {
        self.events_where("WHERE file_id = ?1", params![file_id, limit])
    }

    pub fn recent_events(&self, limit: i64) -> Result<Vec<Event>> {
        self.events_where("WHERE ?1 = ?1", params![0, limit])
    }

    /// Events matching `filter` (which uses `?1`), newest first, limited by `?2`.
    fn events_where(&self, filter: &str, args: impl rusqlite::Params) -> Result<Vec<Event>> {
        let conn = self.conn();
        let sql = format!(
            "SELECT id, at, file_id, kind, detail FROM events {filter} ORDER BY at DESC, id DESC LIMIT ?2"
        );
        let rows = conn
            .prepare(&sql)?
            .query_map(args, |r| {
                Ok(Event {
                    id: r.get(0)?,
                    at: r.get(1)?,
                    file_id: r.get(2)?,
                    kind: r.get(3)?,
                    detail: r.get(4)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    pub fn get_setting(&self, key: &str) -> Result<Option<serde_json::Value>> {
        let v: Option<String> = self
            .conn()
            .query_row(
                "SELECT value FROM settings WHERE key = ?1",
                params![key],
                |r| r.get(0),
            )
            .optional()?;
        v.map(|s| serde_json::from_str(&s).context("parsing stored setting"))
            .transpose()
    }

    pub fn set_setting(&self, key: &str, value: &serde_json::Value) -> Result<()> {
        self.conn().execute(
            "INSERT INTO settings (key, value) VALUES (?1, ?2)
             ON CONFLICT (key) DO UPDATE SET value = excluded.value",
            params![key, value.to_string()],
        )?;
        Ok(())
    }

    pub fn delete_setting(&self, key: &str) -> Result<()> {
        self.conn()
            .execute("DELETE FROM settings WHERE key = ?1", params![key])?;
        Ok(())
    }
}

const FILE_SELECT: &str =
    "SELECT id, path, root, size, mtime, status, marker, attempts, last_error,
    duration_ms, tagged_at, last_attempt, description FROM files";

fn file_row(r: &rusqlite::Row) -> rusqlite::Result<FileRow> {
    let status: String = r.get(5)?;
    Ok(FileRow {
        id: r.get(0)?,
        path: r.get(1)?,
        root: r.get(2)?,
        size: r.get::<_, i64>(3)? as u64,
        mtime: r.get(4)?,
        status: Status::parse(&status).unwrap_or(Status::Pending),
        marker: r.get(6)?,
        attempts: r.get(7)?,
        last_error: r.get(8)?,
        duration_ms: r.get(9)?,
        tagged_at: r.get(10)?,
        last_attempt: r.get(11)?,
        keywords: Vec::new(),
        description: r.get(12)?,
    })
}

fn load_keywords(conn: &Connection, id: i64) -> Result<Vec<Keyword>> {
    let rows = conn
        .prepare("SELECT keyword, source FROM keywords WHERE file_id = ?1 ORDER BY position")?
        .query_map(params![id], |r| {
            Ok(Keyword {
                keyword: r.get(0)?,
                source: Source::parse(&r.get::<_, String>(1)?),
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows)
}

/// Replaces a file's visible keywords and its search entry. Keywords already
/// recorded keep their source; new ones get `new_source(keyword)`.
pub(crate) fn replace_keywords(
    conn: &Connection,
    id: i64,
    all: &[String],
    new_source: impl Fn(&str) -> Source,
) -> Result<()> {
    let known: HashMap<String, String> = conn
        .prepare("SELECT keyword, source FROM keywords WHERE file_id = ?1")?
        .query_map(params![id], |r| {
            Ok((r.get::<_, String>(0)?.to_lowercase(), r.get(1)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    conn.execute("DELETE FROM keywords WHERE file_id = ?1", params![id])?;
    let mut seen = HashSet::new();
    let mut visible = Vec::new();
    for kw in all {
        if is_phototag_keyword(kw) || !seen.insert(kw.to_lowercase()) {
            continue;
        }
        let source = known
            .get(&kw.to_lowercase())
            .cloned()
            .unwrap_or_else(|| new_source(kw).as_str().to_string());
        conn.execute(
            "INSERT INTO keywords (file_id, keyword, source, position) VALUES (?1, ?2, ?3, ?4)",
            params![id, kw, source, visible.len() as i64],
        )?;
        visible.push(kw.as_str());
    }
    // The description is searchable too, in the same column: it often names what the keywords
    // don't (a business on a sign, a band on a banner).
    let description: Option<String> = conn
        .query_row(
            "SELECT description FROM files WHERE id = ?1",
            params![id],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    let mut text = visible.join(" , ");
    if let Some(d) = description {
        text.push_str(" , ");
        text.push_str(&d);
    }
    conn.execute("DELETE FROM file_fts WHERE rowid = ?1", params![id])?;
    conn.execute(
        "INSERT INTO file_fts (rowid, keywords) VALUES (?1, ?2)",
        params![id, text],
    )?;
    Ok(())
}

pub(crate) fn log_event_tx(
    conn: &Connection,
    file_id: Option<i64>,
    kind: &str,
    detail: Option<&str>,
) -> Result<()> {
    conn.execute(
        "INSERT INTO events (at, file_id, kind, detail) VALUES (?1, ?2, ?3, ?4)",
        params![now(), file_id, kind, detail],
    )?;
    Ok(())
}

/// Turns a user query into an FTS5 expression. Terms are ANDed; a term in
/// double quotes is a phrase ("sea view"); a trailing `*` makes a term a
/// prefix match. Every term is re-quoted, so punctuation and FTS operators in
/// the input are just text. Returns `None` for an empty query.
pub fn fts_query(query: &str) -> Option<String> {
    let mut terms = Vec::new();
    let mut chars = query.chars().peekable();
    loop {
        while chars.next_if(|c| c.is_whitespace()).is_some() {}
        let Some(&first) = chars.peek() else { break };
        let mut text = String::new();
        if first == '"' {
            chars.next();
            for c in chars.by_ref() {
                if c == '"' {
                    break;
                }
                text.push(c);
            }
        } else {
            while let Some(c) = chars.next_if(|c| !c.is_whitespace()) {
                text.push(c);
            }
        }
        let prefix = if first == '"' {
            chars.next_if_eq(&'*').is_some()
        } else {
            text.ends_with('*')
        };
        let text = text.trim_end_matches('*').replace('"', "");
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        if text.is_empty() {
            continue;
        }
        terms.push(if prefix {
            format!("\"{text}\"*")
        } else {
            format!("\"{text}\"")
        });
    }
    if terms.is_empty() {
        None
    } else {
        Some(terms.join(" AND "))
    }
}

/// The search query that finds `keyword` exactly as a phrase.
pub fn keyword_query(keyword: &str) -> String {
    let k = keyword.replace('"', "");
    if k.contains(char::is_whitespace) {
        format!("\"{k}\"")
    } else {
        k
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upgrades_a_version_1_index_and_rereads_its_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.db");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(SCHEMA_V1).unwrap();
            conn.pragma_update(None, "user_version", 1).unwrap();
            conn.execute(
                "INSERT INTO files (path, root, size, mtime, status) VALUES ('/p/a.jpg', 'pictures', 100, 5, 'tagged')",
                [],
            )
            .unwrap();
        }
        let ix = Index::open(&path).unwrap();
        let v: i64 = ix
            .conn()
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(v, SCHEMA_VERSION);
        // The next scan must not skip it: size no longer matches anything on disk.
        assert!(!ix.touch_if_unchanged("/p/a.jpg", 100, 5, 1).unwrap());
        let row = ix
            .search("", None, 0, 10)
            .unwrap()
            .items
            .into_iter()
            .next()
            .unwrap();
        assert_eq!(row.description, None);
        drop(ix);
        Index::open(&path).unwrap(); // opening again is a no-op
    }

    #[test]
    fn upgrades_a_version_2_index_keeping_everything() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.db");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(SCHEMA_V1).unwrap();
            conn.execute_batch(SCHEMA_V2).unwrap();
            conn.pragma_update(None, "user_version", 2).unwrap();
            conn.execute(
                "INSERT INTO files (path, root, size, mtime, status) VALUES ('/p/a.jpg', 'pictures', 100, 5, 'tagged')",
                [],
            )
            .unwrap();
        }
        let ix = Index::open(&path).unwrap();
        // Not read again, but still to be searched for faces.
        assert!(ix.touch_if_unchanged("/p/a.jpg", 100, 5, 1).unwrap());
        assert_eq!(ix.counts().unwrap().tagged, 1);
        assert_eq!(ix.next_face_job(3).unwrap().unwrap().path, "/p/a.jpg");
    }

    fn kws(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    fn scan(index: &Index, path: &str, mtime: i64, keywords: &[String], scan_id: i64) -> i64 {
        index
            .upsert_scanned(
                &ScannedFile {
                    path,
                    root: "pictures",
                    size: 100,
                    mtime,
                    keywords,
                    description: None,
                    marker: None,
                },
                scan_id,
            )
            .unwrap()
    }

    fn words(row: &FileRow) -> Vec<(String, Source)> {
        row.keywords
            .iter()
            .map(|k| (k.keyword.clone(), k.source))
            .collect()
    }

    #[test]
    fn scan_sets_status_from_marker_and_counts() {
        let ix = Index::open_in_memory().unwrap();
        scan(&ix, "/p/a.jpg", 1, &kws(&["dog"]), 1);
        scan(&ix, "/p/b.jpg", 2, &kws(&["beach", "phototag:v0.1.0"]), 1);
        scan(&ix, "/p/c.jpg", 3, &[], 1);
        assert_eq!(
            ix.counts().unwrap(),
            Counts {
                pending: 2,
                tagged: 1,
                failed: 0,
                skipped: 0
            }
        );
    }

    #[test]
    fn sources_on_first_scan_depend_on_marker() {
        let ix = Index::open_in_memory().unwrap();
        let a = scan(&ix, "/p/a.jpg", 1, &kws(&["dog"]), 1);
        let b = scan(
            &ix,
            "/p/b.jpg",
            1,
            &kws(&["beach", "phototag:v0.1.0", "phototag:rejected:gravel"]),
            1,
        );
        assert_eq!(
            words(&ix.file(a).unwrap().unwrap()),
            vec![("dog".into(), Source::Existing)]
        );
        // Bookkeeping keywords are hidden; origin on a tagged file is unknown.
        assert_eq!(
            words(&ix.file(b).unwrap().unwrap()),
            vec![("beach".into(), Source::File)]
        );
    }

    #[test]
    fn tagging_records_ai_keywords_and_keeps_existing_sources() {
        let ix = Index::open_in_memory().unwrap();
        let id = scan(&ix, "/p/a.jpg", 1, &kws(&["Holiday"]), 1);
        ix.mark_tagged(
            id,
            &kws(&["Holiday", "beach", "dog", "phototag:v0.1.0"]),
            &kws(&["beach", "dog"]),
            7000,
            None,
            None,
        )
        .unwrap();
        let row = ix.file(id).unwrap().unwrap();
        assert_eq!(row.status, Status::Tagged);
        assert_eq!(row.marker.as_deref(), Some("phototag:v0.1.0"));
        assert_eq!(
            words(&row),
            vec![
                ("Holiday".into(), Source::Existing),
                ("beach".into(), Source::Ai),
                ("dog".into(), Source::Ai)
            ]
        );
        // A rescan of the now-tagged file keeps those sources.
        scan(
            &ix,
            "/p/a.jpg",
            2,
            &kws(&["Holiday", "beach", "dog", "phototag:v0.1.0"]),
            2,
        );
        assert_eq!(
            words(&ix.file(id).unwrap().unwrap())[1],
            ("beach".into(), Source::Ai)
        );
    }

    #[test]
    fn rebuilding_from_files_gives_the_same_keywords() {
        let on_disk = kws(&["Holiday", "beach", "phototag:v0.1.0"]);
        let ix1 = Index::open_in_memory().unwrap();
        let id = scan(&ix1, "/p/a.jpg", 1, &kws(&["Holiday"]), 1);
        ix1.mark_tagged(id, &on_disk, &kws(&["beach"]), 1, None, None)
            .unwrap();

        let ix2 = Index::open_in_memory().unwrap();
        let id2 = scan(&ix2, "/p/a.jpg", 1, &on_disk, 1);
        let a: Vec<String> = ix1
            .file(id)
            .unwrap()
            .unwrap()
            .keywords
            .into_iter()
            .map(|k| k.keyword)
            .collect();
        let b: Vec<String> = ix2
            .file(id2)
            .unwrap()
            .unwrap()
            .keywords
            .into_iter()
            .map(|k| k.keyword)
            .collect();
        assert_eq!(a, b);
        assert_eq!(ix2.file(id2).unwrap().unwrap().status, Status::Tagged);
    }

    #[test]
    fn queue_order_and_retries() {
        let ix = Index::open_in_memory().unwrap();
        let old = scan(&ix, "/p/old.jpg", 10, &[], 1);
        let new = scan(&ix, "/p/new.jpg", 20, &[], 1);
        let failing = scan(&ix, "/p/fail.jpg", 30, &[], 1);
        ix.mark_failed(failing, "boom", 5).unwrap();

        let ids = |v: Vec<(i64, String)>| v.into_iter().map(|(i, _)| i).collect::<Vec<_>>();
        // Pending newest first, then failures with attempts left.
        assert_eq!(
            ids(ix.next_pending(10, 3).unwrap()),
            vec![new, old, failing]
        );
        // No attempts left: failure drops out.
        assert_eq!(ids(ix.next_pending(10, 1).unwrap()), vec![new, old]);
        // A re-tag request jumps the queue.
        ix.request_retag(old).unwrap();
        assert_eq!(ids(ix.next_pending(1, 3).unwrap()), vec![old]);
        // Retry resets attempts.
        ix.retry(failing).unwrap();
        assert!(ids(ix.next_pending(10, 1).unwrap()).contains(&failing));
    }

    #[test]
    fn unchanged_files_are_detected_and_unseen_ones_pruned() {
        let ix = Index::open_in_memory().unwrap();
        scan(&ix, "/p/a.jpg", 1, &[], 1);
        scan(&ix, "/p/b.jpg", 1, &[], 1);
        assert!(ix.touch_if_unchanged("/p/a.jpg", 100, 1, 2).unwrap());
        assert!(!ix.touch_if_unchanged("/p/a.jpg", 100, 2, 2).unwrap());
        assert!(!ix.touch_if_unchanged("/p/missing.jpg", 100, 1, 2).unwrap());
        // b wasn't seen in scan 2.
        assert_eq!(ix.prune_unseen("pictures", 2).unwrap(), 1);
        assert_eq!(ix.counts().unwrap().total(), 1);
    }

    #[test]
    fn search_ands_terms_supports_prefix_and_paging() {
        let ix = Index::open_in_memory().unwrap();
        scan(
            &ix,
            "/p/1.jpg",
            1,
            &kws(&["beach", "dog", "phototag:v0.1.0"]),
            1,
        );
        scan(&ix, "/p/2.jpg", 2, &kws(&["beach", "sunset"]), 1);
        scan(&ix, "/p/3.jpg", 3, &kws(&["sea view", "dogs"]), 1);

        let paths = |p: Page<FileRow>| p.items.into_iter().map(|r| r.path).collect::<Vec<_>>();
        assert_eq!(
            paths(ix.search("beach", None, 0, 10).unwrap()),
            vec!["/p/2.jpg", "/p/1.jpg"]
        );
        assert_eq!(
            paths(ix.search("beach dog", None, 0, 10).unwrap()),
            vec!["/p/1.jpg"]
        );
        assert_eq!(
            paths(ix.search("dog*", None, 0, 10).unwrap()),
            vec!["/p/3.jpg", "/p/1.jpg"]
        );
        assert_eq!(
            paths(ix.search("view", None, 0, 10).unwrap()),
            vec!["/p/3.jpg"]
        );
        assert_eq!(
            paths(ix.search("\"sea view\"", None, 0, 10).unwrap()),
            vec!["/p/3.jpg"]
        );
        assert!(ix
            .search("\"view sea\"", None, 0, 10)
            .unwrap()
            .items
            .is_empty());
        assert_eq!(
            paths(ix.search("BEACH", Some(Status::Tagged), 0, 10).unwrap()),
            vec!["/p/1.jpg"]
        );
        // Bookkeeping keywords aren't searchable.
        assert!(ix.search("phototag", None, 0, 10).unwrap().items.is_empty());

        let p0 = ix.search("", None, 0, 2).unwrap();
        let p1 = ix.search("", None, 1, 2).unwrap();
        assert_eq!(p0.total, 3);
        assert_eq!(paths(p0), vec!["/p/3.jpg", "/p/2.jpg"]);
        assert_eq!(paths(p1), vec!["/p/1.jpg"]);
    }

    #[test]
    fn fts_query_quotes_terms() {
        assert_eq!(fts_query("  "), None);
        assert_eq!(
            fts_query("beach dog*").as_deref(),
            Some("\"beach\" AND \"dog\"*")
        );
        assert_eq!(
            fts_query("a\"b OR (c").as_deref(),
            Some("\"ab\" AND \"OR\" AND \"(c\"")
        );
        assert_eq!(
            fts_query("\"sea view\" dog \"sun\"*").as_deref(),
            Some("\"sea view\" AND \"dog\" AND \"sun\"*")
        );
        assert_eq!(
            fts_query("\"unclosed phrase").as_deref(),
            Some("\"unclosed phrase\"")
        );
        assert_eq!(fts_query("\"\" *").as_deref(), None);
        assert_eq!(keyword_query("sea view"), "\"sea view\"");
        assert_eq!(keyword_query("beach"), "beach");
        // Odd input must not be an FTS syntax error.
        let ix = Index::open_in_memory().unwrap();
        assert!(ix.search("\"(*) NEAR AND OR -x", None, 0, 10).is_ok());
    }

    #[test]
    fn edits_mark_user_keywords_and_log_events() {
        let ix = Index::open_in_memory().unwrap();
        let id = scan(&ix, "/p/a.jpg", 1, &kws(&["beach", "phototag:v0.1.0"]), 1);
        ix.set_keywords(
            id,
            &kws(&["beach", "dog", "phototag:v0.1.0"]),
            &kws(&["dog"]),
            "added dog",
        )
        .unwrap();
        let row = ix.file(id).unwrap().unwrap();
        assert_eq!(words(&row)[1], ("dog".into(), Source::User));
        let events = ix.events_for(id, 10).unwrap();
        assert_eq!(events[0].kind, "edited");
        assert_eq!(ix.recent_events(10).unwrap().len(), 1);
        assert_eq!(ix.events_since("edited", 0).unwrap(), 1);
    }

    #[test]
    fn failures_and_recent_tagged_pages() {
        let ix = Index::open_in_memory().unwrap();
        let a = scan(&ix, "/p/a.jpg", 1, &[], 1);
        let b = scan(&ix, "/p/b.heic", 1, &[], 1);
        let c = scan(&ix, "/p/c.jpg", 1, &[], 1);
        ix.mark_failed(a, "timeout", 1).unwrap();
        ix.mark_skipped(b, "can't decode HEIC").unwrap();
        ix.mark_tagged(
            c,
            &kws(&["x", "phototag:v0.1.0"]),
            &kws(&["x"]),
            1,
            None,
            None,
        )
        .unwrap();
        assert_eq!(ix.failures(0, 10).unwrap().total, 2);
        let tagged = ix.recent_tagged(0, 10).unwrap();
        assert_eq!(tagged.total, 1);
        assert_eq!(tagged.items[0].path, "/p/c.jpg");
    }

    #[test]
    fn removing_paths_and_subtrees() {
        let ix = Index::open_in_memory().unwrap();
        scan(&ix, "/p/a/1.jpg", 1, &kws(&["dog"]), 1);
        scan(&ix, "/p/a/b/2.jpg", 1, &[], 1);
        scan(&ix, "/p/ab/3.jpg", 1, &[], 1);
        scan(&ix, "/p/4.jpg", 1, &[], 1);
        assert_eq!(ix.remove_path("/p/4.jpg").unwrap(), 1);
        assert_eq!(ix.remove_under("/p/a").unwrap(), 2);
        // A sibling sharing the prefix stays, and search no longer finds removed files.
        assert_eq!(ix.counts().unwrap().total(), 1);
        assert!(ix.search("dog", None, 0, 10).unwrap().items.is_empty());

        scan(&ix, "/p/ab/5.jpg", 1, &[], 1);
        ix.touch_if_unchanged("/p/ab/3.jpg", 100, 1, 2).unwrap();
        assert_eq!(ix.prune_unseen_under("/p/ab/", 2).unwrap(), 1);
        assert_eq!(ix.counts().unwrap().total(), 1);
    }

    #[test]
    fn settings_round_trip() {
        let ix = Index::open_in_memory().unwrap();
        assert_eq!(ix.get_setting("k").unwrap(), None);
        ix.set_setting("k", &serde_json::json!({"a": 1})).unwrap();
        assert_eq!(
            ix.get_setting("k").unwrap(),
            Some(serde_json::json!({"a": 1}))
        );
        ix.delete_setting("k").unwrap();
        assert_eq!(ix.get_setting("k").unwrap(), None);
    }

    #[test]
    fn reopening_a_file_database_keeps_data() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("sub/index.db");
        {
            let ix = Index::open(&db).unwrap();
            scan(&ix, "/p/a.jpg", 1, &kws(&["dog"]), 1);
        }
        let ix = Index::open(&db).unwrap();
        assert_eq!(ix.counts().unwrap().pending, 1);
    }
}
