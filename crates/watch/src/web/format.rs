//! Small display helpers for the UI.

/// "just now", "5 min ago", "3 h ago", "2 days ago".
pub fn ago(at: i64, now: i64) -> String {
    let d = (now - at).max(0);
    if d < 60 {
        "just now".into()
    } else {
        format!("{} ago", duration(d))
    }
}

/// A rough human duration: "45 s", "12 min", "3 h 20 min", "4 days".
pub fn duration(secs: i64) -> String {
    let s = secs.max(0);
    if s < 60 {
        format!("{s} s")
    } else if s < 3600 {
        format!("{} min", s / 60)
    } else if s < 48 * 3600 {
        let (h, m) = (s / 3600, (s % 3600) / 60);
        if m == 0 || h >= 10 {
            format!("{h} h")
        } else {
            format!("{h} h {m} min")
        }
    } else {
        format!("{} days", s / 86400)
    }
}

/// Percent-encodes a query-string value.
pub fn url_encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// The last path component, for tile captions.
pub fn file_name(path: &str) -> String {
    std::path::Path::new(path)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats() {
        assert_eq!(ago(100, 130), "just now");
        assert_eq!(ago(0, 300), "5 min ago");
        assert_eq!(duration(45), "45 s");
        assert_eq!(duration(3 * 3600 + 20 * 60), "3 h 20 min");
        assert_eq!(duration(30 * 3600), "30 h");
        assert_eq!(duration(4 * 86400), "4 days");
        assert_eq!(url_encode("sea view/&é"), "sea%20view%2F%26%C3%A9");
        assert_eq!(file_name("/a/b/c.jpg"), "c.jpg");
    }
}
