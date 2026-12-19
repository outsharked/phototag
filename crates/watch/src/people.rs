//! What the People pages ask of the index, and the changes they make there. Finding, matching and
//! writing names is in `faces.rs`.

use anyhow::{ensure, Context, Result};
use rusqlite::{params, OptionalExtension, Row};

use crate::faces::{
    clean_name, dot, from_blob, unwritten, FaceRow, FaceSource, IS_CURRENT, IS_EXAMPLE,
};
use crate::index::{Index, Page};

/// Faces that have a name, on `faces f`.
const IS_NAMED: &str = "f.source IN ('user', 'file', 'auto') AND f.ignored = 0";

#[derive(Debug, Clone, PartialEq)]
pub struct PersonRow {
    pub id: i64,
    pub name: String,
    /// Faces with the name, and faces that may be theirs.
    pub faces: i64,
    pub suggested: i64,
    /// The face to show for them.
    pub cover: Option<i64>,
}

/// Unnamed faces that resemble each other.
#[derive(Debug, Clone, PartialEq)]
pub struct GroupRow {
    pub id: i64,
    pub faces: Vec<i64>,
}

/// A suggested match to say yes or no to.
#[derive(Debug, Clone, PartialEq)]
pub struct Suggestion {
    pub face: FaceRow,
    pub person: i64,
    pub name: String,
    /// The person's faces that resemble it most, best first.
    pub examples: Vec<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FaceList {
    /// Named as this person.
    Person(i64),
    Group(i64),
    /// Unnamed, and like no other.
    Single,
    Ignored,
}

/// What became of a new name for a person.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Renamed {
    Done(i64),
    /// Somebody else has that name.
    Taken,
}

/// Photos whose names couldn't be written.
#[derive(Debug, Clone, PartialEq)]
pub struct NamesFailure {
    pub file: i64,
    pub path: String,
    pub error: String,
}

const FACE_COLUMNS: &str =
    "f.id, f.file_id, f.x, f.y, f.w, f.h, p.name, f.source, f.group_id, f.ignored";

pub(crate) fn face_row(r: &Row) -> rusqlite::Result<FaceRow> {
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
}

impl Index {
    /// Everybody with a face or a suggestion, those with the most faces first.
    pub fn people(&self) -> Result<Vec<PersonRow>> {
        let sql = format!(
            "SELECT p.id, p.name, count(*) FILTER (WHERE {IS_NAMED}) AS named,
                 count(*) FILTER (WHERE f.source = 'suggested'),
                 (SELECT f.id FROM faces f WHERE f.person_id = p.id AND {IS_NAMED}
                  ORDER BY f.source = 'auto', f.w * f.h * f.score DESC LIMIT 1)
             FROM people p JOIN faces f ON f.person_id = p.id
             GROUP BY p.id ORDER BY named DESC, p.name"
        );
        let rows = self
            .conn()
            .prepare_cached(&sql)?
            .query_map([], |r| {
                Ok(PersonRow {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    faces: r.get(2)?,
                    suggested: r.get(3)?,
                    cover: r.get(4)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    pub fn person_name(&self, person: i64) -> Result<Option<String>> {
        Ok(self
            .conn()
            .query_row("SELECT name FROM people WHERE id = ?1", [person], |r| {
                r.get(0)
            })
            .optional()?)
    }

    /// How many groups of two or more unnamed faces there are.
    pub fn group_count(&self) -> Result<i64> {
        Ok(self.conn().query_row(
            "SELECT count(*) FROM (SELECT 1 FROM faces WHERE group_id IS NOT NULL
                 GROUP BY group_id HAVING count(*) > 1)",
            [],
            |r| r.get(0),
        )?)
    }

    /// Groups of two or more unnamed faces, largest first.
    pub fn groups(&self, page: i64, per_page: i64) -> Result<Page<GroupRow>> {
        let total = self.group_count()?;
        let conn = self.conn();
        let items = conn
            .prepare_cached(
                "SELECT group_id, group_concat(id) FROM
                     (SELECT id, group_id FROM faces WHERE group_id IS NOT NULL
                      ORDER BY w * h * score DESC)
                 GROUP BY group_id HAVING count(*) > 1
                 ORDER BY count(*) DESC, group_id LIMIT ?1 OFFSET ?2",
            )?
            .query_map([per_page, page * per_page], |r| {
                let ids: String = r.get(1)?;
                Ok(GroupRow {
                    id: r.get(0)?,
                    faces: ids.split(',').filter_map(|i| i.parse().ok()).collect(),
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(Page { items, total })
    }

    /// Faces of one kind, those in the newest photos first.
    pub fn face_list(&self, list: FaceList, page: i64, per_page: i64) -> Result<Page<FaceRow>> {
        let (condition, id) = match list {
            FaceList::Person(p) => (format!("f.person_id = ?1 AND {IS_NAMED}"), p),
            FaceList::Group(g) => ("f.group_id = ?1".to_string(), g),
            FaceList::Single => (
                "?1 = 0 AND f.group_id IN (SELECT group_id FROM faces
                     WHERE group_id IS NOT NULL GROUP BY group_id HAVING count(*) = 1)"
                    .to_string(),
                0,
            ),
            FaceList::Ignored => ("?1 = 0 AND f.ignored = 1".to_string(), 0),
        };
        let conn = self.conn();
        let total = conn.query_row(
            &format!("SELECT count(*) FROM faces f WHERE {condition}"),
            [id],
            |r| r.get(0),
        )?;
        let items = conn
            .prepare_cached(&format!(
                "SELECT {FACE_COLUMNS} FROM faces f JOIN files n ON n.id = f.file_id
                     LEFT JOIN people p ON p.id = f.person_id
                 WHERE {condition} ORDER BY n.mtime DESC, f.id LIMIT ?2 OFFSET ?3"
            ))?
            .query_map([id, per_page, page * per_page], face_row)?
            .collect::<rusqlite::Result<_>>()?;
        Ok(Page { items, total })
    }

    /// Faces that may be this person's, the likeliest first, and how many there are in all.
    pub fn suggested_as(&self, person: i64, limit: usize) -> Result<Page<FaceRow>> {
        let (faces, examples) = {
            let conn = self.conn();
            let faces: Vec<(FaceRow, Vec<f32>)> = conn
                .prepare_cached(&format!(
                    "SELECT {FACE_COLUMNS}, f.embedding FROM faces f
                         LEFT JOIN people p ON p.id = f.person_id
                     WHERE f.person_id = ?1 AND f.source = 'suggested' AND f.ignored = 0"
                ))?
                .query_map([person], |r| {
                    Ok((face_row(r)?, from_blob(r.get_ref(10)?.as_blob()?)))
                })?
                .collect::<rusqlite::Result<_>>()?;
            (faces, examples_of(&conn, person)?)
        };
        let mut ranked: Vec<(f32, FaceRow)> = faces
            .into_iter()
            .map(|(face, e)| {
                let scores = examples.iter().map(|(_, x)| dot(x, &e));
                (scores.fold(f32::MIN, f32::max), face)
            })
            .collect();
        ranked.sort_by(|a, b| b.0.total_cmp(&a.0));
        let total = ranked.len() as i64;
        ranked.truncate(limit);
        Ok(Page {
            items: ranked.into_iter().map(|(_, f)| f).collect(),
            total,
        })
    }

    /// The first suggestion after the one of person and face `after`, person by person.
    pub fn next_suggestion(&self, after: (i64, i64)) -> Result<Option<Suggestion>> {
        const EXAMPLES: usize = 6;
        let conn = self.conn();
        let found = conn
            .prepare_cached(&format!(
                "SELECT {FACE_COLUMNS}, f.embedding, p.id FROM faces f
                     JOIN people p ON p.id = f.person_id
                 WHERE f.source = 'suggested' AND f.ignored = 0 AND (p.id, f.id) > (?1, ?2)
                 ORDER BY p.id, f.id LIMIT 1"
            ))?
            .query_row([after.0, after.1], |r| {
                let embedding = from_blob(r.get_ref(10)?.as_blob()?);
                Ok((face_row(r)?, embedding, r.get::<_, i64>(11)?))
            })
            .optional()?;
        let Some((face, embedding, person)) = found else {
            return Ok(None);
        };
        let mut examples: Vec<(f32, i64)> = examples_of(&conn, person)?
            .iter()
            .map(|(id, e)| (dot(e, &embedding), *id))
            .collect();
        examples.sort_by(|a, b| b.0.total_cmp(&a.0));
        Ok(Some(Suggestion {
            name: face.person.clone().unwrap_or_default(),
            examples: examples.iter().take(EXAMPLES).map(|e| e.1).collect(),
            face,
            person,
        }))
    }

    pub fn face(&self, id: i64) -> Result<Option<FaceRow>> {
        Ok(self
            .conn()
            .prepare_cached(&format!(
                "SELECT {FACE_COLUMNS} FROM faces f LEFT JOIN people p ON p.id = f.person_id
                 WHERE f.id = ?1"
            ))?
            .query_row([id], face_row)
            .optional()?)
    }

    /// Gives a person another name. If somebody has it already, the two become one person, but
    /// only with `merge`. The photos follow: every face whose name in its file differs is written.
    pub fn rename_person(&self, person: i64, name: &str, merge: bool) -> Result<Renamed> {
        let name = clean_name(name)?;
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let old: String = tx
            .query_row("SELECT name FROM people WHERE id = ?1", [person], |r| {
                r.get(0)
            })
            .optional()?
            .context("no such person")?;
        let taken: Option<i64> = tx
            .query_row(
                "SELECT id FROM people WHERE name = ?1 AND id <> ?2",
                params![name, person],
                |r| r.get(0),
            )
            .optional()?;
        if taken.is_some() && !merge {
            return Ok(Renamed::Taken);
        }
        tx.execute(
            "UPDATE files SET names_attempts = 0 WHERE id IN
                 (SELECT file_id FROM faces WHERE person_id = ?1)",
            [person],
        )?;
        let id = match taken {
            None => {
                tx.execute(
                    "UPDATE people SET name = ?2 WHERE id = ?1",
                    params![person, name],
                )?;
                person
            }
            Some(other) => {
                tx.execute(
                    "INSERT OR IGNORE INTO face_rejections (face_id, person_id)
                         SELECT face_id, ?2 FROM face_rejections WHERE person_id = ?1",
                    [person, other],
                )?;
                tx.execute(
                    "UPDATE faces SET person_id = ?2 WHERE person_id = ?1",
                    [person, other],
                )?;
                tx.execute("DELETE FROM people WHERE id = ?1", [person])?;
                other
            }
        };
        crate::index::log_event_tx(&tx, None, "renamed", Some(&format!("{old} to {name}")))?;
        tx.commit()?;
        Ok(Renamed::Done(id))
    }

    /// Takes faces back from the ignored ones. Call [`Index::rematch_faces`] afterwards.
    pub fn restore_faces(&self, faces: &[i64]) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        for face in faces {
            tx.execute("UPDATE faces SET ignored = 0 WHERE id = ?1", [face])?;
        }
        tx.commit()?;
        Ok(())
    }

    /// The people `faces` are suggested to be: confirms each suggestion. Others are left alone.
    pub fn confirm_faces(&self, faces: &[i64]) -> Result<()> {
        let mut by_name: std::collections::BTreeMap<String, Vec<i64>> = Default::default();
        for id in faces {
            if let Some(name) = self.face(*id)?.and_then(|f| f.person) {
                by_name.entry(name).or_default().push(*id);
            }
        }
        for (name, faces) in by_name {
            self.name_faces(&faces, &name)?;
        }
        Ok(())
    }

    /// Photos with names still to be written.
    pub fn names_to_write(&self, max_attempts: i64) -> Result<i64> {
        let sql = format!(
            "SELECT count(DISTINCT n.id) FROM faces f JOIN files n ON n.id = f.file_id
                 LEFT JOIN people p ON p.id = f.person_id
             WHERE {} AND n.faces_model IS NOT NULL AND n.names_attempts < ?1",
            unwritten()
        );
        Ok(self
            .conn()
            .prepare_cached(&sql)?
            .query_row([max_attempts], |r| r.get(0))?)
    }

    /// Photos that were given up on, and how many there are.
    pub fn names_failures(&self, max_attempts: i64, limit: i64) -> Result<Page<NamesFailure>> {
        let conn = self.conn();
        let total = conn.query_row(
            "SELECT count(*) FROM files WHERE names_attempts >= ?1",
            [max_attempts],
            |r| r.get(0),
        )?;
        let items = conn
            .prepare_cached(
                "SELECT id, path, names_error FROM files WHERE names_attempts >= ?1
                 ORDER BY id LIMIT ?2",
            )?
            .query_map([max_attempts, limit], |r| {
                Ok(NamesFailure {
                    file: r.get(0)?,
                    path: r.get(1)?,
                    error: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(Page { items, total })
    }

    pub fn retry_names(&self) -> Result<()> {
        self.conn().execute(
            "UPDATE files SET names_attempts = 0 WHERE names_attempts > 0",
            [],
        )?;
        Ok(())
    }
}

/// A person's examples: id and embedding.
fn examples_of(conn: &rusqlite::Connection, person: i64) -> Result<Vec<(i64, Vec<f32>)>> {
    let sql = format!(
        "SELECT id, embedding FROM faces WHERE person_id = ?1 AND {IS_EXAMPLE} AND {IS_CURRENT}"
    );
    let rows = conn
        .prepare_cached(&sql)?
        .query_map([person], |r| {
            Ok((r.get(0)?, from_blob(r.get_ref(1)?.as_blob()?)))
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows)
}

/// Parses face ids given as "1,2,3".
pub fn parse_ids(list: &str) -> Result<Vec<i64>> {
    let ids = list.split(',').map(str::trim).filter(|i| !i.is_empty());
    let ids: Vec<i64> = ids
        .map(|i| i.parse().with_context(|| format!("{i:?} isn't a face")))
        .collect::<Result<_>>()?;
    ensure!(!ids.is_empty(), "no faces were selected");
    Ok(ids)
}
