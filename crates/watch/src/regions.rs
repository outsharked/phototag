//! Names in the photos themselves: the face regions (`XMP-mwg-rs:RegionInfo`, from the Metadata
//! Working Group) that digiKam, Lightroom and Immich share, and the keywords that go with them.
//!
//! Region positions are relative to the image **as stored**, before its EXIF orientation is
//! applied, which is how digiKam and Immich read them. Everywhere else in phototag a face's place is
//! relative to the photo the right way up.

use std::collections::HashSet;

use serde_json::{json, Map, Value};

use crate::pipeline::{is_phototag_keyword, rejected_keyword};

/// `[x, y, width, height]` from the top left, in fractions of the photo the right way up.
pub type Place = [f32; 4];

/// The description of a region that got its name from a match nobody has confirmed. It keeps such
/// names from being taken for somebody's own when the index is rebuilt from the files.
const AUTO_NOTE: &str = "phototag: matched automatically";

/// Overlap (intersection over union) from which a region is a face phototag found. Low, because
/// programs differ in how much of a head they put in the box (iPhones' are small).
pub const SAME_PLACE: f32 = 0.3;

pub fn overlap(a: Place, b: Place) -> f32 {
    let w = ((a[0] + a[2]).min(b[0] + b[2]) - a[0].max(b[0])).max(0.0);
    let h = ((a[1] + a[3]).min(b[1] + b[3]) - a[1].max(b[1])).max(0.0);
    let both = w * h;
    both / (a[2] * a[3] + b[2] * b[3] - both)
}

/// What a photo says about the people in it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FilePeople {
    /// EXIF orientation, 1 to 8.
    pub orientation: u8,
    /// Size in pixels as stored.
    pub width: u32,
    pub height: u32,
    /// `RegionInfo` as exiftool gives it, or null.
    pub info: Value,
    pub keywords: Vec<String>,
}

/// A name on a face in a file.
#[derive(Debug, Clone, PartialEq)]
pub struct NamedPlace {
    pub place: Place,
    pub name: String,
    /// Matched by phototag, and not confirmed by anyone.
    pub auto: bool,
}

/// A change to make to one face in a file.
#[derive(Debug, Clone, PartialEq)]
pub struct NameChange {
    pub place: Place,
    /// The name it should have, if any.
    pub name: Option<String>,
    pub auto: bool,
    /// The name the file has for it now.
    pub was: Option<String>,
    /// Somebody said it isn't `was`.
    pub rejected: bool,
}

/// What to write. Keywords are added and removed one by one; all others stay as they are.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PeopleEdit {
    pub info: Value,
    /// Names to have in the People hierarchies, and names to take out.
    pub add_people: Vec<String>,
    pub remove_people: Vec<String>,
    pub add_keywords: Vec<String>,
    pub remove_keywords: Vec<String>,
}

/// The keyword saying `name` was rejected in this photo.
fn rejection(root: &str, name: &str) -> String {
    rejected_keyword(&format!("{root}/{name}"))
}

impl FilePeople {
    /// The size the right way up.
    pub fn upright_size(&self) -> (u32, u32) {
        if self.orientation >= 5 {
            (self.height, self.width)
        } else {
            (self.width, self.height)
        }
    }

    /// The named faces. Regions that aren't faces, or whose place can't be told, are left out.
    pub fn named(&self) -> Vec<NamedPlace> {
        if self.outdated() {
            return Vec::new();
        }
        self.regions()
            .iter()
            .filter_map(|r| {
                let name = text(r, "Name")?;
                Some(NamedPlace {
                    place: place_of(r, self.orientation)?,
                    auto: text(r, "Description").as_deref() == Some(AUTO_NOTE),
                    name,
                })
            })
            .collect()
    }

    /// True if the regions are for a photo of another shape: it was cropped or turned since, by a
    /// program that left them as they were, so they're in the wrong places now.
    pub fn outdated(&self) -> bool {
        let side = |k: &str| {
            let v = self.info.get("AppliedToDimensions")?.get(k)?;
            v.as_f64().filter(|v| *v > 0.0)
        };
        let (Some(w), Some(h)) = (side("W"), side("H")) else {
            return false;
        };
        let (width, height) = (f64::from(self.width), f64::from(self.height));
        let same_shape = |w: f64, h: f64| ((w * height) / (h * width) - 1.0).abs() < 0.02;
        // Some programs give the size the right way up.
        !(same_shape(w, h) || self.orientation >= 5 && same_shape(h, w))
    }

    /// True if phototag has written to this file, and so would have left its regions there.
    pub fn has_phototag_keywords(&self) -> bool {
        self.keywords.iter().any(|k| is_phototag_keyword(k))
    }

    pub fn rejects(&self, root: &str, name: &str) -> bool {
        self.keywords.contains(&rejection(root, name))
    }

    fn regions(&self) -> Vec<Value> {
        match self.info.get("RegionList") {
            Some(Value::Array(list)) => list.clone(),
            Some(one @ Value::Object(_)) => vec![one.clone()],
            _ => Vec::new(),
        }
    }

    /// Works out how to make `changes`. `root` is the top of the hierarchy names go in. `ours` are
    /// the plain keywords (lowercase) phototag added for a face: only those may be taken out.
    pub fn edit(&self, changes: &[NameChange], root: &str, ours: &HashSet<String>) -> PeopleEdit {
        let mut regions = self.regions();
        let outdated = self.outdated();
        let mut displaced = Vec::new();
        if outdated {
            // The places mean nothing any more, but the names do: they stay as keywords.
            displaced = regions.iter().filter_map(|r| text(r, "Name")).collect();
            regions.clear();
        }
        for c in changes {
            let closest = regions
                .iter()
                .enumerate()
                .filter_map(|(i, r)| Some((i, overlap(place_of(r, self.orientation)?, c.place))))
                .filter(|(_, o)| *o >= SAME_PLACE)
                .max_by(|a, b| a.1.total_cmp(&b.1));
            match (closest, &c.name) {
                (Some((i, _)), _) => {
                    if let Some(r) = regions[i].as_object_mut() {
                        set_name(r, c.name.as_deref(), c.auto);
                    }
                }
                (None, Some(name)) => {
                    let [x, y, w, h] = stored(c.place, self.orientation);
                    let mut r = Map::new();
                    r.insert(
                        "Area".into(),
                        json!({ "X": round(x + w / 2.0), "Y": round(y + h / 2.0),
                                "W": round(w), "H": round(h), "Unit": "normalized" }),
                    );
                    r.insert("Type".into(), "Face".into());
                    set_name(&mut r, Some(name), c.auto);
                    regions.push(Value::Object(r));
                }
                (None, None) => {}
            }
        }

        let mut edit = PeopleEdit::default();
        let lower = |s: &str| s.to_lowercase();
        let left: HashSet<String> = regions
            .iter()
            .filter(|r| is_face(r))
            .filter_map(|r| text(r, "Name"))
            .collect();
        let push = |list: &mut Vec<String>, s: &str| {
            if !list.iter().any(|l| l == s) {
                list.push(s.to_string());
            }
        };
        for c in changes {
            if let Some(name) = &c.name {
                push(&mut edit.add_people, name);
                if !self.keywords.iter().any(|k| lower(k) == lower(name)) {
                    push(&mut edit.add_keywords, name);
                }
                if self.rejects(root, name) {
                    push(&mut edit.remove_keywords, &rejection(root, name));
                }
            }
            let Some(was) = c.was.as_ref().filter(|w| !left.contains(*w)) else {
                continue;
            };
            push(&mut edit.remove_people, was);
            let still = left.iter().any(|l| lower(l) == lower(was));
            if ours.contains(&lower(was)) {
                for k in self.keywords.iter().filter(|k| lower(k) == lower(was)) {
                    push(&mut edit.remove_keywords, k);
                }
                if still {
                    // Only its spelling changed.
                    let now = left.iter().find(|l| lower(l) == lower(was));
                    push(&mut edit.add_keywords, now.map_or(was, |n| n));
                }
            }
            if c.rejected && !still && !self.rejects(root, was) {
                push(&mut edit.add_keywords, &rejection(root, was));
            }
        }

        for name in &displaced {
            let gone = changes.iter().any(|c| c.was.as_ref() == Some(name));
            if !gone && !self.keywords.iter().any(|k| lower(k) == lower(name)) {
                push(&mut edit.add_keywords, name);
            }
        }

        let mut info = match &self.info {
            Value::Object(o) => o.clone(),
            _ => Map::new(),
        };
        if outdated || !info.contains_key("AppliedToDimensions") {
            info.insert(
                "AppliedToDimensions".into(),
                json!({ "W": self.width, "H": self.height, "Unit": "pixel" }),
            );
        }
        info.insert("RegionList".into(), Value::Array(regions));
        edit.info = Value::Object(info);
        edit
    }
}

impl PeopleEdit {
    /// exiftool arguments for the edit. `iptc`: whether the file can hold IPTC keywords.
    pub fn args(&self, root: &str, iptc: bool) -> Vec<String> {
        let mut args = vec![format!("-XMP-mwg-rs:RegionInfo={}", as_struct(&self.info))];
        // Removing first keeps a name that is already there from being added twice.
        let mut list = |tag: &str, remove: &str, add: Option<&str>| {
            args.push(format!("-{tag}-={remove}"));
            if let Some(a) = add {
                args.push(format!("-{tag}+={a}"));
            }
        };
        let hierarchies = [
            ("XMP-lr:HierarchicalSubject", '|'),
            ("XMP-digiKam:TagsList", '/'),
        ];
        let plain = ["XMP-dc:Subject", "IPTC:Keywords"];
        let plain = &plain[..if iptc { 2 } else { 1 }];
        for (names, add) in [(&self.remove_people, false), (&self.add_people, true)] {
            for name in names {
                for (tag, sep) in hierarchies {
                    let path = format!("{root}{sep}{name}");
                    list(tag, &path, add.then_some(path.as_str()));
                }
            }
        }
        for (keywords, add) in [(&self.remove_keywords, false), (&self.add_keywords, true)] {
            for k in keywords {
                for tag in plain {
                    list(tag, k, add.then_some(k.as_str()));
                }
            }
        }
        args
    }

    /// The file's keywords after the edit.
    pub fn keywords_after(&self, before: &[String]) -> Vec<String> {
        let mut all: Vec<String> = before
            .iter()
            .filter(|k| !self.remove_keywords.contains(k) && !self.add_keywords.contains(k))
            .cloned()
            .collect();
        all.extend(self.add_keywords.iter().cloned());
        all
    }
}

fn round(v: f32) -> f64 {
    (v as f64 * 1e6).round() / 1e6
}

fn set_name(region: &mut Map<String, Value>, name: Option<&str>, auto: bool) {
    let noted = region.get("Description").and_then(Value::as_str) == Some(AUTO_NOTE);
    match name {
        Some(n) => region.insert("Name".into(), n.into()),
        None => region.remove("Name"),
    };
    if auto && name.is_some() {
        region.insert("Description".into(), AUTO_NOTE.into());
    } else if noted {
        region.remove("Description");
    }
}

/// A field's text. exiftool gives a name like "007" as a number.
fn text(region: &Value, field: &str) -> Option<String> {
    let s = match region.get(field)? {
        Value::String(s) => s.trim().to_string(),
        Value::Number(n) => n.to_string(),
        _ => return None,
    };
    (!s.is_empty()).then_some(s)
}

fn is_face(region: &Value) -> bool {
    region
        .get("Type")
        .and_then(Value::as_str)
        .is_none_or(|t| t.eq_ignore_ascii_case("face"))
}

/// A face region's place, the right way up.
fn place_of(region: &Value, orientation: u8) -> Option<Place> {
    let area = region.get("Area")?;
    let normalized = area
        .get("Unit")
        .and_then(Value::as_str)
        .is_none_or(|u| u.eq_ignore_ascii_case("normalized"));
    if !normalized || !is_face(region) {
        return None;
    }
    let number = |k: &str| {
        let v = area.get(k)?;
        let n = v.as_f64().or_else(|| v.as_str()?.parse().ok())?;
        Some(n as f32)
    };
    let (x, y, w, h) = (number("X")?, number("Y")?, number("W")?, number("H")?);
    (w > 0.0 && h > 0.0).then(|| upright([x - w / 2.0, y - h / 2.0, w, h], orientation))
}

/// A place in the stored image, the right way up.
fn upright([x, y, w, h]: Place, orientation: u8) -> Place {
    let (right, below) = (1.0 - x - w, 1.0 - y - h);
    match orientation {
        2 => [right, y, w, h],
        3 => [right, below, w, h],
        4 => [x, below, w, h],
        5 => [y, x, h, w],
        6 => [below, x, h, w],
        7 => [below, right, h, w],
        8 => [y, right, h, w],
        _ => [x, y, w, h],
    }
}

/// The inverse of [`upright`]: a quarter turn is undone by the other one, the rest by themselves.
fn stored(place: Place, orientation: u8) -> Place {
    let back = match orientation {
        6 => 8,
        8 => 6,
        o => o,
    };
    upright(place, back)
}

/// exiftool's notation for structured values: `{Name=Anna,Area={X=0.5}}`.
fn as_struct(v: &Value) -> String {
    match v {
        Value::Object(o) => {
            let fields: Vec<_> = o
                .iter()
                .map(|(k, v)| format!("{k}={}", as_struct(v)))
                .collect();
            format!("{{{}}}", fields.join(","))
        }
        Value::Array(a) => {
            let items: Vec<_> = a.iter().map(as_struct).collect();
            format!("[{}]", items.join(","))
        }
        Value::String(s) => {
            let mut out = String::with_capacity(s.len());
            for c in s.chars() {
                if "|,{}[]".contains(c) || (out.is_empty() && c.is_whitespace()) {
                    out.push('|');
                }
                out.push(c);
            }
            out
        }
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FACE: Place = [0.1, 0.2, 0.2, 0.1];

    fn close(a: Place, b: Place) -> bool {
        a.iter().zip(b).all(|(a, b)| (a - b).abs() < 1e-5)
    }

    fn change(name: Option<&str>, was: Option<&str>) -> NameChange {
        NameChange {
            place: FACE,
            name: name.map(str::to_string),
            auto: false,
            was: was.map(str::to_string),
            rejected: false,
        }
    }

    fn photo(orientation: u8, keywords: &[&str]) -> FilePeople {
        FilePeople {
            orientation,
            width: 400,
            height: 300,
            info: Value::Null,
            keywords: keywords.iter().map(|k| k.to_string()).collect(),
        }
    }

    /// The photo after `changes`.
    fn after(p: &FilePeople, changes: &[NameChange], ours: &[&str]) -> (FilePeople, PeopleEdit) {
        let ours = ours.iter().map(|k| k.to_string()).collect();
        let edit = p.edit(changes, "People", &ours);
        let p = FilePeople {
            info: edit.info.clone(),
            keywords: edit.keywords_after(&p.keywords),
            ..p.clone()
        };
        (p, edit)
    }

    #[test]
    fn a_quarter_turn_moves_the_box_as_other_programs_expect() {
        // Orientation 6: shown turned a quarter right, so the stored top left ends up top right.
        let got = upright([0.0, 0.0, 0.2, 0.1], 6);
        assert!(close(got, [0.9, 0.0, 0.1, 0.2]), "{got:?}");
        for o in 1..=8 {
            let there_and_back = upright(stored(FACE, o), o);
            assert!(close(there_and_back, FACE), "{o}: {there_and_back:?}");
        }
    }

    #[test]
    fn a_new_name_gets_a_region_and_keywords() {
        for orientation in 1..=8 {
            let (p, edit) = after(
                &photo(orientation, &["dog"]),
                &[change(Some("Anna"), None)],
                &[],
            );
            let named = p.named();
            assert_eq!(named.len(), 1);
            assert!(close(named[0].place, FACE));
            assert_eq!((named[0].name.as_str(), named[0].auto), ("Anna", false));
            assert_eq!(p.keywords, ["dog", "Anna"]);
            assert_eq!(edit.add_people, ["Anna"]);
            assert_eq!(p.info["AppliedToDimensions"]["W"], 400);
        }
    }

    #[test]
    fn a_keyword_already_there_is_neither_added_nor_taken_out() {
        let (p, edit) = after(&photo(1, &["anna"]), &[change(Some("Anna"), None)], &[]);
        assert!(edit.add_keywords.is_empty());
        let (p, edit) = after(&p, &[change(None, Some("Anna"))], &[]);
        assert_eq!(p.keywords, ["anna"]);
        assert_eq!(edit.remove_people, ["Anna"]);
        assert!(p.named().is_empty());
    }

    #[test]
    fn a_corrected_name_takes_the_old_one_out() {
        let (p, _) = after(&photo(1, &[]), &[change(Some("Anna"), None)], &[]);
        let (p, edit) = after(&p, &[change(Some("Beth"), Some("Anna"))], &["anna"]);
        assert_eq!(p.keywords, ["Beth"]);
        assert_eq!(p.named()[0].name, "Beth");
        assert_eq!(
            (edit.add_people, edit.remove_people),
            (vec!["Beth".into()], vec!["Anna".into()])
        );
    }

    #[test]
    fn a_name_another_face_still_has_stays() {
        let other = NameChange {
            place: [0.7, 0.7, 0.1, 0.1],
            ..change(Some("Anna"), None)
        };
        let (p, _) = after(&photo(1, &[]), &[change(Some("Anna"), None), other], &[]);
        assert_eq!(p.named().len(), 2);
        let mut wrong = change(None, Some("Anna"));
        wrong.rejected = true;
        let (p, edit) = after(&p, &[wrong], &["anna"]);
        assert_eq!(p.keywords, ["Anna"]);
        assert!(edit.remove_people.is_empty());
        assert_eq!(p.named().len(), 1);
    }

    #[test]
    fn a_rejection_is_kept_in_the_file_until_the_name_is_given_after_all() {
        let (p, _) = after(&photo(1, &[]), &[change(Some("Anna"), None)], &[]);
        let mut wrong = change(None, Some("Anna"));
        wrong.rejected = true;
        let (p, _) = after(&p, &[wrong], &["anna"]);
        assert_eq!(p.keywords, ["phototag:rejected:people/anna"]);
        assert!(p.rejects("People", "Anna"));
        let (p, _) = after(&p, &[change(Some("Anna"), None)], &[]);
        assert_eq!(p.keywords, ["Anna"]);
    }

    #[test]
    fn a_name_can_change_its_spelling() {
        let (p, _) = after(&photo(1, &[]), &[change(Some("anna"), None)], &[]);
        let (p, edit) = after(&p, &[change(Some("Anna"), Some("anna"))], &["anna"]);
        assert_eq!(p.keywords, ["Anna"]);
        assert_eq!(edit.remove_people, ["anna"]);
    }

    #[test]
    fn automatic_names_are_marked_until_confirmed() {
        let mut auto = change(Some("Anna"), None);
        auto.auto = true;
        let (p, _) = after(&photo(1, &[]), &[auto], &[]);
        assert!(p.named()[0].auto);
        let (p, _) = after(&p, &[change(Some("Anna"), Some("Anna"))], &[]);
        assert!(!p.named()[0].auto);
        assert_eq!(p.info["RegionList"][0].get("Description"), None);
    }

    #[test]
    fn regions_from_before_a_crop_are_dropped_but_not_their_names() {
        let mut p = photo(1, &[]);
        let region = |name: &str| {
            json!({ "Name": name, "Type": "Face",
                "Area": { "X": 0.2, "Y": 0.25, "W": 0.2, "H": 0.1, "Unit": "normalized" } })
        };
        p.info = json!({ "AppliedToDimensions": { "W": 300, "H": 300, "Unit": "pixel" },
            "RegionList": [region("Beth")] });
        assert!(p.outdated() && p.named().is_empty());
        let (p, _) = after(&p, &[change(Some("Anna"), None)], &[]);
        assert!(!p.outdated());
        let names: Vec<_> = p.named().into_iter().map(|n| n.name).collect();
        assert_eq!(names, ["Anna"]);
        assert_eq!(p.keywords, ["Anna", "Beth"]);
    }

    #[test]
    fn a_resized_photo_or_a_size_the_right_way_up_is_not_outdated() {
        for (orientation, w, h, outdated) in [
            (1, 4000, 3000, false),
            (6, 3000, 4000, false),
            (1, 3000, 4000, true),
        ] {
            let mut p = photo(orientation, &[]);
            p.info = json!({ "AppliedToDimensions": { "W": w, "H": h, "Unit": "pixel" } });
            assert_eq!(p.outdated(), outdated, "{orientation} {w}x{h}");
        }
    }

    #[test]
    fn what_other_programs_wrote_stays() {
        let mut p = photo(1, &[]);
        let pet = json!({ "Name": "Rex", "Type": "Pet", "Description": "a dog",
            "Area": { "X": 0.2, "Y": 0.25, "W": 0.2, "H": 0.1, "Unit": "normalized" } });
        let dimensions = json!({ "W": 4000, "H": 3000, "Unit": "pixel" });
        p.info = json!({ "AppliedToDimensions": dimensions, "RegionList": [pet] });
        assert!(p.named().is_empty());
        let (p, _) = after(&p, &[change(Some("Anna"), None)], &[]);
        assert_eq!(p.info["RegionList"][0], pet);
        assert_eq!(p.info["AppliedToDimensions"], dimensions);
        assert_eq!(p.named().len(), 1);
    }
}
