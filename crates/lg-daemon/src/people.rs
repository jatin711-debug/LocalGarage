//! Named people: what the user told us, and the face matches derived from it.
//!
//! A person's name and the user's corrections are the only authoritative data.
//! They are journaled as one `ConfigSet` record per person. Matches live in
//! the index and are recomputed whenever the fingerprint of what they were
//! computed from changes, which covers edits, crashes between the commit and
//! the match, index rebuilds, rescans, model changes and replication alike.
//!
//! Every function here works on one account. People are never compared across
//! accounts. See DESIGN.md, "People".

use std::collections::{HashMap, HashSet};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use lg_core::index::{Face, FaceMatch, ObjectVersion, PersonPhotos};
use lg_core::{Blake3, EngineReader};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::api_error::{ApiError, ApiResult};
use crate::auth::Principal;
use crate::routes::{
    authenticate_mutating, authenticate_scoped, blocking, check_writable, engine_lock, head_of,
    push_sync_replication, require_faces_active, scoped_name,
};
use crate::{AppState, DaemonEngine};

const PEOPLE_PREFIX: &str = "people/";
const MAX_NAME_CHARS: usize = 100;
/// These bound a person's journal record well below the 1 MiB limit, and the
/// first and last bound the cost of comparing a face with everyone.
const MAX_PEOPLE: usize = 2000;
const MAX_CONFIRMED: usize = 100;
const MAX_REJECTED: usize = 1000;
/// Overlap (intersection over union) at which two boxes are the same face.
/// Another model, or the same one after an upgrade, moves boxes slightly.
const SAME_FACE_OVERLAP: f32 = 0.5;
/// Score of a match the user confirmed. Above any cosine similarity.
const CONFIRMED_SCORE: f32 = 2.0;
/// Photos matched per index transaction, so uploads are not held up.
const MATCH_BATCH: usize = 256;

/// A face as the user saw it: a photo and a place in it. Never an index row or
/// a vector, so it survives an index rebuild and a change of model.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct FaceRef {
    photo: String,
    #[serde(rename = "box")]
    rect: [f32; 4],
}

/// The journaled record of one person.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Person {
    id: String,
    name: String,
    created_at_unix_ms: u64,
    confirmed: Vec<FaceRef>,
    rejected: Vec<FaceRef>,
}

fn overlap(a: [f32; 4], b: [f32; 4]) -> f32 {
    let w = (a[0] + a[2]).min(b[0] + b[2]) - a[0].max(b[0]);
    let h = (a[1] + a[3]).min(b[1] + b[3]) - a[1].max(b[1]);
    if w <= 0.0 || h <= 0.0 {
        return 0.0;
    }
    let shared = w * h;
    shared / (a[2] * a[3] + b[2] * b[3] - shared)
}

impl FaceRef {
    fn same_face(&self, other: &FaceRef) -> bool {
        self.photo == other.photo && overlap(self.rect, other.rect) >= SAME_FACE_OVERLAP
    }
}

fn find_face(faces: &[Face], rect: [f32; 4]) -> Option<usize> {
    let (best, score) = faces
        .iter()
        .enumerate()
        .map(|(i, face)| (i, overlap(face.rect, rect)))
        .max_by(|a, b| a.1.total_cmp(&b.1))?;
    (score >= SAME_FACE_OVERLAP).then_some(best)
}

/// Object name prefix of an account. Also the `owner` of its derived rows.
fn owner_of(account: &str) -> String {
    format!("users/{account}/")
}

fn account_prefix(account: &str) -> String {
    format!("{PEOPLE_PREFIX}{account}/")
}

/// Deleted people are records with an empty value.
fn parse_people(entries: Vec<(String, String)>) -> Vec<Person> {
    entries
        .into_iter()
        .filter(|(_, value)| !value.is_empty())
        .filter_map(|(key, value)| match serde_json::from_str(&value) {
            Ok(person) => Some(person),
            Err(error) => {
                tracing::warn!(%key, %error, "ignoring an unreadable person record");
                None
            }
        })
        .collect()
}

// ---- matching ----

type FaceKey = (Blake3, u32);

/// A person's corrections looked up in the current index.
struct Known {
    id: String,
    confirmed: HashMap<FaceKey, Vec<f32>>,
    rejected: HashSet<FaceKey>,
    /// The user confirmed faces, but none of those photos has any left.
    lost: bool,
    fingerprint: Blake3,
}

impl Known {
    fn load(
        person: &Person,
        reader: &EngineReader,
        model: &str,
        threshold: f32,
    ) -> lg_core::Result<Known> {
        let mut confirmed = HashMap::new();
        let mut rejected = HashSet::new();
        let mut basis = blake3_input(threshold);
        for (kind, refs) in [(b'+', &person.confirmed), (b'-', &person.rejected)] {
            for face_ref in refs {
                let Some(hash) = Blake3::from_hex(&face_ref.photo) else {
                    continue;
                };
                basis.push(kind);
                basis.extend_from_slice(hash.as_bytes());
                for v in face_ref.rect {
                    basis.extend_from_slice(&v.to_le_bytes());
                }
                let faces = reader.faces_for_hash(hash, model)?.unwrap_or_default();
                let Some(seq) = find_face(&faces, face_ref.rect) else {
                    continue;
                };
                basis.push(b'=');
                basis.extend_from_slice(&(seq as u32).to_le_bytes());
                if kind == b'+' {
                    let vec = &faces[seq].vec;
                    basis.extend(vec.iter().flat_map(|v| v.to_le_bytes()));
                    confirmed.insert((hash, seq as u32), vec.clone());
                } else {
                    rejected.insert((hash, seq as u32));
                }
            }
        }
        Ok(Known {
            id: person.id.clone(),
            lost: confirmed.is_empty() && !person.confirmed.is_empty(),
            confirmed,
            rejected,
            fingerprint: Blake3::of(&basis),
        })
    }

    fn compare(&self, face: FaceKey, vec: &[f32], threshold: f32) -> Option<FaceMatch> {
        let score = if self.confirmed.contains_key(&face) {
            CONFIRMED_SCORE
        } else if self.rejected.contains(&face) {
            return None;
        } else {
            let best = self
                .confirmed
                .values()
                .filter(|known| known.len() == vec.len())
                .map(|known| known.iter().zip(vec).map(|(a, b)| a * b).sum::<f32>())
                .fold(f32::NEG_INFINITY, f32::max);
            if best < threshold {
                return None;
            }
            best
        };
        Some(FaceMatch {
            content_hash: face.0,
            seq: face.1,
            score,
        })
    }
}

/// Start of a fingerprint. Change the version when the matching rules change.
fn blake3_input(threshold: f32) -> Vec<u8> {
    let mut basis = b"people-match-v1".to_vec();
    basis.extend_from_slice(&threshold.to_le_bytes());
    basis
}

/// Bring one account's matches up to date. Blocking.
///
/// Cheap when nothing changed. A changed person costs one pass over the
/// account's faces; a new photo is compared only with the named people.
fn match_account(state: &AppState, account: &str) -> lg_core::Result<()> {
    let Some((model, threshold)) = state.faces().matcher() else {
        return Ok(());
    };
    // One matcher at a time. Reading the records inside the lock means the
    // last run always sees the last edit.
    let _guard = state.faces().matching().lock();
    let reader = state.reader();
    let engine = state.engine();
    let owner = owner_of(account);
    let people = parse_people(reader.config_prefix(&account_prefix(account))?);
    let matched: HashMap<String, Blake3> =
        reader.matched_people(&owner, model)?.into_iter().collect();

    for id in matched.keys() {
        if !people.iter().any(|person| person.id == *id) {
            engine.lock().forget_person(&owner, id)?;
        }
    }
    if people.is_empty() {
        return Ok(());
    }

    let mut everyone = Vec::with_capacity(people.len());
    let mut stale: Vec<(usize, Vec<FaceMatch>)> = Vec::new();
    for (i, person) in people.iter().enumerate() {
        let known = Known::load(person, &reader, model, threshold)?;
        if matched.get(&known.id) != Some(&known.fingerprint) {
            // With every confirmed photo gone there is nothing to compare
            // with. Keep what was found before instead of losing the person.
            let kept = if known.lost {
                reader
                    .person_matches(&owner, model, &known.id)?
                    .into_iter()
                    .filter(|m| !known.rejected.contains(&(m.content_hash, m.seq)))
                    .collect()
            } else {
                Vec::new()
            };
            stale.push((i, kept));
        }
        everyone.push(known);
    }
    if stale.iter().any(|(i, _)| !everyone[*i].lost) {
        reader.for_each_matched_face(&owner, model, |hash, seq, vec| {
            for (i, found) in &mut stale {
                let known = &everyone[*i];
                if !known.lost {
                    found.extend(known.compare((hash, seq), vec, threshold));
                }
            }
        })?;
    }
    for (i, found) in stale {
        let known = &everyone[i];
        engine
            .lock()
            .put_person_matches(&owner, model, &known.id, known.fingerprint, &found)?;
    }

    for photos in reader.unmatched_photos(&owner, model)?.chunks(MATCH_BATCH) {
        let mut found = Vec::new();
        for photo in photos {
            let faces = reader.faces_for_hash(*photo, model)?.unwrap_or_default();
            for (seq, face) in faces.iter().enumerate() {
                for known in &everyone {
                    if let Some(m) = known.compare((*photo, seq as u32), &face.vec, threshold) {
                        found.push((known.id.clone(), m));
                    }
                }
            }
        }
        engine
            .lock()
            .put_photo_matches(&owner, model, photos, &found)?;
    }
    Ok(())
}

/// Bring every account's matches up to date. Blocking.
pub(crate) fn match_all_accounts(state: &AppState) -> lg_core::Result<()> {
    let accounts: HashSet<String> = state
        .reader()
        .config_prefix(PEOPLE_PREFIX)?
        .iter()
        .filter_map(|(key, _)| key.strip_prefix(PEOPLE_PREFIX)?.rsplit_once('/'))
        .map(|(account, _)| account.to_string())
        .collect();
    for account in accounts {
        match_account(state, &account)?;
    }
    Ok(())
}

/// The person shown for each face of a photo: `(id, name, confirmed)` by face
/// position.
pub(crate) fn people_in_photo(
    reader: &EngineReader,
    account: &str,
    model: &str,
    photo: Blake3,
) -> lg_core::Result<HashMap<u32, Value>> {
    let names: HashMap<String, String> =
        parse_people(reader.config_prefix(&account_prefix(account))?)
            .into_iter()
            .map(|person| (person.id, person.name))
            .collect();
    let mut shown = HashMap::new();
    for (seq, id, score) in reader.photo_matches(&owner_of(account), model, photo)? {
        // Matches of a person deleted a moment ago have no name any more.
        if let Some(name) = names.get(&id) {
            shown.entry(seq).or_insert_with(
                || json!({ "id": id, "name": name, "confirmed": score >= CONFIRMED_SCORE }),
            );
        }
    }
    Ok(shown)
}

/// Restricts an object listing to the photos one person is in.
pub(crate) struct PersonFilter {
    owner: String,
    model: String,
    person: String,
}

impl PersonFilter {
    /// The caller's own person `id`. Someone else's does not exist to them.
    pub(crate) async fn new(state: &AppState, principal: &Principal, id: &str) -> ApiResult<Self> {
        let account = require_account(principal)?;
        let model = require_faces_active(state)?;
        let reader = state.reader();
        let person = id.to_string();
        blocking(move || {
            let mut people = parse_people(reader.config_prefix(&account_prefix(&account))?);
            find_person(&mut people, &person)?;
            Ok(PersonFilter {
                owner: owner_of(&account),
                model,
                person,
            })
        })
        .await
    }

    /// One page of the listing, ordered by name.
    pub(crate) fn list(
        &self,
        reader: &EngineReader,
        prefix: &str,
        after: Option<&str>,
        limit: usize,
    ) -> lg_core::Result<Vec<ObjectVersion>> {
        let person = (&*self.owner, &*self.model, &*self.person);
        reader.list_person_details(person, prefix, after, limit)
    }
}

// ---- API ----

fn require_account(principal: &Principal) -> ApiResult<String> {
    principal.account_id.clone().ok_or_else(|| {
        ApiError::new(
            StatusCode::FORBIDDEN,
            "account_required",
            "people belong to an account; sign in or use an account token",
        )
    })
}

fn authenticate_edit(state: &AppState, headers: &HeaderMap) -> ApiResult<(Principal, String)> {
    let principal = authenticate_mutating(state, headers)?;
    let account = require_account(&principal)?;
    check_writable(state)?;
    Ok((principal, account))
}

fn clean_name(name: &str) -> ApiResult<String> {
    let name = name.trim();
    if name.is_empty()
        || name.chars().count() > MAX_NAME_CHARS
        || name.chars().any(char::is_control)
    {
        return Err(ApiError::bad_request(format!(
            "a person's name must be 1 to {MAX_NAME_CHARS} characters without control characters"
        )));
    }
    Ok(name.to_string())
}

fn same_name(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

fn limit_error(message: String) -> ApiError {
    ApiError::new(StatusCode::CONFLICT, "people_limit", message)
}

fn find_person<'a>(people: &'a mut [Person], id: &str) -> ApiResult<&'a mut Person> {
    people
        .iter_mut()
        .find(|person| person.id == id)
        .ok_or_else(|| ApiError::not_found("no such person"))
}

/// Record that `face` is this person and nobody else.
fn confirm(people: &mut [Person], id: &str, face: FaceRef) -> ApiResult<()> {
    let person = find_person(people, id)?;
    person.rejected.retain(|f| !f.same_face(&face));
    person.confirmed.retain(|f| !f.same_face(&face));
    if person.confirmed.len() >= MAX_CONFIRMED {
        return Err(limit_error(format!(
            "at most {MAX_CONFIRMED} faces can be confirmed for one person"
        )));
    }
    person.confirmed.push(face.clone());
    for other in people.iter_mut().filter(|p| p.id != id) {
        other.confirmed.retain(|f| !f.same_face(&face));
    }
    Ok(())
}

/// Record that `face` is not this person.
fn reject(people: &mut [Person], id: &str, face: FaceRef) -> ApiResult<()> {
    let person = find_person(people, id)?;
    person.confirmed.retain(|f| !f.same_face(&face));
    person.rejected.retain(|f| !f.same_face(&face));
    if person.rejected.len() >= MAX_REJECTED {
        return Err(limit_error(format!(
            "at most {MAX_REJECTED} faces can be marked as not one person"
        )));
    }
    person.rejected.push(face);
    Ok(())
}

/// Journal records for whatever differs between `before` and `after`.
///
/// `last` goes last: a crash mid-commit can leave a face with nobody, which
/// the user simply repeats, but never confirmed for two people.
fn changed_records(
    account: &str,
    before: &[Person],
    after: &[Person],
    last: &str,
) -> ApiResult<Vec<(String, String)>> {
    let mut changed: Vec<&Person> = after.iter().filter(|p| !before.contains(p)).collect();
    changed.sort_by_key(|p| p.id == last);
    let mut records = Vec::with_capacity(changed.len());
    for person in changed {
        let value = serde_json::to_string(person).map_err(|_| ApiError::engine_unusable())?;
        records.push((format!("{}{}", account_prefix(account), person.id), value));
    }
    for gone in before
        .iter()
        .filter(|b| !after.iter().any(|a| a.id == b.id))
    {
        records.push((
            format!("{}{}", account_prefix(account), gone.id),
            String::new(),
        ));
    }
    Ok(records)
}

/// Apply `edit` to the account's people, commit it, and update the matches.
/// `edit` returns the id of the person it was about.
///
/// The edit is acknowledged by the journal fsync alone. If matching fails
/// afterwards, the background worker repeats it.
async fn edit_people<F>(state: &AppState, account: &str, edit: F) -> ApiResult<String>
where
    F: FnOnce(&mut Vec<Person>) -> ApiResult<String> + Send + 'static,
{
    let engine = state.engine();
    let owned = account.to_string();
    let (id, lsn) = blocking(move || {
        let mut guard: parking_lot::MutexGuard<'_, DaemonEngine> = engine_lock(&engine)?;
        let before = parse_people(guard.config_prefix(&account_prefix(&owned))?);
        let mut after = before.clone();
        let id = edit(&mut after)?;
        let records = changed_records(&owned, &before, &after, &id)?;
        Ok((id, guard.set_configs(&records)?.last().copied()))
    })
    .await?;
    if let Some(lsn) = lsn {
        push_sync_replication(state, lsn).await?;
    }
    let (worker, owned) = (state.clone(), account.to_string());
    match tokio::task::spawn_blocking(move || match_account(&worker, &owned)).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => tracing::warn!(%error, "matching deferred to the background"),
        Err(error) => tracing::warn!(%error, "matching task failed"),
    }
    state.faces().notify_work();
    Ok(id)
}

/// `(content hash, box)` as stored for the face at `rect` in the caller's photo.
async fn locate_face(
    state: &AppState,
    principal: &Principal,
    face: &FaceInput,
) -> ApiResult<FaceRef> {
    let model = require_faces_active(state)?;
    let internal = scoped_name(principal, &face.photo)?;
    let missing = || ApiError::not_found(format!("no live object named {}", face.photo));
    let photo = head_of(state, &internal)
        .await?
        .ok_or_else(missing)?
        .content_hash;
    let reader = state.reader();
    let faces = blocking(move || Ok(reader.faces_for_hash(photo, &model)?)).await?;
    let Some(faces) = faces else {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "photo_not_scanned",
            "this photo has not been scanned for faces yet",
        ));
    };
    let found = find_face(&faces, face.rect)
        .ok_or_else(|| ApiError::not_found("no face at that place in the photo"))?;
    Ok(FaceRef {
        photo: photo.to_hex().to_string(),
        rect: faces[found].rect,
    })
}

/// JSON for the account's people, all or one, sorted by name.
async fn view(state: &AppState, account: &str, only: Option<String>) -> ApiResult<Vec<Value>> {
    let reader = state.reader();
    let matcher = state.faces().matcher().map(|(m, t)| (m.to_string(), t));
    let account = account.to_string();
    blocking(move || {
        let mut people = parse_people(reader.config_prefix(&account_prefix(&account))?);
        people.retain(|person| only.as_ref().is_none_or(|id| *id == person.id));
        people.sort_by_cached_key(|person| (person.name.to_lowercase(), person.id.clone()));
        let owner = owner_of(&account);
        let photos: HashMap<String, PersonPhotos> = match &matcher {
            Some((model, _)) => reader
                .people_photos(&owner, model)?
                .into_iter()
                .map(|found| (found.person.clone(), found))
                .collect(),
            None => HashMap::new(),
        };
        let mut out = Vec::with_capacity(people.len());
        for person in people {
            let needs_face = match &matcher {
                Some((model, threshold)) => Known::load(&person, &reader, model, *threshold)?
                    .confirmed
                    .is_empty(),
                None => false,
            };
            let found = photos.get(&person.id);
            let cover = found.and_then(|found| {
                let photo = found.cover.strip_prefix(&owner)?;
                Some(json!({ "photo": photo, "box": found.cover_rect }))
            });
            out.push(json!({
                "id": person.id,
                "name": person.name,
                "photo_count": found.map_or(0, |found| found.count),
                "confirmed_count": person.confirmed.len(),
                "needs_face": needs_face,
                "cover": cover,
            }));
        }
        Ok(out)
    })
    .await
}

async fn view_one(state: &AppState, account: &str, id: String) -> ApiResult<Response> {
    let person = view(state, account, Some(id))
        .await?
        .pop()
        .ok_or_else(|| ApiError::not_found("no such person"))?;
    Ok(Json(person).into_response())
}

/// A face in one of the caller's photos, by the box `GET /v1/faces/objects`
/// returned for it.
#[derive(Debug, Deserialize)]
pub struct FaceInput {
    photo: String,
    #[serde(rename = "box")]
    rect: [f32; 4],
}

#[derive(Debug, Deserialize)]
pub struct NameFaceRequest {
    name: String,
    #[serde(flatten)]
    face: FaceInput,
}

#[derive(Debug, Deserialize)]
pub struct RenameRequest {
    name: String,
}

/// GET /v1/people — the caller's people with their photo counts.
///
/// `needs_face` means none of the confirmed photos is left, so new photos of
/// this person are not recognized until another face is confirmed. `cover` is
/// a face to show for the person. `active` is false when faces are not scanned
/// on this node, so nobody can be named or found.
pub async fn list(State(state): State<AppState>, headers: HeaderMap) -> ApiResult<Response> {
    let account = require_account(&authenticate_scoped(&state, &headers, "objects:read")?)?;
    let people = view(&state, &account, None).await?;
    let active = state.faces().matcher().is_some();
    Ok(Json(json!({ "active": active, "people": people })).into_response())
}

/// POST /v1/people — say who a face is. An existing name, ignoring case, adds
/// the face to that person; a new one creates the person.
pub async fn name_face(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<NameFaceRequest>,
) -> ApiResult<Response> {
    let (principal, account) = authenticate_edit(&state, &headers)?;
    let name = clean_name(&request.name)?;
    let face = locate_face(&state, &principal, &request.face).await?;
    let new_id = crate::auth::random_id()?;
    let id = edit_people(&state, &account, move |people| {
        let id = match people.iter().find(|p| same_name(&p.name, &name)) {
            Some(person) => person.id.clone(),
            None if people.len() >= MAX_PEOPLE => {
                return Err(limit_error(format!(
                    "at most {MAX_PEOPLE} people per account"
                )));
            }
            None => {
                people.push(Person {
                    id: new_id.clone(),
                    name,
                    created_at_unix_ms: SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_millis() as u64,
                    confirmed: Vec::new(),
                    rejected: Vec::new(),
                });
                new_id
            }
        };
        confirm(people, &id, face)?;
        Ok(id)
    })
    .await?;
    view_one(&state, &account, id).await
}

/// PATCH /v1/people/{id} — rename a person.
pub async fn rename(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(request): Json<RenameRequest>,
) -> ApiResult<Response> {
    let (_, account) = authenticate_edit(&state, &headers)?;
    let name = clean_name(&request.name)?;
    let id = edit_people(&state, &account, move |people| {
        if people
            .iter()
            .any(|p| p.id != id && same_name(&p.name, &name))
        {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "person_exists",
                "another person already has this name",
            ));
        }
        find_person(people, &id)?.name = name;
        Ok(id)
    })
    .await?;
    view_one(&state, &account, id).await
}

/// DELETE /v1/people/{id} — forget a person. Works without a face server. The
/// photos stay, and the old record leaves the journal at the next compaction.
pub async fn delete(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let (_, account) = authenticate_edit(&state, &headers)?;
    let id = edit_people(&state, &account, move |people| {
        find_person(people, &id)?;
        people.retain(|p| p.id != id);
        Ok(id)
    })
    .await?;
    // Matching only cleans up the current model, and only with a face server.
    let worker = state.clone();
    blocking(move || {
        let _guard = worker.faces().matching().lock();
        worker
            .engine()
            .lock()
            .forget_person(&owner_of(&account), &id)?;
        Ok(())
    })
    .await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// POST /v1/people/{id}/confirm — this face is this person.
pub async fn confirm_face(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(face): Json<FaceInput>,
) -> ApiResult<Response> {
    let (principal, account) = authenticate_edit(&state, &headers)?;
    let face = locate_face(&state, &principal, &face).await?;
    let id = edit_people(&state, &account, move |people| {
        confirm(people, &id, face)?;
        Ok(id)
    })
    .await?;
    view_one(&state, &account, id).await
}

/// POST /v1/people/{id}/reject — this face is not this person.
pub async fn reject_face(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(face): Json<FaceInput>,
) -> ApiResult<Response> {
    let (principal, account) = authenticate_edit(&state, &headers)?;
    let face = locate_face(&state, &principal, &face).await?;
    let id = edit_people(&state, &account, move |people| {
        reject(people, &id, face)?;
        Ok(id)
    })
    .await?;
    view_one(&state, &account, id).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn face(photo: &str, x: f32) -> FaceRef {
        FaceRef {
            photo: photo.to_string(),
            rect: [x, 0.0, 0.2, 0.2],
        }
    }

    fn person(id: &str) -> Person {
        Person {
            id: id.to_string(),
            name: id.to_string(),
            created_at_unix_ms: 1,
            confirmed: Vec::new(),
            rejected: Vec::new(),
        }
    }

    #[test]
    fn a_face_belongs_to_at_most_one_person_and_the_last_word_wins() {
        let mut people = vec![person("a"), person("b")];
        confirm(&mut people, "a", face("p", 0.0)).unwrap();
        // The same face, detected a little to the right.
        let before = people.clone();
        confirm(&mut people, "b", face("p", 0.02)).unwrap();
        assert!(people[0].confirmed.is_empty());
        assert_eq!(people[1].confirmed.len(), 1);

        // The face leaves "a" before it joins "b", so a crash between the two
        // records cannot give it to both.
        let records = changed_records("acc", &before, &people, "b").unwrap();
        let keys: Vec<&str> = records.iter().map(|(key, _)| key.as_str()).collect();
        assert_eq!(keys, ["people/acc/a", "people/acc/b"]);

        reject(&mut people, "b", face("p", 0.0)).unwrap();
        assert!(people[1].confirmed.is_empty());
        assert_eq!(people[1].rejected.len(), 1);
        confirm(&mut people, "b", face("p", 0.0)).unwrap();
        assert!(people[1].rejected.is_empty());

        // Other faces and other photos are left alone.
        confirm(&mut people, "a", face("p", 0.5)).unwrap();
        confirm(&mut people, "a", face("q", 0.0)).unwrap();
        assert_eq!(
            (people[0].confirmed.len(), people[1].confirmed.len()),
            (2, 1)
        );

        let after = vec![people[1].clone()];
        let records = changed_records("acc", &people, &after, "a").unwrap();
        assert_eq!(records, [("people/acc/a".to_string(), String::new())]);
        assert!(parse_people(records).is_empty(), "deleted people are gone");
    }

    #[test]
    fn a_full_record_fits_in_the_journal() {
        let photo = "f".repeat(64);
        let odd = FaceRef {
            photo,
            rect: [0.123_456_79; 4],
        };
        let mut full = person("a");
        full.name = "\u{1f642}".repeat(MAX_NAME_CHARS);
        full.confirmed = vec![odd.clone(); MAX_CONFIRMED];
        full.rejected = vec![odd; MAX_REJECTED];
        let size = serde_json::to_string(&full).unwrap().len();
        assert!(size < lg_core::journal::MAX_RECORD_LEN / 4, "{size}");
    }

    #[test]
    fn names_are_trimmed_and_checked() {
        assert_eq!(clean_name("  Mum ").unwrap(), "Mum");
        assert!(same_name("ÉLODIE", "élodie"));
        for bad in ["", "   ", "a\nb", &"x".repeat(MAX_NAME_CHARS + 1)] {
            assert!(clean_name(bad).is_err(), "{bad:?}");
        }
    }
}
