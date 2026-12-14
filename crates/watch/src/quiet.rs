//! Quiet hours: times of the week when the worker starts no new tagging (the GPU, and its fans,
//! stay idle). Each window is written `<days> <HH:MM>-<HH:MM>`, e.g. `Mon-Fri 09:00-18:00`,
//! `Sat,Sun 10:00-12:00` or `daily 23:00-07:00`; a window whose end is at or before its start
//! runs past midnight into the next day. Times are the machine's local time.

use std::fmt;
use std::str::FromStr;

use jiff::civil::{DateTime, Weekday};
use jiff::ToSpan;

const DAY_NAMES: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QuietWindow {
    /// Monday first.
    days: [bool; 7],
    /// Minutes after midnight.
    start: u16,
    /// Minutes after midnight, 1..=1440; at or before `start` means "the next day".
    end: u16,
}

impl QuietWindow {
    /// True if minute `minute` of weekday `day` (0 = Monday) falls inside this window.
    fn covers(&self, day: usize, minute: u16) -> bool {
        if self.start < self.end {
            self.days[day] && (self.start..self.end).contains(&minute)
        } else {
            // Runs past midnight: the late part belongs to `day`, the early part to the day before.
            let yesterday = (day + 6) % 7;
            (self.days[day] && minute >= self.start) || (self.days[yesterday] && minute < self.end)
        }
    }
}

fn day_index(w: Weekday) -> usize {
    w.to_monday_zero_offset() as usize
}

fn parse_day(s: &str) -> Option<usize> {
    let s = s.trim().to_lowercase();
    if s.len() < 3 {
        return None;
    }
    DAY_NAMES.iter().position(|d| {
        let full = match *d {
            "Mon" => "monday",
            "Tue" => "tuesday",
            "Wed" => "wednesday",
            "Thu" => "thursday",
            "Fri" => "friday",
            "Sat" => "saturday",
            _ => "sunday",
        };
        full.starts_with(&s)
    })
}

fn parse_days(s: &str) -> Result<[bool; 7], String> {
    let lower = s.trim().to_lowercase();
    if matches!(lower.as_str(), "daily" | "every day" | "everyday" | "*") {
        return Ok([true; 7]);
    }
    if lower == "weekdays" {
        return Ok([true, true, true, true, true, false, false]);
    }
    if lower == "weekends" {
        return Ok([false, false, false, false, false, true, true]);
    }
    let mut days = [false; 7];
    for part in s.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        match part.split_once('-') {
            Some((a, b)) => {
                let (a, b) = (
                    parse_day(a).ok_or_else(|| format!("unknown day {a:?}"))?,
                    parse_day(b).ok_or_else(|| format!("unknown day {b:?}"))?,
                );
                // A range may wrap the week (Fri-Mon).
                let mut d = a;
                loop {
                    days[d] = true;
                    if d == b {
                        break;
                    }
                    d = (d + 1) % 7;
                }
            }
            None => days[parse_day(part).ok_or_else(|| format!("unknown day {part:?}"))?] = true,
        }
    }
    if days == [false; 7] {
        return Err("no days given".into());
    }
    Ok(days)
}

fn parse_time(s: &str, allow_24: bool) -> Result<u16, String> {
    let s = s.trim();
    let (h, m) = s.split_once(':').unwrap_or((s, "0"));
    let (h, m): (u16, u16) = match (h.parse(), m.parse()) {
        (Ok(h), Ok(m)) if m < 60 && (h < 24 || (allow_24 && h == 24 && m == 0)) => (h, m),
        _ => return Err(format!("{s:?} isn't a time like 09:00")),
    };
    Ok(h * 60 + m)
}

impl FromStr for QuietWindow {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        let s = s.trim();
        let (days, times) = s
            .rsplit_once(char::is_whitespace)
            .ok_or_else(|| format!("{s:?}: expected days and times, like Mon-Fri 09:00-18:00"))?;
        let (start, end) = times
            .split_once('-')
            .ok_or_else(|| format!("{s:?}: expected a time range like 09:00-18:00"))?;
        let window = QuietWindow {
            days: parse_days(days).map_err(|e| format!("{s:?}: {e}"))?,
            start: parse_time(start, false).map_err(|e| format!("{s:?}: {e}"))?,
            end: parse_time(end, true).map_err(|e| format!("{s:?}: {e}"))?,
        };
        // Equal times would mean 24 hours, but are almost always a typo; 00:00-24:00 says it.
        if window.start == window.end {
            return Err(format!("{s:?}: the start and end are the same"));
        }
        Ok(window)
    }
}

impl fmt::Display for QuietWindow {
    /// The canonical form, which parses back to the same window.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let days = if self.days == [true; 7] {
            "daily".to_string()
        } else {
            // Runs of consecutive days as ranges: Mon-Fri, Sat,Sun.
            let mut parts = Vec::new();
            let mut i = 0;
            while i < 7 {
                if !self.days[i] {
                    i += 1;
                    continue;
                }
                let start = i;
                while i + 1 < 7 && self.days[i + 1] {
                    i += 1;
                }
                parts.push(if i - start >= 2 {
                    format!("{}-{}", DAY_NAMES[start], DAY_NAMES[i])
                } else if i > start {
                    format!("{},{}", DAY_NAMES[start], DAY_NAMES[i])
                } else {
                    DAY_NAMES[start].to_string()
                });
                i += 1;
            }
            parts.join(",")
        };
        let t = |m: u16| format!("{:02}:{:02}", m / 60, m % 60);
        write!(f, "{days} {}-{}", t(self.start), t(self.end))
    }
}

impl serde::Serialize for QuietWindow {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> serde::Deserialize<'de> for QuietWindow {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

/// True if `at` falls inside any of `windows`.
pub fn is_quiet(windows: &[QuietWindow], at: DateTime) -> bool {
    let (day, minute) = (
        day_index(at.weekday()),
        (at.hour() as u16) * 60 + at.minute() as u16,
    );
    windows.iter().any(|w| w.covers(day, minute))
}

/// When quiet hours in effect at `at` end (windows that touch or overlap count as one), or `None`
/// if `at` isn't in quiet hours. Also `None` if they never end (every minute of the week is quiet).
pub fn quiet_until(windows: &[QuietWindow], at: DateTime) -> Option<DateTime> {
    if !is_quiet(windows, at) {
        return None;
    }
    let mut t = at.with().second(0).subsec_nanosecond(0).build().ok()?;
    for _ in 0..(7 * 24 * 60) {
        t = t.checked_add(1.minute()).ok()?;
        if !is_quiet(windows, t) {
            return Some(t);
        }
    }
    None
}

/// "18:00", or "Mon 09:00" when it isn't today.
pub fn describe_end(at: DateTime, until: DateTime) -> String {
    let time = format!("{:02}:{:02}", until.hour(), until.minute());
    if until.date() == at.date() {
        time
    } else {
        format!("{} {time}", DAY_NAMES[day_index(until.weekday())])
    }
}

/// Parses one window per non-empty line, collecting every problem.
pub fn parse_lines(text: &str) -> Result<Vec<QuietWindow>, Vec<String>> {
    let mut windows = Vec::new();
    let mut errors = Vec::new();
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        match line.parse() {
            Ok(w) => windows.push(w),
            Err(e) => errors.push(format!("Quiet hours: {e}")),
        }
    }
    if errors.is_empty() {
        Ok(windows)
    } else {
        Err(errors)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::civil::date;

    fn w(s: &str) -> QuietWindow {
        s.parse().unwrap()
    }

    // 2026-12-14 is a Monday.
    fn at(day: i8, h: i8, m: i8) -> DateTime {
        date(2026, 12, 14 + day).at(h, m, 0, 0)
    }

    #[test]
    fn parses_and_prints_in_canonical_form() {
        for (input, canonical) in [
            ("Mon-Fri 09:00-18:00", "Mon-Fri 09:00-18:00"),
            ("weekdays 9-18", "Mon-Fri 09:00-18:00"),
            ("sat, sunday 10:00-12:30", "Sat,Sun 10:00-12:30"),
            ("daily 23:00-07:00", "daily 23:00-07:00"),
            ("Fri-Mon 0:00-24:00", "Mon,Fri-Sun 00:00-24:00"),
            ("Mon,Wed,Fri 08:15-09:45", "Mon,Wed,Fri 08:15-09:45"),
        ] {
            let parsed = w(input);
            assert_eq!(parsed.to_string(), canonical, "{input}");
            assert_eq!(w(canonical), parsed, "{canonical} round-trips");
        }
    }

    #[test]
    fn rejects_nonsense_with_a_reason() {
        for (input, why) in [
            ("Mon-Fri", "expected"),
            ("Funday 09:00-10:00", "unknown day"),
            ("Mon 9:00", "time range"),
            ("Mon 25:00-26:00", "isn't a time"),
            ("Mon 09:60-10:00", "isn't a time"),
            ("Mon 09:00-09:00", "the same"),
            ("Mon 24:00-01:00", "isn't a time"),
        ] {
            let err = input.parse::<QuietWindow>().unwrap_err();
            assert!(err.contains(why), "{input}: {err}");
        }
    }

    #[test]
    fn a_daytime_window_covers_its_days_and_hours_only() {
        let ws = [w("Mon-Fri 09:00-18:00")];
        assert!(!is_quiet(&ws, at(0, 8, 59)));
        assert!(is_quiet(&ws, at(0, 9, 0)));
        assert!(is_quiet(&ws, at(4, 17, 59)));
        assert!(!is_quiet(&ws, at(4, 18, 0)), "the end is exclusive");
        assert!(!is_quiet(&ws, at(5, 12, 0)), "Saturday is free");
    }

    #[test]
    fn an_overnight_window_runs_into_the_next_day() {
        let ws = [w("Fri 22:00-06:00")];
        assert!(is_quiet(&ws, at(4, 23, 0)));
        assert!(
            is_quiet(&ws, at(5, 5, 59)),
            "early Saturday belongs to Friday's window"
        );
        assert!(!is_quiet(&ws, at(5, 6, 0)));
        assert!(
            !is_quiet(&ws, at(4, 5, 0)),
            "early Friday belongs to Thursday, which has none"
        );
        // Sunday night wraps to Monday morning.
        let ws = [w("Sun 23:00-01:00")];
        assert!(is_quiet(&ws, at(7, 0, 30)));
    }

    #[test]
    fn quiet_until_finds_the_end_merging_touching_windows() {
        let ws = [w("Mon-Fri 09:00-12:00"), w("Mon-Fri 12:00-18:00")];
        assert_eq!(quiet_until(&ws, at(0, 10, 30)), Some(at(0, 18, 0)));
        assert_eq!(quiet_until(&ws, at(0, 18, 0)), None);
        let ws = [w("Fri 18:00-24:00"), w("Sat,Sun 00:00-24:00")];
        let end = quiet_until(&ws, at(4, 20, 0)).unwrap();
        assert_eq!(end, at(7, 0, 0));
        assert_eq!(describe_end(at(4, 20, 0), end), "Mon 00:00");
        assert_eq!(describe_end(at(0, 10, 0), at(0, 18, 0)), "18:00");
        assert_eq!(
            quiet_until(&[w("daily 00:00-24:00")], at(0, 1, 0)),
            None,
            "never ends"
        );
    }

    #[test]
    fn parse_lines_collects_every_problem() {
        assert_eq!(parse_lines("\n Mon 09:00-10:00 \n\n").unwrap().len(), 1);
        let errs = parse_lines("Mon 09:00-10:00\nbad\nTue 99:00-10:00").unwrap_err();
        assert_eq!(errs.len(), 2);
    }
}
