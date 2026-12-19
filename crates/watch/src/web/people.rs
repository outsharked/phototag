//! The pages to name people: who is known, faces still without a name, and matches to confirm.

use askama::Template;
use axum::{
    extract::{Path, Query, State},
    http::{header, HeaderMap, StatusCode},
    response::{Html, IntoResponse, Redirect, Response},
    routing::{get, post},
    Router,
};

use super::{
    changed_status, file_name, html_escape, keywords_html, pager, percent, render, url_encode, Num,
    Pager, WebResult, WebState,
};
use crate::faces::{FaceRow, FaceSource};
use crate::index::Index;
use crate::people::{parse_ids, FaceList, NamesFailure, PersonRow, Renamed};

/// Faces on a page, and groups on the People page.
const FACES_PER_PAGE: i64 = 120;
const GROUPS_PER_PAGE: i64 = 24;
/// Faces shown of each group there.
const GROUP_SAMPLE: usize = 8;

pub fn routes() -> Router<WebState> {
    Router::new()
        .route("/people", get(people))
        .route("/people/{id}", get(person))
        .route("/people/{id}/rename", post(rename))
        .route("/people/group/{id}", get(group))
        .route("/people/single", get(single))
        .route("/people/ignored", get(ignored))
        .route("/review", get(review))
        .route("/faces/{action}", post(act))
        .route("/face/{id}", get(face_image))
        .route("/photo/{id}/faces", get(in_photo))
        .route("/photo/{id}/faces/{action}", post(act_in_photo))
}

// ---------- shared views ----------

pub struct FaceView {
    pub id: i64,
    pub file_id: i64,
    pub name: Option<String>,
    /// Named by a match nobody has confirmed.
    pub auto: bool,
    pub suggested: bool,
    pub ignored: bool,
    /// The box in percent of the photo.
    pub left: f32,
    pub top: f32,
    pub width: f32,
    pub height: f32,
}

impl From<&FaceRow> for FaceView {
    fn from(f: &FaceRow) -> Self {
        FaceView {
            id: f.id,
            file_id: f.file_id,
            name: f.person.clone(),
            auto: f.source == Some(FaceSource::Auto),
            suggested: f.source == Some(FaceSource::Suggested),
            ignored: f.ignored,
            left: f.x * 100.0,
            top: f.y * 100.0,
            width: f.w * 100.0,
            height: f.h * 100.0,
        }
    }
}

fn views(faces: &[FaceRow]) -> Vec<FaceView> {
    faces.iter().map(FaceView::from).collect()
}

/// Somebody to pick instead of typing the name.
pub struct KnownName {
    pub name: String,
    /// The face to show next to it.
    pub cover: Option<i64>,
}

/// Names to pick from, those with the most faces first.
fn known_names(index: &Index) -> WebResult<Vec<KnownName>> {
    Ok(names_of(&index.people()?))
}

fn names_of(people: &[PersonRow]) -> Vec<KnownName> {
    let known = |p: &PersonRow| KnownName {
        name: p.name.clone(),
        cover: p.cover,
    };
    people.iter().map(known).collect()
}

pub struct FacesStatusView {
    pub enabled: bool,
    pub paused: bool,
    /// How it's going in a few words, and the colour of the dot in front of them.
    pub line: String,
    pub dot: &'static str,
    pub error: Option<String>,
    pub scanned: Num,
    pub photos: Num,
    pub percent: String,
    /// For the bar.
    pub width: i64,
    pub faces: Num,
    pub named: Num,
    pub groups: Num,
    pub to_review: Num,
    pub to_write: Num,
    pub writing: String,
    pub failures: Vec<NamesFailure>,
    pub failed: Num,
}

pub fn faces_status(st: &WebState) -> WebResult<FacesStatusView> {
    let settings = st.service.settings();
    let index = &st.service.index;
    let c = index.face_counts()?;
    let (paused, error) = st.service.faces_state();
    let failures = index.names_failures(settings.max_attempts, 5)?;
    let to_write = Num(index.names_to_write(settings.max_attempts)?);
    let percent = percent(c.scanned, c.photos);
    let photos = if to_write.0 == 1 { "photo" } else { "photos" };
    let writing = format!("Writing names into {to_write} {photos}");
    let (line, dot) = if paused {
        ("Faces paused".to_string(), "off")
    } else if c.scanned < c.photos {
        (format!("Faces {percent}"), "on")
    } else if to_write.0 > 0 {
        (writing.clone(), "on")
    } else {
        ("Faces up to date".to_string(), "done")
    };
    Ok(FacesStatusView {
        enabled: settings.faces.enabled,
        paused,
        line,
        dot: if error.is_some() { "bad" } else { dot },
        error,
        scanned: Num(c.scanned),
        photos: Num(c.photos),
        percent,
        width: c.scanned * 100 / c.photos.max(1),
        faces: Num(c.faces),
        named: Num(c.named),
        groups: Num(index.group_count()?),
        to_review: Num(c.suggested),
        to_write,
        writing,
        failures: failures.items,
        failed: Num(failures.total),
    })
}

#[derive(serde::Deserialize, Default)]
struct PageQuery {
    page: Option<i64>,
}

impl PageQuery {
    fn page(&self) -> i64 {
        self.page.unwrap_or(0).clamp(0, 1_000_000)
    }
}

// ---------- people ----------

pub struct PersonView {
    pub id: i64,
    pub name: String,
    pub faces: i64,
    pub suggested: i64,
    pub cover: Option<i64>,
}

pub struct GroupView {
    pub id: i64,
    pub n: usize,
    /// All of its faces, as "1,2,3".
    pub ids: String,
    pub sample: Vec<i64>,
}

#[derive(Template)]
#[template(path = "people.html")]
struct PeoplePage {
    nav: &'static str,
    f: FacesStatusView,
    people: Vec<PersonView>,
    names: Vec<KnownName>,
    groups: Vec<GroupView>,
    group_total: i64,
    singles: i64,
    ignored: i64,
    back: String,
    pager: Pager,
}

async fn people(State(st): State<WebState>, Query(q): Query<PageQuery>) -> WebResult<Html<String>> {
    let index = &st.service.index;
    let people = index.people()?;
    let page = q.page();
    let groups = index.groups(page, GROUPS_PER_PAGE)?;
    render(PeoplePage {
        nav: "people",
        f: faces_status(&st)?,
        names: names_of(&people),
        people: people
            .into_iter()
            .map(|p| PersonView {
                id: p.id,
                name: p.name,
                faces: p.faces,
                suggested: p.suggested,
                cover: p.cover,
            })
            .collect(),
        group_total: groups.total,
        pager: pager(&groups, page, GROUPS_PER_PAGE, |n| {
            format!("/people?page={n}#groups")
        }),
        groups: groups
            .items
            .into_iter()
            .map(|g| GroupView {
                id: g.id,
                n: g.faces.len(),
                ids: join(&g.faces),
                sample: g.faces.iter().take(GROUP_SAMPLE).copied().collect(),
            })
            .collect(),
        singles: index.face_list(FaceList::Single, 0, 1)?.total,
        ignored: index.face_list(FaceList::Ignored, 0, 1)?.total,
        back: format!("/people?page={page}"),
    })
}

fn join(ids: &[i64]) -> String {
    let ids: Vec<String> = ids.iter().map(i64::to_string).collect();
    ids.join(",")
}

#[derive(Template)]
#[template(path = "person.html")]
struct PersonPage {
    nav: &'static str,
    id: i64,
    name: String,
    search: String,
    names: Vec<KnownName>,
    suggested: Vec<FaceView>,
    suggested_total: i64,
    faces: Vec<FaceView>,
    total: i64,
    /// A new name that somebody else has already.
    taken: Option<String>,
    error: Option<String>,
    back: String,
    pager: Pager,
}

async fn person(
    State(st): State<WebState>,
    Path(id): Path<i64>,
    Query(q): Query<PageQuery>,
) -> WebResult<Response> {
    person_page(&st, id, q.page(), None, None).await
}

async fn person_page(
    st: &WebState,
    id: i64,
    page: i64,
    taken: Option<String>,
    error: Option<String>,
) -> WebResult<Response> {
    const SUGGESTIONS: usize = 60;
    let index = st.service.index.clone();
    let Some(name) = index.person_name(id)? else {
        return Ok(Redirect::to("/people").into_response());
    };
    let faces = index.face_list(FaceList::Person(id), page, FACES_PER_PAGE)?;
    let names = known_names(&index)?;
    let suggested =
        tokio::task::spawn_blocking(move || index.suggested_as(id, SUGGESTIONS)).await??;
    let html = render(PersonPage {
        nav: "people",
        id,
        search: url_encode(&crate::index::keyword_query(&name)),
        name,
        names,
        suggested: views(&suggested.items),
        suggested_total: suggested.total,
        total: faces.total,
        pager: pager(&faces, page, FACES_PER_PAGE, |n| {
            format!("/people/{id}?page={n}")
        }),
        faces: views(&faces.items),
        taken,
        error,
        back: format!("/people/{id}?page={page}"),
    })?;
    Ok(html.into_response())
}

#[derive(serde::Deserialize)]
struct RenameForm {
    name: String,
    /// Set once merging with whoever has the name has been agreed to.
    merge: Option<String>,
}

async fn rename(
    State(st): State<WebState>,
    Path(id): Path<i64>,
    axum::Form(form): axum::Form<RenameForm>,
) -> WebResult<Response> {
    let index = &st.service.index;
    if index.person_name(id)?.is_none() {
        return Ok(Redirect::to("/people").into_response());
    }
    match index.rename_person(id, &form.name, form.merge.is_some()) {
        Ok(Renamed::Done(id)) => {
            st.service.faces_changed().await;
            Ok(Redirect::to(&format!("/people/{id}")).into_response())
        }
        Ok(Renamed::Taken) => person_page(&st, id, 0, Some(form.name), None).await,
        Err(e) => person_page(&st, id, 0, None, Some(format!("Not renamed: {e:#}"))).await,
    }
}

#[derive(Template)]
#[template(path = "faces.html")]
struct FacesPage {
    nav: &'static str,
    title: &'static str,
    help: &'static str,
    /// Whether the faces are ticked to begin with.
    ticked: bool,
    ignored: bool,
    names: Vec<KnownName>,
    faces: Vec<FaceView>,
    total: i64,
    back: String,
    pager: Pager,
}

fn faces_page(
    st: &WebState,
    list: FaceList,
    page: i64,
    title: &'static str,
    help: &'static str,
    path: &str,
) -> WebResult<Response> {
    let index = &st.service.index;
    let faces = index.face_list(list, page, FACES_PER_PAGE)?;
    if faces.items.is_empty() {
        // The last one on it was just dealt with.
        let to = if page > 0 { path } else { "/people" };
        return Ok(Redirect::to(to).into_response());
    }
    let html = render(FacesPage {
        nav: "people",
        title,
        help,
        ticked: matches!(list, FaceList::Group(_)),
        ignored: list == FaceList::Ignored,
        names: known_names(index)?,
        total: faces.total,
        pager: pager(&faces, page, FACES_PER_PAGE, |n| format!("{path}?page={n}")),
        faces: views(&faces.items),
        back: format!("{path}?page={page}"),
    })?;
    Ok(html.into_response())
}

async fn group(
    State(st): State<WebState>,
    Path(id): Path<i64>,
    Query(q): Query<PageQuery>,
) -> WebResult<Response> {
    faces_page(
        &st,
        FaceList::Group(id),
        q.page(),
        "Who is this?",
        "These faces look alike. Untick any that are somebody else, then name the rest.",
        &format!("/people/group/{id}"),
    )
}

async fn single(State(st): State<WebState>, Query(q): Query<PageQuery>) -> WebResult<Response> {
    faces_page(
        &st,
        FaceList::Single,
        q.page(),
        "Faces like no other",
        "Mostly strangers and bad shots. There's no need to go through them.",
        "/people/single",
    )
}

async fn ignored(State(st): State<WebState>, Query(q): Query<PageQuery>) -> WebResult<Response> {
    faces_page(
        &st,
        FaceList::Ignored,
        q.page(),
        "Ignored faces",
        "Left out of everything, until you name them or put them back.",
        "/people/ignored",
    )
}

// ---------- review ----------

#[derive(serde::Deserialize, Default)]
struct ReviewQuery {
    /// "person-face": where the review has got to.
    after: Option<String>,
}

pub struct ReviewView {
    pub face: FaceView,
    pub name: String,
    pub examples: Vec<i64>,
    pub photo: String,
    /// Where to go on.
    pub next: String,
}

#[derive(Template)]
#[template(path = "review.html")]
struct ReviewPage {
    nav: &'static str,
    left: i64,
    names: Vec<KnownName>,
    r: Option<ReviewView>,
}

async fn review(
    State(st): State<WebState>,
    Query(q): Query<ReviewQuery>,
) -> WebResult<Html<String>> {
    let index = &st.service.index;
    let after = q
        .after
        .as_deref()
        .and_then(|a| a.split_once('-'))
        .and_then(|(p, f)| Some((p.parse().ok()?, f.parse().ok()?)))
        .unwrap_or((0, 0));
    let r = match index.next_suggestion(after)? {
        None => None,
        Some(s) => Some(ReviewView {
            photo: index
                .file(s.face.file_id)?
                .map(|f| file_name(&f.path))
                .unwrap_or_default(),
            next: format!("/review?after={}-{}", s.person, s.face.id),
            face: FaceView::from(&s.face),
            name: s.name,
            examples: s.examples,
        }),
    };
    render(ReviewPage {
        nav: "people",
        left: index.face_counts()?.suggested,
        names: known_names(index)?,
        r,
    })
}

// ---------- changes ----------

#[derive(Debug, Default)]
struct FaceForm {
    faces: Vec<i64>,
    name: String,
    back: String,
}

impl FaceForm {
    /// `face` may be there any number of times, each with one id or several.
    fn parse(body: &str) -> anyhow::Result<FaceForm> {
        let mut form = FaceForm::default();
        let mut ids = Vec::new();
        for (k, v) in form_urlencoded::parse(body.as_bytes()) {
            match &*k {
                "face" => ids.push(v.into_owned()),
                "name" => form.name = v.into_owned(),
                "back" => form.back = v.into_owned(),
                _ => {}
            }
        }
        form.faces = parse_ids(&ids.join(","))?;
        Ok(form)
    }

    /// Where to go afterwards: a page of this site.
    fn back(&self) -> &str {
        let here = self.back.starts_with('/')
            && !self.back[1..].starts_with(['/', '\\'])
            && !self.back.chars().any(char::is_control);
        if here {
            &self.back
        } else {
            "/people"
        }
    }
}

/// Does what was asked with the faces; `None` if there's no such action.
async fn apply(st: &WebState, action: &str, form: &FaceForm) -> Option<anyhow::Result<()>> {
    let index = &st.service.index;
    let done = match action {
        "name" => index.name_faces(&form.faces, &form.name),
        "confirm" => index.confirm_faces(&form.faces),
        "reject" => index.reject_faces(&form.faces),
        "ignore" => index.ignore_faces(&form.faces),
        "restore" => index.restore_faces(&form.faces),
        _ => return None,
    };
    if done.is_ok() {
        st.service.faces_changed().await;
    }
    Some(done)
}

async fn act(
    State(st): State<WebState>,
    Path(action): Path<String>,
    headers: HeaderMap,
    body: String,
) -> WebResult<Response> {
    match action.as_str() {
        "pause" => st.service.pause_faces()?,
        "resume" => st.service.resume_faces()?,
        "retry" => {
            st.service.index.retry_names()?;
            st.service.faces_changed().await;
        }
        _ => {
            let refused = |e: anyhow::Error, back: &str| {
                let page = format!(
                    r#"<p>Nothing was changed: {}</p><p><a href="{}">Back</a></p>"#,
                    html_escape(&format!("{e:#}")),
                    html_escape(back).replace('"', "&quot;")
                );
                (StatusCode::BAD_REQUEST, Html(page)).into_response()
            };
            let form = match FaceForm::parse(&body) {
                Ok(f) => f,
                Err(e) => return Ok(refused(e, "/people")),
            };
            return Ok(match apply(&st, &action, &form).await {
                None => StatusCode::NOT_FOUND.into_response(),
                // The page takes the faces away itself, and needs no new one.
                Some(Ok(())) if headers.contains_key("x-in-place") => {
                    StatusCode::NO_CONTENT.into_response()
                }
                Some(Ok(())) => Redirect::to(form.back()).into_response(),
                Some(Err(e)) => refused(e, form.back()),
            });
        }
    }
    changed_status(st).await
}

// ---------- in a photo ----------

#[derive(Template)]
#[template(path = "photo_faces.html")]
struct PhotoFaces {
    id: i64,
    faces: Vec<FaceView>,
    names: Vec<KnownName>,
    error: Option<String>,
}

/// The faces card and the boxes over the photo, to replace those on the page (htmx's out-of-band
/// swaps). `None` if it has no faces.
pub fn photo_faces(st: &WebState, id: i64, error: Option<String>) -> WebResult<Option<String>> {
    let index = &st.service.index;
    let faces = index.faces_in(id)?;
    if faces.is_empty() {
        return Ok(None);
    }
    let html = PhotoFaces {
        id,
        faces: views(&faces),
        names: known_names(index)?,
        error,
    };
    Ok(Some(html.render()?))
}

async fn in_photo(State(st): State<WebState>, Path(id): Path<i64>) -> WebResult<Html<String>> {
    Ok(Html(photo_faces(&st, id, None)?.unwrap_or_default()))
}

/// Answers with the faces and the keywords, as the change has left them in the file.
async fn act_in_photo(
    State(st): State<WebState>,
    Path((id, action)): Path<(i64, String)>,
    body: String,
) -> WebResult<Response> {
    let done = match FaceForm::parse(&body) {
        Ok(form) => {
            let here = st.service.index.faces_in(id)?;
            if !form.faces.iter().all(|f| here.iter().any(|h| h.id == *f)) {
                return Ok(StatusCode::NOT_FOUND.into_response());
            }
            match apply(&st, &action, &form).await {
                None => return Ok(StatusCode::NOT_FOUND.into_response()),
                Some(done) => done,
            }
        }
        Err(e) => Err(e),
    };
    let error = match done {
        Err(e) => Some(format!("Nothing was changed: {e:#}")),
        Ok(()) => st
            .service
            .write_names_in(id)
            .await
            .err()
            .map(|e| format!("Not written to the photo yet: {e:#}")),
    };
    let faces = photo_faces(&st, id, error)?.unwrap_or_default();
    let Some(keywords) = keywords_html(&st, id, None).await? else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    Ok(Html(format!(
        r#"{faces}<div id="kw" hx-swap-oob="innerHTML">{keywords}</div>"#
    ))
    .into_response())
}

// ---------- pictures ----------

async fn face_image(State(st): State<WebState>, Path(id): Path<i64>) -> WebResult<Response> {
    let index = &st.service.index;
    let Some(face) = index.face(id)? else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    let Some(file) = index.file(face.file_id)? else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    let place = |f: &FaceRow| (f.id, [f.x, f.y, f.w, f.h]);
    let others = index.faces_in(face.file_id)?.iter().map(place).collect();
    match st
        .thumbs
        .face(place(&face), others, std::path::Path::new(&file.path))
        .await
    {
        Ok(bytes) => Ok((
            [
                (header::CONTENT_TYPE, "image/jpeg"),
                (header::CACHE_CONTROL, "private, max-age=3600"),
            ],
            bytes,
        )
            .into_response()),
        Err(e) => {
            tracing::debug!(path = file.path, "no picture of a face: {e:#}");
            Ok(super::placeholder())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_form_holds_any_number_of_faces_and_leads_back_to_this_site() {
        let f = FaceForm::parse("face=1,2&face=3&name=Anna+Smith&back=%2Freview%3Fafter%3D1-2");
        let f = f.unwrap();
        assert_eq!(
            (f.faces.as_slice(), f.name.as_str()),
            (&[1, 2, 3][..], "Anna Smith")
        );
        assert_eq!(f.back(), "/review?after=1-2");
        for elsewhere in [
            "//evil.example",
            "/\\evil.example",
            "https://evil.example",
            "",
        ] {
            let f = FaceForm {
                back: elsewhere.into(),
                ..Default::default()
            };
            assert_eq!(f.back(), "/people", "{elsewhere}");
        }
        assert!(FaceForm::parse("name=Anna").is_err());
        assert!(FaceForm::parse("face=x").is_err());
    }
}
