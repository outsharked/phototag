//! Settings changed in the UI. They are stored in the index as overrides of
//! the TOML config: a field is stored only when it differs from the file, so
//! "reset" is just deleting the override.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::config::RootConfig;
use crate::index::Index;
use crate::quiet::QuietWindow;
use crate::service::RuntimeSettings;

const KEY: &str = "overrides";

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Overrides {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub roots: Option<Vec<RootConfig>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extensions: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_extensions: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ignore: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scan_interval_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_attempts: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quiet_hours: Option<Vec<QuietWindow>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub faces_enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub faces_auto_threshold: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub faces_suggest_threshold: Option<f32>,
}

impl Overrides {
    pub fn load(index: &Index) -> Result<Overrides> {
        Ok(match index.get_setting(KEY)? {
            Some(v) => serde_json::from_value(v)?,
            None => Overrides::default(),
        })
    }

    pub fn save(&self, index: &Index) -> Result<()> {
        if *self == Overrides::default() {
            index.delete_setting(KEY)
        } else {
            index.set_setting(KEY, &serde_json::to_value(self)?)
        }
    }

    /// The settings to run with: `base` (from the TOML) with overrides applied.
    pub fn apply(&self, base: &RuntimeSettings) -> RuntimeSettings {
        let mut s = base.clone();
        if let Some(r) = &self.roots {
            s.roots = r.clone();
        }
        if let Some(e) = &self.extensions {
            s.watch.extensions = e.clone();
        }
        if let Some(e) = &self.media_extensions {
            s.watch.media_extensions = e.clone();
        }
        if let Some(i) = &self.ignore {
            s.watch.ignore = i.clone();
        }
        if let Some(i) = self.scan_interval_secs {
            s.scan_interval = Duration::from_secs(i);
        }
        if let Some(m) = self.max_attempts {
            s.max_attempts = m;
        }
        if let Some(u) = &self.server_url {
            s.server_url = u.clone();
        }
        if let Some(q) = &self.quiet_hours {
            s.quiet_hours = q.clone();
        }
        if let Some(e) = self.faces_enabled {
            s.faces.enabled = e;
        }
        if let Some(t) = self.faces_auto_threshold {
            s.faces.auto_threshold = t;
        }
        if let Some(t) = self.faces_suggest_threshold {
            s.faces.suggest_threshold = t;
        }
        s
    }

    /// The overrides that turn `base` into `wanted`: only differing fields.
    pub fn diff(base: &RuntimeSettings, wanted: &RuntimeSettings) -> Overrides {
        fn differs<T: PartialEq + Clone>(a: &T, b: &T) -> Option<T> {
            (a != b).then(|| b.clone())
        }
        Overrides {
            roots: differs(&base.roots, &wanted.roots),
            extensions: differs(&base.watch.extensions, &wanted.watch.extensions),
            media_extensions: differs(&base.watch.media_extensions, &wanted.watch.media_extensions),
            ignore: differs(&base.watch.ignore, &wanted.watch.ignore),
            scan_interval_secs: differs(
                &base.scan_interval.as_secs(),
                &wanted.scan_interval.as_secs(),
            ),
            max_attempts: differs(&base.max_attempts, &wanted.max_attempts),
            server_url: differs(&base.server_url, &wanted.server_url),
            quiet_hours: differs(&base.quiet_hours, &wanted.quiet_hours),
            faces_enabled: differs(&base.faces.enabled, &wanted.faces.enabled),
            faces_auto_threshold: differs(&base.faces.auto_threshold, &wanted.faces.auto_threshold),
            faces_suggest_threshold: differs(
                &base.faces.suggest_threshold,
                &wanted.faces.suggest_threshold,
            ),
        }
    }
}

/// The config page's form, as submitted.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct SettingsForm {
    /// One root per line: `name = /path`.
    pub roots: String,
    /// Comma- or space-separated.
    pub extensions: String,
    /// Comma- or space-separated; empty turns transcription off.
    #[serde(default)]
    pub media_extensions: String,
    /// One gitignore-style pattern per line.
    #[serde(default)]
    pub ignore: String,
    pub scan_interval_hours: String,
    pub max_attempts: String,
    pub server_url: String,
    /// One window per line, e.g. `Mon-Fri 09:00-18:00`.
    #[serde(default)]
    pub quiet_hours: String,
    /// A checkbox: absent when not ticked.
    #[serde(default)]
    pub faces_enabled: Option<String>,
    /// Empty: as in the config file.
    #[serde(default)]
    pub faces_auto_threshold: String,
    #[serde(default)]
    pub faces_suggest_threshold: String,
}

impl SettingsForm {
    pub fn from_settings(s: &RuntimeSettings) -> SettingsForm {
        SettingsForm {
            roots: s
                .roots
                .iter()
                .map(|r| format!("{} = {}", r.name, r.path.display()))
                .collect::<Vec<_>>()
                .join("\n"),
            extensions: s.watch.extensions.join(", "),
            media_extensions: s.watch.media_extensions.join(", "),
            ignore: s.watch.ignore.join("\n"),
            scan_interval_hours: format_hours(s.scan_interval.as_secs()),
            max_attempts: s.max_attempts.to_string(),
            server_url: s.server_url.clone(),
            quiet_hours: s
                .quiet_hours
                .iter()
                .map(|w| w.to_string())
                .collect::<Vec<_>>()
                .join("\n"),
            faces_enabled: s.faces.enabled.then(|| "on".to_string()),
            faces_auto_threshold: s.faces.auto_threshold.to_string(),
            faces_suggest_threshold: s.faces.suggest_threshold.to_string(),
        }
    }

    /// Checks the form and builds the settings it describes (on top of
    /// `base` for anything the form doesn't cover). Returns every problem.
    /// Puts `field` back to what `base` has, in this form and in `s`. False if there's no such
    /// field.
    pub fn reset(&mut self, field: &str, base: &RuntimeSettings, s: &mut RuntimeSettings) -> bool {
        let b = SettingsForm::from_settings(base);
        match field {
            "roots" => {
                s.roots = base.roots.clone();
                self.roots = b.roots;
            }
            "extensions" => {
                s.watch.extensions = base.watch.extensions.clone();
                self.extensions = b.extensions;
            }
            "media_extensions" => {
                s.watch.media_extensions = base.watch.media_extensions.clone();
                self.media_extensions = b.media_extensions;
            }
            "ignore" => {
                s.watch.ignore = base.watch.ignore.clone();
                self.ignore = b.ignore;
            }
            "scan_interval" => {
                s.scan_interval = base.scan_interval;
                self.scan_interval_hours = b.scan_interval_hours;
            }
            "max_attempts" => {
                s.max_attempts = base.max_attempts;
                self.max_attempts = b.max_attempts;
            }
            "server_url" => {
                s.server_url = base.server_url.clone();
                self.server_url = b.server_url;
            }
            "quiet_hours" => {
                s.quiet_hours = base.quiet_hours.clone();
                self.quiet_hours = b.quiet_hours;
            }
            "faces" => {
                s.faces = base.faces.clone();
                self.faces_enabled = b.faces_enabled;
                self.faces_auto_threshold = b.faces_auto_threshold;
                self.faces_suggest_threshold = b.faces_suggest_threshold;
            }
            _ => return false,
        }
        true
    }

    pub fn validate(&self, base: &RuntimeSettings) -> Result<RuntimeSettings, Vec<String>> {
        let mut errors = Vec::new();
        let mut s = base.clone();

        let mut roots = Vec::new();
        for (n, line) in self.roots.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let Some((name, path)) = line.split_once('=') else {
                errors.push(format!("Root line {}: expected `name = /path`", n + 1));
                continue;
            };
            let (name, path) = (name.trim(), PathBuf::from(path.trim()));
            if name.is_empty()
                || !name
                    .chars()
                    .all(|c| c.is_alphanumeric() || "-_ .".contains(c))
            {
                errors.push(format!(
                    "Root line {}: the name must be letters, digits, spaces, - _ or .",
                    n + 1
                ));
            } else if roots.iter().any(|r: &RootConfig| r.name == name) {
                errors.push(format!("Root name {name} is used twice"));
            }
            if !path.is_absolute() {
                errors.push(format!("Root {name}: the path must be absolute"));
            } else if !path.is_dir() {
                errors.push(format!(
                    "Root {name}: {} isn't a directory this service can see",
                    path.display()
                ));
            }
            roots.push(RootConfig {
                name: name.to_string(),
                path,
            });
        }
        if roots.is_empty() {
            errors.push("At least one root is needed".into());
        }
        s.roots = roots;

        s.watch.extensions = parse_extensions(&self.extensions, &mut errors);
        if s.watch.extensions.is_empty() {
            errors.push("At least one extension is needed".into());
        }
        s.watch.media_extensions = parse_extensions(&self.media_extensions, &mut errors);
        if let Some(both) = s
            .watch
            .media_extensions
            .iter()
            .find(|v| s.watch.extensions.contains(v))
        {
            errors.push(format!(
                "Extension {both:?} can't be both a photo and media"
            ));
        }
        s.watch.ignore = self
            .ignore
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect();
        if let Err(e) = s.watch.ignore_rules() {
            errors.extend(e);
        }

        match self.scan_interval_hours.trim().parse::<f64>() {
            Ok(h) if h.is_finite() && (0.1..=24.0 * 30.0).contains(&h) => {
                s.scan_interval = Duration::from_secs((h * 3600.0).round() as u64);
            }
            _ => errors.push("Scan interval must be between 0.1 and 720 hours".into()),
        }

        match self.max_attempts.trim().parse::<i64>() {
            Ok(m) if (1..=20).contains(&m) => s.max_attempts = m,
            _ => errors.push("Attempts must be a whole number from 1 to 20".into()),
        }

        let url = self.server_url.trim().trim_end_matches('/');
        if (url.starts_with("http://") || url.starts_with("https://"))
            && url.len() > "https://".len()
        {
            s.server_url = url.to_string();
        } else {
            errors.push("phototag-server URL must start with http:// or https://".into());
        }

        match crate::quiet::parse_lines(&self.quiet_hours) {
            Ok(q) => s.quiet_hours = q,
            Err(e) => errors.extend(e),
        }

        s.faces.enabled = self.faces_enabled.is_some();
        for (typed, value) in [
            (&self.faces_auto_threshold, &mut s.faces.auto_threshold),
            (
                &self.faces_suggest_threshold,
                &mut s.faces.suggest_threshold,
            ),
        ] {
            match typed.trim() {
                "" => {}
                t => match t.parse() {
                    Ok(v) => *value = v,
                    Err(_) => errors.push(format!("Faces: {t:?} isn't a number")),
                },
            }
        }
        let faces = &s.faces;
        if !(0.0 < faces.suggest_threshold
            && faces.suggest_threshold <= faces.auto_threshold
            && faces.auto_threshold <= 1.0)
        {
            errors.push(
                "Faces: the thresholds must be above 0 and at most 1, and the one for suggesting \
                 no higher than the one for naming"
                    .into(),
            );
        }

        if errors.is_empty() {
            Ok(s)
        } else {
            Err(errors)
        }
    }
}

/// Lowercase, without dots, deduplicated; an invalid one is reported.
fn parse_extensions(list: &str, errors: &mut Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for e in list
        .split(|c: char| c == ',' || c.is_whitespace())
        .map(|e| e.trim().trim_start_matches('.').to_lowercase())
        .filter(|e| !e.is_empty())
    {
        if !e.chars().all(|c| c.is_ascii_alphanumeric()) {
            errors.push(format!("Extension {e:?} isn't valid"));
        } else if !out.contains(&e) {
            out.push(e);
        }
    }
    out
}

fn format_hours(secs: u64) -> String {
    let h = secs as f64 / 3600.0;
    if h.fract() == 0.0 {
        format!("{h:.0}")
    } else {
        format!("{h:.2}").trim_end_matches('0').to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::WatchSettings;

    fn base(dir: &std::path::Path) -> RuntimeSettings {
        RuntimeSettings {
            roots: vec![RootConfig {
                name: "pictures".into(),
                path: dir.to_path_buf(),
            }],
            watch: WatchSettings::default(),
            scan_interval: Duration::from_secs(86400),
            max_attempts: 3,
            server_url: "http://tagger:8080".into(),
            quiet_hours: Vec::new(),
            faces: Default::default(),
        }
    }

    #[test]
    fn unchanged_form_gives_no_overrides() {
        let dir = tempfile::tempdir().unwrap();
        let b = base(dir.path());
        let wanted = SettingsForm::from_settings(&b).validate(&b).unwrap();
        assert_eq!(Overrides::diff(&b, &wanted), Overrides::default());
    }

    #[test]
    fn overrides_apply_over_the_file_and_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let b = base(dir.path());
        let mut form = SettingsForm::from_settings(&b);
        form.roots = format!(
            "pictures = {}\nscans = {}",
            dir.path().display(),
            other.path().display()
        );
        form.max_attempts = "5".into();
        form.scan_interval_hours = "1.5".into();
        let wanted = form.validate(&b).unwrap();
        let o = Overrides::diff(&b, &wanted);
        assert_eq!(o.roots.as_ref().unwrap().len(), 2);
        assert_eq!(o.max_attempts, Some(5));
        assert_eq!(o.scan_interval_secs, Some(5400));
        assert_eq!(o.server_url, None, "unchanged fields aren't stored");

        let index = Index::open_in_memory().unwrap();
        o.save(&index).unwrap();
        let loaded = Overrides::load(&index).unwrap();
        assert_eq!(loaded, o);
        let effective = loaded.apply(&b);
        assert_eq!(effective.roots[1].name, "scans");
        assert_eq!(effective.server_url, "http://tagger:8080");
        assert_eq!(
            SettingsForm::from_settings(&effective).scan_interval_hours,
            "1.5"
        );

        // Back to the file's values: the stored overrides disappear.
        Overrides::diff(&b, &b).save(&index).unwrap();
        assert_eq!(index.get_setting(KEY).unwrap(), None);
    }

    #[test]
    fn validation_reports_every_problem() {
        let dir = tempfile::tempdir().unwrap();
        let b = base(dir.path());
        let form = SettingsForm {
            roots: format!(
                "a = /no/such/dir\nbad line\na = {}\nrel = photos",
                dir.path().display()
            ),
            extensions: "jpg, p!ng".into(),
            media_extensions: "mp4 jpg".into(),
            ignore: "/code/\n#trash/".into(),
            scan_interval_hours: "0".into(),
            max_attempts: "x".into(),
            server_url: "tagger:8080".into(),
            quiet_hours: "Mon 09:00-18:00\nlunch".into(),
            ..Default::default()
        };
        let errors = form.validate(&b).unwrap_err();
        let all = errors.join("\n");
        for needle in [
            "isn't a directory",
            "expected `name = /path`",
            "used twice",
            "must be absolute",
            "\"p!ng\"",
            "\"jpg\" can't be both",
            "\"#trash/\"",
            "Scan interval",
            "Attempts",
            "http://",
            "Quiet hours: \"lunch\"",
        ] {
            assert!(all.contains(needle), "missing {needle:?} in:\n{all}");
        }
    }

    #[test]
    fn extensions_are_normalised() {
        let dir = tempfile::tempdir().unwrap();
        let b = base(dir.path());
        let mut form = SettingsForm::from_settings(&b);
        form.extensions = ".JPG png  jpg,tif".into();
        assert_eq!(
            form.validate(&b).unwrap().watch.extensions,
            vec!["jpg", "png", "tif"]
        );
    }

    #[test]
    fn ignore_patterns_are_one_per_line() {
        let dir = tempfile::tempdir().unwrap();
        let b = base(dir.path());
        let mut form = SettingsForm::from_settings(&b);
        form.ignore = " /code/\r\n\r\n/to file/_incoming/ \r\n".into();
        let s = form.validate(&b).unwrap();
        assert_eq!(s.watch.ignore, ["/code/", "/to file/_incoming/"]);
        let o = Overrides::diff(&b, &s);
        assert_eq!(o.apply(&b).watch.ignore, s.watch.ignore);
        assert_eq!(
            SettingsForm::from_settings(&s).ignore,
            "/code/\n/to file/_incoming/"
        );
    }

    #[test]
    fn media_extensions_can_be_changed_or_emptied() {
        let dir = tempfile::tempdir().unwrap();
        let b = base(dir.path());
        assert!(b.watch.media_extensions.contains(&"mp4".to_string()));
        let mut form = SettingsForm::from_settings(&b);
        form.media_extensions = ".MOV, mp4".into();
        let s = form.validate(&b).unwrap();
        assert_eq!(s.watch.media_extensions, vec!["mov", "mp4"]);
        let o = Overrides::diff(&b, &s);
        assert_eq!(o.media_extensions, Some(vec!["mov".into(), "mp4".into()]));
        assert_eq!(o.apply(&b).watch.media_extensions, vec!["mov", "mp4"]);

        // Empty turns transcription off.
        form.media_extensions = "  ".into();
        let off = form.validate(&b).unwrap();
        assert!(off.watch.media_extensions.is_empty());
        assert!(!off
            .watch
            .matches_extension(std::path::Path::new("clip.mp4")));
    }
}
