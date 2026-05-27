//! Library reads. Backed by the `tracks` × `user_liked_tracks` cache that
//! the sync engine populates. If the user has never synced (or sync is in
//! progress and has zero rows yet) callers should treat the empty library
//! as "not ready" and prompt the client to sync.

use std::collections::HashMap;

use serde::Deserialize;
use sqlx::Row;

use crate::error::{AppError, AppResult};
use crate::user::User;
use crate::AppState;

/// Bumped whenever the embedding text format changes — appended to the
/// embedder model id before caching so older entries get refreshed lazily.
pub const TEXT_VERSION: &str = "v6-cache";

#[derive(Debug, Clone, Deserialize)]
pub struct TrackLite {
    pub id: Option<String>,
    pub name: String,
    pub artists: Vec<ArtistLite>,
    pub album: AlbumLite,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ArtistLite {
    pub name: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct AlbumLite {
    pub name: String,
    #[serde(default)]
    pub images: Vec<ImageLite>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ImageLite {
    pub url: String,
}

pub struct UserLibrary {
    pub tracks: Vec<TrackLite>,
    pub embeddings: HashMap<String, Vec<f32>>,
    pub tags: HashMap<String, Vec<String>>,
    /// 7-D emotion vector per track. Only includes tracks with a positive
    /// (comment_count >= 0) row in `track_emotion`. Sentinels are filtered.
    pub emotions: HashMap<String, [f32; 7]>,
    /// 10-D theme vector per track. Only includes tracks with `had_lyrics =
    /// true`. Sentinels are filtered.
    pub themes: HashMap<String, [f32; 10]>,
    /// Normalized BPM in [0, 1] (clamped 40–200, then mapped linearly).
    /// Missing for tracks with no GetSongBPM row.
    pub bpm_norm: HashMap<String, f32>,
    pub stored_model: String,
}

/// Load the user's library from the local cache. Returns an empty library
/// if the user has never synced; callers should check `tracks.len()` and
/// surface a "sync first" message rather than treating that as success.
pub async fn ensure_user_library(state: &AppState, user: &User) -> AppResult<UserLibrary> {
    let stored_model = format!("{}#{}", state.embedder_model, TEXT_VERSION);

    let track_rows = sqlx::query(
        "SELECT t.spotify_track_id, t.name, t.artists, t.album, t.image_url \
         FROM user_liked_tracks ul \
         JOIN tracks t ON t.spotify_track_id = ul.spotify_track_id \
         WHERE ul.user_id = $1 \
         ORDER BY ul.added_at DESC NULLS LAST",
    )
    .bind(user.id)
    .fetch_all(&state.db)
    .await
    .map_err(|e| AppError::Internal(e.into()))?;

    let mut tracks: Vec<TrackLite> = Vec::with_capacity(track_rows.len());
    let mut ids: Vec<String> = Vec::with_capacity(track_rows.len());
    for r in track_rows {
        let id: String = r
            .try_get("spotify_track_id")
            .map_err(|e| AppError::Internal(e.into()))?;
        let name: String = r
            .try_get("name")
            .map_err(|e| AppError::Internal(e.into()))?;
        let artists_v: Vec<String> = r
            .try_get("artists")
            .map_err(|e| AppError::Internal(e.into()))?;
        let album: String = r
            .try_get("album")
            .map_err(|e| AppError::Internal(e.into()))?;
        let image_url: Option<String> = r
            .try_get("image_url")
            .map_err(|e| AppError::Internal(e.into()))?;

        ids.push(id.clone());
        tracks.push(TrackLite {
            id: Some(id),
            name,
            artists: artists_v
                .into_iter()
                .map(|n| ArtistLite { name: n })
                .collect(),
            album: AlbumLite {
                name: album,
                images: image_url
                    .map(|url| vec![ImageLite { url }])
                    .unwrap_or_default(),
            },
        });
    }

    let embeddings = if ids.is_empty() {
        HashMap::new()
    } else {
        crate::embeddings::fetch_cached(&state.db, &ids, &stored_model)
            .await
            .map_err(|e| AppError::Internal(e.into()))?
    };

    let tags = if ids.is_empty() {
        HashMap::new()
    } else {
        load_tags(&state.db, &ids)
            .await
            .map_err(|e| AppError::Internal(e.into()))?
    };

    let emotions = if ids.is_empty() {
        HashMap::new()
    } else {
        load_emotions(&state.db, &ids)
            .await
            .map_err(|e| AppError::Internal(e.into()))?
    };

    let themes = if ids.is_empty() {
        HashMap::new()
    } else {
        load_themes(&state.db, &ids)
            .await
            .map_err(|e| AppError::Internal(e.into()))?
    };

    let bpm_norm = if ids.is_empty() {
        HashMap::new()
    } else {
        load_bpm_norm(&state.db, &ids)
            .await
            .map_err(|e| AppError::Internal(e.into()))?
    };

    Ok(UserLibrary {
        tracks,
        embeddings,
        tags,
        emotions,
        themes,
        bpm_norm,
        stored_model,
    })
}

async fn load_tags(
    pool: &crate::db::Pool,
    ids: &[String],
) -> sqlx::Result<HashMap<String, Vec<String>>> {
    // Last.fm tags
    let rows = sqlx::query(
        "SELECT spotify_track_id, tags FROM track_tags WHERE spotify_track_id = ANY($1)",
    )
    .bind(ids)
    .fetch_all(pool)
    .await?;
    let mut out: HashMap<String, Vec<String>> = HashMap::with_capacity(ids.len());
    for r in rows {
        let id: String = r.try_get("spotify_track_id")?;
        let tags: Vec<String> = r.try_get("tags")?;
        out.insert(id, tags);
    }

    // Spotify artist genres — merged in to strengthen genre signal
    let artist_rows = sqlx::query(
        "SELECT t.spotify_track_id, ag.genres \
         FROM tracks t \
         JOIN artist_genres ag ON ag.artist_id = ANY(t.artist_ids) \
         WHERE t.spotify_track_id = ANY($1) AND ag.genres <> '{}'",
    )
    .bind(ids)
    .fetch_all(pool)
    .await?;

    for r in artist_rows {
        let id: String = r.try_get("spotify_track_id")?;
        let genres: Vec<String> = r.try_get("genres")?;
        let entry = out.entry(id).or_default();
        let mut seen: std::collections::HashSet<String> =
            entry.iter().cloned().collect();
        for g in genres {
            if seen.insert(g.clone()) {
                entry.push(g);
            }
        }
    }

    Ok(out)
}

async fn load_emotions(
    pool: &crate::db::Pool,
    ids: &[String],
) -> sqlx::Result<HashMap<String, [f32; 7]>> {
    // comment_count < 0 is the sentinel for "we tried, no useful YT data" —
    // skip those so they don't pollute the vibe vector with zeros.
    let rows = sqlx::query(
        "SELECT spotify_track_id, joy, sadness, anger, fear, surprise, disgust, neutral \
         FROM track_emotion \
         WHERE spotify_track_id = ANY($1) AND comment_count >= 0",
    )
    .bind(ids)
    .fetch_all(pool)
    .await?;
    let mut out = HashMap::with_capacity(rows.len());
    for r in rows {
        let id: String = r.try_get("spotify_track_id")?;
        let v: [f32; 7] = [
            r.try_get("joy")?,
            r.try_get("sadness")?,
            r.try_get("anger")?,
            r.try_get("fear")?,
            r.try_get("surprise")?,
            r.try_get("disgust")?,
            r.try_get("neutral")?,
        ];
        out.insert(id, v);
    }
    Ok(out)
}

async fn load_themes(
    pool: &crate::db::Pool,
    ids: &[String],
) -> sqlx::Result<HashMap<String, [f32; 10]>> {
    let rows = sqlx::query(
        "SELECT spotify_track_id, heartbreak, love, party, protest, spiritual, \
                nostalgia, loneliness, rebellion, hope, loss \
         FROM track_theme \
         WHERE spotify_track_id = ANY($1) AND had_lyrics = true",
    )
    .bind(ids)
    .fetch_all(pool)
    .await?;
    let mut out = HashMap::with_capacity(rows.len());
    for r in rows {
        let id: String = r.try_get("spotify_track_id")?;
        let v: [f32; 10] = [
            r.try_get("heartbreak")?,
            r.try_get("love")?,
            r.try_get("party")?,
            r.try_get("protest")?,
            r.try_get("spiritual")?,
            r.try_get("nostalgia")?,
            r.try_get("loneliness")?,
            r.try_get("rebellion")?,
            r.try_get("hope")?,
            r.try_get("loss")?,
        ];
        out.insert(id, v);
    }
    Ok(out)
}

async fn load_bpm_norm(
    pool: &crate::db::Pool,
    ids: &[String],
) -> sqlx::Result<HashMap<String, f32>> {
    let rows = sqlx::query(
        "SELECT spotify_track_id, tempo FROM track_bpm \
         WHERE spotify_track_id = ANY($1) AND tempo IS NOT NULL",
    )
    .bind(ids)
    .fetch_all(pool)
    .await?;
    let mut out = HashMap::with_capacity(rows.len());
    for r in rows {
        let id: String = r.try_get("spotify_track_id")?;
        let tempo: f32 = r.try_get("tempo")?;
        // Clamp to a sensible BPM range; map to [0, 1].
        let clamped = tempo.clamp(40.0, 200.0);
        let norm = (clamped - 40.0) / 160.0;
        out.insert(id, norm);
    }
    Ok(out)
}
