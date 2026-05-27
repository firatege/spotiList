//! Background library sync engine.
//!
//! `start_sync` spawns a tokio task that walks Spotify pagination, populates
//! `tracks` + `user_liked_tracks`, fetches Last.fm tags concurrently, then
//! embeds anything missing. Progress is written to `sync_jobs` so the
//! frontend can poll for status / ETA.

use std::sync::Arc;

use axum::extract::State;
use axum::routing::post;
use axum::{Json, Router};
use axum_extra::extract::cookie::PrivateCookieJar;
use chrono::{DateTime, Utc};
use futures::stream::{self, StreamExt};
use serde::{Deserialize, Serialize};
use sqlx::Row;
use uuid::Uuid;

use crate::auth::{current_user, ensure_fresh_token};
use crate::db::Pool;
use crate::embeddings;
use crate::error::{AppError, AppResult};
use crate::library::TEXT_VERSION;
use crate::AppState;

const SPOTIFY_API: &str = "https://api.spotify.com/v1";
const TAG_FETCH_CONCURRENCY: usize = 8;
const LYRICS_FETCH_CONCURRENCY: usize = 12;
const EMOTION_FETCH_CONCURRENCY: usize = 8;
/// Texts per /theme-batch HTTP call. BART on CPU takes ~5-15s per 15-text
/// batch — well within the 90-second reqwest timeout.
const THEME_BATCH_SIZE: usize = 15;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/library/sync", post(start).get(status))
}

#[derive(Debug, Serialize)]
pub struct SyncStatus {
    pub status: String,
    pub stage: Option<String>,
    pub progress: i32,
    pub total: i32,
    pub started_at: Option<DateTime<Utc>>,
    pub updated_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
    pub error: Option<String>,
}

#[derive(Debug, Deserialize)]
struct StartParams {
    #[serde(default)]
    force: bool,
    /// Cap the number of tracks processed. Useful for quick test runs.
    limit: Option<usize>,
}

async fn start(
    State(state): State<AppState>,
    jar: PrivateCookieJar,
    body: Option<Json<StartParams>>,
) -> AppResult<Json<SyncStatus>> {
    let user = current_user(&state, &jar).await?;
    let params = body.map(|b| b.0).unwrap_or(StartParams { force: false, limit: None });

    if !params.force && is_running(&state.db, user.id).await {
        return Ok(Json(read_status(&state.db, user.id).await?));
    }

    spawn_sync(state.clone(), user.id, params.limit);
    // Brief moment so the spawned task can write the "running" row before
    // the caller polls.
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    Ok(Json(read_status(&state.db, user.id).await?))
}

async fn status(
    State(state): State<AppState>,
    jar: PrivateCookieJar,
) -> AppResult<Json<SyncStatus>> {
    let user = current_user(&state, &jar).await?;
    Ok(Json(read_status(&state.db, user.id).await?))
}

async fn is_running(pool: &Pool, user_id: Uuid) -> bool {
    sqlx::query_scalar::<_, String>(
        "SELECT status FROM sync_jobs WHERE user_id = $1",
    )
    .bind(user_id)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten()
    .map(|s| s == "running")
    .unwrap_or(false)
}

async fn read_status(pool: &Pool, user_id: Uuid) -> AppResult<SyncStatus> {
    let row = sqlx::query(
        "SELECT status, stage, progress, total, started_at, updated_at, finished_at, error \
         FROM sync_jobs WHERE user_id = $1",
    )
    .bind(user_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| AppError::Internal(e.into()))?;

    match row {
        Some(r) => Ok(SyncStatus {
            status: r.try_get("status").unwrap_or_else(|_| "idle".into()),
            stage: r.try_get("stage").ok().flatten(),
            progress: r.try_get("progress").unwrap_or(0),
            total: r.try_get("total").unwrap_or(0),
            started_at: r.try_get("started_at").ok().flatten(),
            updated_at: r.try_get("updated_at").unwrap_or(Utc::now()),
            finished_at: r.try_get("finished_at").ok().flatten(),
            error: r.try_get("error").ok().flatten(),
        }),
        None => Ok(SyncStatus {
            status: "idle".into(),
            stage: None,
            progress: 0,
            total: 0,
            started_at: None,
            updated_at: Utc::now(),
            finished_at: None,
            error: None,
        }),
    }
}

/// Spawn a sync task. Public so the OAuth callback can kick it off after a
/// fresh login without blocking the redirect.
pub fn spawn_sync(state: AppState, user_id: Uuid, limit: Option<usize>) {
    tokio::spawn(async move {
        if let Err(e) = run_sync(state, user_id, limit).await {
            tracing::error!(error = %e, %user_id, "sync failed");
        }
    });
}

async fn run_sync(state: AppState, user_id: Uuid, limit: Option<usize>) -> anyhow::Result<()> {
    set_status(&state.db, user_id, "running", Some("starting"), 0, 0, None).await?;
    sqlx::query(
        "UPDATE sync_jobs SET started_at = now(), finished_at = NULL, error = NULL \
         WHERE user_id = $1",
    )
    .bind(user_id)
    .execute(&state.db)
    .await?;

    // Need a fresh user object for the access token.
    let mut user = match crate::user::find_by_id(&state.db, user_id).await? {
        Some(u) => u,
        None => {
            anyhow::bail!("user disappeared mid-sync");
        }
    };
    let token = ensure_fresh_token(&state, &mut user).await?;

    // Stage 1: fetch all liked from Spotify, upsert tracks + user_liked_tracks.
    // limit is forwarded so pagination stops early when set.
    let liked_ids = stage_fetch_library(&state, user_id, &token, limit).await?;

    // Stage 2: fetch Last.fm tags for any tracks missing in cache.
    stage_fetch_tags(&state, user_id, &liked_ids).await?;

    // Stage 2.5: fetch Spotify artist genres and merge into tag space.
    stage_fetch_artist_genres(&state, user_id, &liked_ids, &token).await?;

    // Stage 3: fetch lyrics for any tracks missing in cache. Needed
    // upfront (rather than lazily on track-detail) so the theme stage
    // below has data to classify.
    stage_fetch_lyrics(&state, user_id, &liked_ids).await?;

    // Stage 4: embed any tracks missing in embeddings cache.
    stage_embed(&state, user_id, &liked_ids).await?;

    // Stage 5: fetch YouTube comment-derived emotion for any tracks not yet
    // cached. Failures are logged-and-continued; ensure_emotion writes a
    // sentinel row on misses so we don't retry forever.
    stage_fetch_emotion(&state, user_id, &liked_ids).await?;

    // Stage 6: zero-shot theme classification over cached lyrics. Tracks
    // without usable lyrics get a `had_lyrics = false` sentinel.
    stage_fetch_themes(&state, user_id, &liked_ids).await?;

    // Done.
    sqlx::query(
        "UPDATE sync_jobs SET status='done', stage=NULL, finished_at=now(), updated_at=now() \
         WHERE user_id = $1",
    )
    .bind(user_id)
    .execute(&state.db)
    .await?;

    Ok(())
}

#[derive(Debug, Deserialize)]
struct SavedPage {
    items: Vec<SavedItem>,
    next: Option<String>,
    #[serde(default)]
    total: Option<i32>,
}

#[derive(Debug, Deserialize)]
struct SavedItem {
    added_at: Option<DateTime<Utc>>,
    track: SpotifyFullTrack,
}

#[derive(Debug, Deserialize)]
struct SpotifyFullTrack {
    id: Option<String>,
    name: String,
    duration_ms: Option<i32>,
    artists: Vec<TrackArtist>,
    album: TrackAlbum,
    #[serde(default)]
    external_ids: Option<TrackExternalIds>,
}

#[derive(Debug, Deserialize)]
struct TrackArtist {
    #[serde(default)]
    id: Option<String>,
    name: String,
}

#[derive(Debug, Deserialize)]
struct SpotifyArtistsResponse {
    artists: Vec<SpotifyArtistItem>,
}

#[derive(Debug, Deserialize)]
struct SpotifyArtistItem {
    id: String,
    #[serde(default)]
    genres: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct TrackAlbum {
    name: String,
    #[serde(default)]
    images: Vec<TrackImage>,
}

#[derive(Debug, Deserialize)]
struct TrackImage {
    url: String,
}

#[derive(Debug, Deserialize)]
struct TrackExternalIds {
    #[serde(default)]
    isrc: Option<String>,
}

async fn stage_fetch_library(
    state: &AppState,
    user_id: Uuid,
    token: &str,
    limit: Option<usize>,
) -> anyhow::Result<Vec<String>> {
    set_status(&state.db, user_id, "running", Some("fetching_library"), 0, 0, None).await?;
    let mut url = format!("{SPOTIFY_API}/me/tracks?limit=50&offset=0");
    let mut out_ids: Vec<String> = Vec::new();
    let mut total_known: Option<i32> = None;

    loop {
        let resp = state.http.get(&url).bearer_auth(token).send().await?;
        if !resp.status().is_success() {
            let s = resp.status();
            let body = resp.text().await.unwrap_or_default();
            anyhow::bail!("spotify /me/tracks failed: {s}: {body}");
        }
        let page: SavedPage = resp.json().await?;
        if total_known.is_none() {
            total_known = page.total;
        }

        // Persist this page in a single transaction.
        let mut tx = state.db.begin().await?;
        // Wipe user_liked_tracks for this user only on the very first page
        // of a fresh sync, so we don't keep stale rows for unliked tracks.
        if out_ids.is_empty() {
            sqlx::query("DELETE FROM user_liked_tracks WHERE user_id = $1")
                .bind(user_id)
                .execute(&mut *tx)
                .await?;
        }

        for item in &page.items {
            let Some(id) = item.track.id.clone() else {
                continue;
            };
            let artists: Vec<String> =
                item.track.artists.iter().map(|a| a.name.clone()).collect();
            let artist_ids: Vec<String> = item.track.artists.iter()
                .filter_map(|a| a.id.clone())
                .collect();
            let image_url = item.track.album.images.first().map(|i| i.url.clone());
            let isrc = item
                .track
                .external_ids
                .as_ref()
                .and_then(|e| e.isrc.clone());

            sqlx::query(
                "INSERT INTO tracks (spotify_track_id, name, artists, artist_ids, album, image_url, duration_ms, isrc, fetched_at) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, now()) \
                 ON CONFLICT (spotify_track_id) DO UPDATE SET \
                    name = EXCLUDED.name, \
                    artists = EXCLUDED.artists, \
                    artist_ids = EXCLUDED.artist_ids, \
                    album = EXCLUDED.album, \
                    image_url = EXCLUDED.image_url, \
                    duration_ms = EXCLUDED.duration_ms, \
                    isrc = EXCLUDED.isrc, \
                    fetched_at = now()",
            )
            .bind(&id)
            .bind(&item.track.name)
            .bind(&artists)
            .bind(&artist_ids)
            .bind(&item.track.album.name)
            .bind(image_url)
            .bind(item.track.duration_ms)
            .bind(isrc)
            .execute(&mut *tx)
            .await?;

            sqlx::query(
                "INSERT INTO user_liked_tracks (user_id, spotify_track_id, added_at) \
                 VALUES ($1, $2, $3) \
                 ON CONFLICT (user_id, spotify_track_id) DO UPDATE SET \
                    added_at = EXCLUDED.added_at",
            )
            .bind(user_id)
            .bind(&id)
            .bind(item.added_at)
            .execute(&mut *tx)
            .await?;

            out_ids.push(id);
        }
        tx.commit().await?;

        let display_total = limit
            .map(|n| n.min(total_known.unwrap_or(0) as usize) as i32)
            .unwrap_or_else(|| total_known.unwrap_or(out_ids.len() as i32));
        update_progress(
            &state.db,
            user_id,
            "fetching_library",
            out_ids.len() as i32,
            display_total,
        )
        .await?;

        // Stop paginating once we have enough tracks.
        if limit.map(|n| out_ids.len() >= n).unwrap_or(false) {
            break;
        }

        match page.next {
            Some(next) => url = next,
            None => break,
        }
    }
    Ok(out_ids)
}

async fn stage_fetch_tags(
    state: &AppState,
    user_id: Uuid,
    ids: &[String],
) -> anyhow::Result<()> {
    set_status(
        &state.db,
        user_id,
        "running",
        Some("fetching_tags"),
        0,
        ids.len() as i32,
        None,
    )
    .await?;

    // Find the IDs not yet in track_tags.
    let cached: Vec<String> = sqlx::query_scalar(
        "SELECT spotify_track_id FROM track_tags WHERE spotify_track_id = ANY($1)",
    )
    .bind(ids)
    .fetch_all(&state.db)
    .await?;
    let cached_set: std::collections::HashSet<String> = cached.into_iter().collect();
    let missing: Vec<String> = ids
        .iter()
        .filter(|id| !cached_set.contains(*id))
        .cloned()
        .collect();

    let already = (ids.len() - missing.len()) as i32;
    update_progress(
        &state.db,
        user_id,
        "fetching_tags",
        already,
        ids.len() as i32,
    )
    .await?;

    if missing.is_empty() {
        return Ok(());
    }

    let track_meta = load_track_meta(&state.db, &missing).await?;

    let lastfm = state.lastfm.clone();
    let pool = state.db.clone();
    let total = ids.len() as i32;
    let already_arc = Arc::new(std::sync::atomic::AtomicI32::new(already));

    let s = stream::iter(missing.into_iter())
        .map(|id| {
            let lastfm = lastfm.clone();
            let pool = pool.clone();
            let already_arc = already_arc.clone();
            let meta = track_meta.get(&id).cloned();
            async move {
                let (artist, name) = match meta {
                    Some(m) => m,
                    None => return Ok::<(), anyhow::Error>(()),
                };
                let tags = lastfm.clean_tags(&artist, &name).await;
                sqlx::query(
                    "INSERT INTO track_tags (spotify_track_id, tags, looked_up_at) \
                     VALUES ($1, $2, now()) \
                     ON CONFLICT (spotify_track_id) DO UPDATE SET \
                        tags = EXCLUDED.tags, looked_up_at = now()",
                )
                .bind(&id)
                .bind(&tags)
                .execute(&pool)
                .await?;
                let done = already_arc
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                    + 1;
                if done % 10 == 0 || done == total {
                    let _ = update_progress(
                        &pool,
                        user_id,
                        "fetching_tags",
                        done,
                        total,
                    )
                    .await;
                }
                Ok(())
            }
        })
        .buffer_unordered(TAG_FETCH_CONCURRENCY);

    futures::pin_mut!(s);
    while let Some(res) = s.next().await {
        if let Err(e) = res {
            tracing::warn!(error = %e, "tag fetch error (continuing)");
        }
    }

    let final_total = ids.len() as i32;
    update_progress(&state.db, user_id, "fetching_tags", final_total, final_total).await?;
    Ok(())
}

async fn stage_fetch_artist_genres(
    state: &AppState,
    user_id: Uuid,
    ids: &[String],
    token: &str,
) -> anyhow::Result<()> {
    set_status(&state.db, user_id, "running", Some("fetching_artist_genres"), 0, 0, None).await?;

    let all_artist_ids: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT unnest(artist_ids) FROM tracks \
         WHERE spotify_track_id = ANY($1) AND artist_ids <> '{}'",
    )
    .bind(ids)
    .fetch_all(&state.db)
    .await?;

    if all_artist_ids.is_empty() {
        return Ok(());
    }

    let cached: Vec<String> = sqlx::query_scalar(
        "SELECT artist_id FROM artist_genres WHERE artist_id = ANY($1)",
    )
    .bind(&all_artist_ids)
    .fetch_all(&state.db)
    .await?;
    let cached_set: std::collections::HashSet<String> = cached.into_iter().collect();
    let missing: Vec<String> = all_artist_ids
        .iter()
        .filter(|id| !cached_set.contains(*id))
        .cloned()
        .collect();

    let total = all_artist_ids.len() as i32;
    let mut done = (total - missing.len() as i32).max(0);
    update_progress(&state.db, user_id, "fetching_artist_genres", done, total).await?;

    for chunk in missing.chunks(50) {
        let ids_param = chunk.join(",");
        let resp = state
            .http
            .get(format!("{SPOTIFY_API}/artists?ids={ids_param}"))
            .bearer_auth(token)
            .send()
            .await?;

        if !resp.status().is_success() {
            tracing::warn!("artist genres fetch failed: {}", resp.status());
            done += chunk.len() as i32;
            update_progress(&state.db, user_id, "fetching_artist_genres", done, total).await?;
            continue;
        }

        let data: SpotifyArtistsResponse = resp.json().await?;
        for artist in &data.artists {
            sqlx::query(
                "INSERT INTO artist_genres (artist_id, genres, fetched_at) \
                 VALUES ($1, $2, now()) \
                 ON CONFLICT (artist_id) DO UPDATE SET \
                    genres = EXCLUDED.genres, fetched_at = now()",
            )
            .bind(&artist.id)
            .bind(&artist.genres)
            .execute(&state.db)
            .await?;
        }
        done += chunk.len() as i32;
        update_progress(&state.db, user_id, "fetching_artist_genres", done, total).await?;
    }

    Ok(())
}

async fn stage_embed(
    state: &AppState,
    user_id: Uuid,
    ids: &[String],
) -> anyhow::Result<()> {
    let stored_model = format!("{}#{}", state.embedder_model, TEXT_VERSION);
    set_status(
        &state.db,
        user_id,
        "running",
        Some("embedding"),
        0,
        ids.len() as i32,
        None,
    )
    .await?;

    let cached: Vec<String> = sqlx::query_scalar(
        "SELECT spotify_track_id FROM track_embeddings \
         WHERE model = $1 AND spotify_track_id = ANY($2)",
    )
    .bind(&stored_model)
    .bind(ids)
    .fetch_all(&state.db)
    .await?;
    let cached_set: std::collections::HashSet<String> = cached.into_iter().collect();
    let missing: Vec<String> = ids
        .iter()
        .filter(|id| !cached_set.contains(*id))
        .cloned()
        .collect();

    let already = (ids.len() - missing.len()) as i32;
    update_progress(
        &state.db,
        user_id,
        "embedding",
        already,
        ids.len() as i32,
    )
    .await?;

    if missing.is_empty() {
        return Ok(());
    }

    // Build text per track from the cached metadata + tags.
    let track_meta = load_track_meta(&state.db, &missing).await?;
    let tag_map = load_tags_map(&state.db, &missing).await?;

    let texts: Vec<(String, String)> = missing
        .iter()
        .filter_map(|id| {
            let (artist, name) = track_meta.get(id)?.clone();
            let album_artist_text = format!("{} by {}", name, artist);
            let tags = tag_map.get(id).cloned().unwrap_or_default();
            let text = if tags.is_empty() {
                album_artist_text
            } else {
                format!("{}. Tags: {}", album_artist_text, tags.join(", "))
            };
            Some((id.clone(), text))
        })
        .collect();

    let mut done_count = already;
    for chunk in texts.chunks(128) {
        let batch: Vec<String> = chunk.iter().map(|(_, t)| t.clone()).collect();
        let resp = state.embedder.embed(&batch).await?;
        let to_upsert: Vec<(String, String, Vec<f32>)> = chunk
            .iter()
            .zip(resp.embeddings.iter())
            .map(|((id, text), emb)| (id.clone(), text.clone(), emb.clone()))
            .collect();
        embeddings::upsert_many(&state.db, &stored_model, &to_upsert).await?;
        done_count += chunk.len() as i32;
        update_progress(
            &state.db,
            user_id,
            "embedding",
            done_count,
            ids.len() as i32,
        )
        .await?;
    }

    Ok(())
}

async fn stage_fetch_lyrics(
    state: &AppState,
    user_id: Uuid,
    ids: &[String],
) -> anyhow::Result<()> {
    set_status(
        &state.db,
        user_id,
        "running",
        Some("fetching_lyrics"),
        0,
        ids.len() as i32,
        None,
    )
    .await?;

    let cached: Vec<String> = sqlx::query_scalar(
        "SELECT spotify_track_id FROM track_lyrics WHERE spotify_track_id = ANY($1)",
    )
    .bind(ids)
    .fetch_all(&state.db)
    .await?;
    let cached_set: std::collections::HashSet<String> = cached.into_iter().collect();
    let missing: Vec<String> = ids
        .iter()
        .filter(|id| !cached_set.contains(*id))
        .cloned()
        .collect();

    let already = (ids.len() - missing.len()) as i32;
    update_progress(
        &state.db,
        user_id,
        "fetching_lyrics",
        already,
        ids.len() as i32,
    )
    .await?;

    if missing.is_empty() {
        return Ok(());
    }

    let track_meta = load_track_meta_with_album(&state.db, &missing).await?;
    let lyrics = state.lyrics.clone();
    let pool = state.db.clone();
    let total = ids.len() as i32;
    let already_arc = Arc::new(std::sync::atomic::AtomicI32::new(already));

    let s = stream::iter(missing.into_iter())
        .map(|id| {
            let lyrics = lyrics.clone();
            let pool = pool.clone();
            let already_arc = already_arc.clone();
            let meta = track_meta.get(&id).cloned();
            async move {
                if let Some((artist, name, album, duration_sec)) = meta {
                    let duration = duration_sec.map(|d| d as u64).unwrap_or(0);
                    // lookup_cached writes through on miss (including a
                    // null-content row for "tried, no lyrics") so we don't
                    // need to handle the result here.
                    let _ = lyrics
                        .lookup_cached(&id, &artist, &name, Some(&album), duration)
                        .await;
                }
                let done = already_arc
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                    + 1;
                if done % 10 == 0 || done == total {
                    let _ =
                        update_progress(&pool, user_id, "fetching_lyrics", done, total).await;
                }
                Ok::<(), anyhow::Error>(())
            }
        })
        .buffer_unordered(LYRICS_FETCH_CONCURRENCY);

    futures::pin_mut!(s);
    while let Some(res) = s.next().await {
        if let Err(e) = res {
            tracing::warn!(error = %e, "lyrics fetch error (continuing)");
        }
    }

    let final_total = ids.len() as i32;
    update_progress(
        &state.db,
        user_id,
        "fetching_lyrics",
        final_total,
        final_total,
    )
    .await?;
    Ok(())
}

async fn stage_fetch_emotion(
    state: &AppState,
    user_id: Uuid,
    ids: &[String],
) -> anyhow::Result<()> {
    set_status(
        &state.db,
        user_id,
        "running",
        Some("fetching_emotion"),
        0,
        ids.len() as i32,
        None,
    )
    .await?;

    // Either positive (comment_count >= 0) or sentinel (comment_count = -1)
    // rows count as "already processed" — we don't retry sentinels here.
    let cached: Vec<String> = sqlx::query_scalar(
        "SELECT spotify_track_id FROM track_emotion WHERE spotify_track_id = ANY($1)",
    )
    .bind(ids)
    .fetch_all(&state.db)
    .await?;
    let cached_set: std::collections::HashSet<String> = cached.into_iter().collect();
    let missing: Vec<String> = ids
        .iter()
        .filter(|id| !cached_set.contains(*id))
        .cloned()
        .collect();

    let already = (ids.len() - missing.len()) as i32;
    update_progress(
        &state.db,
        user_id,
        "fetching_emotion",
        already,
        ids.len() as i32,
    )
    .await?;

    if missing.is_empty() {
        return Ok(());
    }

    let track_meta = load_track_meta_full(&state.db, &missing).await?;
    let youtube = state.youtube.clone();
    let pool = state.db.clone();
    let total = ids.len() as i32;
    let already_arc = Arc::new(std::sync::atomic::AtomicI32::new(already));

    let s = stream::iter(missing.into_iter())
        .map(|id| {
            let youtube = youtube.clone();
            let pool = pool.clone();
            let already_arc = already_arc.clone();
            let meta = track_meta.get(&id).cloned();
            async move {
                let Some((artist, name, duration_sec)) = meta else {
                    return Ok::<(), anyhow::Error>(());
                };
                // ensure_emotion handles its own caching, including the
                // sentinel write on miss. Errors here are network/upstream
                // failures we shouldn't let kill the whole sync.
                if let Err(e) = youtube
                    .ensure_emotion(&id, &name, &artist, duration_sec)
                    .await
                {
                    tracing::warn!(track_id = %id, error = %e, "emotion fetch failed (continuing)");
                }
                let done = already_arc
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                    + 1;
                if done % 5 == 0 || done == total {
                    let _ =
                        update_progress(&pool, user_id, "fetching_emotion", done, total).await;
                }
                Ok(())
            }
        })
        .buffer_unordered(EMOTION_FETCH_CONCURRENCY);

    futures::pin_mut!(s);
    while let Some(res) = s.next().await {
        if let Err(e) = res {
            tracing::warn!(error = %e, "emotion stage error (continuing)");
        }
    }

    let final_total = ids.len() as i32;
    update_progress(
        &state.db,
        user_id,
        "fetching_emotion",
        final_total,
        final_total,
    )
    .await?;
    Ok(())
}

async fn stage_fetch_themes(
    state: &AppState,
    user_id: Uuid,
    ids: &[String],
) -> anyhow::Result<()> {
    set_status(
        &state.db,
        user_id,
        "running",
        Some("fetching_themes"),
        0,
        ids.len() as i32,
        None,
    )
    .await?;

    let cached: Vec<String> = sqlx::query_scalar(
        "SELECT spotify_track_id FROM track_theme WHERE spotify_track_id = ANY($1)",
    )
    .bind(ids)
    .fetch_all(&state.db)
    .await?;
    let cached_set: std::collections::HashSet<String> = cached.into_iter().collect();
    let missing: Vec<String> = ids
        .iter()
        .filter(|id| !cached_set.contains(*id))
        .cloned()
        .collect();

    let already = (ids.len() - missing.len()) as i32;
    let total = ids.len() as i32;
    update_progress(&state.db, user_id, "fetching_themes", already, total).await?;

    if missing.is_empty() {
        return Ok(());
    }

    // Bulk-fetch lyrics for all missing tracks in one query — avoids N
    // individual SELECTs in the old per-track ensure_theme approach.
    let lyric_rows = sqlx::query(
        "SELECT spotify_track_id, plain, synced, instrumental \
         FROM track_lyrics WHERE spotify_track_id = ANY($1)",
    )
    .bind(&missing)
    .fetch_all(&state.db)
    .await?;

    let fetched_ids: std::collections::HashSet<String> = lyric_rows
        .iter()
        .filter_map(|r| r.try_get::<String, _>("spotify_track_id").ok())
        .collect();

    let mut lyrics_map: Vec<(String, String)> = Vec::new();
    let mut no_lyrics: Vec<String> = Vec::new();

    for r in lyric_rows {
        let id: String = r.try_get("spotify_track_id")?;
        let instrumental: bool = r.try_get("instrumental").unwrap_or(false);
        if instrumental {
            no_lyrics.push(id);
            continue;
        }
        let plain: Option<String> = r.try_get("plain").ok().flatten();
        let synced: Option<String> = r.try_get("synced").ok().flatten();
        let text = match plain.filter(|p| !p.trim().is_empty()) {
            Some(p) => p,
            None => {
                let stripped = synced
                    .map(|s| crate::themes::strip_synced_timestamps(&s))
                    .unwrap_or_default();
                if stripped.trim().is_empty() {
                    no_lyrics.push(id);
                    continue;
                }
                stripped
            }
        };
        lyrics_map.push((id, text));
    }

    // Tracks with no row in track_lyrics at all also get a sentinel.
    for id in &missing {
        if !fetched_ids.contains(id) {
            no_lyrics.push(id.clone());
        }
    }

    // Write had_lyrics=false sentinels for tracks with no usable lyrics.
    let sentinel = crate::themes::ThemeVec::zero_pub(false);
    for id in &no_lyrics {
        if let Err(e) = state.themes.store(id, &sentinel, "none").await {
            tracing::warn!(track_id = %id, error = %e, "theme sentinel write failed");
        }
    }

    // Batch-classify tracks with lyrics — one HTTP call per THEME_BATCH_SIZE
    // tracks instead of one call per track. BART batches the NLI pairs
    // together, giving 4-8× better CPU throughput than individual calls.
    let mut done = already + no_lyrics.len() as i32;
    update_progress(&state.db, user_id, "fetching_themes", done, total).await?;

    for chunk in lyrics_map.chunks(THEME_BATCH_SIZE) {
        let texts: Vec<String> = chunk
            .iter()
            .map(|(_, text)| text[..text.len().min(3500)].to_string())
            .collect();

        match state.embedder.theme_batch(texts).await {
            Ok(resp) => {
                for (i, (id, _)) in chunk.iter().enumerate() {
                    let scores = resp.per_text.get(i).map(|s| s.as_slice()).unwrap_or(&[]);
                    let vec = crate::themes::build_vec_from_scores(&resp.labels, scores);
                    if let Err(e) = state.themes.store(id, &vec, &resp.model).await {
                        tracing::warn!(track_id = %id, error = %e, "theme store failed");
                    }
                }
            }
            Err(e) => {
                tracing::warn!(error = %e, "theme-batch call failed, writing sentinels");
                for (id, _) in chunk {
                    if let Err(e2) = state.themes.store(id, &sentinel, "none").await {
                        tracing::warn!(track_id = %id, error = %e2, "theme sentinel write failed");
                    }
                }
            }
        }

        done += chunk.len() as i32;
        update_progress(&state.db, user_id, "fetching_themes", done, total).await?;
    }

    update_progress(&state.db, user_id, "fetching_themes", total, total).await?;
    Ok(())
}

/// Variant of `load_track_meta_full` that also includes the album name —
/// needed for LRCLIB's `/get` exact-match lookup.
async fn load_track_meta_with_album(
    pool: &Pool,
    ids: &[String],
) -> anyhow::Result<std::collections::HashMap<String, (String, String, String, Option<i32>)>> {
    if ids.is_empty() {
        return Ok(std::collections::HashMap::new());
    }
    let rows = sqlx::query(
        "SELECT spotify_track_id, name, artists, album, duration_ms FROM tracks \
         WHERE spotify_track_id = ANY($1)",
    )
    .bind(ids)
    .fetch_all(pool)
    .await?;
    let mut out = std::collections::HashMap::with_capacity(rows.len());
    for r in rows {
        let id: String = r.try_get("spotify_track_id")?;
        let name: String = r.try_get("name")?;
        let artists: Vec<String> = r.try_get("artists")?;
        let album: String = r.try_get("album")?;
        let duration_ms: Option<i32> = r.try_get("duration_ms").ok().flatten();
        let primary = artists.first().cloned().unwrap_or_default();
        let duration_sec = duration_ms.map(|ms| (ms / 1000).max(1));
        out.insert(id, (primary, name, album, duration_sec));
    }
    Ok(out)
}

/// Like `load_track_meta` but also includes duration in seconds, needed for
/// the YouTube matcher to score candidates against the expected track length.
async fn load_track_meta_full(
    pool: &Pool,
    ids: &[String],
) -> anyhow::Result<std::collections::HashMap<String, (String, String, Option<i32>)>> {
    if ids.is_empty() {
        return Ok(std::collections::HashMap::new());
    }
    let rows = sqlx::query(
        "SELECT spotify_track_id, name, artists, duration_ms FROM tracks \
         WHERE spotify_track_id = ANY($1)",
    )
    .bind(ids)
    .fetch_all(pool)
    .await?;
    let mut out = std::collections::HashMap::with_capacity(rows.len());
    for r in rows {
        let id: String = r.try_get("spotify_track_id")?;
        let name: String = r.try_get("name")?;
        let artists: Vec<String> = r.try_get("artists")?;
        let duration_ms: Option<i32> = r.try_get("duration_ms").ok().flatten();
        let primary = artists.first().cloned().unwrap_or_default();
        let duration_sec = duration_ms.map(|ms| (ms / 1000).max(1));
        out.insert(id, (primary, name, duration_sec));
    }
    Ok(out)
}

async fn load_track_meta(
    pool: &Pool,
    ids: &[String],
) -> anyhow::Result<std::collections::HashMap<String, (String, String)>> {
    if ids.is_empty() {
        return Ok(std::collections::HashMap::new());
    }
    let rows = sqlx::query(
        "SELECT spotify_track_id, name, artists FROM tracks \
         WHERE spotify_track_id = ANY($1)",
    )
    .bind(ids)
    .fetch_all(pool)
    .await?;
    let mut out = std::collections::HashMap::with_capacity(rows.len());
    for r in rows {
        let id: String = r.try_get("spotify_track_id")?;
        let name: String = r.try_get("name")?;
        let artists: Vec<String> = r.try_get("artists")?;
        let primary = artists.first().cloned().unwrap_or_default();
        out.insert(id, (primary, name));
    }
    Ok(out)
}

async fn load_tags_map(
    pool: &Pool,
    ids: &[String],
) -> anyhow::Result<std::collections::HashMap<String, Vec<String>>> {
    if ids.is_empty() {
        return Ok(std::collections::HashMap::new());
    }
    // Last.fm tags
    let rows = sqlx::query(
        "SELECT spotify_track_id, tags FROM track_tags WHERE spotify_track_id = ANY($1)",
    )
    .bind(ids)
    .fetch_all(pool)
    .await?;
    let mut out: std::collections::HashMap<String, Vec<String>> =
        std::collections::HashMap::with_capacity(ids.len());
    for r in rows {
        let id: String = r.try_get("spotify_track_id")?;
        let tags: Vec<String> = r.try_get("tags")?;
        out.insert(id, tags);
    }
    // Spotify artist genres merged into embedding text for genre signal
    let genre_rows = sqlx::query(
        "SELECT t.spotify_track_id, ag.genres \
         FROM tracks t \
         JOIN artist_genres ag ON ag.artist_id = ANY(t.artist_ids) \
         WHERE t.spotify_track_id = ANY($1) AND ag.genres <> '{}'",
    )
    .bind(ids)
    .fetch_all(pool)
    .await?;
    for r in genre_rows {
        let id: String = r.try_get("spotify_track_id")?;
        let genres: Vec<String> = r.try_get("genres")?;
        let entry = out.entry(id).or_default();
        let mut seen: std::collections::HashSet<String> = entry.iter().cloned().collect();
        for g in genres {
            if seen.insert(g.clone()) {
                entry.push(g);
            }
        }
    }
    Ok(out)
}

async fn set_status(
    pool: &Pool,
    user_id: Uuid,
    status: &str,
    stage: Option<&str>,
    progress: i32,
    total: i32,
    error: Option<&str>,
) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO sync_jobs (user_id, status, stage, progress, total, started_at, updated_at, error) \
         VALUES ($1, $2, $3, $4, $5, COALESCE((SELECT started_at FROM sync_jobs WHERE user_id = $1), now()), now(), $6) \
         ON CONFLICT (user_id) DO UPDATE SET \
            status = EXCLUDED.status, \
            stage = EXCLUDED.stage, \
            progress = EXCLUDED.progress, \
            total = EXCLUDED.total, \
            updated_at = now(), \
            error = EXCLUDED.error",
    )
    .bind(user_id)
    .bind(status)
    .bind(stage)
    .bind(progress)
    .bind(total)
    .bind(error)
    .execute(pool)
    .await?;
    Ok(())
}

async fn update_progress(
    pool: &Pool,
    user_id: Uuid,
    stage: &str,
    progress: i32,
    total: i32,
) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE sync_jobs SET stage = $2, progress = $3, total = $4, updated_at = now() \
         WHERE user_id = $1",
    )
    .bind(user_id)
    .bind(stage)
    .bind(progress)
    .bind(total)
    .execute(pool)
    .await?;
    Ok(())
}
