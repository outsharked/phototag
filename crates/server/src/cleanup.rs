//! Turns the model's keywords into consistent, searchable ones: the same
//! clean-up `eval/compare.py` applied in the prompt comparison.
//!
//! - lowercase, single spaces, no trailing full stop;
//! - plain Latin text only (Qwen models sometimes slip into Chinese);
//! - at most two words; no colour phrases ("red shirt") or counts ("three people");
//! - the last word made singular ("dogs" -> "dog", "birthday cakes" -> "birthday cake");
//! - synonyms merged ("live music" -> "concert") and filler dropped ("outdoor", "posing");
//! - duplicates dropped, at most `MAX_KEYWORDS`.

use std::collections::HashSet;

pub const MAX_KEYWORDS: usize = 8;

const STOPLIST: &[&str] = &[
    "indoor",
    "outdoor",
    "indoors",
    "outdoors",
    "daytime",
    "nighttime",
    "people",
    "person",
    "casual wear",
    "relaxed",
    "lighting",
    "photo",
    "photograph",
    "picture",
    "image",
    "background",
    "scene",
    "moment",
    "happy",
    "smiling",
    "fun",
    "candid",
    "posing",
    "pose",
];

const SYNONYMS: &[(&str, &str)] = &[
    ("live music", "concert"),
    ("gig", "concert"),
    ("performance", "concert"),
    ("show", "concert"),
    ("kid", "child"),
    ("toddler", "child"),
    ("puppy", "dog"),
    ("kitten", "cat"),
    ("infant", "baby"),
    ("seaside", "beach"),
    ("shore", "beach"),
    ("ocean", "sea"),
];

/// Plurals that the rules below would get wrong, and words that only look plural.
const IRREGULAR: &[(&str, &str)] = &[
    ("children", "child"),
    ("people", "people"),
    ("men", "man"),
    ("women", "woman"),
    ("feet", "foot"),
    ("teeth", "tooth"),
    ("mice", "mouse"),
    ("geese", "goose"),
    ("fish", "fish"),
    ("sheep", "sheep"),
    ("deer", "deer"),
    ("glasses", "glasses"),
    ("sunglasses", "sunglasses"),
    ("dishes", "dish"),
    ("boxes", "box"),
    ("buses", "bus"),
    ("leaves", "leaf"),
    ("knives", "knife"),
    ("wolves", "wolf"),
    ("gras", "gras"),
    ("jeans", "jeans"),
    ("pants", "pants"),
    ("shorts", "shorts"),
    ("scissors", "scissors"),
    ("binoculars", "binoculars"),
    ("series", "series"),
    ("species", "species"),
    ("news", "news"),
    ("clothes", "clothes"),
    ("stairs", "stairs"),
    ("goggles", "goggles"),
];

const COLOURS: &[&str] = &[
    "red",
    "orange",
    "yellow",
    "green",
    "blue",
    "purple",
    "pink",
    "brown",
    "black",
    "white",
    "gray",
    "grey",
    "beige",
    "tan",
    "teal",
    "turquoise",
    "gold",
    "golden",
    "silver",
    "colorful",
    "colourful",
];

const NUMBER_WORDS: &[&str] = &[
    "one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten", "several",
    "many", "multiple",
];

/// The singular of one word, by simple English rules.
pub fn singular(word: &str) -> String {
    if word.ends_with("'s") {
        return word.to_string();
    }
    if let Some((_, s)) = IRREGULAR.iter().find(|(p, _)| *p == word) {
        return s.to_string();
    }
    if let Some(stem) = word.strip_suffix("sses") {
        return format!("{stem}ss");
    }
    if word.len() <= 3 || ["ss", "us", "is", "ics"].iter().any(|e| word.ends_with(e)) {
        return word.to_string();
    }
    if word.len() > 4 {
        if let Some(stem) = word.strip_suffix("ies") {
            return format!("{stem}y");
        }
    }
    for e in ["ches", "shes", "xes"] {
        if word.ends_with(e) {
            return word[..word.len() - 2].to_string();
        }
    }
    word.strip_suffix('s').unwrap_or(word).to_string()
}

/// `^[a-z][a-z0-9' -]*$`
fn is_plain_latin(k: &str) -> bool {
    let mut chars = k.chars();
    chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || " '-".contains(c))
}

fn starts_with_number(k: &str) -> bool {
    let first = k.split(' ').next().unwrap_or("");
    first.chars().all(|c| c.is_ascii_digit()) && !first.is_empty() || NUMBER_WORDS.contains(&first)
}

/// Cleans one keyword; `None` drops it.
fn clean_one(raw: &str) -> Option<String> {
    let k = raw
        .trim()
        .trim_end_matches('.')
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if k.is_empty() || !is_plain_latin(&k) || starts_with_number(&k) {
        return None;
    }
    let mut words: Vec<String> = k.split(' ').map(str::to_string).collect();
    if words.len() > 2 || COLOURS.contains(&words[0].as_str()) {
        return None;
    }
    let last = words.pop().expect("not empty");
    words.push(singular(&last));
    let k = words.join(" ");
    let k = SYNONYMS
        .iter()
        .find(|(from, _)| *from == k)
        .map(|(_, to)| to.to_string())
        .unwrap_or(k);
    if STOPLIST.contains(&k.as_str()) {
        return None;
    }
    Some(k)
}

/// Cleans the model's keywords, in order, dropping duplicates.
pub fn clean_keywords<S: AsRef<str>>(raw: &[S]) -> Vec<String> {
    let mut seen = HashSet::new();
    raw.iter()
        .filter_map(|k| clean_one(k.as_ref()))
        .filter(|k| seen.insert(k.clone()))
        .take(MAX_KEYWORDS)
        .collect()
}

/// The caption as one plain line: whitespace collapsed, at most 500 characters.
pub fn clean_caption(raw: &str) -> Option<String> {
    let c = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if c.is_empty() {
        return None;
    }
    Some(c.chars().take(500).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn makes_the_last_word_singular() {
        for (plural, one) in [
            ("dogs", "dog"),
            ("parties", "party"),
            ("dresses", "dress"),
            ("boxes", "box"),
            ("children", "child"),
            ("glass", "glass"),
            ("bus", "bus"),
            ("sunglasses", "sunglasses"),
            ("jack daniel's", "jack daniel's"),
        ] {
            assert_eq!(singular(plural), one, "{plural}");
        }
        assert_eq!(clean_keywords(&["Birthday Cakes"]), ["birthday cake"]);
        assert_eq!(clean_keywords(&["mardi gras"]), ["mardi gras"]);
    }

    #[test]
    fn merges_synonyms_and_drops_filler_colours_counts_and_duplicates() {
        assert_eq!(
            clean_keywords(&[
                "Concert",
                "live music",
                "outdoor",
                "three people",
                "2 dogs",
                "red shirt",
                "posing",
                "Dogs",
                "kid",
            ]),
            ["concert", "dog", "child"]
        );
    }

    #[test]
    fn drops_non_latin_and_long_phrases_and_caps_the_count() {
        assert_eq!(
            clean_keywords(&["演唱会", "a very long phrase", "beach."]),
            ["beach"]
        );
        let many: Vec<String> = (0..20).map(|i| format!("thing{i}")).collect();
        assert_eq!(clean_keywords(&many).len(), MAX_KEYWORDS);
    }

    #[test]
    fn caption_is_one_line() {
        assert_eq!(
            clean_caption("  A dog\n on a   beach. ").as_deref(),
            Some("A dog on a beach.")
        );
        assert_eq!(clean_caption("  "), None);
    }
}
