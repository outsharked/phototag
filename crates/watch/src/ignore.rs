//! What phototag leaves alone: housekeeping directories by name (`ignore_dirs`) and gitignore-style
//! patterns (`ignore`). Scans, the change feed, watch mode and backfill all decide with
//! [`IgnoreRules`], so a file one of them skips is skipped by all.

use std::path::{Path, PathBuf};

use ignore::gitignore::{Gitignore, GitignoreBuilder};

/// Compiled from [`crate::config::WatchSettings::ignore_rules`].
#[derive(Debug, Clone)]
pub struct IgnoreRules {
    dirs: Vec<String>,
    patterns: Gitignore,
}

impl IgnoreRules {
    /// Every problem in `patterns` is reported, one message each.
    pub fn new(dirs: &[String], patterns: &[String]) -> Result<IgnoreRules, Vec<String>> {
        let mut errors = Vec::new();
        // Paths are matched relative to a library root, so the builder's own root is empty.
        let mut b = GitignoreBuilder::new("");
        for p in patterns {
            let t = p.trim();
            if t.starts_with('#') {
                // gitignore would take it as a comment: an exclusion that silently does nothing.
                errors.push(format!(
                    "Ignore pattern {p:?}: write \\# for a name starting with #"
                ));
            } else if t.is_empty() {
                errors.push("Ignore pattern is empty".into());
            } else if let Err(e) = b.add_line(None, p) {
                errors.push(format!("Ignore pattern {p:?}: {e}"));
            }
        }
        let patterns = match b.build() {
            Ok(g) => g,
            Err(e) => {
                errors.push(format!("Ignore patterns: {e}"));
                Gitignore::empty()
            }
        };
        if !errors.is_empty() {
            return Err(errors);
        }
        Ok(IgnoreRules {
            dirs: dirs.to_vec(),
            patterns,
        })
    }

    /// True if `rel` (relative to its library root) or a folder it is in is ignored. As in git, an
    /// ignored folder's contents can't be brought back with `!`: walks never go into it.
    pub fn is_ignored(&self, rel: &Path, is_dir: bool) -> bool {
        let mut prefix = PathBuf::new();
        let mut parts = rel.components().peekable();
        while let Some(part) = parts.next() {
            let name = part.as_os_str();
            prefix.push(name);
            let dir = is_dir || parts.peek().is_some();
            if self.dirs.iter().any(|d| name == d.as_str())
                || self.patterns.matched(&prefix, dir).is_ignore()
            {
                return true;
            }
        }
        false
    }

    /// [`Self::is_ignored`] for a full path under `root`. A path outside it isn't ignored.
    pub fn is_ignored_under(&self, root: &Path, path: &Path, is_dir: bool) -> bool {
        path.strip_prefix(root)
            .is_ok_and(|rel| self.is_ignored(rel, is_dir))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules(patterns: &[&str]) -> IgnoreRules {
        let p: Vec<String> = patterns.iter().map(|s| s.to_string()).collect();
        IgnoreRules::new(&["@eaDir".to_string(), "#recycle".to_string()], &p).unwrap()
    }

    fn file(r: &IgnoreRules, p: &str) -> bool {
        r.is_ignored(Path::new(p), false)
    }

    #[test]
    fn housekeeping_dirs_are_ignored_anywhere() {
        let r = rules(&[]);
        assert!(file(&r, "2024/@eaDir/a.jpg/SYNOPHOTO_THUMB_XL.jpg"));
        assert!(file(&r, "#recycle/a.jpg"));
        assert!(!file(&r, "2024/eaDir/a.jpg"));
    }

    #[test]
    fn a_leading_slash_means_the_top_of_the_root() {
        let r = rules(&["/code/", "/to-file/_incoming/"]);
        assert!(file(&r, "code/app/logo.png"));
        assert!(file(&r, "to-file/_incoming/CD Rips/a.flac"));
        assert!(r.is_ignored(Path::new("to-file/_incoming"), true));
        assert!(!r.is_ignored(Path::new("to-file"), true));
        assert!(!file(&r, "to-file/ebay/a.jpg"));
        assert!(!file(&r, "pictures/code/a.jpg"), "only at the top");
        assert!(!file(&r, "code-review/a.jpg"));
    }

    #[test]
    fn names_and_globs_match_at_any_depth() {
        let r = rules(&["Screenshots/", "*.gif", "/cam/**/raw/"]);
        assert!(file(&r, "a/b/Screenshots/1.png"));
        assert!(!file(&r, "a/Screenshots"), "a file, not a folder");
        assert!(file(&r, "a/b.gif"));
        assert!(file(&r, "cam/x/y/raw/1.jpg"));
        assert!(!file(&r, "cam/x/y/1.jpg"));
    }

    #[test]
    fn exceptions_work_like_git() {
        let r = rules(&["/backups/*", "!/backups/phone/", "/code/", "!/code/keep/"]);
        assert!(file(&r, "backups/old/a.jpg"));
        assert!(!file(&r, "backups/phone/a.jpg"));
        assert!(file(&r, "code/keep/a.jpg"), "the folder itself is ignored");
    }

    #[test]
    fn patterns_that_would_do_nothing_or_dont_parse_are_errors() {
        let p = ["#trash/", "", "[z-a]", "\\#ok/"].map(String::from);
        let errors = IgnoreRules::new(&[], &p).unwrap_err();
        assert_eq!(errors.len(), 3, "{errors:?}");
        assert!(errors[0].contains("\\#"));
        assert!(errors[2].contains("[z-a]"));
    }

    #[test]
    fn full_paths_are_matched_below_their_root() {
        let r = rules(&["/photos/"]);
        let root = Path::new("/mnt/photos");
        assert!(!r.is_ignored_under(root, Path::new("/mnt/photos/a.jpg"), false));
        assert!(r.is_ignored_under(root, Path::new("/mnt/photos/photos/a.jpg"), false));
        assert!(!r.is_ignored_under(root, Path::new("/elsewhere/photos/a.jpg"), false));
    }
}
