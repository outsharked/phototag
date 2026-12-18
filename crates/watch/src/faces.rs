//! Whose face is it? Faces found by phototag-server are kept in the index and matched against the
//! ones somebody has named, by the cosine similarity of their embeddings.
//!
//! - **Examples** are faces named by a person (in the UI, or in the file by another tool). A face
//!   this module named itself is never one, so a mistake can't breed more.
//! - A new face is compared with every example, not with an average per person: children change.
//! - A face like nobody known joins the unnamed group it resembles most, to be named together.
//!
//! Design: `docs/specs/2026-12-18-face-recognition-design.md`.

use std::collections::{HashMap, HashSet};

use anyhow::{bail, ensure, Context, Result};
use phototag_common::FacesResponse;
use rusqlite::{params, Connection, OptionalExtension};
use serde::Deserialize;

use crate::index::{log_event_tx, replace_keywords, Index, Source};
use crate::regions::{self, overlap, FilePeople, NameChange, NamedPlace};

/// Average similarity to a group's members from which a face joins it.
const GROUP_SIMILARITY: f32 = 0.40;
/// How much better the best person must fit than the next one to be named without asking.
const MARGIN: f32 = 0.05;
/// Overlap from which a box is the same face as one found there before.
const SAME_PLACE: f32 = 0.5;
/// `files.faces_model` for files that have no faces to find (video, audio).
const NOT_A_PHOTO: &str = "n/a";
/// The index setting holding the model behind the embeddings.
const MODEL_KEY: &str = "faces_model";

/// The `[faces]` section.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FaceSettings {
    pub enabled: bool,
    /// Similarity from which a face gets a person's name without asking.
    pub auto_threshold: f32,
    /// Similarity from which a name is suggested.
    pub suggest_threshold: f32,
    /// Faces with a shorter side than this many pixels are left out: mostly people in the
    /// background, and too small to tell apart.
    pub min_face_px: f32,
    /// Top of the keyword hierarchy people's names are filed under in the photos.
    pub people_root: String,
}

impl Default for FaceSettings {
    fn default() -> Self {
        FaceSettings {
            enabled: false,
            auto_threshold: 0.55,
            suggest_threshold: 0.363,
            min_face_px: 40.0,
            people_root: "People".into(),
        }
    }
}

impl FaceSettings {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            0.0 < self.suggest_threshold
                && self.suggest_threshold <= self.auto_threshold
                && self.auto_threshold <= 1.0,
            "[faces] needs 0 < suggest_threshold <= auto_threshold <= 1"
        );
        ensure!(
            self.min_face_px >= 0.0,
            "[faces] min_face_px can't be negative"
        );
        clean_name(&self.people_root).context("[faces] people_root")?;
        Ok(())
    }
}

/// How a face got its name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FaceSource {
    /// It was in the file.
    File,
    /// Somebody named or confirmed it here.
    User,
    /// A confident match.
    Auto,
    /// A possible match, waiting for a yes or no.
    Suggested,
}

impl FaceSource {
    fn as_str(self) -> &'static str {
        match self {
            FaceSource::File => "file",
            FaceSource::User => "user",
            FaceSource::Auto => "auto",
            FaceSource::Suggested => "suggested",
        }
    }

    fn parse(s: &str) -> Option<FaceSource> {
        Some(match s {
            "file" => FaceSource::File,
            "user" => FaceSource::User,
            "auto" => FaceSource::Auto,
            "suggested" => FaceSource::Suggested,
            _ => return None,
        })
    }
}

/// A face in the index. The box is in fractions of the photo the right way up.
#[derive(Debug, Clone, PartialEq)]
pub struct FaceRow {
    pub id: i64,
    pub file_id: i64,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub person: Option<String>,
    pub source: Option<FaceSource>,
    pub group: Option<i64>,
    pub ignored: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FaceCounts {
    /// Photos looked at, of all that can be.
    pub scanned: i64,
    pub photos: i64,
    pub faces: i64,
    pub named: i64,
    pub suggested: i64,
}

type Embedding = Vec<f32>;

struct Example {
    person: i64,
    embedding: Embedding,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Match {
    Auto(i64),
    Suggested(i64),
    Unknown,
}

/// Summed in lanes, which the compiler can turn into vector instructions: matching a whole library
/// is little else than this.
fn dot(a: &[f32], b: &[f32]) -> f32 {
    let (a, a_rest) = a.as_chunks::<16>();
    let (b, b_rest) = b.as_chunks::<16>();
    let mut lanes = [0.0f32; 16];
    for (a, b) in a.iter().zip(b) {
        for i in 0..16 {
            lanes[i] += a[i] * b[i];
        }
    }
    let rest: f32 = a_rest.iter().zip(b_rest).map(|(x, y)| x * y).sum();
    lanes.iter().sum::<f32>() + rest
}

/// `examples` are in order of person.
fn identify(
    face: &[f32],
    examples: &[Example],
    rejected: &HashSet<i64>,
    settings: &FaceSettings,
) -> Match {
    let mut ranked: Vec<(i64, f32)> = Vec::new();
    for of_one in examples.chunk_by(|a, b| a.person == b.person) {
        let person = of_one[0].person;
        if !rejected.contains(&person) {
            let scores = of_one.iter().map(|e| dot(face, &e.embedding));
            ranked.push((person, scores.fold(f32::MIN, f32::max)));
        }
    }
    ranked.sort_by(|a, b| b.1.total_cmp(&a.1));
    let Some(&(person, score)) = ranked.first() else {
        return Match::Unknown;
    };
    let clear = ranked.get(1).is_none_or(|next| score - next.1 >= MARGIN);
    if score >= settings.auto_threshold && clear {
        Match::Auto(person)
    } else if score >= settings.suggest_threshold {
        Match::Suggested(person)
    } else {
        Match::Unknown
    }
}

/// Faces that resemble each other: the sum and number of their embeddings. The similarity of a
/// face to the sum, over the number, is its average similarity to the members.
#[derive(Debug, Clone)]
struct Group {
    id: i64,
    sum: Embedding,
    n: i64,
}

impl Group {
    fn add(&mut self, face: &[f32]) {
        self.sum.iter_mut().zip(face).for_each(|(s, f)| *s += f);
        self.n += 1;
    }
}

fn closest_group(face: &[f32], groups: &[Group]) -> Option<usize> {
    groups
        .iter()
        .map(|g| dot(face, &g.sum) / g.n as f32)
        .enumerate()
        .max_by(|a, b| a.1.total_cmp(&b.1))
        .filter(|(_, s)| *s >= GROUP_SIMILARITY)
        .map(|(i, _)| i)
}

fn to_blob(v: &[f32]) -> Vec<u8> {
    v.iter().flat_map(|f| f.to_le_bytes()).collect()
}

fn from_blob(b: &[u8]) -> Embedding {
    let words = b.as_chunks::<4>().0;
    words.iter().map(|w| f32::from_le_bytes(*w)).collect()
}

/// A person's name as it will go into files: one keyword, one level of a hierarchy.
fn clean_name(name: &str) -> Result<&str> {
    let name = name.trim();
    ensure!(!name.is_empty(), "the name is empty");
    ensure!(
        !name.contains([',', '/', '|', '\\']) && !name.chars().any(char::is_control),
        "a name can't contain commas, slashes, | or line breaks"
    );
    ensure!(
        !name.to_lowercase().starts_with("phototag:"),
        "names starting with phototag: are reserved"
    );
    Ok(name)
}

/// Embeddings made by the models in use now: only those can be compared.
const IS_CURRENT: &str =
    "model = (SELECT json_extract(value, '$') FROM settings WHERE key = 'faces_model')";
/// Faces that are examples, as a condition on `faces`.
const IS_EXAMPLE: &str = "source IN ('user', 'file') AND person_id IS NOT NULL AND ignored = 0";
/// Faces still looking for a name.
const IS_OPEN: &str = "(source IS NULL OR source = 'suggested') AND ignored = 0";

fn load_examples(conn: &Connection) -> Result<Vec<Example>> {
    let sql = format!("SELECT person_id, embedding FROM faces WHERE {IS_EXAMPLE} AND {IS_CURRENT} ORDER BY person_id");
    let rows = conn
        .prepare_cached(&sql)?
        .query_map([], |r| {
            Ok(Example {
                person: r.get(0)?,
                embedding: from_blob(r.get_ref(1)?.as_blob()?),
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows)
}

fn load_groups(conn: &Connection) -> Result<Vec<Group>> {
    let rows = conn
        .prepare_cached("SELECT id, sum, n FROM face_groups ORDER BY id")?
        .query_map([], |r| {
            Ok(Group {
                id: r.get(0)?,
                sum: from_blob(r.get_ref(1)?.as_blob()?),
                n: r.get(2)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows)
}

fn load_rejected(conn: &Connection, face: i64) -> Result<HashSet<i64>> {
    let rows = conn
        .prepare_cached("SELECT person_id FROM face_rejections WHERE face_id = ?1")?
        .query_map([face], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows)
}

/// Puts a face in the group it resembles most, or a new one.
fn join_group(
    conn: &Connection,
    face: i64,
    embedding: &[f32],
    groups: &mut Vec<Group>,
) -> Result<()> {
    let group = match closest_group(embedding, groups) {
        Some(i) => {
            let g = &mut groups[i];
            g.add(embedding);
            conn.execute(
                "UPDATE face_groups SET sum = ?2, n = ?3 WHERE id = ?1",
                params![g.id, to_blob(&g.sum), g.n],
            )?;
            g.id
        }
        None => {
            conn.execute(
                "INSERT INTO face_groups (sum, n) VALUES (?1, 1)",
                params![to_blob(embedding)],
            )?;
            let id = conn.last_insert_rowid();
            groups.push(Group {
                id,
                sum: embedding.to_vec(),
                n: 1,
            });
            id
        }
    };
    conn.execute(
        "UPDATE faces SET group_id = ?2 WHERE id = ?1",
        params![face, group],
    )?;
    Ok(())
}

/// Records what a face that was still open turned out to be.
fn record(conn: &Connection, face: i64, m: Match) -> Result<()> {
    let (person, source) = match m {
        Match::Auto(p) => (Some(p), Some(FaceSource::Auto)),
        Match::Suggested(p) => (Some(p), Some(FaceSource::Suggested)),
        Match::Unknown => (None, None),
    };
    let sql = format!(
        "UPDATE faces SET person_id = ?2, source = ?3,
             group_id = CASE WHEN ?2 IS NULL THEN group_id END
         WHERE id = ?1 AND {IS_OPEN}"
    );
    conn.prepare_cached(&sql)?
        .execute(params![face, person, source.map(FaceSource::as_str)])?;
    Ok(())
}

struct Known {
    id: i64,
    place: [f32; 4],
    embedding: Embedding,
    model: String,
}

/// A photo to look for faces in, as it was when queued.
#[derive(Debug, Clone, PartialEq)]
pub struct FaceJob {
    pub id: i64,
    pub path: String,
    size: i64,
    mtime: i64,
}

impl FaceJob {
    /// True if the file, now of this size and modification time, is as it was.
    pub fn is_current(&self, size: u64, mtime: i64) -> bool {
        self.size == size as i64 && self.mtime == mtime
    }
}

/// A photo whose file doesn't say what the index does about the people in it.
#[derive(Debug, Clone)]
pub struct NamesJob {
    pub file: FaceJob,
    /// Size of the photo the faces were found in, the right way up.
    pub upright_size: (u32, u32),
    pub changes: Vec<NameChange>,
    /// Plain keywords (lowercase) added for a face earlier.
    pub ours: HashSet<String>,
    faces: Vec<i64>,
}

/// The name a face `f` of person `p` should have in its file.
const WANTED: &str =
    "CASE WHEN f.ignored = 0 AND f.source IN ('user', 'file', 'auto') THEN p.name END";

fn unwritten() -> String {
    format!(
        "(({WANTED}) COLLATE BINARY IS NOT f.written_name
          OR (f.written_name IS NOT NULL AND (f.source = 'auto') <> f.written_auto))"
    )
}

/// The face tables. Like the rest of the index, synchronous: async callers use `spawn_blocking`.
impl Index {
    /// The next file to look for faces in: those that haven't failed first, then newest first.
    pub fn next_face_job(&self, max_attempts: i64) -> Result<Option<FaceJob>> {
        Ok(self
            .conn()
            .prepare_cached(
                "SELECT id, path, size, mtime FROM files
                 WHERE faces_model IS NULL AND faces_attempts < ?1
                 ORDER BY faces_attempts, mtime DESC LIMIT 1",
            )?
            .query_row([max_attempts], |r| {
                Ok(FaceJob {
                    id: r.get(0)?,
                    path: r.get(1)?,
                    size: r.get(2)?,
                    mtime: r.get(3)?,
                })
            })
            .optional()?)
    }

    /// The file isn't a photo: never look at it.
    pub fn skip_faces(&self, file: i64) -> Result<()> {
        self.conn().execute(
            "UPDATE files SET faces_model = ?2 WHERE id = ?1",
            params![file, NOT_A_PHOTO],
        )?;
        Ok(())
    }

    /// Looking for faces failed. With `final_`, it isn't tried again until the file changes.
    pub fn faces_failed(&self, file: i64, error: &str, final_: bool) -> Result<()> {
        self.conn().execute(
            "UPDATE files SET faces_error = ?2, faces_attempts = faces_attempts + 1,
                 faces_model = CASE WHEN ?3 THEN ?4 END
             WHERE id = ?1",
            params![file, error, final_, NOT_A_PHOTO],
        )?;
        Ok(())
    }

    /// Keeps the faces found in a photo, and names the ones it can. A face that was already known
    /// keeps its name, unless the file (`people`) says otherwise: there, names may have been given,
    /// changed or removed with another program. Returns how many faces there are, or `None` when the file has changed since
    /// it was queued, and is to be looked at again.
    pub fn store_faces(
        &self,
        job: &FaceJob,
        found: &FacesResponse,
        people: Option<&FilePeople>,
        settings: &FaceSettings,
    ) -> Result<Option<usize>> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let current: bool = tx
            .query_row(
                "SELECT size = ?2 AND mtime = ?3 FROM files WHERE id = ?1",
                params![job.id, job.size, job.mtime],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(false);
        if !current {
            return Ok(None);
        }
        switch_model(&tx, &found.model)?;

        let mut known: Vec<Known> = tx
            .prepare_cached(
                "SELECT id, x, y, w, h, embedding, model FROM faces WHERE file_id = ?1",
            )?
            .query_map([job.id], |r| {
                Ok(Known {
                    id: r.get(0)?,
                    place: [r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?],
                    embedding: from_blob(r.get_ref(5)?.as_blob()?),
                    model: r.get(6)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        let (width, height) = (found.width as f32, found.height as f32);
        let mut new = Vec::new();
        let mut kept = 0;
        for f in &found.faces {
            if (f.w * width).min(f.h * height) < settings.min_face_px {
                continue;
            }
            kept += 1;
            let place = [f.x, f.y, f.w, f.h];
            // In the same place, and the same person as far as that can be told.
            let same = known.iter().position(|k| {
                overlap(k.place, place) >= SAME_PLACE
                    && (k.model != found.model
                        || dot(&k.embedding, &f.embedding) >= settings.suggest_threshold)
            });
            let blob = to_blob(&f.embedding);
            match same {
                Some(i) => {
                    let k = known.swap_remove(i);
                    tx.execute(
                        "UPDATE faces SET x = ?2, y = ?3, w = ?4, h = ?5, score = ?6,
                             embedding = ?7, model = ?8 WHERE id = ?1",
                        params![k.id, f.x, f.y, f.w, f.h, f.score, blob, found.model],
                    )?;
                    if k.model != found.model {
                        new.push((k.id, &f.embedding));
                    }
                }
                None => {
                    tx.execute(
                        "INSERT INTO faces (file_id, x, y, w, h, score, embedding, model)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                        params![job.id, f.x, f.y, f.w, f.h, f.score, blob, found.model],
                    )?;
                    new.push((tx.last_insert_rowid(), &f.embedding));
                }
            }
        }
        for gone in known {
            tx.execute("DELETE FROM faces WHERE id = ?1", [gone.id])?;
        }
        if let Some(people) = people {
            follow_file(&tx, job.id, people)?;
        }
        if !new.is_empty() {
            let examples = load_examples(&tx)?;
            let mut groups = None;
            let rejected_here = match people {
                Some(p) => rejected_in_file(&tx, p, &settings.people_root)?,
                None => HashSet::new(),
            };
            for (id, embedding) in new {
                let open: bool = tx.query_row(
                    &format!("SELECT {IS_OPEN} FROM faces WHERE id = ?1"),
                    [id],
                    |r| r.get(0),
                )?;
                if !open {
                    continue;
                }
                let mut rejected = load_rejected(&tx, id)?;
                for person in &rejected_here {
                    tx.execute(
                        "INSERT OR IGNORE INTO face_rejections (face_id, person_id) VALUES (?1, ?2)",
                        [id, *person],
                    )?;
                    rejected.insert(*person);
                }
                let m = identify(embedding, &examples, &rejected, settings);
                record(&tx, id, m)?;
                if m == Match::Unknown {
                    let groups = match &mut groups {
                        Some(g) => g,
                        None => groups.insert(load_groups(&tx)?),
                    };
                    join_group(&tx, id, embedding, groups)?;
                }
            }
        }
        tx.execute(
            "UPDATE files SET faces_model = ?2, faces_error = NULL, faces_width = ?3,
                 faces_height = ?4
             WHERE id = ?1",
            params![job.id, found.model, found.width, found.height],
        )?;
        tx.commit()?;
        Ok(Some(kept))
    }

    /// Names faces: they become examples of that person, created if new (names differing only in
    /// case are the same). Call [`Index::rematch_faces`] afterwards.
    pub fn name_faces(&self, faces: &[i64], name: &str) -> Result<()> {
        let name = clean_name(name)?;
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let person = person_named(&tx, name)?;
        for face in faces {
            let n = tx.execute(
                "UPDATE faces SET person_id = ?2, source = 'user', group_id = NULL, ignored = 0
                 WHERE id = ?1",
                params![face, person],
            )?;
            if n == 0 {
                bail!("no face with id {face}");
            }
            tx.execute(
                "DELETE FROM face_rejections WHERE face_id = ?1 AND person_id = ?2",
                params![face, person],
            )?;
            try_writing_again(&tx, *face)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// "That's not them": the faces lose their name (or suggestion) and won't be matched to that
    /// person again. Call [`Index::rematch_faces`] afterwards.
    pub fn reject_faces(&self, faces: &[i64]) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        for face in faces {
            tx.execute(
                "INSERT OR IGNORE INTO face_rejections (face_id, person_id)
                 SELECT id, person_id FROM faces WHERE id = ?1 AND person_id IS NOT NULL",
                [face],
            )?;
            tx.execute(
                "UPDATE faces SET person_id = NULL, source = NULL WHERE id = ?1",
                [face],
            )?;
            try_writing_again(&tx, *face)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Not a face, or nobody worth naming: left out of everything until named after all.
    pub fn ignore_faces(&self, faces: &[i64]) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        for face in faces {
            tx.execute(
                "UPDATE faces SET ignored = 1, person_id = NULL, source = NULL, group_id = NULL
                 WHERE id = ?1",
                [face],
            )?;
            try_writing_again(&tx, *face)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// The next photo to write names into (or take them out of).
    pub fn next_names_job(&self, max_attempts: i64) -> Result<Option<NamesJob>> {
        let conn = self.conn();
        let sql = format!(
            "SELECT n.id, n.path, n.size, n.mtime, n.faces_width, n.faces_height
             FROM faces f JOIN files n ON n.id = f.file_id LEFT JOIN people p ON p.id = f.person_id
             WHERE {} AND n.faces_model IS NOT NULL AND n.names_attempts < ?1
             ORDER BY n.names_attempts, n.id LIMIT 1",
            unwritten()
        );
        let found = conn
            .prepare_cached(&sql)?
            .query_row([max_attempts], |r| {
                let file = FaceJob {
                    id: r.get(0)?,
                    path: r.get(1)?,
                    size: r.get(2)?,
                    mtime: r.get(3)?,
                };
                Ok((file, (r.get(4)?, r.get(5)?)))
            })
            .optional()?;
        let Some((file, upright_size)) = found else {
            return Ok(None);
        };
        let sql = format!(
            "SELECT f.id, f.x, f.y, f.w, f.h, {WANTED}, f.source = 'auto', f.written_name,
                 EXISTS (SELECT 1 FROM face_rejections j JOIN people q ON q.id = j.person_id
                         WHERE j.face_id = f.id AND q.name = f.written_name)
             FROM faces f LEFT JOIN people p ON p.id = f.person_id
             WHERE f.file_id = ?1 AND {} ORDER BY f.x, f.id",
            unwritten()
        );
        let (faces, changes) = conn
            .prepare_cached(&sql)?
            .query_map([file.id], |r| {
                let change = NameChange {
                    place: [r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?],
                    name: r.get(5)?,
                    auto: r.get::<_, Option<bool>>(6)?.unwrap_or(false),
                    was: r.get(7)?,
                    rejected: r.get(8)?,
                };
                Ok((r.get::<_, i64>(0)?, change))
            })?
            .collect::<rusqlite::Result<_>>()?;
        let ours = conn
            .prepare_cached("SELECT keyword FROM keywords WHERE file_id = ?1 AND source = ?2")?
            .query_map(params![file.id, Source::Face.as_str()], |r| {
                Ok(r.get::<_, String>(0)?.to_lowercase())
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(Some(NamesJob {
            file,
            upright_size,
            changes,
            ours,
            faces,
        }))
    }

    /// The file now has the names of `job`, and these keywords.
    pub fn names_written(&self, job: &NamesJob, keywords: &[String]) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        for (face, c) in job.faces.iter().zip(&job.changes) {
            tx.execute(
                "UPDATE faces SET written_name = ?2, written_auto = ?3 WHERE id = ?1",
                params![face, c.name, c.auto && c.name.is_some()],
            )?;
        }
        let named: HashSet<String> = job
            .changes
            .iter()
            .filter_map(|c| Some(c.name.as_ref()?.to_lowercase()))
            .collect();
        replace_keywords(&tx, job.file.id, keywords, |k| {
            if named.contains(&k.to_lowercase()) {
                Source::Face
            } else {
                Source::Existing
            }
        })?;
        let detail: Vec<String> = job
            .changes
            .iter()
            .map(|c| match (&c.name, &c.was) {
                (Some(n), Some(w)) if n != w => format!("{n} (was {w})"),
                (Some(n), _) => n.clone(),
                (None, w) => format!("not {}", w.as_deref().unwrap_or("anyone")),
            })
            .collect();
        log_event_tx(&tx, Some(job.file.id), "people", Some(&detail.join(", ")))?;
        tx.execute(
            "UPDATE files SET names_attempts = 0, names_error = NULL WHERE id = ?1",
            [job.file.id],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn names_failed(&self, file: i64, error: &str) -> Result<()> {
        self.conn().execute(
            "UPDATE files SET names_error = ?2, names_attempts = names_attempts + 1 WHERE id = ?1",
            params![file, error],
        )?;
        Ok(())
    }

    /// Matches every face without a settled name again, after the examples changed. Returns how
    /// many got a name.
    pub fn rematch_faces(&self, settings: &FaceSettings) -> Result<usize> {
        let (open, examples) = {
            let conn = self.conn();
            let open = load_open(&conn)?;
            (open, load_examples(&conn)?)
        };
        // The slow part, without holding up the rest of the index.
        let matches: Vec<(i64, Match)> = open
            .iter()
            .map(|f| {
                (
                    f.id,
                    identify(&f.embedding, &examples, &f.rejected, settings),
                )
            })
            .collect();
        let named = matches
            .iter()
            .filter(|(_, m)| matches!(m, Match::Auto(_)))
            .count();

        let mut conn = self.conn();
        let tx = conn.transaction()?;
        for (id, m) in matches {
            record(&tx, id, m)?;
        }
        // Those no longer suggested to be anyone.
        let mut groups = load_groups(&tx)?;
        for f in load_unknown(&tx, true)? {
            join_group(&tx, f.id, &f.embedding, &mut groups)?;
        }
        drop_empty_groups(&tx)?;
        tx.commit()?;
        Ok(named)
    }

    /// Groups the unnamed faces afresh: the groups formed one face at a time depend on the order.
    pub fn regroup_faces(&self) -> Result<()> {
        let faces = load_unknown(&self.conn(), false)?;
        // The slow part, without holding up the rest of the index.
        let mut groups: Vec<Group> = Vec::new();
        let mut joined = Vec::with_capacity(faces.len());
        for f in &faces {
            let i = closest_group(&f.embedding, &groups).unwrap_or_else(|| {
                groups.push(Group {
                    id: groups.len() as i64 + 1,
                    sum: vec![0.0; f.embedding.len()],
                    n: 0,
                });
                groups.len() - 1
            });
            groups[i].add(&f.embedding);
            joined.push((f.id, groups[i].id));
        }

        let mut conn = self.conn();
        let tx = conn.transaction()?;
        tx.execute_batch("UPDATE faces SET group_id = NULL; DELETE FROM face_groups;")?;
        for g in &groups {
            tx.prepare_cached("INSERT INTO face_groups (id, sum, n) VALUES (?1, ?2, ?3)")?
                .execute(params![g.id, to_blob(&g.sum), g.n])?;
        }
        for (face, group) in joined {
            // Unless it was named or ignored meanwhile.
            let sql = "UPDATE faces SET group_id = ?2
                 WHERE id = ?1 AND source IS NULL AND ignored = 0";
            tx.prepare_cached(sql)?.execute([face, group])?;
        }
        // Found meanwhile.
        for f in load_unknown(&tx, true)? {
            join_group(&tx, f.id, &f.embedding, &mut groups)?;
        }
        drop_empty_groups(&tx)?;
        tx.commit()?;
        Ok(())
    }

    pub fn faces_in(&self, file: i64) -> Result<Vec<FaceRow>> {
        let rows = self
            .conn()
            .prepare_cached(
                "SELECT f.id, f.file_id, f.x, f.y, f.w, f.h, p.name, f.source, f.group_id, f.ignored
                 FROM faces f LEFT JOIN people p ON p.id = f.person_id
                 WHERE f.file_id = ?1 ORDER BY f.x, f.id",
            )?
            .query_map([file], |r| {
                Ok(FaceRow {
                    id: r.get(0)?,
                    file_id: r.get(1)?,
                    x: r.get(2)?,
                    y: r.get(3)?,
                    w: r.get(4)?,
                    h: r.get(5)?,
                    person: r.get(6)?,
                    source: r
                        .get::<_, Option<String>>(7)?
                        .and_then(|s| FaceSource::parse(&s)),
                    group: r.get(8)?,
                    ignored: r.get(9)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    pub fn face_counts(&self) -> Result<FaceCounts> {
        let conn = self.conn();
        let (scanned, photos) = conn.query_row(
            "SELECT count(faces_model), count(*) FROM files WHERE faces_model IS NOT ?1",
            [NOT_A_PHOTO],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let (faces, named, suggested) = conn.query_row(
            "SELECT count(*), count(*) FILTER (WHERE source IN ('user', 'file', 'auto')),
                 count(*) FILTER (WHERE source = 'suggested')
             FROM faces WHERE ignored = 0",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        Ok(FaceCounts {
            scanned,
            photos,
            faces,
            named,
            suggested,
        })
    }
}

/// The person's id; names differing only in case are the same person.
fn person_named(conn: &Connection, name: &str) -> Result<i64> {
    conn.execute("INSERT OR IGNORE INTO people (name) VALUES (?1)", [name])?;
    Ok(
        conn.query_row("SELECT id FROM people WHERE name = ?1", [name], |r| {
            r.get(0)
        })?,
    )
}

/// Somebody has changed the face: failures to write to its file are forgotten.
fn try_writing_again(conn: &Connection, face: i64) -> Result<()> {
    conn.execute(
        "UPDATE files SET names_attempts = 0 WHERE id = (SELECT file_id FROM faces WHERE id = ?1)",
        [face],
    )?;
    Ok(())
}

/// Names that can be written back as they are: one level of a hierarchy.
fn usable(name: &str) -> bool {
    !name.contains(['/', '|']) && !name.chars().any(char::is_control)
}

/// Brings the faces of a file in line with the names in it, wherever those aren't what phototag
/// left there.
fn follow_file(conn: &Connection, file: i64, people: &FilePeople) -> Result<()> {
    let mut named: Vec<NamedPlace> = people.named();
    named.retain(|n| usable(&n.name));
    let faces: Vec<(i64, [f32; 4], Option<String>)> = conn
        .prepare_cached("SELECT id, x, y, w, h, written_name FROM faces WHERE file_id = ?1")?
        .query_map([file], |r| {
            let place = [r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?];
            Ok((r.get(0)?, place, r.get(5)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    for (face, place, written) in faces {
        let closest = named
            .iter()
            .enumerate()
            .map(|(i, n)| (i, overlap(n.place, place)))
            .filter(|(_, o)| *o >= regions::SAME_PLACE)
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(i, _)| named.swap_remove(i));
        match (closest, written) {
            // As phototag left it.
            (Some(n), Some(w)) if n.name == w => {}
            (Some(n), _) => {
                let source = if n.auto {
                    FaceSource::Auto
                } else {
                    FaceSource::File
                };
                conn.execute(
                    "UPDATE faces SET person_id = ?2, source = ?3, written_name = ?4,
                         written_auto = ?5, group_id = NULL, ignored = 0
                     WHERE id = ?1",
                    params![
                        face,
                        person_named(conn, &n.name)?,
                        source.as_str(),
                        n.name,
                        n.auto
                    ],
                )?;
            }
            // Somebody took the name out.
            (None, Some(w)) if people.has_phototag_keywords() && !people.outdated() => {
                conn.execute(
                    "INSERT OR IGNORE INTO face_rejections (face_id, person_id) VALUES (?1, ?2)",
                    [face, person_named(conn, &w)?],
                )?;
                conn.execute(
                    "UPDATE faces SET person_id = NULL, source = NULL, written_name = NULL,
                         written_auto = 0
                     WHERE id = ?1",
                    [face],
                )?;
            }
            // The photo lost all its metadata, phototag's included, or was cropped: the names go
            // in again.
            (None, Some(_)) => {
                conn.execute(
                    "UPDATE faces SET written_name = NULL, written_auto = 0 WHERE id = ?1",
                    [face],
                )?;
            }
            (None, None) => {}
        }
    }
    Ok(())
}

/// The people somebody said aren't in this photo.
fn rejected_in_file(conn: &Connection, people: &FilePeople, root: &str) -> Result<HashSet<i64>> {
    let mut rejected = HashSet::new();
    let mut stmt = conn.prepare_cached("SELECT id, name FROM people")?;
    let mut rows = stmt.query([])?;
    while let Some(r) = rows.next()? {
        if people.rejects(root, &r.get::<_, String>(1)?) {
            rejected.insert(r.get(0)?);
        }
    }
    Ok(rejected)
}

struct Open {
    id: i64,
    embedding: Embedding,
    rejected: HashSet<i64>,
}

/// The faces still looking for a name.
fn load_open(conn: &Connection) -> Result<Vec<Open>> {
    let mut rejected: HashMap<i64, HashSet<i64>> = HashMap::new();
    let mut stmt = conn.prepare_cached("SELECT face_id, person_id FROM face_rejections")?;
    let mut rows = stmt.query([])?;
    while let Some(r) = rows.next()? {
        rejected.entry(r.get(0)?).or_default().insert(r.get(1)?);
    }
    select_open(conn, IS_OPEN, |id| rejected.remove(&id).unwrap_or_default())
}

/// The faces like nobody known; with `loose`, only those in no group.
fn load_unknown(conn: &Connection, loose: bool) -> Result<Vec<Open>> {
    let condition = if loose {
        "source IS NULL AND ignored = 0 AND group_id IS NULL"
    } else {
        "source IS NULL AND ignored = 0"
    };
    select_open(conn, condition, |_| HashSet::new())
}

fn select_open(
    conn: &Connection,
    condition: &str,
    mut rejected: impl FnMut(i64) -> HashSet<i64>,
) -> Result<Vec<Open>> {
    let sql =
        format!("SELECT id, embedding FROM faces WHERE {condition} AND {IS_CURRENT} ORDER BY id");
    let open = conn
        .prepare_cached(&sql)?
        .query_map([], |r| {
            let id = r.get(0)?;
            Ok(Open {
                id,
                embedding: from_blob(r.get_ref(1)?.as_blob()?),
                rejected: rejected(id),
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(open)
}

fn drop_empty_groups(conn: &Connection) -> Result<()> {
    conn.execute(
        "DELETE FROM face_groups WHERE id NOT IN
             (SELECT group_id FROM faces WHERE group_id IS NOT NULL)",
        [],
    )?;
    Ok(())
}

/// When the server's models have changed, every photo is looked at again: embeddings of different
/// models can't be compared. Names stay with the faces in the same place; until a photo's turn
/// comes, its faces are no examples.
fn switch_model(conn: &Connection, model: &str) -> Result<()> {
    let value = serde_json::to_string(model)?;
    let before: Option<String> = conn
        .query_row(
            "SELECT value FROM settings WHERE key = ?1",
            [MODEL_KEY],
            |r| r.get(0),
        )
        .optional()?;
    if before.as_deref() == Some(&value) {
        return Ok(());
    }
    conn.execute(
        "INSERT OR REPLACE INTO settings (key, value) VALUES (?1, ?2)",
        params![MODEL_KEY, value],
    )?;
    if before.is_some() {
        conn.execute(
            "UPDATE files SET faces_model = NULL, faces_attempts = 0 WHERE faces_model <> ?1",
            [NOT_A_PHOTO],
        )?;
        conn.execute_batch("UPDATE faces SET group_id = NULL; DELETE FROM face_groups;")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::ScannedFile;
    use phototag_common::FoundFace;

    /// A face whose similarity to `looks(person, 1.0, _)` is `similarity`; `detail` sets faces of
    /// one person apart.
    fn looks(person: usize, similarity: f32, detail: usize) -> Embedding {
        let mut v = vec![0.0; 128];
        v[person] = similarity;
        v[64 + detail] = (1.0 - similarity * similarity).sqrt();
        v
    }

    fn at(x: f32, embedding: Embedding) -> FoundFace {
        FoundFace {
            x,
            y: 0.1,
            w: 0.1,
            h: 0.1,
            score: 0.9,
            landmarks: [[0.0; 2]; 5],
            embedding,
        }
    }

    fn scan(index: &Index, path: &str, mtime: i64) -> FaceJob {
        let f = ScannedFile {
            path,
            root: "r",
            size: 1,
            mtime,
            keywords: &[],
            description: None,
            marker: None,
        };
        let id = index.upsert_scanned(&f, 1).unwrap();
        FaceJob {
            id,
            path: path.into(),
            size: 1,
            mtime,
        }
    }

    fn store(index: &Index, job: &FaceJob, model: &str, faces: Vec<FoundFace>) -> Option<usize> {
        let found = FacesResponse {
            model: model.into(),
            width: 1000,
            height: 1000,
            faces,
        };
        index
            .store_faces(job, &found, None, &FaceSettings::default())
            .unwrap()
    }

    /// A photo with one face; returns the face.
    fn photo(index: &Index, path: &str, embedding: Embedding) -> FaceRow {
        let job = scan(index, path, 1);
        store(index, &job, "m", vec![at(0.1, embedding)]);
        index.faces_in(job.id).unwrap().remove(0)
    }

    fn again(index: &Index, f: &FaceRow) -> FaceRow {
        let faces = index.faces_in(f.file_id).unwrap();
        faces.into_iter().find(|g| g.id == f.id).unwrap()
    }

    fn named(f: &FaceRow) -> (Option<&str>, Option<FaceSource>) {
        (f.person.as_deref(), f.source)
    }

    #[test]
    fn close_faces_are_named_and_borderline_ones_suggested() {
        let index = Index::open_in_memory().unwrap();
        let anna = photo(&index, "a", looks(0, 1.0, 0));
        index.name_faces(&[anna.id], " Anna ").unwrap();
        let f = |path, similarity| photo(&index, path, looks(0, similarity, 1));
        assert_eq!(named(&f("b", 0.6)), (Some("Anna"), Some(FaceSource::Auto)));
        let maybe = f("c", 0.4);
        assert_eq!(named(&maybe), (Some("Anna"), Some(FaceSource::Suggested)));
        assert_eq!(maybe.group, None);
        let stranger = f("d", 0.3);
        assert_eq!(named(&stranger), (None, None));
        assert!(stranger.group.is_some());
        let counts = index.face_counts().unwrap();
        assert_eq!((counts.scanned, counts.photos), (4, 4));
        assert_eq!((counts.faces, counts.named, counts.suggested), (4, 2, 1));
    }

    #[test]
    fn a_face_like_two_people_is_only_suggested() {
        let example = |person, i| Example {
            person,
            embedding: looks(i, 1.0, 0),
        };
        let mut face = vec![0.0; 128];
        (face[0], face[1]) = (0.71, 0.69);
        let (settings, none) = (FaceSettings::default(), HashSet::new());
        let both = [example(1, 0), example(2, 1)];
        assert_eq!(
            identify(&face, &both, &none, &settings),
            Match::Suggested(1)
        );
        assert_eq!(
            identify(&face, &both[..1], &none, &settings),
            Match::Auto(1)
        );
        assert_eq!(
            identify(&face, &both, &HashSet::from([1]), &settings),
            Match::Auto(2)
        );
    }

    #[test]
    fn faces_named_automatically_are_not_examples() {
        let index = Index::open_in_memory().unwrap();
        let first = photo(&index, "a", looks(0, 1.0, 0));
        index.name_faces(&[first.id], "Anna").unwrap();
        let auto = photo(&index, "b", looks(0, 0.6, 1));
        assert_eq!(auto.source, Some(FaceSource::Auto));
        // Like the automatic one (0.8 of its other part), not like Anna's example.
        let mut v = vec![0.0; 128];
        (v[65], v[70]) = (1.0, 0.0);
        assert_eq!(named(&photo(&index, "c", v.clone())), (None, None));
        // Confirming it makes it one.
        index.name_faces(&[auto.id], "anna").unwrap();
        assert_eq!(named(&photo(&index, "d", v)).0, Some("Anna"));
    }

    #[test]
    fn naming_a_face_names_the_ones_already_seen() {
        let index = Index::open_in_memory().unwrap();
        let faces: Vec<_> = [("a", 1.0), ("b", 0.7), ("c", 0.45)]
            .into_iter()
            .enumerate()
            .map(|(i, (path, s))| photo(&index, path, looks(0, s, i)))
            .collect();
        assert!(faces.iter().all(|f| f.person.is_none()));
        assert_eq!(faces[0].group, faces[1].group);
        index.name_faces(&[faces[0].id], "Anna").unwrap();
        assert_eq!(index.rematch_faces(&FaceSettings::default()).unwrap(), 1);
        let source = |i: usize| again(&index, &faces[i]).source;
        assert_eq!(source(1), Some(FaceSource::Auto));
        assert_eq!(source(2), Some(FaceSource::Suggested));
    }

    #[test]
    fn a_rejected_name_does_not_come_back_unless_given_by_hand() {
        let index = Index::open_in_memory().unwrap();
        let anna = photo(&index, "a", looks(0, 1.0, 0));
        index.name_faces(&[anna.id], "Anna").unwrap();
        let wrong = photo(&index, "b", looks(0, 0.9, 1));
        assert_eq!(wrong.source, Some(FaceSource::Auto));
        index.reject_faces(&[wrong.id]).unwrap();
        index.rematch_faces(&FaceSettings::default()).unwrap();
        let now = again(&index, &wrong);
        assert_eq!(named(&now), (None, None));
        assert!(now.group.is_some());
        index.name_faces(&[wrong.id], "Anna").unwrap();
        assert_eq!(again(&index, &wrong).source, Some(FaceSource::User));
    }

    #[test]
    fn regrouping_puts_like_with_like() {
        let index = Index::open_in_memory().unwrap();
        let faces: Vec<_> = [0, 1, 0, 1, 2]
            .into_iter()
            .enumerate()
            .map(|(i, p)| photo(&index, &format!("{i}"), looks(p, 0.8, i)))
            .collect();
        index.regroup_faces().unwrap();
        let g: Vec<_> = faces.iter().map(|f| again(&index, f).group).collect();
        assert!(g.iter().all(Option::is_some));
        assert_eq!((g[0], g[1]), (g[2], g[3]));
        assert_eq!(HashSet::from([g[0], g[1], g[4]]).len(), 3);
    }

    #[test]
    fn ignored_faces_stay_out_of_everything() {
        let index = Index::open_in_memory().unwrap();
        let (a, b) = (
            photo(&index, "a", looks(0, 1.0, 0)),
            photo(&index, "b", looks(0, 0.9, 1)),
        );
        index.ignore_faces(&[b.id]).unwrap();
        index.name_faces(&[a.id], "Anna").unwrap();
        index.rematch_faces(&FaceSettings::default()).unwrap();
        index.regroup_faces().unwrap();
        let b = again(&index, &b);
        assert_eq!((named(&b), b.group, b.ignored), ((None, None), None, true));
        assert_eq!(index.face_counts().unwrap().faces, 1);
    }

    #[test]
    fn a_changed_photo_is_looked_at_again_and_keeps_its_names() {
        let index = Index::open_in_memory().unwrap();
        let job = scan(&index, "a", 1);
        let two = || vec![at(0.1, looks(0, 1.0, 0)), at(0.6, looks(1, 1.0, 0))];
        assert_eq!(store(&index, &job, "m", two()), Some(2));
        assert_eq!(index.next_face_job(3).unwrap(), None);
        let faces = index.faces_in(job.id).unwrap();
        index.name_faces(&[faces[0].id], "Anna").unwrap();
        index.name_faces(&[faces[1].id], "Ben").unwrap();

        let changed = scan(&index, "a", 2);
        assert_eq!(index.next_face_job(3).unwrap().as_ref(), Some(&changed));
        // What was found in the old version no longer counts.
        assert_eq!(store(&index, &job, "m", two()), None);
        // Anna is where she was; someone else is in Ben's place.
        let found = vec![at(0.11, looks(0, 0.9, 1)), at(0.6, looks(2, 1.0, 0))];
        assert_eq!(store(&index, &changed, "m", found), Some(2));
        let now = index.faces_in(job.id).unwrap();
        assert_eq!((now[0].id, named(&now[0]).0), (faces[0].id, Some("Anna")));
        assert_eq!(named(&now[1]), (None, None));
    }

    #[test]
    fn new_models_look_at_every_photo_again_and_names_stay() {
        let index = Index::open_in_memory().unwrap();
        let (a, b) = (scan(&index, "a", 1), scan(&index, "b", 1));
        store(&index, &a, "m", vec![at(0.1, looks(0, 1.0, 0))]);
        store(&index, &b, "m", vec![at(0.1, looks(0, 1.0, 1))]);
        let face = index.faces_in(a.id).unwrap().remove(0);
        index.name_faces(&[face.id], "Anna").unwrap();

        // Only b is done by the new model so far: a's old embedding means nothing to it.
        store(&index, &b, "m2", vec![at(0.1, looks(0, 1.0, 0))]);
        assert_eq!(index.faces_in(b.id).unwrap()[0].person, None);
        assert_eq!(index.next_face_job(3).unwrap().unwrap().id, a.id);
        store(&index, &a, "m2", vec![at(0.1, looks(5, 1.0, 0))]);
        assert_eq!(again(&index, &face).person.as_deref(), Some("Anna"));
    }

    #[test]
    fn small_faces_are_left_out() {
        let index = Index::open_in_memory().unwrap();
        let job = scan(&index, "a", 1);
        let mut small = at(0.1, looks(0, 1.0, 0));
        small.h = 0.039;
        assert_eq!(store(&index, &job, "m", vec![small]), Some(0));
    }

    #[test]
    fn failures_are_tried_again_a_few_times_after_the_rest() {
        let index = Index::open_in_memory().unwrap();
        let (a, b) = (scan(&index, "a", 2), scan(&index, "b", 1));
        let next = || index.next_face_job(2).unwrap().map(|j| j.id);
        assert_eq!(next(), Some(a.id));
        index.faces_failed(a.id, "no", false).unwrap();
        assert_eq!(next(), Some(b.id));
        index.faces_failed(b.id, "not an image", true).unwrap();
        assert_eq!(next(), Some(a.id));
        index.faces_failed(a.id, "no", false).unwrap();
        assert_eq!(next(), None);
        scan(&index, "b", 5);
        assert_eq!(next(), Some(b.id));
    }

    #[test]
    fn names_that_would_not_survive_in_a_file_are_refused() {
        for bad in ["", "  ", "a,b", "People/Anna", "a|b", "a\nb", "phototag:v1"] {
            assert!(clean_name(bad).is_err(), "{bad:?}");
        }
        assert_eq!(clean_name(" Anna Maria ").unwrap(), "Anna Maria");
    }

    #[test]
    fn thresholds_must_be_in_order() {
        assert!(FaceSettings::default().validate().is_ok());
        let wrong = FaceSettings {
            suggest_threshold: 0.7,
            ..Default::default()
        };
        assert!(wrong.validate().is_err());
    }
}
