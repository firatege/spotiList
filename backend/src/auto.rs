//! Auto-clustered playlists — group the user's liked songs into themed
//! playlists by clustering their embeddings, then label each cluster from
//! its dominant Last.fm tags. Persisted in `auto_playlists` /
//! `auto_playlist_tracks` so re-renders are cheap.

use std::collections::HashMap;

use axum::extract::{Path, State};
use axum::routing::{get, post};
use axum::{Json, Router};
use axum_extra::extract::cookie::PrivateCookieJar;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::Row;
use uuid::Uuid;

use crate::auth::{current_user, ensure_fresh_token};
use crate::error::{AppError, AppResult};
use crate::library::{ensure_user_library, TrackLite};
use crate::user::User;
use crate::AppState;

const SPOTIFY_API: &str = "https://api.spotify.com/v1";

// Channel weights for the composite vibe vector. Default values; can be made
// env-configurable later. Higher = channel pulls clustering harder.
const WEIGHT_TAG: f32 = 1.2;
const WEIGHT_EMOTION: f32 = 1.5;
const WEIGHT_THEME: f32 = 1.5;
const WEIGHT_BPM: f32 = 0.8;

// HDBSCAN configuration.
const MIN_CLUSTER_SIZE: i32 = 5;
const MIN_SAMPLES: i32 = 3;

// Two-level clustering: groups larger than this get KMeans force-split.
const MAX_SPLIT_SIZE: usize = 60;

// Reserved cluster index for the Wildcards / outliers bucket (HDBSCAN noise).
const WILDCARDS_LABEL: i32 = -1;

const THEME_LABELS: [&str; 10] = [
    "heartbreak", "love", "party", "protest", "spiritual",
    "nostalgia", "loneliness", "rebellion", "hope", "loss",
];
const EMOTION_LABELS: [&str; 7] = [
    "joy", "sadness", "anger", "fear", "surprise", "disgust", "neutral",
];

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/auto-playlists", get(list))
        .route("/auto-playlists/regenerate", post(regenerate))
        .route("/auto-playlists/:id", get(get_one))
        .route("/auto-playlists/:id/save", post(save_to_spotify))
}

#[derive(Debug, Serialize)]
pub struct AutoPlaylistSummary {
    pub id: Uuid,
    pub name: String,
    pub description: Option<String>,
    pub track_count: i32,
    pub spotify_playlist_id: Option<String>,
    pub created_at: chrono::DateTime<chrono::Utc>,
    /// Up to 4 sample tracks for card display.
    pub sample: Vec<TrackOut>,
}

#[derive(Debug, Serialize)]
pub struct AutoPlaylistFull {
    pub id: Uuid,
    pub name: String,
    pub description: Option<String>,
    pub track_count: i32,
    pub spotify_playlist_id: Option<String>,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub tracks: Vec<TrackOut>,
}

#[derive(Debug, Serialize)]
pub struct TrackOut {
    pub id: String,
    pub name: String,
    pub artists: Vec<String>,
    pub album: String,
    pub image_url: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct RegenerateResponse {
    pub considered: usize,
    pub k: usize,
    pub playlists: Vec<AutoPlaylistSummary>,
}

async fn regenerate(
    State(state): State<AppState>,
    jar: PrivateCookieJar,
) -> AppResult<Json<RegenerateResponse>> {
    let mut user = current_user(&state, &jar).await?;
    let lib = ensure_user_library(&state, &mut user).await?;
    let considered = lib.tracks.len();

    if considered < 6 {
        return Err(AppError::Upstream(format!(
            "need at least 6 liked tracks to cluster, have {considered}"
        )));
    }

    // 1. Build the embedding matrix in a deterministic order
    let ordered: Vec<(String, &TrackLite, &Vec<f32>)> = lib
        .tracks
        .iter()
        .filter_map(|t| {
            let id = t.id.as_ref()?;
            let emb = lib.embeddings.get(id)?;
            Some((id.clone(), t, emb))
        })
        .collect();

    if ordered.len() < 6 {
        return Err(AppError::Upstream(format!(
            "only {} tracks have embeddings; try again",
            ordered.len()
        )));
    }

    // Build the composite vibe vector per track: tag embedding (384d) +
    // emotion (7d) + theme (10d) + bpm (1d), each scaled by a channel weight.
    // Tracks missing emotion/theme/bpm get zero subvectors for those channels
    // — they still cluster on tags. Total dim = 402.
    let matrix: Vec<Vec<f32>> = ordered
        .iter()
        .map(|(id, _, tag_emb)| build_vibe_vector(id, tag_emb, &lib))
        .collect();

    // 2. Cluster via the embedder service. Default to HDBSCAN; the embedder
    // auto-falls-back to small k-means if HDBSCAN labels everything as noise.
    let cluster_resp: ClusterResponse = state
        .http
        .post(format!("{}/cluster", &state.embedder.base_url()))
        .json(&json!({
            "embeddings": matrix,
            "algorithm": "hdbscan",
            "min_cluster_size": MIN_CLUSTER_SIZE,
            "min_samples": MIN_SAMPLES,
            "reassign_noise": false,
        }))
        .send()
        .await?
        .json()
        .await?;

    if cluster_resp.labels.len() != ordered.len() {
        return Err(AppError::Upstream(format!(
            "cluster label count mismatch: {} vs {}",
            cluster_resp.labels.len(),
            ordered.len()
        )));
    }

    // 3. Group track indices by cluster. HDBSCAN may emit label -1 for
    // outliers ("Wildcards") — we preserve that label as-is.
    let mut groups: HashMap<i32, Vec<usize>> = HashMap::new();
    for (idx, label) in cluster_resp.labels.iter().enumerate() {
        groups.entry(*label).or_default().push(idx);
    }

    // 3b. Iterative KMeans split: any group larger than MAX_SPLIT_SIZE gets
    //     force-split by KMeans until all groups fit. Max 3 rounds guards
    //     against pathological convergence. Wildcards (label -1) are split too
    //     and their sub-clusters become real playlists; only a truly small
    //     residual Wildcards group (≤ MAX_SPLIT_SIZE) stays as Wildcards.
    let mut next_label: i32 = groups.keys().copied().filter(|&l| l >= 0).max().unwrap_or(-1) + 1;
    for _ in 0..3 {
        let large_labels: Vec<i32> = groups
            .keys()
            .copied()
            .filter(|&l| groups[&l].len() > MAX_SPLIT_SIZE)
            .collect();
        if large_labels.is_empty() {
            break;
        }
        for label in large_labels {
            let indices = groups.remove(&label).unwrap();
            let sub_matrix: Vec<Vec<f32>> = indices.iter().map(|&i| matrix[i].clone()).collect();
            let sub_resp: ClusterResponse = state
                .http
                .post(format!("{}/cluster", &state.embedder.base_url()))
                .json(&json!({
                    "embeddings": sub_matrix,
                    "algorithm": "kmeans",
                    "target_per_cluster": MAX_SPLIT_SIZE,
                }))
                .send()
                .await?
                .json()
                .await?;

            let mut local_to_global: HashMap<i32, i32> = HashMap::new();
            for (&sub_label, &orig_idx) in sub_resp.labels.iter().zip(indices.iter()) {
                if !local_to_global.contains_key(&sub_label) {
                    let global = if sub_label < 0 { WILDCARDS_LABEL } else { let l = next_label; next_label += 1; l };
                    local_to_global.insert(sub_label, global);
                }
                let global = local_to_global[&sub_label];
                groups.entry(global).or_default().push(orig_idx);
            }
        }
    }

    // 4. Wipe existing auto-playlists for this user
    sqlx::query("DELETE FROM auto_playlists WHERE user_id = $1")
        .bind(user.id)
        .execute(&state.db)
        .await
        .map_err(|e| AppError::Internal(e.into()))?;

    // 5. Build, name, and persist new playlists
    let mut summaries: Vec<AutoPlaylistSummary> = Vec::with_capacity(groups.len());

    // Put real clusters first (ascending label), Wildcards last.
    let mut sorted_labels: Vec<i32> = groups.keys().copied().collect();
    sorted_labels.sort_by_key(|l| (*l == WILDCARDS_LABEL, *l));

    // Name real clusters: theme+emotion as primary, c-TF-IDF tags as fallback.
    let real_labels: Vec<i32> = sorted_labels
        .iter()
        .copied()
        .filter(|l| *l != WILDCARDS_LABEL)
        .collect();
    let cluster_tag_lists: Vec<Vec<String>> = real_labels
        .iter()
        .map(|label| {
            groups[label]
                .iter()
                .flat_map(|i| lib.tags.get(&ordered[*i].0).cloned().unwrap_or_default())
                .collect()
        })
        .collect();
    let ctfidf_names = state
        .embedder
        .name_clusters(&cluster_tag_lists, 3)
        .await
        .map_err(|e| AppError::Upstream(e.to_string()))?;
    // Map label → best available name.
    let label_to_name: HashMap<i32, String> = real_labels
        .iter()
        .zip(ctfidf_names.names.iter())
        .map(|(label, cn)| {
            let indices = &groups[label];
            // Theme+emotion name (language-agnostic).
            let vibe = vibe_name(indices, &ordered, &lib);
            // c-TF-IDF name (good for English-tagged tracks).
            let ctf = if cn.terms.len() >= 2 {
                cn.name.clone()
            } else {
                String::new()
            };
            // Prefer c-TF-IDF when it has ≥2 distinct terms (rich tag coverage),
            // otherwise fall back to theme+emotion.
            let nm = if !ctf.is_empty() { ctf } else if !vibe.is_empty() { vibe } else { format!("Cluster {}", label + 1) };
            (*label, nm)
        })
        .collect();

    for label in sorted_labels {
        let indices = &groups[&label];
        let cluster_tracks: Vec<&TrackLite> =
            indices.iter().map(|i| ordered[*i].1).collect();

        let is_wildcards = label == WILDCARDS_LABEL;
        let (name, description) = if is_wildcards {
            (
                "Wildcards".to_string(),
                format!(
                    "{} tracks that didn't fit any vibe — your eclectic side",
                    cluster_tracks.len()
                ),
            )
        } else {
            let nm = label_to_name
                .get(&label)
                .cloned()
                .unwrap_or_else(|| format!("Cluster {}", label + 1));
            (
                nm,
                format!(
                    "{} tracks · auto-clustered from your liked songs",
                    cluster_tracks.len()
                ),
            )
        };

        let inserted: (Uuid,) = sqlx::query_as(
            "INSERT INTO auto_playlists (user_id, name, description, cluster_index, track_count) \
             VALUES ($1, $2, $3, $4, $5) RETURNING id",
        )
        .bind(user.id)
        .bind(&name)
        .bind(&description)
        .bind(label)
        .bind(cluster_tracks.len() as i32)
        .fetch_one(&state.db)
        .await
        .map_err(|e| AppError::Internal(e.into()))?;
        let pid = inserted.0;

        // Insert tracks in the original order
        let mut tx = state
            .db
            .begin()
            .await
            .map_err(|e| AppError::Internal(e.into()))?;
        for (pos, t) in cluster_tracks.iter().enumerate() {
            let id = t.id.clone().unwrap_or_default();
            let artists: Vec<String> = t.artists.iter().map(|a| a.name.clone()).collect();
            let image_url = t.album.images.first().map(|i| i.url.clone());
            sqlx::query(
                "INSERT INTO auto_playlist_tracks \
                    (auto_playlist_id, position, spotify_track_id, name, artists, album, image_url) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7)",
            )
            .bind(pid)
            .bind(pos as i32)
            .bind(&id)
            .bind(&t.name)
            .bind(&artists)
            .bind(&t.album.name)
            .bind(image_url)
            .execute(&mut *tx)
            .await
            .map_err(|e| AppError::Internal(e.into()))?;
        }
        tx.commit()
            .await
            .map_err(|e| AppError::Internal(e.into()))?;

        let sample: Vec<TrackOut> = cluster_tracks
            .iter()
            .take(4)
            .map(|t| TrackOut {
                id: t.id.clone().unwrap_or_default(),
                name: t.name.clone(),
                artists: t.artists.iter().map(|a| a.name.clone()).collect(),
                album: t.album.name.clone(),
                image_url: t.album.images.first().map(|i| i.url.clone()),
            })
            .collect();

        summaries.push(AutoPlaylistSummary {
            id: pid,
            name,
            description: Some(description),
            track_count: cluster_tracks.len() as i32,
            spotify_playlist_id: None,
            created_at: chrono::Utc::now(),
            sample,
        });
    }

    Ok(Json(RegenerateResponse {
        considered,
        k: cluster_resp.k as usize,
        playlists: summaries,
    }))
}

async fn list(
    State(state): State<AppState>,
    jar: PrivateCookieJar,
) -> AppResult<Json<Vec<AutoPlaylistSummary>>> {
    let user = current_user(&state, &jar).await?;
    let summaries = list_for_user(&state, &user).await?;
    Ok(Json(summaries))
}

async fn list_for_user(
    state: &AppState,
    user: &User,
) -> AppResult<Vec<AutoPlaylistSummary>> {
    let rows = sqlx::query(
        "SELECT id, name, description, track_count, spotify_playlist_id, created_at \
         FROM auto_playlists WHERE user_id = $1 ORDER BY created_at DESC",
    )
    .bind(user.id)
    .fetch_all(&state.db)
    .await
    .map_err(|e| AppError::Internal(e.into()))?;

    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        let id: Uuid = r.try_get("id").map_err(|e| AppError::Internal(e.into()))?;
        let sample = sample_tracks(state, id, 4).await?;
        out.push(AutoPlaylistSummary {
            id,
            name: r
                .try_get("name")
                .map_err(|e| AppError::Internal(e.into()))?,
            description: r
                .try_get("description")
                .map_err(|e| AppError::Internal(e.into()))?,
            track_count: r
                .try_get("track_count")
                .map_err(|e| AppError::Internal(e.into()))?,
            spotify_playlist_id: r
                .try_get("spotify_playlist_id")
                .map_err(|e| AppError::Internal(e.into()))?,
            created_at: r
                .try_get("created_at")
                .map_err(|e| AppError::Internal(e.into()))?,
            sample,
        });
    }
    Ok(out)
}

async fn get_one(
    State(state): State<AppState>,
    jar: PrivateCookieJar,
    Path(id): Path<Uuid>,
) -> AppResult<Json<AutoPlaylistFull>> {
    let user = current_user(&state, &jar).await?;

    let row = sqlx::query(
        "SELECT id, name, description, track_count, spotify_playlist_id, created_at \
         FROM auto_playlists WHERE id = $1 AND user_id = $2",
    )
    .bind(id)
    .bind(user.id)
    .fetch_optional(&state.db)
    .await
    .map_err(|e| AppError::Internal(e.into()))?
    .ok_or_else(|| AppError::NotFound(format!("auto-playlist {id}")))?;

    let tracks = all_tracks(&state, id).await?;

    Ok(Json(AutoPlaylistFull {
        id,
        name: row
            .try_get("name")
            .map_err(|e| AppError::Internal(e.into()))?,
        description: row
            .try_get("description")
            .map_err(|e| AppError::Internal(e.into()))?,
        track_count: row
            .try_get("track_count")
            .map_err(|e| AppError::Internal(e.into()))?,
        spotify_playlist_id: row
            .try_get("spotify_playlist_id")
            .map_err(|e| AppError::Internal(e.into()))?,
        created_at: row
            .try_get("created_at")
            .map_err(|e| AppError::Internal(e.into()))?,
        tracks,
    }))
}

#[derive(Debug, Serialize)]
pub struct SaveAutoResponse {
    pub url: String,
    pub spotify_playlist_id: String,
}

async fn save_to_spotify(
    State(state): State<AppState>,
    jar: PrivateCookieJar,
    Path(id): Path<Uuid>,
) -> AppResult<Json<SaveAutoResponse>> {
    let mut user = current_user(&state, &jar).await?;

    let row = sqlx::query(
        "SELECT name, description FROM auto_playlists WHERE id = $1 AND user_id = $2",
    )
    .bind(id)
    .bind(user.id)
    .fetch_optional(&state.db)
    .await
    .map_err(|e| AppError::Internal(e.into()))?
    .ok_or_else(|| AppError::NotFound(format!("auto-playlist {id}")))?;
    let name: String = row
        .try_get("name")
        .map_err(|e| AppError::Internal(e.into()))?;
    let description: Option<String> = row
        .try_get("description")
        .map_err(|e| AppError::Internal(e.into()))?;

    let track_ids: Vec<String> = sqlx::query_scalar(
        "SELECT spotify_track_id FROM auto_playlist_tracks \
         WHERE auto_playlist_id = $1 ORDER BY position",
    )
    .bind(id)
    .fetch_all(&state.db)
    .await
    .map_err(|e| AppError::Internal(e.into()))?;

    if track_ids.is_empty() {
        return Err(AppError::Upstream("playlist has no tracks".into()));
    }

    let token = ensure_fresh_token(&state, &mut user).await?;

    let create_url = format!("{SPOTIFY_API}/users/{}/playlists", user.spotify_id);
    let resp = state
        .http
        .post(&create_url)
        .bearer_auth(&token)
        .json(&json!({
            "name": name,
            "description": description.unwrap_or_else(|| "Auto-clustered from your liked songs".into()),
            "public": false,
        }))
        .send()
        .await?;
    if !resp.status().is_success() {
        let s = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err(AppError::Upstream(format!(
            "create playlist failed: {s}: {body}"
        )));
    }
    #[derive(Deserialize)]
    struct CreatedPlaylist {
        id: String,
        #[serde(default)]
        external_urls: Option<ExternalUrls>,
    }
    #[derive(Deserialize)]
    struct ExternalUrls {
        #[serde(default)]
        spotify: Option<String>,
    }
    let created: CreatedPlaylist = resp.json().await?;

    let uris: Vec<String> = track_ids
        .iter()
        .map(|tid| format!("spotify:track:{tid}"))
        .collect();
    let add_url = format!("{SPOTIFY_API}/playlists/{}/tracks", created.id);
    for chunk in uris.chunks(100) {
        let resp = state
            .http
            .post(&add_url)
            .bearer_auth(&token)
            .json(&json!({ "uris": chunk }))
            .send()
            .await?;
        if !resp.status().is_success() {
            let s = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(AppError::Upstream(format!(
                "add tracks failed: {s}: {body}"
            )));
        }
    }

    sqlx::query("UPDATE auto_playlists SET spotify_playlist_id = $1 WHERE id = $2")
        .bind(&created.id)
        .bind(id)
        .execute(&state.db)
        .await
        .map_err(|e| AppError::Internal(e.into()))?;

    let url = created
        .external_urls
        .and_then(|u| u.spotify)
        .unwrap_or_else(|| format!("https://open.spotify.com/playlist/{}", created.id));

    Ok(Json(SaveAutoResponse {
        url,
        spotify_playlist_id: created.id,
    }))
}

async fn sample_tracks(
    state: &AppState,
    playlist_id: Uuid,
    limit: i32,
) -> AppResult<Vec<TrackOut>> {
    let rows = sqlx::query(
        "SELECT spotify_track_id, name, artists, album, image_url \
         FROM auto_playlist_tracks WHERE auto_playlist_id = $1 \
         ORDER BY position LIMIT $2",
    )
    .bind(playlist_id)
    .bind(limit)
    .fetch_all(&state.db)
    .await
    .map_err(|e| AppError::Internal(e.into()))?;
    Ok(rows
        .into_iter()
        .map(row_to_track)
        .collect::<Result<Vec<_>, _>>()?)
}

async fn all_tracks(state: &AppState, playlist_id: Uuid) -> AppResult<Vec<TrackOut>> {
    let rows = sqlx::query(
        "SELECT spotify_track_id, name, artists, album, image_url \
         FROM auto_playlist_tracks WHERE auto_playlist_id = $1 ORDER BY position",
    )
    .bind(playlist_id)
    .fetch_all(&state.db)
    .await
    .map_err(|e| AppError::Internal(e.into()))?;
    Ok(rows
        .into_iter()
        .map(row_to_track)
        .collect::<Result<Vec<_>, _>>()?)
}

fn row_to_track(r: sqlx::postgres::PgRow) -> AppResult<TrackOut> {
    Ok(TrackOut {
        id: r
            .try_get("spotify_track_id")
            .map_err(|e| AppError::Internal(e.into()))?,
        name: r
            .try_get("name")
            .map_err(|e| AppError::Internal(e.into()))?,
        artists: r
            .try_get("artists")
            .map_err(|e| AppError::Internal(e.into()))?,
        album: r
            .try_get("album")
            .map_err(|e| AppError::Internal(e.into()))?,
        image_url: r
            .try_get("image_url")
            .map_err(|e| AppError::Internal(e.into()))?,
    })
}


#[derive(Debug, Deserialize)]
struct ClusterResponse {
    k: i32,
    #[allow(dead_code)]
    algorithm: String,
    labels: Vec<i32>,
    #[allow(dead_code)]
    centroids: Vec<Vec<f32>>,
    #[allow(dead_code)]
    noise_count: i32,
}

/// Build the composite vibe vector for a track. Layout:
///   [tag_emb (384) * W_TAG | emotion (7) * W_EMO | theme (10) * W_THEME | bpm (1) * W_BPM]
/// Total dim = 402. Channels missing from the input maps contribute zeros
/// (so a track without YT match still clusters on its tag embedding).
/// Generate a human-readable cluster name from aggregated theme and emotion
/// vectors. Returns empty string when no data is available.
fn vibe_name(
    indices: &[usize],
    ordered: &[(String, &TrackLite, &Vec<f32>)],
    lib: &crate::library::UserLibrary,
) -> String {
    let mut theme_sum = [0.0f32; 10];
    let mut theme_n = 0usize;
    let mut emotion_sum = [0.0f32; 7];
    let mut emotion_n = 0usize;

    for &i in indices {
        let id = &ordered[i].0;
        if let Some(th) = lib.themes.get(id) {
            for (j, &v) in th.iter().enumerate() {
                theme_sum[j] += v;
            }
            theme_n += 1;
        }
        if let Some(em) = lib.emotions.get(id) {
            for (j, &v) in em.iter().enumerate() {
                emotion_sum[j] += v;
            }
            emotion_n += 1;
        }
    }

    // Top 2 themes with avg score > 0.08.
    let mut parts: Vec<&str> = Vec::new();
    if theme_n > 0 {
        let mut scored: Vec<(usize, f32)> = theme_sum
            .iter()
            .enumerate()
            .map(|(i, &s)| (i, s / theme_n as f32))
            .collect();
        scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        for (idx, score) in scored.iter().take(2) {
            if *score > 0.08 {
                parts.push(THEME_LABELS[*idx]);
            }
        }
    }

    // Top non-neutral emotion with avg score > 0.15 as a modifier when it
    // adds meaning (e.g. "nostalgia · sadness" vs just "nostalgia").
    if emotion_n > 0 && parts.len() < 2 {
        let top_em = emotion_sum
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != 6) // skip "neutral"
            .max_by(|a, b| a.1.partial_cmp(b.1).unwrap_or(std::cmp::Ordering::Equal));
        if let Some((idx, &score)) = top_em {
            if score / emotion_n as f32 > 0.15 {
                let label = EMOTION_LABELS[idx];
                if !parts.contains(&label) {
                    parts.push(label);
                }
            }
        }
    }

    parts.join(" · ")
}

fn build_vibe_vector(
    track_id: &str,
    tag_emb: &[f32],
    lib: &crate::library::UserLibrary,
) -> Vec<f32> {
    let mut v: Vec<f32> = Vec::with_capacity(tag_emb.len() + 7 + 10 + 1);
    // Tag channel.
    v.extend(tag_emb.iter().map(|x| x * WEIGHT_TAG));
    // Emotion channel.
    if let Some(emo) = lib.emotions.get(track_id) {
        v.extend(emo.iter().map(|x| x * WEIGHT_EMOTION));
    } else {
        v.extend(std::iter::repeat(0.0).take(7));
    }
    // Theme channel.
    if let Some(theme) = lib.themes.get(track_id) {
        v.extend(theme.iter().map(|x| x * WEIGHT_THEME));
    } else {
        v.extend(std::iter::repeat(0.0).take(10));
    }
    // BPM channel.
    if let Some(bpm) = lib.bpm_norm.get(track_id) {
        v.push(*bpm * WEIGHT_BPM);
    } else {
        v.push(0.0);
    }
    v
}
