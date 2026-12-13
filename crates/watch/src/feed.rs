//! Polls an fsfeed server (github.com/jamietre/fsfeed) for changed paths and
//! applies them to the index, so a library on a NAS is kept current without
//! inotify (which doesn't work over SMB/NFS).
//!
//! Changes are hints: every one is checked against the disk. The cursor is
//! saved after each page is handled, so a crash replays a page rather than
//! skipping it; handling is idempotent.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde::Deserialize;

use crate::config::FeedConfig;
use crate::index::now;
use crate::service::Service;

#[derive(Debug, Deserialize)]
struct Change {
    path: String,
    #[serde(rename = "type")]
    typ: String,
    op: String,
}

#[derive(Debug, Deserialize)]
struct Response {
    cursor: String,
    #[serde(default)]
    resync: bool,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    more: bool,
    #[serde(default)]
    changes: Vec<Change>,
}

/// The poller's state for the dashboard.
#[derive(Debug, Clone, Default)]
pub struct FeedStatus {
    pub last_poll: Option<i64>,
    pub last_ok: Option<i64>,
    pub last_error: Option<String>,
    pub last_summary: Option<String>,
}

pub struct Feed {
    svc: Arc<Service>,
    cfg: FeedConfig,
    token: String,
    http: reqwest::Client,
}

fn cursor_key(feed_root: &str) -> String {
    format!("fsfeed.cursor.{feed_root}")
}

impl Feed {
    /// Builds the poller; the token is read from the environment variable
    /// named in the config.
    pub fn new(svc: Arc<Service>, cfg: FeedConfig) -> Result<Feed> {
        let token = std::env::var(&cfg.token_env)
            .with_context(|| format!("[service.changes] needs the token in ${}", cfg.token_env))?;
        Feed::with_token(svc, cfg, token)
    }

    pub fn with_token(svc: Arc<Service>, cfg: FeedConfig, token: String) -> Result<Feed> {
        if cfg.roots.is_empty() {
            bail!("[service.changes] roots is empty");
        }
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(60))
            .build()?;
        Ok(Feed {
            svc,
            cfg,
            token,
            http,
        })
    }

    /// Polls every interval forever.
    pub async fn run(self) {
        loop {
            self.poll_all().await;
            tokio::time::sleep(Duration::from_secs(self.cfg.interval_secs)).await;
        }
    }

    /// One round: every mapped root, every page.
    pub async fn poll_all(&self) {
        let mut parts = Vec::new();
        let mut error = None;
        for (feed_root, local_root) in &self.cfg.roots {
            match self.poll_root(feed_root, local_root).await {
                Ok(summary) => parts.push(format!("{feed_root}: {summary}")),
                Err(e) => {
                    tracing::warn!(feed_root, "change feed poll failed: {e:#}");
                    error = Some(format!("{feed_root}: {e:#}"));
                }
            }
        }
        let t = now();
        self.svc.update_feed_status(|s| {
            s.last_poll = Some(t);
            if error.is_none() {
                s.last_ok = Some(t);
            }
            s.last_error = error;
            if !parts.is_empty() {
                s.last_summary = Some(parts.join("; "));
            }
        });
    }

    async fn fetch(&self, root: &str, cursor: Option<&str>) -> Result<Response> {
        // Root names and cursors are URL-safe by construction.
        let mut url = format!("{}/changes?root={root}", self.cfg.url.trim_end_matches('/'));
        if let Some(c) = cursor {
            url.push_str("&cursor=");
            url.push_str(c);
        }
        let resp = self
            .http
            .get(&url)
            .bearer_auth(&self.token)
            .send()
            .await
            .with_context(|| format!("GET {}", self.cfg.url))?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            bail!("fsfeed returned {status}: {}", body.trim());
        }
        resp.json().await.context("parsing fsfeed response")
    }

    async fn poll_root(&self, feed_root: &str, local_root: &str) -> Result<String> {
        let key = cursor_key(feed_root);
        let mut cursor: Option<String> = self
            .svc
            .index
            .get_setting(&key)?
            .and_then(|v| v.as_str().map(str::to_string));
        let (mut files, mut dirs, mut removed) = (0u64, 0u64, 0u64);
        loop {
            let r = self.fetch(feed_root, cursor.as_deref()).await?;
            if r.resync {
                let reason = r.reason.unwrap_or_default();
                tracing::info!(feed_root, reason, "change feed asks for a rescan");
                self.svc.scan_all_fresh().await?;
                self.save(&key, &r.cursor)?;
                return Ok(format!("rescanned ({reason})"));
            }
            for c in &r.changes {
                match (c.typ.as_str(), c.op.as_str()) {
                    ("file", "changed") => {
                        self.svc.scan_file(local_root, &c.path).await?;
                        files += 1;
                    }
                    ("dir", "changed") => {
                        self.svc.scan_subtree(local_root, &c.path).await?;
                        dirs += 1;
                    }
                    (typ, "removed") => {
                        removed += self.svc.forget(local_root, &c.path, typ == "dir")?;
                    }
                    other => tracing::debug!(?other, "ignoring unknown change"),
                }
            }
            self.save(&key, &r.cursor)?;
            cursor = Some(r.cursor);
            if !r.more {
                break;
            }
        }
        Ok(format!(
            "{files} files and {dirs} folders checked, {removed} removed"
        ))
    }

    fn save(&self, key: &str, cursor: &str) -> Result<()> {
        self.svc
            .index
            .set_setting(key, &serde_json::Value::String(cursor.to_string()))
    }
}
