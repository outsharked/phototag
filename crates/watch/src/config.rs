use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::Deserialize;

use crate::ignore::IgnoreRules;

#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    pub server_url: String,
    #[serde(default)]
    pub roots: Vec<RootConfig>,
    #[serde(default)]
    pub watch: WatchSettings,
    #[serde(default)]
    pub service: ServiceSettings,
    #[serde(default)]
    pub faces: crate::faces::FaceSettings,
}

/// Settings for `--serve` (the long-running service with the web UI).
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct ServiceSettings {
    /// SQLite index (a rebuildable cache of what's on disk).
    pub index_path: PathBuf,
    /// Thumbnail/preview cache. Keep it on local disk, not the photo share.
    pub cache_dir: PathBuf,
    /// Address the web UI listens on.
    pub listen_addr: String,
    /// Seconds between full scans of the roots. Default: daily, or weekly
    /// when a change feed is configured (it covers changes in between).
    pub scan_interval_secs: Option<u64>,
    /// Attempts per file before it stays `failed` (until retried by hand).
    pub max_attempts: i64,
    /// Optional fsfeed change feed (see FeedConfig).
    pub changes: Option<FeedConfig>,
    /// When to start no new tagging, in local time: `["Mon-Fri 09:00-18:00"]`. See
    /// [`crate::quiet`] for the format.
    pub quiet_hours: Vec<crate::quiet::QuietWindow>,
}

/// An fsfeed server (github.com/jamietre/fsfeed) on the machine that owns the
/// photos. phototag polls it for changed paths instead of relying on
/// inotify, which doesn't work over SMB/NFS.
#[derive(Debug, Clone, Deserialize)]
pub struct FeedConfig {
    /// Base URL, e.g. http://nas:8095
    pub url: String,
    /// Environment variable holding the bearer token (kept out of the TOML).
    #[serde(default = "default_token_env")]
    pub token_env: String,
    /// Seconds between polls.
    #[serde(default = "default_feed_interval")]
    pub interval_secs: u64,
    /// fsfeed root name -> phototag root name.
    pub roots: std::collections::BTreeMap<String, String>,
}

fn default_token_env() -> String {
    "PHOTOTAG_FSFEED_TOKEN".into()
}

fn default_feed_interval() -> u64 {
    300
}

impl ServiceSettings {
    /// The full-scan interval in effect.
    pub fn scan_interval(&self) -> std::time::Duration {
        let default = if self.changes.is_some() {
            7 * 24 * 3600
        } else {
            24 * 3600
        };
        std::time::Duration::from_secs(self.scan_interval_secs.unwrap_or(default))
    }
}

impl Default for ServiceSettings {
    fn default() -> Self {
        ServiceSettings {
            index_path: "phototag-index.db".into(),
            cache_dir: "phototag-cache".into(),
            listen_addr: "0.0.0.0:8081".into(),
            scan_interval_secs: None,
            changes: None,
            max_attempts: 3,
            quiet_hours: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize, serde::Serialize)]
pub struct RootConfig {
    pub name: String,
    pub path: PathBuf,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct WatchSettings {
    pub extensions: Vec<String>,
    /// Video and audio to transcribe (see `media.rs`); empty turns transcription off.
    pub media_extensions: Vec<String>,
    pub debounce_ms: u64,
    /// Directory names skipped entirely (NAS housekeeping: thumbnails,
    /// recycle bins, snapshots). Synology's `@eaDir` holds JPEG thumbnails of
    /// every photo, which would otherwise be tagged as photos.
    pub ignore_dirs: Vec<String>,
    /// Gitignore-style patterns for what to leave alone, relative to each root (see `ignore.rs`).
    pub ignore: Vec<String>,
}

/// NAS housekeeping directories (Synology, QNAP) skipped by default.
pub const DEFAULT_IGNORE_DIRS: &[&str] = &[
    "@eaDir",
    "#recycle",
    "#snapshot",
    ".SynologyWorkingDirectory",
    "@tmp",
    ".@__thumb",
    "@Recycle",
];

impl Default for WatchSettings {
    fn default() -> Self {
        WatchSettings {
            extensions: vec![
                "jpg".into(),
                "jpeg".into(),
                "png".into(),
                "tif".into(),
                "tiff".into(),
                "webp".into(),
                "heic".into(),
            ],
            media_extensions: DEFAULT_MEDIA_EXTENSIONS
                .iter()
                .map(|s| s.to_string())
                .collect(),
            debounce_ms: 2000,
            ignore_dirs: DEFAULT_IGNORE_DIRS.iter().map(|s| s.to_string()).collect(),
            ignore: Vec::new(),
        }
    }
}

impl WatchSettings {
    /// What to skip, compiled. Fails with one message per bad pattern.
    pub fn ignore_rules(&self) -> std::result::Result<IgnoreRules, Vec<String>> {
        IgnoreRules::new(&self.ignore_dirs, &self.ignore)
    }

    /// True if `path` is a photo, video or audio file this service handles.
    pub fn matches_extension(&self, path: &Path) -> bool {
        self.is_photo(path) || self.is_media(path)
    }

    /// True if `path`'s extension (case-insensitive) is a photo extension.
    pub fn is_photo(&self, path: &Path) -> bool {
        has_extension(path, &self.extensions)
    }

    /// True if `path`'s extension (case-insensitive) is a video or audio extension.
    pub fn is_media(&self, path: &Path) -> bool {
        has_extension(path, &self.media_extensions)
    }
}

fn has_extension(path: &Path, list: &[String]) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| list.iter().any(|allowed| allowed.eq_ignore_ascii_case(e)))
        .unwrap_or(false)
}

/// Media transcribed by default: the video phones and cameras write, and common audio.
pub const DEFAULT_MEDIA_EXTENSIONS: &[&str] = &[
    // video
    "mp4", "mov", "m4v", "3gp", "mkv", "avi", "mts", "m2ts", "webm", "wmv", "mpg", "mpeg",
    // audio
    "mp3", "m4a", "wav", "flac", "ogg", "opus", "aac", "wma", "amr", "aif", "aiff",
];
pub fn load_config(path: &Path) -> Result<Config> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("reading config file {}", path.display()))?;
    let config: Config =
        toml::from_str(&text).with_context(|| format!("parsing config file {}", path.display()))?;
    if let Err(errors) = config.watch.ignore_rules() {
        bail!("config file {}: {}", path.display(), errors.join("; "));
    }
    config
        .faces
        .validate()
        .with_context(|| format!("config file {}", path.display()))?;
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXAMPLE_TOML: &str = r#"
server_url = "http://phototag-server:8080"

[[roots]]
name = "pictures"
path = "/path/to/pictures"

[[roots]]
name = "second-library"
path = "/path/to/other/photos"

[watch]
extensions = ["jpg", "jpeg", "png", "tiff", "heic"]
debounce_ms = 2000
"#;

    #[test]
    fn parses_multiple_roots() {
        let config: Config = toml::from_str(EXAMPLE_TOML).unwrap();

        assert_eq!(config.server_url, "http://phototag-server:8080");
        assert_eq!(config.roots.len(), 2);
        assert_eq!(config.roots[0].name, "pictures");
        assert_eq!(config.roots[0].path, PathBuf::from("/path/to/pictures"));
        assert_eq!(config.roots[1].name, "second-library");
        assert_eq!(config.watch.debounce_ms, 2000);
    }

    #[test]
    fn watch_settings_default_when_omitted() {
        let toml = r#"
server_url = "http://phototag-server:8080"

[[roots]]
name = "pictures"
path = "/path/to/pictures"
"#;
        let config: Config = toml::from_str(toml).unwrap();

        assert_eq!(config.watch.debounce_ms, 2000);
        assert!(config.watch.extensions.contains(&"jpg".to_string()));
    }

    #[test]
    fn matches_extension_is_case_insensitive() {
        let settings = WatchSettings::default();

        assert!(settings.matches_extension(Path::new("photo.JPG")));
        assert!(settings.matches_extension(Path::new("photo.heic")));
        assert!(!settings.matches_extension(Path::new("document.pdf")));
    }

    #[test]
    fn nas_housekeeping_dirs_are_ignored_by_default() {
        let rules = WatchSettings::default().ignore_rules().unwrap();
        assert!(rules.is_ignored(Path::new("#recycle/a.jpg"), false));
        assert!(!rules.is_ignored(Path::new("2024/a.jpg"), false));
    }

    #[test]
    fn a_bad_ignore_pattern_fails_the_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.toml");
        let load = |ignore: &str| {
            std::fs::write(
                &path,
                format!("server_url = \"http://x\"\n[watch]\nignore = {ignore}\n"),
            )
            .unwrap();
            load_config(&path)
        };
        assert_eq!(load(r#"["/code/"]"#).unwrap().watch.ignore, ["/code/"]);
        let e = format!("{:#}", load(r##"["#trash/"]"##).unwrap_err());
        assert!(e.contains("#trash/"), "{e}");
    }
}
